//! Linux: disks through `O_DIRECT`, and what the kernel says of them in sysfs
//! and the mount table.
//!
//! The `unsafe` is two ioctls that ask for a size. Listing the disks takes
//! neither that nor privileges: `/sys/block` holds one directory for each, with
//! its size, its partitions and its queue attributes as plain files.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::disks::{BackedMount, DeviceInfo, MountPoint, Overlap, is_loopback_share, node_kind};
use crate::{AlignedBuffer, DeviceClass, Geometry, MediumInfo, SectorSize, TrimState};

/// Asks for the size of a device in bytes, a `u64`: `_IOR(0x12, 114, size_t)`.
/// The code holds the width of `size_t`, hence one for each.
#[cfg(target_pointer_width = "64")]
const BLKGETSIZE64: libc::c_ulong = 0x8008_1272;
/// See the 64-bit `BLKGETSIZE64` doc; 4-byte `size_t` encoding.
#[cfg(target_pointer_width = "32")]
const BLKGETSIZE64: libc::c_ulong = 0x8004_1272;

/// Asks for the size of a logical sector in bytes, a `c_int`. The code is older
/// than `_IOR`.
const BLKSSZGET: libc::c_ulong = 0x1268;

/// A block device opened `O_RDONLY`.
#[derive(Debug)]
pub(crate) struct Disk {
    file: File,
    pub(crate) info: MediumInfo,
    /// Where reads that bypass the page cache land, since they need memory
    /// aligned to a sector. `None` when the kernel only reads through the cache.
    direct_buffer: Option<AlignedBuffer>,
}

impl Disk {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let open = |flags| File::options().read(true).custom_flags(flags).open(path);
        let (file, direct) = match open(libc::O_DIRECT) {
            Err(error) if error.raw_os_error() == Some(libc::EINVAL) => (open(0)?, None),
            opened => (opened?, Some(AlignedBuffer::default())),
        };
        if !file.metadata()?.file_type().is_block_device() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "it is not a block device",
            ));
        }
        let reported = logical_sector_bytes(&file)?;
        let sector_size = u32::try_from(reported)
            .ok()
            .and_then(SectorSize::new)
            .ok_or_else(|| io::Error::other(format!("its sectors are of {reported} bytes")))?;
        let geometry = Geometry::new(sector_size, device_size_bytes(&file)?);
        let sysfs = sysfs_entry(Path::new("/dev"), Path::new("/sys"), path);
        let entry = sysfs.as_deref();
        let (class, trim) =
            entry.map_or((DeviceClass::Unknown, TrimState::Unknown), class_and_trim);
        let info = MediumInfo {
            geometry,
            physical_sector: entry.and_then(physical_sector).unwrap_or(sector_size),
            class,
            trim,
        };
        Ok(Self {
            file,
            info,
            direct_buffer: direct,
        })
    }

    pub(crate) fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let Some(buffer) = &mut self.direct_buffer else {
            return self.file.read_exact_at(buf, offset);
        };
        let sector_bytes = self.info.geometry.sector_size().get() as usize;
        let aligned = buffer.aligned(buf.len(), sector_bytes);
        self.file.read_exact_at(aligned, offset)?;
        buf.copy_from_slice(aligned);
        Ok(())
    }
}

