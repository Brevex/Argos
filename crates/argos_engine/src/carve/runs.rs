//! What lies on a medium of photographs, read as data of one coding.
//!
//! A piece without its header still decodes with that of its photograph, or of
//! another one of the same camera. It does not say where in the picture it
//! belongs, nor how bright it is. But it says how the level changes from one
//! MCU to the next, how many there are, and whether the image ends with it.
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
use super::{BLOCK_BYTES, ClusterGrid, floor_to_usize, to_f32, to_usize};
use crate::finding::{ByteRange, MediumError, Spans};

/// Bytes behind which a decoder that was let in anywhere is in step. Half of
/// them needed less than 100, and one of a hundred more than 640.
const SYNC_BYTES: u64 = 1024;

/// A shorter run shows less than two rows of a photograph, and other data is full of those.
const MIN_RUN_BYTES: u64 = 2 * SYNC_BYTES;

/// How many MCUs are missing says more about the end of an image than what it shows.
const MIN_FINAL_RUN_BYTES: u64 = SYNC_BYTES / 4;

const EOI_BYTES: u64 = 2;

/// A piece begins at a sector, wherever its volume does.
const COUNT_INTERVAL_BYTES: u64 = 512;

/// How finely a window keeps its level: in parts of a step of the DC coefficient. With as many as
/// a window has MCUs nothing is divided by them.
const PARTS_PER_DC_STEP: f32 = 8.0;
const _: () = assert!(WINDOW_MCUS == 8);

/// How finely it keeps by how much its top row is off from its blocks: in parts of a slope
/// ([`JpegHeader::vertical_scale`]).
const PARTS_PER_SLOPE: f32 = 64.0;
const COLOR_PARTS_PER_SLOPE: f32 = 16.0;

/// Ten rows of a small photograph, and two of the largest.
const JUDGED_MCUS: usize = 640;

/// The decoder miscounts a few before it is in step.
const MISCOUNTED_MCUS: usize = 16;
const MCU_SHIFTS: [isize; 4] = [8, -8, 16, -16];

/// Every run of one coding, in the order of the medium.
#[derive(Clone, Debug, Default)]
pub struct DecodableRuns {
    /// Each holds what was read in one go, so nothing is moved to put them together.
    batches: Vec<RunBatch>,
}

#[derive(Clone, Debug, Default)]
struct RunBatch {
    runs: Vec<DecodableRun>,
    mcu_counts: Vec<u32>,
    windows: Vec<PackedWindow>,
}

/// A stretch that the decoder went through without a fault.
#[derive(Clone, Debug)]
struct DecodableRun {
    /// Where the decoder was let in, and how many MCUs it met from there on up to the start. They
    /// lie before the first restart marker, behind which levels do not go on.
    entry: u64,
    mcus_before_start: u32,
    start: u64,
    end: u64,
    mcus: u32,
    ends_image: bool,
    /// Another run has the same data from there on.
    owned_until: u64,
    /// The MCUs before each multiple of [`COUNT_INTERVAL_BYTES`], and all of them.
    counts: Range<usize>,
    windows: Range<usize>,
}

/// What is kept of a window, as many numbers as one register holds: its level, by how much its top
/// row is off from that in either colour, how bright the blocks are that this row lies in, on the
/// left and on the right, and by how much it is off from those.
///
/// None of it depends on the quantizers of an image, so one reading serves all photographs of a
/// coding. The levels are right but for a constant, which is the same along a run. They wrap, and
/// only differences are taken of them.
type PackedWindow = [i16; LANES];
type Lanes = [f32; LANES];

const LANES: usize = 8;
const COLOR_LANE: usize = LEVEL_COMPONENTS;
const TOP_ROW_LANE: usize = LANES / 2;

/// Where images end that lie on a medium, in its order.
#[derive(Clone, Debug)]
pub struct ImageEnds<'a>(Vec<ImageEnd<'a>>);

#[derive(Clone, Copy, Debug)]
pub(super) struct ImageEnd<'a> {
    batch: &'a RunBatch,
    run: &'a DecodableRun,
}

/// Data of images that goes on without a fault, and that nobody has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrphanRun {
    pub range: ByteRange,
    /// MCUs that it has at the most.
    pub mcus: u32,
    pub ends_image: bool,
}

/// Where a photograph may go on.
#[derive(Clone, Copy, Debug)]
pub(super) struct Proposal {
    pub(super) offset: u64,
    /// How much the data there tells for it, less the penalty.
    pub(super) evidence: f32,
    /// The logarithm of how many places lie as near to the end of the piece before.
    pub(super) distance_penalty: f32,
    /// Whether the image that ends there has as many MCUs left as the photograph misses.
    pub(super) ends_image: bool,
}

