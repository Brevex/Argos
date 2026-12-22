//! The Linux syscall layer: `O_DIRECT` opens, geometry ioctls, sysfs enumeration.
//!
//! The only `unsafe` in the workspace lives here, confined to two ioctl wrappers.
//! Devices are opened `O_RDONLY`; there is no write path to encapsulate.
//!
//! Enumeration needs neither privileges nor `unsafe`. `/sys/block` lists every
//! block device the kernel knows, and each entry carries its size, its
//! partitions and its queue attributes as plain files; the decisions all live
//! in [`naming`](crate::naming), [`class`](crate::class) and
//! [`mount`](crate::mount).

use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use argos_core::ports::{DeviceClass, Geometry, ReadError};
use argos_core::{Lba, SectorSize};

use crate::class::{self, TrimState};
use crate::device::{DeviceError, aligned_slice};
use crate::disks::{Overlap, is_own_share};
use crate::inventory::{DeviceInfo, MountPoint};
use crate::mount;
use crate::naming::{self, NodeKind};

/// `BLKGETSIZE64` ioctl: writes the total device size in bytes into a `u64`.
/// Encoding `_IOR(0x12, 114, size_t)`; the encoded size field follows the
/// target's `size_t` width, hence the per-width constants.
#[cfg(target_pointer_width = "64")]
const BLKGETSIZE64: libc::c_ulong = 0x8008_1272;
/// See the 64-bit `BLKGETSIZE64` doc; 4-byte `size_t` encoding.
#[cfg(target_pointer_width = "32")]
const BLKGETSIZE64: libc::c_ulong = 0x8004_1272;

/// `BLKSSZGET` ioctl: writes the logical sector size in bytes into a `c_int`.
/// Plain (non-`_IOR`) historical encoding `0x1268`.
const BLKSSZGET: libc::c_ulong = 0x1268;

/// A block device opened `O_RDONLY`, with `O_DIRECT` when the kernel allows it.
pub struct Native {
    file: File,
    geometry: Geometry,
    trim: crate::class::TrimState,
    /// Whether reads bypass the page cache and therefore need aligned buffers.
    direct: bool,
    /// Reused bounce buffer providing the alignment `O_DIRECT` requires.
    bounce: Vec<u8>,
}

/// Manual, redacting impl: `bounce` holds raw bytes read off the evidence
/// medium after any read; its content must never render (A-NO-CONTENT-IN-LOGS).
impl std::fmt::Debug for Native {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Native")
            .field("file", &self.file)
            .field("geometry", &self.geometry)
            .field("trim", &self.trim)
            .field("direct", &self.direct)
            .field("bounce_len", &self.bounce.len())
            .finish()
    }
}

impl Native {
    pub(crate) fn open(path: &Path) -> Result<Self, DeviceError> {
        let (file, direct) = open_read_only(path)?;
        let metadata = file
            .metadata()
            .map_err(|source| DeviceError::open(path, source))?;
        if !metadata.file_type().is_block_device() {
            return Err(DeviceError::not_block_device(path));
        }

        let bytes =
            device_size_bytes(&file).map_err(|source| DeviceError::geometry(path, source))?;
        let sector_bytes =
            logical_sector_bytes(&file).map_err(|source| DeviceError::geometry(path, source))?;
        let sector_size = u32::try_from(sector_bytes)
            .ok()
            .and_then(|bytes| SectorSize::from_u32(bytes).ok())
            .ok_or_else(|| {
                DeviceError::geometry(
                    path,
                    io::Error::other(format!(
                        "kernel reported an unusable logical sector size: {sector_bytes}"
                    )),
                )
            })?;

        let geometry = Geometry::new(
            sector_size,
            bytes / sector_size.as_u64(),
            device_class(path),
        );
        Ok(Self {
            file,
            geometry,
            trim: trim_state(path),
            direct,
            bounce: Vec::new(),
        })
    }

    pub(crate) fn geometry(&self) -> Geometry {
        self.geometry
    }

    pub(crate) fn trim(&self) -> crate::class::TrimState {
        self.trim
    }

