//! What lies on a medium of photographs, read as data of one coding.
//!
//! A piece without its header still decodes with that of its photograph, or of
//! another one of the same camera. It does not say where in the picture it
//! belongs, nor how bright it is. But it says how the level changes from one
//! unit to the next, how many units there are, and whether the image ends with
//! it.
//!
//! [`DecodableRuns`] keeps this for every stretch that the decoder goes through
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
    Evidence, Expectation, McuSample, OwnRowAbove, Prediction, Predictor, WINDOW_MCUS, Window,
    bottom_row_at,
};
use super::{BLOCK_BYTES, ClusterGrid, Scratch, floor_to_usize, to_f32, to_usize};
use crate::finding::{ByteOffset, ByteRange, MediumError, Spans};

/// Bytes behind which a decoder that was let in anywhere is in step. Half of
/// them needed less than 100, and one of a hundred more than 640.
const SYNC_BYTES: u64 = 1024;

/// Bytes a strand has to have. A shorter one shows less than two rows of a
/// photograph, and other data is full of those.
const MIN_RUN_BYTES: u64 = 2 * SYNC_BYTES;

/// The same for a strand that ends an image. How many units are missing says
/// more about it than what it shows.
const MIN_FINAL_RUN_BYTES: u64 = SYNC_BYTES / 4;

/// Bytes between two places where a strand says how many units lie before it.
/// That is a sector, because a piece begins at one, wherever its volume does.
/// What lies in front of it can have many more units to a byte, or fewer.
const COUNT_INTERVAL_BYTES: u64 = 512;

/// Counts from which it is taken how many units a strand has to a byte where it
/// begins: those of a cluster.
const RATE_COUNTS: usize = BLOCK_BYTES / 512;

/// How finely a window keeps its level: in parts of a step of the DC
/// coefficient. With as many as a window has units nothing is divided by them.
const PARTS_PER_DC_STEP: f32 = 8.0;
const _: () = assert!(WINDOW_MCUS == 8);

/// How finely it keeps by how much its first line is off from its blocks: in
/// parts of a slope ([`JpegHeader::vertical_scale`]). The two numbers for its colour take a
/// byte each.
const PARTS_PER_SLOPE: f32 = 64.0;
const COLOR_PARTS_PER_SLOPE: f32 = 16.0;

/// Units behind a place that say whether a photograph goes on there: ten rows
/// of a small one, and two of the largest.
const JUDGED_MCUS: usize = 640;

/// Units by which what is known of a place may be off to either side. The
/// decoder miscounts a few before it is in step.
const MISCOUNTED_MCUS: usize = 16;

/// Every strand of one coding, in the order of the medium.
#[derive(Clone, Debug, Default)]
pub struct DecodableRuns {
    /// Each holds what was read in one go, so nothing is moved to put them
    /// together.
    batches: Vec<RunBatch>,
}

/// Strands that were read one after the other.
#[derive(Clone, Debug, Default)]
struct RunBatch {
    runs: Vec<DecodableRun>,
    mcu_counts: Vec<u32>,
    windows: Vec<PackedWindow>,
}

/// What is kept of a window: its level, by how much its first line of pixels is
/// off from that in either colour, how bright the blocks are that this line lies
/// in, on the left and on the right, and by how much it is off from those.
///
/// None of it depends on the quantizers of an image, so one reading serves all
/// photographs of a coding. The levels are right but for a constant, which is
/// the same along a strand. They wrap, and only differences are taken of them.
type PackedWindow = [i16; LANES];

/// Numbers that are kept of a window, as many as one register holds.
const LANES: usize = 8;

/// Where among them the two lie that say of what colour the first line is, and
/// where what says how bright it is.
const COLOR_LANE: usize = LEVEL_COMPONENTS;
const TOP_ROW_LANE: usize = LANES / 2;

/// A stretch that the decoder went through without a fault.
#[derive(Clone, Debug)]
struct DecodableRun {
    /// Where the decoder was let in, and the units it met from there on up to the
    /// start. They lie before the first restart marker, behind which levels do
    /// not go on.
    entry: u64,
    mcus_before: u32,
    start: u64,
    end: u64,
    /// Where its counts lie: the units before each multiple of
    /// [`COUNT_INTERVAL_BYTES`] in it, and all of them.
    counts: Range<usize>,
    /// Where its windows lie. The units that do not fill one are left out.
    windows: Range<usize>,
    mcus: u32,
    /// Whether an image ends with it.
    ends_image: bool,
    /// The places it says something about lie before this byte. Another strand
    /// has the same data from there on.
    owned_until: u64,
}

