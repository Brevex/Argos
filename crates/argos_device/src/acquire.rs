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
//! A [`Map`] says what each byte came to. Whoever drives a copy, one [`Passes::step`] at a
//! time, can end it after any of them and go on from the map, on the same day or not.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;

use crate::map::{Map, Phase, State, Work};
use crate::{Lba, Source};

/// Bytes read at once where nothing failed yet.
///
/// A disk gives its full speed at this size, also behind a USB bridge that takes one command
/// at a time, and backwards most of it. One that fails costs a single failed read.
const STEP_BYTES: u64 = 1024 * 1024;

/// Which part of the medium is left out behind the first step that fails, and the least it can
/// be. `ddrescue` found the share with disks that have a dead head: less takes more failed
/// reads to get over a bad stretch, and more leaves more to be read backwards.
const SKIP_SHARE: u64 = 32_768;
/// See [`SKIP_SHARE`].
const LEAST_SKIP: u64 = 64 * 1024;

/// Which part of the medium is left out at most, however many steps failed in a row.
const MOST_SKIP_SHARE: u64 = 100;

/// Longest stretch between two bad edges that is read before the longer ones: what a step in
/// front of and one behind a bad place leave.
const SHORT_BYTES: u64 = 2 * STEP_BYTES;

/// Failed reads in a row after which a medium has to show that it is still there.
///
/// One that dropped out of the system fails every read at once, and all of it would be taken
/// for bad. To show it costs a read and two seeks, which is nothing beside so many failed ones.
const SILENT_READS: usize = 8;

/// Places of an image that are compared with the medium before a copy goes on.
///
/// They lie all over what was read, so that some hold data on any disk that was in use.
const SPOTS: u64 = 64;

/// How far a copy has got, in sectors.
///
/// Its parts count different things: the first the medium, the second only what the first
/// left behind, and the last the sectors that failed by themselves. One figure for all would
/// need a rate of exchange between a healthy sector and a dying one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Progress {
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
pub enum Step {
    /// Something was read, or failed to.
    Tried(Progress),
    /// Nothing is left to try.
    Over,
    /// The medium no longer gives what it gave before, or gave nothing in the whole first pass.
    /// What failed since it last gave something says nothing about it, and counts as not tried.
    Lost,
}

/// The passes in their order. See the [module](self).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    Forwards,
    Backwards,
    Edges,
    Rest,
    EdgesOfRest,
    Short,
    Long,
    /// The bad sectors, for so many times.
    Again(u32),
}

impl Pass {
    /// The pass after this one, when the bad sectors are tried `retries` times.
    fn next(self, retries: u32) -> Option<Self> {
        Some(match self {
            Self::Forwards => Self::Backwards,
            Self::Backwards => Self::Edges,
            Self::Edges => Self::Rest,
            Self::Rest => Self::EdgesOfRest,
            Self::EdgesOfRest => Self::Short,
            Self::Short => Self::Long,
            Self::Long if retries > 0 => Self::Again(1),
            Self::Again(times) if times < retries => Self::Again(times + 1),
            Self::Long | Self::Again(_) => return None,
        })
    }

    /// Whether it begins at the end of the medium.
    ///
    /// The sectors that were tried one by one were tried forwards, so the first time that they
    /// are tried again is backwards.
    fn is_backwards(self) -> bool {
        match self {
            Self::Backwards => true,
            Self::Again(times) => times % 2 == 1,
            _ => false,
        }
    }

    /// What `ddrescue` calls it.
    fn name(self) -> (Phase, u32) {
        match self {
            Self::Forwards => (Phase::Copying, 1),
            Self::Backwards => (Phase::Copying, 2),
            Self::Edges | Self::EdgesOfRest => (Phase::Trimming, 1),
            Self::Rest => (Phase::Sweeping, 1),
            Self::Short | Self::Long => (Phase::Scraping, 1),
            Self::Again(times) => (Phase::Retrying, times),
        }
    }
}

/// The passes of a copy over its medium.
#[derive(Debug)]
pub struct Passes {
    source: Source,
    map: Map,
    pass: Pass,
    /// Where the pass goes on: with what lies behind this, or before it when it runs backwards.
    at: u64,
    /// Bytes to leave out behind the next step that fails.
    skip: u64,
    retries: u32,
    /// What the part of the copy that this pass belongs to had to do when it began, and in a
    /// pass over the bad sectors what it has done.
    total: u64,
    done: u64,
    /// What failed since the medium last gave something, and the state it was in before.
    silent: Vec<(Range<u64>, State)>,
    /// What the medium gave first and last, to be asked for again when it goes silent. The
    /// last can lie at the edge of what is bad, and fail by itself.
    known: [Option<(u64, Vec<u8>)>; 2],
    /// As long as a step. A read has the first part of it.
    buf: Box<[u8]>,
}