    pub(crate) fn read_at(&mut self, lba: Lba, buf: &mut [u8]) -> Result<(), ReadError> {
        let sector_bytes = self.geometry.sector_size.get() as usize;
        assert!(
            !buf.is_empty() && buf.len().is_multiple_of(sector_bytes),
            "read buffer of {} bytes is not a non-zero multiple of the sector size {}",
            buf.len(),
            self.geometry.sector_size
        );
        let sectors = (buf.len() / sector_bytes) as u64;

        if !self.geometry.contains(lba, sectors) {
            return Err(ReadError::out_of_range(
                lba,
                sectors,
                self.geometry.sector_count,
            ));
        }
        let offset = lba
            .to_byte_offset(self.geometry.sector_size)
            .unwrap_or_else(|| {
                panic!(
                    "byte offset of sector {lba} at {} overflowed although the range was checked \
                     against the geometry",
                    self.geometry.sector_size
                )
            })
            .get();

        let result = if self.direct {
            // O_DIRECT requires the user buffer to be aligned to the logical
            // sector size; the caller's buffer makes no such promise, so read
            // into an internally aligned bounce buffer and copy out.
            let aligned = aligned_slice(&mut self.bounce, buf.len(), sector_bytes);
            self.file
                .read_exact_at(aligned, offset)
                .map(|()| buf.copy_from_slice(aligned))
        } else {
            self.file.read_exact_at(buf, offset)
        };

        result.map_err(|source| {
            if source.raw_os_error() == Some(libc::EIO) {
                ReadError::bad_sector(lba, sectors)
            } else {
                ReadError::io(lba, sectors, source)
            }
        })
    }
}

/// Opens `path` read-only, preferring `O_DIRECT`; falls back to a cached open
/// where the filesystem rejects direct I/O (`EINVAL`).
fn open_read_only(path: &Path) -> Result<(File, bool), DeviceError> {
    let direct = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path);
    match direct {
        Ok(file) => Ok((file, true)),
        Err(source) if source.raw_os_error() == Some(libc::EINVAL) => File::options()
            .read(true)
            .open(path)
            .map(|file| (file, false))
            .map_err(|fallback| DeviceError::open(path, fallback)),
        Err(source) => Err(DeviceError::open(path, source)),
    }
}

/// Device class from the sysfs rotational flag; `Unknown` when sysfs is silent.
fn device_class(path: &Path) -> DeviceClass {
    crate::class::from_rotational(sysfs_queue_attribute(path, "rotational").as_deref())
}

/// Reads one `queue/` attribute of the block device named by `path`.
///
/// `None` when the path has no sysfs name, or sysfs does not carry the
/// attribute — which is the normal answer for a device-mapper node and for a
/// partition of a disk whose attributes live one level up.
fn sysfs_queue_attribute(path: &Path, attribute: &str) -> Option<String> {
    let name = path.file_name().and_then(|name| name.to_str())?;
    std::fs::read_to_string(format!("/sys/class/block/{name}/queue/{attribute}")).ok()
}

/// Whether the kernel reports the device supporting discard (TRIM/UNMAP).
///
/// sysfs states this as the maximum discard length in bytes: zero means the
/// queue does not support it. A device whose attribute is missing says
/// nothing, which is not the same as saying no.
fn trim_state(path: &Path) -> crate::class::TrimState {
    let granted = sysfs_queue_attribute(path, "discard_max_bytes")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|bytes| bytes > 0);
    crate::class::TrimState::from_flag(granted)
}