impl DecodableRuns {
    /// Adds the runs that begin in `starts`. The last one is followed out of that, up to the limit
    /// of the `source`.
    ///
    /// # Errors
    ///
    /// Fails when the source cannot be read. The runs before that are kept.
    pub fn read<R: Read + Seek>(
        &mut self,
        source: ScanSource<'_, R>,
        starts: Range<u64>,
    ) -> Result<(), MediumError> {
        let mut reader = RunReader {
            batch: self.batches.pop().unwrap_or_default(),
            open: OpenRun::default(),
            blocks_per_mcu: source.header.blocks_per_mcu().map(i64::from),
            owned_until: starts.end,
        };
        let outcome =
            source.decode_from_unknown_offset(starts, |event, at| reader.handle(event, at));
        if !reader.batch.runs.is_empty() {
            self.batches.push(reader.batch);
        }
        outcome
    }

    /// Adds the runs of what lies behind that of these.
    pub fn append(&mut self, behind: Self) {
        self.batches.extend(behind.batches);
    }

    /// Forgets all that these say but where they lie, which [`Self::orphans`] is enough for.
    pub fn keep_only_ranges(&mut self) {
        for batch in &mut self.batches {
            batch.mcu_counts.clear();
            batch.windows.clear();
            for run in &mut batch.runs {
                (run.counts, run.windows) = (0..0, 0..0);
            }
        }
    }

    pub fn shrink_to_fit(&mut self) {
        for batch in &mut self.batches {
            batch.runs.shrink_to_fit();
            batch.mcu_counts.shrink_to_fit();
            batch.windows.shrink_to_fit();
        }
    }

    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        (self.batches.iter())
            .map(|batch| {
                size_of_val(batch.runs.as_slice())
                    + size_of_val(batch.mcu_counts.as_slice())
                    + size_of_val(batch.windows.as_slice())
            })
            .sum()
    }

    /// Places of `grid` that lie in these, about.
    pub(super) fn cluster_count(&self, grid: ClusterGrid) -> usize {
        let bytes: u64 = self.runs().map(|(_, run)| run.end - run.start).sum();
        usize::try_from(bytes / grid.cluster_bytes()).unwrap_or(usize::MAX)
    }

    #[must_use]
    pub fn image_ends(&self) -> ImageEnds<'_> {
        let mut ends: Vec<ImageEnd> = (self.runs())
            .filter(|(_, run)| run.ends_image)
            .map(|(batch, run)| ImageEnd { batch, run })
            .collect();
        // One that was followed out of the range it begins in is there twice.
        ends.sort_unstable_by_key(|end| (end.end(), end.run.start));
        ends.dedup_by_key(|end| end.end());
        ImageEnds(ends)
    }

    /// What there is in these besides the bytes that are `taken`, in the order of the medium.
    #[must_use]
    pub fn orphans(&self, taken: &Spans) -> Vec<OrphanRun> {
        struct Stretch {
            range: Range<u64>,
            entry: u64,
            mcus: u32,
            ends_image: bool,
        }

        let mut stretches: Vec<Stretch> = Vec::new();
        for (_, run) in self.runs() {
            let marker_bytes = if run.ends_image { EOI_BYTES } else { 0 };
            let end = run.end.saturating_add(marker_bytes);
            match stretches.last_mut() {
                // One that was followed out of the range it begins in holds the next as well.
                Some(last) if last.range.end >= end => {}
                // Behind the first restart marker the same data goes on as another run.
                Some(last) if last.entry == run.entry => {
                    (last.range.end, last.ends_image) = (end, run.ends_image);
                    last.mcus = last.mcus.saturating_add(run.mcus);
                }
                _ => stretches.push(Stretch {
                    range: run.start..end,
                    entry: run.entry,
                    mcus: run.mcus,
                    ends_image: run.ends_image,
                }),
            }
        }
        (stretches.into_iter())
            .flat_map(|stretch| {
                (taken.gaps_in(stretch.range.clone())).map(move |gap| OrphanRun {
                    ends_image: stretch.ends_image && gap.end == stretch.range.end,
                    range: ByteRange::from(gap),
                    mcus: stretch.mcus,
                })
            })
            .collect()
    }

    /// The places of `grid` where the photograph may go on, the best first. None of them is one
    /// that `is_taken`.
    ///
    /// Every place is looked at, and the best of them more closely, with all at which as many MCUs
    /// are left as the photograph misses. What each tells is less the more places lie between it
    /// and the `end` of the piece before: an allocator that finds no room goes on nearby.
    pub(super) fn propose(
        &self,
        expected: &ExpectedMcus,
        end: u64,
        grid: ClusterGrid,
        is_taken: impl Fn(u64) -> bool,
    ) -> Vec<Proposal> {
        let (places, before_end) = self.promising_places(expected, end, grid, is_taken);
        let mut proposals: Vec<Proposal> = (places.iter())
            .filter_map(|place| {
                let evidence = place.evidence(expected);
                let distance_penalty = to_f32(place.order.abs_diff(before_end) + 1).ln();
                (evidence > 0.0).then(|| Proposal {
                    offset: place.offset,
                    evidence: evidence - distance_penalty,
                    distance_penalty,
                    ends_image: place.count_tolerance.is_some(),
                })
            })
            .collect();
        proposals.sort_by(|a, b| (b.evidence.total_cmp(&a.evidence)).then(a.offset.cmp(&b.offset)));
        // More than one run can say something about a place.
        let mut seen = HashSet::new();
        proposals.retain(|proposal| seen.insert(proposal.offset));
        proposals
    }

    /// The places that are worth a closer look, and how many of all lie before `end`.
    fn promising_places(
        &self,
        expected: &ExpectedMcus,
        end: u64,
        grid: ClusterGrid,
        is_taken: impl Fn(u64) -> bool,
    ) -> (Vec<PlaceEstimate<'_>>, usize) {
        const ONE_IN: usize = 64;
        const MIN_PLACES: usize = 2048;
        const MAX_PLACES: usize = 32_768;

        let estimator = GainEstimator::new(expected);
        let most = (self.cluster_count(grid) / ONE_IN).clamp(MIN_PLACES, MAX_PLACES);
        let (mut places, mut image_ends) = (Vec::new(), Vec::new());
        let mut min_gain = 0.0;
        let (mut order, mut before_end) = (0, 0);
        for (batch, run) in self.runs() {
            for offset in run.places(grid) {
                order += 1;
                if offset < end {
                    before_end = order;
                }
                let place = batch.estimate(run, offset, order, &estimator);
                let ends_image = place.count_tolerance.is_some();
                if (ends_image || place.gain > min_gain) && !is_taken(offset) {
                    if ends_image {
                        &mut image_ends
                    } else {
                        &mut places
                    }
                    .push(place);
                }
            }
            if places.len() > 4 * most {
                keep_best(&mut places, most);
                min_gain = (places.iter()).fold(f32::MAX, |least, place| least.min(place.gain));
            }
            if image_ends.len() > 4 * MAX_PLACES {
                keep_best(&mut image_ends, MAX_PLACES);
            }
        }
        keep_best(&mut places, most);
        keep_best(&mut image_ends, MAX_PLACES);
        places.append(&mut image_ends);
        (places, before_end)
    }

    fn runs(&self) -> impl Iterator<Item = (&RunBatch, &DecodableRun)> {
        (self.batches.iter()).flat_map(|batch| batch.runs.iter().map(move |run| (batch, run)))
    }
}

