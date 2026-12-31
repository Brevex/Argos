//! What the crate promises from outside: the bytes it reads are the bytes of
//! the medium, damage is reported and never made up, and a copy says exactly
//! what is in it.

use std::collections::BTreeSet;
use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex};

use argos_device::acquire::{CopyMap, CopyPasses, CopyProgress, CopyStep, RegionState};
use argos_device::disks::{self, Overlap};
use argos_device::{DeviceClass, Geometry, Lba, SectorRange, SectorSize, Source};

const SECTOR: SectorSize = SectorSize::new(512).expect("a disk can have sectors this size");
const BYTES: usize = SECTOR.get() as usize;
const SECTOR_BYTES: u64 = SECTOR.get() as u64;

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
fn disk(data: &[u8], bad: &BTreeSet<u64>) -> Source {
    let bad = bad.clone();
    Source::in_memory(SECTOR, data.to_vec(), move |bytes| covers(&bad, &bytes))
}

/// Whether one of the sectors `bad` is among `bytes`.
fn covers(bad: &BTreeSet<u64>, bytes: &Range<u64>) -> bool {
    let sectors = bytes.start / SECTOR_BYTES..bytes.end.div_ceil(SECTOR_BYTES);
    bad.range(sectors).next().is_some()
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

    let locate =
        |start, sectors| geometry.byte_offset_of(SectorRange::new(Lba::new(start), sectors));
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
    let mut medium = disk(&data, &BTreeSet::new());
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
    let mut medium = disk(&patterned(8), &BTreeSet::from([5]));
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
    let mut medium = disk(&patterned(4), &BTreeSet::from([2]));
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
    reads_like(disk(&data, &BTreeSet::new()), &data);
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
    survives_any_position(disk(&patterned(2), &BTreeSet::new()));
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

/// What a disk was asked for, read by read, and whether that failed.
type Reads = Arc<Mutex<Vec<(Range<u64>, bool)>>>;

/// A disk holding `data`, on which a read fails when `fails` says so of its bytes, and what it
/// is asked for.
fn watched(
    data: &[u8],
    mut fails: impl FnMut(&Range<u64>) -> bool + Send + 'static,
) -> (Source, Reads) {
    let reads = Reads::default();
    let log = Arc::clone(&reads);
    let disk = Source::in_memory(SECTOR, data.to_vec(), move |bytes| {
        let failed = fails(&bytes);
        let mut log = log.lock().expect("no reader panics");
        log.push((bytes, failed));
        failed
    });
    (disk, reads)
}

/// An image for a copy of `data`, of which nothing was read yet.
fn blank(data: &[u8]) -> Cursor<Vec<u8>> {
    Cursor::new(vec![0; data.len()])
}

/// The passes of a copy of `disk` that begins.
fn begin(disk: Source, retries: u32) -> CopyPasses {
    let size = disk.geometry().capacity_bytes();
    CopyPasses::new(disk, CopyMap::new(size), retries)
}

/// Goes on with a copy until nothing is left to try, or its medium is gone.
///
/// On the way no pass may go back, or go over more than it has to.
fn finish(passes: &mut CopyPasses, image: &mut Cursor<Vec<u8>>) -> CopyStep {
    let mut last = None;
    loop {
        let progress = match passes.step(image).expect("memory") {
            CopyStep::Attempted(progress) => progress,
            end => return end,
        };
        let (kind, done, total) = match progress {
            CopyProgress::Swept { done, total } => (0, done, total),
            CopyProgress::Refined { done, total } => (1, done, total),
            CopyProgress::Retried { done, total } => (2, done, total),
        };
        assert!(done <= total, "{progress:?}");
        if let Some((kind_before, done_before, total_before)) = last {
            let is_same = kind == kind_before && done_before < total_before;
            assert!(kind >= kind_before, "{progress:?}");
            assert!(!is_same || done >= done_before, "{progress:?}");
        }
        last = Some((kind, done, total));
    }
}

/// Checks that `map` has as bad the sectors `bad` and as read all others, and that `image`
/// holds what `data` has there, and zeros in the place of what is bad.
fn assert_copied(map: &CopyMap, image: &[u8], data: &[u8], bad: &BTreeSet<u64>) {
    assert_eq!(map.size(), data.len() as u64);
    let held = image;
    for (run, state) in map.runs() {
        let sectors = run.start / SECTOR_BYTES..run.end / SECTOR_BYTES;
        let count = bad.range(sectors.clone()).count() as u64;
        let (from, to) = (offset(run.start), offset(run.end));
        match state {
            RegionState::Read => {
                assert_eq!(count, 0, "nothing of {sectors:?} was read");
                assert!(held[from..to] == data[from..to], "{sectors:?} differ");
            }
            RegionState::Bad => {
                assert_eq!(
                    count,
                    sectors.end - sectors.start,
                    "{sectors:?} are not all bad"
                );
                assert!(held[from..to].iter().all(|byte| *byte == 0), "{sectors:?}");
            }
            _ => panic!("{sectors:?} are {state:?} in the end"),
        }
    }
}

/// A position in what the test holds in memory.
fn offset(at: u64) -> usize {
    usize::try_from(at).expect("it is in memory")
}

/// Numbers that look drawn by chance, and are the same in every run.
struct Noise(u64);

impl Noise {
    fn below(&mut self, limit: u64) -> u64 {
        // The generator of Marsaglia, "Xorshift RNGs", 2003.
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }
}

#[test]
fn a_healthy_medium_is_copied_whole_in_large_steps() {
    // Two steps and a part of a third.
    let data = patterned(5_000);
    let (disk, reads) = watched(&data, |_| false);
    let mut passes = begin(disk, 3);
    let mut image = blank(&data);
    assert_eq!(finish(&mut passes, &mut image), CopyStep::Finished);
    assert_eq!(passes.step(&mut image).expect("memory"), CopyStep::Finished);

    assert_copied(passes.map(), image.get_ref(), &data, &BTreeSet::new());
    assert_eq!(passes.map().runs().count(), 1);
    assert_eq!(passes.map().unresolved_bytes(), 0);
    assert_eq!(reads.lock().expect("no reader panics").len(), 3);
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_copy_has_every_sector_that_reads_and_names_every_one_that_does_not() {
    const SECTORS: u64 = 12_000;
    let data = patterned(offset(SECTORS));
    let mut noise = Noise(2008);
    for round in 0..150 {
        // Single sectors, scratches and dead stretches, and at times the first or the last of
        // the medium.
        let mut bad = BTreeSet::new();
        for _ in 0..noise.below(6) {
            let most = [2, 40, 4_000][offset(noise.below(3))];
            let len = 1 + noise.below(most);
            let start = [0, SECTORS - len, noise.below(SECTORS - len)][offset(noise.below(3))];
            bad.extend(start..start + len);
        }
        let mut passes = begin(disk(&data, &bad), u32::from(round % 3 == 0));
        let mut image = blank(&data);
        assert_eq!(
            finish(&mut passes, &mut image),
            CopyStep::Finished,
            "round {round}"
        );
        assert_copied(passes.map(), image.get_ref(), &data, &bad);
    }
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn all_that_reads_is_read_before_a_dead_stretch_is_searched() {
    // What a dead head leaves: stretches of eight megabytes that a disk refuses, however they
    // are asked for.
    const DEAD: [Range<u64>; 3] = [20_000..36_384, 60_001..76_385, 110_000..126_384];
    let data = patterned(131_072);
    let bad: BTreeSet<u64> = DEAD.into_iter().flatten().collect();
    let healthy = data.len() as u64 - bad.len() as u64 * SECTOR_BYTES;
    let refused = bad.clone();
    let (disk, reads) = watched(&data, move |bytes| covers(&refused, bytes));
    let mut passes = begin(disk, 3);
    let mut image = blank(&data);
    while passes.map().bytes_in(RegionState::Read) < healthy {
        let step = passes.step(&mut image).expect("memory");
        assert!(matches!(step, CopyStep::Attempted(_)), "{step:?}");
    }
    let failed = reads
        .lock()
        .expect("no reader panics")
        .iter()
        .filter(|(_, failed)| *failed)
        .count();
    // A few to get over each stretch and one for each of its sides, where a sector at a time
    // would be sixteen thousand.
    assert!(failed <= 12 * DEAD.len(), "{failed} reads failed");
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_copy_goes_on_from_its_map_and_reads_nothing_twice() {
    let data = patterned(9_000);
    let bad: BTreeSet<u64> = [7, 8, 3_000, 8_999]
        .into_iter()
        .chain(4_100..4_400)
        .collect();
    let mut map = CopyMap::new(data.len() as u64);
    let mut image = blank(&data);
    let mut read = BTreeSet::new();
    loop {
        // Every copy ends after one step, and leaves nothing but the text of its map.
        let refused = bad.clone();
        let (disk, reads) = watched(&data, move |bytes| covers(&refused, bytes));
        let mut passes = CopyPasses::new(disk, map, 0);
        let step = passes.step(&mut image).expect("memory");
        map = passes
            .map()
            .to_string()
            .parse()
            .expect("what it wrote itself");
        assert_eq!(map, *passes.map());
        for (bytes, failed) in reads.lock().expect("no reader panics").iter() {
            let mut sectors = bytes.start / SECTOR_BYTES..bytes.end / SECTOR_BYTES;
            assert!(
                *failed || sectors.all(|sector| read.insert(sector)),
                "{bytes:?}"
            );
        }
        if step == CopyStep::Finished {
            break;
        }
    }
    assert_copied(&map, image.get_ref(), &data, &bad);
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_bad_sector_is_tried_as_often_as_asked_for_and_every_time_from_the_other_side() {
    let data = patterned(5_000);
    // Of three bad sectors the first reads at its third try, after which it is left alone.
    let mut tries = 0;
    let (disk, reads) = watched(&data, move |bytes| {
        if *bytes == (40 * SECTOR_BYTES..41 * SECTOR_BYTES) {
            tries += 1;
            return tries < 3;
        }
        covers(&BTreeSet::from([40, 41, 4_900]), bytes)
    });
    let mut passes = begin(disk, 3);
    let mut image = blank(&data);
    assert_eq!(finish(&mut passes, &mut image), CopyStep::Finished);
    assert_copied(
        passes.map(),
        image.get_ref(),
        &data,
        &BTreeSet::from([41, 4_900]),
    );

    let reads = reads.lock().expect("no reader panics");
    let sectors: Vec<u64> = reads
        .iter()
        .map(|(bytes, _)| bytes.start / SECTOR_BYTES)
        .collect();
    let again = [4_900, 41, 40, 40, 41, 4_900, 4_900, 41];
    assert_eq!(sectors[sectors.len() - again.len()..], again);
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_medium_that_drops_out_says_nothing_about_what_it_did_not_give() {
    let data = patterned(20_000);
    let mut asked = 0;
    let (disk, reads) = watched(&data, move |bytes| {
        asked += 1;
        asked > 4 || covers(&BTreeSet::from([2_100]), bytes)
    });
    let mut passes = begin(disk, 3);
    let mut image = blank(&data);
    assert_eq!(finish(&mut passes, &mut image), CopyStep::MediumLost);
    let map = passes.map().clone();
    // Of the four steps that it answered the second failed, and that is all it is blamed for.
    assert!(map.bytes_in(RegionState::Read) > 2 << 20, "{map}");
    assert_eq!(map.bytes_in(RegionState::Untrimmed), 1 << 20);
    assert_eq!(
        map.bytes_in(RegionState::Unscraped) + map.bytes_in(RegionState::Bad),
        0
    );
    assert!(reads.lock().expect("no reader panics").len() < 20);

    // Connected again, it is asked for all of it.
    let mut passes = CopyPasses::new(self::disk(&data, &BTreeSet::from([2_100])), map, 0);
    assert!(passes.matches_image(&mut image).expect("memory"));
    assert_eq!(finish(&mut passes, &mut image), CopyStep::Finished);
    assert_copied(
        passes.map(),
        image.get_ref(),
        &data,
        &BTreeSet::from([2_100]),
    );
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_medium_that_gives_nothing_at_all_is_not_asked_for_every_sector() {
    let (disk, reads) = watched(&patterned(100_000), |_| true);
    let mut passes = begin(disk, 3);
    assert_eq!(finish(&mut passes, &mut blank(&[])), CopyStep::MediumLost);
    assert_eq!(passes.map().bytes_in(RegionState::Read), 0);
    let asked = reads.lock().expect("no reader panics").len();
    assert!(asked < 100, "{asked} reads of a medium that never answered");
}

#[test]
fn sectors_that_fail_together_are_tried_together() {
    // What disks have sold since about 2011: eight sectors in one, each with an address.
    const BAD: Range<u64> = 800..816;
    let data = patterned(5_000);
    let (disk, reads) = watched(&data, |bytes| {
        bytes.start < BAD.end * SECTOR_BYTES && BAD.start * SECTOR_BYTES < bytes.end
    });
    let physical = SectorSize::new(4096).expect("a size disks use");
    let mut passes = begin(disk.with_physical_sector(physical), 0);
    let mut image = blank(&data);
    assert_eq!(finish(&mut passes, &mut image), CopyStep::Finished);
    assert_copied(passes.map(), image.get_ref(), &data, &BAD.collect());
    let failed = reads
        .lock()
        .expect("no reader panics")
        .iter()
        .filter(|(_, failed)| *failed)
        .count();
    assert_eq!(failed, 3, "the step, and each of the two that are bad");
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_copy_does_not_go_on_with_another_medium() {
    let data = patterned(8_000);
    let agrees = |medium: &[u8], bad: &BTreeSet<u64>, held: &[u8]| {
        // Two parts of the medium were read, and nothing says what the image has elsewhere.
        let map = "0x0 ? 1\n 0x0 0x100000 +\n 0x100000 0x100000 *\n 0x200000 0x1E8000 +";
        let mut passes = CopyPasses::new(disk(medium, bad), map.parse().expect("a map"), 0);
        let mut held = held.to_vec();
        held[0x10_0000..0x20_0000].fill(0);
        passes
            .matches_image(&mut Cursor::new(held))
            .expect("memory")
    };
    let healthy = BTreeSet::new();
    assert!(agrees(&data, &healthy, &data));
    assert!(agrees(&vec![0; data.len()], &healthy, &vec![0; data.len()]));

    // One of the same size, with zeros where the other has them.
    let mut other = vec![0; data.len()];
    other[..BYTES].fill(0xAB);
    assert!(!agrees(&other, &healthy, &data));
    assert!(!agrees(&other, &healthy, &vec![0; data.len()]));

    // The same, which was written to since, and is failing.
    let mut used = data.clone();
    used[..0x4_0000].fill(0xAB);
    assert!(agrees(&used, &(3_000..7_000).collect(), &data));
    // It gives nothing any more, so nothing shows that it is the same.
    assert!(!agrees(&data, &(0..8_000).collect(), &data));

    // An image that ends before what the map has as read is not the one.
    let map = "0x0 ? 1\n 0x0 0x3E8000 +".parse().expect("a map");
    let mut passes = CopyPasses::new(disk(&data, &healthy), map, 0);
    let short = data[..0x30_0000].to_vec();
    passes
        .matches_image(&mut Cursor::new(short))
        .expect_err("it is not all there");
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn what_a_copy_did_not_read_is_an_error_in_its_image_and_never_zeros() {
    let data = patterned(8);
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("copy.img");
    // The copy ended before the last sector, and has zeros for what it did not get in front.
    let mut held = data[..7 * BYTES].to_vec();
    held[2 * BYTES..4 * BYTES].fill(0);
    std::fs::write(&path, &held).expect("write the image");
    let map =
        "0xE00 * 1\n 0x000 0x400 +\n 0x400 0x200 -\n 0x600 0x200 /\n 0x800 0x600 +\n 0xE00 0x200 ?";
    let mut image = Source::open_copy(&path, &map.parse().expect("a map")).expect("open it");
    assert_eq!(image.class(), DeviceClass::ImageFile);
    assert_eq!(image.geometry().sector_count(), 8);

    let missing = [2 * BYTES..4 * BYTES, 7 * BYTES..8 * BYTES];
    for at in 0..data.len() {
        for len in [1, 511, 512, 2_000] {
            image.seek(SeekFrom::Start(at as u64)).expect("seek");
            let mut got = Vec::new();
            let read = (&mut image).take(len).read_to_end(&mut got);
            let until = missing
                .iter()
                .find(|run| at < run.end)
                .map_or(data.len(), |run| run.start);
            let wanted = &data[at..until.max(at).min(at + offset(len))];
            assert_eq!(got, wanted, "{len} bytes at {at}");
            assert_eq!(
                read.is_ok(),
                wanted.len() as u64 == len,
                "{len} bytes at {at}"
            );
        }
    }
    for sector in 0..8 {
        let read = image.read_at(Lba::new(sector), &mut [0; BYTES]);
        assert_eq!(
            read.is_ok(),
            ![2, 3, 7].contains(&sector),
            "sector {sector}"
        );
    }

    // The map of a larger copy, of which this file cannot be the image.
    let map = "0x0 + 1\n 0x0 0x1000 +".parse().expect("a map");
    let error = Source::open_copy(&path, &map).expect_err("it ends before that");
    assert!(error.to_string().contains("3584 bytes"), "{error}");
}

/// What `ddrescue` 1.30 wrote of a file with three bad sectors, but for the names in it.
const MAPFILE: &str = "\
# Mapfile. Created by GNU ddrescue version 1.30
# Command line: ddrescue -r3 medium.img copy.img copy.map
# Start time:   2026-12-27 18:22:23
# Current time: 2026-12-27 18:22:23
# Finished
# current_pos  current_status  current_pass
0x00004200     +               1
#      pos        size  status
0x00000000  0x00004000  +
0x00004000  0x00000600  -
0x00004600  0x00044DE0  +
";

#[test]
fn a_map_of_ddrescue_says_the_same_here_and_there() {
    let map: CopyMap = MAPFILE.parse().expect("it is a map");
    let runs: Vec<_> = map.runs().collect();
    let expected = [
        (0..0x4000, RegionState::Read),
        (0x4000..0x4600, RegionState::Bad),
        (0x4600..0x4_93E0, RegionState::Read),
    ];
    assert_eq!(runs, expected);
    // Only what is behind the comments is for a program to read, and it is the same text.
    let is_comment = |line: &&str| line.starts_with('#');
    let lines = |text: &str| -> Vec<String> {
        text.lines()
            .skip_while(is_comment)
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(lines(&map.to_string()), lines(MAPFILE));

    // Older versions name no pass, and a person may write the numbers as they like.
    let written = "512 *  # trimming\n 0 01000 +\n 0x200 0X200 *\n1024 1 /";
    let map: CopyMap = written.parse().expect("it is a map");
    let expected = [
        (0..512, RegionState::Read),
        (512..1024, RegionState::Untrimmed),
        (1024..1025, RegionState::Unscraped),
    ];
    assert_eq!(map.runs().collect::<Vec<_>>(), expected);
    assert_eq!(map.unresolved_bytes(), 513);
    // Of a copy of a part, nothing says what lies before it.
    let part: CopyMap = "0 ? 1\n 0x400 0x200 +".parse().expect("it is a map");
    assert_eq!(part.bytes_in(RegionState::Untried), 0x400);
}

#[test]
fn a_map_says_how_large_the_medium_is_and_what_of_it_is_bad() {
    let text = "
        # current_pos  current_status  current_pass
        0x3000         +               1
        #  pos   size  status
        0x0000  0x2000  +
        0x2000  0x1000  -
    ";
    let map: CopyMap = text.parse().expect("it is a map");
    assert_eq!(map.size(), 0x3000);
    assert_eq!(map.bytes_in(RegionState::Bad), 0x1000);
}

#[test]
fn a_text_that_is_not_the_map_of_a_copy_is_refused_at_its_line() {
    let refused = |text: &str| {
        let error = text.parse::<CopyMap>().expect_err(text);
        error.to_string()
    };
    for (text, line) in [
        // A gap, an overlap, no bytes, too many, a state nobody knows, a sign.
        ("0 + 1\n 0 512 +\n 1024 512 +", 3),
        ("0 + 1\n 0 512 +\n 0 512 +", 3),
        ("0 + 1\n 0 0 +", 2),
        ("0 + 1\n 0 512 +\n 512 0xFFFFFFFFFFFFFFFF +", 3),
        ("0 + 1\n 0 512 x", 2),
        ("0 + 1\n 0 +512 +", 2),
        ("0 + 1\n 0 512", 2),
        ("# nothing\n 0 512 +", 2),
        // What was filled in later is marked as what was read.
        ("0 F 1\n 0 512 +", 1),
    ] {
        let said = refused(text);
        assert!(said.contains(&format!("line {line}:")), "{text:?}: {said}");
    }
    assert!(refused("").contains("how far"));
}

#[test]
fn a_map_of_a_medium_of_another_size_keeps_what_it_can_say() {
    let map: CopyMap = "0 ? 1\n 0 1024 +\n 1024 512 -".parse().expect("a map");
    let larger = map.clone().resized(4096).expect("a larger medium");
    assert_eq!(larger.size(), 4096);
    assert_eq!(
        larger.runs().last(),
        Some((1536..4096, RegionState::Untried))
    );
    let smaller = map
        .clone()
        .resized(1024)
        .expect("nothing that was read is lost");
    assert_eq!(
        smaller.runs().collect::<Vec<_>>(),
        [(0..1024, RegionState::Read)]
    );
    assert_eq!(smaller.bytes_in(RegionState::Bad), 0);
    assert_eq!(map.resized(1023), None);
}

/// Checks what holds of any map, whatever text it was read from.
fn is_sound(map: &CopyMap) {
    let mut end = 0;
    let mut last = None;
    for (run, state) in map.runs() {
        assert!(
            run.start == end && run.start < run.end,
            "{run:?} behind {end}"
        );
        assert_ne!(last, Some(state), "{run:?} is as what lies before it");
        (end, last) = (run.end, Some(state));
    }
    assert_eq!(end, map.size());
    let states = [RegionState::Read, RegionState::Bad];
    let settled: u64 = states.into_iter().map(|state| map.bytes_in(state)).sum();
    assert_eq!(settled + map.unresolved_bytes(), map.size());
    let again: CopyMap = map.to_string().parse().expect("what it wrote itself");
    assert_eq!(again, *map);
}

#[test]
fn no_text_makes_a_map_that_contradicts_itself() {
    let read = |map: &CopyMap| -> Vec<Range<u64>> {
        let runs = map.runs().filter(|(_, state)| *state == RegionState::Read);
        runs.map(|(run, _)| run).collect()
    };
    let whole: CopyMap = MAPFILE.parse().expect("it is a map");

    // Cut anywhere, it never has more as read than it had.
    for end in 0..=MAPFILE.len() {
        if let Ok(map) = MAPFILE[..end].parse::<CopyMap>() {
            is_sound(&map);
            for run in read(&map) {
                assert!(read(&whole).contains(&run), "{run:?} when it ends at {end}");
            }
        }
    }

    // With any word another one, any line gone, twice there or in another place, and several of
    // these at once.
    let words = [
        "0",
        "0x",
        "00",
        "1",
        "512",
        "0x4000",
        "0x7FFFFFFFFFFFFFFF",
        "0xFFFFFFFFFFFFFFFF",
        "18446744073709551616",
        "-1",
        "+",
        "-",
        "?",
        "*",
        "/",
        "%",
        "F",
        "G",
        "#",
        "é",
        "",
    ];
    let mut noise = Noise(1980);
    for _ in 0..if cfg!(miri) { 60 } else { 60_000 } {
        let mut lines: Vec<Vec<&str>> = MAPFILE
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| line.split_whitespace().collect())
            .collect();
        for _ in 0..=noise.below(3) {
            let at = offset(noise.below(lines.len() as u64));
            match noise.below(5) {
                0 if lines.len() > 1 => drop(lines.remove(at)),
                1 => lines.insert(at, lines[at].clone()),
                2 => lines.swap(at, 0),
                _ => {
                    let word = offset(noise.below(lines[at].len() as u64));
                    lines[at][word] = words[offset(noise.below(words.len() as u64))];
                }
            }
        }
        let text: Vec<String> = lines.iter().map(|line| line.join(" ")).collect();
        if let Ok(map) = text.join("\n").parse::<CopyMap>() {
            is_sound(&map);
        }
    }
}

/// Asks the machine running the test, whatever it is, about its own disks.
///
/// Only what the system publishes is read: no disk is opened.
#[test]
#[cfg_attr(miri, ignore = "asks the running system")]
fn a_mounted_disk_is_recognised_as_the_one_its_files_are_on() {
    for disk in disks::list() {
        assert_eq!(disks::mounts(&disk.path), disk.mounts);
        for mount in &disk.mounts {
            let answer = disks::overlap(&disk.path, &mount.target);
            assert!(
                matches!(answer, Overlap::SharedDisk(_)),
                "{} holds {} and was not recognised: {answer:?}",
                disk.path.display(),
                mount.target.display()
            );
            // Nor does it matter that the directory is still to be created. A
            // target only an administrator may look into is not vouched for.
            let missing = mount.target.join("argos-recovered").join("today");
            assert_ne!(disks::overlap(&disk.path, &missing), Overlap::Separate);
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

/// No write path to a source medium exists, checked rather than reviewed.
///
/// [`Source`](argos_device::Source) can be read and nothing else, so a *caller*
/// cannot change a medium and the compiler is what says so. That leaves this
/// crate itself, which is where a disk is opened. It opens one in three places,
/// all read-only, and nothing would fail if a fourth were not.
///
/// So this reads the crate's own sources and refuses the spellings that grant
/// write access. It is a floor rather than a proof: a raw `libc::open` handed a
/// flag computed at run time would pass it. What it covers is every way the
/// three opens are written, which is how a fourth would be.
///
/// The image a copy is written to is opened by the program, which is why this
/// crate can be held to zero rather than to a list of exceptions.
mod read_only {
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Spellings that grant write access, and what each would do to a medium.
    ///
    /// Comment lines are exempt: a doc comment that says a handle is never opened
    /// `GENERIC_WRITE` is the guarantee being described, not a breach of it. So is
    /// a file's test module, which plants its fixtures and is in no program. That
    /// it comes last is a lint (`clippy::items_after_test_module`), so nothing
    /// that ships can hide behind it.
    const FORBIDDEN: &[(&str, &str)] = &[
        (".write(true)", "opens a file for writing"),
        (".append(true)", "opens a file for appending"),
        (".create(true)", "creates a file, and grants write to do it"),
        (".create_new(", "creates a file, and grants write to do it"),
        (".truncate(true)", "empties a file"),
        ("File::create", "creates or truncates a file"),
        ("O_RDWR", "opens a descriptor for reading and writing"),
        ("O_WRONLY", "opens a descriptor for writing"),
        ("O_TRUNC", "empties a file on open"),
        ("GENERIC_WRITE", "opens a Windows handle for writing"),
        ("FILE_WRITE_DATA", "grants write access to a Windows handle"),
        ("fs::write", "replaces a file's contents"),
        ("fs::remove", "deletes a file or directory"),
        ("fs::create_dir", "creates a directory"),
    ];

    /// How the test module at the end of a file starts.
    const TEST_MODULE: [&str; 2] = ["#[cfg(test)]", "mod tests {"];

    /// Every `.rs` file under `dir`, recursively.
    fn sources(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let entries = fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("reading {} failed: {e}", dir.display()))
            .map(|e| e.expect("reading a directory entry").path());
        for path in entries {
            if path.is_dir() {
                found.extend(sources(&path));
            } else if path.extension().is_some_and(|e| e == "rs") {
                found.push(path);
            }
        }
        found
    }

    #[test]
    #[cfg_attr(miri, ignore = "reads the crate's own source files")]
    fn no_open_in_this_crate_asks_for_write_access() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let files = sources(&src);
        assert!(
            !files.is_empty(),
            "found no sources under {} — this check would pass vacuously",
            src.display()
        );

        let mut breaches = Vec::new();
        for file in &files {
            let text = fs::read_to_string(file)
                .unwrap_or_else(|e| panic!("reading {} failed: {e}", file.display()));
            let lines: Vec<&str> = text.lines().collect();
            let shipped = lines.windows(2).position(|pair| pair == TEST_MODULE);
            for (number, line) in lines
                .iter()
                .enumerate()
                .take(shipped.unwrap_or(lines.len()))
            {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                for (token, effect) in FORBIDDEN {
                    if line.contains(token) {
                        breaches.push(format!(
                            "{}:{}: `{token}` {effect}\n    {}",
                            file.display(),
                            number + 1,
                            line.trim()
                        ));
                    }
                }
            }
        }

        assert!(
            breaches.is_empty(),
            "{} line(s) in {} source files of this crate ask an operating system \
             for write access. No write path to a source medium may exist: devices are \
             opened read-only at the lowest layer, and this crate is that layer. \
             If a write is genuinely needed here, it belongs to the binary — the \
             acquisition destination is written there for this reason.\n\n{}",
            breaches.len(),
            files.len(),
            breaches.join("\n")
        );
    }
}
