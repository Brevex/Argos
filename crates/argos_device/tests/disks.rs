//! Where a destination lands, through the public surface.

use std::path::Path;

use argos_device::disks::{Overlap, overlap, resolve};
use argos_device::inventory;

/// Asks the machine running the test, whatever it is, about its own disks.
///
/// Only what the system publishes is read: no disk is opened.
#[test]
#[cfg_attr(miri, ignore = "asks the running system")]
fn a_mounted_disk_is_recognised_as_the_one_its_files_are_on() {
    for disk in inventory::list() {
        for mount in &disk.mounts {
            let answer = overlap(&disk.path, &mount.target);
            assert!(
                matches!(answer, Overlap::Shared(_)),
                "{} holds {} and was not recognised: {answer:?}",
                disk.path.display(),
                mount.target.display()
            );
            // Nor does it matter that the directory is still to be created. A
            // target only an administrator may look into is not vouched for.
            let missing = mount.target.join("argos-recovered").join("today");
            assert_ne!(overlap(&disk.path, &missing), Overlap::Apart);
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "resolves real paths")]
fn a_directory_still_to_be_created_resolves_inside_the_one_that_exists() {
    let dir = tempfile::tempdir().expect("temp dir");
    let real = std::fs::canonicalize(dir.path()).expect("resolve the temp dir");
    assert_eq!(
        resolve(&dir.path().join("a").join("b")).expect("the parent exists"),
        real.join("a").join("b")
    );
    assert_eq!(resolve(dir.path()).expect("it exists"), real);

    // A name alone is a directory beside the caller.
    let here = std::env::current_dir().expect("a working directory");
    assert_eq!(
        resolve(Path::new("argos-recovered")).expect("the working directory exists"),
        std::fs::canonicalize(here)
            .expect("resolve the working directory")
            .join("argos-recovered")
    );
}

#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "resolves real paths")]
fn a_link_is_followed_to_where_the_bytes_would_go() {
    let dir = tempfile::tempdir().expect("temp dir");
    let real = std::fs::canonicalize(dir.path()).expect("resolve the temp dir");
    std::fs::create_dir(real.join("far")).expect("create the target");
    std::os::unix::fs::symlink(real.join("far"), real.join("near")).expect("link to it");
    assert_eq!(
        resolve(&real.join("near").join("out")).expect("the link leads somewhere"),
        real.join("far").join("out")
    );
}

#[test]
#[cfg_attr(miri, ignore = "resolves real paths")]
fn a_path_that_climbs_out_of_a_missing_directory_is_refused() {
    // Creating it would create `missing` first and then leave it, landing
    // somewhere this check never looked at.
    let dir = tempfile::tempdir().expect("temp dir");
    let climbing = dir.path().join("missing").join("..").join("..").join("out");
    resolve(&climbing).expect_err("the path leaves the directory it was checked in");
}
