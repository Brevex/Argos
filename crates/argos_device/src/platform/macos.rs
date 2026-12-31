use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::disks::{
    BackedMount, DeviceInfo, DiskutilInfo, MountPoint, NodeKind, Overlap, canonical_node,
    is_loopback_share, macos_backing_devices, macos_raw_path, node_kind, parse_unix_node,
};
use crate::{DeviceClass, Geometry, MediumInfo, SectorSize, TrimState};

const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418;
const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x4008_6419;
const DKIOCGETPHYSICALBLOCKSIZE: libc::c_ulong = 0x4004_644D;
const DKIOCISSOLIDSTATE: libc::c_ulong = 0x4004_644F;
const DKIOCGETFEATURES: libc::c_ulong = 0x4004_644C;
const DK_FEATURE_UNMAP: u32 = 0x0000_0010;

#[derive(Debug)]
pub(crate) struct Disk {
    file: File,
    pub(crate) info: MediumInfo,
}

impl Disk {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let kind = node_kind(path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "it is not a disk"))?;
        let file = File::open(macos_raw_path(path))?;
        let block_bytes = u32_ioctl(&file, DKIOCGETBLOCKSIZE)?;
        let block_count = u64_ioctl(&file, DKIOCGETBLOCKCOUNT)?;
        let sector_size = SectorSize::new(block_bytes)
            .ok_or_else(|| io::Error::other(format!("its sectors are of {block_bytes} bytes")))?;
        let bytes = block_count
            .checked_mul(u64::from(block_bytes))
            .ok_or_else(|| io::Error::other(format!("it claims {block_count} sectors")))?;

        let physical_sector = u32_ioctl(&file, DKIOCGETPHYSICALBLOCKSIZE)
            .ok()
            .filter(|_| kind == NodeKind::WholeDisk)
            .and_then(SectorSize::new);

        let is_solid_state = u32_ioctl(&file, DKIOCISSOLIDSTATE).map(|flag| flag != 0);
        let unmaps = u32_ioctl(&file, DKIOCGETFEATURES).map(|all| all & DK_FEATURE_UNMAP != 0);
        let info = MediumInfo {
            geometry: Geometry::new(sector_size, bytes),
            physical_sector: physical_sector.unwrap_or(sector_size),
            class: DeviceClass::from_rotational(is_solid_state.ok().map(|solid| !solid)),
            trim: TrimState::from_flag(unmaps.ok()),
        };
        Ok(Self { file, info })
    }

    pub(crate) fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }
}

fn u32_ioctl(file: &File, request: libc::c_ulong) -> io::Result<u32> {
    let mut value: u32 = 0;
    // SAFETY: `file` keeps its descriptor open for the call. `request` is one
    // of the `_IOR(…, u32)` codes above, whose handler writes one `u32` through
    // the pointer: `value`, which outlives the call. The kernel does not keep
    // the pointer.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), request, &raw mut value) };
    if rc == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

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
    fs::read_dir("/dev")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|node| !node.file_name().to_string_lossy().starts_with('r'))
        .filter_map(|node| {
            let path = node.path();
            Some(DeviceInfo {
                kind: node_kind(&path)?,
                capacity_bytes: None,
                class: DeviceClass::Unknown,
                trim: TrimState::Unknown,
                mounts: Vec::new(),
                model: None,
                path,
            })
        })
        .collect()
}

pub(crate) fn list_mounts() -> Vec<BackedMount> {
    let mut info_by_disk = BTreeMap::new();
    read_mount_table()
        .into_iter()
        .map(|mount| mount.point)
        .filter(|point| point.source.starts_with("/dev"))
        .map(|point| {
            let node = point.source.to_string_lossy();
            let disk = parse_unix_node(&node).map(|(disk, _)| disk.to_owned());
            let info = info_by_disk
                .entry(disk)
                .or_insert_with(|| query_diskutil(&node));
            BackedMount {
                backing_devices: macos_backing_devices(&point.source, info.as_ref()),
                point,
            }
        })
        .collect()
}

struct MountEntry {
    point: MountPoint,
    is_local: bool,
}

fn read_mount_table() -> Vec<MountEntry> {
    // SAFETY: a null buffer of size zero is the documented way to ask for the
    // number alone, and nothing is written.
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
    // SAFETY: `buffer` has room for `count` records, and the size passed is
    // that room in bytes, so the kernel cannot write past it. It outlives the
    // call.
    let written = unsafe { libc::getfsstat(buffer.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
    let Ok(written) = usize::try_from(written) else {
        return Vec::new();
    };
    let written = written.min(count);
    // SAFETY: `getfsstat` filled `written` records, and `written` is clamped to
    // the room there is.
    unsafe { buffer.set_len(written) };

    let has_flag =
        |entry: &libc::statfs, flag: libc::c_int| entry.f_flags & flag.cast_unsigned() != 0;
    buffer
        .iter()
        .map(|entry| MountEntry {
            point: MountPoint {
                source: PathBuf::from(c_field_to_string(&entry.f_mntfromname)),
                target: PathBuf::from(c_field_to_string(&entry.f_mntonname)),
                read_only: has_flag(entry, libc::MNT_RDONLY),
            },
            is_local: has_flag(entry, libc::MNT_LOCAL),
        })
        .collect()
}

pub(crate) fn overlap(source: &Path, out: &Path) -> Overlap {
    let mut medium = BTreeSet::new();
    let node = canonical_node(source);
    let mut is_complete = collect_disks(&node.to_string_lossy(), &mut medium).is_some();

    let mut destination = BTreeSet::new();
    let mounts = read_mount_table();
    let mount = mounts
        .iter()
        .filter(|mount| out.starts_with(&mount.point.target))
        .max_by_key(|mount| mount.point.target.components().count());
    is_complete &= match mount {
        Some(mount) if mount.point.source.starts_with("/dev") => {
            let node = mount.point.source.to_string_lossy();
            collect_disks(&node, &mut destination) == Some(DiskNature::Hardware)
        }
        Some(mount) => !mount.is_local && !is_loopback_share(&mount.point.source.to_string_lossy()),
        None => false,
    };
    Overlap::compare(&medium, &destination, is_complete)
}

#[derive(PartialEq, Eq)]
enum DiskNature {
    Hardware,
    IncludesImage,
}

fn collect_disks(node: &str, disks: &mut BTreeSet<PathBuf>) -> Option<DiskNature> {
    let info = query_diskutil(node)?;
    let slices = match &info.physical_stores {
        None => vec![info],
        Some(stores) if stores.is_empty() => return None,
        Some(stores) => stores
            .iter()
            .map(|store| query_diskutil(store).filter(|slice| slice.physical_stores.is_none()))
            .collect::<Option<_>>()?,
    };
    let mut nature = DiskNature::Hardware;
    for slice in slices {
        if slice.is_disk_image {
            nature = DiskNature::IncludesImage;
        }
        disks.insert(PathBuf::from(format!("/dev/{}", slice.whole_disk)));
    }
    Some(nature)
}

fn query_diskutil(node: &str) -> Option<DiskutilInfo> {
    let answer = Command::new("/usr/sbin/diskutil")
        .args(["info", "-plist", node])
        .output()
        .ok()
        .filter(|answer| answer.status.success())?;
    DiskutilInfo::parse(&String::from_utf8_lossy(&answer.stdout))
}

fn c_field_to_string(field: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = field
        .iter()
        .take_while(|byte| **byte != 0)
        .map(|byte| byte.cast_unsigned())
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}
