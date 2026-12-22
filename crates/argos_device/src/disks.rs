//! Which physical disks a medium is read from and a path is stored on.
//!
//! Writing to the disk being read destroys the deleted data still on it, so a
//! run asks this before it creates anything. The answer sees through
//! partitions, encryption, volume managers and filesystems spread over several
//! disks. Where the system does not give one, that is the answer: a caller can
//! refuse a destination nobody can vouch for.

use std::collections::BTreeSet;
use std::io;
use std::path::{Component, Path, PathBuf};

/// How a destination relates to the medium being read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overlap {
    /// Nothing written there reaches a disk the medium is on.
    Apart,
    /// This disk holds both.
    Shared(PathBuf),
    /// The system does not say which disks are involved.
    Unknown,
}

impl Overlap {
    /// Compares the disks a medium is on with those a destination is on.
    ///
    /// `complete` is whether that is all of them. A disk in common settles the
    /// question either way.
    pub(crate) fn between(
        medium: &BTreeSet<PathBuf>,
        destination: &BTreeSet<PathBuf>,
        complete: bool,
    ) -> Self {
        match medium.intersection(destination).next() {
            Some(disk) => Self::Shared(disk.clone()),
            None if complete && !medium.is_empty() => Self::Apart,
            None => Self::Unknown,
        }
    }
}

/// Whether writing at `out` would write onto a disk the device at `source` is on.
///
/// `out` need not exist yet: what counts is the filesystem it would be created
/// in. Nothing is opened for writing, and no byte of the medium is read.
#[must_use]
pub fn overlap(source: &Path, out: &Path) -> Overlap {
    match split_at_existing(out) {
        Ok((existing, _)) => platform_overlap(source, &existing),
        Err(_unresolvable) => Overlap::Unknown,
    }
}

#[cfg(target_os = "linux")]
fn platform_overlap(source: &Path, out: &Path) -> Overlap {
    crate::platform::linux::overlap(source, out)
}

#[cfg(target_os = "macos")]
fn platform_overlap(source: &Path, out: &Path) -> Overlap {
    crate::platform::macos::overlap(source, out)
}

