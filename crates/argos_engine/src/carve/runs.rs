//! What lies on a medium of photographs, read as data of one coding.
//!
//! A piece without its header still decodes with that of its photograph, or of
//! another one of the same camera. It does not say where in the picture it
//! belongs, nor how bright it is. But it says how the level changes from one
//! unit to the next, how many units there are, and whether the image ends with
//! it.
//!
//! [`Strands`] keeps this for every stretch that the decoder goes through
//! without a fault, in about a thirteenth of its bytes. So a photograph can be
//! held against every place of a medium without reading that again.

use std::collections::HashSet;
use std::io::{Read, Seek};
use std::ops::Range;

use super::entropy::{
    DcSums, JpegHeader, LEVEL_COMPONENTS, Level, MID_LEVEL, ROW_HALVES, RowLevel, ScanSource,
    UnscaledTopRow, WalkEvent,
};
use super::evidence::{
    Evidence, Guide, Look, Told, WINDOW_UNITS, Window, count, lower_at, real, whole,
};
use super::{BLOCK_BYTES, ClusterGrid, Scratch};
use crate::finding::{ByteOffset, ByteRange, MediumError, Spans};

/// Bytes behind which a decoder that was let in anywhere is in step. Half of
/// them needed less than 100, and one of a hundred more than 640.
const IN_STEP_BYTES: u64 = 1024;

/// Bytes a strand has to have. A shorter one shows less than two rows of a
/// photograph, and other data is full of those.
const LEAST_BYTES: u64 = 2 * IN_STEP_BYTES;

/// The same for a strand that ends an image. How many units are missing says
/// more about it than what it shows.
const LEAST_END_BYTES: u64 = IN_STEP_BYTES / 4;

/// Bytes between two places where a strand says how many units lie before it.
/// That is a sector, because a piece begins at one, wherever its volume does.
/// What lies in front of it can have many more units to a byte, or fewer.
const COUNTED_BYTES: u64 = 512;

/// Counts from which it is taken how many units a strand has to a byte where it
/// begins: those of a cluster.
const COUNTS_FOR_RATE: usize = BLOCK_BYTES / 512;

/// How finely a window keeps its level: in parts of a step of the DC
/// coefficient. With as many as a window has units nothing is divided by them.
const PARTS_OF_A_STEP: f32 = 8.0;
const _: () = assert!(WINDOW_UNITS == 8);

/// How finely it keeps by how much its first line is off from its blocks: in
/// parts of a slope ([`JpegHeader::vertical_scale`]). The two numbers for its colour take a
/// byte each.
const PARTS_OF_A_SLOPE: f32 = 64.0;
const PARTS_FOR_COLOUR: f32 = 16.0;

/// Units behind a place that say whether a photograph goes on there: ten rows
/// of a small one, and two of the largest.
const REACH_UNITS: usize = 640;

/// Units by which what is known of a place may be off to either side. The
/// decoder miscounts a few before it is in step.
const SLACK_UNITS: usize = 16;

/// Every strand of one coding, in the order of the medium.
#[derive(Clone, Debug, Default)]
pub struct Strands {
    /// Each holds what was read in one go, so nothing is moved to put them
    /// together.
    parts: Vec<Part>,
}

/// Strands that were read one after the other.
#[derive(Clone, Debug, Default)]
struct Part {
    strands: Vec<Strand>,
    counts: Vec<u32>,
    windows: Vec<Kept>,
}

/// What is kept of a window: its level, by how much its first line of pixels is
/// off from that in either colour, how bright the blocks are that this line lies
/// in, on the left and on the right, and by how much it is off from those.
///
/// None of it depends on the quantizers of an image, so one reading serves all
/// photographs of a coding. The levels are right but for a constant, which is
/// the same along a strand. They wrap, and only differences are taken of them.
type Kept = [i16; LANES];

/// Numbers that are kept of a window, as many as one register holds.
const LANES: usize = 8;

/// Where among them the two lie that say of what colour the first line is, and
/// where what says how bright it is.
const COLOURS_AT: usize = LEVEL_COMPONENTS;
const LINE_AT: usize = LANES / 2;

/// A stretch that the decoder went through without a fault.
#[derive(Clone, Debug)]
struct Strand {
    /// Where the decoder was let in, and the units it met from there on up to the
    /// start. They lie before the first restart marker, behind which levels do
    /// not go on.
    entry: u64,
    ahead: u32,
    start: u64,
    end: u64,
    /// Where its counts lie: the units before each multiple of
    /// [`COUNTED_BYTES`] in it, and all of them.
    counts: Range<usize>,
    /// Where its windows lie. The units that do not fill one are left out.
    windows: Range<usize>,
    units: u32,
    /// Whether an image ends with it.
    is_end: bool,
    /// The places it says something about lie before this byte. Another strand
    /// has the same data from there on.
    until: u64,
}