/// Where a photograph may go on.
#[derive(Clone, Copy, Debug)]
pub(super) struct Proposal {
    /// The place on the medium.
    pub(super) offset: u64,
    /// How much the data there tells for it, as far as the index goes, less
    /// what lies between it and the end of the piece before ([`Proposal::distance_penalty`]).
    pub(super) evidence: f32,
    /// What a place has to tell more for being one of so many: the logarithm of
    /// how many lie as near.
    pub(super) distance_penalty: f32,
    /// Whether the image that ends there has as many units left as the
    /// photograph misses.
    pub(super) ends_image: bool,
}

/// Where images end that lie on a medium, in its order.
#[derive(Clone, Debug)]
pub struct ImageEnds<'a> {
    runs: &'a DecodableRuns,
    ends: Vec<ImageEnd>,
}

/// Where one image ends, and from where on the data goes there without a fault.
#[derive(Clone, Copy, Debug)]
pub(super) struct ImageEnd {
    /// First byte behind the image.
    end: u64,
    start: u64,
    /// Which strand it is.
    batch: usize,
    run: usize,
}

impl ImageEnd {
    pub(super) fn end(&self) -> u64 {
        self.end
    }
}

/// Data of images that goes on without a fault, and that nobody has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrphanRun {
    /// Where on the medium it lies.
    pub range: ByteRange,
    /// Units that it has at the most.
    pub mcus: u32,
    /// Whether an image ends with it.
    pub ends_image: bool,
}

/// Bytes of the marker that the last strand of an image ends in front of. Source:
/// T.81 §B.1.1.2.
const EOI_BYTES: u64 = 2;

/// The strand being read.
#[derive(Default)]
struct OpenRun {
    entry: u64,
    mcus_before: u32,
    start: u64,
    first_count: usize,
    first_window: usize,
    mcus: u32,
    /// The next place to say how many units lie before.
    next_count_at: u64,
    /// The sums of the units since the last window, and of their first lines.
    dc_sums: [i64; LEVEL_COMPONENTS],
    top_row: UnscaledTopRow,
}

impl DecodableRuns {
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
        let mut part = self.batches.pop().unwrap_or_default();
        let blocks = header.blocks_per_mcu().map(i64::from);
        let mut open = OpenRun::default();
        let source = ScanSource {
            src,
            header,
            limit,
            scratch,
        };
        let outcome = source.decode_from_unknown_offset(run.clone(), |met, at| match met {
            WalkEvent::Entered => open = part.open(at),
            WalkEvent::Mcu(sums, line) => part.add_mcu(&mut open, &sums, &line, blocks, at),
            WalkEvent::Restarted => {
                part.close(&open, at, false, run.end);
                let (entry, ahead) = (open.entry, open.mcus);
                open = OpenRun {
                    entry,
                    mcus_before: ahead,
                    ..part.open(at)
                };
            }
            WalkEvent::Faulted | WalkEvent::ImageEnded => {
                part.close(&open, at, matches!(met, WalkEvent::ImageEnded), run.end);
            }
        });
        if !part.runs.is_empty() {
            self.batches.push(part);
        }
        outcome
    }

    /// Adds the strands of what lies behind that of these.
    pub fn append(&mut self, behind: Self) {
        self.batches.extend(behind.batches);
    }

    /// Forgets all that these say but where they lie, which [`Self::orphans`] is enough for.
    pub fn keep_only_ranges(&mut self) {
        for part in &mut self.batches {
            part.mcu_counts.clear();
            part.windows.clear();
            for strand in &mut part.runs {
                (strand.counts, strand.windows) = (0..0, 0..0);
            }
        }
    }

    /// Gives back the memory that nothing is in (`M-SHRINK-TO-FIT`).
    pub fn shrink_to_fit(&mut self) {
        for part in &mut self.batches {
            part.runs.shrink_to_fit();
            part.mcu_counts.shrink_to_fit();
            part.windows.shrink_to_fit();
        }
    }

    /// Places of `grid` that lie in these, about.
    pub(super) fn cluster_count(&self, grid: ClusterGrid) -> usize {
        let strands = self.batches.iter().flat_map(|part| &part.runs);
        let bytes: u64 = strands.map(|strand| strand.end - strand.start).sum();
        usize::try_from(bytes / grid.cluster_bytes()).unwrap_or(usize::MAX)
    }

    /// Where images end in these.
    #[must_use]
    pub fn image_ends(&self) -> ImageEnds<'_> {
        let parts = self.batches.iter().enumerate();
        let strands = parts.flat_map(|(part, strands)| {
            let strands = strands.runs.iter().enumerate();
            strands.map(move |(index, strand)| (part, index, strand))
        });
        let endings = strands.filter(|(_, _, strand)| strand.ends_image);
        let mut all: Vec<ImageEnd> = endings
            .map(|(part, index, strand)| ImageEnd {
                end: strand.end.saturating_add(EOI_BYTES),
                start: strand.start,
                batch: part,
                run: index,
            })
            .collect();
        // One that was followed out of the run it begins in is there twice.
        all.sort_unstable_by_key(|ending| (ending.end, ending.start));
        all.dedup_by_key(|ending| ending.end);
        ImageEnds {
            runs: self,
            ends: all,
        }
    }

    /// What there is in these besides the bytes that are `taken`, in the order of the
    /// medium.
    #[must_use]
    pub fn orphans(&self, taken: &Spans) -> Vec<OrphanRun> {
        struct Run {
            range: Range<u64>,
            entry: u64,
            units: u32,
            is_end: bool,
        }

        let mut runs: Vec<Run> = Vec::new();
        for strand in self.batches.iter().flat_map(|part| &part.runs) {
            let marker = if strand.ends_image { EOI_BYTES } else { 0 };
            let end = strand.end.saturating_add(marker);
            match runs.last_mut() {
                // One that was followed out of the run it begins in holds the next as well.
                Some(last) if last.range.end >= end => {}
                // Behind the first restart marker the same data goes on as another strand.
                Some(last) if last.entry == strand.entry => {
                    (last.range.end, last.is_end) = (end, strand.ends_image);
                    last.units = last.units.saturating_add(strand.mcus);
                }
                _ => runs.push(Run {
                    range: strand.start..end,
                    entry: strand.entry,
                    units: strand.mcus,
                    is_end: strand.ends_image,
                }),
            }
        }
        let strays = runs.into_iter().flat_map(|run| {
            taken.gaps_in(run.range.clone()).map(move |free| OrphanRun {
                range: ByteRange::new(ByteOffset::new(free.start), free.end - free.start),
                mcus: run.units,
                ends_image: run.is_end && free.end == run.range.end,
            })
        });
        strays.collect()
    }

    /// Bytes of memory that these take.
    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        let parts = self.batches.iter().map(|part| {
            size_of_val(part.runs.as_slice())
                + size_of_val(part.mcu_counts.as_slice())
                + size_of_val(part.windows.as_slice())
        });
        parts.sum()
    }
}

