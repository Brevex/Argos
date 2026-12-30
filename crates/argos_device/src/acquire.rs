//! Copying a medium into a raw image.
//!
//! A scan reads the whole surface, and on a medium that is failing any pass may be the last.
//! A copy takes one, and is scanned as often as needed.
//!
//! A read that fails takes a disk seconds and wears it, so what reads easily comes first.
//! The passes are those of GNU `ddrescue` 1.30, which gets all that a disk with one dead head
//! still gives with a few hundred failed reads:
//!
//! 1. Forwards, in large steps. Behind one that fails a stretch is left out, and twice as much
//!    behind the next, until one reads.
//! 2. Backwards over each of these stretches, from its end up to the first step that fails.
//!    What is bad now lies between two steps that failed.
//! 3. The edges of those steps, sector by sector, from the side that reads up to the first
//!    sector that does not.
//! 4. What is still left out, in large steps, and the edges of those that fail.
//! 5. What lies between two bad edges, sector by sector. Short stretches come before long
//!    ones: a disk that is bad in many places has more to give there than under a dead head.
//! 6. The bad sectors again, as often as asked for, and every time in the other direction.
//!
//! A [`CopyMap`] says what each byte came to. Whoever drives a copy, one [`CopyPasses::step`] at a
//! time, can end it after any of them and go on from the map, on the same day or not.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::str::FromStr;

use crate::{Lba, Source};

/// Bytes read at once where nothing failed yet.
///
/// A disk gives its full speed at this size, also behind a USB bridge that takes one command
/// at a time, and backwards most of it. One that fails costs a single failed read.
const MAX_READ_BYTES: u64 = 1024 * 1024;

/// Which part of the medium is left out behind the first step that fails, and the least it can
/// be. `ddrescue` found the share with disks that have a dead head: less takes more failed
/// reads to get over a bad stretch, and more leaves more to be read backwards.
const INITIAL_SKIP_DIVISOR: u64 = 32_768;
/// See [`INITIAL_SKIP_DIVISOR`].
const MIN_SKIP_BYTES: u64 = 64 * 1024;

/// Which part of the medium is left out at most, however many steps failed in a row.
const LARGEST_SKIP_DIVISOR: u64 = 100;

/// Longest stretch between two bad edges that is read before the longer ones: what a step in
/// front of and one behind a bad place leave.
const MAX_SHORT_RUN_BYTES: u64 = 2 * MAX_READ_BYTES;

/// Failed reads in a row after which a medium has to show that it is still there.
///
/// One that dropped out of the system fails every read at once, and all of it would be taken
/// for bad. To show it costs a read and two seeks, which is nothing beside so many failed ones.
const MAX_FAILURES_IN_A_ROW: usize = 8;

/// Places of an image that are compared with the medium before a copy goes on.
///
/// They lie all over what was read, so that some hold data on any disk that was in use.
const COMPARED_SAMPLES: u64 = 64;

/// Most runs that a map may have.
///
/// They are kept in memory, and a text can name any number of them (`A-BOUNDED-ALLOC`). A
/// disk with half a million separate bad places would need days of failed reads to show
/// them.
const MAX_RUNS: usize = 1 << 20;

/// How far a copy has got, in sectors.
///
/// Its parts count different things: the first the medium, the second only what the first
/// left behind, and the last the sectors that failed by themselves. One figure for all would
/// need a rate of exchange between a healthy sector and a dying one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CopyProgress {
    /// The first pass: `done` of `total` sectors passed, read or not.
    Swept {
        /// Sectors the pass has gone over.
        done: u64,
        /// Sectors the medium holds.
        total: u64,
    },
    /// All passes over what the first one left: `done` of `total` sectors settled.
    Refined {
        /// Sectors that were read since, or failed by themselves.
        done: u64,
        /// Sectors the first pass left behind.
        total: u64,
    },
    /// One more pass over the bad sectors: `done` of `total` tried again.
    Retried {
        /// Sectors tried in this pass.
        done: u64,
        /// Sectors that were bad when it began.
        total: u64,
    },
}

/// What one step of a copy came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyStep {
    /// Something was read, or failed to.
    Attempted(CopyProgress),
    /// Nothing is left to try.
    Finished,
    /// The medium no longer gives what it gave before, or gave nothing in the whole first pass.
    /// What failed since it last gave something says nothing about it, and counts as not tried.
    MediumLost,
}

/// The passes in their order. See the [module](self).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    CopyForwards,
    CopyBackwards,
    TrimEdges,
    SweepRest,
    TrimSweptEdges,
    ScrapeShortRuns,
    ScrapeLongRuns,
    /// The bad sectors, for so many times.
    Retry(u32),
}