/// Total size of the block device behind `file`, in bytes.
fn device_size_bytes(file: &File) -> io::Result<u64> {
    let mut value: u64 = 0;
    // SAFETY: `file` keeps its descriptor open for the call. The handler of
    // `BLKGETSIZE64` writes one `u64` through the pointer: `value`, which
    // outlives the call. The kernel does not keep the pointer.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64, &raw mut value) };
    if rc == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Logical sector size of the block device behind `file`, in bytes.
fn logical_sector_bytes(file: &File) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    // SAFETY: `file` keeps its descriptor open for the call. The handler of
    // `BLKSSZGET` writes one `c_int` through the pointer: `value`, which
    // outlives the call. The kernel does not keep the pointer.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKSSZGET, &raw mut value) };
    if rc == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// What the kernel says about the disk `entry` is, or is a partition of.
///
/// `discard_max_bytes` is zero when the disk takes no TRIM. A file that is not
/// there says nothing, which is not the same as saying no.
fn class_and_trim(entry: &Path) -> (DeviceClass, TrimState) {
    let queue = disk_of(entry).join("queue");
    let number = |name: &str| read_attribute(&queue.join(name))?.parse::<u64>().ok();
    let rotational = number("rotational").and_then(|flag| match flag {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    });
    let discards = number("discard_max_bytes").map(|bytes| bytes > 0);
    (
        DeviceClass::from_rotational(rotational),
        TrimState::from_flag(discards),
    )
}

/// The sectors that the disk of `entry` really has, which since about 2011 hold eight of
/// those it is addressed in.
///
/// `None` when the kernel does not say, and for a partition that begins within one, as those of
/// Windows XP do. Where its sectors are then does not follow from an address in it.
fn physical_sector(entry: &Path) -> Option<SectorSize> {
    let number = |path: PathBuf| read_attribute(&path)?.parse::<u32>().ok();
    let begins_with_one = number(entry.join("alignment_offset")) == Some(0);
    let bytes = number(disk_of(entry).join("queue/physical_block_size"));
    bytes.filter(|_| begins_with_one).and_then(SectorSize::new)
}

/// The entry of the disk that `entry` is, or is a partition of.
///
/// A partition has its entry inside the one of its disk.
fn disk_of(entry: &Path) -> &Path {
    if entry.join("partition").exists() {
        entry.parent().unwrap_or(entry)
    } else {
        entry
    }
}

/// What the sysfs file at `path` says, if there is one that says anything.
fn read_attribute(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The sysfs directory of the block device at `node`, if it is one.
///
/// Links are followed, so a name under `/dev/mapper` or `/dev/disk` leads to
/// the entry of the device behind it.
fn sysfs_entry(dev: &Path, sys: &Path, node: &Path) -> Option<PathBuf> {
    let node = fs::canonicalize(node).ok()?;
    let name = node.strip_prefix(dev).ok()?.to_str()?;
    if name.is_empty() {
        return None;
    }
    // sysfs writes the slash of `cciss/c0d0` as an exclamation mark.
    fs::canonicalize(sys.join("class/block").join(name.replace('/', "!"))).ok()
}

pub(crate) fn list() -> Vec<DeviceInfo> {
    let mut found = Vec::new();
    for disk in resolve_entries(Path::new("/sys/block")) {
        let Some(info) = describe_node(&disk) else {
            continue;
        };
        found.push(info);
        found.extend(
            resolve_entries(&disk)
                .iter()
                .filter(|entry| entry.join("partition").exists())
                .filter_map(|entry| describe_node(entry)),
        );
    }
    found
}

/// Everything sysfs says about one node without opening it.
///
/// `None` for a name with no convention, which is not presented as a disk.
fn describe_node(entry: &Path) -> Option<DeviceInfo> {
    /// What `size` counts in, whatever the sectors of the disk are.
    const SIZE_UNIT: u64 = 512;

    let path = Path::new("/dev").join(entry.file_name()?);
    let (class, trim) = class_and_trim(entry);
    Some(DeviceInfo {
        kind: node_kind(&path)?,
        capacity_bytes: read_attribute(&entry.join("size"))
            .and_then(|size| size.parse::<u64>().ok()?.checked_mul(SIZE_UNIT)),
        class,
        trim,
        mounts: Vec::new(),
        model: read_attribute(&entry.join("device/model")),
        path,
    })
}

/// The kernel's list of what is mounted where. Unlike `/proc/mounts` it numbers
/// its entries.
const MOUNT_TABLE_PATH: &str = "/proc/self/mountinfo";

/// One entry of the mount table.
struct MountEntry<'a> {
    /// What `/proc/self/fdinfo` calls this mount.
    id: u32,
    /// `major:minor` of the device it is on. Major 0 is not a device.
    device_number: &'a str,
    target: String,
    read_only: bool,
    file_system: &'a str,
    source: String,
    /// The options of the filesystem, as opposed to those of this mount of it.
    options: &'a str,
}

/// Parses a mount table, skipping whatever is not an entry of one.
///
/// Per `Documentation/filesystems/proc.rst`, an entry is six fields, optional
/// tags, a lone `-`, then the type, the source and the filesystem's options:
///
/// ```text
/// 36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext3 /dev/root rw,errors=continue
/// ```
fn parse_mount_table(table: &str) -> impl Iterator<Item = MountEntry<'_>> {
    table.lines().filter_map(|line| {
        let (head, tail) = line.split_once(" - ")?;
        let mut head = head.split(' ');
        let id = head.next()?.parse().ok()?;
        let number = head.nth(1)?;
        let target = unescape_mount_field(head.nth(1)?);
        let own_options = head.next()?;
        let mut tail = tail.split(' ');
        let kind = tail.next()?;
        let source = unescape_mount_field(tail.next()?);
        let options = tail.next().unwrap_or_default();
        // Compared as whole options: `errors=remount-ro` is a writable mount.
        let read_only = [own_options, options]
            .iter()
            .any(|list| list.split(',').any(|option| option == "ro"));
        Some(MountEntry {
            id,
            device_number: number,
            target,
            read_only,
            file_system: kind,
            source,
            options,
        })
    })
}

/// Expands the `\040`-style octal escapes Linux writes for the characters it
/// cannot put in a whitespace-separated field.
fn unescape_mount_field(field: &str) -> String {
    if !field.contains('\\') {
        return field.to_owned();
    }
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        // Exactly three octal digits, or the backslash was literal.
        let digits: String = chars.clone().take(3).collect();
        match u8::from_str_radix(&digits, 8) {
            Ok(byte) if digits.len() == 3 => {
                out.push(char::from(byte));
                for _ in 0..3 {
                    let _ = chars.next();
                }
            }
            _ => out.push('\\'),
        }
    }
    out
}