/// Where a photograph may go on.
#[derive(Clone, Copy, Debug)]
pub(super) struct Proposal {
    /// The place on the medium.
    pub(super) at: u64,
    /// How much the data there tells for it, as far as the index goes, less
    /// what lies between it and the end of the piece before ([`Proposal::away`]).
    pub(super) tells: f32,
    /// What a place has to tell more for being one of so many: the logarithm of
    /// how many lie as near.
    pub(super) away: f32,
    /// Whether the image that ends there has as many units left as the
    /// photograph misses.
    pub(super) is_end: bool,
}

/// Where images end that lie on a medium, in its order.
#[derive(Clone, Debug)]
pub struct Endings<'a> {
    strands: &'a Strands,
    all: Vec<Ending>,
}

/// Where one image ends, and from where on the data goes there without a fault.
#[derive(Clone, Copy, Debug)]
pub(super) struct Ending {
    /// First byte behind the image.
    end: u64,
    start: u64,
    /// Which strand it is.
    part: usize,
    strand: usize,
}

impl Ending {
    pub(super) fn end(&self) -> u64 {
        self.end
    }
}

/// Data of images that goes on without a fault, and that nobody has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stray {
    /// Where on the medium it lies.
    pub range: ByteRange,
    /// Units that it has at the most.
    pub units: u32,
    /// Whether an image ends with it.
    pub is_end: bool,
}

/// Bytes of the marker that the last strand of an image ends in front of. Source:
/// T.81 §B.1.1.2.
const MARKER_BYTES: u64 = 2;

/// The strand being read.
#[derive(Default)]
struct Open {
    entry: u64,
    ahead: u32,
    start: u64,
    counts: usize,
    windows: usize,
    units: u32,
    /// The next place to say how many units lie before.
    counted_at: u64,
    /// The sums of the units since the last window, and of their first lines.
    sums: [i64; LEVEL_COMPONENTS],
    line: UnscaledTopRow,
}

impl Strands {
    /// Adds the strands that begin in `run`, read as data of the coding of
    /// `header`. The last one is followed out of the run, up to `limit`.
    ///
    /// # Errors
    ///
    /// Fails when `src` cannot be read. The strands before that are kept.
    pub fn read<R: Read + Seek>(
        &mut self,
        src: &mut R,
        header: &JpegHeader,
        run: Range<u64>,
        limit: u64,
        scratch: &mut Scratch,
    ) -> Result<(), MediumError> {
        let mut part = self.parts.pop().unwrap_or_default();
        let blocks = header.blocks_per_mcu().map(i64::from);
        let mut open = Open::default();
        let source = ScanSource {
            src,
            header,
            limit,
            scratch,
        };
        let outcome = source.decode_from_unknown_offset(run.clone(), |met, at| match met {
            WalkEvent::Entered => open = part.open(at),
            WalkEvent::Mcu(sums, line) => part.add_unit(&mut open, &sums, &line, blocks, at),
            WalkEvent::Restarted => {
                part.close(&open, at, false, run.end);
                let (entry, ahead) = (open.entry, open.units);
                open = Open {
                    entry,
                    ahead,
                    ..part.open(at)
                };
            }
            WalkEvent::Faulted | WalkEvent::ImageEnded => {
                part.close(&open, at, matches!(met, WalkEvent::ImageEnded), run.end);
            }
        });
        if !part.strands.is_empty() {
            self.parts.push(part);
        }
        outcome
    }

    /// Adds the strands of what lies behind that of these.
    pub fn append(&mut self, behind: Self) {
        self.parts.extend(behind.parts);
    }

    /// Forgets all that these say but where they lie, which [`Self::strays`] is enough for.
    pub fn leave_ranges(&mut self) {
        for part in &mut self.parts {
            part.counts.clear();
            part.windows.clear();
            for strand in &mut part.strands {
                (strand.counts, strand.windows) = (0..0, 0..0);
            }
        }
    }

    /// Gives back the memory that nothing is in (`M-SHRINK-TO-FIT`).
    pub fn shrink_to_fit(&mut self) {
        for part in &mut self.parts {
            part.strands.shrink_to_fit();
            part.counts.shrink_to_fit();
            part.windows.shrink_to_fit();
        }
    }

    /// Places of `grid` that lie in these, about.
    pub(super) fn places(&self, grid: ClusterGrid) -> usize {
        let strands = self.parts.iter().flat_map(|part| &part.strands);
        let bytes: u64 = strands.map(|strand| strand.end - strand.start).sum();
        usize::try_from(bytes / grid.cluster_bytes()).unwrap_or(usize::MAX)
    }

