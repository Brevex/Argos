use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::{DeviceClass, TrimState, platform};

const SHADOW_COPY_PREFIX: &str = r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy";
const MAX_SHADOW_COPY_INDEX: u32 = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub path: PathBuf,
    pub kind: NodeKind,
    pub capacity_bytes: Option<u64>,
    pub class: DeviceClass,
    pub trim: TrimState,
    pub mounts: Vec<MountPoint>,
    pub model: Option<String>,
}

impl DeviceInfo {
    #[must_use]
    pub fn has_writable_mount(&self) -> bool {
        self.mounts.iter().any(|mount| !mount.read_only)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountPoint {
    pub source: PathBuf,
    pub target: PathBuf,
    pub read_only: bool,
}

impl fmt::Display for MountPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}", self.source.display(), self.target.display())?;
        if self.read_only {
            f.write_str(" (read-only)")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NodeKind {
    WholeDisk,
    Partition,
}

impl fmt::Display for NodeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Self::WholeDisk => "disk",
            Self::Partition => "partition",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowCopy {
    pub path: PathBuf,
    pub index: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overlap {
    Separate,
    SharedDisk(PathBuf),
    Unknown,
}

impl Overlap {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn compare(
        medium: &BTreeSet<PathBuf>,
        destination: &BTreeSet<PathBuf>,
        is_complete: bool,
    ) -> Self {
        match medium.intersection(destination).next() {
            Some(disk) => Self::SharedDisk(disk.clone()),
            None if is_complete && !medium.is_empty() => Self::Separate,
            None => Self::Unknown,
        }
    }
}

#[must_use]
pub fn list() -> Vec<DeviceInfo> {
    let mounted = platform::list_mounts();
    let mut found = platform::list();
    for device in &mut found {
        device.mounts = mounts_backed_by(&device.path, &mounted);
    }
    found.sort_by(|left, right| (left.kind, &left.path).cmp(&(right.kind, &right.path)));
    found
}

#[must_use]
pub fn mounts(node: &Path) -> Vec<MountPoint> {
    mounts_backed_by(node, &platform::list_mounts())
}

#[derive(Debug)]
pub(crate) struct BackedMount {
    pub(crate) backing_devices: BTreeSet<PathBuf>,
    pub(crate) point: MountPoint,
}

pub(crate) fn mounts_backed_by(node: &Path, mounted: &[BackedMount]) -> Vec<MountPoint> {
    let node = canonical_node(node);
    mounted
        .iter()
        .filter(|mount| mount.backing_devices.contains(&node))
        .map(|mount| mount.point.clone())
        .collect()
}

#[must_use]
pub fn node_kind(path: &Path) -> Option<NodeKind> {
    let path = path.to_str()?;
    parse_unix_node(path)
        .map(|(_, kind)| kind)
        .or_else(|| parse_windows_node(path).map(|(_, kind)| kind))
}

#[must_use]
pub fn is_device(path: &Path) -> bool {
    is_shadow_copy(path)
        || path.to_str().and_then(parse_windows_node).is_some()
        || is_device_file(path)
}

#[cfg(unix)]
fn is_device_file(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt as _;
    std::fs::metadata(path)
        .map(|found| found.file_type())
        .is_ok_and(|kind| kind.is_block_device() || kind.is_char_device())
}

#[cfg(not(unix))]
fn is_device_file(_: &Path) -> bool {
    false
}

pub(crate) fn parse_unix_node(path: &str) -> Option<(&str, NodeKind)> {
    let name = path.strip_prefix("/dev/")?;
    let after_family = |families: &[&str]| {
        families
            .iter()
            .find_map(|family| name.strip_prefix(family))
            .filter(|rest| !rest.is_empty())
    };
    let partition = if after_family(&["mapper/"]).is_some() {
        ""
    } else if let Some(rest) = after_family(&["disk", "rdisk"]) {
        slices_of_numbered_disk(rest)?
    } else if let Some(rest) = after_family(&["nvme", "mmcblk", "loop"]) {
        partition_after_p(rest)?
    } else {
        partition_after_letters(after_family(&["sd", "vd", "hd"])?)?
    };
    let kind = if partition.is_empty() {
        NodeKind::WholeDisk
    } else {
        NodeKind::Partition
    };
    Some((&path[..path.len() - partition.len()], kind))
}

fn slices_of_numbered_disk(rest: &str) -> Option<&str> {
    let slices = rest.trim_start_matches(|character: char| character.is_ascii_digit());
    let mut parts = slices.split('s');
    let is_disk = slices.len() < rest.len() && parts.next() == Some("");
    (is_disk && parts.all(is_number)).then_some(slices)
}

fn partition_after_p(rest: &str) -> Option<&str> {
    if !rest.starts_with(|character: char| character.is_ascii_digit()) {
        return None;
    }
    let partition = rest
        .rsplit_once('p')
        .filter(|(disk, number)| {
            disk.ends_with(|character: char| character.is_ascii_digit()) && is_number(number)
        })
        .map_or("", |(disk, _)| &rest[disk.len()..]);
    Some(partition)
}

fn partition_after_letters(rest: &str) -> Option<&str> {
    let number = rest.trim_start_matches(|character: char| character.is_ascii_lowercase());
    let is_disk = number.len() < rest.len();
    (is_disk && (number.is_empty() || is_number(number))).then_some(number)
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn parse_windows_node(path: &str) -> Option<(String, NodeKind)> {
    let name = path
        .strip_prefix(r"\\.\")
        .or_else(|| path.strip_prefix(r"\\?\"))?
        .to_ascii_lowercase();
    let is_numbered = |family: &str| {
        name.strip_prefix(family)
            .is_some_and(|number| number.parse::<u32>().is_ok())
    };
    let is_letter = matches!(name.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic());
    let kind = if is_numbered("physicaldrive") {
        NodeKind::WholeDisk
    } else if is_numbered("harddiskvolume") || is_letter {
        NodeKind::Partition
    } else {
        return None;
    };
    Some((format!(r"\\.\{name}"), kind))
}

pub(crate) fn canonical_node(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some((written, _)) = parse_windows_node(text) {
        return PathBuf::from(written);
    }
    match text.strip_prefix("/dev/r") {
        Some(name) if parse_unix_node(text).is_some() => PathBuf::from(format!("/dev/{name}")),
        _ => path.to_path_buf(),
    }
}

#[must_use]
pub fn shadow_copies() -> Vec<ShadowCopy> {
    if !cfg!(windows) {
        return Vec::new();
    }
    (1..=MAX_SHADOW_COPY_INDEX)
        .map(shadow_copy)
        .filter(|copy| File::open(&copy.path).is_ok())
        .collect()
}

#[must_use]
pub fn is_shadow_copy(path: &Path) -> bool {
    path.to_str()
        .and_then(|path| path.split_at_checked(SHADOW_COPY_PREFIX.len()))
        .is_some_and(|(start, index)| {
            start.eq_ignore_ascii_case(SHADOW_COPY_PREFIX) && index.parse::<u32>().is_ok()
        })
}

fn shadow_copy(index: u32) -> ShadowCopy {
    ShadowCopy {
        path: PathBuf::from(format!("{SHADOW_COPY_PREFIX}{index}")),
        index,
    }
}

#[must_use]
pub fn overlap(source: &Path, out: &Path) -> Overlap {
    match split_at_existing(out) {
        Ok((existing, _)) => platform::overlap(source, &existing),
        Err(_unresolvable) => Overlap::Unknown,
    }
}

pub fn resolve(path: &Path) -> io::Result<PathBuf> {
    let (existing, missing) = split_at_existing(path)?;
    if missing.as_os_str().is_empty() {
        return Ok(existing);
    }
    Ok(existing.join(missing))
}

fn split_at_existing(path: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let path = std::path::absolute(path)?;
    let mut existing = path.as_path();
    let resolved = loop {
        match std::fs::canonicalize(existing) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or(error)?;
            }
            answer => break answer?,
        }
    };
    let missing = path.strip_prefix(existing).unwrap_or(Path::new(""));
    if missing
        .components()
        .any(|part| part == Component::ParentDir)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path climbs out of a directory that does not exist",
        ));
    }
    Ok((resolved, missing.to_path_buf()))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn is_loopback_share(share: &str) -> bool {
    let share = share.trim_start_matches(['/', '\\']);
    let host = share.split(['/', '\\', ':']).next().unwrap_or(share);
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    ["localhost", "wsl$", "wsl.localhost"]
        .iter()
        .any(|own| host.eq_ignore_ascii_case(own))
        || host.starts_with("127.")
        || share.contains("[::1]")
}

#[cfg(any(windows, test))]
pub(crate) fn windows_drive_path(index: u32) -> PathBuf {
    PathBuf::from(format!(r"\\.\PhysicalDrive{index}"))
}

#[cfg(any(windows, test))]
pub(crate) fn windows_drive_index(path: &Path) -> Option<u32> {
    let (path, _) = parse_windows_node(path.to_str()?)?;
    path.strip_prefix(r"\\.\physicaldrive")?.parse().ok()
}

#[cfg(any(windows, test))]
pub(crate) fn windows_mount_point<'a>(
    out: &str,
    mount_points: impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    let out = format!(r"{}\", out.strip_prefix(r"\\?\").unwrap_or(out)).to_lowercase();
    mount_points
        .filter(|point| out.starts_with(&point.to_lowercase()))
        .max_by_key(|point| point.len())
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_raw_path(path: &Path) -> PathBuf {
    match path.to_str().and_then(|path| path.strip_prefix("/dev/")) {
        Some(name) if name.starts_with("disk") => PathBuf::from(format!("/dev/r{name}")),
        _ => path.to_path_buf(),
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DiskutilInfo {
    pub(crate) whole_disk: String,
    pub(crate) is_disk_image: bool,
    pub(crate) physical_stores: Option<Vec<String>>,
}

#[cfg(any(target_os = "macos", test))]
impl DiskutilInfo {
    pub(crate) fn parse(plist: &str) -> Option<Self> {
        let value = |key: &str| {
            let (_, rest) = plist.split_once(&format!("<key>{key}</key>"))?;
            Some(rest.trim_start())
        };
        let string = |key: &str| {
            let (text, _) = value(key)?.strip_prefix("<string>")?.split_once('<')?;
            Some(text)
        };
        let disk = string("ParentWholeDisk")?;
        let stores = (string("APFSContainerReference") == Some(disk)).then(|| {
            value("APFSPhysicalStores")
                .and_then(|rest| rest.strip_prefix("<array>")?.split_once("</array>"))
                .into_iter()
                .flat_map(|(list, _)| list.split("<string>").skip(1))
                .filter_map(|rest| Some(rest.split_once('<')?.0.to_owned()))
                .filter(|name| name.starts_with("disk"))
                .collect()
        });
        Some(Self {
            whole_disk: disk.to_owned(),
            is_disk_image: string("VirtualOrPhysical") == Some("Virtual"),
            physical_stores: stores,
        })
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_backing_devices(node: &Path, info: Option<&DiskutilInfo>) -> BTreeSet<PathBuf> {
    let mut devices: BTreeSet<PathBuf> = info
        .and_then(|info| info.physical_stores.as_deref())
        .unwrap_or_default()
        .iter()
        .map(|slice| PathBuf::from(format!("/dev/{slice}")))
        .chain([node.to_path_buf()])
        .collect();
    let disks: Vec<PathBuf> = devices
        .iter()
        .filter_map(|node| Some(PathBuf::from(parse_unix_node(node.to_str()?)?.0)))
        .collect();
    devices.extend(disks);
    devices
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    use super::{
        BackedMount, DeviceInfo, DiskutilInfo, MountPoint, NodeKind, Overlap, canonical_node,
        is_loopback_share, is_shadow_copy, list, macos_backing_devices, macos_raw_path,
        mounts_backed_by, node_kind, parse_unix_node, shadow_copies, shadow_copy,
        windows_drive_index, windows_drive_path, windows_mount_point,
    };
    use crate::{DeviceClass, TrimState};

    fn mount(source: &str, target: &str, read_only: bool) -> MountPoint {
        MountPoint {
            source: PathBuf::from(source),
            target: PathBuf::from(target),
            read_only,
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "asks the running system")]
    fn a_list_never_fails_however_little_the_system_offers() {
        let found = list();
        assert!(found.is_sorted_by_key(|device| device.kind));
        let _ = shadow_copies();
    }

    #[test]
    fn a_writable_mount_is_told_from_a_read_only_one() {
        let disk = |mounts| DeviceInfo {
            path: PathBuf::from("/dev/sda"),
            kind: NodeKind::WholeDisk,
            capacity_bytes: None,
            class: DeviceClass::Unknown,
            trim: TrimState::Unknown,
            mounts,
            model: None,
        };
        let boot = mount("/dev/sda1", "/boot", true);
        let root = mount("/dev/sda2", "/", false);
        assert!(!disk(Vec::new()).has_writable_mount());
        assert!(!disk(vec![boot.clone()]).has_writable_mount());
        assert!(disk(vec![boot, root]).has_writable_mount());
    }

    const UNIX_NODES: [(&str, Option<&str>); 25] = [
        ("/dev/sda", None),
        ("/dev/sdb", None),
        ("/dev/sda1", Some("/dev/sda")),
        ("/dev/sdaa", None),
        ("/dev/sdaa12", Some("/dev/sdaa")),
        ("/dev/vda", None),
        ("/dev/vda2", Some("/dev/vda")),
        ("/dev/nvme0n1", None),
        ("/dev/nvme0n1p3", Some("/dev/nvme0n1")),
        ("/dev/mmcblk0", None),
        ("/dev/mmcblk0p1", Some("/dev/mmcblk0")),
        ("/dev/mmcblk0boot0", None),
        ("/dev/loop0", None),
        ("/dev/loop0p1", Some("/dev/loop0")),
        ("/dev/loop12p3", Some("/dev/loop12")),
        ("/dev/mapper/vg-root", None),
        ("/dev/mapper/vg-disk0s1", None),
        ("/dev/disk0", None),
        ("/dev/rdisk0", None),
        ("/dev/disk2", None),
        ("/dev/disk0s1", Some("/dev/disk0")),
        ("/dev/rdisk0s1", Some("/dev/rdisk0")),
        ("/dev/disk1s2s1", Some("/dev/disk1")),
        ("/dev/rdisk3s2s1", Some("/dev/rdisk3")),
        ("/dev/disk10s1", Some("/dev/disk10")),
    ];

    #[test]
    fn a_partition_is_told_from_its_disk_and_names_it() {
        for (path, disk) in UNIX_NODES {
            let expected = disk.map_or((path, NodeKind::WholeDisk), |disk| {
                (disk, NodeKind::Partition)
            });
            assert_eq!(parse_unix_node(path), Some(expected), "{path}");
            assert_eq!(node_kind(Path::new(path)), Some(expected.1), "{path}");
        }
    }

    #[test]
    fn a_name_without_a_convention_is_not_guessed_at() {
        for path in [
            "/tmp/disk.img",
            "/Users/me/disk.img",
            "/dev/null",
            "/dev/random",
            "/dev/sd",
            "/dev/loop",
            "/dev/loop-control",
            "/dev/nvme-fabrics",
            "/dev/disk",
            "/dev/disk/by-id/ata-0",
            "/dev/disk0s",
            "/dev/mapper/",
            r"C:\images\disk.img",
            r"\\.\PhysicalDriveX",
            r"\\server\share",
        ] {
            assert_eq!(node_kind(Path::new(path)), None, "{path}");
        }
    }

    #[test]
    fn windows_drives_are_whole_disks_and_volumes_are_not() {
        for (path, kind) in [
            (r"\\.\PhysicalDrive0", NodeKind::WholeDisk),
            (r"\\?\physicaldrive12", NodeKind::WholeDisk),
            (r"\\.\HarddiskVolume3", NodeKind::Partition),
            (r"\\.\C:", NodeKind::Partition),
        ] {
            assert_eq!(node_kind(Path::new(path)), Some(kind), "{path}");
        }
        for index in [0, 1, 9, 10, 255] {
            let path = windows_drive_path(index);
            assert_eq!(node_kind(&path), Some(NodeKind::WholeDisk));
            assert_eq!(windows_drive_index(&path), Some(index));
        }
        let index = |path| windows_drive_index(Path::new(path));
        assert_eq!(index(r"\\?\physicaldrive3"), Some(3));
        assert_eq!(index(r"\\.\HarddiskVolume3"), None);
        assert_eq!(index(r"C:\PhysicalDrive3"), None);
    }

    #[test]
    fn macos_disks_are_read_without_the_cache() {
        let raw = |path| macos_raw_path(Path::new(path));
        assert_eq!(raw("/dev/disk0"), Path::new("/dev/rdisk0"));
        assert_eq!(raw("/dev/disk0s1"), Path::new("/dev/rdisk0s1"));
        assert_eq!(raw("/dev/rdisk0"), Path::new("/dev/rdisk0"));
        assert_eq!(raw("/tmp/disk.img"), Path::new("/tmp/disk.img"));
    }

    #[test]
    fn two_names_of_one_medium_compare_equal_and_of_two_do_not() {
        let same =
            |left, right| canonical_node(Path::new(left)) == canonical_node(Path::new(right));
        assert!(same("/dev/rdisk0", "/dev/disk0"));
        assert!(same("/dev/rdisk2s1", "/dev/disk2s1"));
        assert!(same(r"\\?\PhysicalDrive0", r"\\.\PhysicalDrive0"));
        assert!(same(r"\\.\physicaldrive3", r"\\.\PhysicalDrive3"));
        let mounted = BackedMount {
            backing_devices: BTreeSet::from([PathBuf::from("/dev/disk0")]),
            point: mount("/dev/disk0s1", "/", false),
        };
        assert_eq!(
            mounts_backed_by(Path::new("/dev/rdisk0"), &[mounted]).len(),
            1
        );

        assert!(!same("/dev/disk0", "/dev/disk1"));
        assert!(!same("/dev/disk0", "/dev/disk0s1"));
        assert!(!same(r"\\.\PhysicalDrive0", r"\\.\PhysicalDrive1"));

        for path in ["/dev/sda1", "/tmp/disk.img", "/dev/random"] {
            assert_eq!(canonical_node(Path::new(path)), Path::new(path));
        }
    }

    #[test]
    fn a_shadow_copy_is_told_from_a_live_volume() {
        for index in [1, 2, 17, 999, 1024] {
            assert!(is_shadow_copy(&shadow_copy(index).path), "{index}");
        }
        assert!(is_shadow_copy(Path::new(
            r"\\?\globalroot\device\harddiskvolumeshadowcopy7"
        )));
        for path in [
            r"\\.\PhysicalDrive0",
            r"\\.\HarddiskVolume2",
            r"C:\images\disk.img",
            "/dev/sda",
            super::SHADOW_COPY_PREFIX,
        ] {
            assert!(!is_shadow_copy(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn a_disk_in_common_is_reported_even_when_the_rest_is_not_known() {
        let set =
            |names: &[&str]| -> BTreeSet<PathBuf> { names.iter().map(PathBuf::from).collect() };
        let medium = set(&["/dev/sda"]);
        for complete in [true, false] {
            assert_eq!(
                Overlap::compare(&medium, &set(&["/dev/sdb", "/dev/sda"]), complete),
                Overlap::SharedDisk(PathBuf::from("/dev/sda"))
            );
        }
        let other = set(&["/dev/sdb"]);
        assert_eq!(Overlap::compare(&medium, &other, true), Overlap::Separate);
        assert_eq!(Overlap::compare(&medium, &other, false), Overlap::Unknown);
        assert_eq!(
            Overlap::compare(&BTreeSet::new(), &other, true),
            Overlap::Unknown
        );
    }

    #[test]
    fn a_share_this_machine_serves_to_itself_is_not_taken_for_another_machine() {
        for own in [
            "localhost:/export",
            "//LOCALHOST/share",
            "//me@127.0.0.1/share",
            "me@localhost:/home/me",
            "[::1]:/export",
            r"localhost\C$\out",
            r"wsl.localhost\Ubuntu\home",
            r"wsl$\Ubuntu\home",
        ] {
            assert!(is_loopback_share(own), "{own}");
        }
        for remote in [
            "nas:/export",
            "//nas/localhost",
            "me@nas:/home/me",
            r"nas\photos",
            "10.0.0.7:/volume1",
            "gvfsd-fuse",
        ] {
            assert!(!is_loopback_share(remote), "{remote}");
        }
    }

    #[test]
    fn a_windows_path_belongs_to_the_volume_mounted_deepest_above_it() {
        let points = [r"C:\", r"C:\mnt\photos\", r"D:\"];
        let volume = |out: &str| windows_mount_point(out, points.into_iter());
        assert_eq!(volume(r"\\?\C:\Users\me\out"), Some(r"C:\"));
        assert_eq!(volume(r"\\?\c:\MNT\photos\out"), Some(r"C:\mnt\photos\"));
        assert_eq!(volume(r"\\?\C:\mnt\photos"), Some(r"C:\mnt\photos\"));
        assert_eq!(volume(r"\\?\C:\mnt\photos2"), Some(r"C:\"));
        assert_eq!(volume(r"\\?\E:\out"), None);
    }

    fn plist(entries: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\
             {entries}</dict>\n</plist>\n"
        )
    }

    #[test]
    fn an_apfs_volume_is_stored_on_the_slices_of_its_container() {
        let volume = plist(
            "\t<key>APFSContainerReference</key>\n\t<string>disk3</string>\n\
             \t<key>APFSPhysicalStores</key>\n\t<array>\n\
             \t\t<dict>\n\t\t\t<key>APFSPhysicalStore</key>\n\t\t\t<string>disk0s2</string>\n\t\t</dict>\n\
             \t\t<dict>\n\t\t\t<key>APFSPhysicalStore</key>\n\t\t\t<string>disk1s2</string>\n\t\t</dict>\n\
             \t</array>\n\
             \t<key>DeviceIdentifier</key>\n\t<string>disk3s1s1</string>\n\
             \t<key>ParentWholeDisk</key>\n\t<string>disk3</string>\n\
             \t<key>VirtualOrPhysical</key>\n\t<string>Unknown</string>\n",
        );
        let info = DiskutilInfo::parse(&volume).expect("a whole disk is named");
        assert_eq!(
            info.physical_stores.as_deref(),
            Some(["disk0s2".to_owned(), "disk1s2".to_owned()].as_slice())
        );

        let devices = |node: &str, info| -> Vec<String> {
            let devices = macos_backing_devices(Path::new(node), info);
            devices
                .iter()
                .map(|node| node.display().to_string())
                .collect()
        };
        let expected = ["0", "0s2", "1", "1s2", "3", "3s1s1"];
        assert_eq!(
            devices("/dev/disk3s1s1", Some(&info)),
            expected.map(|name| format!("/dev/disk{name}"))
        );
        assert_eq!(
            devices("/dev/disk2s1", None),
            ["/dev/disk2", "/dev/disk2s1"]
        );
    }

    #[test]
    fn the_slice_a_container_is_stored_on_is_on_its_own_disk() {
        let slice = plist(
            "\t<key>APFSContainerReference</key>\n\t<string>disk3</string>\n\
             \t<key>ParentWholeDisk</key>\n\t<string>disk0</string>\n\
             \t<key>VirtualOrPhysical</key>\n\t<string>Physical</string>\n",
        );
        assert_eq!(
            DiskutilInfo::parse(&slice),
            Some(DiskutilInfo {
                whole_disk: "disk0".to_owned(),
                is_disk_image: false,
                physical_stores: None,
            })
        );
    }

    #[test]
    fn an_attached_disk_image_is_told_from_hardware() {
        let image = plist(
            "\t<key>ParentWholeDisk</key>\n\t<string>disk5</string>\n\
             \t<key>VirtualOrPhysical</key>\n\t<string>Virtual</string>\n",
        );
        assert!(
            DiskutilInfo::parse(&image)
                .expect("a whole disk is named")
                .is_disk_image
        );
        let silent = plist(
            "\t<key>APFSContainerReference</key>\n\t<string>disk3</string>\n\
             \t<key>APFSPhysicalStores</key>\n\t<array/>\n\
             \t<key>Other</key>\n\t<array>\n\t\t<string>disk9</string>\n\t</array>\n\
             \t<key>ParentWholeDisk</key>\n\t<string>disk3</string>\n",
        );
        assert_eq!(
            DiskutilInfo::parse(&silent).and_then(|info| info.physical_stores),
            Some(Vec::new())
        );
        assert_eq!(DiskutilInfo::parse("Could not find disk: disk9"), None);
    }
}
