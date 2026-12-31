use std::collections::BTreeSet;
use std::fs;
use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use argos_device::acquire::{CopyMap, CopyPasses, CopyProgress, CopyStep, RegionState};
use argos_device::disks::{self, Overlap};
use argos_device::{DeviceClass, Geometry, Lba, SectorRange, SectorSize, Source};
use tempfile::TempDir;

const SECTOR: SectorSize = SectorSize::new(512).expect("a disk can have sectors this size");
const SECTOR_LEN: usize = SECTOR.get() as usize;
const SECTOR_BYTES: u64 = SECTOR.get() as u64;

const PHYSICAL_SECTOR: SectorSize = SectorSize::new(4096).expect("a size disks use");

const NOTHING_IS_BAD: BTreeSet<u64> = BTreeSet::new();

fn distinct_sectors(count: usize) -> Vec<u8> {
    let ramp: Vec<u8> = (0..=u8::MAX).cycle().take(256 + SECTOR_LEN).collect();
    let sectors: Vec<&[u8]> = (0..count)
        .map(|sector| &ramp[sector * 31 % 256..][..SECTOR_LEN])
        .collect();
    sectors.concat()
}

fn sectors_of(bytes: &Range<u64>) -> Range<u64> {
    bytes.start / SECTOR_BYTES..bytes.end.div_ceil(SECTOR_BYTES)
}

fn has_bad_sector(bytes: &Range<u64>, bad: &BTreeSet<u64>) -> bool {
    bad.range(sectors_of(bytes)).next().is_some()
}

fn disk(data: &[u8], bad: &BTreeSet<u64>) -> Source {
    let bad = bad.clone();
    Source::in_memory(SECTOR, data.to_vec(), move |bytes| {
        has_bad_sector(&bytes, &bad)
    })
}

fn image_file(data: &[u8]) -> (TempDir, Source) {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let path = folder.path().join("medium.img");
    fs::write(&path, data).expect("room for the image");
    let source = Source::open(&path).expect("an image that opens");
    (folder, source)
}

fn to_usize(at: u64) -> usize {
    usize::try_from(at).expect("it is in memory")
}

fn parse(text: &str) -> CopyMap {
    text.parse()
        .unwrap_or_else(|error| panic!("{text}: {error}"))
}

struct Xorshift(u64);

impl Xorshift {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }

    fn choose<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[to_usize(self.below(choices.len() as u64))]
    }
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
    let geometry = Geometry::new(PHYSICAL_SECTOR, 10 * 4096 + 4095);
    assert_eq!(geometry.sector_count(), 10);
    assert_eq!(geometry.capacity_bytes(), 10 * 4096);

    for (start, sectors, offset) in [
        (3, 1, Some(3 * 4096)),
        (3, 7, Some(3 * 4096)),
        (3, 8, None),
        (u64::MAX / 2, 1, None),
        (u64::MAX, 1, None),
        (1, u64::MAX, None),
    ] {
        let run = SectorRange::new(Lba::new(start), sectors);
        assert_eq!(geometry.byte_offset_of(run), offset, "{run:?}");
    }
    let behind_the_last_number = SectorRange::new(Lba::new(u64::MAX), 1).end();
    assert_eq!(behind_the_last_number, None);
}

#[test]
fn sectors_come_from_where_they_were_asked_for() {
    let data = distinct_sectors(8);
    let mut medium = disk(&data, &NOTHING_IS_BAD);
    let mut two_sectors = vec![0; 2 * SECTOR_LEN];

    medium
        .read_at(Lba::new(3), &mut two_sectors)
        .expect("healthy");
    assert_eq!(two_sectors, data[3 * SECTOR_LEN..5 * SECTOR_LEN]);

    let error = medium
        .read_at(Lba::new(7), &mut two_sectors)
        .expect_err("the second sector is not there");
    assert_eq!(error.range(), SectorRange::new(Lba::new(7), 2));
}

#[test]
fn a_bad_sector_fails_the_reads_that_cover_it_and_no_other() {
    let mut medium = disk(&distinct_sectors(8), &BTreeSet::from([5]));
    let mut four_sectors = vec![0; 4 * SECTOR_LEN];

    let error = medium
        .read_at(Lba::new(4), &mut four_sectors)
        .expect_err("one of the four is bad");
    assert_eq!(error.to_string(), "cannot read sectors 4..+4: bad sector");
    for neighbour in [4, 6] {
        medium
            .read_at(Lba::new(neighbour), &mut four_sectors[..SECTOR_LEN])
            .expect("its neighbours can be read");
    }
}