impl Passes {
    /// The passes over what `map` has as not read of `source`, trying a sector that failed by
    /// itself `retries` times more.
    ///
    /// # Panics
    ///
    /// Panics when the map is of a medium of another size, or has a run that is not made of
    /// whole sectors.
    #[must_use]
    pub fn new(source: Source, map: Map, retries: u32) -> Self {
        let size = source.geometry().capacity_bytes();
        let sector = u64::from(source.geometry().sector_size().get());
        assert_eq!(map.size(), size, "a map of another medium");
        assert!(
            map.runs().all(|(run, _)| run.start.is_multiple_of(sector)),
            "a map in other sectors than those of {sector} bytes"
        );
        let at = match map.work {
            Work {
                at,
                phase: Phase::Copying,
                pass: 1,
            } => at.min(size),
            // The first pass leaves nothing out but behind what failed. The other passes find
            // what they have to do in the states.
            _ => map
                .runs()
                .map(|(run, _)| run.start)
                .find(|&at| {
                    map.state_at(at) == Some(State::Untried) && is_healthy(map.state_before(at))
                })
                .unwrap_or(size),
        };
        let mut passes = Self {
            source,
            pass: Pass::Forwards,
            at,
            map,
            skip: 0,
            retries,
            total: 0,
            done: 0,
            silent: Vec::with_capacity(SILENT_READS),
            known: [None, None],
            buf: vec![0; usize::try_from(STEP_BYTES).expect("a megabyte")].into(),
        };
        passes.skip = passes.part(SKIP_SHARE);
        // A map of `ddrescue` can name any byte here.
        passes.at -= passes.at % sector;
        passes
    }

