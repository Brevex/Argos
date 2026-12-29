//! What a copy has of its medium, in the format of the map that GNU `ddrescue` keeps.
//!
//! The copy of a failing disk can take days, and a disk that drops out, a power cut or
//! whoever started it can end it early. The map says what was read, what failed and what
//! nobody tried yet. With it a copy goes on where it stopped, in this program or in
//! `ddrescue`, and whoever reads the copy can tell the zeros of the medium from those that
//! stand where nothing was read.
//!
//! The text is what the manual of `ddrescue` describes under "Mapfile structure": a `#`
//! begins a comment, the first line says what the copy was doing and where, and every other
//! line names a run of bytes, in order and with no gap between them.
//!
//! ```
//! use argos_device::map::{Map, State};
//!
//! let map: Map = "
//!     ## current_pos  current_status  current_pass
//!     0x3000         +               1
//!     ##  pos   size  status
//!     0x0000  0x2000  +
//!     0x2000  0x1000  -
//! "
//! .parse()?;
//! assert_eq!(map.size(), 0x3000);
//! assert_eq!(map.bytes(State::Bad), 0x1000);
//! # Ok::<(), argos_device::map::MapError>(())
//! ```

use std::backtrace::{Backtrace, BacktraceStatus};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::ops::Range;
use std::str::FromStr;

/// Most runs that a map may have.
///
/// They are kept in memory, and a text can name any number of them (`A-BOUNDED-ALLOC`). A
/// disk with half a million separate bad places would need days of failed reads to show
/// them.
const MAX_RUNS: usize = 1 << 20;

/// What is known of a run of bytes, the least first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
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

impl State {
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
pub(crate) struct Work {
    pub(crate) at: u64,
    pub(crate) phase: Phase,
    pub(crate) pass: u32,
}

/// What is known of every byte of a medium that was copied, or is being copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Map {
    /// Where each run begins, and its state. It ends where the next one begins, which is
    /// always in another state.
    runs: BTreeMap<u64, State>,
    size: u64,
    /// Bytes in each state.
    bytes: [u64; State::ALL.len()],
    pub(crate) work: Work,
}

impl Map {
    /// The map of a medium of `size` bytes, none of which was tried.
    #[must_use]
    pub fn new(size: u64) -> Self {
        let mut map = Self {
            runs: BTreeMap::new(),
            size: 0,
            bytes: [0; State::ALL.len()],
            work: Work {
                at: 0,
                phase: Phase::Copying,
                pass: 1,
            },
        };
        map.push(size, State::Untried);
        map
    }

    /// Bytes that it speaks of, from the first of the medium on.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// How many of them are in `state`.
    #[must_use]
    pub fn bytes(&self, state: State) -> u64 {
        self.bytes[state as usize]
    }

    /// How many were neither read nor tried one sector at a time. What a copy still has to
    /// do says nothing against the medium.
    #[must_use]
    pub fn left(&self) -> u64 {
        self.bytes(State::Untried) + self.bytes(State::Untrimmed) + self.bytes(State::Unscraped)
    }

    /// Bytes that an image has to have at least, to hold all that was read.
    #[must_use]
    pub fn image_len(&self) -> u64 {
        self.last(State::Read, self.size).map_or(0, |run| run.end)
    }

    /// Every run of bytes in one state, in order. Two that touch are in different ones.
    pub fn runs(&self) -> impl Iterator<Item = (Range<u64>, State)> {
        self.runs_from(0)
    }

    /// The same map of a medium of `size` bytes, of which nobody tried what it does not
    /// speak of. `None` when something was read that would lie behind the end.
    #[must_use]
    pub fn resized(mut self, size: u64) -> Option<Self> {
        if size >= self.size {
            self.push(size - self.size, State::Untried);
            return Some(self);
        }
        if self.image_len() > size {
            return None;
        }
        let behind: Vec<_> = self.runs_from(size).collect();
        for (run, state) in behind {
            self.bytes[state as usize] -= run.end - run.start;
        }
        self.runs.split_off(&size);
        self.size = size;
        Some(self)
    }

    /// Adds `bytes` in `state` at the end.
    fn push(&mut self, bytes: u64, state: State) {
        if bytes > 0 && self.state_before(self.size) != Some(state) {
            self.runs.insert(self.size, state);
        }
        self.bytes[state as usize] += bytes;
        self.size += bytes;
    }

    /// Puts the bytes of `range` into `state`, whatever they were in.
    pub(crate) fn set(&mut self, range: Range<u64>, state: State) {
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
            self.bytes[was as usize] -= run.end.min(range.end) - run.start;
        }
        self.bytes[state as usize] += range.end - range.start;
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
    pub(crate) fn state_at(&self, at: u64) -> Option<State> {
        let run = self.runs.range(..=at).next_back();
        run.filter(|_| at < self.size).map(|(_, &state)| state)
    }

    /// The state of the byte in front of `at`, if there is one.
    pub(crate) fn state_before(&self, at: u64) -> Option<State> {
        self.state_at(at.checked_sub(1)?)
    }