fn keep_best(places: &mut Vec<PlaceEstimate<'_>>, most: usize) {
    if places.len() > most {
        places.select_nth_unstable_by(most, |a, b| b.gain.total_cmp(&a.gain));
        places.truncate(most);
    }
}

impl<'a> ImageEnds<'a> {
    pub(super) fn within(&self, range: Range<u64>) -> impl Iterator<Item = &ImageEnd<'a>> {
        let first = self.0.partition_point(|end| end.end() < range.start);
        (self.0[first..].iter()).take_while(move |end| end.end() <= range.end)
    }
}

impl ImageEnd<'_> {
    /// The first byte behind the image.
    pub(super) fn end(&self) -> u64 {
        self.run.end.saturating_add(EOI_BYTES)
    }

    /// The first sector behind which no more than `most` MCUs lie, and how many do.
    pub(super) fn last_mcus(&self, most: u32) -> (u64, u32) {
        let counts = self.batch.sector_counts(self.run);
        let before = self.run.mcus.saturating_sub(most);
        let sector = counts.partition_point(|mcus| *mcus < before);
        counts.get(sector).map_or((self.end(), 0), |mcus| {
            let into_counts = sector as u64 * COUNT_INTERVAL_BYTES;
            (
                self.run.first_count_at().saturating_add(into_counts),
                self.run.mcus - mcus,
            )
        })
    }
}

/// Takes down the runs that a decoder goes through.
struct RunReader {
    batch: RunBatch,
    open: OpenRun,
    blocks_per_mcu: [i64; LEVEL_COMPONENTS],
    owned_until: u64,
}

#[derive(Default)]
struct OpenRun {
    entry: u64,
    mcus_before_start: u32,
    start: u64,
    first_count: usize,
    first_window: usize,
    mcus: u32,
    next_count_at: u64,
    /// Of the MCUs since the last window.
    dc_sums: [i64; LEVEL_COMPONENTS],
    top_row: UnscaledTopRow,
}

impl RunReader {
    fn handle(&mut self, event: WalkEvent, at: u64) {
        match event {
            WalkEvent::Entered => self.open(at, 0, at),
            WalkEvent::Mcu(dc_sums, top_row) => self.add_mcu(&dc_sums, &top_row, at),
            WalkEvent::Restarted => {
                self.close(at, false);
                self.open(self.open.entry, self.open.mcus, at);
            }
            WalkEvent::Faulted => self.close(at, false),
            WalkEvent::ImageEnded => self.close(at, true),
        }
    }

    fn open(&mut self, entry: u64, mcus_before_start: u32, start: u64) {
        self.open = OpenRun {
            entry,
            mcus_before_start,
            start,
            first_count: self.batch.mcu_counts.len(),
            first_window: self.batch.windows.len(),
            next_count_at: start.next_multiple_of(COUNT_INTERVAL_BYTES),
            ..OpenRun::default()
        };
        self.count_up_to(start);
    }