#[test]
fn a_bad_sector_is_an_error_by_byte_as_well_and_never_zeros() {
    let mut medium = disk(&distinct_sectors(4), &BTreeSet::from([2]));
    for (at, len) in [
        (2 * SECTOR_BYTES, SECTOR_LEN),
        (2 * SECTOR_BYTES + 100, 8),
        (SECTOR_BYTES + 100, 2 * SECTOR_LEN),
    ] {
        medium.seek(SeekFrom::Start(at)).expect("seek");
        let error = medium
            .read_exact(&mut vec![0; len])
            .expect_err("part of it is on the bad sector");
        assert!(error.to_string().contains("bad sector"), "{error}");
    }
}

fn read_up_to(medium: &mut Source, at: usize, len: u64) -> (Vec<u8>, bool) {
    medium.seek(SeekFrom::Start(at as u64)).expect("seek");
    let mut read = Vec::new();
    let ended_well = medium.take(len).read_to_end(&mut read).is_ok();
    (read, ended_well)
}

fn assert_reads_like(mut medium: Source, data: &[u8]) {
    let mut whole = Vec::new();
    medium.read_to_end(&mut whole).expect("read to the end");
    assert_eq!(whole, data);

    let last_byte = data.len() - 1;
    for at in [0, 1, 511, 512, 777, 1024, last_byte] {
        for len in [1, 16, 511, 512, 513, 1000, 1536] {
            let behind = data.len().min(at + to_usize(len));
            let expected = (data[at..behind].to_vec(), true);
            assert_eq!(read_up_to(&mut medium, at, len), expected, "{len} at {at}");
        }
    }
}