/// Total size of the block device behind `file`, in bytes.
///
/// The request is hardcoded so the payload width can never disagree with the
/// local slot: `BLKGETSIZE64` is defined to write exactly one `u64`.
fn device_size_bytes(file: &File) -> io::Result<u64> {
    let mut value: u64 = 0;
    // SAFETY: `file` owns a descriptor that stays open for the duration of the
    // call. The request is the hardcoded BLKGETSIZE64, whose kernel handler
    // writes exactly one u64 through the pointer — matching `value`, a live
    // stack slot that outlives the call. The kernel neither retains the
    // pointer nor reads from it.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64, &raw mut value) };
    if rc == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Logical sector size of the block device behind `file`, in bytes.
///
/// The request is hardcoded so the payload width can never disagree with the
/// local slot: `BLKSSZGET` is defined to write exactly one `c_int`.
fn logical_sector_bytes(file: &File) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    // SAFETY: `file` owns a descriptor that stays open for the duration of the
    // call. The request is the hardcoded BLKSSZGET, whose kernel handler
    // writes exactly one c_int through the pointer — matching `value`, a live
    // stack slot that outlives the call. The kernel neither retains the
    // pointer nor reads from it.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKSSZGET, &raw mut value) };
    if rc == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Bytes per sector in the units `/sys/block/*/size` counts.
///
/// The kernel reports that file in 512-byte units regardless of the device's
/// real logical sector size — a long-standing quirk of the interface, not a
/// property of the medium (`M-DOCUMENTED-MAGIC`). The true sector size comes
/// from an ioctl at open time.
const SYSFS_SIZE_UNIT: u64 = 512;

pub fn list() -> Vec<DeviceInfo> {
    let mounts = read_mounts();
    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return Vec::new();
    };

    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let sysfs = entry.path();
        let path = PathBuf::from(format!("/dev/{name}"));
        // Only nodes whose convention this build understands; a name with no
        // convention is skipped rather than presented as a disk.
        let Some(kind) = naming::linux_node_kind(&path.to_string_lossy()) else {
            continue;
        };
        found.push(describe(&path, kind, &sysfs, &mounts));

        // Partitions are subdirectories of their disk, carrying a `partition`
        // file and their own `size`.
        let Ok(children) = std::fs::read_dir(&sysfs) else {
            continue;
        };
        for child in children.flatten() {
            let child_name = child.file_name();
            let Some(child_name) = child_name.to_str() else {
                continue;
            };
            if !child.path().join("partition").exists() {
                continue;
            }
            let child_path = PathBuf::from(format!("/dev/{child_name}"));
            found.push(describe(
                &child_path,
                NodeKind::Partition,
                &child.path(),
                &mounts,
            ));
        }
    }
    found
}

/// Everything sysfs will say about one node without opening it.
fn describe(path: &Path, kind: NodeKind, sysfs: &Path, mounts: &[MountPoint]) -> DeviceInfo {
    // A partition's queue attributes live on its parent disk.
    let queue = if kind == NodeKind::Partition {
        sysfs.parent().map(Path::to_path_buf)
    } else {
        Some(sysfs.to_path_buf())
    };
    let attribute = |name: &str| {
        queue
            .as_ref()
            .and_then(|base| std::fs::read_to_string(base.join("queue").join(name)).ok())
    };

    DeviceInfo {
        path: path.to_path_buf(),
        kind,
        capacity_bytes: std::fs::read_to_string(sysfs.join("size"))
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .and_then(|sectors| sectors.checked_mul(SYSFS_SIZE_UNIT)),
        class: class::from_rotational(attribute("rotational").as_deref()),
        trim: TrimState::from_flag(
            attribute("discard_max_bytes")
                .and_then(|text| text.trim().parse::<u64>().ok())
                .map(|bytes| bytes > 0),
        ),
        mounts: mount::mounts_of(path, mounts, naming::linux_whole_disk),
        model: std::fs::read_to_string(sysfs.join("device").join("model"))
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty()),
    }
}

/// The mounts that name a path, or nothing when the table cannot be read.
fn read_mounts() -> Vec<MountPoint> {
    std::fs::read_to_string(MOUNT_TABLE)
        .map(|table| mount_points(&table))
        .unwrap_or_default()
}

/// The kernel's list of what is mounted where.
///
/// Read rather than `/proc/mounts` because it numbers its entries and escapes
/// the spaces in them.
const MOUNT_TABLE: &str = "/proc/self/mountinfo";

