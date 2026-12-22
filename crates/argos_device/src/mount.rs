//! Joining what is mounted to the medium it is on.

use std::path::Path;

use crate::inventory::MountPoint;

/// Which of `mounts` belong to the medium at `device`.
///
/// A mount names a partition; a scan targets the disk. This is the join
/// between them: a mount belongs to the device when it *is* the device, or
/// when the device is the whole disk the mount's partition sits on.
///
/// `whole_disk_of` maps a partition path to its disk — the per-OS convention
/// from [`naming`](crate::naming) — so this function stays platform-neutral.
#[must_use]
pub fn mounts_of(
    device: &Path,
    mounts: &[MountPoint],
    whole_disk_of: impl Fn(&str) -> Option<String>,
) -> Vec<MountPoint> {
    let device_text = device.to_string_lossy();
    mounts
        .iter()
        .filter(|mount| {
            let source = mount.source.to_string_lossy();
            source == device_text || whole_disk_of(&source).is_some_and(|disk| disk == device_text)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::mounts_of;
    use crate::inventory::MountPoint;
    use crate::naming;

    #[test]
    fn a_macos_slice_joins_to_its_disk() {
        // The same join, with macOS' convention supplied instead.
        let mounts = vec![
            MountPoint {
                source: PathBuf::from("/dev/disk0s2"),
                target: PathBuf::from("/"),
                read_only: false,
            },
            MountPoint {
                source: PathBuf::from("/dev/disk1s1"),
                target: PathBuf::from("/Volumes/Backup"),
                read_only: true,
            },
        ];
        let disk0 = mounts_of(Path::new("/dev/disk0"), &mounts, |path| {
            naming::macos_whole_disk(path)
        });
        assert_eq!(disk0.len(), 1);
        assert_eq!(disk0[0].target, PathBuf::from("/"));
    }
}