#[cfg(windows)]
fn platform_overlap(source: &Path, out: &Path) -> Overlap {
    crate::platform::windows::overlap(source, out)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn platform_overlap(_source: &Path, _out: &Path) -> Overlap {
    Overlap::Unknown
}

/// `path` as the system will find it once it is created.
///
/// Links in the part that exists are followed, so two names of one place
/// compare equal.
///
/// # Errors
///
/// Fails when the part that exists cannot be read, and when the part that does
/// not climbs back out of it with `..`.
pub fn resolve(path: &Path) -> io::Result<PathBuf> {
    let (existing, missing) = split_at_existing(path)?;
    if missing.as_os_str().is_empty() {
        return Ok(existing);
    }
    Ok(existing.join(missing))
}

/// The part of `path` that exists, resolved, and the part that does not.
fn split_at_existing(path: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let path = std::path::absolute(path)?;
    let mut existing = path.as_path();
    let resolved = loop {
        match std::fs::canonicalize(existing) {
            // Only absence sends the search upwards. A part that is there and
            // cannot be read would be answered for by whatever holds it.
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

/// Whether a network share is one this machine serves to itself.
///
/// `share` starts with its host, after any slashes: `host:/path`,
/// `//host/path`, `\\host\path`, `user@host:/path`. A share of this machine is
/// a directory on one of its disks, and nothing in the mount says which.
pub(crate) fn is_own_share(share: &str) -> bool {
    let share = share.trim_start_matches(['/', '\\']);
    let host = share.split(['/', '\\', ':']).next().unwrap_or(share);
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    // Windows serves the disks of its Linux guests under the last two.
    ["localhost", "wsl$", "wsl.localhost"]
        .iter()
        .any(|own| host.eq_ignore_ascii_case(own))
        || host.starts_with("127.")
        || share.contains("[::1]")
}

/// The longest of `mount_points` that the resolved Windows path `out` is under.
#[cfg(any(windows, test))]
pub(crate) fn windows_mount_point<'a>(
    out: &str,
    mount_points: impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    // A mount point ends in a separator, and the folder itself is under it.
    let out = format!(r"{}\", out.strip_prefix(r"\\?\").unwrap_or(out)).to_lowercase();
    mount_points
        .filter(|point| out.starts_with(&point.to_lowercase()))
        .max_by_key(|point| point.len())
}

/// Where macOS says a device node is stored.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NodeInfo {
    /// The disk it is a slice of.
    pub(crate) disk: String,
    /// Whether that disk is an image file attached as one.
    pub(crate) is_image: bool,
    /// The slices its APFS container is made of, when it is in one.
    ///
    /// A container is presented as a disk of its own, so `disk` names nothing
    /// physical then.
    pub(crate) stores: Option<Vec<String>>,
}

#[cfg(any(target_os = "macos", test))]
impl NodeInfo {
    /// Reads the property list `diskutil info -plist` prints.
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
            disk: disk.to_owned(),
            is_image: string("VirtualOrPhysical") == Some("Virtual"),
            stores,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::{NodeInfo, Overlap, is_own_share, windows_mount_point};

    #[test]
    fn a_disk_in_common_is_reported_even_when_the_rest_is_not_known() {
        let set =
            |names: &[&str]| -> BTreeSet<PathBuf> { names.iter().map(PathBuf::from).collect() };
        let medium = set(&["/dev/sda"]);
        for complete in [true, false] {
            assert_eq!(
                Overlap::between(&medium, &set(&["/dev/sdb", "/dev/sda"]), complete),
                Overlap::Shared(PathBuf::from("/dev/sda"))
            );
        }
        let other = set(&["/dev/sdb"]);
        assert_eq!(Overlap::between(&medium, &other, true), Overlap::Apart);
        assert_eq!(Overlap::between(&medium, &other, false), Overlap::Unknown);
        // A medium on no disk anyone can name is not apart from anything.
        assert_eq!(
            Overlap::between(&BTreeSet::new(), &other, true),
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
            assert!(is_own_share(own), "{own}");
        }
        for remote in [
            "nas:/export",
            "//nas/localhost",
            "me@nas:/home/me",
            r"nas\photos",
            "10.0.0.7:/volume1",
            "gvfsd-fuse",
        ] {
            assert!(!is_own_share(remote), "{remote}");
        }
    }

    #[test]
    fn a_windows_path_belongs_to_the_volume_mounted_deepest_above_it() {
        let points = [r"C:\", r"C:\mnt\photos\", r"D:\"];
        let volume = |out: &str| windows_mount_point(out, points.into_iter());
        assert_eq!(volume(r"\\?\C:\Users\me\out"), Some(r"C:\"));
        assert_eq!(volume(r"\\?\c:\MNT\photos\out"), Some(r"C:\mnt\photos\"));
        // The mounted folder itself is on the volume mounted there.
        assert_eq!(volume(r"\\?\C:\mnt\photos"), Some(r"C:\mnt\photos\"));
        assert_eq!(volume(r"\\?\C:\mnt\photos2"), Some(r"C:\"));
        assert_eq!(volume(r"\\?\E:\out"), None);
    }

    /// The keys `diskutil info -plist` prints that say where a node is stored.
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
        let info = NodeInfo::parse(&volume).expect("a whole disk is named");
        assert_eq!(
            info.stores.as_deref(),
            Some(["disk0s2".to_owned(), "disk1s2".to_owned()].as_slice())
        );
    }

    #[test]
    fn the_slice_a_container_is_stored_on_is_on_its_own_disk() {
        // It names the container too, but it is not in it: following it back
        // up would go round for ever.
        let slice = plist(
            "\t<key>APFSContainerReference</key>\n\t<string>disk3</string>\n\
             \t<key>ParentWholeDisk</key>\n\t<string>disk0</string>\n\
             \t<key>VirtualOrPhysical</key>\n\t<string>Physical</string>\n",
        );
        assert_eq!(
            NodeInfo::parse(&slice),
            Some(NodeInfo {
                disk: "disk0".to_owned(),
                is_image: false,
                stores: None,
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
            NodeInfo::parse(&image)
                .expect("a whole disk is named")
                .is_image
        );
        // A container that does not say what it is made of is not read as
        // hardware either.
        let silent = plist(
            "\t<key>APFSContainerReference</key>\n\t<string>disk3</string>\n\
             \t<key>APFSPhysicalStores</key>\n\t<array/>\n\
             \t<key>Other</key>\n\t<array>\n\t\t<string>disk9</string>\n\t</array>\n\
             \t<key>ParentWholeDisk</key>\n\t<string>disk3</string>\n",
        );
        assert_eq!(
            NodeInfo::parse(&silent).and_then(|info| info.stores),
            Some(Vec::new())
        );
        assert_eq!(NodeInfo::parse("Could not find disk: disk9"), None);
    }
}
