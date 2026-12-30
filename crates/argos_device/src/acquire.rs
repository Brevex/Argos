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
const MIN_SKIP_DIVISOR: u64 = 32_768;
/// See [`MIN_SKIP_DIVISOR`].
const MIN_SKIP_BYTES: u64 = 64 * 1024;

/// Which part of the medium is left out at most, however many steps failed in a row.
const MAX_SKIP_DIVISOR: u64 = 100;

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
    /// Where the pass goes on: with what lies behind this, or before it when it runs backwards.
    position: u64,
    /// Bytes to leave out behind the next step that fails.
    skip_bytes: u64,
    retries: u32,
    /// What the part of the copy that this pass belongs to had to do when it began, and in a
    /// pass over the bad sectors what it has done.
    total_bytes: u64,
    retried_bytes: u64,
    /// What failed since the medium last gave something, and the state it was in before.
    unconfirmed_failures: Vec<(Range<u64>, RegionState)>,
    /// What the medium gave first and last, to be asked for again when it goes silent. The
    /// last can lie at the edge of what is bad, and fail by itself.
    samples: [Option<(u64, Vec<u8>)>; 2],
    /// As long as a step. A read has the first part of it.
    buffer: Box<[u8]>,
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
        let sector = u64::from(source.geometry().sector_size().get());
        assert_eq!(map.size(), size, "a map of another medium");
        assert!(
            map.runs().all(|(run, _)| run.start.is_multiple_of(sector)),
            "a map in other sectors than those of {sector} bytes"
        );
        let at = match map.status {
            CopyStatus {
                position: at,
                phase: Phase::Copying,
                pass: 1,
            } => at.min(size),
            // The first pass leaves nothing out but behind what failed. The other passes find
            // what they have to do in the states.
            _ => map
                .runs()
                .map(|(run, _)| run.start)
                .find(|&at| {
                    map.state_at(at) == Some(RegionState::Untried)
                        && may_be_readable(map.state_before(at))
                })
                .unwrap_or(size),
        };
        let mut passes = Self {
            source,
            pass: Pass::CopyForwards,
            position: at,
            map,
            skip_bytes: 0,
            retries,
            total_bytes: 0,
            retried_bytes: 0,
            unconfirmed_failures: Vec::with_capacity(MAX_FAILURES_IN_A_ROW),
            samples: [None, None],
            buffer: vec![0; usize::try_from(MAX_READ_BYTES).expect("a megabyte")].into(),
        };
        passes.skip_bytes = passes.fraction_of_medium(MIN_SKIP_DIVISOR);
        // A map of `ddrescue` can name any byte here.
        passes.position -= passes.position % sector;
        passes
    }

    /// What is known of the medium by now.
    #[must_use]
    pub fn map(&self) -> &CopyMap {
        &self.map
    }

    /// Whether `image` holds what the medium gives where the map says that it was read.
    ///
    /// Disks change their names from one start of a system to the next. A copy that went on
    /// from another disk would be a copy of neither. Some places are compared, the first of the
    /// medium among them, where a partition table has a number of its own.
    ///
    /// # Errors
    ///
    /// Fails when `image` cannot be read where the map says that it holds something.
    pub fn matches_image(&mut self, image: &mut (impl Read + Seek)) -> io::Result<bool> {
        let unit = self.physical_sector_bytes();
        let read = self.map.bytes_in(RegionState::Read);
        let apart = read.div_ceil(COMPARED_SAMPLES).max(1);
        let mut spots = Vec::new();
        // The bytes that were read, counted without those between them.
        let mut passed = 0;
        for (run, _) in self
            .map
            .runs()
            .filter(|(_, state)| *state == RegionState::Read)
        {
            while spots.len() as u64 * apart < (passed + run.end - run.start).min(read) {
                let at = run.start + spots.len() as u64 * apart - passed;
                let at = (at - at % unit).max(run.start);
                spots.push(at..run.end.min(at + unit));
            }
            passed += run.end - run.start;
        }
        let (mut same, mut others) = (0, 0);
        for spot in &spots {
            let Some(given) = self.probe(spot.clone()) else {
                continue;
            };
            let mut held = vec![0; given.len()];
            image.seek(SeekFrom::Start(spot.start))?;
            image.read_exact(&mut held)?;
            if held == given {
                // Where neither has anything, both say as little.
                same += u32::from(given.iter().any(|byte| *byte != 0));
                self.samples[0].get_or_insert_with(|| (spot.start, given.clone()));
                self.samples[1] = Some((spot.start, given));
            } else {
                others += 1;
            }
        }
        // A disk that somebody goes on using differs in a few places.
        Ok(spots.is_empty() || self.samples[0].is_some() && same >= others)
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
            self.keep_sample(range.end, len);
        } else if !self.record_failure(range.clone()) {
            return Ok(CopyStep::MediumLost);
        }
        self.advance(range, read.is_some());
        let (phase, pass) = self.pass.phase();
        let at = self.position;
        self.map.status = CopyStatus {
            position: at,
            phase,
            pass,
        };
        Ok(CopyStep::Attempted(self.progress()))
    }

    /// Reads `range` into the first part of the buffer, and says how much that is. `None` when
    /// it fails.
    fn read_into_buffer(&mut self, range: &Range<u64>) -> Option<usize> {
        let len = usize::try_from(range.end - range.start).expect("no read is longer than a step");
        let lba = self.lba(range.start);
        let read = self.source.read_at(lba, &mut self.buffer[..len]);
        read.is_ok().then_some(len)
    }

    /// Notes that `range` failed. `false` when that says nothing of it, because the medium is
    /// not there.
    fn record_failure(&mut self, range: Range<u64>) -> bool {
        let was = self.map.state_at(range.start).expect("it is on the medium");
        let state = match self.pass {
            Pass::CopyForwards | Pass::CopyBackwards | Pass::SweepRest => RegionState::Untrimmed,
            _ => RegionState::Bad,
        };
        self.map.set(range.clone(), state);
        self.unconfirmed_failures.push((range, was));
        if self.unconfirmed_failures.len() < MAX_FAILURES_IN_A_ROW {
            return true;
        }
        let is_there = self.still_answers();
        if is_there {
            self.unconfirmed_failures.clear();
        } else {
            self.undo_unanswered();
        }
        is_there
    }

    /// What to read next, going on to the pass that has something to read.
    fn next_read(&mut self) -> Option<Range<u64>> {
        loop {
            let (map, at) = (&self.map, self.position);
            let step = |run: Range<u64>| {
                run.start..run.end.min(next_multiple_after(run.start, MAX_READ_BYTES))
            };
            let unit = self.physical_sector_bytes();
            let first =
                |run: Range<u64>| run.start..run.end.min(next_multiple_after(run.start, unit));
            let last =
                |run: Range<u64>| run.start.max(last_multiple_before(run.end, unit))..run.end;
            let next = match self.pass {
                Pass::CopyForwards | Pass::SweepRest => {
                    map.next_run_in(RegionState::Untried, at).map(step)
                }
                Pass::CopyBackwards => self.next_read_backwards(),
                Pass::TrimEdges | Pass::TrimSweptEdges => self.next_untrimmed_edge(),
                Pass::ScrapeShortRuns => self.next_short_run().map(first),
                Pass::ScrapeLongRuns => map.next_run_in(RegionState::Unscraped, at).map(first),
                Pass::Retry(_) if self.pass.is_backwards() => {
                    map.previous_run_in(RegionState::Bad, at).map(last)
                }
                Pass::Retry(_) => map.next_run_in(RegionState::Bad, at).map(first),
            };
            if next.is_some() {
                return next;
            }
            let is_bad = self.map.bytes_in(RegionState::Bad) > 0;
            self.pass = self.pass.next(if is_bad { self.retries } else { 0 })?;
            let size = self.map.size();
            self.position = if self.pass.is_backwards() { size } else { 0 };
            match self.pass {
                Pass::CopyBackwards => self.total_bytes = self.map.unresolved_bytes(),
                Pass::Retry(_) => {
                    (self.total_bytes, self.retried_bytes) =
                        (self.map.bytes_in(RegionState::Bad), 0);
                }
                _ => {}
            }
        }
    }

    /// The end of the last stretch before here that was left out, when what comes next was
    /// read. The end of the medium speaks against it as little.
    fn next_read_backwards(&mut self) -> Option<Range<u64>> {
        while let Some(run) = self
            .map
            .previous_run_in(RegionState::Untried, self.position)
        {
            if may_be_readable(self.map.state_at(run.end)) {
                return Some(run.start.max(last_multiple_before(run.end, MAX_READ_BYTES))..run.end);
            }
            self.position = run.start;
        }
        None
    }

    /// The next sector at an edge of what failed, on the side of which everything reads.
    fn next_untrimmed_edge(&mut self) -> Option<Range<u64>> {
        let unit = self.physical_sector_bytes();
        while let Some(run) = self.map.next_run_in(RegionState::Untrimmed, self.position) {
            let around = [self.map.state_before(run.start), self.map.state_at(run.end)];
            if may_be_readable(around[0]) {
                return Some(run.start..run.end.min(next_multiple_after(run.start, unit)));
            }
            if may_be_readable(around[1]) {
                return Some(run.start.max(last_multiple_before(run.end, unit))..run.end);
            }
            // What nobody tried yet beside it can turn out to read.
            if !around.contains(&Some(RegionState::Untried)) {
                self.map.set(run.clone(), RegionState::Unscraped);
            }
            self.position = run.end;
        }
        None
    }

    /// The next stretch between two bad edges that is a short one.
    fn next_short_run(&mut self) -> Option<Range<u64>> {
        while let Some(run) = self.map.next_run_in(RegionState::Unscraped, self.position) {
            if run.end - run.start <= MAX_SHORT_RUN_BYTES {
                return Some(run);
            }
            self.position = run.end;
        }
        None
    }

    /// Goes on behind `range`, or before it, after it was read or failed to be.
    fn advance(&mut self, range: Range<u64>, is_read: bool) {
        match self.pass {
            Pass::CopyForwards => {
                self.position = range.end;
                if is_read {
                    self.skip_bytes = self.fraction_of_medium(MIN_SKIP_DIVISOR);
                } else {
                    let end = range.end.saturating_add(self.skip_bytes);
                    self.position = end.min(self.map.size());
                    self.skip_bytes =
                        (self.skip_bytes * 2).min(self.fraction_of_medium(MAX_SKIP_DIVISOR));
                }
            }
            Pass::CopyBackwards => {
                // Behind a step that fails lies what is bad, and nothing says how far.
                let rest = self.map.previous_run_in(RegionState::Untried, range.start);
                let rest = rest.filter(|run| !is_read && run.end == range.start);
                self.position = rest.map_or(range.start, |run| run.start);
            }
            // These find their next place in the states around it.
            Pass::TrimEdges | Pass::TrimSweptEdges => {}
            Pass::SweepRest | Pass::ScrapeShortRuns | Pass::ScrapeLongRuns => {
                self.position = range.end;
            }
            Pass::Retry(_) => {
                self.retried_bytes += range.end - range.start;
                let is_backwards = self.pass.is_backwards();
                self.position = if is_backwards { range.start } else { range.end };
            }
        }
    }

    fn progress(&self) -> CopyProgress {
        let sector = u64::from(self.source.geometry().sector_size().get());
        let sectors = |bytes: u64| bytes / sector;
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

    /// Keeps the last sector of the `len` bytes that were just read, which end at `end`.
    fn keep_sample(&mut self, end: u64, len: usize) {
        let unit = usize::try_from(self.physical_sector_bytes()).unwrap_or(usize::MAX);
        let last = &self.buffer[len.saturating_sub(unit)..len];
        let last = Some((end - last.len() as u64, last.to_vec()));
        if self.samples[0].is_none() {
            self.samples[0].clone_from(&last);
        }
        self.samples[1] = last;
    }

    /// Whether the medium still gives what it gave before.
    ///
    /// One that gave nothing yet is asked in more than a hundred places by the first pass, and
    /// after that no other pass will get anything from it.
    fn still_answers(&mut self) -> bool {
        let known: Vec<_> = self.samples.iter().flatten().cloned().collect();
        let mut gives = |(at, bytes): &(u64, Vec<u8>)| {
            let range = *at..at + bytes.len() as u64;
            self.probe(range).is_some_and(|given| given == *bytes)
        };
        known.iter().any(&mut gives) || known.is_empty() && self.pass == Pass::CopyForwards
    }

    /// What the medium gives at `range`.
    fn probe(&mut self, range: Range<u64>) -> Option<Vec<u8>> {
        let mut bytes = vec![0; usize::try_from(range.end - range.start).ok()?];
        let read = self.source.read_at(self.lba(range.start), &mut bytes);
        read.ok().map(|()| bytes)
    }

    /// Forgets what failed while the medium was not there.
    fn undo_unanswered(&mut self) {
        for (range, was) in self.unconfirmed_failures.drain(..).rev() {
            if self.pass == Pass::CopyForwards {
                self.position = range.start;
            }
            self.map.set(range, was);
        }
        let (phase, pass) = self.pass.phase();
        self.map.status = CopyStatus {
            position: self.position,
            phase,
            pass,
        };
    }

    /// One part in `share` of the medium, to be left out.
    fn fraction_of_medium(&self, share: u64) -> u64 {
        let part = (self.map.size() / share).max(MIN_SKIP_BYTES);
        part.next_multiple_of(self.physical_sector_bytes())
    }

    /// Bytes that fail together, and are tried together when it comes to single sectors.
    fn physical_sector_bytes(&self) -> u64 {
        u64::from(self.source.physical_sector().get())
    }

    fn lba(&self, at: u64) -> Lba {
        Lba::new(at / u64::from(self.source.geometry().sector_size().get()))
    }
}