/// The entries of a mount table whose source is a path.
///
/// Any other source is a filesystem with no device — `proc`, `tmpfs`,
/// `cgroup` — and belongs to no medium.
fn mount_points(table: &str) -> Vec<MountPoint> {
    mounts(table)
        .filter(|mount| mount.source.starts_with('/'))
        .map(|mount| MountPoint {
            source: PathBuf::from(mount.source),
            target: PathBuf::from(mount.target),
            read_only: mount.read_only,
        })
        .collect()
}

/// One entry of the mount table.
struct Mount<'a> {
    /// What `/proc/self/fdinfo` calls this mount.
    id: u32,
    /// `major:minor` of the device it is on. Major 0 is not a device.
    number: &'a str,
    target: String,
    read_only: bool,
    kind: &'a str,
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
fn mounts(table: &str) -> impl Iterator<Item = Mount<'_>> {
    table.lines().filter_map(|line| {
        let (head, tail) = line.split_once(" - ")?;
        let mut head = head.split(' ');
        let id = head.next()?.parse().ok()?;
        let number = head.nth(1)?;
        let target = unescape_octal(head.nth(1)?);
        let own_options = head.next()?;
        let mut tail = tail.split(' ');
        let kind = tail.next()?;
        let source = unescape_octal(tail.next()?);
        let options = tail.next().unwrap_or_default();
        // Compared as whole options: `errors=remount-ro` is a writable mount.
        let read_only = [own_options, options]
            .iter()
            .any(|list| list.split(',').any(|option| option == "ro"));
        Some(Mount {
            id,
            number,
            target,
            read_only,
            kind,
            source,
            options,
        })
    })
}

/// Expands the `\040`-style octal escapes Linux writes for the characters it
/// cannot put in a whitespace-separated field.
fn unescape_octal(field: &str) -> String {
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
const OFF_DISK: [&str; 17] = [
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
/// A partition, its encryption, a volume group and an array are four, and
/// every member of a pool is one more. An arrangement past this is not one
/// Argos can vouch for (`M-DOCUMENTED-MAGIC`).
const MAX_PLACES: usize = 256;

pub(crate) fn overlap(source: &Path, out: &Path) -> Overlap {
    let table = std::fs::read_to_string(MOUNT_TABLE).unwrap_or_default();
    Kernel {
        dev: Path::new("/dev"),
        sys: Path::new("/sys"),
        table: &table,
        mount_of: &mount_of,
        is_unheld: &is_unheld,
    }
    .overlap(source, out)
}

/// The mount `path` is on, by its number in the mount table.
///
/// The kernel is asked rather than the table searched for the longest match:
/// one mount can hide another, and both are still listed.
fn mount_of(path: &Path) -> Option<u32> {
    let place = File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)
        .ok()?;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", place.as_raw_fd())).ok()?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"))?;
    id.trim().parse().ok()
}

/// Whether nothing in the kernel is using `disk` or a partition of it.
///
/// A filesystem holds its devices exclusively, and the kernel refuses an
/// exclusive open of a disk while any part of it is held (`open(2)`,
/// `O_EXCL`). The handle is read-only and closed at once.
fn is_unheld(disk: &Path) -> bool {
    File::options()
        .read(true)
        .custom_flags(libc::O_EXCL)
        .open(disk)
        .is_ok()
}

/// What the kernel publishes about its disks, and how to ask it the rest.
struct Kernel<'a> {
    dev: &'a Path,
    sys: &'a Path,
    table: &'a str,
    mount_of: &'a dyn Fn(&Path) -> Option<u32>,
    is_unheld: &'a dyn Fn(&Path) -> bool,
}

/// Something that is stored on disks not yet found.
enum Place {
    Path(PathBuf),
    /// A block device, by its directory in sysfs.
    Device(PathBuf),
}

/// The whole disks found so far.
#[derive(Default)]
struct Found {
    disks: BTreeSet<PathBuf>,
    /// There are more, held by a filesystem in the kernel that does not say
    /// which.
    held: bool,
    /// There may be more, behind a program that need not hold what it writes.
    hidden: bool,
}