/// Filesystems that keep nothing on a disk of this machine: memory, and what
/// other machines share.
///
/// A list, because a source cannot be read for it: a program that pools local
/// disks may call itself anything. What is missing here counts as unknown,
/// which refuses a destination rather than trusting it.
const DISKLESS_FILE_SYSTEMS: [&str; 17] = [
    "tmpfs",
    "ramfs",
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "ceph",
    "afs",
    "9p",
    "virtiofs",
    "vboxsf",
    "fuse.sshfs",
    "fuse.rclone",
    "fuse.gvfsd-fuse",
    "fuse.kio-fuse",
    "fuse.glusterfs",
    "fuse.s3fs",
];

/// How many devices and directories one destination is followed through.
///
/// A partition, its encryption, a volume group and an array are four, and every
/// member of a pool is one more. Nobody can vouch for an arrangement past this.
const MAX_TRACED_LOCATIONS: usize = 256;

pub(crate) fn overlap(source: &Path, out: &Path) -> Overlap {
    let table = fs::read_to_string(MOUNT_TABLE_PATH).unwrap_or_default();
    SystemView::of_this_machine(&table).overlap(source, out)
}

pub(crate) fn list_mounts() -> Vec<BackedMount> {
    let table = fs::read_to_string(MOUNT_TABLE_PATH).unwrap_or_default();
    SystemView::of_this_machine(&table).list_mounts()
}

/// The mount `path` is on, by its number in the mount table.
///
/// The kernel is asked rather than the table searched for the longest match:
/// one mount can hide another, and both are still listed.
fn mount_id_of(path: &Path) -> Option<u32> {
    let place = File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)
        .ok()?;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", place.as_raw_fd())).ok()?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"))?;
    id.trim().parse().ok()
}

/// Whether nothing in the kernel is using `disk` or a partition of it.
///
/// A filesystem holds its devices exclusively, and the kernel refuses an
/// exclusive open of a disk while any part of it is held (`open(2)`,
/// `O_EXCL`). The handle is read-only and closed at once.
fn is_not_in_use(disk: &Path) -> bool {
    File::options()
        .read(true)
        .custom_flags(libc::O_EXCL)
        .open(disk)
        .is_ok()
}

/// What the kernel publishes about its disks, and how to ask it the rest.
struct SystemView<'a> {
    dev: &'a Path,
    sys: &'a Path,
    mount_table: &'a str,
    mount_id_of: &'a dyn Fn(&Path) -> Option<u32>,
    is_not_in_use: &'a dyn Fn(&Path) -> bool,
}

/// Something that is stored on disks not yet found.
enum StorageLocation {
    Path(PathBuf),
    /// A block device, by its directory in sysfs.
    Device(PathBuf),
}

/// The whole disks found so far.
#[derive(Default)]
struct BackingStorage {
    disks: BTreeSet<PathBuf>,
    /// They, and every device on the way to them.
    devices: BTreeSet<PathBuf>,
    /// There are more, held by a filesystem in the kernel that does not say
    /// which.
    has_unnamed_devices: bool,
    /// There may be more, behind a program that need not hold what it writes.
    is_incomplete: bool,
}

impl<'a> SystemView<'a> {
    /// The one this program runs on, which published `table`.
    fn of_this_machine(mount_table: &'a str) -> Self {
        Self {
            dev: Path::new("/dev"),
            sys: Path::new("/sys"),
            mount_table,
            mount_id_of: &mount_id_of,
            is_not_in_use: &is_not_in_use,
        }
    }

    fn overlap(&self, source: &Path, out: &Path) -> Overlap {
        let medium = self.trace(vec![StorageLocation::Path(source.to_path_buf())], false);
        let destination = self.trace(vec![StorageLocation::Path(out.to_path_buf())], true);
        // A disk nothing holds is not one of those a filesystem keeps to
        // itself, whichever those are.
        let may_share_unnamed = destination.has_unnamed_devices
            && !medium.disks.iter().all(|disk| (self.is_not_in_use)(disk));
        let is_complete = !medium.is_incomplete && !destination.is_incomplete && !may_share_unnamed;
        Overlap::compare(&medium.disks, &destination.disks, is_complete)
    }

    /// The entries of the mount table whose source is a device. Any other is on
    /// no medium, or on what another entry has mounted.
    fn list_mounts(&self) -> Vec<BackedMount> {
        parse_mount_table(self.mount_table)
            .filter(|mount| Path::new(&mount.source).starts_with(self.dev))
            .map(|mount| {
                let mut pending = Vec::new();
                self.trace_file_system(&mount, &mut pending, &mut BackingStorage::default());
                BackedMount {
                    backing_devices: self.trace(pending, false).devices,
                    point: MountPoint {
                        source: PathBuf::from(mount.source),
                        target: PathBuf::from(mount.target),
                        read_only: mount.read_only,
                    },
                }
            })
            .collect()
    }

