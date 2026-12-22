//! Opening what the user named, and keeping what is written off it.
//!
//! A disk and an image file are opened read-only and handed to the engine as
//! the same thing, a set of independent views, so the recovery never learns
//! which one it is reading.
//!
//! The dangerous case is `argos scan /dev/sda --out /mnt/sda2/recovered`: the
//! output lands on the disk being read and overwrites the deleted data still
//! to be found. Every command that writes asks [`refuse_writing_onto_source`]
//! first (`A-READ-ONLY`).

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use anyhow::{Context, bail};
use argos_device::acquire::{self, Progress, Report};
use argos_device::disks::{self, NodeKind, Overlap};
use argos_device::{DeviceClass, Source};

/// An opened source, ready to hand to the engine.
pub struct Opened {
    /// Independent views, one per worker.
    pub views: Vec<Source>,
    /// Addressable length in bytes.
    pub len: u64,
    /// Whether the medium is still expected to hold deleted content, or `TRIM`
    /// has probably erased it already.
    pub expects_content: bool,
    /// One line naming the source, for the manifest and the console.
    pub description: String,
    /// What the user should know about this medium before trusting the result.
    pub warnings: Vec<String>,
}

/// Opens `path` read-only as `views` independent views, at least one.
///
/// # Errors
///
/// Fails when the path is neither a disk nor an image file, or when it cannot
/// be opened read-only.
pub fn open(path: &Path, views: usize) -> anyhow::Result<Opened> {
    let first = Source::open(path)?;
    let len = first.geometry().capacity_bytes();
    let is_image = first.class() == DeviceClass::ImageFile;
    let mut description = format!(
        "{} ({}, {len} bytes)",
        path.display(),
        if is_image {
            "image file"
        } else {
            "block device"
        },
    );
    if first.trailing_bytes() > 0 {
        let tail = format!(
            ", {} trailing bytes not addressable",
            first.trailing_bytes()
        );
        description.push_str(&tail);
    }
    let expects_content = first.expects_deleted_content();

    let mut opened = vec![first];
    while opened.len() < views {
        opened.push(Source::open(path)?);
    }
    Ok(Opened {
        views: opened,
        len,
        expects_content,
        description,
        warnings: if is_image {
            Vec::new()
        } else {
            warnings_for(path)
        },
    })
}

/// What the user should know about the disk at `path` before trusting the
/// result: that it can change while it is read, or that it is not all there.
fn warnings_for(path: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    if disks::is_shadow_copy(path) {
        warnings.push(
            "this is a shadow copy: Windows keeps it on the volume it was taken from and drops it \
             when that volume needs the room, so write the recovery to another disk"
                .to_owned(),
        );
    }
    if disks::node_kind(path) == Some(NodeKind::Partition) {
        warnings.push(
            "this path is one partition, not the whole disk: the partition table, the space \
             between partitions and any residue of earlier filesystems lie outside it and will \
             not be scanned"
                .to_owned(),
        );
    }
    if let Some(disk) = disks::find(path).filter(|disk| !disk.mounts.is_empty()) {
        let mounts: Vec<String> = disk.mounts.iter().map(ToString::to_string).collect();
        let mounts = mounts.join(", ");
        warnings.push(if disk.has_writable_mount() {
            format!(
                "this medium is mounted writable ({mounts}); the operating system may change it \
                 while the scan reads, so recovered bytes and the manifest can describe different \
                 moments. Unmount it if the evidence matters"
            )
        } else {
            format!("this medium is mounted read-only ({mounts})")
        });
    }
    warnings
}

/// Refuses an output location that could write onto the source.
///
/// The output may not contain the source. When the source is a disk, it may
/// not be on the same one either, nor on one the system cannot name: that one
/// might be the disk being read.
///
/// # Errors
///
/// Fails when the output is refused, or when a path cannot be resolved.
pub fn refuse_writing_onto_source(source: &Path, out: &Path) -> anyhow::Result<()> {
    let is_device = disks::is_device(source);
    let resolved_out = disks::resolve(out)
        .with_context(|| format!("cannot resolve output path {}", out.display()))?;
    match std::fs::canonicalize(source) {
        Ok(resolved) if resolved.starts_with(&resolved_out) => bail!(
            "refusing to write output under {}: it would contain the source {}",
            out.display(),
            source.display()
        ),
        Ok(_) => {}
        // Windows names its disks outside the file tree, where nothing can
        // resolve them and no directory can contain them.
        Err(_) if is_device => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("cannot resolve source path {}", source.display()));
        }
    }
    // An image is just a file, and the check above covers it.
    if !is_device {
        return Ok(());
    }
    match disks::overlap(source, out) {
        Overlap::Apart => Ok(()),
        Overlap::Shared(disk) => bail!(
            "refusing to write output to {}: it is on {}, the same physical disk as the source {} \
             — writing there would destroy the deleted data being recovered. Choose a folder on \
             another disk",
            out.display(),
            disk.display(),
            source.display()
        ),
        // Windows does not say which volume a shadow copy was taken from, and
        // it keeps the copy intact through writes to that volume. The scan
        // warns about the room those take instead.
        Overlap::Unknown if disks::is_shadow_copy(source) => Ok(()),
        Overlap::Unknown => bail!(
            "refusing to write output to {}: the system does not say which disk it is on, and \
             writing to the one {} is on would destroy the deleted data being recovered. Choose a \
             folder on another disk",
            out.display(),
            source.display()
        ),
    }
}

