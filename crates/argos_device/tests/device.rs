//! What the crate promises from outside: the bytes it reads are the bytes of
//! the medium, damage is reported and never made up, and a copy says exactly
//! what is in it.

use std::cell::Cell;
use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use argos_device::acquire::{self, Progress, Report};
use argos_device::disks::{self, Overlap};
use argos_device::{DeviceClass, Geometry, Lba, SectorRange, SectorSize, Source};

const SECTOR: SectorSize = SectorSize::new(512).expect("a disk can have sectors this size");
const BYTES: usize = SECTOR.get() as usize;

/// `sectors` sectors whose bytes depend on where they are, so a misplaced read
/// shows as a wrong value and not only as a wrong length.
fn patterned(sectors: usize) -> Vec<u8> {
    let ramp: Vec<u8> = (0..=u8::MAX).cycle().take(256 + BYTES).collect();
    let mut data = Vec::with_capacity(sectors * BYTES);
    for sector in 0..sectors {
        data.extend_from_slice(&ramp[sector * 31 % 256..][..BYTES]);
    }
    data
}

/// A disk holding `data`, on which the sectors `bad` cannot be read.
fn disk(data: &[u8], bad: &[u64]) -> Source {
    Source::in_memory(SECTOR, data.to_vec(), bad)
}

/// An image file holding `data`, gone when the first part is dropped.
fn image(data: &[u8]) -> (tempfile::TempDir, Source) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("medium.img");
    std::fs::write(&path, data).expect("write the image");
    let source = Source::open(&path).expect("open the image");
    (dir, source)
}

#[test]
fn a_sector_is_a_power_of_two_that_disks_use() {
    for bytes in [512, 1024, 2048, 4096] {
        let size = SectorSize::new(bytes).expect("a size disks use");
        assert_eq!(size.get(), bytes);
    }
    for bytes in [0, 1, 256, 511, 513, 1536, 8192, u32::MAX] {
        assert_eq!(SectorSize::new(bytes), None, "{bytes}");
    }
}

#[test]
fn a_run_of_sectors_is_located_only_when_all_of_it_is_on_the_medium() {
    let size = SectorSize::new(4096).expect("a size disks use");
    let geometry = Geometry::new(size, 10 * 4096 + 4095);
    assert_eq!(geometry.sector_count(), 10);
    assert_eq!(geometry.capacity_bytes(), 10 * 4096);

    let locate = |start, sectors| geometry.locate(SectorRange::new(Lba::new(start), sectors));
    assert_eq!(locate(3, 1), Some(3 * 4096));
    assert_eq!(locate(3, 7), Some(3 * 4096));
    assert_eq!(locate(3, 8), None);
    assert_eq!(locate(u64::MAX / 2, 1), None);
    // An end past the last number there is does not wrap back into the medium.
    assert_eq!(SectorRange::new(Lba::new(u64::MAX), 1).end(), None);
    assert_eq!(locate(u64::MAX, 1), None);
    assert_eq!(locate(1, u64::MAX), None);
}

#[test]
fn sectors_come_from_where_they_were_asked_for() {
    let data = patterned(8);
    let mut medium = disk(&data, &[]);
    let mut buf = vec![0; 2 * BYTES];
    medium.read_at(Lba::new(3), &mut buf).expect("healthy");
    assert_eq!(buf, data[3 * BYTES..5 * BYTES]);

    // Past the end is refused, not cut short.
    let error = medium
        .read_at(Lba::new(7), &mut buf)
        .expect_err("the second sector is not there");
    assert_eq!(error.range(), SectorRange::new(Lba::new(7), 2));
}

#[test]
fn a_bad_sector_fails_the_reads_that_cover_it_and_no_other() {
    let mut medium = disk(&patterned(8), &[5]);
    let mut buf = vec![0; 4 * BYTES];
    let error = medium
        .read_at(Lba::new(4), &mut buf)
        .expect_err("one of the four is bad");
    assert_eq!(error.to_string(), "cannot read sectors 4..+4: bad sector");
    for neighbour in [4, 6] {
        medium
            .read_at(Lba::new(neighbour), &mut buf[..BYTES])
            .expect("its neighbours can be read");
    }
}

#[test]
fn a_bad_sector_is_an_error_by_byte_as_well_and_never_zeros() {
    let mut medium = disk(&patterned(4), &[2]);
    for (at, len) in [
        (2 * BYTES, BYTES),
        (2 * BYTES + 100, 8),
        (BYTES + 100, 2 * BYTES),
    ] {
        medium.seek(SeekFrom::Start(at as u64)).expect("seek");
        let error = medium
            .read_exact(&mut vec![0; len])
            .expect_err("part of it is on the bad sector");
        assert!(error.to_string().contains("bad sector"), "{error}");
    }
}