    /// Finds the whole disks under all that is `pending`.
    ///
    /// `into_files` goes on from a loop device to the disk its file is on,
    /// which is where writing to it lands. Reading one writes nothing there,
    /// so for a medium the loop device is the end.
    fn trace(&self, mut pending: Vec<StorageLocation>, into_files: bool) -> BackingStorage {
        let mut found = BackingStorage::default();
        for _ in 0..MAX_TRACED_LOCATIONS {
            let Some(location) = pending.pop() else {
                return found;
            };
            match location {
                StorageLocation::Device(entry) => {
                    self.trace_device(&entry, into_files, &mut pending, &mut found);
                }
                StorageLocation::Path(path) => {
                    if let Some(entry) = self.sysfs_entry(&path) {
                        pending.push(StorageLocation::Device(entry));
                    } else if let Some(mount) = self.mount_of(&path) {
                        self.trace_file_system(&mount, &mut pending, &mut found);
                    } else {
                        found.is_incomplete = true;
                    }
                }
            }
        }
        found.is_incomplete = true;
        found
    }

    fn mount_of(&self, path: &Path) -> Option<MountEntry<'_>> {
        let id = (self.mount_id_of)(path)?;
        parse_mount_table(self.mount_table).find(|mount| mount.id == id)
    }

    /// One block device: the disk it is a part of, or what that is made of.
    fn trace_device(
        &self,
        entry: &Path,
        into_files: bool,
        pending: &mut Vec<StorageLocation>,
        found: &mut BackingStorage,
    ) {
        let disk = disk_of(entry);
        found
            .devices
            .extend([entry, disk].map(|entry| self.device_node(entry)));
        let members = resolve_entries(&disk.join("slaves"));
        if !members.is_empty() {
            pending.extend(members.into_iter().map(StorageLocation::Device));
            return;
        }
        found.disks.insert(self.device_node(disk));
        if !into_files {
            return;
        }
        let name = disk.file_name().unwrap_or_default().to_string_lossy();
        if let Ok(file) = fs::read_to_string(disk.join("loop/backing_file")) {
            pending.push(StorageLocation::Path(PathBuf::from(
                file.trim_end_matches('\n'),
            )));
        } else if disk
            .parent()
            .is_some_and(|parent| parent.ends_with("devices/virtual/block"))
            && !name.starts_with("zram")
            && !name.starts_with("ram")
        {
            // Not hardware and not memory: a program answers for it, as `nbd`
            // and `ublk` do, and sysfs does not say from where.
            found.is_incomplete = true;
        }
    }

    /// One mounted filesystem: the devices or the directory it is on.
    fn trace_file_system(
        &self,
        mount: &MountEntry<'_>,
        pending: &mut Vec<StorageLocation>,
        found: &mut BackingStorage,
    ) {
        if DISKLESS_FILE_SYSTEMS.contains(&mount.file_system) {
            found.is_incomplete |= is_loopback_share(&mount.source);
            return;
        }
        // Most are on one device, and carry its number.
        if let Ok(entry) = fs::canonicalize(self.sys.join("dev/block").join(mount.device_number)) {
            pending.push(StorageLocation::Device(entry));
            return;
        }
        // An overlay writes to its upper directory. One set up in another
        // namespace, as a container's is, names a directory out of sight here.
        let directory = if mount.file_system == "overlay" {
            mount
                .options
                .split(',')
                .find_map(|option| option.strip_prefix("upperdir="))
                .map(unescape_mount_field)
                .unwrap_or_default()
        } else {
            mount.source.clone()
        };
        let directory = PathBuf::from(directory);
        if directory.is_absolute() && directory.is_dir() {
            pending.push(StorageLocation::Path(directory));
            return;
        }

        // The rest are on several devices, or do not say.
        let named = self.devices_named_in(&mount.source);
        if mount.file_system == "btrfs"
            && let Some(members) = self.btrfs_members(&named)
        {
            pending.extend(members.into_iter().map(StorageLocation::Device));
            return;
        }
        pending.extend(named.into_iter().map(StorageLocation::Device));
        if mount.file_system.starts_with("fuse") {
            found.is_incomplete = true;
        } else {
            found.has_unnamed_devices = true;
        }
    }

    /// The devices a mount source names.
    fn devices_named_in(&self, source: &str) -> Vec<PathBuf> {
        match self.sysfs_entry(Path::new(source)) {
            Some(entry) => vec![entry],
            // bcachefs lists its members this way. A single name can hold a
            // colon as well, so this comes second.
            None => source
                .split(':')
                .filter_map(|name| self.sysfs_entry(Path::new(name)))
                .collect(),
        }
    }

    /// Every device of the btrfs that one of `devices` belongs to.
    fn btrfs_members(&self, devices: &[PathBuf]) -> Option<Vec<PathBuf>> {
        let name = devices.first()?.file_name()?;
        resolve_entries(&self.sys.join("fs/btrfs"))
            .iter()
            .map(|filesystem| filesystem.join("devices"))
            .find(|members| members.join(name).exists())
            .map(|members| resolve_entries(&members))
    }

    fn sysfs_entry(&self, node: &Path) -> Option<PathBuf> {
        sysfs_entry(self.dev, self.sys, node)
    }

    /// The node of the device whose directory in sysfs is `entry`, which has an
    /// exclamation mark for each slash.
    fn device_node(&self, entry: &Path) -> PathBuf {
        let name = entry.file_name().unwrap_or_default().to_string_lossy();
        self.dev.join(name.replace('!', "/"))
    }
}

