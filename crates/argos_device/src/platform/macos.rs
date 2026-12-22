//! macOS: disks through `/dev/rdiskN`, their `DKIOC` ioctls, and what
//! `getfsstat` and `diskutil` say of them.
//!
//! The `unsafe` is two ioctl wrappers, each one call wide, and the two
//! `getfsstat` calls that read the mount table.
//!
//! There is no sysfs here: the disks are the `/dev/diskN` nodes themselves.
//! Their capacity and class need the disk open, which takes privileges, so a
//! list leaves them out rather than guess.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::disks::{
    DeviceInfo, MountPoint, NodeInfo, Overlap, canonical, is_own_share, macos_raw, mounts_of,
    node_kind,
};
use crate::{DeviceClass, Geometry, SectorSize, TrimState};

/// `DKIOCGETBLOCKSIZE`: writes the logical block size into a `u32`.
///
/// Darwin encodes ioctls as `_IOR(group, number, type)`, which is
/// `0x4000_0000 | ((size & 0x1fff) << 16) | (group << 8) | number`. For
/// `('d', 24, u32)` that is `0x4000_0000 | 0x0004_0000 | 0x6400 | 0x18`.
const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418;

/// `DKIOCGETBLOCKCOUNT`: writes the block count into a `u64`.
/// `_IOR('d', 25, u64)` by the encoding above.
const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x4008_6419;

/// `DKIOCISSOLIDSTATE`: writes a boolean into a `u32`.
/// `_IOR('d', 79, u32)` by the encoding above.
///
/// Unlike the two geometry requests, this one is advisory: a driver that does
/// not implement it answers `ENOTTY`, which leaves the class `Unknown` rather
/// than wrong.
const DKIOCISSOLIDSTATE: libc::c_ulong = 0x4004_644F;

/// `DKIOCGETFEATURES`: writes the medium's feature flags into a `u32`.
/// `_IOR('d', 76, u32)` by the encoding above.
const DKIOCGETFEATURES: libc::c_ulong = 0x4004_644C;

/// `DK_FEATURE_UNMAP`: the feature bit reporting UNMAP — the SCSI/NVMe name
/// for what ATA calls TRIM.
const DK_FEATURE_UNMAP: u32 = 0x0000_0010;

/// A raw disk device opened `O_RDONLY`.
#[derive(Debug)]
pub(crate) struct Disk {
    file: File,
    pub(crate) geometry: Geometry,
    pub(crate) class: DeviceClass,
    pub(crate) trim: TrimState,
}

impl Disk {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        if node_kind(path).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "it is not a disk",
            ));
        }
        let file = File::open(macos_raw(path))?;
        let block_bytes = u32_ioctl(&file, DKIOCGETBLOCKSIZE)?;
        let block_count = u64_ioctl(&file, DKIOCGETBLOCKCOUNT)?;
        let sector_size = SectorSize::new(block_bytes)
            .ok_or_else(|| io::Error::other(format!("its sectors are of {block_bytes} bytes")))?;
        let bytes = block_count
            .checked_mul(u64::from(block_bytes))
            .ok_or_else(|| io::Error::other(format!("it claims {block_count} sectors")))?;

        // Both of these may go unanswered, which leaves them unknown.
        let is_solid_state = u32_ioctl(&file, DKIOCISSOLIDSTATE).map(|flag| flag != 0);
        let unmaps = u32_ioctl(&file, DKIOCGETFEATURES).map(|all| all & DK_FEATURE_UNMAP != 0);
        Ok(Self {
            file,
            geometry: Geometry::new(sector_size, bytes),
            class: DeviceClass::from_rotational(is_solid_state.ok().map(|solid| !solid)),
            trim: TrimState::from_flag(unmaps.ok()),
        })
    }

    /// The raw node bypasses the cache but, unlike `O_DIRECT`, asks nothing of
    /// the memory: only that offset and length are whole sectors.
    pub(crate) fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }
}