    /// Where images end in these.
    #[must_use]
    pub fn endings(&self) -> Endings<'_> {
        let parts = self.parts.iter().enumerate();
        let strands = parts.flat_map(|(part, strands)| {
            let strands = strands.strands.iter().enumerate();
            strands.map(move |(index, strand)| (part, index, strand))
        });
        let endings = strands.filter(|(_, _, strand)| strand.is_end);
        let mut all: Vec<Ending> = endings
            .map(|(part, index, strand)| Ending {
                end: strand.end.saturating_add(MARKER_BYTES),
                start: strand.start,
                part,
                strand: index,
            })
            .collect();
        // One that was followed out of the run it begins in is there twice.
        all.sort_unstable_by_key(|ending| (ending.end, ending.start));
        all.dedup_by_key(|ending| ending.end);
        Endings { strands: self, all }
    }

    /// What there is in these besides the bytes that are `taken`, in the order of the
    /// medium.
    #[must_use]
    pub fn strays(&self, taken: &Spans) -> Vec<Stray> {
        struct Run {
            range: Range<u64>,
            entry: u64,
            units: u32,
            is_end: bool,
        }

        let mut runs: Vec<Run> = Vec::new();
        for strand in self.parts.iter().flat_map(|part| &part.strands) {
            let marker = if strand.is_end { MARKER_BYTES } else { 0 };
            let end = strand.end.saturating_add(marker);
            match runs.last_mut() {
                // One that was followed out of the run it begins in holds the next as well.
                Some(last) if last.range.end >= end => {}
                // Behind the first restart marker the same data goes on as another strand.
                Some(last) if last.entry == strand.entry => {
                    (last.range.end, last.is_end) = (end, strand.is_end);
                    last.units = last.units.saturating_add(strand.units);
                }
                _ => runs.push(Run {
                    range: strand.start..end,
                    entry: strand.entry,
                    units: strand.units,
                    is_end: strand.is_end,
                }),
            }
        }
        let strays = runs.into_iter().flat_map(|run| {
            taken.gaps_in(run.range.clone()).map(move |free| Stray {
                range: ByteRange::new(ByteOffset::new(free.start), free.end - free.start),
                units: run.units,
                is_end: run.is_end && free.end == run.range.end,
            })
        });
        strays.collect()
    }

    /// Bytes of memory that these take.
    #[must_use]
    pub fn memory(&self) -> usize {
        let parts = self.parts.iter().map(|part| {
            size_of_val(part.strands.as_slice())
                + size_of_val(part.counts.as_slice())
                + size_of_val(part.windows.as_slice())
        });
        parts.sum()
    }
}

impl Endings<'_> {
    /// Those that end within `range`.
    pub(super) fn within(&self, range: Range<u64>) -> impl Iterator<Item = &Ending> {
        let first = self.all.partition_point(|ending| ending.end < range.start);
        let behind = self.all[first..].iter();
        behind.take_while(move |ending| ending.end <= range.end)
    }

    /// The first sector of `ending` behind which no more than `most` units lie, and
    /// how many do.
    pub(super) fn last_units(&self, ending: &Ending, most: u32) -> (u64, u32) {
        let part = &self.strands.parts[ending.part];
        let strand = &part.strands[ending.strand];
        // The last count is that of the end.
        let counts = &part.counts[strand.counts.clone()];
        let sectors = &counts[..counts.len().saturating_sub(1)];
        let before = strand.units.saturating_sub(most);
        let sector = sectors.partition_point(|units| *units < before);
        let first = strand.start.next_multiple_of(COUNTED_BYTES);
        sectors.get(sector).map_or((ending.end, 0), |units| {
            let at = first.saturating_add(sector as u64 * COUNTED_BYTES);
            (at, strand.units - units)
        })
    }
}

impl Part {
    fn open(&mut self, at: u64) -> Open {
        let mut open = Open {
            entry: at,
            ahead: 0,
            start: at,
            counts: self.counts.len(),
            windows: self.windows.len(),
            units: 0,
            counted_at: at.next_multiple_of(COUNTED_BYTES),
            sums: [0; LEVEL_COMPONENTS],
            line: UnscaledTopRow::default(),
        };
        self.count_up_to(&mut open, at);
        open
    }

    fn count_up_to(&mut self, open: &mut Open, at: u64) {
        while at >= open.counted_at {
            self.counts.push(open.units);
            open.counted_at += COUNTED_BYTES;
        }
    }

    /// Adds a unit that ends at `at` and has so many `blocks` of each component.
    fn add_unit(
        &mut self,
        open: &mut Open,
        sums: &DcSums,
        line: &UnscaledTopRow,
        blocks: [i64; LEVEL_COMPONENTS],
        at: u64,
    ) {
        open.units = open.units.saturating_add(1);
        for (sum, unit) in open.sums.iter_mut().zip(sums) {
            *sum += i64::from(*unit);
        }
        let place = (count(open.units) - 1) % WINDOW_UNITS;
        let half = place * ROW_HALVES / WINDOW_UNITS;
        // The two halves of a unit lie in the same one of a window.
        open.line.dc[half] += line.dc.iter().sum::<f32>();
        open.line.above_dc[half] += line.above_dc.iter().sum::<f32>();
        for (sum, colour) in open.line.color_above_dc.iter_mut().zip(line.color_above_dc) {
            *sum += colour;
        }
        if place + 1 == WINDOW_UNITS {
            self.windows.push(kept_of(&open.sums, &open.line, blocks));
            open.sums = [0; LEVEL_COMPONENTS];
            open.line = UnscaledTopRow::default();
        }
        self.count_up_to(open, at);
    }