impl Pass {
    /// The pass after this one, when the bad sectors are tried `retries` times.
    fn next(self, retries: u32) -> Option<Self> {
        Some(match self {
            Self::CopyForwards => Self::CopyBackwards,
            Self::CopyBackwards => Self::TrimEdges,
            Self::TrimEdges => Self::SweepRest,
            Self::SweepRest => Self::TrimSweptEdges,
            Self::TrimSweptEdges => Self::ScrapeShortRuns,
            Self::ScrapeShortRuns => Self::ScrapeLongRuns,
            Self::ScrapeLongRuns if retries > 0 => Self::Retry(1),
            Self::Retry(times) if times < retries => Self::Retry(times + 1),
            Self::ScrapeLongRuns | Self::Retry(_) => return None,
        })
    }

    /// Whether it begins at the end of the medium.
    ///
    /// The sectors that were tried one by one were tried forwards, so the first time that they
    /// are tried again is backwards.
    fn is_backwards(self) -> bool {
        match self {
            Self::CopyBackwards => true,
            Self::Retry(times) => times % 2 == 1,
            _ => false,
        }
    }

    /// What `ddrescue` calls it.
    fn phase(self) -> (Phase, u32) {
        match self {
            Self::CopyForwards => (Phase::Copying, 1),
            Self::CopyBackwards => (Phase::Copying, 2),
            Self::TrimEdges | Self::TrimSweptEdges => (Phase::Trimming, 1),
            Self::SweepRest => (Phase::Sweeping, 1),
            Self::ScrapeShortRuns | Self::ScrapeLongRuns => (Phase::Scraping, 1),
            Self::Retry(times) => (Phase::Retrying, times),
        }
    }
}

/// The passes of a copy over its medium.
#[derive(Debug)]
pub struct CopyPasses {
    source: Source,
    map: CopyMap,
    pass: Pass,
    position: u64,
    skip_bytes: u64,
    retries: u32,
    total_bytes: u64,
    retried_bytes: u64,
    unconfirmed_failures: Vec<(Range<u64>, RegionState)>,
    first_sample: Option<Sample>,
    last_sample: Option<Sample>,
    buffer: Box<[u8]>,
}

/// What the medium gave at `offset`.
#[derive(Clone, Debug)]
struct Sample {
    offset: u64,
    bytes: Vec<u8>,
}

impl CopyPasses {
    /// The passes over what `map` has as not read of `source`, trying a sector that failed by
    /// itself `retries` times more.
    ///
    /// # Panics
    ///
    /// Panics when the map is of a medium of another size, or has a run that is not made of
    /// whole sectors.
    #[must_use]
    pub fn new(source: Source, map: CopyMap, retries: u32) -> Self {
        let size = source.geometry().capacity_bytes();
        let sector_bytes = u64::from(source.geometry().sector_size().get());
        assert_eq!(map.size(), size, "a map of another medium");
        assert!(
            map.runs()
                .all(|(run, _)| run.start.is_multiple_of(sector_bytes)),
            "a map in other sectors than those of {sector_bytes} bytes"
        );
        let position = resume_position(&map);
        let mut passes = Self {
            source,
            map,
            pass: Pass::CopyForwards,
            position: position - position % sector_bytes,
            skip_bytes: 0,
            retries,
            total_bytes: 0,
            retried_bytes: 0,
            unconfirmed_failures: Vec::with_capacity(MAX_FAILURES_IN_A_ROW),
            first_sample: None,
            last_sample: None,
            buffer: vec![0; usize::try_from(MAX_READ_BYTES).expect("a megabyte")].into(),
        };
        passes.skip_bytes = passes.skip_for(INITIAL_SKIP_DIVISOR);
        passes
    }

    /// What is known of the medium by now.
    #[must_use]
    pub fn map(&self) -> &CopyMap {
        &self.map
    }

    /// Whether `image` holds what the medium gives where the map says that it was read.
    ///
    /// # Errors
    ///
    /// Fails when `image` cannot be read where the map says that it holds something.
    pub fn matches_image(&mut self, image: &mut (impl Read + Seek)) -> io::Result<bool> {
        let ranges = self.sample_ranges();
        let (mut equal, mut different) = (0, 0);
        for range in &ranges {
            let Some(bytes) = self.probe(range.clone()) else {
                continue;
            };
            let mut copied = vec![0; bytes.len()];
            image.seek(SeekFrom::Start(range.start))?;
            image.read_exact(&mut copied)?;
            if copied != bytes {
                different += 1;
                continue;
            }
            equal += u32::from(bytes.iter().any(|byte| *byte != 0));
            self.keep_sample(range.start, bytes);
        }
        Ok(ranges.is_empty() || self.first_sample.is_some() && equal >= different)
    }