/// Issues a `DKIOC` request that writes exactly one `u32`.
///
/// The request codes are hardcoded above, so the payload width can never
/// disagree with the local slot.
fn u32_ioctl(file: &File, request: libc::c_ulong) -> io::Result<u32> {
    let mut value: u32 = 0;
    // SAFETY: `file` owns a descriptor that stays open for the duration of the
    // call. `request` is one of the hardcoded `_IOR(…, u32)` codes above,
    // whose handler writes exactly one u32 through the pointer — matching
    // `value`, a live stack slot that outlives the call. The kernel neither
    // retains the pointer nor reads from it.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), request, &raw mut value) };
    if rc == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Issues a `DKIOC` request that writes exactly one `u64`.
fn u64_ioctl(file: &File, request: libc::c_ulong) -> io::Result<u64> {
    let mut value: u64 = 0;
    // SAFETY: as `u32_ioctl`, for the hardcoded `_IOR(…, u64)` code above.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), request, &raw mut value) };
    if rc == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn list() -> Vec<DeviceInfo> {
    let mounts = read_mounts();
    let nodes = fs::read_dir("/dev").into_iter().flatten().flatten();
    nodes
        // Every disk has a second node, without the cache. The first is the
        // name people and `diskutil` use.
        .filter(|node| !node.file_name().to_string_lossy().starts_with('r'))
        .filter_map(|node| {
            let path = node.path();
            Some(DeviceInfo {
                kind: node_kind(&path)?,
                capacity_bytes: None,
                class: DeviceClass::Unknown,
                trim: TrimState::Unknown,
                mounts: mounts_of(&path, &mounts),
                model: None,
                path,
            })
        })
        .collect()
}

/// The mounts that name a device node.
///
/// Any other source is a pseudo-filesystem or a share, and belongs to no
/// medium, exactly as on Linux.
fn read_mounts() -> Vec<MountPoint> {
    mount_table()
        .into_iter()
        .filter(|mount| mount.point.source.starts_with("/dev"))
        .map(|mount| mount.point)
        .collect()
}

/// One entry of the mount table.
struct Mount {
    point: MountPoint,
    /// Whether the system says it is stored on this machine.
    is_local: bool,
}

/// The mount table, via `getfsstat(2)`.
///
/// Called twice on purpose: once with a null buffer to learn the count, then
/// once to fill. The count can grow between the two calls — someone may mount
/// a volume — so the second call's return value bounds what is read, never the
/// first's.
fn mount_table() -> Vec<Mount> {
    // SAFETY: a null buffer with a zero size is the documented way to ask
    // `getfsstat` for the number of mounted filesystems; it writes nothing.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    let Ok(count) = usize::try_from(count) else {
        return Vec::new();
    };
    if count == 0 {
        return Vec::new();
    }

    let mut buffer: Vec<libc::statfs> = Vec::with_capacity(count);
    let Ok(bytes) = libc::c_int::try_from(count * size_of::<libc::statfs>()) else {
        return Vec::new();
    };
    // SAFETY: `buffer` has capacity for `count` `statfs` records and the size
    // passed is exactly that capacity in bytes, so the kernel cannot write
    // past it. The pointer is valid for the call and the allocation outlives
    // it. The return value is the number of records actually written, which
    // bounds the `set_len` below.
    let written = unsafe { libc::getfsstat(buffer.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
    let Ok(written) = usize::try_from(written) else {
        return Vec::new();
    };
    let written = written.min(count);
    // SAFETY: `getfsstat` initialised exactly `written` records, and `written`
    // is clamped to the capacity allocated above.
    unsafe { buffer.set_len(written) };

    let has = |entry: &libc::statfs, flag: libc::c_int| entry.f_flags & flag.cast_unsigned() != 0;
    buffer
        .iter()
        .map(|entry| Mount {
            point: MountPoint {
                source: PathBuf::from(c_field_to_string(&entry.f_mntfromname)),
                target: PathBuf::from(c_field_to_string(&entry.f_mntonname)),
                read_only: has(entry, libc::MNT_RDONLY),
            },
            is_local: has(entry, libc::MNT_LOCAL),
        })
        .collect()
}

pub(crate) fn overlap(source: &Path, out: &Path) -> Overlap {
    let mut medium = BTreeSet::new();
    // Reading an attached image changes nothing on the disk its file is on, so
    // for a medium the image is the end.
    let node = canonical(source);
    let mut complete = collect_disks(&node.to_string_lossy(), &mut medium).is_some();

    let mut destination = BTreeSet::new();
    let mounts = mount_table();
    let mount = mounts
        .iter()
        .filter(|mount| out.starts_with(&mount.point.target))
        .max_by_key(|mount| mount.point.target.components().count());
    complete &= match mount {
        Some(mount) if mount.point.source.starts_with("/dev") => {
            let node = mount.point.source.to_string_lossy();
            collect_disks(&node, &mut destination) == Some(Hardware::All)
        }
        Some(mount) => !mount.is_local && !is_own_share(&mount.point.source.to_string_lossy()),
        None => false,
    };
    Overlap::between(&medium, &destination, complete)
}

/// Whether every disk found is a device, or one of them is an attached image.
#[derive(PartialEq, Eq)]
enum Hardware {
    All,
    Some,
}

/// Adds the disks under `node` to `disks`. `None` if some are not named.
fn collect_disks(node: &str, disks: &mut BTreeSet<PathBuf>) -> Option<Hardware> {
    let info = diskutil(node)?;
    // An APFS volume is in a container that looks like a disk of its own. The
    // slices the container is made of are on the real ones.
    let slices = match &info.stores {
        None => vec![info],
        Some(stores) if stores.is_empty() => return None,
        Some(stores) => stores
            .iter()
            .map(|store| diskutil(store).filter(|slice| slice.stores.is_none()))
            .collect::<Option<_>>()?,
    };
    let mut hardware = Hardware::All;
    for slice in slices {
        if slice.is_image {
            hardware = Hardware::Some;
        }
        disks.insert(PathBuf::from(format!("/dev/{}", slice.disk)));
    }
    Some(hardware)
}

/// What the system's own disk tool says about `node`.
///
/// Nothing else answers this without linking `IOKit`. The path is absolute, so
/// what runs with this program's privileges is the tool macOS ships.
fn diskutil(node: &str) -> Option<NodeInfo> {
    let answer = Command::new("/usr/sbin/diskutil")
        .args(["info", "-plist", node])
        .output()
        .ok()
        .filter(|answer| answer.status.success())?;
    NodeInfo::parse(&String::from_utf8_lossy(&answer.stdout))
}

/// A fixed-size, null-padded C string field as a `String`.
fn c_field_to_string(field: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = field
        .iter()
        .take_while(|byte| **byte != 0)
        .map(|byte| byte.cast_unsigned())
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}