    /// Keeps the strand that ends at `end`, when it is long enough to say
    /// something.
    fn close(&mut self, open: &Open, end: u64, is_end: bool, until: u64) {
        let bytes = end.saturating_sub(open.start);
        let least = if is_end { LEAST_END_BYTES } else { LEAST_BYTES };
        if bytes < least {
            self.counts.truncate(open.counts);
            self.windows.truncate(open.windows);
            return;
        }
        self.counts.push(open.units);
        self.strands.push(Strand {
            entry: open.entry,
            ahead: open.ahead,
            start: open.start,
            end,
            counts: open.counts..self.counts.len(),
            windows: open.windows..self.windows.len(),
            units: open.units,
            is_end,
            until,
        });
    }

    /// Units between the start of `strand` and the byte `at`: how many there are
    /// up to it, and as a negative number how many there would be if it began
    /// earlier.
    fn units_at(&self, strand: &Strand, at: u64) -> f32 {
        let counts = &self.counts[strand.counts.clone()];
        let bytes = |from: u64, to: u64| real(usize::try_from(to - from).unwrap_or(usize::MAX));
        let all =
            |strand: &Strand| real(count(strand.units)) / bytes(strand.start, strand.end).max(1.0);
        let first = strand.start.next_multiple_of(COUNTED_BYTES);
        let block = bytes(0, COUNTED_BYTES);
        let within = |index: usize| {
            // The last count is that of the end, wherever that lies.
            let next = counts.get(index + 1).filter(|_| index + 2 < counts.len())?;
            Some(real(count(next - counts[index])) / block)
        };
        if at < first {
            // As many to a byte as behind the first count.
            let last = counts.len().saturating_sub(2).min(COUNTS_FOR_RATE);
            let rate = if last == 0 {
                all(strand)
            } else {
                real(count(counts[last] - counts[0])) / (real(last) * block)
            };
            if at >= strand.start {
                return bytes(strand.start, at) * rate;
            }
            // The units in front of it lie nearer than those behind.
            let ahead = real(count(strand.ahead));
            let rate = if strand.ahead == 0 {
                rate
            } else {
                ahead / bytes(strand.entry, strand.start)
            };
            return if at < strand.entry {
                -bytes(at, strand.entry) * rate - ahead
            } else {
                -bytes(at, strand.start) * rate
            };
        }
        let index = usize::try_from((at - first) / COUNTED_BYTES).unwrap_or(usize::MAX);
        let before = counts[index.min(counts.len() - 1)];
        let rate = within(index).unwrap_or_else(|| all(strand));
        let into = bytes(0, (at - first) % COUNTED_BYTES);
        real(count(before)) + into * rate
    }
}

impl Strands {
    /// The places of `grid` where a photograph may go on of which `known` is
    /// known, up to the byte `end` of the medium, the best first. None of them
    /// is one that `is_taken`.
    ///
    /// Every place is looked at, and the best of them more closely, with all at
    /// which as many units are left as the photograph misses. What each tells is
    /// less the more places lie between it and the end: an allocator that finds
    /// no room goes on nearby.
    pub(super) fn propose(
        &self,
        header: &JpegHeader,
        guide: &Guide<'_>,
        known: &[Look],
        end: u64,
        grid: ClusterGrid,
        is_taken: impl Fn(u64) -> bool,
    ) -> Vec<Proposal> {
        /// One place in so many is looked at closely, and how many at the least
        /// and at the most.
        const ONE_IN: usize = 64;
        const LEAST_CLOSE: usize = 2048;
        const MOST_CLOSE: usize = 32_768;
        /// Bytes of a strand behind a place that make it worth a look, unless an
        /// image ends with it.
        const LEAST_BEHIND: u64 = IN_STEP_BYTES / 2;

        let steps = Steps::new(header);
        let expected = Expected::new(header, guide, known);
        let hope = Hope::new(&expected, guide.row_step());
        // The places in the order of the medium, and which of them the end is.
        let (mut order, mut here) = (0_usize, 0_usize);
        let close = (self.places(grid) / ONE_IN).clamp(LEAST_CLOSE, MOST_CLOSE);
        let (mut places, mut ends): (Vec<Place>, Vec<Place>) = (Vec::new(), Vec::new());
        let mut least = 0.0;
        let keep_best = |places: &mut Vec<Place>, most: usize| {
            if places.len() > most {
                places.select_nth_unstable_by(most, |a, b| b.gain.total_cmp(&a.gain));
                places.truncate(most);
            }
        };
        let strands = self.parts.iter();
        let strands = strands.flat_map(|part| part.strands.iter().map(move |one| (part, one)));
        for (part, strand) in strands {
            let least_behind = if strand.is_end { 0 } else { LEAST_BEHIND };
            let mut at = grid.ceil(strand.entry.saturating_sub(LEAST_BYTES));
            while at.saturating_add(least_behind) < strand.end && at < strand.until {
                order += 1;
                if at < end {
                    here = order;
                }
                if let Some(place) = part.look_at(strand, at, order, &steps, &hope, &expected) {
                    let is_end = place.loose.is_some();
                    if (is_end || place.gain > least) && !is_taken(at) {
                        if is_end { &mut ends } else { &mut places }.push(place);
                    }
                }
                at = at.saturating_add(grid.cluster_bytes());
            }
            if places.len() > 4 * close {
                keep_best(&mut places, close);
                least = places
                    .iter()
                    .map(|place| place.gain)
                    .fold(f32::MAX, f32::min);
            }
            if ends.len() > 4 * MOST_CLOSE {
                keep_best(&mut ends, MOST_CLOSE);
            }
        }
        keep_best(&mut places, close);
        keep_best(&mut ends, MOST_CLOSE);

        let mut proposals: Vec<Proposal> = places
            .iter()
            .chain(&ends)
            .filter_map(|place| {
                let tells = place.tells(&steps, guide, &expected);
                let away = real(place.order.abs_diff(here) + 1).ln();
                (tells > 0.0).then(|| Proposal {
                    at: place.at,
                    tells: tells - away,
                    away,
                    is_end: place.loose.is_some(),
                })
            })
            .collect();
        proposals.sort_by(|a, b| b.tells.total_cmp(&a.tells).then(a.at.cmp(&b.at)));
        // More than one strand can say something about a place.
        let mut seen = HashSet::new();
        proposals.retain(|proposal| seen.insert(proposal.at));
        proposals
    }
}