impl Kernel<'_> {
    fn overlap(&self, source: &Path, out: &Path) -> Overlap {
        let medium = self.follow(Place::Path(source.to_path_buf()), false);
        let destination = self.follow(Place::Path(out.to_path_buf()), true);
        // A disk nothing holds is not one of those a filesystem keeps to
        // itself, whichever those are.
        let held = destination.held && !medium.disks.iter().all(|disk| (self.is_unheld)(disk));
        Overlap::between(
            &medium.disks,
            &destination.disks,
            !medium.hidden && !destination.hidden && !held,
        )
    }

    /// Finds the whole disks under `start`.
    ///
    /// `into_files` goes on from a loop device to the disk its file is on,
    /// which is where writing to it lands. Reading one writes nothing there,
    /// so for a medium the loop device is the end.
    fn follow(&self, start: Place, into_files: bool) -> Found {
        let mut found = Found::default();
        let mut left = vec![start];
        for _ in 0..MAX_PLACES {
            let Some(place) = left.pop() else {
                return found;
            };
            match place {
                Place::Device(entry) => self.device(&entry, into_files, &mut left, &mut found),
                Place::Path(path) => match (self.entry(&path), (self.mount_of)(&path)) {
                    (Some(entry), _) => left.push(Place::Device(entry)),
                    (None, Some(id)) => match mounts(self.table).find(|mount| mount.id == id) {
                        Some(mount) => self.filesystem(&mount, &mut left, &mut found),
                        None => found.hidden = true,
                    },
                    (None, None) => found.hidden = true,
                },
            }
        }
        found.hidden = true;
        found
    }

    /// One block device: the disk it is a part of, or what that is made of.
    fn device(&self, entry: &Path, into_files: bool, left: &mut Vec<Place>, found: &mut Found) {
        // The entry of a partition is inside the entry of its disk.
        let disk = if entry.join("partition").exists() {
            entry.parent().unwrap_or(entry)
        } else {
            entry
        };
        let members = listing(&disk.join("slaves"));
        if !members.is_empty() {
            left.extend(members.into_iter().map(Place::Device));
            return;
        }
        let name = disk.file_name().unwrap_or_default().to_string_lossy();
        found.disks.insert(self.dev.join(name.replace('!', "/")));
        if !into_files {
            return;
        }
        if let Ok(file) = std::fs::read_to_string(disk.join("loop/backing_file")) {
            left.push(Place::Path(PathBuf::from(file.trim_end_matches('\n'))));
        } else if disk
            .parent()
            .is_some_and(|parent| parent.ends_with("devices/virtual/block"))
            && !name.starts_with("zram")
            && !name.starts_with("ram")
        {
            // Not hardware and not memory: a program answers for it, as `nbd`
            // and `ublk` do, and sysfs does not say from where.
            found.hidden = true;
        }
    }

    /// One mounted filesystem: the devices or the directory it is on.
    fn filesystem(&self, mount: &Mount<'_>, left: &mut Vec<Place>, found: &mut Found) {
        if OFF_DISK.contains(&mount.kind) {
            found.hidden |= is_own_share(&mount.source);
            return;
        }
        // Most are on one device, and carry its number.
        if let Ok(entry) = std::fs::canonicalize(self.sys.join("dev/block").join(mount.number)) {
            left.push(Place::Device(entry));
            return;
        }
        // An overlay writes to its upper directory. One set up in another
        // namespace, as a container's is, names a directory out of sight here.
        let directory = if mount.kind == "overlay" {
            mount
                .options
                .split(',')
                .find_map(|option| option.strip_prefix("upperdir="))
                .map(unescape_octal)
        } else {
            Some(mount.source.clone())
        };
        let directory = directory.map(PathBuf::from).unwrap_or_default();
        if directory.is_absolute() && directory.is_dir() {
            left.push(Place::Path(directory));
            return;
        }

        // The rest are on several devices, or do not say.
        let named = self.named(&mount.source);
        if mount.kind == "btrfs"
            && let Some(members) = self.btrfs_members(&named)
        {
            left.extend(members.into_iter().map(Place::Device));
            return;
        }
        left.extend(named.into_iter().map(Place::Device));
        if mount.kind.starts_with("fuse") {
            found.hidden = true;
        } else {
            found.held = true;
        }
    }

    /// The devices a mount source names.
    fn named(&self, source: &str) -> Vec<PathBuf> {
        match self.entry(Path::new(source)) {
            Some(entry) => vec![entry],
            // bcachefs lists its members this way. A single name can hold a
            // colon as well, so this comes second.
            None => source
                .split(':')
                .filter_map(|name| self.entry(Path::new(name)))
                .collect(),
        }
    }

    /// Every device of the btrfs that one of `devices` belongs to.
    fn btrfs_members(&self, devices: &[PathBuf]) -> Option<Vec<PathBuf>> {
        let name = devices.first()?.file_name()?;
        listing(&self.sys.join("fs/btrfs"))
            .iter()
            .map(|filesystem| filesystem.join("devices"))
            .find(|members| members.join(name).exists())
            .map(|members| listing(&members))
    }

    /// The sysfs directory of the block device at `node`, if it is one.
    fn entry(&self, node: &Path) -> Option<PathBuf> {
        let node = std::fs::canonicalize(node).ok()?;
        let name = node.strip_prefix(self.dev).ok()?.to_str()?;
        if name.is_empty() {
            return None;
        }
        // sysfs writes the slash of `cciss/c0d0` as an exclamation mark.
        let entry = self.sys.join("class/block").join(name.replace('/', "!"));
        std::fs::canonicalize(entry).ok()
    }
}