/// Reads `medium`, which holds `data`, at positions and lengths of every kind
/// a parser asks for.
fn reads_like(mut medium: Source, data: &[u8]) {
    let mut whole = Vec::new();
    medium.read_to_end(&mut whole).expect("read to the end");
    assert_eq!(whole, data);

    for at in [0, 1, BYTES - 1, BYTES, 777, 2 * BYTES, data.len() - 1] {
        for len in [1, 16, BYTES - 1, BYTES, BYTES + 1, 1000, 3 * BYTES] {
            let expected = &data[at..data.len().min(at + len)];
            medium.seek(SeekFrom::Start(at as u64)).expect("seek");
            let mut got = Vec::new();
            (&mut medium)
                .take(len as u64)
                .read_to_end(&mut got)
                .expect("read what is there");
            assert_eq!(got, expected, "{len} bytes at {at}");
        }
    }
}

#[test]
fn a_disk_reads_the_same_bytes_at_any_position_and_length() {
    let data = patterned(5);
    reads_like(disk(&data, &[]), &data);
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn an_image_reads_the_same_bytes_at_any_position_and_length() {
    let data = patterned(5);
    let (_dir, mut medium) = image(&data);
    let mut sector = [0; BYTES];
    medium.read_at(Lba::new(4), &mut sector).expect("healthy");
    assert_eq!(sector, data[4 * BYTES..]);
    medium
        .read_at(Lba::new(5), &mut sector)
        .expect_err("it has five sectors");
    reads_like(medium, &data);
}

/// Checks that no position can make `medium` do anything but read nothing.
///
/// Positions come from the medium itself, and a damaged structure can name any.
fn survives_any_position(mut medium: Source) {
    let capacity = medium.geometry().capacity_bytes();
    let past = medium.seek(SeekFrom::End(4096)).expect("past the end");
    assert_eq!(past, capacity + 4096);
    for position in [capacity, past, i64::MAX as u64 + 1, u64::MAX] {
        medium.seek(SeekFrom::Start(position)).expect("any at all");
        assert_eq!(medium.read(&mut [0; 16]).expect("nothing"), 0, "{position}");
    }
    medium.seek(SeekFrom::Start(0)).expect("seek");
    let error = medium.seek(SeekFrom::Current(-1)).expect_err("before zero");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert_eq!(medium.stream_position().expect("it did not move"), 0);
}

#[test]
fn a_position_past_the_end_of_a_disk_reads_nothing() {
    survives_any_position(disk(&patterned(2), &[]));
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn a_position_past_the_end_of_an_image_reads_nothing() {
    survives_any_position(image(&patterned(2)).1);
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn the_part_of_a_sector_an_image_ends_in_is_left_out_and_owned_up_to() {
    let mut data = patterned(3);
    data.extend([0xAB; BYTES / 2]);
    let (_dir, mut medium) = image(&data);
    assert_eq!(medium.class(), DeviceClass::ImageFile);
    assert_eq!(medium.geometry().sector_count(), 3);
    assert_eq!(medium.trailing_bytes(), BYTES as u64 / 2);
    let mut whole = Vec::new();
    medium.read_to_end(&mut whole).expect("read to the end");
    assert_eq!(whole, data[..3 * BYTES]);
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn what_is_neither_a_disk_nor_a_file_is_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let error = Source::open(dir.path()).expect_err("a directory is not a medium");
    assert_eq!(error.path(), dir.path());
    assert!(error.to_string().contains("neither"), "{error}");
    Source::open(dir.path().join("missing")).expect_err("nothing is there");

    #[cfg(unix)]
    {
        // Opening a pipe nobody writes to would wait for ever.
        let pipe = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.expect("mkfifo runs").success());
        Source::open(&pipe).expect_err("a pipe is not a medium");
    }
}

/// Copies `source` to the end, and returns the image and what was said of it.
fn copy(source: &mut Source) -> (Vec<u8>, Report) {
    let mut image = Cursor::new(Vec::new());
    let report = acquire::run(source, &mut image, &mut |_| {}, &|| false).expect("memory");
    (image.into_inner(), report)
}

#[test]
fn a_healthy_medium_is_copied_whole() {
    let data = patterned(300);
    let (image, report) = copy(&mut disk(&data, &[]));
    assert!(report.is_complete());
    assert_eq!(report.recovered_sectors(), 300);
    assert_eq!(image, data);
}

#[test]
fn bad_sectors_are_zeros_in_the_copy_and_listed_exactly() {
    // Two that touch, one in another step, and one in the last step, which is
    // shorter than the others.
    let data = patterned(300);
    let (image, report) = copy(&mut disk(&data, &[7, 8, 130, 299]));
    let run = |start, sectors| SectorRange::new(Lba::new(start), sectors);
    assert_eq!(report.unreadable(), [run(7, 2), run(130, 1), run(299, 1)]);
    assert_eq!(report.recovered_sectors(), 296);
    assert!(!report.is_complete());

    assert_eq!(image.len(), data.len());
    for (sector, (copied, original)) in image.chunks(BYTES).zip(data.chunks(BYTES)).enumerate() {
        if [7, 8, 130, 299].contains(&sector) {
            assert_eq!(copied, [0; BYTES], "{sector} holds its place with zeros");
        } else {
            assert_eq!(copied, original, "{sector} was read");
        }
    }
}

#[test]
fn both_passes_report_progress_up_to_their_own_total() {
    let mut medium = disk(&patterned(4_000), &[500, 2_000]);
    let (mut swept, mut refined) = (Vec::new(), Vec::new());
    let report = acquire::run(
        &mut medium,
        &mut Cursor::new(Vec::new()),
        &mut |progress| match progress {
            Progress::Swept { done, total } => swept.push((done, total)),
            Progress::Refined { done, total } => refined.push((done, total)),
        },
        &|| false,
    )
    .expect("memory");
    assert_eq!(report.unreadable().len(), 2);

    // The first counts the medium. The second counts the two steps that
    // failed, of 128 sectors each.
    assert_eq!(swept.last(), Some(&(4_000, 4_000)));
    assert_eq!(refined.last(), Some(&(256, 256)));
    // A medium of two billion sectors must not make two billion calls.
    assert!(swept.len() <= 201 && refined.len() <= 201);
}

#[test]
fn progress_does_not_wait_for_a_round_number_of_sectors() {
    // A disk whose size shares no factor with a step, which is most of them.
    let mut medium = disk(&patterned(4_001), &[]);
    let mut reports = Vec::new();
    acquire::run(
        &mut medium,
        &mut Cursor::new(Vec::new()),
        &mut |progress| reports.push(progress),
        &|| false,
    )
    .expect("memory");
    let steps = |total: u64| (1..=total / 128).map(|step| step * 128).chain([total]);
    let expected: Vec<Progress> = steps(4_001)
        .map(|done| Progress::Swept { done, total: 4_001 })
        .collect();
    assert_eq!(reports, expected);
}

#[test]
fn a_stopped_copy_tells_what_it_never_reached_from_what_the_medium_refused() {
    let mut medium = disk(&patterned(4096), &[3]);
    let reports = Cell::new(0);
    let mut image = Cursor::new(Vec::new());
    let report = acquire::run(
        &mut medium,
        &mut image,
        &mut |_| reports.set(reports.get() + 1),
        &|| reports.get() == 3,
    )
    .expect("memory");

    assert!(report.stopped_early() && !report.is_complete());
    // The step with the bad sector was never tried again, so nothing is known
    // to be damaged. It counts as not attempted.
    assert_eq!(report.unreadable(), []);
    let copied = image.into_inner().len() / BYTES;
    assert_eq!(report.recovered_sectors(), copied as u64 - 128);
    assert_eq!(
        report.recovered_sectors() + report.not_attempted(),
        report.sector_count()
    );
}

/// Asks the machine running the test, whatever it is, about its own disks.
///
/// Only what the system publishes is read: no disk is opened.
#[test]
#[cfg_attr(miri, ignore = "asks the running system")]
fn a_mounted_disk_is_recognised_as_the_one_its_files_are_on() {
    for disk in disks::list() {
        assert_eq!(disks::find(&disk.path), Some(disk.clone()));
        for mount in &disk.mounts {
            let answer = disks::overlap(&disk.path, &mount.target);
            assert!(
                matches!(answer, Overlap::Shared(_)),
                "{} holds {} and was not recognised: {answer:?}",
                disk.path.display(),
                mount.target.display()
            );
            // Nor does it matter that the directory is still to be created. A
            // target only an administrator may look into is not vouched for.
            let missing = mount.target.join("argos-recovered").join("today");
            assert_ne!(disks::overlap(&disk.path, &missing), Overlap::Apart);
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "resolves real paths")]
fn a_directory_still_to_be_created_resolves_inside_the_one_that_exists() {
    let dir = tempfile::tempdir().expect("temp dir");
    let real = std::fs::canonicalize(dir.path()).expect("resolve the temp dir");
    assert_eq!(
        disks::resolve(&dir.path().join("a").join("b")).expect("the parent exists"),
        real.join("a").join("b")
    );
    assert_eq!(disks::resolve(dir.path()).expect("it exists"), real);

    // A name alone is a directory beside the caller.
    let here = std::env::current_dir().expect("a working directory");
    assert_eq!(
        disks::resolve(Path::new("argos-recovered")).expect("the working directory exists"),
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
        disks::resolve(&real.join("near").join("out")).expect("the link leads somewhere"),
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
    disks::resolve(&climbing).expect_err("the path leaves the directory it was checked in");
}