#[test]
fn a_disk_reads_the_same_bytes_at_any_position_and_length() {
    let data = distinct_sectors(5);
    assert_reads_like(disk(&data, &NOTHING_IS_BAD), &data);
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn an_image_reads_the_same_bytes_at_any_position_and_length() {
    let data = distinct_sectors(5);
    let (_folder, mut medium) = image_file(&data);
    let mut sector = [0; SECTOR_LEN];
    medium.read_at(Lba::new(4), &mut sector).expect("healthy");
    assert_eq!(sector, data[4 * SECTOR_LEN..]);
    medium
        .read_at(Lba::new(5), &mut sector)
        .expect_err("it has five sectors");
    assert_reads_like(medium, &data);
}

fn assert_no_position_does_anything_but_read_nothing(mut medium: Source) {
    let capacity = medium.geometry().capacity_bytes();
    let past_the_end = medium.seek(SeekFrom::End(4096)).expect("past the end");
    assert_eq!(past_the_end, capacity + 4096);
    for position in [capacity, past_the_end, i64::MAX as u64 + 1, u64::MAX] {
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
    let medium = disk(&distinct_sectors(2), &NOTHING_IS_BAD);
    assert_no_position_does_anything_but_read_nothing(medium);
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn a_position_past_the_end_of_an_image_reads_nothing() {
    let (_folder, medium) = image_file(&distinct_sectors(2));
    assert_no_position_does_anything_but_read_nothing(medium);
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn the_part_of_a_sector_an_image_ends_in_is_left_out_and_owned_up_to() {
    let mut data = distinct_sectors(3);
    data.extend([0xAB; SECTOR_LEN / 2]);
    let (_folder, mut medium) = image_file(&data);
    assert_eq!(medium.class(), DeviceClass::ImageFile);
    assert_eq!(medium.geometry().sector_count(), 3);
    assert_eq!(medium.trailing_bytes(), SECTOR_BYTES / 2);
    let mut whole = Vec::new();
    medium.read_to_end(&mut whole).expect("read to the end");
    assert_eq!(whole, data[..3 * SECTOR_LEN]);
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn what_is_neither_a_disk_nor_a_file_is_refused() {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let error = Source::open(folder.path()).expect_err("a folder is not a medium");
    assert_eq!(error.path(), folder.path());
    assert!(error.to_string().contains("neither"), "{error}");
    Source::open(folder.path().join("missing")).expect_err("nothing is there");
}

#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn a_pipe_that_nobody_writes_to_is_refused_without_waiting() {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let pipe = folder.path().join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.expect("mkfifo runs").success());
    Source::open(&pipe).expect_err("a pipe is not a medium");
}

#[derive(Clone)]
struct ReadAttempt {
    bytes: Range<u64>,
    failed: bool,
}

#[derive(Clone, Default)]
struct ReadLog(Arc<Mutex<Vec<ReadAttempt>>>);

impl ReadLog {
    fn note(&self, attempt: ReadAttempt) {
        self.0.lock().expect("no reader panics").push(attempt);
    }

    fn attempts(&self) -> Vec<ReadAttempt> {
        self.0.lock().expect("no reader panics").clone()
    }

    fn failed_count(&self) -> usize {
        self.attempts().iter().filter(|read| read.failed).count()
    }
}

fn watched_disk(
    data: &[u8],
    mut fails: impl FnMut(&Range<u64>) -> bool + Send + 'static,
) -> (Source, ReadLog) {
    let log = ReadLog::default();
    let of_the_disk = log.clone();
    let disk = Source::in_memory(SECTOR, data.to_vec(), move |bytes| {
        let failed = fails(&bytes);
        of_the_disk.note(ReadAttempt { bytes, failed });
        failed
    });
    (disk, log)
}

fn watched_disk_with(data: &[u8], bad: &BTreeSet<u64>) -> (Source, ReadLog) {
    let bad = bad.clone();
    watched_disk(data, move |bytes| has_bad_sector(bytes, &bad))
}

struct CopyInMemory {
    passes: CopyPasses,
    image: Cursor<Vec<u8>>,
}

impl CopyInMemory {
    fn of(disk: Source, retries: u32) -> Self {
        let size = disk.geometry().capacity_bytes();
        let image = vec![0; to_usize(size)];
        Self::go_on(disk, CopyMap::new(size), retries, image)
    }

    fn go_on(disk: Source, map: CopyMap, retries: u32, image: Vec<u8>) -> Self {
        Self {
            passes: CopyPasses::new(disk, map, retries),
            image: Cursor::new(image),
        }
    }

    fn step(&mut self) -> CopyStep {
        self.passes.step(&mut self.image).expect("memory")
    }

    fn finish(&mut self) -> CopyStep {
        let mut earlier = None;
        loop {
            let progress = match self.step() {
                CopyStep::Attempted(progress) => progress,
                end => return end,
            };
            assert_goes_forward(earlier, progress);
            earlier = Some(progress);
        }
    }

    fn matches_its_image(&mut self) -> std::io::Result<bool> {
        self.passes.matches_image(&mut self.image)
    }

    fn bytes_in(&self, state: RegionState) -> u64 {
        self.passes.map().bytes_in(state)
    }

    fn assert_has_all_but(&self, bad: &BTreeSet<u64>, data: &[u8]) {
        let map = self.passes.map();
        let image = self.image.get_ref();
        assert_eq!(map.size(), data.len() as u64);
        for (bytes, state) in map.runs() {
            let sectors = sectors_of(&bytes);
            let count = bad.range(sectors.clone()).count() as u64;
            let bytes = to_usize(bytes.start)..to_usize(bytes.end);
            let copied = &image[bytes.clone()];
            match state {
                RegionState::Read => {
                    assert_eq!(count, 0, "nothing of {sectors:?} was read");
                    assert!(*copied == data[bytes], "{sectors:?} differ");
                }
                RegionState::Bad => {
                    let all = sectors.end - sectors.start;
                    assert_eq!(count, all, "{sectors:?} are not all bad");
                    assert!(copied.iter().all(|byte| *byte == 0), "{sectors:?}");
                }
                _ => panic!("{sectors:?} are {state:?} in the end"),
            }
        }
    }
}

fn assert_goes_forward(earlier: Option<CopyProgress>, later: CopyProgress) {
    let pass_done_and_total = |progress| match progress {
        CopyProgress::Swept { done, total } => (0, done, total),
        CopyProgress::Refined { done, total } => (1, done, total),
        CopyProgress::Retried { done, total } => (2, done, total),
    };
    let (pass, done, total) = pass_done_and_total(later);
    assert!(done <= total, "{later:?}");
    if let Some(earlier) = earlier {
        let (earlier_pass, earlier_done, earlier_total) = pass_done_and_total(earlier);
        let had_more_to_do = earlier_done < earlier_total;
        assert!(pass >= earlier_pass, "{later:?} behind {earlier:?}");
        if pass == earlier_pass && had_more_to_do {
            assert!(done >= earlier_done, "{later:?} behind {earlier:?}");
        }
    }
}

#[test]
fn a_healthy_medium_is_copied_whole_in_large_steps() {
    let two_steps_and_a_part = distinct_sectors(5_000);
    let (disk, log) = watched_disk(&two_steps_and_a_part, |_| false);
    let mut copy = CopyInMemory::of(disk, 3);
    assert_eq!(copy.finish(), CopyStep::Finished);
    assert_eq!(copy.step(), CopyStep::Finished);

    copy.assert_has_all_but(&NOTHING_IS_BAD, &two_steps_and_a_part);
    assert_eq!(copy.passes.map().runs().count(), 1);
    assert_eq!(copy.passes.map().unresolved_bytes(), 0);
    assert_eq!(log.attempts().len(), 3);
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_copy_has_every_sector_that_reads_and_names_every_one_that_does_not() {
    const SECTORS: u64 = 12_000;
    const SECTOR_SCRATCH_OR_DEAD_STRETCH: [u64; 3] = [2, 40, 4_000];

    let data = distinct_sectors(to_usize(SECTORS));
    let mut random = Xorshift(2008);
    for round in 0..150 {
        let mut bad = BTreeSet::new();
        for _ in 0..random.below(6) {
            let longest = random.choose(&SECTOR_SCRATCH_OR_DEAD_STRETCH);
            let len = 1 + random.below(longest);
            let last = SECTORS - len;
            let anywhere = random.below(last);
            let start = random.choose(&[0, last, anywhere]);
            bad.extend(start..start + len);
        }
        let retries = u32::from(round % 3 == 0);
        let mut copy = CopyInMemory::of(disk(&data, &bad), retries);
        assert_eq!(copy.finish(), CopyStep::Finished, "round {round}");
        copy.assert_has_all_but(&bad, &data);
    }
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn all_that_reads_is_read_before_a_dead_stretch_is_searched() {
    const UNDER_A_DEAD_HEAD: [Range<u64>; 3] = [20_000..36_384, 60_001..76_385, 110_000..126_384];
    const TO_GET_OVER_ONE_AND_FIND_ITS_SIDES: usize = 12;

    let data = distinct_sectors(131_072);
    let bad: BTreeSet<u64> = UNDER_A_DEAD_HEAD.into_iter().flatten().collect();
    let healthy = data.len() as u64 - bad.len() as u64 * SECTOR_BYTES;
    let (disk, log) = watched_disk_with(&data, &bad);
    let mut copy = CopyInMemory::of(disk, 3);
    while copy.bytes_in(RegionState::Read) < healthy {
        let step = copy.step();
        assert!(matches!(step, CopyStep::Attempted(_)), "{step:?}");
    }
    let failed = log.failed_count();
    let expected = UNDER_A_DEAD_HEAD.len() * TO_GET_OVER_ONE_AND_FIND_ITS_SIDES;
    assert!(failed <= expected, "{failed} reads failed");
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_copy_goes_on_from_its_map_and_reads_nothing_twice() {
    let data = distinct_sectors(9_000);
    let scattered = [7, 8, 3_000, 8_999];
    let bad: BTreeSet<u64> = scattered.into_iter().chain(4_100..4_400).collect();
    let mut map = CopyMap::new(data.len() as u64);
    let mut image = vec![0; data.len()];
    let mut read_so_far = BTreeSet::new();
    loop {
        let (disk, log) = watched_disk_with(&data, &bad);
        let mut copy = CopyInMemory::go_on(disk, map, 0, image);
        let step = copy.step();
        for ReadAttempt { bytes, failed } in log.attempts() {
            let is_new = failed || sectors_of(&bytes).all(|sector| read_so_far.insert(sector));
            assert!(is_new, "{bytes:?} were read before");
        }
        map = parse(&copy.passes.map().to_string());
        assert_eq!(map, *copy.passes.map());
        if step == CopyStep::Finished {
            copy.assert_has_all_but(&bad, &data);
            break;
        }
        image = copy.image.into_inner();
    }
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_bad_sector_is_tried_as_often_as_asked_for_and_every_time_from_the_other_side() {
    const READS_AT_ITS_THIRD_TRY: u64 = 40;
    const BAD: [u64; 2] = [41, 4_900];
    const LAST_TRIES: [u64; 8] = [4_900, 41, 40, 40, 41, 4_900, 4_900, 41];

    let data = distinct_sectors(5_000);
    let bad_at_first = BTreeSet::from([READS_AT_ITS_THIRD_TRY, BAD[0], BAD[1]]);
    let mut tries = 0;
    let (disk, log) = watched_disk(&data, move |bytes| {
        if sectors_of(bytes) == (READS_AT_ITS_THIRD_TRY..READS_AT_ITS_THIRD_TRY + 1) {
            tries += 1;
            return tries < 3;
        }
        has_bad_sector(bytes, &bad_at_first)
    });
    let mut copy = CopyInMemory::of(disk, 3);
    assert_eq!(copy.finish(), CopyStep::Finished);
    copy.assert_has_all_but(&BTreeSet::from(BAD), &data);

    let first_sectors: Vec<u64> = log
        .attempts()
        .iter()
        .map(|read| sectors_of(&read.bytes).start)
        .collect();
    assert!(first_sectors.ends_with(&LAST_TRIES), "{first_sectors:?}");
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_medium_that_drops_out_says_nothing_about_what_it_did_not_give() {
    const ANSWERED: usize = 4;
    const STEP_BYTES: u64 = 1 << 20;

    let data = distinct_sectors(20_000);
    let bad_in_the_second_step = BTreeSet::from([2_100]);
    let mut asked = 0;
    let refused = bad_in_the_second_step.clone();
    let (dropping_out, log) = watched_disk(&data, move |bytes| {
        asked += 1;
        asked > ANSWERED || has_bad_sector(bytes, &refused)
    });
    let mut copy = CopyInMemory::of(dropping_out, 3);
    assert_eq!(copy.finish(), CopyStep::MediumLost);
    let map = copy.passes.map().clone();
    assert!(map.bytes_in(RegionState::Read) > 2 * STEP_BYTES, "{map}");
    assert_eq!(map.bytes_in(RegionState::Untrimmed), STEP_BYTES);
    for blamed_on_the_medium in [RegionState::Unscraped, RegionState::Bad] {
        assert_eq!(map.bytes_in(blamed_on_the_medium), 0, "{map}");
    }
    assert!(log.attempts().len() < 20);

    let connected_again = disk(&data, &bad_in_the_second_step);
    let mut copy = CopyInMemory::go_on(connected_again, map, 0, copy.image.into_inner());
    assert!(copy.matches_its_image().expect("memory"));
    assert_eq!(copy.finish(), CopyStep::Finished);
    copy.assert_has_all_but(&bad_in_the_second_step, &data);
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_medium_that_gives_nothing_at_all_is_not_asked_for_every_sector() {
    let (disk, log) = watched_disk(&distinct_sectors(100_000), |_| true);
    let mut copy = CopyInMemory::of(disk, 3);
    assert_eq!(copy.finish(), CopyStep::MediumLost);
    assert_eq!(copy.bytes_in(RegionState::Read), 0);
    let asked = log.attempts().len();
    assert!(asked < 100, "{asked} reads of a medium that never answered");
}

#[test]
fn sectors_that_fail_together_are_tried_together() {
    const TWO_PHYSICAL_SECTORS: Range<u64> = 800..816;

    let data = distinct_sectors(5_000);
    let bad = TWO_PHYSICAL_SECTORS.collect();
    let (disk, log) = watched_disk_with(&data, &bad);
    let mut copy = CopyInMemory::of(disk.with_physical_sector(PHYSICAL_SECTOR), 0);
    assert_eq!(copy.finish(), CopyStep::Finished);
    copy.assert_has_all_but(&bad, &data);
    let of_the_step_and_of_each_physical_sector = 1 + 2;
    assert_eq!(log.failed_count(), of_the_step_and_of_each_physical_sector);
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_copy_does_not_go_on_with_another_medium() {
    const NOT_READ: Range<usize> = 0x10_0000..0x20_0000;
    const MAP: &str = "0x0 ? 1\n 0x0 0x100000 +\n 0x100000 0x100000 *\n 0x200000 0x1E8000 +";

    let first = distinct_sectors(8_000);
    let empty = vec![0; first.len()];
    let mut nearly_empty = empty.clone();
    nearly_empty[..SECTOR_LEN].fill(0xAB);
    let mut written_to_since = first.clone();
    written_to_since[..0x4_0000].fill(0xAB);

    for (case, medium, bad, copied, is_the_same) in [
        ("the same", &first, 0..0, &first, true),
        ("the same, all zeros", &empty, 0..0, &empty, true),
        ("another with zeros", &nearly_empty, 0..0, &first, false),
        ("another than zeros", &nearly_empty, 0..0, &empty, false),
        (
            "in use and failing",
            &written_to_since,
            3_000..7_000,
            &first,
            true,
        ),
        ("the same, silent", &first, 0..8_000, &first, false),
    ] {
        let mut image = copied.clone();
        image[NOT_READ].fill(0);
        let medium = disk(medium, &bad.collect());
        let mut copy = CopyInMemory::go_on(medium, parse(MAP), 0, image);
        let matches = copy.matches_its_image().expect("memory");
        assert_eq!(matches, is_the_same, "{case}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "takes minutes there")]
fn a_copy_does_not_go_on_with_an_image_that_ends_before_what_its_map_has_as_read() {
    let data = distinct_sectors(8_000);
    let map = parse("0x0 ? 1\n 0x0 0x3E8000 +");
    let short = data[..0x30_0000].to_vec();
    let mut copy = CopyInMemory::go_on(disk(&data, &NOTHING_IS_BAD), map, 0, short);
    copy.matches_its_image().expect_err("it is not all there");
}

fn open_copy(image: &[u8], map: &str) -> (TempDir, Result<Source, argos_device::OpenError>) {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let path = folder.path().join("copy.img");
    fs::write(&path, image).expect("room for the image");
    (folder, Source::open_copy(&path, &parse(map)))
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn what_a_copy_did_not_read_is_an_error_in_its_image_and_never_zeros() {
    const NOT_READ: [Range<usize>; 2] = [0x400..0x800, 0xE00..0x1000];
    const MAP: &str = "0xE00 * 1\n 0x000 0x400 +\n 0x400 0x200 -\n 0x600 0x200 /\n \
                       0x800 0x600 +\n 0xE00 0x200 ?";

    let data = distinct_sectors(8);
    let mut without_the_last_sector = data[..7 * SECTOR_LEN].to_vec();
    without_the_last_sector[NOT_READ[0].clone()].fill(0);
    let (_folder, image) = open_copy(&without_the_last_sector, MAP);
    let mut image = image.expect("an image that opens");
    assert_eq!(image.class(), DeviceClass::ImageFile);
    assert_eq!(image.geometry().sector_count(), 8);

    for at in 0..data.len() {
        let next_not_read = NOT_READ.iter().find(|bytes| at < bytes.end);
        let until = next_not_read.map_or(data.len(), |bytes| bytes.start.max(at));
        for len in [1, 511, 512, 2_000] {
            let wanted = &data[at..until.min(at + to_usize(len))];
            let is_all = wanted.len() as u64 == len;
            let expected = (wanted.to_vec(), is_all);
            assert_eq!(read_up_to(&mut image, at, len), expected, "{len} at {at}");
        }
    }
    for sector in 0..8 {
        let read = image.read_at(Lba::new(sector), &mut [0; SECTOR_LEN]);
        let was_read = ![2, 3, 7].contains(&sector);
        assert_eq!(read.is_ok(), was_read, "sector {sector}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "opens real files")]
fn an_image_smaller_than_its_map_says_is_refused() {
    let (_folder, image) = open_copy(&distinct_sectors(7), "0x0 + 1\n 0x0 0x1000 +");
    let error = image.expect_err("it ends before that");
    assert!(error.to_string().contains("3584 bytes"), "{error}");
}

const MAPFILE_OF_DDRESCUE: &str = "\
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

fn runs(map: &CopyMap) -> Vec<(Range<u64>, RegionState)> {
    map.runs().collect()
}

#[test]
fn a_map_of_ddrescue_says_the_same_here_and_there() {
    let map = parse(MAPFILE_OF_DDRESCUE);
    let expected = [
        (0..0x4000, RegionState::Read),
        (0x4000..0x4600, RegionState::Bad),
        (0x4600..0x4_93E0, RegionState::Read),
    ];
    assert_eq!(runs(&map), expected);

    let written = map.to_string();
    let [ours, theirs] = [&written, MAPFILE_OF_DDRESCUE].map(|text| -> Vec<&str> {
        let is_comment = |line: &&str| line.starts_with('#');
        text.lines().skip_while(is_comment).collect()
    });
    assert_eq!(ours, theirs);
}

#[test]
fn a_map_may_name_no_pass_and_have_numbers_of_every_base() {
    let map = parse("512 *  # trimming\n 0 01000 +\n 0x200 0X200 *\n1024 1 /");
    let expected = [
        (0..512, RegionState::Read),
        (512..1024, RegionState::Untrimmed),
        (1024..1025, RegionState::Unscraped),
    ];
    assert_eq!(runs(&map), expected);
    assert_eq!(map.unresolved_bytes(), 513);
}

#[test]
fn what_lies_before_the_first_run_of_a_map_was_not_tried() {
    let map = parse("0 ? 1\n 0x400 0x200 +");
    assert_eq!(map.bytes_in(RegionState::Untried), 0x400);
}

#[test]
fn a_map_says_how_large_the_medium_is_and_what_of_it_is_bad() {
    let map = parse(
        "
        # current_pos  current_status  current_pass
        0x3000         +               1
        #  pos   size  status
        0x0000  0x2000  +
        0x2000  0x1000  -
    ",
    );
    assert_eq!(map.size(), 0x3000);
    assert_eq!(map.bytes_in(RegionState::Bad), 0x1000);
}

#[test]
fn a_text_that_is_not_the_map_of_a_copy_is_refused_at_its_line() {
    let refusal = |text: &str| text.parse::<CopyMap>().expect_err(text).to_string();
    for (case, text, line) in [
        ("a gap", "0 + 1\n 0 512 +\n 1024 512 +", 3),
        ("an overlap", "0 + 1\n 0 512 +\n 0 512 +", 3),
        ("no bytes", "0 + 1\n 0 0 +", 2),
        (
            "too many bytes",
            "0 + 1\n 0 512 +\n 512 0xFFFFFFFFFFFFFFFF +",
            3,
        ),
        ("an unknown state", "0 + 1\n 0 512 x", 2),
        ("a sign", "0 + 1\n 0 +512 +", 2),
        ("no state", "0 + 1\n 0 512", 2),
        ("no status line", "# nothing\n 0 512 +", 2),
        ("gaps that were filled in", "0 F 1\n 0 512 +", 1),
    ] {
        let said = refusal(text);
        assert!(said.contains(&format!("line {line}:")), "{case}: {said}");
    }
    assert!(refusal("").contains("how far"));
}

#[test]
fn a_map_of_a_medium_of_another_size_keeps_what_it_can_say() {
    let map = parse("0 ? 1\n 0 1024 +\n 1024 512 -");

    let larger = map.clone().resized(4096).expect("a larger medium");
    assert_eq!(larger.size(), 4096);
    let behind = (1536..4096, RegionState::Untried);
    assert_eq!(larger.runs().last(), Some(behind));

    let without_the_bad = map.clone().resized(1024).expect("all that was read");
    assert_eq!(runs(&without_the_bad), [(0..1024, RegionState::Read)]);
    assert_eq!(without_the_bad.bytes_in(RegionState::Bad), 0);

    let without_what_was_read = map.resized(1023);
    assert_eq!(without_what_was_read, None);
}

fn assert_does_not_contradict_itself(map: &CopyMap) {
    let mut end = 0;
    let mut last = None;
    for (run, state) in map.runs() {
        let goes_on = run.start == end && run.start < run.end;
        assert!(goes_on, "{run:?} behind {end}");
        assert_ne!(last, Some(state), "{run:?} is as what lies before it");
        (end, last) = (run.end, Some(state));
    }
    assert_eq!(end, map.size());
    let settled = map.bytes_in(RegionState::Read) + map.bytes_in(RegionState::Bad);
    assert_eq!(settled + map.unresolved_bytes(), map.size());
    assert_eq!(parse(&map.to_string()), *map);
}

#[test]
fn a_map_that_was_cut_has_nothing_as_read_that_was_not() {
    let read = |map: &CopyMap| -> Vec<Range<u64>> {
        let runs = runs(map).into_iter();
        let is_read = |(run, state)| (state == RegionState::Read).then_some(run);
        runs.filter_map(is_read).collect()
    };
    let of_the_whole_map = read(&parse(MAPFILE_OF_DDRESCUE));
    for end in 0..=MAPFILE_OF_DDRESCUE.len() {
        if let Ok(map) = MAPFILE_OF_DDRESCUE[..end].parse::<CopyMap>() {
            assert_does_not_contradict_itself(&map);
            for run in read(&map) {
                let was_read = of_the_whole_map.contains(&run);
                assert!(was_read, "{run:?} when it ends at {end}");
            }
        }
    }
}

fn damage(lines: &mut Vec<Vec<&str>>, random: &mut Xorshift) {
    const WORDS: [&str; 21] = [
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

    let at = to_usize(random.below(lines.len() as u64));
    match random.below(5) {
        0 if lines.len() > 1 => drop(lines.remove(at)),
        1 => lines.insert(at, lines[at].clone()),
        2 => lines.swap(at, 0),
        _ => {
            let word = to_usize(random.below(lines[at].len() as u64));
            lines[at][word] = random.choose(&WORDS);
        }
    }
}

#[test]
fn no_text_makes_a_map_that_contradicts_itself() {
    let mut random = Xorshift(1980);
    for _ in 0..if cfg!(miri) { 60 } else { 60_000 } {
        let mut lines: Vec<Vec<&str>> = MAPFILE_OF_DDRESCUE
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| line.split_whitespace().collect())
            .collect();
        for _ in 0..=random.below(3) {
            damage(&mut lines, &mut random);
        }
        let text: Vec<String> = lines.iter().map(|line| line.join(" ")).collect();
        if let Ok(map) = text.join("\n").parse() {
            assert_does_not_contradict_itself(&map);
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "asks the running system")]
fn a_mounted_disk_is_recognised_as_the_one_its_files_are_on() {
    for disk in disks::list() {
        let path = disk.path.display();
        assert_eq!(disks::mounts(&disk.path), disk.mounts, "{path}");
        for mount in &disk.mounts {
            let target = mount.target.display();
            let answer = disks::overlap(&disk.path, &mount.target);
            let is_recognised = matches!(answer, Overlap::SharedDisk(_));
            assert!(is_recognised, "{path} holds {target}: {answer:?}");

            let still_to_be_created = mount.target.join("argos-recovered").join("today");
            let answer = disks::overlap(&disk.path, &still_to_be_created);
            assert_ne!(answer, Overlap::Separate, "{path} holds {target}");
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "resolves real paths")]
fn a_directory_still_to_be_created_resolves_inside_the_one_that_exists() {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let real = fs::canonicalize(folder.path()).expect("it exists");
    let here = std::env::current_dir().and_then(fs::canonicalize);
    for (path, resolved) in [
        (folder.path().join("a").join("b"), real.join("a").join("b")),
        (folder.path().to_owned(), real),
        (
            "argos-recovered".into(),
            here.expect("a working directory").join("argos-recovered"),
        ),
    ] {
        assert_eq!(disks::resolve(&path).expect("its parent exists"), resolved);
    }
}

#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "resolves real paths")]
fn a_link_is_followed_to_where_the_bytes_would_go() {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let real = fs::canonicalize(folder.path()).expect("it exists");
    let [near, far] = ["near", "far"].map(|name| real.join(name));
    fs::create_dir(&far).expect("a folder to lead to");
    std::os::unix::fs::symlink(&far, &near).expect("a link to it");
    let resolved = disks::resolve(&near.join("out")).expect("the link leads somewhere");
    assert_eq!(resolved, far.join("out"));
}

#[test]
#[cfg_attr(miri, ignore = "resolves real paths")]
fn a_path_that_climbs_out_of_a_missing_directory_is_refused() {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let climbing = folder
        .path()
        .join("missing")
        .join("..")
        .join("..")
        .join("out");
    disks::resolve(&climbing).expect_err("it leaves the folder that it was checked in");
}

mod read_only {
    use std::fs;
    use std::path::{Path, PathBuf};

    const GRANTS_WRITE_ACCESS: [(&str, &str); 14] = [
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

    fn sources_in(folder: &Path) -> Vec<PathBuf> {
        fs::read_dir(folder)
            .expect("a folder")
            .map(|entry| entry.expect("an entry").path())
            .flat_map(|path| {
                if path.is_dir() {
                    sources_in(&path)
                } else {
                    vec![path]
                }
            })
            .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
            .collect()
    }

    fn breaches_in(source: &Path) -> Vec<String> {
        const TEST_MODULE: [&str; 2] = ["#[cfg(test)]", "mod tests {"];

        let text = fs::read_to_string(source).expect("a source file");
        let lines: Vec<&str> = text.lines().collect();
        let tests_at = lines.windows(2).position(|pair| pair == TEST_MODULE);
        let shipped = &lines[..tests_at.unwrap_or(lines.len())];

        let mut breaches = Vec::new();
        for (number, line) in (1..).zip(shipped) {
            for (spelling, effect) in GRANTS_WRITE_ACCESS {
                if line.contains(spelling) {
                    let file = source.display();
                    breaches.push(format!("{file}:{number}: `{spelling}` {effect}"));
                }
            }
        }
        breaches
    }

    #[test]
    #[cfg_attr(miri, ignore = "reads the crate's own source files")]
    fn no_open_in_this_crate_asks_for_write_access() {
        let sources = sources_in(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
        assert!(!sources.is_empty(), "nothing was checked");

        let breaches: Vec<String> = sources.iter().flat_map(|file| breaches_in(file)).collect();
        assert!(
            breaches.is_empty(),
            "a medium is only read, and what writes belongs to `argos`:\n{}",
            breaches.join("\n")
        );
    }
}