impl ImageEnds<'_> {
    /// Those that end within `range`.
    pub(super) fn within(&self, range: Range<u64>) -> impl Iterator<Item = &ImageEnd> {
        let first = self.ends.partition_point(|ending| ending.end < range.start);
        let behind = self.ends[first..].iter();
        behind.take_while(move |ending| ending.end <= range.end)
    }

    /// The first sector of `ending` behind which no more than `most` units lie, and
    /// how many do.
    pub(super) fn last_mcus(&self, ending: &ImageEnd, most: u32) -> (u64, u32) {
        let part = &self.runs.batches[ending.batch];
        let strand = &part.runs[ending.run];
        // The last count is that of the end.
        let counts = &part.mcu_counts[strand.counts.clone()];
        let sectors = &counts[..counts.len().saturating_sub(1)];
        let before = strand.mcus.saturating_sub(most);
        let sector = sectors.partition_point(|units| *units < before);
        let first = strand.start.next_multiple_of(COUNT_INTERVAL_BYTES);
        sectors.get(sector).map_or((ending.end, 0), |units| {
            let at = first.saturating_add(sector as u64 * COUNT_INTERVAL_BYTES);
            (at, strand.mcus - units)
        })
    }
}

impl RunBatch {
    fn open(&mut self, at: u64) -> OpenRun {
        let mut open = OpenRun {
            entry: at,
            mcus_before: 0,
            start: at,
            first_count: self.mcu_counts.len(),
            first_window: self.windows.len(),
            mcus: 0,
            next_count_at: at.next_multiple_of(COUNT_INTERVAL_BYTES),
            dc_sums: [0; LEVEL_COMPONENTS],
            top_row: UnscaledTopRow::default(),
        };
        self.count_up_to(&mut open, at);
        open
    }

    fn count_up_to(&mut self, open: &mut OpenRun, at: u64) {
        while at >= open.next_count_at {
            self.mcu_counts.push(open.mcus);
            open.next_count_at += COUNT_INTERVAL_BYTES;
        }
    }

    /// Adds a unit that ends at `at` and has so many `blocks` of each component.
    fn add_mcu(
        &mut self,
        open: &mut OpenRun,
        sums: &DcSums,
        line: &UnscaledTopRow,
        blocks: [i64; LEVEL_COMPONENTS],
        at: u64,
    ) {
        open.mcus = open.mcus.saturating_add(1);
        for (sum, unit) in open.dc_sums.iter_mut().zip(sums) {
            *sum += i64::from(*unit);
        }
        let place = (to_usize(open.mcus) - 1) % WINDOW_MCUS;
        let half = place * ROW_HALVES / WINDOW_MCUS;
        // The two halves of a unit lie in the same one of a window.
        open.top_row.dc[half] += line.dc.iter().sum::<f32>();
        open.top_row.above_dc[half] += line.above_dc.iter().sum::<f32>();
        for (sum, colour) in open
            .top_row
            .color_above_dc
            .iter_mut()
            .zip(line.color_above_dc)
        {
            *sum += colour;
        }
        if place + 1 == WINDOW_MCUS {
            self.windows
                .push(pack_window(&open.dc_sums, &open.top_row, blocks));
            open.dc_sums = [0; LEVEL_COMPONENTS];
            open.top_row = UnscaledTopRow::default();
        }
        self.count_up_to(open, at);
    }