    /// Makes the next read, and writes what it gave into `image` at the same place.
    ///
    /// # Errors
    ///
    /// Fails when `image` cannot be written. The map then does not have as read what the read
    /// gave. Damage of the medium is what the map is for.
    pub fn step(&mut self, image: &mut (impl Write + Seek)) -> io::Result<CopyStep> {
        let Some(range) = self.next_read() else {
            self.map.status = CopyStatus {
                position: self.map.size(),
                phase: Phase::Finished,
                pass: 1,
            };
            return Ok(CopyStep::Finished);
        };
        let read = self.read_into_buffer(&range);
        if let Some(len) = read {
            image.seek(SeekFrom::Start(range.start))?;
            image.write_all(&self.buffer[..len])?;
            self.map.set(range.clone(), RegionState::Read);
            self.unconfirmed_failures.clear();
            self.sample_end_of_read(range.end, len);
        } else if !self.record_failure(range.clone()) {
            return Ok(CopyStep::MediumLost);
        }
        self.advance(range, read.is_some());
        self.update_status();
        Ok(CopyStep::Attempted(self.progress()))
    }

    fn next_read(&mut self) -> Option<Range<u64>> {
        loop {
            let next = self.next_read_in_pass();
            if next.is_some() {
                return next;
            }
            let has_bad = self.map.bytes_in(RegionState::Bad) > 0;
            let next_pass = self.pass.next(if has_bad { self.retries } else { 0 })?;
            self.begin_pass(next_pass);
        }
    }

    fn next_read_in_pass(&mut self) -> Option<Range<u64>> {
        let sector_bytes = self.physical_sector_bytes();
        let next_run = |state| self.map.next_run_in(state, self.position);
        match self.pass {
            Pass::CopyForwards | Pass::SweepRest => {
                next_run(RegionState::Untried).map(|run| first_block(run, MAX_READ_BYTES))
            }
            Pass::CopyBackwards => self.next_read_backwards(),
            Pass::TrimEdges | Pass::TrimSweptEdges => self.next_untrimmed_edge(),
            Pass::ScrapeShortRuns => self
                .next_short_run()
                .map(|run| first_block(run, sector_bytes)),
            Pass::ScrapeLongRuns => {
                next_run(RegionState::Unscraped).map(|run| first_block(run, sector_bytes))
            }
            Pass::Retry(_) if self.pass.is_backwards() => self
                .map
                .previous_run_in(RegionState::Bad, self.position)
                .map(|run| last_block(run, sector_bytes)),
            Pass::Retry(_) => next_run(RegionState::Bad).map(|run| first_block(run, sector_bytes)),
        }
    }

    fn next_read_backwards(&mut self) -> Option<Range<u64>> {
        while let Some(run) = self
            .map
            .previous_run_in(RegionState::Untried, self.position)
        {
            if may_be_readable(self.map.state_at(run.end)) {
                return Some(last_block(run, MAX_READ_BYTES));
            }
            self.position = run.start;
        }
        None
    }

    fn next_untrimmed_edge(&mut self) -> Option<Range<u64>> {
        let sector_bytes = self.physical_sector_bytes();
        while let Some(run) = self.map.next_run_in(RegionState::Untrimmed, self.position) {
            let before = self.map.state_before(run.start);
            let after = self.map.state_at(run.end);
            if may_be_readable(before) {
                return Some(first_block(run, sector_bytes));
            }
            if may_be_readable(after) {
                return Some(last_block(run, sector_bytes));
            }
            if ![before, after].contains(&Some(RegionState::Untried)) {
                self.map.set(run.clone(), RegionState::Unscraped);
            }
            self.position = run.end;
        }
        None
    }

    fn next_short_run(&mut self) -> Option<Range<u64>> {
        while let Some(run) = self.map.next_run_in(RegionState::Unscraped, self.position) {
            if run.end - run.start <= MAX_SHORT_RUN_BYTES {
                return Some(run);
            }
            self.position = run.end;
        }
        None
    }

    fn begin_pass(&mut self, pass: Pass) {
        self.pass = pass;
        self.position = if pass.is_backwards() {
            self.map.size()
        } else {
            0
        };
        match pass {
            Pass::CopyBackwards => self.total_bytes = self.map.unresolved_bytes(),
            Pass::Retry(_) => {
                self.total_bytes = self.map.bytes_in(RegionState::Bad);
                self.retried_bytes = 0;
            }
            _ => {}
        }
    }