impl Part {
    /// The first look at the place `at` of a strand: how much better the
    /// photograph foretells its first windows than each one the next.
    fn look_at(
        &self,
        strand: &Strand,
        at: u64,
        order: usize,
        steps: &Steps,
        hope: &Hope,
        expected: &Expected,
    ) -> Option<Place<'_>> {
        let windows = &self.windows[strand.windows.clone()];
        let before = self.units_at(strand, at);
        // The first window behind the bytes that a decoder needs to be in step. In
        // a smooth picture so many can hold a row, and nothing would be left to
        // hold against the one above.
        let in_step = (at + IN_STEP_BYTES).max(strand.start + IN_STEP_BYTES / 2);
        let part_of_a_row = before.max(0.0) + 0.25 * real(expected.across);
        let in_step = self.units_at(strand, in_step).min(part_of_a_row);
        let first = whole((in_step / real(WINDOW_UNITS)).ceil());
        let seen = windows.get(first..).unwrap_or_default();
        let loose = self.units_left(strand, at, before, expected);
        let place = Place {
            windows: seen,
            at,
            order,
            from: 0,
            gain: 0.0,
            loose,
        };
        let Some(begin) = seen.first() else {
            // Of so little there is only the number of its units.
            return loose.map(|_| place);
        };
        // It never lies before the place itself, so this is not negative even
        // when it is moved back.
        let from = whole(real(first * WINDOW_UNITS) - before + 0.5) + SLACK_UNITS;

        let zero = zero_of(begin);
        let gain_at = |moved| hope.gain(from.saturating_add_signed(moved), seen, &zero, steps);
        let mut gain = gain_at(0);
        // The units before the decoder was in step may be miscounted.
        if strand.start + BLOCK_BYTES as u64 > at || gain > 0.0 {
            for moved in SHIFTS {
                gain = gain.max(gain_at(moved));
            }
        }
        Some(Place {
            from,
            gain,
            ..place
        })
    }

    /// Whether the image that ends with `strand` has as many units left behind
    /// `at` as the photograph misses, and give or take how many.
    ///
    /// Those a decoder miscounts before it is in step are as many as fit in so
    /// many bytes.
    fn units_left(
        &self,
        strand: &Strand,
        at: u64,
        before: f32,
        expected: &Expected,
    ) -> Option<f32> {
        if !strand.is_end {
            return None;
        }
        let ahead = (at + 2 * BLOCK_BYTES as u64).min(strand.end);
        let bytes = real(usize::try_from(ahead - at).unwrap_or(usize::MAX));
        let units = self.units_at(strand, ahead) - before;
        let loose = 4.0 + 256.0 * units / bytes;
        let left = real(count(strand.units)) - before;
        ((left - expected.missing).abs() < loose).then_some(loose)
    }
}

/// Units by which the place of a strand in the picture is tried to be off.
const SHIFTS: [isize; 4] = [8, -8, 16, -16];

/// A place that passed the first look.
#[derive(Clone, Copy, Debug)]
struct Place<'a> {
    /// The windows of its strand, from the first that counts.
    windows: &'a [Kept],
    at: u64,
    /// Which one it is of all places on the medium.
    order: usize,
    /// Where in what is expected the first of these windows lies.
    from: usize,
    gain: f32,
    /// How many units more or less its strand may leave, when they are those
    /// that are missing.
    loose: Option<f32>,
}