    fn count_up_to(&mut self, at: u64) {
        while at >= self.open.next_count_at {
            self.batch.mcu_counts.push(self.open.mcus);
            self.open.next_count_at += COUNT_INTERVAL_BYTES;
        }
    }

    fn add_mcu(&mut self, dc_sums: &DcSums, top_row: &UnscaledTopRow, end: u64) {
        let open = &mut self.open;
        open.mcus = open.mcus.saturating_add(1);
        for (sum, dc_sum) in open.dc_sums.iter_mut().zip(dc_sums) {
            *sum += i64::from(*dc_sum);
        }
        let index = (to_usize(open.mcus) - 1) % WINDOW_MCUS;
        // The two halves of an MCU lie in the same one of a window.
        let half = index * ROW_HALVES / WINDOW_MCUS;
        open.top_row.dc[half] += top_row.dc.iter().sum::<f32>();
        open.top_row.above_dc[half] += top_row.above_dc.iter().sum::<f32>();
        let colors = open.top_row.color_above_dc.iter_mut();
        for (sum, color) in colors.zip(top_row.color_above_dc) {
            *sum += color;
        }
        if index + 1 == WINDOW_MCUS {
            let window = pack_window(&open.dc_sums, &open.top_row, self.blocks_per_mcu);
            self.batch.windows.push(window);
            open.dc_sums = [0; LEVEL_COMPONENTS];
            open.top_row = UnscaledTopRow::default();
        }
        self.count_up_to(end);
    }

    /// Keeps the open run when it is long enough to say something.
    fn close(&mut self, end: u64, ends_image: bool) {
        let Self { batch, open, .. } = self;
        let min_bytes = if ends_image {
            MIN_FINAL_RUN_BYTES
        } else {
            MIN_RUN_BYTES
        };
        if end.saturating_sub(open.start) < min_bytes {
            batch.mcu_counts.truncate(open.first_count);
            batch.windows.truncate(open.first_window);
            return;
        }
        batch.mcu_counts.push(open.mcus);
        batch.runs.push(DecodableRun {
            entry: open.entry,
            mcus_before_start: open.mcus_before_start,
            start: open.start,
            end,
            mcus: open.mcus,
            ends_image,
            owned_until: self.owned_until,
            counts: open.first_count..batch.mcu_counts.len(),
            windows: open.first_window..batch.windows.len(),
        });
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a level wraps, and the cast of a float saturates"
)]
fn pack_window(
    dc_sums: &[i64; LEVEL_COMPONENTS],
    top_row: &UnscaledTopRow,
    blocks_per_mcu: [i64; LEVEL_COMPONENTS],
) -> PackedWindow {
    let [brightness, blue, red] = std::array::from_fn(|component| {
        let blocks = blocks_per_mcu[component];
        (dc_sums[component] + blocks / 2).div_euclid(blocks) as i16
    });
    let mean_in_parts = |sum: f32, parts: f32| (sum * parts / to_f32(WINDOW_MCUS)).round();
    let color_off = (top_row.color_above_dc)
        .map(|sum| (mean_in_parts(sum, COLOR_PARTS_PER_SLOPE) as i8).cast_unsigned());
    // Each half has half of the MCUs, each of which has two halves.
    let [left, right] = (top_row.dc).map(|sum| mean_in_parts(sum, PARTS_PER_DC_STEP) as i64 as i16);
    let [left_off, right_off] =
        (top_row.above_dc).map(|sum| mean_in_parts(sum, PARTS_PER_SLOPE) as i16);
    [
        brightness,
        blue,
        red,
        i16::from_le_bytes(color_off),
        left,
        right,
        left_off,
        right_off,
    ]
}

/// What stands for the middle in all windows of a run: the level of the `first`.
fn reference_of(first: &PackedWindow) -> PackedWindow {
    let [brightness, blue, red, ..] = *first;
    [brightness, blue, red, 0, brightness, brightness, 0, 0]
}

/// How many levels one part is of the numbers that are kept of a window.
#[derive(Clone, Copy, Debug)]
struct LaneScale {
    lanes: Lanes,
    color: [f32; LEVEL_COMPONENTS - 1],
}

impl LaneScale {
    fn new(header: &JpegHeader) -> Self {
        let [brightness, blue, red] =
            (header.level_per_dc_step()).map(|step| step / PARTS_PER_DC_STEP);
        let [slope, blue_slope, red_slope] = header.vertical_scale();
        let slope = slope / PARTS_PER_SLOPE;
        Self {
            lanes: [
                brightness, blue, red, 0.0, brightness, brightness, slope, slope,
            ],
            color: [blue_slope, red_slope].map(|slope| slope / COLOR_PARTS_PER_SLOPE),
        }
    }

    /// The levels of `window` from `reference` on: of all of it, and of its top row.
    fn unpack(&self, window: &PackedWindow, reference: &PackedWindow) -> Lanes {
        let lanes: Lanes = std::array::from_fn(|lane| {
            f32::from(window[lane].wrapping_sub(reference[lane])) * self.lanes[lane]
        });
        let [brightness, blue, red, _, left, right, left_off, right_off] = lanes;
        let color_off = window[COLOR_LANE].to_le_bytes().map(u8::cast_signed);
        [
            brightness,
            blue,
            red,
            0.0,
            left + left_off,
            right + right_off,
            blue + f32::from(color_off[0]) * self.color[0],
            red + f32::from(color_off[1]) * self.color[1],
        ]
    }
}