    fn advance(&mut self, range: Range<u64>, is_read: bool) {
        match self.pass {
            Pass::CopyForwards if is_read => {
                self.position = range.end;
                self.skip_bytes = self.skip_for(INITIAL_SKIP_DIVISOR);
            }
            Pass::CopyForwards => {
                let end = range.end.saturating_add(self.skip_bytes);
                self.position = end.min(self.map.size());
                self.skip_bytes = (self.skip_bytes * 2).min(self.skip_for(LARGEST_SKIP_DIVISOR));
            }
            Pass::CopyBackwards => {
                self.position = self
                    .map
                    .previous_run_in(RegionState::Untried, range.start)
                    .filter(|run| !is_read && run.end == range.start)
                    .map_or(range.start, |rest| rest.start);
            }
            Pass::TrimEdges | Pass::TrimSweptEdges => {}
            Pass::SweepRest | Pass::ScrapeShortRuns | Pass::ScrapeLongRuns => {
                self.position = range.end;
            }
            Pass::Retry(_) => {
                self.retried_bytes += range.end - range.start;
                self.position = if self.pass.is_backwards() {
                    range.start
                } else {
                    range.end
                };
            }
        }
    }

    fn update_status(&mut self) {
        let (phase, pass) = self.pass.phase();
        self.map.status = CopyStatus {
            position: self.position,
            phase,
            pass,
        };
    }

    fn progress(&self) -> CopyProgress {
        let sector_bytes = u64::from(self.source.geometry().sector_size().get());
        let sectors = |bytes: u64| bytes / sector_bytes;
        match self.pass {
            Pass::CopyForwards => CopyProgress::Swept {
                done: sectors(self.position),
                total: sectors(self.map.size()),
            },
            Pass::Retry(_) => CopyProgress::Retried {
                done: sectors(self.retried_bytes),
                total: sectors(self.total_bytes),
            },
            _ => CopyProgress::Refined {
                done: sectors(self.total_bytes - self.map.unresolved_bytes()),
                total: sectors(self.total_bytes),
            },
        }
    }

    fn read_into_buffer(&mut self, range: &Range<u64>) -> Option<usize> {
        let len = usize::try_from(range.end - range.start).expect("no read is longer than a step");
        let lba = self.lba(range.start);
        let read = self.source.read_at(lba, &mut self.buffer[..len]);
        read.is_ok().then_some(len)
    }

    fn probe(&mut self, range: Range<u64>) -> Option<Vec<u8>> {
        let mut bytes = vec![0; usize::try_from(range.end - range.start).ok()?];
        let read = self.source.read_at(self.lba(range.start), &mut bytes);
        read.ok().map(|()| bytes)
    }

    /// Notes that `range` failed, and says whether the medium still answers.
    fn record_failure(&mut self, range: Range<u64>) -> bool {
        let state_before = self.map.state_at(range.start).expect("it is on the medium");
        let state = match self.pass {
            Pass::CopyForwards | Pass::CopyBackwards | Pass::SweepRest => RegionState::Untrimmed,
            _ => RegionState::Bad,
        };
        self.map.set(range.clone(), state);
        self.unconfirmed_failures.push((range, state_before));
        if self.unconfirmed_failures.len() < MAX_FAILURES_IN_A_ROW {
            return true;
        }
        if self.still_answers() {
            self.unconfirmed_failures.clear();
            return true;
        }
        self.undo_unconfirmed_failures();
        false
    }

    fn still_answers(&mut self) -> bool {
        let (Some(first), Some(last)) = (self.first_sample.clone(), self.last_sample.clone())
        else {
            return self.pass == Pass::CopyForwards;
        };
        [first, last].into_iter().any(|sample| {
            let range = sample.offset..sample.offset + sample.bytes.len() as u64;
            self.probe(range) == Some(sample.bytes)
        })
    }

    fn undo_unconfirmed_failures(&mut self) {
        while let Some((range, state_before)) = self.unconfirmed_failures.pop() {
            if self.pass == Pass::CopyForwards {
                self.position = range.start;
            }
            self.map.set(range, state_before);
        }
        self.update_status();
    }