impl Place<'_> {
    /// All that the index tells of it.
    fn tells(&self, steps: &Steps, guide: &Guide<'_>, expected: &Expected) -> f32 {
        /// How far the evidence may fall before the rest is not looked at.
        const DROP: f32 = 8.0;
        /// What a place has to tell more when its units were miscounted by one
        /// window, and by two.
        const MOVED: [f32; 2] = [3.0, 4.5];

        let windows = self.windows;
        let zero = windows.first().map_or([0; LANES], zero_of);
        let window = |index: usize| {
            let shown = steps.shown(&windows[index], &zero);
            let [blue_at, red_at] = [LINE_AT + ROW_HALVES, LINE_AT + ROW_HALVES + 1];
            Window {
                level: std::array::from_fn(|component| shown[component] + MID_LEVEL),
                upper: RowLevel {
                    brightness: std::array::from_fn(|half| shown[LINE_AT + half] + MID_LEVEL),
                    color: [shown[blue_at] + MID_LEVEL, shown[red_at] + MID_LEVEL],
                },
            }
        };
        let level = |index: usize| window(index).level;
        // The row above, in windows.
        let row = real(expected.across) / real(WINDOW_UNITS);
        let mut most = 0.0_f32;
        for moved in [0].into_iter().chain(SHIFTS) {
            let from = self.from.saturating_add_signed(moved);
            let mut evidence = Evidence::new(false, guide.row_step());
            let (mut sum, mut highest) = (0.0_f32, 0.0_f32);
            for index in 0..windows.len() {
                let at = from + index * WINDOW_UNITS;
                if at >= expected.reach {
                    break;
                }
                let above = expected.above[at];
                let up = real(index) - row;
                let within = (above.is_none() && up > 0.0 && row >= 1.0).then(|| {
                    let (first, share) = (whole(up), up.fract());
                    let (one, other) = (level(first), level(first + 1));
                    let between = |component: usize| {
                        one[component] * (1.0 - share) + other[component] * share
                    };
                    let shown = at.checked_sub(expected.across);
                    let shown = shown.and_then(|at| expected.shown[at]);
                    let shown = shown.map_or([0.0; LEVEL_COMPONENTS], |(level, _)| level);
                    (std::array::from_fn(between), shown)
                });
                sum += evidence.add(
                    window(index),
                    &Told {
                        sketch: expected.shown[at],
                        above,
                        shape: None,
                        within,
                    },
                );
                highest = highest.max(sum);
                if highest - sum > DROP {
                    break;
                }
            }
            let less = match moved.unsigned_abs() / WINDOW_UNITS {
                0 => 0.0,
                windows => MOVED[windows - 1],
            };
            most = most.max(highest - less);
        }
        // Few ends have the right number of units by chance.
        let by_count = self
            .loose
            .map(|loose| (expected.total / (2.0 * loose)).ln());
        most + by_count.unwrap_or(0.0)
    }
}

/// The window that eight units make, by their `sums` and the sum of their first
/// lines, when each has so many `blocks` of a component.
fn kept_of(
    sums: &[i64; LEVEL_COMPONENTS],
    line: &UnscaledTopRow,
    blocks: [i64; LEVEL_COMPONENTS],
) -> Kept {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "it is rounded, and the cast saturates"
    )]
    let whole = |number: f32| number.round() as i64;
    let mut kept = [0; LANES];
    for (kept, (sum, blocks)) in kept.iter_mut().zip(sums.iter().zip(blocks)) {
        *kept = wrapped((sum + blocks / 2).div_euclid(blocks));
    }
    // A colour that is off by more than a byte holds is off by as much as that.
    let least = i64::from(i8::MIN);
    let colour = line.color_above_dc.map(|sum| {
        let parts = whole(sum * PARTS_FOR_COLOUR / real(WINDOW_UNITS));
        parts.clamp(least, i64::from(i8::MAX)) - least
    });
    kept[COLOURS_AT] = wrapped(colour[1] << 8 | colour[0]);
    // Each half has half of the units, each of which has two halves.
    for half in 0..ROW_HALVES {
        let in_parts = |sum: f32, parts: f32| whole(sum * parts / real(WINDOW_UNITS));
        kept[LINE_AT + half] = wrapped(in_parts(line.dc[half], PARTS_OF_A_STEP));
        let off = in_parts(line.above_dc[half], PARTS_OF_A_SLOPE);
        kept[LINE_AT + ROW_HALVES + half] = wrapped(off.clamp(i16::MIN.into(), i16::MAX.into()));
    }
    kept
}

/// The level of a window and its first line, as levels.
type Shown = [f32; LANES];

/// A number for each component, for each lane that says something about it.
fn laid_out([bright, blue, red]: Level) -> Shown {
    [bright, blue, red, 0.0, bright, bright, blue, red]
}

/// What stands for the middle in all windows of a strand: the level of `first`.
fn zero_of(first: &Kept) -> Kept {
    let bright = first[0];
    [bright, first[1], first[2], 0, bright, bright, 0, 0]
}

/// How many levels the parts are that the numbers of a window are kept in.
struct Steps {
    lanes: Shown,
    colour: [f32; LEVEL_COMPONENTS - 1],
}

impl Steps {
    fn new(header: &JpegHeader) -> Self {
        let [bright, blue, red] = header
            .level_per_dc_step()
            .map(|step| step / PARTS_OF_A_STEP);
        let [slope, of_blue, of_red] = header.vertical_scale();
        let slope = slope / PARTS_OF_A_SLOPE;
        Self {
            lanes: [bright, blue, red, 0.0, bright, bright, slope, slope],
            colour: [of_blue, of_red].map(|slope| slope / PARTS_FOR_COLOUR),
        }
    }