    /// Keeps the strand that ends at `end`, when it is long enough to say
    /// something.
    fn close(&mut self, open: &OpenRun, end: u64, is_end: bool, until: u64) {
        let bytes = end.saturating_sub(open.start);
        let least = if is_end {
            MIN_FINAL_RUN_BYTES
        } else {
            MIN_RUN_BYTES
        };
        if bytes < least {
            self.mcu_counts.truncate(open.first_count);
            self.windows.truncate(open.first_window);
            return;
        }
        self.mcu_counts.push(open.mcus);
        self.runs.push(DecodableRun {
            entry: open.entry,
            mcus_before: open.mcus_before,
            start: open.start,
            end,
            counts: open.first_count..self.mcu_counts.len(),
            windows: open.first_window..self.windows.len(),
            mcus: open.mcus,
            ends_image: is_end,
            owned_until: until,
        });
    }

    /// Units between the start of `strand` and the byte `at`: how many there are
    /// up to it, and as a negative number how many there would be if it began
    /// earlier.
    fn mcus_up_to(&self, strand: &DecodableRun, at: u64) -> f32 {
        let counts = &self.mcu_counts[strand.counts.clone()];
        let bytes = |from: u64, to: u64| to_f32(usize::try_from(to - from).unwrap_or(usize::MAX));
        let all = |strand: &DecodableRun| {
            to_f32(to_usize(strand.mcus)) / bytes(strand.start, strand.end).max(1.0)
        };
        let first = strand.start.next_multiple_of(COUNT_INTERVAL_BYTES);
        let block = bytes(0, COUNT_INTERVAL_BYTES);
        let within = |index: usize| {
            // The last count is that of the end, wherever that lies.
            let next = counts.get(index + 1).filter(|_| index + 2 < counts.len())?;
            Some(to_f32(to_usize(next - counts[index])) / block)
        };
        if at < first {
            // As many to a byte as behind the first count.
            let last = counts.len().saturating_sub(2).min(RATE_COUNTS);
            let rate = if last == 0 {
                all(strand)
            } else {
                to_f32(to_usize(counts[last] - counts[0])) / (to_f32(last) * block)
            };
            if at >= strand.start {
                return bytes(strand.start, at) * rate;
            }
            // The units in front of it lie nearer than those behind.
            let ahead = to_f32(to_usize(strand.mcus_before));
            let rate = if strand.mcus_before == 0 {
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
        let index = usize::try_from((at - first) / COUNT_INTERVAL_BYTES).unwrap_or(usize::MAX);
        let before = counts[index.min(counts.len() - 1)];
        let rate = within(index).unwrap_or_else(|| all(strand));
        let into = bytes(0, (at - first) % COUNT_INTERVAL_BYTES);
        to_f32(to_usize(before)) + into * rate
    }
}

impl DecodableRuns {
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
        guide: &Predictor<'_>,
        known: &[McuSample],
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
        const LEAST_BEHIND: u64 = SYNC_BYTES / 2;

        let steps = LaneScale::new(header);
        let expected = ExpectedMcus::new(header, guide, known);
        let hope = GainEstimator::new(&expected, guide.row_step());
        // The places in the order of the medium, and which of them the end is.
        let (mut order, mut here) = (0_usize, 0_usize);
        let close = (self.cluster_count(grid) / ONE_IN).clamp(LEAST_CLOSE, MOST_CLOSE);
        let (mut places, mut ends): (Vec<PlaceEstimate>, Vec<PlaceEstimate>) =
            (Vec::new(), Vec::new());
        let mut least = 0.0;
        let keep_best = |places: &mut Vec<PlaceEstimate>, most: usize| {
            if places.len() > most {
                places.select_nth_unstable_by(most, |a, b| b.gain.total_cmp(&a.gain));
                places.truncate(most);
            }
        };
        let strands = self.batches.iter();
        let strands = strands.flat_map(|part| part.runs.iter().map(move |one| (part, one)));
        for (part, strand) in strands {
            let least_behind = if strand.ends_image { 0 } else { LEAST_BEHIND };
            let mut at = grid.ceil(strand.entry.saturating_sub(MIN_RUN_BYTES));
            while at.saturating_add(least_behind) < strand.end && at < strand.owned_until {
                order += 1;
                if at < end {
                    here = order;
                }
                if let Some(place) = part.first_look(strand, at, order, &steps, &hope, &expected) {
                    let is_end = place.count_tolerance.is_some();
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
                let tells = place.evidence(&steps, guide, &expected);
                let away = to_f32(place.order.abs_diff(here) + 1).ln();
                (tells > 0.0).then(|| Proposal {
                    offset: place.offset,
                    evidence: tells - away,
                    distance_penalty: away,
                    ends_image: place.count_tolerance.is_some(),
                })
            })
            .collect();
        proposals.sort_by(|a, b| {
            b.evidence
                .total_cmp(&a.evidence)
                .then(a.offset.cmp(&b.offset))
        });
        // More than one strand can say something about a place.
        let mut seen = HashSet::new();
        proposals.retain(|proposal| seen.insert(proposal.offset));
        proposals
    }
}

impl RunBatch {
    /// The first look at the place `at` of a strand: how much better the
    /// photograph foretells its first windows than each one the next.
    fn first_look(
        &self,
        strand: &DecodableRun,
        at: u64,
        order: usize,
        steps: &LaneScale,
        hope: &GainEstimator,
        expected: &ExpectedMcus,
    ) -> Option<PlaceEstimate<'_>> {
        let windows = &self.windows[strand.windows.clone()];
        let before = self.mcus_up_to(strand, at);
        // The first window behind the bytes that a decoder needs to be in step. In
        // a smooth picture so many can hold a row, and nothing would be left to
        // hold against the one above.
        let in_step = (at + SYNC_BYTES).max(strand.start + SYNC_BYTES / 2);
        let part_of_a_row = before.max(0.0) + 0.25 * to_f32(expected.mcus_per_row);
        let in_step = self.mcus_up_to(strand, in_step).min(part_of_a_row);
        let first = floor_to_usize((in_step / to_f32(WINDOW_MCUS)).ceil());
        let seen = windows.get(first..).unwrap_or_default();
        let loose = self.remaining_mcus_tolerance(strand, at, before, expected);
        let place = PlaceEstimate {
            windows: seen,
            offset: at,
            order,
            first_expected: 0,
            gain: 0.0,
            count_tolerance: loose,
        };
        let Some(begin) = seen.first() else {
            // Of so little there is only the number of its units.
            return loose.map(|_| place);
        };
        // It never lies before the place itself, so this is not negative even
        // when it is moved back.
        let from = floor_to_usize(to_f32(first * WINDOW_MCUS) - before + 0.5) + MISCOUNTED_MCUS;

        let zero = reference_of(begin);
        let gain_at = |moved| hope.gain(from.saturating_add_signed(moved), seen, &zero, steps);
        let mut gain = gain_at(0);
        // The units before the decoder was in step may be miscounted.
        if strand.start + BLOCK_BYTES as u64 > at || gain > 0.0 {
            for moved in MCU_SHIFTS {
                gain = gain.max(gain_at(moved));
            }
        }
        Some(PlaceEstimate {
            first_expected: from,
            gain,
            ..place
        })
    }

    /// Whether the image that ends with `strand` has as many units left behind
    /// `at` as the photograph misses, and give or take how many.
    ///
    /// Those a decoder miscounts before it is in step are as many as fit in so
    /// many bytes.
    fn remaining_mcus_tolerance(
        &self,
        strand: &DecodableRun,
        at: u64,
        before: f32,
        expected: &ExpectedMcus,
    ) -> Option<f32> {
        if !strand.ends_image {
            return None;
        }
        let ahead = (at + 2 * BLOCK_BYTES as u64).min(strand.end);
        let bytes = to_f32(usize::try_from(ahead - at).unwrap_or(usize::MAX));
        let units = self.mcus_up_to(strand, ahead) - before;
        let loose = 4.0 + 256.0 * units / bytes;
        let left = to_f32(to_usize(strand.mcus)) - before;
        ((left - expected.missing_mcus).abs() < loose).then_some(loose)
    }
}

/// Units by which the place of a strand in the picture is tried to be off.
const MCU_SHIFTS: [isize; 4] = [8, -8, 16, -16];

/// A place that passed the first look.
#[derive(Clone, Copy, Debug)]
struct PlaceEstimate<'a> {
    /// The windows of its strand, from the first that counts.
    windows: &'a [PackedWindow],
    offset: u64,
    /// Which one it is of all places on the medium.
    order: usize,
    /// Where in what is expected the first of these windows lies.
    first_expected: usize,
    gain: f32,
    /// How many units more or less its strand may leave, when they are those
    /// that are missing.
    count_tolerance: Option<f32>,
}