    /// Ranges of one sector each, spread evenly over the bytes that were read.
    fn sample_ranges(&self) -> Vec<Range<u64>> {
        let sector_bytes = self.physical_sector_bytes();
        let spacing = self
            .map
            .bytes_in(RegionState::Read)
            .div_ceil(COMPARED_SAMPLES);
        let mut ranges = Vec::new();
        let (mut passed_bytes, mut next_sample) = (0, 0);
        let runs = self.map.runs();
        for (run, _) in runs.filter(|(_, state)| *state == RegionState::Read) {
            let run_bytes = run.end - run.start;
            while next_sample < passed_bytes + run_bytes {
                let at = run.start + (next_sample - passed_bytes);
                let start = (at - at % sector_bytes).max(run.start);
                ranges.push(start..run.end.min(start + sector_bytes));
                next_sample += spacing;
            }
            passed_bytes += run_bytes;
        }
        ranges
    }

    fn sample_end_of_read(&mut self, end: u64, len: usize) {
        let sector_bytes = usize::try_from(self.physical_sector_bytes()).unwrap_or(usize::MAX);
        let bytes = self.buffer[len.saturating_sub(sector_bytes)..len].to_vec();
        self.keep_sample(end - bytes.len() as u64, bytes);
    }

    fn keep_sample(&mut self, offset: u64, bytes: Vec<u8>) {
        let sample = Sample { offset, bytes };
        self.first_sample.get_or_insert_with(|| sample.clone());
        self.last_sample = Some(sample);
    }

    fn skip_for(&self, divisor: u64) -> u64 {
        (self.map.size() / divisor)
            .max(MIN_SKIP_BYTES)
            .next_multiple_of(self.physical_sector_bytes())
    }

    fn physical_sector_bytes(&self) -> u64 {
        u64::from(self.source.physical_sector().get())
    }

    fn lba(&self, offset: u64) -> Lba {
        Lba::new(offset / u64::from(self.source.geometry().sector_size().get()))
    }
}

/// Where the first pass goes on: where it was, or at the first stretch that no failure left out.
fn resume_position(map: &CopyMap) -> u64 {
    if let CopyStatus {
        position,
        phase: Phase::Copying,
        pass: 1,
    } = map.status
    {
        return position.min(map.size());
    }
    map.runs()
        .find(|(run, state)| {
            *state == RegionState::Untried && may_be_readable(map.state_before(run.start))
        })
        .map_or(map.size(), |(run, _)| run.start)
}

/// Whether what lies on this side of a stretch says that it may read. Past either end of the
/// medium nothing says otherwise.
fn may_be_readable(neighbour: Option<RegionState>) -> bool {
    matches!(neighbour, None | Some(RegionState::Read))
}

/// The part of `run` that lies in the first block of `block_bytes` it touches.
fn first_block(run: Range<u64>, block_bytes: u64) -> Range<u64> {
    let block_end = (run.start - run.start % block_bytes).saturating_add(block_bytes);
    run.start..run.end.min(block_end)
}

/// The part of `run`, which is not empty, that lies in the last block of `block_bytes`.
fn last_block(run: Range<u64>, block_bytes: u64) -> Range<u64> {
    let block_start = (run.end - 1) / block_bytes * block_bytes;
    run.start.max(block_start)..run.end
}

/// What is known of a run of bytes, the least first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegionState {
    /// Nobody tried to read it.
    Untried,
    /// A read of all of it failed. Its edges may still read.
    Untrimmed,
    /// It lies behind an edge that failed, and most of it was not read sector by sector.
    Unscraped,
    /// Every sector of it was tried by itself, and failed.
    Bad,
    /// It was read, and the copy has it.
    Read,
}

impl RegionState {
    const ALL: [Self; 5] = [
        Self::Untried,
        Self::Untrimmed,
        Self::Unscraped,
        Self::Bad,
        Self::Read,
    ];

    /// The character that stands for it in the text.
    const fn mark(self) -> &'static str {
        match self {
            Self::Untried => "?",
            Self::Untrimmed => "*",
            Self::Unscraped => "/",
            Self::Bad => "-",
            Self::Read => "+",
        }
    }
}

/// What a copy was doing when its map was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Copying,
    Trimming,
    Sweeping,
    Scraping,
    Retrying,
    Finished,
}

impl Phase {
    const ALL: [Self; 6] = [
        Self::Copying,
        Self::Trimming,
        Self::Sweeping,
        Self::Scraping,
        Self::Retrying,
        Self::Finished,
    ];

    const fn mark(self) -> &'static str {
        match self {
            Self::Copying => "?",
            Self::Trimming => "*",
            Self::Sweeping => "%",
            Self::Scraping => "/",
            Self::Retrying => "-",
            Self::Finished => "+",
        }
    }
}