    /// What the window `kept` shows, in levels from `zero` on.
    fn shown(&self, kept: &Kept, zero: &Kept) -> Shown {
        let lanes: Shown = std::array::from_fn(|lane| {
            f32::from(kept[lane].wrapping_sub(zero[lane])) * self.lanes[lane]
        });
        let [bright, blue, red, _, left, right, left_off, right_off] = lanes;
        let colour = kept[COLOURS_AT].to_le_bytes();
        let off =
            |place: usize| (f32::from(colour[place]) + f32::from(i8::MIN)) * self.colour[place];
        [
            bright,
            blue,
            red,
            0.0,
            left + left_off,
            right + right_off,
            blue + off(0),
            red + off(1),
        ]
    }
}

/// A number as it is kept: it wraps, and only differences are taken of it.
#[expect(clippy::cast_possible_truncation, reason = "it is to wrap")]
fn wrapped(number: i64) -> i16 {
    number as i16
}

/// What a photograph expects of the units behind what is known of it, and of
/// [`SLACK_UNITS`] before that.
struct Expected {
    /// What the thumbnail shows for the window that begins at each, and how far
    /// off that is taken to be.
    shown: Vec<Option<(Level, Level)>>,
    /// The last line of the window above, where that is known.
    above: Vec<Option<RowLevel>>,
    /// Units of these that a place is judged by.
    reach: usize,
    across: usize,
    /// Units of the photograph, and those that are missing.
    total: f32,
    missing: f32,
}

impl Expected {
    fn new(header: &JpegHeader, guide: &Guide<'_>, known: &[Look]) -> Self {
        let (total, across) = (count(header.mcu_count()), count(header.mcus_per_row()));
        let left = total.saturating_sub(known.len() + WINDOW_UNITS - 1);
        let reach = REACH_UNITS.min(left);
        let units = (0..reach + 2 * SLACK_UNITS)
            .map(|index| (known.len() + index).checked_sub(SLACK_UNITS));
        Self {
            shown: units.clone().map(|unit| guide.shown_at(unit?)).collect(),
            above: units
                .map(|unit| {
                    let up = unit?.checked_sub(across)?;
                    (up + WINDOW_UNITS <= known.len()).then(|| lower_at(known, up))
                })
                .collect(),
            reach: reach + SLACK_UNITS,
            across,
            total: real(total),
            missing: real(total.saturating_sub(known.len())),
        }
    }
}

/// What is expected, laid out for the first look: windows in a row lie in a row
/// in memory, whichever unit the first of them begins at.
struct Hope {
    /// For each unit that this may be, what every window is expected to be, and
    /// one over how far off that is taken to be: its level by the thumbnail, and
    /// its first line by the row above.
    rails: [Vec<(Shown, Shown)>; WINDOW_UNITS],
    /// Whether the thumbnail says anything, and the first unit of which the row
    /// above does. That is not the first when less than a row is known.
    has_sketch: bool,
    above_from: Option<usize>,
}

impl Hope {
    fn new(expected: &Expected, row_step: Level) -> Self {
        let rail = |first: usize| {
            let mut rail = Vec::new();
            let mut has_begun = false;
            for at in (first..expected.shown.len()).step_by(WINDOW_UNITS) {
                let (by_sketch, by_above) = (expected.shown[at], expected.above[at]);
                if has_begun && by_sketch.is_none() && by_above.is_none() {
                    break;
                }
                has_begun |= by_sketch.is_some() || by_above.is_some();
                // Where nothing is known, nothing is far from it.
                let (mut shown, mut finer) = ([0.0; LANES], [0.0; LANES]);
                if let Some((level, tolerance)) = by_sketch {
                    shown[..LEVEL_COMPONENTS].copy_from_slice(&level);
                    finer[..LEVEL_COMPONENTS].copy_from_slice(&tolerance.map(f32::recip));
                }
                if let Some(RowLevel {
                    brightness: halves,
                    color: colour,
                }) = by_above
                {
                    shown[LINE_AT..LINE_AT + ROW_HALVES].copy_from_slice(&halves);
                    shown[LINE_AT + ROW_HALVES..].copy_from_slice(&colour);
                    let row = laid_out(row_step.map(f32::recip));
                    finer[LINE_AT..].copy_from_slice(&row[LINE_AT..]);
                }
                rail.push((shown, finer));
            }
            rail
        };
        Self {
            rails: std::array::from_fn(rail),
            has_sketch: expected.shown.iter().any(Option::is_some),
            above_from: expected.above.iter().position(Option::is_some),
        }
    }