/// What `directory` holds, with links followed. Nothing if it cannot be read.
fn listing(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| std::fs::canonicalize(entry.path()).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    use argos_core::SectorSize;
    use argos_core::ports::{DeviceClass, Geometry};

    use super::{Kernel, Native, mount_of, mount_points, mounts};
    use crate::disks::Overlap;
    use crate::mount::mounts_of;
    use crate::naming;

    #[test]
    #[cfg_attr(miri, ignore = "opens a real file handle")]
    fn debug_never_renders_bounce_buffer_content() {
        let native = Native {
            file: std::fs::File::open("/dev/null").expect("open /dev/null read-only"),
            geometry: Geometry::new(SectorSize::new(512), 8, DeviceClass::Unknown),
            trim: crate::class::TrimState::Unknown,
            direct: true,
            bounce: vec![0xAB; 64],
        };
        let rendered = format!("{native:?}");
        assert!(
            !rendered.contains("171") && !rendered.to_lowercase().contains("0xab"),
            "Debug output leaked bounce bytes: {rendered}"
        );
        assert!(rendered.contains("bounce_len"));
    }

    /// A mount table of the shape a running Linux system publishes.
    const TABLE: &str = "\
21 27 0:20 / /proc rw,nosuid,relatime shared:5 - proc proc rw
24 27 0:6 / /dev rw,nosuid shared:2 - devtmpfs devtmpfs rw,size=4096k
30 27 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw,errors=remount-ro
31 30 8:1 / /boot ro,relatime shared:9 - vfat /dev/sda1 ro,fmask=0022
32 30 259:3 / /home rw,relatime shared:12 - ext4 /dev/nvme0n1p3 rw
33 30 8:17 / /media/My\\040Disk rw,relatime shared:14 - ext4 /dev/sdb1 rw
";

    #[test]
    fn pseudo_filesystems_are_not_mounts_of_any_medium() {
        let mounts = mount_points(TABLE);
        assert!(
            mounts.iter().all(|mount| mount.source.starts_with("/dev/")),
            "proc, devtmpfs and friends belong to no medium: {mounts:?}"
        );
        assert_eq!(mounts.len(), 4);
    }

    #[test]
    fn a_read_only_mount_is_recognised_from_either_option_list() {
        let mounts = mount_points(TABLE);
        let boot = mounts
            .iter()
            .find(|mount| mount.target == Path::new("/boot"))
            .expect("/boot is in the fixture");
        assert!(boot.read_only);

        // `errors=remount-ro` is not a read-only mount, and matching the
        // option as a substring would say it was.
        let root = mounts
            .iter()
            .find(|mount| mount.target == Path::new("/"))
            .expect("/ is in the fixture");
        assert!(
            !root.read_only,
            "errors=remount-ro is not a read-only mount"
        );
    }

    #[test]
    fn a_mount_path_with_a_space_survives_parsing() {
        let mounts = mount_points(TABLE);
        let media = mounts
            .iter()
            .find(|mount| mount.source == Path::new("/dev/sdb1"))
            .expect("/dev/sdb1 is in the fixture");
        assert_eq!(media.target, PathBuf::from("/media/My Disk"));
    }

    #[test]
    fn a_disk_inherits_the_mounts_of_its_partitions() {
        let mounts = mount_points(TABLE);

        // The whole disk: both of its partitions count, even though neither
        // mount names the disk itself.
        let sda = mounts_of(Path::new("/dev/sda"), &mounts, naming::linux_whole_disk);
        assert_eq!(sda.len(), 2, "sda1 and sda2 both sit on /dev/sda");

        // An NVMe namespace uses a different partition convention, and the
        // join must follow it too.
        let nvme = mounts_of(Path::new("/dev/nvme0n1"), &mounts, naming::linux_whole_disk);
        assert_eq!(nvme.len(), 1);

        // A disk with nothing mounted on it comes back empty rather than
        // inheriting some other disk's mounts.
        let idle = mounts_of(Path::new("/dev/sdz"), &mounts, naming::linux_whole_disk);
        assert!(idle.is_empty());
    }

    #[test]
    fn a_partition_matches_only_its_own_mount() {
        let mounts = mount_points(TABLE);
        let sda1 = mounts_of(Path::new("/dev/sda1"), &mounts, naming::linux_whole_disk);
        assert_eq!(sda1.len(), 1);
        assert_eq!(sda1[0].target, PathBuf::from("/boot"));
    }

    #[test]
    fn a_mountinfo_line_without_a_separator_is_skipped_not_guessed_at() {
        // Truncated or unexpected input yields nothing rather than a
        // half-parsed mount that would misreport which disk is busy.
        assert!(mount_points("garbage").is_empty());
        assert!(mount_points("").is_empty());
        assert!(mount_points("21 27 0:20 / /proc rw - proc").is_empty());
    }

    #[test]
    #[cfg_attr(miri, ignore = "asks the running kernel")]
    fn the_kernel_names_the_mount_a_path_is_on() {
        let table = fs::read_to_string(super::MOUNT_TABLE).expect("a mount table");
        let here = fs::canonicalize(env!("CARGO_MANIFEST_DIR")).expect("this crate");
        let id = mount_of(&here).expect("an existing path is on some mount");
        let mount = mounts(&table)
            .find(|mount| mount.id == id)
            .expect("the mount is in the table");
        assert!(here.starts_with(&mount.target), "{}", mount.target);
        assert_eq!(mount_of(Path::new("/there/is/no/such/path")), None);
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

        /// Adds the block device `name` with its sysfs entry at `entry`.
        fn device(&self, name: &str, entry: &str) -> &Self {
            let entry = self.directory(entry);
            symlink(&entry, self.directory("sys/class/block").join(name)).expect("link the entry");
            fs::write(self.directory("dev").join(name), b"").expect("make the node");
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

        fn overlap(&self, medium: &str, out: &Path) -> Overlap {
            // The mount in force is the last one made on the deepest target.
            let mount_of = |path: &Path| {
                (1_u32..)
                    .zip(&self.targets)
                    .filter(|(_, target)| path.starts_with(target))
                    .max_by_key(|(_, target)| target.components().count())
                    .map(|(id, _)| id)
            };
            Kernel {
                dev: &self.root.join("dev"),
                sys: &self.root.join("sys"),
                table: &self.table,
                mount_of: &mount_of,
                is_unheld: &|_| !self.held,
            }
            .overlap(Path::new(&self.node(medium)), out)
        }

        fn shared(&self, disk: &str) -> Overlap {
            Overlap::Shared(PathBuf::from(self.node(disk)))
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
        assert_eq!(machine.overlap("sdb", &out), Overlap::Apart);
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
        assert_eq!(machine.overlap("sda", &out), Overlap::Apart);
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
        assert_eq!(machine.overlap("sdc", &out), Overlap::Apart);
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
        let home = machine.mount("253:1", "ext4", "/dev/mapper/vg-home", "home", "rw");
        assert_eq!(machine.overlap("nvme0n1", &home), machine.shared("nvme0n1"));
        assert_eq!(machine.overlap("sda", &home), Overlap::Apart);

        // The same through a btrfs, which is found by the name of its source.
        machine.btrfs("0002", &["dm-0"]);
        let source = machine.node("mapper/luks");
        let data = machine.mount("0:41", "btrfs", &source, "data", "rw");
        assert_eq!(machine.overlap("nvme0n1", &data), machine.shared("nvme0n1"));

        // Reading the unlocked volume is reading the disk under it.
        let boot = machine.mount("259:1", "vfat", "/dev/nvme0n1p1", "boot", "rw");
        assert_eq!(
            machine.overlap("mapper/vg-home", &boot),
            machine.shared("nvme0n1")
        );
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
        let home = machine.mount("8:0", "ext4", "/dev/sda", "home", "rw");
        let image = home.join("disk.img");
        fs::write(&image, b"").expect("create the image");
        fs::write(
            machine
                .directory("sys/devices/virtual/block/loop0/loop")
                .join("backing_file"),
            format!("{}\n", image.display()),
        )
        .expect("back the loop device");
        let inside = machine.mount("7:0", "ext4", "/dev/loop0", "mnt", "rw");

        assert_eq!(machine.overlap("sda", &inside), machine.shared("sda"));
        assert_eq!(machine.overlap("loop0", &inside), machine.shared("loop0"));
        assert_eq!(machine.overlap("sdb", &inside), Overlap::Apart);
        // Scanning an attached image beside its file is scanning the file.
        assert_eq!(machine.overlap("loop0", &home), Overlap::Apart);
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn memory_and_other_machines_are_on_no_disk_here() {
        let mut machine = Machine::new();
        machine.disk("sda");
        for (kind, source, expected) in [
            ("tmpfs", "tmpfs", Overlap::Apart),
            ("nfs4", "nas:/export", Overlap::Apart),
            ("cifs", "//nas/photos", Overlap::Apart),
            ("fuse.sshfs", "me@nas:/home/me", Overlap::Apart),
            // A share of this machine is on one of its disks.
            ("nfs4", "localhost:/export", Overlap::Unknown),
        ] {
            let out = machine.mount("0:50", kind, source, "out", "rw");
            assert_eq!(machine.overlap("sda", &out), expected, "{kind} {source}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "plants a tree of files")]
    fn a_stacked_filesystem_is_where_its_directory_is() {
        let mut machine = Machine::new();
        machine.disk("sda").number("sda", "8:0").disk("sdb");
        let below = machine.mount("8:0", "ext4", "/dev/sda", "below", "rw");
        let upper = below.join("upper");
        fs::create_dir(&upper).expect("create the upper directory");
        let upper = upper.display().to_string();

        let options = format!("rw,lowerdir=/lower,upperdir={upper},workdir=/work");
        let overlaid = machine.mount("0:60", "overlay", "overlay", "merged", &options);
        let encrypted = machine.mount("0:61", "ecryptfs", &upper, "private", "rw");
        for out in [overlaid, encrypted] {
            assert_eq!(machine.overlap("sda", &out), machine.shared("sda"));
            assert_eq!(machine.overlap("sdb", &out), Overlap::Apart);
        }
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
            assert_eq!(machine.overlap("sda", &out), Overlap::Apart, "{kind}");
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