    /// The first run in `state` from `from` on, without what lies before that.
    pub(crate) fn first(&self, state: State, from: u64) -> Option<Range<u64>> {
        let mut runs = self.runs_from(from);
        runs.find(|(_, was)| *was == state).map(|(run, _)| run)
    }

    /// The last run in `state` up to `until`, without what lies behind that.
    pub(crate) fn last(&self, state: State, until: u64) -> Option<Range<u64>> {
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
    fn runs_from(&self, from: u64) -> impl Iterator<Item = (Range<u64>, State)> {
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
impl fmt::Display for Map {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Work { at, phase, pass } = self.work;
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
impl FromStr for Map {
    type Err = MapError;

    fn from_str(text: &str) -> Result<Self, MapError> {
        let mut lines = text.lines().zip(1_usize..).filter_map(|(line, number)| {
            let words = line.split_whitespace();
            // Behind a `#` that begins a word stands a comment.
            let words: Vec<&str> = words.take_while(|word| !word.starts_with('#')).collect();
            (!words.is_empty()).then_some((number, words))
        });

        let (number, words) = lines
            .next()
            .ok_or_else(|| MapError::new("there is no line that says how far the copy was"))?;
        let mut map = Self::new(0);
        map.work = work(&words).map_err(|what| MapError::at(number, what))?;

        for (number, words) in lines {
            let (start, size, state) =
                run(&words).ok_or_else(|| MapError::at(number, "it names no run of bytes"))?;
            let end = start
                .checked_add(size)
                .ok_or_else(|| MapError::at(number, "it ends past the largest number there is"))?;
            if map.size == 0 {
                // A copy of a part of a medium begins behind the start.
                map.push(start, State::Untried);
            }
            if start != map.size {
                return Err(MapError::at(
                    number,
                    "it does not begin where the line before it ends",
                ));
            }
            map.push(end - start, state);
            if map.runs.len() > MAX_RUNS {
                return Err(MapError::at(
                    number,
                    "it is one more run of bytes than a map may have",
                ));
            }
        }
        Ok(map)
    }
}

/// What the first line of a map says, or what is wrong with it.
fn work(words: &[&str]) -> Result<Work, &'static str> {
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
        Some(Work {
            at: number(at)?,
            phase: phase?,
            pass: pass.parse().ok()?,
        })
    };
    work().ok_or("it does not say how far the copy was")
}

/// The run of bytes that a line names: where it begins, how long it is, and its state.
fn run(words: &[&str]) -> Option<(u64, u64, State)> {
    let &[start, size, mark] = words else {
        return None;
    };
    let state = State::ALL.into_iter().find(|state| state.mark() == mark)?;
    let size = number(size).filter(|size| *size > 0)?;
    Some((number(start)?, size, state))
}

/// A number as C++ writes it: in base 16 behind `0x`, in base 8 behind `0`, or in base 10.
fn number(word: &str) -> Option<u64> {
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
#[derive(Debug)]
pub struct MapError {
    /// The line that is wrong, when it is a line.
    line: Option<usize>,
    what: &'static str,
    backtrace: Backtrace,
}

impl MapError {
    fn new(what: &'static str) -> Self {
        Self {
            line: None,
            what,
            backtrace: Backtrace::capture(),
        }
    }

    fn at(line: usize, what: &'static str) -> Self {
        Self {
            line: Some(line),
            ..Self::new(what)
        }
    }

    /// Backtrace captured where the text was refused.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for MapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { line, what, .. } = self;
        write!(f, "this is not the map of a copy: ")?;
        if let Some(line) = line {
            write!(f, "line {line}: ")?;
        }
        f.write_str(what)?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl Error for MapError {}

#[cfg(test)]
mod tests {
    use super::{Map, State};

    /// A second way to hold a map: a state for each byte.
    fn plain(map: &Map) -> Vec<State> {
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
        let mut map = Map::new(SIZE as u64);
        let mut states = vec![State::Untried; SIZE];
        let mut drawn = 1_usize;
        for _ in 0..if cfg!(miri) { 20 } else { 4_000 } {
            // A multiplier that goes through all numbers up to the modulus, a prime.
            drawn = drawn * 7 % 5_003;
            let start = drawn % SIZE;
            let end = start + 1 + drawn / SIZE % (SIZE - start);
            let state = State::ALL[drawn % State::ALL.len()];
            map.set(start as u64..end as u64, state);
            states[start..end].fill(state);

            assert_eq!(plain(&map), states);
            let runs: Vec<_> = map.runs().collect();
            assert!(runs.windows(2).all(|pair| pair[0].1 != pair[1].1));
            for state in State::ALL {
                let count = states.iter().filter(|was| **was == state).count();
                assert_eq!(map.bytes(state), count as u64);
                for at in 0..=SIZE {
                    // Every run of the state, cut at `at`.
                    let cut = |run: &(std::ops::Range<u64>, State), before: bool| {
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
                    assert_eq!(map.first(state, at as u64), behind);
                    let before = own.rfind(|run| !cut(run, true).is_empty());
                    assert_eq!(map.last(state, at as u64), before.map(|run| cut(run, true)));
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