    /// How much better the windows of `seen` are foretold than each by the ones
    /// before it, when the first begins at the unit `from`: how far each lies
    /// from those, less how far from what was expected, in tolerances.
    ///
    /// Every place on the medium is asked this, so it works on all numbers of a
    /// window at once and gives up early.
    fn gain(&self, from: usize, seen: &[Kept], zero: &Kept, steps: &Steps) -> f32 {
        /// Windows that it takes in, and fewest that say anything.
        const MOST: usize = 32;
        const LEAST: usize = 4;
        /// Windows after which a place that is foretold this badly is given up.
        const GLANCE: usize = 8;
        const HOPELESS: f32 = -4.0;
        /// What a window that is off by more is taken to be off by.
        const FURTHEST: f32 = 4.0;

        let rail = &self.rails[from % WINDOW_UNITS];
        let rail = rail.get(from / WINDOW_UNITS..).unwrap_or_default();
        // The window with which the row above begins.
        let above_from = self.above_from.unwrap_or_default().saturating_sub(from);
        let above_from = above_from.div_ceil(WINDOW_UNITS);
        let windows = seen.len().min(rail.len()).min(above_from + MOST);
        if windows < above_from + LEAST && !self.has_sketch || windows < LEAST {
            return 0.0;
        }
        let (seen, rail) = (&seen[..windows], &rail[..windows]);
        // What the windows before tell of the next, and what the expected ones
        // were off by.
        let mut before = steps.shown(&seen[0], zero);
        let mut off: Shown = std::array::from_fn(|lane| before[lane] - rail[0].0[lane]);
        let mut gains = [0.0; LANES];
        for (index, (window, (expected, finer))) in seen.iter().zip(rail).enumerate().skip(1) {
            let shown = steps.shown(window, zero);
            if index == above_from {
                for lane in LINE_AT..LANES {
                    before[lane] = shown[lane];
                    off[lane] = shown[lane] - expected[lane];
                }
            }
            for lane in 0..LANES {
                let from_before = shown[lane] - before[lane];
                let from_expected = shown[lane] - expected[lane] - off[lane];
                let far = |off: f32| {
                    let far = off.abs() * finer[lane];
                    if far < FURTHEST { far } else { FURTHEST }
                };
                gains[lane] += far(from_before) - far(from_expected);
                before[lane] += 0.5 * from_before;
                off[lane] += 0.33 * from_expected;
            }
            if index == GLANCE && self.total(&gains) < HOPELESS {
                break;
            }
        }
        self.total(&gains)
    }

    /// What the thumbnail and the row above tell together. The one that tells
    /// more is right as often as both are.
    fn total(&self, gains: &Shown) -> f32 {
        /// What each counts for when both speak.
        const BOTH: f32 = 0.7;

        let (by_sketch, by_above) = gains.split_at(LINE_AT);
        let [by_sketch, by_above] = [by_sketch, by_above].map(|gains| gains.iter().sum::<f32>());
        match (self.has_sketch, self.above_from.is_some()) {
            (true, true) => by_sketch.max(by_above).max(BOTH * (by_sketch + by_above)),
            (_, false) => by_sketch,
            (false, true) => by_above,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::ops::ControlFlow;

    use super::{BLOCK_BYTES, ByteOffset, SLACK_UNITS, Strands, count, real};
    use crate::carve::Scratch;
    use crate::carve::entropy::{JpegHeader, ScanSource};
    use crate::fixture::images::photo_jpeg_with_restarts;

    /// Levels do not go on behind a restart marker, but units do. A piece that
    /// begins in front of the first one says all the same how many of them the
    /// image has left.
    #[test]
    fn the_units_in_front_of_a_restart_marker_count() {
        for seed in 0x57A2_0001..0x57A2_0007 {
            // Rows of 80 units, and a marker behind every eighth of them.
            let image = photo_jpeg_with_restarts(640, 480, seed, 640);
            let (src, end) = (&mut Cursor::new(&image), image.len() as u64);
            let scratch = &mut Scratch::new();
            let header = JpegHeader::read(src, ByteOffset::new(0), end, scratch);
            let (header, data) = header.expect("memory").expect("a header");
            let begins = usize::try_from(data.byte_offset()).expect("in memory");
            let mut ends = Vec::new();
            let rest = &mut Cursor::new(&image[begins..]);
            let source = ScanSource {
                src: rest,
                header: &header,
                limit: end,
                scratch,
            };
            let whole = source.follow(data, 0, |unit| {
                ends.push(data.byte_offset() + unit.next.byte_offset());
                ControlFlow::Continue(())
            });
            assert!(whole.expect("memory").is_complete());

            let block = BLOCK_BYTES as u64;
            for at in (data.byte_offset().next_multiple_of(block)..end - block).step_by(BLOCK_BYTES)
            {
                let mut strands = Strands::default();
                let read = strands.read(src, &header, at..end, end, scratch);
                read.expect("memory");
                let part = strands.parts.first().expect("a strand");
                let last = part.strands.last().expect("a strand");
                assert!(last.is_end, "{seed:x}, {at}");
                let left = real(count(last.units)) - part.units_at(last, at);
                let behind = ends.len() - ends.partition_point(|end| *end <= at);
                // A decoder that is out of step for long miscounts some more.
                let most = real(2 * SLACK_UNITS);
                let off = (left - real(behind)).abs();
                assert!(off < most, "{seed:x}, {at}: {left} of {behind}");
            }
        }
    }
}