/// What `directory` holds, with links followed. Nothing if it cannot be read.
fn resolve_entries(directory: &Path) -> Vec<PathBuf> {
    fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| fs::canonicalize(entry.path()).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::slice;

    use super::{SystemView, class_and_trim, mount_id_of, parse_mount_table};
    use crate::disks::{Overlap, mounts_backed_by};
    use crate::{DeviceClass, TrimState};

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_partition_is_as_its_disk_is_and_silence_is_not_an_answer() {
        let machine = Machine::new();
        machine.disk("sda").partition("sda", "sda1");
        let queue = machine.directory("sys/devices/pci/sda/queue");
        let unknown = (DeviceClass::Unknown, TrimState::Unknown);
        assert_eq!(class_and_trim(&machine.entry("sda1")), unknown);

        for (rotational, discard, expected) in [
            ("1\n", "0\n", (DeviceClass::Hdd, TrimState::Disabled)),
            (
                "0\n",
                "2147450880\n",
                (DeviceClass::Ssd, TrimState::Enabled),
            ),
            (" 0 \n", "", (DeviceClass::Ssd, TrimState::Unknown)),
            ("maybe", "maybe", unknown),
            ("", "", unknown),
        ] {
            fs::write(queue.join("rotational"), rotational).expect("write the flag");
            fs::write(queue.join("discard_max_bytes"), discard).expect("write the limit");
            for name in ["sda", "sda1"] {
                let found = class_and_trim(&machine.entry(name));
                assert_eq!(found, expected, "{name}: {rotational:?} {discard:?}");
            }
        }
    }

    #[test]
    fn a_mount_table_is_read_as_linux_writes_it() {
        let table = "\
21 27 0:20 / /proc rw,nosuid,relatime shared:5 - proc proc rw
30 27 8:2 / / rw,relatime - ext4 /dev/sda2 rw,errors=remount-ro
31 30 8:1 / /boot ro,relatime shared:9 - vfat /dev/sda1 rw,fmask=0022
32 30 259:3 / /home rw,relatime master:12 propagate_from:2 - ext4 /dev/nvme0n1p3 ro
33 30 8:17 / /media/My\\040Disk rw,relatime shared:14 - ext4 /dev/sdb1 rw
nothing that a table has
21 27 0:20 / /without/a/source rw - proc
";
        let found: Vec<_> = parse_mount_table(table)
            .map(|mount| {
                (
                    mount.device_number,
                    mount.target,
                    mount.source,
                    mount.read_only,
                )
            })
            .collect();

        // `errors=remount-ro` does not make a mount read-only, and either list of
        // options may.
        let expected = [
            ("0:20", "/proc", "proc", false),
            ("8:2", "/", "/dev/sda2", false),
            ("8:1", "/boot", "/dev/sda1", true),
            ("259:3", "/home", "/dev/nvme0n1p3", true),
            ("8:17", "/media/My Disk", "/dev/sdb1", false),
        ]
        .map(|(number, target, source, read_only)| {
            (number, target.to_owned(), source.to_owned(), read_only)
        });
        assert_eq!(found, expected);
    }

    #[test]
    #[cfg_attr(miri, ignore = "asks the running kernel")]
    fn the_kernel_names_the_mount_a_path_is_on() {
        let table = fs::read_to_string(super::MOUNT_TABLE_PATH).expect("a mount table");
        let here = fs::canonicalize(env!("CARGO_MANIFEST_DIR")).expect("this crate");
        let id = mount_id_of(&here).expect("an existing path is on some mount");
        let mount = parse_mount_table(&table)
            .find(|mount| mount.id == id)
            .expect("the mount is in the table");
        assert!(here.starts_with(&mount.target), "{}", mount.target);
        assert_eq!(mount_id_of(Path::new("/there/is/no/such/path")), None);
    }

    /// A machine made of files: its device nodes, its sysfs, its mount table.
    struct Machine {
        /// Removes the files when the test ends.
        _files: tempfile::TempDir,
        root: PathBuf,
        table: String,
        targets: Vec<PathBuf>,
        /// Whether something in the kernel is using the medium.
        held: bool,
    }

    impl Machine {
        fn new() -> Self {
            let files = tempfile::tempdir().expect("temp dir");
            let root = fs::canonicalize(files.path()).expect("resolve the temp dir");
            Self {
                _files: files,
                root,
                table: String::new(),
                targets: Vec::new(),
                held: true,
            }
        }

        fn directory(&self, name: &str) -> PathBuf {
            let path = self.root.join(name);
            fs::create_dir_all(&path).expect("create a directory");
            path
        }

        /// Adds the block device sysfs calls `name`, with its entry at `entry`.
        fn device(&self, name: &str, entry: &str) -> &Self {
            let entry = self.directory(entry);
            symlink(&entry, self.directory("sys/class/block").join(name)).expect("link the entry");
            let node = self.root.join("dev").join(name.replace('!', "/"));
            fs::create_dir_all(node.parent().expect("a directory")).expect("create it");
            fs::write(node, b"").expect("make the node");
            self
        }

        fn disk(&self, name: &str) -> &Self {
            self.device(name, &format!("sys/devices/pci/{name}"))
        }

        fn partition(&self, disk: &str, name: &str) -> &Self {
            self.device(name, &format!("sys/devices/pci/{disk}/{name}"));
            fs::write(self.entry(name).join("partition"), b"1\n").expect("mark the partition");
            self
        }

        /// Adds a device the kernel assembles from `members`.
        fn assembled(&self, name: &str, members: &[&str]) -> &Self {
            self.device(name, &format!("sys/devices/virtual/block/{name}"));
            let slaves = self.directory(&format!("sys/devices/virtual/block/{name}/slaves"));
            for member in members {
                symlink(self.entry(member), slaves.join(member)).expect("link a member");
            }
            self
        }

        fn entry(&self, name: &str) -> PathBuf {
            fs::canonicalize(self.root.join("sys/class/block").join(name)).expect("a known device")
        }

        /// Gives `name` the number a mount on it carries.
        fn number(&self, name: &str, number: &str) -> &Self {
            symlink(
                self.entry(name),
                self.directory("sys/dev/block").join(number),
            )
            .expect("link the number");
            self
        }

        /// Spreads the btrfs `id` over `members`.
        fn btrfs(&self, id: &str, members: &[&str]) -> &Self {
            let devices = self.directory(&format!("sys/fs/btrfs/{id}/devices"));
            for member in members {
                symlink(self.entry(member), devices.join(member)).expect("link a member");
            }
            self
        }

        /// Mounts a filesystem on `target` and returns where that is.
        fn mount(
            &mut self,
            number: &str,
            kind: &str,
            source: &str,
            target: &str,
            options: &str,
        ) -> PathBuf {
            let target = self.directory(target);
            self.targets.push(target.clone());
            let id = self.targets.len();
            writeln!(
                self.table,
                "{id} 1 {number} / {} rw - {kind} {source} {options}",
                target.display()
            )
            .expect("a string takes any text");
            target
        }

        fn node(&self, name: &str) -> String {
            self.root.join("dev").join(name).display().to_string()
        }

        fn ask<T>(&self, question: impl FnOnce(&SystemView<'_>) -> T) -> T {
            // The mount in force is the last one made on the deepest target.
            let mount_of = |path: &Path| {
                (1_u32..)
                    .zip(&self.targets)
                    .filter(|(_, target)| path.starts_with(target))
                    .max_by_key(|(_, target)| target.components().count())
                    .map(|(id, _)| id)
            };
            question(&SystemView {
                dev: &self.root.join("dev"),
                sys: &self.root.join("sys"),
                mount_table: &self.table,
                mount_id_of: &mount_of,
                is_not_in_use: &|_| !self.held,
            })
        }

        fn overlap(&self, medium: &str, out: &Path) -> Overlap {
            self.ask(|kernel| kernel.overlap(Path::new(&self.node(medium)), out))
        }

        /// Where the things are mounted that are stored on `device`.
        fn mounts(&self, device: &str) -> Vec<PathBuf> {
            self.ask(|kernel| {
                mounts_backed_by(Path::new(&self.node(device)), &kernel.list_mounts())
            })
            .into_iter()
            .map(|mount| mount.target)
            .collect()
        }

        fn shared(&self, disk: &str) -> Overlap {
            Overlap::SharedDisk(PathBuf::from(self.node(disk)))
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_partition_is_on_its_disk() {
        let mut machine = Machine::new();
        machine
            .disk("sda")
            .partition("sda", "sda1")
            .partition("sda", "sda2")
            .number("sda2", "8:2")
            .disk("sdb");
        let source = machine.node("sda2");
        let out = machine.mount("8:2", "ext4", &source, "home", "rw");
        assert_eq!(machine.overlap("sda", &out), machine.shared("sda"));
        // Another partition of the disk is still the disk.
        assert_eq!(machine.overlap("sda1", &out), machine.shared("sda"));
        assert_eq!(machine.overlap("sdb", &out), Overlap::Separate);

        for (device, mounts) in [("sda", 1), ("sda2", 1), ("sda1", 0), ("sdb", 0)] {
            assert_eq!(
                machine.mounts(device),
                vec![out.clone(); mounts],
                "{device}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_disk_whose_node_is_in_a_directory_is_known_by_it() {
        let mut machine = Machine::new();
        machine.disk("cciss!c0d0").number("cciss!c0d0", "104:0");
        let disk = "cciss/c0d0";
        let out = machine.mount("104:0", "ext4", &machine.node(disk), "srv", "rw");
        assert_eq!(machine.overlap(disk, &out), machine.shared(disk));
        assert_eq!(machine.mounts(disk), [out]);
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_filesystem_hidden_by_another_mount_is_not_the_one_written_to() {
        let mut machine = Machine::new();
        machine
            .disk("sda")
            .number("sda", "8:0")
            .disk("sdb")
            .number("sdb", "8:16");
        machine.mount("8:0", "ext4", "/dev/sda", "mnt", "rw");
        let out = machine.mount("8:16", "ext4", "/dev/sdb", "mnt", "rw");
        assert_eq!(machine.overlap("sda", &out), Overlap::Separate);
        assert_eq!(machine.overlap("sdb", &out), machine.shared("sdb"));
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_btrfs_is_on_every_disk_it_is_spread_over() {
        let mut machine = Machine::new();
        machine
            .disk("sda")
            .partition("sda", "sda2")
            .disk("sdb")
            .partition("sdb", "sdb1")
            .disk("sdc")
            .btrfs("0001", &["sda2", "sdb1"]);
        // The mount names one member and carries a number that is no device's.
        let source = machine.node("sda2");
        let out = machine.mount("0:38", "btrfs", &source, "home", "rw,subvol=/home");
        assert_eq!(machine.overlap("sda", &out), machine.shared("sda"));
        assert_eq!(machine.overlap("sdb", &out), machine.shared("sdb"));
        assert_eq!(machine.overlap("sdc", &out), Overlap::Separate);

        let it = slice::from_ref(&out);
        for (device, mounts) in [
            ("sda", it),
            ("sda2", it),
            ("sdb", it),
            ("sdb1", it),
            ("sdc", &[]),
        ] {
            assert_eq!(machine.mounts(device), mounts, "{device}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn encryption_and_volume_groups_are_seen_through() {
        let mut machine = Machine::new();
        machine
            .disk("nvme0n1")
            .partition("nvme0n1", "nvme0n1p1")
            .partition("nvme0n1", "nvme0n1p3")
            .assembled("dm-0", &["nvme0n1p3"])
            .assembled("dm-1", &["dm-0"])
            .number("dm-1", "253:1")
            .number("nvme0n1p1", "259:1")
            .disk("sda");
        let mapped = machine.directory("dev/mapper");
        for (name, node) in [("luks", "../dm-0"), ("vg-home", "../dm-1")] {
            symlink(node, mapped.join(name)).expect("name the mapping");
        }
        let volume = machine.node("mapper/vg-home");
        let home = machine.mount("253:1", "ext4", &volume, "home", "rw");
        assert_eq!(machine.overlap("nvme0n1", &home), machine.shared("nvme0n1"));
        assert_eq!(machine.overlap("sda", &home), Overlap::Separate);

        // The same through a btrfs, which is found by the name of its source.
        machine.btrfs("0002", &["dm-0"]);
        let source = machine.node("mapper/luks");
        let data = machine.mount("0:41", "btrfs", &source, "data", "rw");
        assert_eq!(machine.overlap("nvme0n1", &data), machine.shared("nvme0n1"));

        // Reading the unlocked volume is reading the disk under it.
        let source = machine.node("nvme0n1p1");
        let boot = machine.mount("259:1", "vfat", &source, "boot", "rw");
        assert_eq!(
            machine.overlap("mapper/vg-home", &boot),
            machine.shared("nvme0n1")
        );

        for (device, mounts) in [
            ("nvme0n1", vec![&home, &data, &boot]),
            ("nvme0n1p1", vec![&boot]),
            ("nvme0n1p3", vec![&home, &data]),
            ("dm-0", vec![&home, &data]),
            ("dm-1", vec![&home]),
            ("sda", vec![]),
        ] {
            let found = machine.mounts(device);
            assert_eq!(found.iter().collect::<Vec<_>>(), mounts, "{device}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_loop_device_is_written_where_its_file_is_and_read_as_itself() {
        let mut machine = Machine::new();
        machine
            .disk("sda")
            .number("sda", "8:0")
            .disk("sdb")
            .device("loop0", "sys/devices/virtual/block/loop0")
            .number("loop0", "7:0");
        let [disk, attached] = ["sda", "loop0"].map(|name| machine.node(name));
        let home = machine.mount("8:0", "ext4", &disk, "home", "rw");
        let image = home.join("disk.img");
        fs::write(&image, b"").expect("create the image");
        fs::write(
            machine
                .directory("sys/devices/virtual/block/loop0/loop")
                .join("backing_file"),
            format!("{}\n", image.display()),
        )
        .expect("back the loop device");
        let inside = machine.mount("7:0", "ext4", &attached, "mnt", "rw");

        assert_eq!(machine.overlap("sda", &inside), machine.shared("sda"));
        assert_eq!(machine.overlap("loop0", &inside), machine.shared("loop0"));
        assert_eq!(machine.overlap("sdb", &inside), Overlap::Separate);
        // Scanning an attached image beside its file is scanning the file.
        assert_eq!(machine.overlap("loop0", &home), Overlap::Separate);
        assert_eq!(machine.mounts("loop0"), [inside]);
        assert_eq!(machine.mounts("sda"), [home]);
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn memory_and_other_machines_are_on_no_disk_here() {
        let mut machine = Machine::new();
        machine.disk("sda");
        for (kind, source, expected) in [
            ("tmpfs", "tmpfs", Overlap::Separate),
            ("nfs4", "nas:/export", Overlap::Separate),
            ("cifs", "//nas/photos", Overlap::Separate),
            ("fuse.sshfs", "me@nas:/home/me", Overlap::Separate),
            // A share of this machine is on one of its disks.
            ("nfs4", "localhost:/export", Overlap::Unknown),
        ] {
            let out = machine.mount("0:50", kind, source, "out", "rw");
            assert_eq!(machine.overlap("sda", &out), expected, "{kind} {source}");
        }
        assert!(machine.ask(|kernel| kernel.list_mounts().is_empty()));
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_stacked_filesystem_is_where_its_directory_is() {
        let mut machine = Machine::new();
        machine.disk("sda").number("sda", "8:0").disk("sdb");
        let disk = machine.node("sda");
        let below = machine.mount("8:0", "ext4", &disk, "below", "rw");
        let upper = below.join("upper");
        fs::create_dir(&upper).expect("create the upper directory");
        let upper = upper.display().to_string();

        let options = format!("rw,lowerdir=/lower,upperdir={upper},workdir=/work");
        let overlaid = machine.mount("0:60", "overlay", "overlay", "merged", &options);
        let encrypted = machine.mount("0:61", "ecryptfs", &upper, "private", "rw");
        for out in [overlaid, encrypted] {
            assert_eq!(machine.overlap("sda", &out), machine.shared("sda"));
            assert_eq!(machine.overlap("sdb", &out), Overlap::Separate);
        }
        // The disk is mounted once, whatever goes through that.
        assert_eq!(machine.mounts("sda"), [below]);
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_kernel_filesystem_that_names_no_disk_is_apart_from_a_medium_nothing_holds() {
        let mut machine = Machine::new();
        machine.disk("sda");
        for (kind, source, options) in [
            ("zfs", "tank/home", "rw,xattr"),
            ("overlay", "overlay", "rw,upperdir=/out/of/sight/here"),
        ] {
            let out = machine.mount("0:70", kind, source, "out", options);
            machine.held = true;
            assert_eq!(machine.overlap("sda", &out), Overlap::Unknown, "{kind}");
            machine.held = false;
            assert_eq!(machine.overlap("sda", &out), Overlap::Separate, "{kind}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn what_a_program_answers_for_is_never_vouched_for() {
        let mut machine = Machine::new();
        machine
            .disk("sda")
            .device("nbd0", "sys/devices/virtual/block/nbd0")
            .number("nbd0", "43:0");
        // A program need not hold the disks it writes to, so a medium that
        // nothing holds proves nothing.
        machine.held = false;
        for (number, kind, source) in [
            ("0:80", "fuse.mergerfs", "1:2"),
            ("43:0", "ext4", "/dev/nbd0"),
        ] {
            let out = machine.mount(number, kind, source, "out", "rw");
            assert_eq!(machine.overlap("sda", &out), Overlap::Unknown, "{kind}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_medium_the_kernel_does_not_know_is_not_apart_from_anything() {
        let mut machine = Machine::new();
        let out = machine.mount("0:50", "tmpfs", "tmpfs", "out", "rw");
        assert_eq!(machine.overlap("sdz", &out), Overlap::Unknown);
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_filesystem_mounted_over_its_own_directory_ends_the_search() {
        let mut machine = Machine::new();
        machine.disk("sda");
        let directory = machine.directory("round");
        let source = directory.display().to_string();
        let out = machine.mount("0:90", "fuse.bindfs", &source, "round", "rw");
        assert_eq!(machine.overlap("sda", &out), Overlap::Unknown);
    }
}