impl DecodableRun {
    /// The places of `grid` that this says something about, some of them in front of it.
    fn places(&self, grid: ClusterGrid) -> impl Iterator<Item = u64> + use<> {
        /// Unless an image ends with it, less than that is not worth a look.
        const MIN_BYTES_BEHIND: u64 = SYNC_BYTES / 2;

        let min_behind = if self.ends_image { 0 } else { MIN_BYTES_BEHIND };
        let until = (self.end.saturating_sub(min_behind)).min(self.owned_until);
        let first = grid.ceil(self.entry.saturating_sub(MIN_RUN_BYTES));
        let step = usize::try_from(grid.cluster_bytes()).unwrap_or(usize::MAX);
        (first..until).step_by(step)
    }

    fn first_count_at(&self) -> u64 {
        self.start.next_multiple_of(COUNT_INTERVAL_BYTES)
    }

    fn mcus_per_byte(&self) -> f32 {
        to_f32(to_usize(self.mcus)) / bytes_to_f32(self.end - self.start).max(1.0)
    }

    /// See [`RunBatch::mcus_up_to`]. As many to a byte as behind the first of the `counts`, and in
    /// front of the start as the decoder met there.
    fn mcus_before_counts(&self, at: u64, counts: &[u32]) -> f32 {
        const MAX_INTERVALS: usize = BLOCK_BYTES / 512;

        let intervals = counts.len().saturating_sub(1).min(MAX_INTERVALS);
        let rate = if intervals == 0 {
            self.mcus_per_byte()
        } else {
            let mcus = to_f32(to_usize(counts[intervals] - counts[0]));
            mcus / (to_f32(intervals) * bytes_to_f32(COUNT_INTERVAL_BYTES))
        };
        if at >= self.start {
            return bytes_to_f32(at - self.start) * rate;
        }
        let mcus_before_start = to_f32(to_usize(self.mcus_before_start));
        let rate = if self.mcus_before_start == 0 {
            rate
        } else {
            mcus_before_start / bytes_to_f32(self.start - self.entry)
        };
        if at < self.entry {
            -bytes_to_f32(self.entry - at) * rate - mcus_before_start
        } else {
            -bytes_to_f32(self.start - at) * rate
        }
    }
}

fn bytes_to_f32(bytes: u64) -> f32 {
    to_f32(usize::try_from(bytes).unwrap_or(usize::MAX))
}

impl RunBatch {
    /// The MCUs before each multiple of [`COUNT_INTERVAL_BYTES`] in `run`.
    fn sector_counts(&self, run: &DecodableRun) -> &[u32] {
        let counts = &self.mcu_counts[run.counts.clone()];
        &counts[..counts.len().saturating_sub(1)]
    }

    /// MCUs between the start of `run` and the byte `at`: how many there are up to it, and as a
    /// negative number how many there would be if it began earlier.
    fn mcus_up_to(&self, run: &DecodableRun, at: u64) -> f32 {
        let counts = self.sector_counts(run);
        let Some(into_counts) = at.checked_sub(run.first_count_at()) else {
            return run.mcus_before_counts(at, counts);
        };
        let sector = usize::try_from(into_counts / COUNT_INTERVAL_BYTES).unwrap_or(usize::MAX);
        let (before, rate) = match counts.get(sector..).unwrap_or_default() {
            [before, next, ..] => {
                let mcus = to_f32(to_usize(next - before));
                (*before, mcus / bytes_to_f32(COUNT_INTERVAL_BYTES))
            }
            [before] => (*before, run.mcus_per_byte()),
            [] => (run.mcus, run.mcus_per_byte()),
        };
        to_f32(to_usize(before)) + bytes_to_f32(into_counts % COUNT_INTERVAL_BYTES) * rate
    }

    /// The first look at the place `offset` of `run`: how much better the photograph foretells its
    /// first windows than each one the next.
    fn estimate(
        &self,
        run: &DecodableRun,
        offset: u64,
        order: usize,
        estimator: &GainEstimator<'_>,
    ) -> PlaceEstimate<'_> {
        let expected = estimator.expected;
        let mcus_before = self.mcus_up_to(run, offset);
        // In a smooth picture as many MCUs as a decoder needs to be in step can hold a row, and
        // nothing would be left to hold against the one above.
        let synchronized_at = (offset + SYNC_BYTES).max(run.start + SYNC_BYTES / 2);
        let part_of_a_row = mcus_before.max(0.0) + 0.25 * to_f32(expected.mcus_per_row);
        let skipped = (self.mcus_up_to(run, synchronized_at)).min(part_of_a_row);
        let first = floor_to_usize((skipped / to_f32(WINDOW_MCUS)).ceil());
        let windows = (self.windows[run.windows.clone()].get(first..)).unwrap_or_default();
        // It never lies before the place itself, so this is not negative even when it is moved
        // back.
        let first_expected =
            floor_to_usize(to_f32(first * WINDOW_MCUS) - mcus_before + 0.5) + MISCOUNTED_MCUS;