impl PlaceEstimate<'_> {
    /// All that the index tells of it.
    fn evidence(&self, steps: &LaneScale, guide: &Predictor<'_>, expected: &ExpectedMcus) -> f32 {
        /// How far the evidence may fall before the rest is not looked at.
        const DROP: f32 = 8.0;
        /// What a place has to tell more when its units were miscounted by one
        /// window, and by two.
        const MOVED: [f32; 2] = [3.0, 4.5];

        let windows = self.windows;
        let zero = windows.first().map_or([0; LANES], reference_of);
        let window = |index: usize| {
            let shown = steps.unpack(&windows[index], &zero);
            let [blue_at, red_at] = [TOP_ROW_LANE + ROW_HALVES, TOP_ROW_LANE + ROW_HALVES + 1];
            Window {
                level: std::array::from_fn(|component| shown[component] + MID_LEVEL),
                top_row: RowLevel {
                    brightness: std::array::from_fn(|half| shown[TOP_ROW_LANE + half] + MID_LEVEL),
                    color: [shown[blue_at] + MID_LEVEL, shown[red_at] + MID_LEVEL],
                },
            }
        };
        let level = |index: usize| window(index).level;
        // The row above, in windows.
        let row = to_f32(expected.mcus_per_row) / to_f32(WINDOW_MCUS);
        let mut most = 0.0_f32;
        for moved in [0].into_iter().chain(MCU_SHIFTS) {
            let from = self.first_expected.saturating_add_signed(moved);
            let mut evidence = Evidence::new(false, guide.row_step());
            let (mut sum, mut highest) = (0.0_f32, 0.0_f32);
            for index in 0..windows.len() {
                let at = from + index * WINDOW_MCUS;
                if at >= expected.judged_mcus {
                    break;
                }
                let above = expected.row_above[at];
                let up = to_f32(index) - row;
                let within = (above.is_none() && up > 0.0 && row >= 1.0).then(|| {
                    let (first, share) = (floor_to_usize(up), up.fract());
                    let (one, other) = (level(first), level(first + 1));
                    let between = |component: usize| {
                        one[component] * (1.0 - share) + other[component] * share
                    };
                    let shown = at.checked_sub(expected.mcus_per_row);
                    let shown = shown.and_then(|at| expected.thumbnail[at]);
                    OwnRowAbove {
                        level: std::array::from_fn(between),
                        thumbnail: shown.map_or([0.0; LEVEL_COMPONENTS], |shown| shown.level),
                    }
                });
                sum += evidence.add(
                    window(index),
                    &Expectation {
                        thumbnail: expected.thumbnail[at],
                        row_above: above,
                        shape_log_ratio: None,
                        own_row_above: within,
                    },
                );
                highest = highest.max(sum);
                if highest - sum > DROP {
                    break;
                }
            }
            let less = match moved.unsigned_abs() / WINDOW_MCUS {
                0 => 0.0,
                windows => MOVED[windows - 1],
            };
            most = most.max(highest - less);
        }
        // Few ends have the right number of units by chance.
        let by_count = self
            .count_tolerance
            .map(|loose| (expected.total_mcus / (2.0 * loose)).ln());
        most + by_count.unwrap_or(0.0)
    }
}