/// Copies `source` into a new raw image at `to`, and says what it recovered.
///
/// `progress` hears how each pass advances, and `cancelled` is asked before
/// every read. What was copied before a stop stays copied, and the report says
/// how much was never reached.
///
/// An image can be copied as well. One made from a failing disk by another
/// tool can have holes of its own, and a second pass maps them the same way.
///
/// # Errors
///
/// Fails when the destination would write onto the source, when it is not an
/// ordinary file, when it already exists, when the source cannot be opened
/// read-only, or when the image cannot be written.
pub fn acquire_image(
    source: &Path,
    to: &Path,
    mut progress: impl FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<Report> {
    refuse_writing_onto_source(source, to)?;
    // That compares disks, so it does not stop `--to` naming another one, which
    // would be destroyed just as completely.
    if std::fs::metadata(to).is_ok_and(|found| !found.is_file()) {
        bail!(
            "refusing to acquire into {}: an image is written to an ordinary file, and writing \
             to a device would overwrite it",
            to.display()
        );
    }

    // Before the image is created, or a source that does not open would leave
    // an empty one in the way of the next try.
    let mut source = Source::open(source)?;
    // Never over an earlier image, which may be the only copy of a medium that
    // no longer reads.
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(to)
        .with_context(|| {
            format!(
                "cannot create the image {} (it must not already exist)",
                to.display()
            )
        })?;
    acquire::run(
        &mut source,
        &mut BufWriter::new(file),
        &mut progress,
        cancelled,
    )
    .with_context(|| format!("cannot write the image {}", to.display()))
}

#[cfg(test)]
mod tests {
    use super::{Progress, acquire_image};

    /// Sector size every fixture here is sized in multiples of.
    const SECTOR: usize = 512;

    /// Sectors the fixture medium holds.
    const SECTORS: u64 = 2048;

    /// A medium whose every sector is distinguishable from every other, so a
    /// copy that reorders or drops one cannot compare equal.
    fn medium() -> Vec<u8> {
        (0..SECTORS)
            .flat_map(|sector| {
                let mark = u8::try_from(sector % 251).expect("the modulus fits a byte");
                std::iter::repeat_n(mark, SECTOR)
            })
            .collect()
    }

    #[test]
    fn an_acquisition_tells_its_caller_what_it_passed_and_what_it_recovered() {
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("source.img");
        let planted = medium();
        std::fs::write(&source, &planted).expect("write the source medium");
        let to = dir.path().join("copy.img");

        let mut passes = Vec::new();
        let report = acquire_image(&source, &to, |pass| passes.push(pass), &|| false)
            .expect("acquire a healthy image file");

        assert_eq!(
            std::fs::read(&to).expect("the acquired image"),
            planted,
            "an acquisition that is not bit-identical is not evidence"
        );

        assert!(
            passes
                .iter()
                .any(|pass| matches!(pass, Progress::Swept { .. })),
            "the sequential sweep must report itself: {passes:?}"
        );
        assert!(
            passes.iter().all(|pass| match pass {
                Progress::Swept { done, total } | Progress::Refined { done, total } =>
                    done <= total,
            }),
            "no pass may report more work done than it had to do: {passes:?}"
        );

        assert_eq!(report.sector_count(), SECTORS);
        assert_eq!(report.recovered_sectors(), SECTORS);
        assert!(
            report.is_complete(),
            "a healthy image file has nothing unreadable: {:?}",
            report.unreadable()
        );
    }

    #[test]
    fn acquiring_into_a_path_that_already_exists_is_refused_before_anything_is_written() {
        // The earlier image may be the only copy of a medium that no longer
        // reads. Nothing about this may depend on the caller noticing.
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("source.img");
        std::fs::write(&source, medium()).expect("write the source medium");
        let to = dir.path().join("copy.img");
        std::fs::write(&to, b"an earlier acquisition").expect("write the existing image");

        let mut passes = 0;
        acquire_image(&source, &to, |_| passes += 1, &|| false)
            .expect_err("an existing destination must be refused");

        assert_eq!(
            std::fs::read(&to).expect("the earlier image"),
            b"an earlier acquisition",
            "the earlier acquisition must survive untouched"
        );
        assert_eq!(passes, 0, "a refused acquisition reads nothing");
    }
}