        let gain_at = |shift| estimator.gain(first_expected.saturating_add_signed(shift), windows);
        let mut gain = gain_at(0);
        // The MCUs before the decoder was in step may be miscounted.
        if run.start + BLOCK_BYTES as u64 > offset || gain > 0.0 {
            gain = MCU_SHIFTS.into_iter().map(gain_at).fold(gain, f32::max);
        }
        PlaceEstimate {
            windows,
            offset,
            order,
            first_expected,
            gain,
            count_tolerance: self.missing_mcus_tolerance(run, offset, mcus_before, expected),
        }
    }

    /// Give or take how many MCUs the image that ends with `run` has as many left behind `offset`
    /// as the photograph misses. A decoder miscounts as many as fit in so many bytes before it is
    /// in step.
    fn missing_mcus_tolerance(
        &self,
        run: &DecodableRun,
        offset: u64,
        mcus_before: f32,
        expected: &ExpectedMcus,
    ) -> Option<f32> {
        const MISCOUNTED_BYTES: f32 = 256.0;

        if !run.ends_image {
            return None;
        }
        let ahead = (offset + 2 * BLOCK_BYTES as u64).min(run.end);
        let mcus_ahead = self.mcus_up_to(run, ahead) - mcus_before;
        let tolerance = 4.0 + MISCOUNTED_BYTES * mcus_ahead / bytes_to_f32(ahead - offset);
        let left = to_f32(to_usize(run.mcus)) - mcus_before;
        ((left - expected.missing_mcus).abs() < tolerance).then_some(tolerance)
    }
}

/// What a photograph expects of the MCUs behind what is known of it.
pub(super) struct ExpectedMcus {
    /// The one that begins at each of these MCUs, and at each of the [`MISCOUNTED_MCUS`] before.
    windows: Vec<ExpectedWindow>,
    /// The MCUs of these that a place is judged by.
    judged_mcus: usize,
    mcus_per_row: usize,
    mcu_count: f32,
    missing_mcus: f32,
    row_step: Level,
    scale: LaneScale,
}

#[derive(Clone, Copy, Default)]
struct ExpectedWindow {
    thumbnail: Option<Prediction>,
    row_above: Option<RowLevel>,
}

impl ExpectedMcus {
    pub(super) fn new(header: &JpegHeader, predictor: &Predictor<'_>, known: &[McuSample]) -> Self {
        let mcu_count = to_usize(header.mcu_count());
        let mcus_per_row = to_usize(header.mcus_per_row());
        let row_above = |mcu: usize| {
            let above = mcu.checked_sub(mcus_per_row)?;
            (above + WINDOW_MCUS <= known.len()).then(|| bottom_row_at(known, above))
        };
        let window_at = |mcu: usize| ExpectedWindow {
            thumbnail: predictor.thumbnail_at(mcu),
            row_above: row_above(mcu),
        };
        let judged = JUDGED_MCUS.min(mcu_count.saturating_sub(known.len() + WINDOW_MCUS - 1));
        Self {
            windows: (0..judged + 2 * MISCOUNTED_MCUS)
                .map(|index| (known.len() + index).checked_sub(MISCOUNTED_MCUS))
                .map(|mcu| mcu.map_or_else(ExpectedWindow::default, window_at))
                .collect(),
            judged_mcus: judged + MISCOUNTED_MCUS,
            mcus_per_row,
            mcu_count: to_f32(mcu_count),
            missing_mcus: to_f32(mcu_count.saturating_sub(known.len())),
            row_step: predictor.row_step(),
            scale: LaneScale::new(header),
        }
    }
}

/// What is expected, laid out for the first look: windows in a row lie in a row in memory,
/// whichever MCU the first of them begins at.
struct GainEstimator<'a> {
    expected: &'a ExpectedMcus,
    tracks: [Vec<LaneTarget>; WINDOW_MCUS],
    has_thumbnail: bool,
    /// That is not the first MCU when less than a row is known.
    first_row_above: Option<usize>,
}

/// The level of a window by the thumbnail and its top row by the row above, and one over how far
/// off they are taken to be. Where nothing is known, nothing is far from it.
#[derive(Clone, Copy, Default)]
struct LaneTarget {
    levels: Lanes,
    sharpness: Lanes,
}

impl LaneTarget {
    fn new(window: &ExpectedWindow, row_step: Level) -> Self {
        let mut target = Self::default();
        if let Some(Prediction { level, tolerance }) = window.thumbnail {
            target.levels[..LEVEL_COMPONENTS].copy_from_slice(&level);
            target.sharpness[..LEVEL_COMPONENTS].copy_from_slice(&tolerance.map(f32::recip));
        }
        if let Some(row) = window.row_above {
            let ([left, right], [blue, red]) = (row.brightness, row.color);
            target.levels[TOP_ROW_LANE..].copy_from_slice(&[left, right, blue, red]);
            let [brightness, blue, red] = row_step.map(f32::recip);
            target.sharpness[TOP_ROW_LANE..].copy_from_slice(&[brightness, brightness, blue, red]);
        }
        target
    }
}