/// The window that eight units make, by their `sums` and the sum of their first
/// lines, when each has so many `blocks` of a component.
fn pack_window(
    sums: &[i64; LEVEL_COMPONENTS],
    line: &UnscaledTopRow,
    blocks: [i64; LEVEL_COMPONENTS],
) -> PackedWindow {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "it is rounded, and the cast saturates"
    )]
    let whole = |number: f32| number.round() as i64;
    let mut kept = [0; LANES];
    for (kept, (sum, blocks)) in kept.iter_mut().zip(sums.iter().zip(blocks)) {
        *kept = wrap((sum + blocks / 2).div_euclid(blocks));
    }
    // A colour that is off by more than a byte holds is off by as much as that.
    let least = i64::from(i8::MIN);
    let colour = line.color_above_dc.map(|sum| {
        let parts = whole(sum * COLOR_PARTS_PER_SLOPE / to_f32(WINDOW_MCUS));
        parts.clamp(least, i64::from(i8::MAX)) - least
    });
    kept[COLOR_LANE] = wrap(colour[1] << 8 | colour[0]);
    // Each half has half of the units, each of which has two halves.
    for half in 0..ROW_HALVES {
        let in_parts = |sum: f32, parts: f32| whole(sum * parts / to_f32(WINDOW_MCUS));
        kept[TOP_ROW_LANE + half] = wrap(in_parts(line.dc[half], PARTS_PER_DC_STEP));
        let off = in_parts(line.above_dc[half], PARTS_PER_SLOPE);
        kept[TOP_ROW_LANE + ROW_HALVES + half] = wrap(off.clamp(i16::MIN.into(), i16::MAX.into()));
    }
    kept
}