    /// What is known of the medium by now.
    #[must_use]
    pub fn map(&self) -> &Map {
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
    pub fn agrees_with(&mut self, image: &mut (impl Read + Seek)) -> io::Result<bool> {
        let unit = self.unit();
        let read = self.map.bytes(State::Read);
        let apart = read.div_ceil(SPOTS).max(1);
        let mut spots = Vec::new();
        // The bytes that were read, counted without those between them.
        let mut passed = 0;
        for (run, _) in self.map.runs().filter(|(_, state)| *state == State::Read) {
            while spots.len() as u64 * apart < (passed + run.end - run.start).min(read) {
                let at = run.start + spots.len() as u64 * apart - passed;
                let at = (at - at % unit).max(run.start);
                spots.push(at..run.end.min(at + unit));
            }
            passed += run.end - run.start;
        }
        let (mut same, mut others) = (0, 0);
        for spot in &spots {
            let Some(given) = self.ask(spot.clone()) else {
                continue;
            };
            let mut held = vec![0; given.len()];
            image.seek(SeekFrom::Start(spot.start))?;
            image.read_exact(&mut held)?;
            if held == given {
                // Where neither has anything, both say as little.
                same += u32::from(given.iter().any(|byte| *byte != 0));
                self.known[0].get_or_insert_with(|| (spot.start, given.clone()));
                self.known[1] = Some((spot.start, given));
            } else {
                others += 1;
            }
        }
        // A disk that somebody goes on using differs in a few places.
        Ok(spots.is_empty() || self.known[0].is_some() && same >= others)
    }

    /// Makes the next read, and writes what it gave into `image` at the same place.
    ///
    /// # Errors
    ///
    /// Fails when `image` cannot be written. The map then does not have as read what the read
    /// gave. Damage of the medium is what the map is for.
    pub fn step(&mut self, image: &mut (impl Write + Seek)) -> io::Result<Step> {
        let Some(range) = self.next() else {
            self.map.work = Work {
                at: self.map.size(),
                phase: Phase::Finished,
                pass: 1,
            };
            return Ok(Step::Over);
        };
        let read = self.read(&range);
        if let Some(len) = read {
            image.seek(SeekFrom::Start(range.start))?;
            image.write_all(&self.buf[..len])?;
            self.map.set(range.clone(), State::Read);
            self.silent.clear();
            self.remember(range.end, len);
        } else if !self.fail(range.clone()) {
            return Ok(Step::Lost);
        }
        self.pass_over(range, read.is_some());
        let (phase, pass) = self.pass.name();
        let at = self.at;
        self.map.work = Work { at, phase, pass };
        Ok(Step::Tried(self.progress()))
    }

    /// Reads `range` into the first part of the buffer, and says how much that is. `None` when
    /// it fails.
    fn read(&mut self, range: &Range<u64>) -> Option<usize> {
        let len = usize::try_from(range.end - range.start).expect("no read is longer than a step");
        let lba = self.lba(range.start);
        let read = self.source.read_at(lba, &mut self.buf[..len]);
        read.is_ok().then_some(len)
    }

    /// Notes that `range` failed. `false` when that says nothing of it, because the medium is
    /// not there.
    fn fail(&mut self, range: Range<u64>) -> bool {
        let was = self.map.state_at(range.start).expect("it is on the medium");
        let state = match self.pass {
            Pass::Forwards | Pass::Backwards | Pass::Rest => State::Untrimmed,
            _ => State::Bad,
        };
        self.map.set(range.clone(), state);
        self.silent.push((range, was));
        if self.silent.len() < SILENT_READS {
            return true;
        }
        let is_there = self.is_there();
        if is_there {
            self.silent.clear();
        } else {
            self.take_back();
        }
        is_there
    }

    /// What to read next, going on to the pass that has something to read.
    fn next(&mut self) -> Option<Range<u64>> {
        loop {
            let (map, at) = (&self.map, self.at);
            let step = |run: Range<u64>| run.start..run.end.min(up_to(run.start, STEP_BYTES));
            let unit = self.unit();
            let first = |run: Range<u64>| run.start..run.end.min(up_to(run.start, unit));
            let last = |run: Range<u64>| run.start.max(down_from(run.end, unit))..run.end;
            let next = match self.pass {
                Pass::Forwards | Pass::Rest => map.first(State::Untried, at).map(step),
                Pass::Backwards => self.next_backwards(),
                Pass::Edges | Pass::EdgesOfRest => self.next_edge(),
                Pass::Short => self.next_short().map(first),
                Pass::Long => map.first(State::Unscraped, at).map(first),
                Pass::Again(_) if self.pass.is_backwards() => map.last(State::Bad, at).map(last),
                Pass::Again(_) => map.first(State::Bad, at).map(first),
            };
            if next.is_some() {
                return next;
            }
            let is_bad = self.map.bytes(State::Bad) > 0;
            self.pass = self.pass.next(if is_bad { self.retries } else { 0 })?;
            let size = self.map.size();
            self.at = if self.pass.is_backwards() { size } else { 0 };
            match self.pass {
                Pass::Backwards => self.total = self.map.left(),
                Pass::Again(_) => (self.total, self.done) = (self.map.bytes(State::Bad), 0),
                _ => {}
            }
        }
    }

    /// The end of the last stretch before here that was left out, when what comes next was
    /// read. The end of the medium speaks against it as little.
    fn next_backwards(&mut self) -> Option<Range<u64>> {
        while let Some(run) = self.map.last(State::Untried, self.at) {
            if is_healthy(self.map.state_at(run.end)) {
                return Some(run.start.max(down_from(run.end, STEP_BYTES))..run.end);
            }
            self.at = run.start;
        }
        None
    }

    /// The next sector at an edge of what failed, on the side of which everything reads.
    fn next_edge(&mut self) -> Option<Range<u64>> {
        let unit = self.unit();
        while let Some(run) = self.map.first(State::Untrimmed, self.at) {
            let around = [self.map.state_before(run.start), self.map.state_at(run.end)];
            if is_healthy(around[0]) {
                return Some(run.start..run.end.min(up_to(run.start, unit)));
            }
            if is_healthy(around[1]) {
                return Some(run.start.max(down_from(run.end, unit))..run.end);
            }
            // What nobody tried yet beside it can turn out to read.
            if !around.contains(&Some(State::Untried)) {
                self.map.set(run.clone(), State::Unscraped);
            }
            self.at = run.end;
        }
        None
    }

    /// The next stretch between two bad edges that is a short one.
    fn next_short(&mut self) -> Option<Range<u64>> {
        while let Some(run) = self.map.first(State::Unscraped, self.at) {
            if run.end - run.start <= SHORT_BYTES {
                return Some(run);
            }
            self.at = run.end;
        }
        None
    }

    /// Goes on behind `range`, or before it, after it was read or failed to be.
    fn pass_over(&mut self, range: Range<u64>, is_read: bool) {
        match self.pass {
            Pass::Forwards => {
                self.at = range.end;
                if is_read {
                    self.skip = self.part(SKIP_SHARE);
                } else {
                    let end = range.end.saturating_add(self.skip);
                    self.at = end.min(self.map.size());
                    self.skip = (self.skip * 2).min(self.part(MOST_SKIP_SHARE));
                }
            }
            Pass::Backwards => {
                // Behind a step that fails lies what is bad, and nothing says how far.
                let rest = self.map.last(State::Untried, range.start);
                let rest = rest.filter(|run| !is_read && run.end == range.start);
                self.at = rest.map_or(range.start, |run| run.start);
            }
            // These find their next place in the states around it.
            Pass::Edges | Pass::EdgesOfRest => {}
            Pass::Rest | Pass::Short | Pass::Long => self.at = range.end,
            Pass::Again(_) => {
                self.done += range.end - range.start;
                let is_backwards = self.pass.is_backwards();
                self.at = if is_backwards { range.start } else { range.end };
            }
        }
    }

    fn progress(&self) -> Progress {
        let sector = u64::from(self.source.geometry().sector_size().get());
        let sectors = |bytes: u64| bytes / sector;
        match self.pass {
            Pass::Forwards => Progress::Swept {
                done: sectors(self.at),
                total: sectors(self.map.size()),
            },
            Pass::Again(_) => Progress::Retried {
                done: sectors(self.done),
                total: sectors(self.total),
            },
            _ => Progress::Refined {
                done: sectors(self.total - self.map.left()),
                total: sectors(self.total),
            },
        }
    }

    /// Keeps the last sector of the `len` bytes that were just read, which end at `end`.
    fn remember(&mut self, end: u64, len: usize) {
        let unit = usize::try_from(self.unit()).unwrap_or(usize::MAX);
        let last = &self.buf[len.saturating_sub(unit)..len];
        let last = Some((end - last.len() as u64, last.to_vec()));
        if self.known[0].is_none() {
            self.known[0].clone_from(&last);
        }
        self.known[1] = last;
    }

    /// Whether the medium still gives what it gave before.
    ///
    /// One that gave nothing yet is asked in more than a hundred places by the first pass, and
    /// after that no other pass will get anything from it.
    fn is_there(&mut self) -> bool {
        let known: Vec<_> = self.known.iter().flatten().cloned().collect();
        let mut gives = |(at, bytes): &(u64, Vec<u8>)| {
            let range = *at..at + bytes.len() as u64;
            self.ask(range).is_some_and(|given| given == *bytes)
        };
        known.iter().any(&mut gives) || known.is_empty() && self.pass == Pass::Forwards
    }

    /// What the medium gives at `range`.
    fn ask(&mut self, range: Range<u64>) -> Option<Vec<u8>> {
        let mut bytes = vec![0; usize::try_from(range.end - range.start).ok()?];
        let read = self.source.read_at(self.lba(range.start), &mut bytes);
        read.ok().map(|()| bytes)
    }

    /// Forgets what failed while the medium was not there.
    fn take_back(&mut self) {
        for (range, was) in self.silent.drain(..).rev() {
            if self.pass == Pass::Forwards {
                self.at = range.start;
            }
            self.map.set(range, was);
        }
        let (phase, pass) = self.pass.name();
        self.map.work = Work {
            at: self.at,
            phase,
            pass,
        };
    }

    /// One part in `share` of the medium, to be left out.
    fn part(&self, share: u64) -> u64 {
        let part = (self.map.size() / share).max(LEAST_SKIP);
        part.next_multiple_of(self.unit())
    }

    /// Bytes that fail together, and are tried together when it comes to single sectors.
    fn unit(&self) -> u64 {
        u64::from(self.source.physical_sector().get())
    }

    fn lba(&self, at: u64) -> Lba {
        Lba::new(at / u64::from(self.source.geometry().sector_size().get()))
    }
}

/// Whether what lies on this side of a stretch says that it may read. Past either end of the
/// medium nothing says otherwise.
fn is_healthy(side: Option<State>) -> bool {
    matches!(side, None | Some(State::Read))
}

/// The first multiple of `unit` behind `at`.
fn up_to(at: u64, unit: u64) -> u64 {
    (at - at % unit).saturating_add(unit)
}

/// The last multiple of `unit` before `end`, which is not zero.
fn down_from(end: u64, unit: u64) -> u64 {
    (end - 1) / unit * unit
}