impl<'a> GainEstimator<'a> {
    fn new(expected: &'a ExpectedMcus) -> Self {
        let windows = &expected.windows;
        Self {
            expected,
            tracks: std::array::from_fn(|first| Self::track(expected, first)),
            has_thumbnail: windows.iter().any(|window| window.thumbnail.is_some()),
            first_row_above: windows.iter().position(|window| window.row_above.is_some()),
        }
    }

    /// The windows from the MCU `first` on, up to where nothing more is known.
    fn track(expected: &ExpectedMcus, first: usize) -> Vec<LaneTarget> {
        let windows = expected.windows[first..].iter().step_by(WINDOW_MCUS);
        let is_known =
            |window: &&ExpectedWindow| window.thumbnail.is_some() || window.row_above.is_some();
        let unknown = windows
            .clone()
            .take_while(|window| !is_known(window))
            .count();
        let known = windows.clone().skip(unknown).take_while(is_known).count();
        (windows.take(unknown + known))
            .map(|window| LaneTarget::new(window, expected.row_step))
            .collect()
    }

    /// How much better `windows` are foretold than each by the ones before it, when the first
    /// begins at the MCU `first_expected`: how far each lies from those, less how far from what was
    /// expected, in tolerances.
    ///
    /// Every place on the medium is asked this, so it works on all numbers of a window at once and
    /// gives up early.
    fn gain(&self, first_expected: usize, windows: &[PackedWindow]) -> f32 {
        const MAX_WINDOWS: usize = 32;
        const MIN_WINDOWS: usize = 4;

        let track = &self.tracks[first_expected % WINDOW_MCUS];
        let track = (track.get(first_expected / WINDOW_MCUS..)).unwrap_or_default();
        let first_row_above = self.first_row_above.unwrap_or_default();
        let first_with_row = (first_row_above.saturating_sub(first_expected)).div_ceil(WINDOW_MCUS);
        let count = (windows.len().min(track.len())).min(first_with_row + MAX_WINDOWS);
        let first_known = if self.has_thumbnail {
            0
        } else {
            first_with_row
        };
        if count < first_known + MIN_WINDOWS {
            return 0.0;
        }
        self.gain_along(&track[..count], &windows[..count], first_with_row)
    }

    fn gain_along(
        &self,
        track: &[LaneTarget],
        windows: &[PackedWindow],
        first_with_row: usize,
    ) -> f32 {
        const GLANCE_WINDOWS: usize = 8;
        const HOPELESS_GAIN: f32 = -4.0;
        const MAX_DISTANCE: f32 = 4.0;

        let (scale, reference) = (&self.expected.scale, reference_of(&windows[0]));
        let mut trend = scale.unpack(&windows[0], &reference);
        let mut shift: Lanes = std::array::from_fn(|lane| trend[lane] - track[0].levels[lane]);
        let mut gains = [0.0; LANES];
        for (index, (window, target)) in windows.iter().zip(track).enumerate().skip(1) {
            let shown = scale.unpack(window, &reference);
            if index == first_with_row {
                for lane in TOP_ROW_LANE..LANES {
                    trend[lane] = shown[lane];
                    shift[lane] = shown[lane] - target.levels[lane];
                }
            }
            for lane in 0..LANES {
                let from_trend = shown[lane] - trend[lane];
                let from_target = shown[lane] - target.levels[lane] - shift[lane];
                let distance = |error: f32| {
                    let distance = error.abs() * target.sharpness[lane];
                    if distance < MAX_DISTANCE {
                        distance
                    } else {
                        MAX_DISTANCE
                    }
                };
                gains[lane] += distance(from_trend) - distance(from_target);
                trend[lane] += 0.5 * from_trend;
                shift[lane] += 0.33 * from_target;
            }
            if index == GLANCE_WINDOWS && self.combine(&gains) < HOPELESS_GAIN {
                break;
            }
        }
        self.combine(&gains)
    }

    /// What the thumbnail and the row above tell together. The one that tells more is right as
    /// often as both are.
    fn combine(&self, gains: &Lanes) -> f32 {
        const SHARE_OF_BOTH: f32 = 0.7;

        let (by_thumbnail, by_row_above) = gains.split_at(TOP_ROW_LANE);
        let [by_thumbnail, by_row_above] =
            [by_thumbnail, by_row_above].map(|gains| gains.iter().sum::<f32>());
        match (self.has_thumbnail, self.first_row_above.is_some()) {
            (true, true) => {
                let by_both = SHARE_OF_BOTH * (by_thumbnail + by_row_above);
                by_thumbnail.max(by_row_above).max(by_both)
            }
            (_, false) => by_thumbnail,
            (false, true) => by_row_above,
        }
    }
}