/// Where a copy was, and in which pass of which phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CopyStatus {
    pub(crate) position: u64,
    pub(crate) phase: Phase,
    pub(crate) pass: u32,
}

/// What a copy has of its medium, in the format of the map that GNU `ddrescue` keeps.
///
/// The copy of a failing disk can take days, and a disk that drops out, a power cut or
/// whoever started it can end it early. The map says what was read, what failed and what
/// nobody tried yet. With it a copy goes on where it stopped, in this program or in
/// `ddrescue`, and whoever reads the copy can tell the zeros of the medium from those that
/// stand where nothing was read.
///
/// The text is what the manual of `ddrescue` describes under "Mapfile structure": a `#`
/// begins a comment, the first line says what the copy was doing and where, and every other
/// line names a run of bytes, in order and with no gap between them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyMap {
    /// Where each run begins, and its state. It ends where the next one begins, which is
    /// always in another state.
    runs: BTreeMap<u64, RegionState>,
    size: u64,
    /// Bytes in each state.
    bytes_by_state: [u64; RegionState::ALL.len()],
    pub(crate) status: CopyStatus,
}

impl CopyMap {
    /// The map of a medium of `size` bytes, none of which was tried.
    #[must_use]
    pub fn new(size: u64) -> Self {
        let mut map = Self {
            runs: BTreeMap::new(),
            size: 0,
            bytes_by_state: [0; RegionState::ALL.len()],
            status: CopyStatus {
                position: 0,
                phase: Phase::Copying,
                pass: 1,
            },
        };
        map.append(size, RegionState::Untried);
        map
    }

    /// Bytes that it speaks of, from the first of the medium on.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// How many of them are in `state`.
    #[must_use]
    pub fn bytes_in(&self, state: RegionState) -> u64 {
        self.bytes_by_state[state as usize]
    }

    /// How many were neither read nor tried one sector at a time. What a copy still has to
    /// do says nothing against the medium.
    #[must_use]
    pub fn unresolved_bytes(&self) -> u64 {
        self.bytes_in(RegionState::Untried)
            + self.bytes_in(RegionState::Untrimmed)
            + self.bytes_in(RegionState::Unscraped)
    }

    /// Bytes that an image has to have at least, to hold all that was read.
    #[must_use]
    pub fn min_image_len(&self) -> u64 {
        self.previous_run_in(RegionState::Read, self.size)
            .map_or(0, |run| run.end)
    }

    /// Every run of bytes in one state, in order. Two that touch are in different ones.
    pub fn runs(&self) -> impl Iterator<Item = (Range<u64>, RegionState)> {
        self.runs_from(0)
    }

    /// The same map of a medium of `size` bytes, of which nobody tried what it does not
    /// speak of. `None` when something was read that would lie behind the end.
    #[must_use]
    pub fn resized(mut self, size: u64) -> Option<Self> {
        if size >= self.size {
            self.append(size - self.size, RegionState::Untried);
            return Some(self);
        }
        if self.min_image_len() > size {
            return None;
        }
        let behind: Vec<_> = self.runs_from(size).collect();
        for (run, state) in behind {
            self.bytes_by_state[state as usize] -= run.end - run.start;
        }
        self.runs.split_off(&size);
        self.size = size;
        Some(self)
    }

    /// Adds `bytes` in `state` at the end.
    fn append(&mut self, bytes: u64, state: RegionState) {
        if bytes > 0 && self.state_before(self.size) != Some(state) {
            self.runs.insert(self.size, state);
        }
        self.bytes_by_state[state as usize] += bytes;
        self.size += bytes;
    }