/// The level of a window and its first line, as levels.
type Lanes = [f32; LANES];

/// A number for each component, for each lane that says something about it.
fn to_lanes([bright, blue, red]: Level) -> Lanes {
    [bright, blue, red, 0.0, bright, bright, blue, red]
}

/// What stands for the middle in all windows of a strand: the level of `first`.
fn reference_of(first: &PackedWindow) -> PackedWindow {
    let bright = first[0];
    [bright, first[1], first[2], 0, bright, bright, 0, 0]
}

/// How many levels the parts are that the numbers of a window are kept in.
struct LaneScale {
    lanes: Lanes,
    color: [f32; LEVEL_COMPONENTS - 1],
}

impl LaneScale {
    fn new(header: &JpegHeader) -> Self {
        let [bright, blue, red] = header
            .level_per_dc_step()
            .map(|step| step / PARTS_PER_DC_STEP);
        let [slope, of_blue, of_red] = header.vertical_scale();
        let slope = slope / PARTS_PER_SLOPE;
        Self {
            lanes: [bright, blue, red, 0.0, bright, bright, slope, slope],
            color: [of_blue, of_red].map(|slope| slope / COLOR_PARTS_PER_SLOPE),
        }
    }

    /// What the window `kept` shows, in levels from `zero` on.
    fn unpack(&self, kept: &PackedWindow, zero: &PackedWindow) -> Lanes {
        let lanes: Lanes = std::array::from_fn(|lane| {
            f32::from(kept[lane].wrapping_sub(zero[lane])) * self.lanes[lane]
        });
        let [bright, blue, red, _, left, right, left_off, right_off] = lanes;
        let colour = kept[COLOR_LANE].to_le_bytes();
        let off =
            |place: usize| (f32::from(colour[place]) + f32::from(i8::MIN)) * self.color[place];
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
fn wrap(number: i64) -> i16 {
    number as i16
}

/// What a photograph expects of the units behind what is known of it, and of
/// [`MISCOUNTED_MCUS`] before that.
struct ExpectedMcus {
    /// What the thumbnail shows for the window that begins at each, and how far
    /// off that is taken to be.
    thumbnail: Vec<Option<Prediction>>,
    /// The last line of the window above, where that is known.
    row_above: Vec<Option<RowLevel>>,
    /// Units of these that a place is judged by.
    judged_mcus: usize,
    mcus_per_row: usize,
    /// Units of the photograph, and those that are missing.
    total_mcus: f32,
    missing_mcus: f32,
}

impl ExpectedMcus {
    fn new(header: &JpegHeader, guide: &Predictor<'_>, known: &[McuSample]) -> Self {
        let (total, mcus_per_row) = (
            to_usize(header.mcu_count()),
            to_usize(header.mcus_per_row()),
        );
        let left = total.saturating_sub(known.len() + WINDOW_MCUS - 1);
        let reach = JUDGED_MCUS.min(left);
        let units = (0..reach + 2 * MISCOUNTED_MCUS)
            .map(|index| (known.len() + index).checked_sub(MISCOUNTED_MCUS));
        Self {
            thumbnail: units
                .clone()
                .map(|unit| guide.thumbnail_at(unit?))
                .collect(),
            row_above: units
                .map(|unit| {
                    let up = unit?.checked_sub(mcus_per_row)?;
                    (up + WINDOW_MCUS <= known.len()).then(|| bottom_row_at(known, up))
                })
                .collect(),
            judged_mcus: reach + MISCOUNTED_MCUS,
            mcus_per_row,
            total_mcus: to_f32(total),
            missing_mcus: to_f32(total.saturating_sub(known.len())),
        }
    }
}

/// What is expected, laid out for the first look: windows in a row lie in a row
/// in memory, whichever unit the first of them begins at.
struct GainEstimator {
    /// For each unit that this may be, what every window is expected to be, and
    /// one over how far off that is taken to be: its level by the thumbnail, and
    /// its first line by the row above.
    tracks: [Vec<(Lanes, Lanes)>; WINDOW_MCUS],
    /// Whether the thumbnail says anything, and the first unit of which the row
    /// above does. That is not the first when less than a row is known.
    has_thumbnail: bool,
    first_row_above: Option<usize>,
}

impl GainEstimator {
    fn new(expected: &ExpectedMcus, row_step: Level) -> Self {
        let rail = |first: usize| {
            let mut rail = Vec::new();
            let mut has_begun = false;
            for at in (first..expected.thumbnail.len()).step_by(WINDOW_MCUS) {
                let (by_sketch, by_above) = (expected.thumbnail[at], expected.row_above[at]);
                if has_begun && by_sketch.is_none() && by_above.is_none() {
                    break;
                }
                has_begun |= by_sketch.is_some() || by_above.is_some();
                // Where nothing is known, nothing is far from it.
                let (mut shown, mut finer) = ([0.0; LANES], [0.0; LANES]);
                if let Some(Prediction { level, tolerance }) = by_sketch {
                    shown[..LEVEL_COMPONENTS].copy_from_slice(&level);
                    finer[..LEVEL_COMPONENTS].copy_from_slice(&tolerance.map(f32::recip));
                }
                if let Some(RowLevel {
                    brightness: halves,
                    color: colour,
                }) = by_above
                {
                    shown[TOP_ROW_LANE..TOP_ROW_LANE + ROW_HALVES].copy_from_slice(&halves);
                    shown[TOP_ROW_LANE + ROW_HALVES..].copy_from_slice(&colour);
                    let row = to_lanes(row_step.map(f32::recip));
                    finer[TOP_ROW_LANE..].copy_from_slice(&row[TOP_ROW_LANE..]);
                }
                rail.push((shown, finer));
            }
            rail
        };
        Self {
            tracks: std::array::from_fn(rail),
            has_thumbnail: expected.thumbnail.iter().any(Option::is_some),
            first_row_above: expected.row_above.iter().position(Option::is_some),
        }
    }

    /// How much better the windows of `seen` are foretold than each by the ones
    /// before it, when the first begins at the unit `from`: how far each lies
    /// from those, less how far from what was expected, in tolerances.
    ///
    /// Every place on the medium is asked this, so it works on all numbers of a
    /// window at once and gives up early.
    fn gain(
        &self,
        from: usize,
        seen: &[PackedWindow],
        zero: &PackedWindow,
        steps: &LaneScale,
    ) -> f32 {
        /// Windows that it takes in, and fewest that say anything.
        const MOST: usize = 32;
        const LEAST: usize = 4;
        /// Windows after which a place that is foretold this badly is given up.
        const GLANCE: usize = 8;
        const HOPELESS: f32 = -4.0;
        /// What a window that is off by more is taken to be off by.
        const FURTHEST: f32 = 4.0;

        let rail = &self.tracks[from % WINDOW_MCUS];
        let rail = rail.get(from / WINDOW_MCUS..).unwrap_or_default();
        // The window with which the row above begins.
        let above_from = self
            .first_row_above
            .unwrap_or_default()
            .saturating_sub(from);
        let above_from = above_from.div_ceil(WINDOW_MCUS);
        let windows = seen.len().min(rail.len()).min(above_from + MOST);
        if windows < above_from + LEAST && !self.has_thumbnail || windows < LEAST {
            return 0.0;
        }
        let (seen, rail) = (&seen[..windows], &rail[..windows]);
        // What the windows before tell of the next, and what the expected ones
        // were off by.
        let mut before = steps.unpack(&seen[0], zero);
        let mut off: Lanes = std::array::from_fn(|lane| before[lane] - rail[0].0[lane]);
        let mut gains = [0.0; LANES];
        for (index, (window, (expected, finer))) in seen.iter().zip(rail).enumerate().skip(1) {
            let shown = steps.unpack(window, zero);
            if index == above_from {
                for lane in TOP_ROW_LANE..LANES {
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
            if index == GLANCE && self.combine(&gains) < HOPELESS {
                break;
            }
        }
        self.combine(&gains)
    }

    /// What the thumbnail and the row above tell together. The one that tells
    /// more is right as often as both are.
    fn combine(&self, gains: &Lanes) -> f32 {
        /// What each counts for when both speak.
        const BOTH: f32 = 0.7;

        let (by_sketch, by_above) = gains.split_at(TOP_ROW_LANE);
        let [by_sketch, by_above] = [by_sketch, by_above].map(|gains| gains.iter().sum::<f32>());
        match (self.has_thumbnail, self.first_row_above.is_some()) {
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

    use super::{BLOCK_BYTES, ByteOffset, DecodableRuns, MISCOUNTED_MCUS, to_f32, to_usize};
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
                let mut strands = DecodableRuns::default();
                let read = strands.read(src, &header, at..end, end, scratch);
                read.expect("memory");
                let part = strands.batches.first().expect("a strand");
                let last = part.runs.last().expect("a strand");
                assert!(last.ends_image, "{seed:x}, {at}");
                let left = to_f32(to_usize(last.mcus)) - part.mcus_up_to(last, at);
                let behind = ends.len() - ends.partition_point(|end| *end <= at);
                // A decoder that is out of step for long miscounts some more.
                let most = to_f32(2 * MISCOUNTED_MCUS);
                let off = (left - to_f32(behind)).abs();
                assert!(off < most, "{seed:x}, {at}: {left} of {behind}");
            }
        }
    }
}