/// A place on the medium after the first look.
#[derive(Clone, Copy, Debug)]
struct PlaceEstimate<'a> {
    /// Those of its run, from the first that counts.
    windows: &'a [PackedWindow],
    offset: u64,
    /// Which one it is of all places on the medium.
    order: usize,
    /// Where in [`ExpectedMcus::windows`] the first of its windows lies.
    first_expected: usize,
    gain: f32,
    /// How many MCUs more or less its run may leave, when they are those that are missing.
    count_tolerance: Option<f32>,
}

impl PlaceEstimate<'_> {
    /// All that the index tells of it.
    fn evidence(&self, expected: &ExpectedMcus) -> f32 {
        /// By how many windows its MCUs were miscounted.
        const SHIFT_PENALTIES: [f32; 3] = [0.0, 3.0, 4.5];

        let best = ([0].into_iter().chain(MCU_SHIFTS))
            .map(|shift| {
                let first_expected = self.first_expected.saturating_add_signed(shift);
                let penalty = SHIFT_PENALTIES[shift.unsigned_abs() / WINDOW_MCUS];
                self.highest_evidence(first_expected, expected) - penalty
            })
            .fold(0.0, f32::max);
        // Few ends have the right number of MCUs by chance.
        let by_count =
            (self.count_tolerance).map(|tolerance| (expected.mcu_count / (2.0 * tolerance)).ln());
        best + by_count.unwrap_or(0.0)
    }

    /// Up to where it falls too far.
    fn highest_evidence(&self, first_expected: usize, expected: &ExpectedMcus) -> f32 {
        const MAX_DROP: f32 = 8.0;

        let mut evidence = Evidence::new(false, expected.row_step);
        let (mut sum, mut highest) = (0.0_f32, 0.0_f32);
        for index in 0..self.windows.len() {
            let at = first_expected + index * WINDOW_MCUS;
            if at >= expected.judged_mcus {
                break;
            }
            let ExpectedWindow {
                thumbnail,
                row_above,
            } = expected.windows[at];
            let own_row_above = if row_above.is_none() {
                self.own_row_above(index, at, expected)
            } else {
                None
            };
            let expectation = Expectation {
                thumbnail,
                row_above,
                shape_log_ratio: None,
                own_row_above,
            };
            sum += evidence.add(self.window(index, &expected.scale), &expectation);
            highest = highest.max(sum);
            if highest - sum > MAX_DROP {
                break;
            }
        }
        highest
    }

    /// Between the two windows a row above the window `index`, which is the one expected `at`.
    fn own_row_above(
        &self,
        index: usize,
        at: usize,
        expected: &ExpectedMcus,
    ) -> Option<OwnRowAbove> {
        let windows_per_row = to_f32(expected.mcus_per_row) / to_f32(WINDOW_MCUS);
        let above = to_f32(index) - windows_per_row;
        if above <= 0.0 || windows_per_row < 1.0 {
            return None;
        }
        let (first, share) = (floor_to_usize(above), above.fract());
        let [left, right] =
            [first, first + 1].map(|index| self.window(index, &expected.scale).level);
        let thumbnail = (at.checked_sub(expected.mcus_per_row))
            .and_then(|above| expected.windows[above].thumbnail);
        Some(OwnRowAbove {
            level: std::array::from_fn(|component| {
                left[component] * (1.0 - share) + right[component] * share
            }),
            thumbnail: thumbnail.map_or([0.0; LEVEL_COMPONENTS], |shown| shown.level),
        })
    }

    fn window(&self, index: usize, scale: &LaneScale) -> Window {
        let lanes = scale.unpack(&self.windows[index], &reference_of(&self.windows[0]));
        let [
            brightness,
            blue,
            red,
            _,
            left,
            right,
            top_row_blue,
            top_row_red,
        ] = lanes.map(|level| level + MID_LEVEL);
        Window {
            level: [brightness, blue, red],
            top_row: RowLevel {
                brightness: [left, right],
                color: [top_row_blue, top_row_red],
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::ops::ControlFlow;

    use super::{BLOCK_BYTES, DecodableRuns, MISCOUNTED_MCUS, to_f32, to_usize};
    use crate::carve::Scratch;
    use crate::carve::entropy::{JpegHeader, ScanSource};
    use crate::finding::ByteOffset;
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
                let mut runs = DecodableRuns::default();
                let source = ScanSource {
                    src,
                    header: &header,
                    limit: end,
                    scratch,
                };
                runs.read(source, at..end).expect("memory");
                let batch = runs.batches.first().expect("a run");
                let last = batch.runs.last().expect("a run");
                assert!(last.ends_image, "{seed:x}, {at}");
                let left = to_f32(to_usize(last.mcus)) - batch.mcus_up_to(last, at);
                let behind = ends.len() - ends.partition_point(|end| *end <= at);
                // A decoder that is out of step for long miscounts some more.
                let most = to_f32(2 * MISCOUNTED_MCUS);
                let off = (left - to_f32(behind)).abs();
                assert!(off < most, "{seed:x}, {at}: {left} of {behind}");
            }
        }
    }
}