    /// Adds the run of bytes that a line of the text names.
    fn append_line(&mut self, words: &[&str]) -> Result<(), &'static str> {
        let (start, size, state) = parse_run(words).ok_or("it names no run of bytes")?;
        if start.checked_add(size).is_none() {
            return Err("it ends past the largest number there is");
        }
        if self.size == 0 {
            // A copy of a part of a medium begins behind the start.
            self.append(start, RegionState::Untried);
        }
        if start != self.size {
            return Err("it does not begin where the line before it ends");
        }
        self.append(size, state);
        if self.runs.len() > MAX_RUNS {
            return Err("it is one more run of bytes than a map may have");
        }
        Ok(())
    }

    /// Puts the bytes of `range` into `state`, whatever they were in.
    pub(crate) fn set(&mut self, range: Range<u64>, state: RegionState) {
        assert!(
            range.start < range.end && range.end <= self.size,
            "bytes {range:?} of a medium of {}",
            self.size
        );
        let behind = self.state_at(range.end);
        let within: Vec<_> = self
            .runs_from(range.start)
            .take_while(|(run, _)| run.start < range.end)
            .collect();
        for (run, was) in within {
            self.bytes_by_state[was as usize] -= run.end.min(range.end) - run.start;
        }
        self.bytes_by_state[state as usize] += range.end - range.start;
        // The run that begins at the end goes as well, or it would stay when it has become
        // part of this one.
        self.runs
            .extract_if(range.start..=range.end, |_, _| true)
            .for_each(drop);
        if self.state_before(range.start) != Some(state) {
            self.runs.insert(range.start, state);
        }
        if let Some(behind) = behind.filter(|behind| *behind != state) {
            self.runs.insert(range.end, behind);
        }
    }

    /// The state of the byte at `at`, if there is one.
    pub(crate) fn state_at(&self, at: u64) -> Option<RegionState> {
        let run = self.runs.range(..=at).next_back();
        run.filter(|_| at < self.size).map(|(_, &state)| state)
    }

    /// The state of the byte in front of `at`, if there is one.
    pub(crate) fn state_before(&self, at: u64) -> Option<RegionState> {
        self.state_at(at.checked_sub(1)?)
    }

    /// The first run in `state` from `from` on, without what lies before that.
    pub(crate) fn next_run_in(&self, state: RegionState, from: u64) -> Option<Range<u64>> {
        let mut runs = self.runs_from(from);
        runs.find(|(_, was)| *was == state).map(|(run, _)| run)
    }

    /// The last run in `state` up to `until`, without what lies behind that.
    pub(crate) fn previous_run_in(&self, state: RegionState, until: u64) -> Option<Range<u64>> {
        let mut end = until.min(self.size);
        for (&start, &was) in self.runs.range(..end).rev() {
            if was == state {
                return Some(start..end);
            }
            end = start;
        }
        None
    }

    /// Every run from `from` on, the first without what lies before that.
    fn runs_from(&self, from: u64) -> impl Iterator<Item = (Range<u64>, RegionState)> {
        let first = self.runs.range(..=from).next_back();
        let starts = self.runs.range(first.map_or(0, |(&start, _)| start)..);
        let ends = starts.clone().skip(1).map(|(&start, _)| start);
        starts
            .zip(ends.chain([self.size]))
            .map(move |((&start, &state), end)| (start.max(from)..end, state))
            .filter(|(run, _)| run.start < run.end)
    }
}

/// Writes the text that `ddrescue` reads, which needs no more in front of it.
impl fmt::Display for CopyMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let CopyStatus {
            position,
            phase,
            pass,
        } = self.status;
        writeln!(f, "# current_pos  current_status  current_pass")?;
        writeln!(
            f,
            "0x{position:08X}     {}               {pass}",
            phase.mark()
        )?;
        writeln!(f, "#      pos        size  status")?;
        for (run, state) in self.runs() {
            let size = run.end - run.start;
            writeln!(f, "0x{:08X}  0x{size:08X}  {}", run.start, state.mark())?;
        }
        Ok(())
    }
}

/// Reads what this or `ddrescue` wrote, from version 1.6 on, or what a person changed in it.
///
/// Nothing is taken generously: a map that was read wrong would have the zeros of a copy
/// pass for data.
impl FromStr for CopyMap {
    type Err = CopyMapError;

    fn from_str(text: &str) -> Result<Self, CopyMapError> {
        let mut lines = text.lines().zip(1_usize..).filter_map(|(line, number)| {
            let words: Vec<&str> = line
                .split_whitespace()
                .take_while(|word| !word.starts_with('#'))
                .collect();
            (!words.is_empty()).then_some((number, words))
        });

        let (number, words) = lines.next().ok_or_else(|| {
            CopyMapError("there is no line that says how far the copy was".to_owned())
        })?;
        let mut map = Self::new(0);
        map.status = parse_status(&words).map_err(|what| CopyMapError::at(number, what))?;
        for (number, words) in lines {
            map.append_line(&words)
                .map_err(|what| CopyMapError::at(number, what))?;
        }
        Ok(map)
    }
}