/// Whether what lies on this side of a stretch says that it may read. Past either end of the
/// medium nothing says otherwise.
fn may_be_readable(side: Option<RegionState>) -> bool {
    matches!(side, None | Some(RegionState::Read))
}

/// The first multiple of `unit` behind `at`.
fn next_multiple_after(at: u64, unit: u64) -> u64 {
    (at - at % unit).saturating_add(unit)
}

/// The last multiple of `unit` before `end`, which is not zero.
fn last_multiple_before(end: u64, unit: u64) -> u64 {
    (end - 1) / unit * unit
}

/// Most runs that a map may have.
///
/// They are kept in memory, and a text can name any number of them (`A-BOUNDED-ALLOC`). A
/// disk with half a million separate bad places would need days of failed reads to show
/// them.
const MAX_RUNS: usize = 1 << 20;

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
///
/// ```
/// use argos_device::acquire::{CopyMap, RegionState};
///
/// let map: CopyMap = "
///     ## current_pos  current_status  current_pass
///     0x3000         +               1
///     ##  pos   size  status
///     0x0000  0x2000  +
///     0x2000  0x1000  -
/// "
/// .parse()?;
/// assert_eq!(map.size(), 0x3000);
/// assert_eq!(map.bytes_in(RegionState::Bad), 0x1000);
/// # Ok::<(), argos_device::acquire::CopyMapError>(())
/// ```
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
            position: at,
            phase,
            pass,
        } = self.status;
        writeln!(f, "# current_pos  current_status  current_pass")?;
        writeln!(f, "0x{at:08X}     {}               {pass}", phase.mark())?;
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
            let words = line.split_whitespace();
            // Behind a `#` that begins a word stands a comment.
            let words: Vec<&str> = words.take_while(|word| !word.starts_with('#')).collect();
            (!words.is_empty()).then_some((number, words))
        });

        let (number, words) = lines.next().ok_or_else(|| {
            CopyMapError("there is no line that says how far the copy was".to_owned())
        })?;
        let mut map = Self::new(0);
        map.status = parse_status(&words).map_err(|what| CopyMapError::at(number, what))?;

        for (number, words) in lines {
            let (start, size, state) = parse_run(&words)
                .ok_or_else(|| CopyMapError::at(number, "it names no run of bytes"))?;
            let end = start.checked_add(size).ok_or_else(|| {
                CopyMapError::at(number, "it ends past the largest number there is")
            })?;
            if map.size == 0 {
                // A copy of a part of a medium begins behind the start.
                map.append(start, RegionState::Untried);
            }
            if start != map.size {
                return Err(CopyMapError::at(
                    number,
                    "it does not begin where the line before it ends",
                ));
            }
            map.append(end - start, state);
            if map.runs.len() > MAX_RUNS {
                return Err(CopyMapError::at(
                    number,
                    "it is one more run of bytes than a map may have",
                ));
            }
        }
        Ok(map)
    }
}

/// What the first line of a map says, or what is wrong with it.
fn parse_status(words: &[&str]) -> Result<CopyStatus, &'static str> {
    let (at, mark, pass) = match *words {
        // Older versions do not say which pass it was.
        [at, mark] => (at, mark, "1"),
        [at, mark, pass] => (at, mark, pass),
        _ => return Err("it does not say how far the copy was"),
    };
    let phase = match mark {
        // What was filled in later is marked like what was read.
        "F" => return Err("it says that the copy was filled in, so nothing tells what was read"),
        // A map that was made from the copy tells the same as any other.
        "G" => Some(Phase::Finished),
        _ => Phase::ALL.into_iter().find(|phase| phase.mark() == mark),
    };
    let work = || {
        Some(CopyStatus {
            position: parse_number(at)?,
            phase: phase?,
            pass: pass.parse().ok()?,
        })
    };
    work().ok_or("it does not say how far the copy was")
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