/// What the first line of a map says, or what is wrong with it.
fn parse_status(words: &[&str]) -> Result<CopyStatus, &'static str> {
    const UNREADABLE: &str = "it does not say how far the copy was";
    let (position, mark, pass) = match *words {
        // Older versions do not say which pass it was.
        [position, mark] => (position, mark, "1"),
        [position, mark, pass] => (position, mark, pass),
        _ => return Err(UNREADABLE),
    };
    let phase = match mark {
        // What was filled in later is marked like what was read.
        "F" => return Err("it says that the copy was filled in, so nothing tells what was read"),
        // A map that was made from the copy tells the same as any other.
        "G" => Phase::Finished,
        _ => Phase::ALL
            .into_iter()
            .find(|phase| phase.mark() == mark)
            .ok_or(UNREADABLE)?,
    };
    Ok(CopyStatus {
        position: parse_number(position).ok_or(UNREADABLE)?,
        phase,
        pass: pass.parse().map_err(|_not_a_number| UNREADABLE)?,
    })
}

/// The run of bytes that a line names: where it begins, how long it is, and its state.
fn parse_run(words: &[&str]) -> Option<(u64, u64, RegionState)> {
    let &[start, size, mark] = words else {
        return None;
    };
    let state = RegionState::ALL
        .into_iter()
        .find(|state| state.mark() == mark)?;
    let size = parse_number(size).filter(|size| *size > 0)?;
    Some((parse_number(start)?, size, state))
}

/// A number as C++ writes it: in base 16 behind `0x`, in base 8 behind `0`, or in base 10.
fn parse_number(word: &str) -> Option<u64> {
    let hexadecimal = word.strip_prefix("0x").or_else(|| word.strip_prefix("0X"));
    let (digits, base) = match (hexadecimal, word.strip_prefix('0')) {
        (Some(digits), _) => (digits, 16),
        (None, Some(digits)) if !digits.is_empty() => (digits, 8),
        (None, _) => (word, 10),
    };
    // The standard library takes a sign in front of them.
    let is_plain = digits.bytes().all(|digit| digit.is_ascii_hexdigit());
    u64::from_str_radix(digits, base).ok().filter(|_| is_plain)
}

/// A text is not the map of a copy.
#[derive(Debug, thiserror::Error)]
#[error("this is not the map of a copy: {0}")]
pub struct CopyMapError(String);

impl CopyMapError {
    fn at(line: usize, what: &str) -> Self {
        Self(format!("line {line}: {what}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{CopyMap, RegionState};

    /// A second way to hold a map: a state for each byte.
    fn plain(map: &CopyMap) -> Vec<RegionState> {
        let mut states = Vec::new();
        for (run, state) in map.runs() {
            assert_eq!(run.start, states.len() as u64, "no gap and no overlap");
            states.extend((run.start..run.end).map(|_| state));
        }
        states
    }

    #[test]
    fn a_map_says_of_every_byte_what_was_said_of_it_last() {
        const SIZE: usize = 24;
        let mut map = CopyMap::new(SIZE as u64);
        let mut states = vec![RegionState::Untried; SIZE];
        let mut drawn = 1_usize;
        for _ in 0..if cfg!(miri) { 20 } else { 4_000 } {
            // A multiplier that goes through all numbers up to the modulus, a prime.
            drawn = drawn * 7 % 5_003;
            let start = drawn % SIZE;
            let end = start + 1 + drawn / SIZE % (SIZE - start);
            let state = RegionState::ALL[drawn % RegionState::ALL.len()];
            map.set(start as u64..end as u64, state);
            states[start..end].fill(state);

            assert_eq!(plain(&map), states);
            let runs: Vec<_> = map.runs().collect();
            assert!(runs.windows(2).all(|pair| pair[0].1 != pair[1].1));
            for state in RegionState::ALL {
                let count = states.iter().filter(|was| **was == state).count();
                assert_eq!(map.bytes_in(state), count as u64);
                for at in 0..=SIZE {
                    // Every run of the state, cut at `at`.
                    let cut = |run: &(std::ops::Range<u64>, RegionState), before: bool| {
                        let (start, end) = (run.0.start, run.0.end);
                        let at = at as u64;
                        if before {
                            start..end.min(at)
                        } else {
                            start.max(at)..end
                        }
                    };
                    let mut own = runs.iter().filter(|(_, was)| *was == state);
                    let behind = own
                        .clone()
                        .map(|run| cut(run, false))
                        .find(|run| !run.is_empty());
                    assert_eq!(map.next_run_in(state, at as u64), behind);
                    let before = own.rfind(|run| !cut(run, true).is_empty());
                    assert_eq!(
                        map.previous_run_in(state, at as u64),
                        before.map(|run| cut(run, true))
                    );
                }
            }
            for at in 0..=SIZE {
                assert_eq!(map.state_at(at as u64), states.get(at).copied());
                let before = at.checked_sub(1).map(|at| states[at]);
                assert_eq!(map.state_before(at as u64), before);
            }
        }
    }
}
