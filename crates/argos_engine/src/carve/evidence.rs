//! How much better a photograph foretells some data than the data does itself.
//!
//! The photographs of a camera share their Huffman tables, so the data of one
//! decodes as that of another. What tells them apart is the picture. Two things
//! foretell it behind the part that is known: the thumbnail that the camera put
//! in the header ([`ThumbnailOverlay`]), and the row above.
//!
//! Neither is exact, and a wall goes on like a wall wherever it comes from. So
//! what counts is not how close the data comes to them. It is how much more
//! likely they make it than the windows before it do, in the same data. The
//! logarithm of that, summed up window by window, is the evidence. It rises in
//! data of the photograph and falls in any other.
//!
//! Everything is measured in levels: how bright something is and of what colour
//! ([`Level`]). A window is [`WINDOW_MCUS`] units in a row. The thumbnail
//! foretells the level of a whole window. The row above foretells its first line
//! of pixels, from its own last one, which it touches: the level of that along
//! the window, and how that changes from unit to unit.
//!
//! The numbers below were chosen on 210 photographs, most of them of a camera of
//! their own, cut at random into pieces that were then mixed with each other.

use super::entropy::{EdgeRows, JpegHeader, LEVEL_COMPONENTS, Level, MID_LEVEL, RowLevel};
use super::{floor_to_usize, median, raster, to_f32, to_usize};

/// Units whose levels are taken together. One alone shows its own texture more
/// than the picture.
pub const WINDOW_MCUS: usize = 8;

/// The least that any prediction is taken to be off by. What an encoder rounds
/// away is about as much.
const MIN_DEVIATION: Level = [0.7, 0.4, 0.4];

/// How far levels lie apart as a rule, as long as nothing is known: from one
/// window to the next, from the mean of all windows, and from one row to the
/// next.
const INITIAL_STEP: Level = [6.0, 2.0, 2.0];
const INITIAL_SPREAD: Level = [25.0, 6.0, 6.0];
const INITIAL_ROW_STEP: Level = [6.0, 2.0, 2.0];

/// How far a smooth picture moves away from the level it began with.
const RESTING_DEVIATION: Level = [2.0, 0.8, 0.8];

/// The brightness of what a camera can no longer tell from black, and of what it
/// can no longer tell from white. Neither has a colour, and any photograph has
/// some of them.
const BLACK: f32 = 0.0;
const WHITE: f32 = 255.0;

/// How far the first level of anything lies from the middle one, as a rule.
const FIRST_LEVEL_SPREAD: Level = [45.0, 9.0, 9.0];

/// How likely a window of the photograph is to show what nothing foretold, such
/// as a thing too small for the thumbnail.
const UNPREDICTED_PROBABILITY: f32 = 0.03;

/// How many times its tolerance a thumbnail may be off from a level at rest and
/// still show it.
///
/// Sixty photographs with bars or frames were cut at 946 places, with data of
/// another behind the cut. The evidence fell in front of it in 41 of 100 with three
/// times, in 33 with four, 16 with five, 7 with six and 6 with eight. With each it did
/// not fall at all in one of 100.
const RESTING_TOLERANCE_FACTOR: f32 = 6.0;

/// Share of what the thumbnail is off by in one window that is still there in
/// the next, and how far the rest of it goes, in parts of the tolerance.
const PERSISTING_ERROR_SHARE: f32 = 0.8;
const NEW_ERROR_SHARE: f32 = 0.6;

/// Share of the weight that the ways to foretell a window divide among them
/// anew each time, so that none is ruled out for good.
const FIXED_SHARE: f32 = 0.1;

/// The smallest likelihood that is told from none.
const MIN_LIKELIHOOD: f32 = 1e-30;

/// How much more likely the level of a window is ever taken to be by one thing
/// than by another, and as a logarithm the shape of its first line. Both together
/// stay within what a number holds.
const MAX_LEVEL_RATIO: f32 = 1e12;
const MAX_SHAPE_LOG_RATIO: f32 = 40.0;

/// How far the evidence may fall below the highest it was before the data is
/// taken to be something else's from there on.
pub(super) const MAX_EVIDENCE_DROP: f32 = 14.0;

/// Units a sketch is fitted to at the least, and after how many it is fitted
/// anew.
const REFIT_INTERVAL_MCUS: usize = 64 * WINDOW_MCUS;

/// What is kept of an MCU that was decoded.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct McuSample {
    pub(super) level: Level,
    pub(super) edge_rows: EdgeRows,
}

/// The level of a window on the whole, and of its first row of pixels.
#[derive(Clone, Copy, Debug)]
pub(super) struct Window {
    pub(super) level: Level,
    pub(super) top_row: RowLevel,
}

impl Window {
    fn at(samples: &[McuSample], at: usize) -> Self {
        Self {
            level: window_level(samples, at),
            top_row: mean_row(samples, at, |rows| rows.top),
        }
    }
}

pub(super) fn bottom_row_at(samples: &[McuSample], at: usize) -> RowLevel {
    mean_row(samples, at, |rows| rows.bottom)
}

/// The row across a window that is made of the one that `row_of` takes of each MCU.
fn mean_row(samples: &[McuSample], at: usize, row_of: impl Fn(&EdgeRows) -> RowLevel) -> RowLevel {
    let (left, right) = samples[at..at + WINDOW_MCUS].split_at(WINDOW_MCUS / 2);
    let [left, right] = [left, right]
        .map(|half| mean_of_levels((half.iter()).map(|sample| row_of(&sample.edge_rows).level())));
    RowLevel {
        brightness: [left[0], right[0]],
        color: [left[1].midpoint(right[1]), left[2].midpoint(right[2])],
    }
}

/// Which rows above a window speak for the photograph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RowsAbove {
    /// All of them. It asks whether the data goes on as one picture.
    All,
    /// Those that lie in front of the data. It asks whether that is the photograph's.
    BeforeData,
}

/// What foretells the MCUs of a photograph: its thumbnail and the rows above.
#[derive(Clone, Copy, Debug)]
pub(super) struct Predictor<'a> {
    overlay: Option<(&'a ThumbnailOverlay, ToneFit)>,
    mcus_per_row: usize,
    row_step: Level,
    seam: SeamModel,
}

impl<'a> Predictor<'a> {
    /// For a photograph of which `samples` are known, up to the MCU `until`.
    pub(super) fn new(
        header: &JpegHeader,
        overlay: Option<&'a ThumbnailOverlay>,
        samples: &[McuSample],
        until: usize,
    ) -> Self {
        let mcus_per_row = to_usize(header.mcus_per_row());
        let known = &samples[..until.min(samples.len())];
        let refit_until = until.max(REFIT_INTERVAL_MCUS);
        Self {
            overlay: overlay.map(|overlay| (overlay, overlay.fit_tones(samples, refit_until))),
            mcus_per_row,
            row_step: usual_row_step(known, mcus_per_row),
            seam: SeamModel::learn_from(known, mcus_per_row),
        }
    }

    fn without_samples(header: &JpegHeader, overlay: Option<&'a ThumbnailOverlay>) -> Self {
        Self::new(header, overlay, &[], 0)
    }

    pub(super) fn row_step(&self) -> Level {
        self.row_step
    }

    /// For the window from the MCU `at` on, in the tones of the photograph.
    pub(super) fn thumbnail_at(&self, at: usize) -> Option<Prediction> {
        let (overlay, fit) = self.overlay.as_ref()?;
        let end = (at + WINDOW_MCUS).min(overlay.levels.len());
        let shown = mean_level(overlay.levels.get(at..end)?)?;
        let roughness = mean_level(overlay.roughness.get(at..end)?)?;
        Some(Prediction {
            level: std::array::from_fn(|component| {
                shown[component] * fit[component].slope + fit[component].bias
            }),
            tolerance: std::array::from_fn(|component| {
                0.5 * roughness[component] * fit[component].slope + fit[component].deviation
            }),
        })
    }

    fn thumbnail_level_at(&self, at: usize) -> Level {
        (self.thumbnail_at(at)).map_or([0.0; LEVEL_COMPONENTS], |shown| shown.level)
    }

    /// The evidence that the samples from `from` on stand where they belong, summed up window by
    /// window.
    pub(super) fn evidence_curve(
        &self,
        samples: &[McuSample],
        from: usize,
        rows: RowsAbove,
    ) -> Vec<f32> {
        self.evidence_sums(samples, from, rows, false)
            .map(|(sum, _)| sum)
            .collect()
    }

    /// The same with the tones fitted anew to what was passed so far, and the MCU up to which
    /// each sum goes.
    pub(super) fn walk_evidence(
        self,
        samples: &[McuSample],
        from: usize,
        rows: RowsAbove,
    ) -> impl Iterator<Item = (f32, usize)> {
        self.evidence_sums(samples, from, rows, true)
    }

    fn evidence_sums(
        mut self,
        samples: &[McuSample],
        from: usize,
        rows: RowsAbove,
        refits_tones: bool,
    ) -> impl Iterator<Item = (f32, usize)> {
        let mut evidence = self.evidence_from(samples, from);
        let mut sum = 0.0;
        window_starts(samples, from).map(move |at| {
            if refits_tones
                && (at - from).is_multiple_of(REFIT_INTERVAL_MCUS)
                && let Some((overlay, fit)) = &mut self.overlay
            {
                *fit = overlay.fit_tones(samples, at.max(REFIT_INTERVAL_MCUS));
            }
            let mut expected = self.expectation_at(samples, at, from, rows);
            if expected.row_above.is_some() {
                let seam = &mut evidence.seam;
                expected.shape_log_ratio =
                    Some(seam.window_log_ratio(samples, at, self.mcus_per_row));
            }
            sum += evidence.add(Window::at(samples, at), &expected);
            (sum, at + WINDOW_MCUS)
        })
    }

    fn evidence_from(&self, samples: &[McuSample], from: usize) -> Evidence {
        let mut evidence = Evidence {
            seam: self.seam,
            ..Evidence::new(true, self.row_step)
        };
        if let Some(last) = from.checked_sub(1).and_then(|last| samples.get(last)) {
            let trend = |level: Level| LevelTrend::continuing_from(level, self.row_step);
            evidence.levels = trend(last.level);
            evidence.top_rows = trend(last.edge_rows.top.level());
        }
        evidence
    }

    fn expectation_at(
        &self,
        samples: &[McuSample],
        at: usize,
        from: usize,
        rows: RowsAbove,
    ) -> Expectation {
        let mut expected = Expectation {
            thumbnail: self.thumbnail_at(at),
            ..Expectation::default()
        };
        if let Some(above) = at.checked_sub(self.mcus_per_row) {
            let row = bottom_row_at(samples, above);
            if rows == RowsAbove::All || above + WINDOW_MCUS <= from {
                expected.row_above = Some(row);
            } else if above >= from {
                expected.own_row_above = Some(OwnRowAbove {
                    level: row.level(),
                    thumbnail: self.thumbnail_level_at(above),
                });
            }
        }
        expected
    }

    pub(super) fn prediction_map(&self) -> Option<PredictionMap> {
        let (overlay, _) = self.overlay.as_ref()?;
        let predictions = (0..overlay.levels.len()).map(|at| self.thumbnail_at(at));
        predictions.collect::<Option<_>>().map(PredictionMap)
    }

    /// How far back `samples` show the photograph when they are its last MCUs, the first of them
    /// the MCU `first`.
    ///
    /// Data that was entered anywhere is off by the same level throughout: the median of what the
    /// thumbnail shows less what is there, over the windows that are the photograph's. How many
    /// these are is not known before, so it is asked with the last few, and with twice as many
    /// each time.
    pub(super) fn match_from_end(
        &self,
        samples: &[McuSample],
        first: usize,
    ) -> Option<ThumbnailMatch> {
        const FIRST_WINDOWS: usize = 16;

        let differences: Vec<Level> = window_starts_from_end(samples)
            .map(|at| {
                let shown = self.thumbnail_at(first + at)?;
                Some(difference(shown.level, window_level(samples, at)))
            })
            .collect::<Option<_>>()?;
        if differences.is_empty() {
            return None;
        }
        let match_by = |windows: usize| {
            let shift = median_level(&differences[..windows].iter().copied());
            self.extend_backwards(samples, first, shift)
        };
        let twice = |windows: &usize| (*windows < differences.len()).then(|| windows * 2);
        let best = std::iter::successors(Some(FIRST_WINDOWS), twice)
            .map(|windows| match_by(windows.min(differences.len())))
            .max_by(|a, b| a.highest().total_cmp(&b.highest()))?;
        let own_windows = best.mcus / WINDOW_MCUS;
        Some(if own_windows > 0 {
            match_by(own_windows)
        } else {
            best
        })
    }

    /// The evidence from the last of `samples` back, whose levels are off by `shift`. What
    /// foretells a window from this side is the row below.
    fn extend_backwards(
        &self,
        samples: &[McuSample],
        first: usize,
        shift: Level,
    ) -> ThumbnailMatch {
        /// What a window may tell against the photograph and be part of it: where a picture is
        /// plain it foretells itself better than a thumbnail does.
        const PLAIN_ALLOWANCE: f32 = 0.4;
        /// The same when it is asked whether any window is the photograph's. There is none of it
        /// where the thumbnail shows black or white, which any picture has.
        const DETECTION_ALLOWANCE: f32 = 0.15;
        const EXTREME_MARGIN: f32 = 8.0;
        /// In data of anything a few of the last windows are right by chance.
        const CHANCE_ALLOWANCE: f32 = 3.0;

        let mut evidence = Evidence::new(true, self.row_step);
        let (mut sum, mut highest) = (0.0_f32, 0.0_f32);
        let (mut detection, mut highest_detection) = (0.0_f32, 0.0_f32);
        let mut curve = Vec::with_capacity(samples.len() / WINDOW_MCUS);
        for at in window_starts_from_end(samples) {
            let window = Window {
                level: raised(window_level(samples, at), shift),
                top_row: raised_row(&bottom_row_at(samples, at), shift),
            };
            let expected = Expectation {
                thumbnail: self.thumbnail_at(first + at),
                own_row_above: self.row_below(samples, at, first, shift),
                ..Expectation::default()
            };
            let is_at_rest = evidence.levels.rests_at(window.level);
            let is_extreme = expected.thumbnail.is_some_and(|shown| {
                !(BLACK + EXTREME_MARGIN..=WHITE - EXTREME_MARGIN).contains(&shown.level[0])
            });
            let plain_allowance = if is_at_rest { 0.0 } else { PLAIN_ALLOWANCE };
            let detection_allowance = if is_at_rest || is_extreme {
                0.0
            } else {
                DETECTION_ALLOWANCE
            };
            let log_ratio = evidence.add(window, &expected);
            detection += log_ratio + detection_allowance;
            highest_detection = highest_detection.max(detection);
            sum += log_ratio + plain_allowance;
            highest = highest.max(sum);
            curve.push(sum);
        }
        let last = (curve.iter()).position(|sum| *sum >= highest - CHANCE_ALLOWANCE);
        ThumbnailMatch {
            level_shift: shift,
            evidence: highest_detection,
            mcus: last.map_or(0, |last| (last + 1) * WINDOW_MCUS),
            curve,
        }
    }

    fn row_below(
        &self,
        samples: &[McuSample],
        at: usize,
        first: usize,
        shift: Level,
    ) -> Option<OwnRowAbove> {
        let below = at + self.mcus_per_row;
        (below + WINDOW_MCUS <= samples.len()).then(|| OwnRowAbove {
            level: raised(mean_row(samples, below, |rows| rows.top).level(), shift),
            thumbnail: self.thumbnail_level_at(first + below),
        })
    }
}

/// How far back some data shows a photograph that ends with it.
#[derive(Clone, Debug)]
pub(super) struct ThumbnailMatch {
    /// By how much its levels have to be raised to be those of the photograph.
    pub(super) level_shift: Level,
    /// How much its last MCUs tell the photograph.
    pub(super) evidence: f32,
    /// How many of its last MCUs are the photograph's.
    pub(super) mcus: usize,
    /// What speaks for its last window, for the last two, and so on.
    curve: Vec<f32>,
}

impl ThumbnailMatch {
    pub(super) fn evidence_of_last(&self, mcus: usize) -> f32 {
        let windows = (mcus / WINDOW_MCUS).min(self.curve.len());
        windows.checked_sub(1).map_or(0.0, |last| self.curve[last])
    }

    fn highest(&self) -> f32 {
        self.curve.iter().copied().fold(0.0, f32::max)
    }
}

/// What a thumbnail shows for the window from each MCU of a photograph on.
pub(super) struct PredictionMap(Vec<Prediction>);

impl PredictionMap {
    /// Of a thumbnail that shows everything so many `mcus` further to the left.
    pub(super) fn shifted_left(&self, mcus: isize) -> Self {
        let last = self.0.len().saturating_sub(1);
        let shifted = |at: usize| self.0[at.saturating_add_signed(mcus).min(last)];
        Self((0..self.0.len()).map(shifted).collect())
    }

    /// How well it shows windows of these `levels`, and by how much they have to be raised for
    /// that. The first of them begins with the MCU `first`, and each lies so many MCUs `apart`
    /// from the next.
    ///
    /// Of the rows it says nothing, which go on from each other wherever the data belongs. So two
    /// places of the same data can be held against each other by it, and data of two pictures
    /// cannot.
    pub(super) fn fit(&self, levels: &[Level], apart: usize, first: usize) -> Option<(f32, Level)> {
        let differences: Vec<(Level, Level)> = (levels.iter().enumerate())
            .map(|(window, level)| {
                let shown = self.0.get(first + window * apart)?;
                Some((difference(shown.level, *level), shown.tolerance))
            })
            .collect::<Option<_>>()?;
        if differences.is_empty() {
            return None;
        }
        let shift = median_level(&differences.iter().map(|(off, _)| *off));
        let fit = (differences.iter())
            .map(|(off, tolerance)| level_likelihood(difference(*off, shift), *tolerance))
            .map(|likelihood| likelihood.max(MIN_LIKELIHOOD).ln())
            .sum();
        Some((fit, shift))
    }
}

/// What the thumbnail shows for a window, and how far off that is taken to be.
#[derive(Clone, Copy, Debug)]
pub(super) struct Prediction {
    pub(super) level: Level,
    pub(super) tolerance: Level,
}

/// The last row of the window above in the same data, and what the thumbnail shows for that
/// window. Rows go on from each other wherever the data comes from.
#[derive(Clone, Copy, Debug)]
pub(super) struct OwnRowAbove {
    pub(super) level: Level,
    pub(super) thumbnail: Level,
}

/// What is known of a window apart from the windows before it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Expectation {
    pub(super) thumbnail: Option<Prediction>,
    /// The last row of the window above, when that is known to be the photograph's.
    pub(super) row_above: Option<RowLevel>,
    /// How much more likely that row makes the shape of the first row of this window.
    pub(super) shape_log_ratio: Option<f32>,
    pub(super) own_row_above: Option<OwnRowAbove>,
}

/// The logarithm of how much more likely some data is as part of a photograph than as more of
/// itself, window by window.
#[derive(Clone, Debug)]
pub(super) struct Evidence {
    levels: LevelTrend,
    top_rows: LevelTrend,
    thumbnail_shift: LevelShift,
    row_above_shift: LevelShift,
    seam: SeamModel,
    /// The thumbnail and the row above.
    source_experts: ExpertMix<2>,
    last_thumbnail_error: Option<Level>,
    /// The thumbnail by itself, and as far off as in the last window or in the window above.
    thumbnail_experts: ExpertMix<3>,
}

impl Evidence {
    /// The levels are those of the photograph, or are off from them by the same throughout.
    pub(super) fn new(is_level_known: bool, row_step: Level) -> Self {
        Self {
            levels: LevelTrend::new(is_level_known, row_step),
            top_rows: LevelTrend::new(is_level_known, row_step),
            thumbnail_shift: LevelShift::default(),
            row_above_shift: LevelShift::default(),
            seam: SeamModel::default(),
            source_experts: ExpertMix([0.5, 0.5]),
            last_thumbnail_error: None,
            thumbnail_experts: ExpertMix([0.5, 0.25, 0.25]),
        }
    }

    pub(super) fn add(&mut self, window: Window, expected: &Expectation) -> f32 {
        let thumbnail = expected.thumbnail.map(|shown| self.widen_tolerance(shown));
        let level = ObservedLevel {
            level: window.level,
            own_row_above: expected.own_row_above,
            thumbnail_step: thumbnail.map(|shown| step_deviation(shown.tolerance)),
        };
        let level_likelihood = self.levels.likelihood(&level);
        let top_row = ObservedLevel::alone(window.top_row.level());
        let row_likelihood = self.top_rows.likelihood(&top_row);

        let by_thumbnail =
            thumbnail.map(|shown| self.ratio_by_thumbnail(&level, shown, level_likelihood));
        let by_row_above = self.ratio_by_row_above(&window, expected, row_likelihood);
        let log_ratio = if by_thumbnail.is_some() || by_row_above.is_some() {
            let ratio = (self.source_experts).mix_and_learn([by_thumbnail, by_row_above]);
            ((1.0 - UNPREDICTED_PROBABILITY) * ratio + UNPREDICTED_PROBABILITY).ln()
        } else {
            0.0
        };
        self.learn(&window, expected);
        log_ratio
    }

    /// How far off the thumbnail is on the whole is less sure after few windows.
    fn widen_tolerance(&self, shown: Prediction) -> Prediction {
        if self.levels.is_level_known {
            return shown;
        }
        let factor = 1.0 + 0.5 / to_f32(self.thumbnail_shift.windows + 1);
        Prediction {
            tolerance: shown.tolerance.map(|tolerance| tolerance * factor),
            ..shown
        }
    }

    /// `own` is how likely the data itself makes the level.
    fn ratio_by_thumbnail(
        &mut self,
        observed: &ObservedLevel,
        shown: Prediction,
        own: Option<f32>,
    ) -> f32 {
        if own.is_none() && !self.levels.is_level_known {
            return 1.0;
        }
        let own = own.unwrap_or_else(|| first_level_likelihood(observed.level));
        let error = (self.thumbnail_shift).error(observed.level, shown.level);
        let gain = self.levels.precision_gain(observed, own, shown.tolerance);
        let step = step_deviation(shown.tolerance);
        let step_gain = self.levels.precision_gain(observed, own, step);
        let after = |last_error: Level| {
            let persisting = last_error.map(|error| error * PERSISTING_ERROR_SHARE);
            level_likelihood(difference(error, persisting), step) * step_gain
        };
        let error_above = (observed.own_row_above)
            .map(|above| self.thumbnail_shift.error(above.level, above.thumbnail));
        let likelihood = self.thumbnail_experts.mix_and_learn([
            Some(level_likelihood(error, shown.tolerance) * gain),
            self.last_thumbnail_error.map(after),
            error_above.map(after),
        ]);
        // Data at rest foretells itself without any error, and a thumbnail has those of its own
        // coding. They are nothing against the photograph.
        let tolerance = (shown.tolerance).map(|tolerance| RESTING_TOLERANCE_FACTOR * tolerance);
        let is_shown_at_rest = is_within(error, tolerance) && self.levels.rests_at(observed.level);
        (likelihood / own).max(if is_shown_at_rest { 1.0 } else { 0.0 })
    }

    /// `None` as long as nobody can tell how much brighter the data is than the photograph.
    fn ratio_by_row_above(
        &mut self,
        window: &Window,
        expected: &Expectation,
        own: Option<f32>,
    ) -> Option<f32> {
        let above = expected.row_above?;
        if self.row_above_shift.windows == 0 && !self.levels.is_level_known {
            return None;
        }
        let shift = self.row_above_shift;
        let shape_log_ratio = (expected.shape_log_ratio)
            .unwrap_or_else(|| (self.seam).halves_log_ratio(window, &above, shift.shift[0]));
        let top_row = ObservedLevel::alone(window.top_row.level());
        let own = own.unwrap_or_else(|| first_level_likelihood(top_row.level));
        let row_step = self.top_rows.row_step;
        let likelihood = level_likelihood(shift.error(top_row.level, above.level()), row_step);
        let gain = self.top_rows.precision_gain(&top_row, own, row_step);
        Some((likelihood * gain / own).min(MAX_LEVEL_RATIO) * shape_log_ratio.exp())
    }

    fn learn(&mut self, window: &Window, expected: &Expectation) {
        let (level, top_row) = (window.level, window.top_row.level());
        let thumbnail = expected.thumbnail.map(|shown| shown.level);
        let row_above = expected.row_above.map(|above| above.level());
        self.last_thumbnail_error = thumbnail.map(|shown| self.thumbnail_shift.error(level, shown));
        let row_error = row_above.map(|above| self.row_above_shift.error(top_row, above));
        if !self.levels.is_level_known {
            if let Some(shown) = thumbnail {
                self.thumbnail_shift.learn(level, shown);
            }
            if let Some(above) = row_above {
                self.row_above_shift.learn(top_row, above);
            }
        }
        self.top_rows.learn(top_row, row_error);
        let own_row_error = (expected.own_row_above).map(|above| difference(level, above.level));
        self.levels.learn(level, own_row_error);
    }
}

/// How far the error of a thumbnail goes from one window to the next.
fn step_deviation(tolerance: Level) -> Level {
    std::array::from_fn(|component| {
        (tolerance[component] * NEW_ERROR_SHARE).max(MIN_DEVIATION[component])
    })
}

/// A level, and what foretells it besides the windows before it.
#[derive(Clone, Copy)]
struct ObservedLevel {
    level: Level,
    own_row_above: Option<OwnRowAbove>,
    /// How far off the thumbnail is from one window to the next.
    thumbnail_step: Option<Level>,
}

impl ObservedLevel {
    fn alone(level: Level) -> Self {
        Self {
            level,
            own_row_above: None,
            thumbnail_step: None,
        }
    }
}

/// What the windows of some data tell of the next one.
#[derive(Clone, Copy, Debug)]
struct LevelTrend {
    /// Whether the levels are known, and not only how they change.
    is_level_known: bool,
    windows: usize,
    last: Level,
    step: Level,
    mean: Level,
    spread: Level,
    row_step: Level,
    /// The level that a smooth picture comes back to.
    resting_level: Level,
    resting_deviation: Level,
    is_resting: bool,
    experts: ExpertMix<7>,
}

impl LevelTrend {
    fn new(is_level_known: bool, row_step: Level) -> Self {
        Self {
            is_level_known,
            windows: 0,
            last: [0.0; LEVEL_COMPONENTS],
            step: INITIAL_STEP,
            mean: [0.0; LEVEL_COMPONENTS],
            spread: INITIAL_SPREAD,
            row_step,
            resting_level: [0.0; LEVEL_COMPONENTS],
            resting_deviation: RESTING_DEVIATION,
            is_resting: false,
            experts: ExpertMix([0.3, 0.2, 0.15, 0.15, 0.05, 0.1, 0.05]),
        }
    }

    fn continuing_from(level: Level, row_step: Level) -> Self {
        Self {
            windows: 1,
            last: level,
            mean: level,
            resting_level: level,
            ..Self::new(true, row_step)
        }
    }

    /// `None` before the first window.
    fn likelihood(&mut self, observed: &ObservedLevel) -> Option<f32> {
        if self.windows == 0 {
            return None;
        }
        let likelihoods = self.likelihoods(observed, |deviation| deviation);
        Some(self.experts.mix_and_learn(likelihoods).max(MIN_LIKELIHOOD))
    }

    /// By the last window, the row above, the mean, the resting level and black or white, and by
    /// the first two again as finely as the thumbnail shows the change from them.
    fn likelihoods(
        &self,
        observed: &ObservedLevel,
        widen: impl Fn(Level) -> Level,
    ) -> [Option<f32>; 7] {
        let level = observed.level;
        let row_above = observed.own_row_above.map(|above| above.level);
        let by = |predicted: Level, deviation: Level| {
            level_likelihood(difference(level, predicted), widen(deviation))
        };
        [
            Some(by(self.last, self.step)),
            row_above.map(|above| by(above, self.row_step)),
            Some(by(self.mean, self.spread)),
            Some(by(self.resting_level, self.resting_deviation)),
            (self.is_level_known).then(|| by(nearest_extreme(level), MIN_DEVIATION)),
            observed.thumbnail_step.map(|step| by(self.last, step)),
            (row_above.zip(observed.thumbnail_step)).map(|(above, step)| by(above, step)),
        ]
    }

    /// How much more likely than for a prediction no sharper than `tolerance`, and at least 1:
    /// what the data foretells more finely than something else can is nothing against that.
    fn precision_gain(&self, observed: &ObservedLevel, likelihood: f32, tolerance: Level) -> f32 {
        if self.windows == 0 {
            return 1.0;
        }
        let blurred = self.experts.mix(self.likelihoods(observed, |deviation| {
            std::array::from_fn(|component| deviation[component].max(tolerance[component]))
        }));
        (likelihood / blurred.max(MIN_LIKELIHOOD)).max(1.0)
    }

    fn rests_at(&self, level: Level) -> bool {
        self.is_resting && is_same_level(level, self.last)
    }

    fn learn(&mut self, level: Level, row_error: Option<Level>) {
        if let Some(error) = row_error {
            update_deviation(&mut self.row_step, error, 0.15, 30.0);
        }
        if self.windows == 0 {
            (self.mean, self.resting_level) = (level, level);
        } else {
            let step = difference(level, self.last);
            update_deviation(&mut self.step, step, 0.3, 40.0);
            update_deviation(&mut self.spread, difference(level, self.mean), 0.15, 60.0);
            let is_calm =
                (step.iter().zip(RESTING_DEVIATION)).all(|(step, limit)| step.abs() < limit);
            if is_calm {
                let error = difference(level, self.resting_level);
                update_deviation(&mut self.resting_deviation, error, 0.15, 4.0);
                move_level_towards(&mut self.resting_level, level, 0.5);
            }
            let rate = (1.0 / to_f32(self.windows + 1)).max(0.06);
            move_level_towards(&mut self.mean, level, rate);
        }
        self.is_resting = self.windows > 0 && is_same_level(level, self.last);
        self.last = level;
        self.windows += 1;
    }
}

/// Both are rounded, which comes to about √2 times the rounding of one.
fn is_same_level(one: Level, other: Level) -> bool {
    let rounding = MIN_DEVIATION.map(|deviation| 1.5 * deviation);
    is_within(difference(one, other), rounding)
}

fn is_within(error: Level, limit: Level) -> bool {
    (error.iter().zip(limit)).all(|(error, limit)| error.abs() <= limit)
}

/// Black or white, neither of which has a colour.
fn nearest_extreme(level: Level) -> Level {
    let brightness = if level[0] < MID_LEVEL { BLACK } else { WHITE };
    [brightness, MID_LEVEL, MID_LEVEL]
}

/// How much brighter than its MCU each half of a first row is, foretold by the half beside it and
/// by the last row above. Both predictions are regressions through what was seen so far.
#[derive(Clone, Copy, Debug)]
struct SeamModel {
    above_variance: f32,
    above_beside_covariance: f32,
    beside_variance: f32,
    half_above_covariance: f32,
    half_beside_covariance: f32,
    deviation_by_beside: f32,
    deviation_by_both: f32,
    /// How much brighter the last half was.
    beside: f32,
}

impl Default for SeamModel {
    fn default() -> Self {
        Self {
            above_variance: 9.0,
            above_beside_covariance: 0.0,
            beside_variance: 9.0,
            half_above_covariance: 6.0,
            half_beside_covariance: 2.0,
            deviation_by_beside: 3.0,
            deviation_by_both: 2.0,
            beside: 0.0,
        }
    }
}

impl SeamModel {
    fn learn_from(samples: &[McuSample], mcus_per_row: usize) -> Self {
        let mut seam = Self::default();
        for at in window_starts(samples, recent_rows_start(samples, mcus_per_row)) {
            seam.window_log_ratio(samples, at, mcus_per_row);
        }
        seam
    }

    /// How much more likely the row above makes the window of `samples` that begins at `at`.
    fn window_log_ratio(&mut self, samples: &[McuSample], at: usize, mcus_per_row: usize) -> f32 {
        /// Neighbouring halves tell much the same.
        const HALF_WEIGHT: f32 = 0.3;

        let window = &samples[at..at + WINDOW_MCUS];
        let mut log_ratio = 0.0;
        for (mcu, above) in window.iter().zip(&samples[at - mcus_per_row..]) {
            let brightness = mcu.level[0];
            let halves = mcu.edge_rows.top.brightness.iter();
            for (half, above) in halves.zip(above.edge_rows.bottom.brightness) {
                log_ratio += self.add_half(half - brightness, above - brightness);
            }
        }
        (log_ratio * HALF_WEIGHT).clamp(-MAX_SHAPE_LOG_RATIO, MAX_SHAPE_LOG_RATIO)
    }

    /// The same for a window of which only the halves of the whole first row are known, in data
    /// that is brighter than the photograph by `shift`.
    fn halves_log_ratio(&mut self, window: &Window, above: &RowLevel, shift: f32) -> f32 {
        const HALF_WEIGHT: f32 = 0.5;

        let brightness = window.level[0];
        let halves = window.top_row.brightness.iter().zip(above.brightness);
        let log_ratio: f32 = halves
            .map(|(half, above)| self.add_half(half - brightness, above + shift - brightness))
            .sum();
        (log_ratio * HALF_WEIGHT).clamp(-MAX_SHAPE_LOG_RATIO, MAX_SHAPE_LOG_RATIO)
    }

    fn add_half(&mut self, half: f32, above: f32) -> f32 {
        let (error_by_beside, error_by_both) = self.prediction_errors(half, above);
        let by_beside = brightness_likelihood(error_by_beside, self.deviation_by_beside);
        let by_both = brightness_likelihood(error_by_both, self.deviation_by_both);
        self.learn(half, above, error_by_beside, error_by_both);
        (by_both / by_beside.max(MIN_LIKELIHOOD))
            .max(MIN_LIKELIHOOD)
            .ln()
    }

    fn prediction_errors(&self, half: f32, above: f32) -> (f32, f32) {
        const ROUNDING_VARIANCE: f32 = 0.5;
        /// Keeps the row above from saying much for as long as it says the same as the half beside.
        const RIDGE_SHARE: f32 = 0.1;

        let beside_variance = self.beside_variance + ROUNDING_VARIANCE;
        let above_by_beside = self.above_beside_covariance / beside_variance;
        let own_variance =
            (self.above_variance - self.above_beside_covariance * above_by_beside).max(0.0);
        let slope = (self.half_above_covariance - self.half_beside_covariance * above_by_beside)
            / (own_variance + ROUNDING_VARIANCE + RIDGE_SHARE * self.above_variance);
        let by_beside = half - self.half_beside_covariance / beside_variance * self.beside;
        let by_both = by_beside - slope * (above - above_by_beside * self.beside);
        (by_beside, by_both)
    }

    fn learn(&mut self, half: f32, above: f32, error_by_beside: f32, error_by_both: f32) {
        const COVARIANCE_RATE: f32 = 0.02;
        const DEVIATION_RATE: f32 = 0.2;
        const MAX_DIFFERENCE: f32 = 30.0;

        let beside = std::mem::replace(&mut self.beside, half);
        let [half, above, beside] =
            [half, above, beside].map(|value| value.clamp(-MAX_DIFFERENCE, MAX_DIFFERENCE));
        for (mean, product) in [
            (&mut self.above_variance, above * above),
            (&mut self.above_beside_covariance, above * beside),
            (&mut self.beside_variance, beside * beside),
            (&mut self.half_above_covariance, half * above),
            (&mut self.half_beside_covariance, half * beside),
        ] {
            move_towards(mean, product, COVARIANCE_RATE);
        }
        for (deviation, error) in [
            (&mut self.deviation_by_beside, error_by_beside),
            (&mut self.deviation_by_both, error_by_both),
        ] {
            move_towards(deviation, error.abs().min(MAX_DIFFERENCE), DEVIATION_RATE);
            *deviation = deviation.max(MIN_DEVIATION[0]);
        }
    }
}

/// How far a source lies from the data throughout, as far as that is known.
#[derive(Clone, Copy, Debug, Default)]
struct LevelShift {
    shift: Level,
    windows: usize,
}

impl LevelShift {
    fn error(&self, level: Level, predicted: Level) -> Level {
        difference(difference(level, predicted), self.shift)
    }

    fn learn(&mut self, level: Level, predicted: Level) {
        self.windows += 1;
        let rate = (1.0 / to_f32(self.windows)).max(0.05);
        move_level_towards(&mut self.shift, difference(level, predicted), rate);
    }
}

/// Several predictions of one thing, each weighed by how well it did.
#[derive(Clone, Copy, Debug)]
struct ExpertMix<const N: usize>([f32; N]);

impl<const N: usize> ExpertMix<N> {
    fn mix(&self, likelihoods: [Option<f32>; N]) -> f32 {
        let (mut sum, mut total_weight) = (0.0, 0.0);
        for (likelihood, weight) in likelihoods.into_iter().zip(self.0) {
            if let Some(likelihood) = likelihood {
                sum += likelihood * weight;
                total_weight += weight;
            }
        }
        sum / total_weight
    }

    fn mix_and_learn(&mut self, likelihoods: [Option<f32>; N]) -> f32 {
        let mixed = self.mix(likelihoods);
        if mixed > MIN_LIKELIHOOD {
            let experts = to_f32(likelihoods.iter().flatten().count());
            let share = FIXED_SHARE * self.weight_of_present(likelihoods) / experts;
            for (weight, likelihood) in self.0.iter_mut().zip(likelihoods) {
                if let Some(likelihood) = likelihood {
                    *weight = (1.0 - FIXED_SHARE) * *weight * likelihood / mixed + share;
                }
            }
        }
        mixed
    }

    fn weight_of_present(&self, likelihoods: [Option<f32>; N]) -> f32 {
        (self.0.iter().zip(likelihoods))
            .filter(|(_, likelihood)| likelihood.is_some())
            .map(|(weight, _)| weight)
            .sum()
    }
}

/// The density at its middle of Student's t distribution with two degrees of freedom. Its tails
/// are heavy, because pictures have edges.
const STUDENT_T_PEAK: f32 = 0.353_553;

fn level_likelihood(error: Level, deviation: Level) -> f32 {
    let mut spread = 1.0;
    let mut tail = 1.0;
    for (error, deviation) in error.into_iter().zip(deviation) {
        let ratio = error / deviation;
        spread *= deviation;
        tail *= 1.0 + 0.5 * ratio * ratio;
    }
    STUDENT_T_PEAK * STUDENT_T_PEAK * STUDENT_T_PEAK / (spread * tail * tail.sqrt())
}

fn brightness_likelihood(error: f32, deviation: f32) -> f32 {
    let ratio = error / deviation;
    let tail = 1.0 + 0.5 * ratio * ratio;
    STUDENT_T_PEAK / (deviation * tail * tail.sqrt())
}

fn first_level_likelihood(level: Level) -> f32 {
    let error = difference(level, [MID_LEVEL; LEVEL_COMPONENTS]);
    level_likelihood(error, FIRST_LEVEL_SPREAD)
}

fn difference(a: Level, b: Level) -> Level {
    std::array::from_fn(|component| a[component] - b[component])
}

fn move_towards(value: &mut f32, sample: f32, rate: f32) {
    *value += (sample - *value) * rate;
}

fn move_level_towards(level: &mut Level, sample: Level, rate: f32) {
    for (value, sample) in level.iter_mut().zip(sample) {
        move_towards(value, sample, rate);
    }
}

/// One edge does not make a rough picture, so an error counts as `max_error` at the most.
fn update_deviation(deviation: &mut Level, error: Level, rate: f32, max_error: f32) {
    for ((deviation, error), least) in deviation.iter_mut().zip(error).zip(MIN_DEVIATION) {
        move_towards(deviation, error.abs().min(max_error), rate);
        *deviation = deviation.max(least);
    }
}

/// The thumbnail of a photograph, as levels.
#[derive(Clone, Debug)]
pub(super) struct Thumbnail {
    width: usize,
    height: usize,
    levels: Vec<Level>,
}

impl Thumbnail {
    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        let ((width, height), samples) = raster::decode_ycbcr(bytes)?;
        let (pixels, _) = samples.as_chunks::<LEVEL_COMPONENTS>();
        Some(Self {
            width: to_usize(width),
            height: to_usize(height),
            levels: pixels.iter().map(|pixel| pixel.map(f32::from)).collect(),
        })
    }

    fn rotated(&self, quarters: usize) -> Self {
        let (width, height) = if quarters.is_multiple_of(2) {
            (self.width, self.height)
        } else {
            (self.height, self.width)
        };
        let (right, bottom) = (self.width - 1, self.height - 1);
        let levels = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| match quarters % 4 {
                0 => (x, y),
                1 => (y, bottom - x),
                2 => (right - x, bottom - y),
                _ => (right - y, x),
            })
            .map(|(x, y)| self.levels[y * self.width + x])
            .collect();
        Self {
            width,
            height,
            levels,
        }
    }

    fn interpolate(&self, x: f32, y: f32) -> Level {
        let (left, right, to_right) = neighbors(x, self.width);
        let (above, below, down) = neighbors(y, self.height);
        let pixel = |x: usize, y: usize| self.levels[y * self.width + x];
        let mix = |a: Level, b: Level, share: f32| -> Level {
            std::array::from_fn(|component| a[component] + (b[component] - a[component]) * share)
        };
        mix(
            mix(pixel(left, above), pixel(right, above), to_right),
            mix(pixel(left, below), pixel(right, below), to_right),
            down,
        )
    }
}

/// The two pixels of `size` in a row around `at`, and how far it is from the first to the second.
fn neighbors(at: f32, size: usize) -> (usize, usize, f32) {
    let last = size - 1;
    let at = at.clamp(0.0, to_f32(last));
    let first = floor_to_usize(at);
    (first, (first + 1).min(last), at - to_f32(first))
}

/// What the thumbnail of a photograph shows for each of its MCUs.
#[derive(Clone, Debug)]
pub(super) struct ThumbnailOverlay {
    levels: Vec<Level>,
    /// How far what is around lies from that. Next to an edge the thumbnail says little.
    roughness: Vec<Level>,
}

impl ThumbnailOverlay {
    /// The overlay that foretells `samples`, the first ones of the photograph, best by itself:
    /// where a picture is smooth the row above foretells so much that a wrong one does no harm.
    /// The rows say that the first `one_picture` samples are of one picture.
    pub(super) fn best_match(
        thumbnail: &Thumbnail,
        header: &JpegHeader,
        samples: &[McuSample],
        one_picture: usize,
    ) -> Option<Self> {
        const MIN_EVIDENCE: f32 = 15.0;
        const MIN_EVIDENCE_PER_WINDOW: f32 = 1.0;
        const ROTATION_PENALTY: f32 = 10.0;
        const MAX_DEVIATION: Level = [12.0, 5.0, 5.0];

        let mut best: Option<(Self, OverlayScore)> = None;
        for quarters in 0..4 {
            let penalty = if quarters > 0 { ROTATION_PENALTY } else { 0.0 };
            for overlay in Self::layouts(&thumbnail.rotated(quarters), header) {
                let score = overlay.score(header, samples, penalty);
                if (best.as_ref()).is_none_or(|(_, best)| score.evidence > best.evidence) {
                    best = Some((overlay, score));
                }
            }
        }
        let (overlay, score) = best?;
        let windows = to_f32(score.best_end.max(one_picture) / WINDOW_MCUS);
        let required = MIN_EVIDENCE.min(MIN_EVIDENCE_PER_WINDOW * windows);
        if score.evidence_before_drop <= 0.0 || score.evidence_before_drop < required {
            return None;
        }
        let is_same_picture = (overlay.fit_tones(samples, score.best_end).iter())
            .zip(MAX_DEVIATION)
            .all(|(line, limit)| line.deviation <= limit);
        is_same_picture.then_some(overlay)
    }

    fn score(&self, header: &JpegHeader, samples: &[McuSample], penalty: f32) -> OverlayScore {
        let (mut evidence, mut best_end, mut evidence_before_drop) = (0.0, 0, None);
        let predictor = Predictor::without_samples(header, Some(self));
        for (sum, end) in predictor.walk_evidence(samples, 0, RowsAbove::BeforeData) {
            if sum > evidence {
                (evidence, best_end) = (sum, end);
            }
            if evidence - sum > MAX_EVIDENCE_DROP {
                evidence_before_drop.get_or_insert(evidence);
            }
        }
        OverlayScore {
            evidence: evidence - penalty,
            best_end,
            evidence_before_drop: evidence_before_drop.unwrap_or(evidence) - penalty,
        }
    }

    /// As all picture, and with bars when the photograph has another shape.
    pub(super) fn layouts(
        thumbnail: &Thumbnail,
        header: &JpegHeader,
    ) -> impl Iterator<Item = Self> {
        [false, true]
            .into_iter()
            .filter_map(|has_bars| Self::lay_over(thumbnail, has_bars, header))
    }

    fn lay_over(thumbnail: &Thumbnail, has_bars: bool, header: &JpegHeader) -> Option<Self> {
        let (width, height) = header.dimensions();
        let (width, height) = (pixels_to_f32(width), pixels_to_f32(height));
        let (shown_width, shown_height) = (to_f32(thumbnail.width), to_f32(thumbnail.height));
        let filling = (shown_width / width, shown_height / height);
        let (scale_x, scale_y) = if has_bars {
            let least = filling.0.min(filling.1);
            (least, least)
        } else {
            filling
        };
        let columns = AxisMapping::new(width, shown_width, scale_x);
        let rows = AxisMapping::new(height, shown_height, scale_y);
        if has_bars && columns.bar < 1.0 && rows.bar < 1.0 {
            return None;
        }

        let level_at = |x, y| thumbnail.interpolate(columns.inside(x), rows.inside(y));
        let (mcu_width, mcu_height) = header.mcu_size();
        let (mcu_width, mcu_height) = (pixels_to_f32(mcu_width), pixels_to_f32(mcu_height));
        let mcus_per_row = to_usize(header.mcus_per_row());
        let (levels, roughness) = (0..to_usize(header.mcu_count()))
            .map(|mcu| {
                let x = columns.position(mcu % mcus_per_row, mcu_width);
                let y = rows.position(mcu / mcus_per_row, mcu_height);
                let level = level_at(x, y);
                let around = [
                    level_at(x - 1.0, y),
                    level_at(x + 1.0, y),
                    level_at(x, y - 1.0),
                    level_at(x, y + 1.0),
                ];
                let roughness = std::array::from_fn(|component| {
                    let errors = around.map(|near| (near[component] - level[component]).abs());
                    errors.iter().sum::<f32>() / 4.0
                });
                (level, roughness)
            })
            .unzip();
        Some(Self { levels, roughness })
    }

    /// Through the last windows before the MCU `until`, because light changes over a picture.
    fn fit_tones(&self, samples: &[McuSample], until: usize) -> ToneFit {
        const MAX_WINDOWS: usize = 256;

        let until = until.min(samples.len()).min(self.levels.len()) / WINDOW_MCUS;
        let pairs: Vec<(Level, Level)> = (until.saturating_sub(MAX_WINDOWS)..until)
            .map(|window| window * WINDOW_MCUS)
            .map(|at| {
                let shown = self.levels[at..at + WINDOW_MCUS].iter().copied();
                (mean_of_levels(shown), window_level(samples, at))
            })
            .collect();
        std::array::from_fn(|component| {
            let pairs: Vec<(f32, f32)> = (pairs.iter())
                .map(|(shown, real)| (shown[component], real[component]))
                .collect();
            ToneLine::through(&pairs, component)
        })
    }
}

struct OverlayScore {
    evidence: f32,
    /// The MCU up to which the evidence rises.
    best_end: usize,
    /// The highest evidence before it falls for the first time.
    evidence_before_drop: f32,
}

/// How one axis of a picture lies in its thumbnail, between two bars of `bar` pixels.
#[derive(Clone, Copy)]
struct AxisMapping {
    picture_size: f32,
    thumbnail_size: f32,
    scale: f32,
    bar: f32,
}

impl AxisMapping {
    fn new(picture_size: f32, thumbnail_size: f32, scale: f32) -> Self {
        Self {
            picture_size,
            thumbnail_size,
            scale,
            bar: (thumbnail_size - picture_size * scale) / 2.0,
        }
    }

    /// Where the middle of an MCU lies, or the edge of the picture when that ends before it.
    fn position(self, mcu: usize, mcu_size: f32) -> f32 {
        let middle = (to_f32(mcu) + 0.5) * mcu_size;
        middle.min(self.picture_size) * self.scale + self.bar - 0.5
    }

    /// Keeps away from the pixels next to a bar, which show some of it.
    fn inside(self, at: f32) -> f32 {
        const BAR_BLEED_PIXELS: f32 = 2.0;

        if self.bar > 1.0 {
            let first = self.bar + BAR_BLEED_PIXELS;
            let last = self.thumbnail_size - self.bar - BAR_BLEED_PIXELS - 1.0;
            // Of a picture thinner than that there is nothing inside.
            at.min(last).max(first)
        } else {
            at
        }
    }
}

/// How the tones of a thumbnail become those of the photograph, for each component. A camera may
/// draw its thumbnail in other tones than the picture.
type ToneFit = [ToneLine; LEVEL_COMPONENTS];

#[derive(Clone, Copy, Debug)]
struct ToneLine {
    slope: f32,
    bias: f32,
    deviation: f32,
}

impl ToneLine {
    /// Through `pairs` of what a thumbnail shows and what is there.
    fn through(pairs: &[(f32, f32)], component: usize) -> Self {
        const PRIOR_DEVIATION: Level = [3.0, 1.2, 1.2];
        const PRIOR_WINDOWS: f32 = 16.0;
        const REFINEMENTS: usize = 3;

        let windows = to_f32(pairs.len());
        let mut differences: Vec<f32> = pairs.iter().map(|(shown, real)| real - shown).collect();
        let mut line = Self {
            slope: 1.0,
            bias: median(&mut differences) * windows / (windows + PRIOR_WINDOWS / 4.0),
            deviation: 0.0,
        };
        for _ in 0..REFINEMENTS {
            let max_error = 3.0 * line.median_error(pairs).max(1.0);
            let Some(refined) = line.refined(pairs, max_error) else {
                break;
            };
            line = refined;
        }
        let error = line.median_error(pairs);
        let prior = PRIOR_DEVIATION[component] * PRIOR_WINDOWS;
        let deviation = (error * windows + prior) / (windows + PRIOR_WINDOWS);
        line.deviation = deviation.max(MIN_DEVIATION[component]);
        line
    }

    /// Least squares through the pairs that lie within `max_error` of this line. What fits no line,
    /// such as a lamp that the thumbnail blurs, is left out.
    fn refined(&self, pairs: &[(f32, f32)], max_error: f32) -> Option<Self> {
        const MIN_PAIRS: usize = 8;
        /// Weight of a slope of one, in squared levels: much in a sky, and nothing in a street.
        const UNIT_SLOPE_WEIGHT: f32 = 2000.0;

        let near = (pairs.iter()).filter(|(shown, real)| self.error(*shown, *real) <= max_error);
        let (mut count, mut shown_sum, mut real_sum) = (0, 0.0, 0.0);
        for (shown, real) in near.clone() {
            count += 1;
            shown_sum += shown;
            real_sum += real;
        }
        if count < MIN_PAIRS {
            return None;
        }
        let (shown_mean, real_mean) = (shown_sum / to_f32(count), real_sum / to_f32(count));
        let (mut squares, mut products) = (UNIT_SLOPE_WEIGHT, UNIT_SLOPE_WEIGHT);
        for (shown, real) in near {
            squares += (shown - shown_mean) * (shown - shown_mean);
            products += (shown - shown_mean) * (real - real_mean);
        }
        let slope = (products / squares).clamp(0.4, 2.5);
        Some(Self {
            slope,
            bias: real_mean - slope * shown_mean,
            deviation: self.deviation,
        })
    }

    fn error(&self, shown: f32, real: f32) -> f32 {
        (real - shown * self.slope - self.bias).abs()
    }

    fn median_error(&self, pairs: &[(f32, f32)]) -> f32 {
        let errors = pairs.iter().map(|(shown, real)| self.error(*shown, *real));
        median(&mut errors.collect::<Vec<f32>>())
    }
}

pub(super) fn window_levels(samples: &[McuSample]) -> Vec<Level> {
    window_starts(samples, 0)
        .map(|at| window_level(samples, at))
        .collect()
}

fn window_starts(samples: &[McuSample], from: usize) -> impl Iterator<Item = usize> + use<> {
    let end = (samples.len().checked_sub(WINDOW_MCUS)).map_or(from, |last| last + 1);
    (from..end).step_by(WINDOW_MCUS)
}

fn window_starts_from_end(samples: &[McuSample]) -> impl Iterator<Item = usize> + use<> {
    let end = samples.len();
    (1..=end / WINDOW_MCUS).map(move |windows| end - windows * WINDOW_MCUS)
}

fn window_level(samples: &[McuSample], at: usize) -> Level {
    mean_of_levels((samples[at..at + WINDOW_MCUS].iter()).map(|sample| sample.level))
}

/// The MCU from which on the last few rows of `samples` say what holds as a rule.
fn recent_rows_start(samples: &[McuSample], mcus_per_row: usize) -> usize {
    const ROWS: usize = 6;

    (samples.len().saturating_sub(ROWS * mcus_per_row)).max(mcus_per_row)
}

/// How far the first row of a window lies from the last one above it, over the last few rows.
fn usual_row_step(samples: &[McuSample], mcus_per_row: usize) -> Level {
    const MIN_WINDOWS: usize = 8;
    const MIN_ROW_STEP: Level = [1.0, 0.5, 0.5];

    let steps: Vec<Level> = window_starts(samples, recent_rows_start(samples, mcus_per_row))
        .map(|at| {
            let top_row = Window::at(samples, at).top_row;
            let above = bottom_row_at(samples, at - mcus_per_row);
            difference(top_row.level(), above.level())
        })
        .collect();
    if steps.len() < MIN_WINDOWS {
        return INITIAL_ROW_STEP;
    }
    std::array::from_fn(|component| {
        let mut steps: Vec<f32> = steps.iter().map(|step| step[component].abs()).collect();
        median(&mut steps).max(MIN_ROW_STEP[component])
    })
}

pub(super) fn mean_level(levels: &[Level]) -> Option<Level> {
    (!levels.is_empty()).then(|| mean_of_levels(levels.iter().copied()))
}

fn mean_of_levels(levels: impl ExactSizeIterator<Item = Level>) -> Level {
    let share = 1.0 / to_f32(levels.len());
    let mut sum = [0.0; LEVEL_COMPONENTS];
    for level in levels {
        for (sum, level) in sum.iter_mut().zip(level) {
            *sum += level;
        }
    }
    sum.map(|sum| sum * share)
}

fn median_level(levels: &(impl Iterator<Item = Level> + Clone)) -> Level {
    std::array::from_fn(|component| {
        let mut values: Vec<f32> = levels.clone().map(|level| level[component]).collect();
        median(&mut values)
    })
}

fn raised(level: Level, shift: Level) -> Level {
    std::array::from_fn(|component| level[component] + shift[component])
}

fn raised_row(row: &RowLevel, shift: Level) -> RowLevel {
    let [brightness, blue, red] = shift;
    RowLevel {
        brightness: row.brightness.map(|half| half + brightness),
        color: [row.color[0] + blue, row.color[1] + red],
    }
}

fn pixels_to_f32(pixels: u32) -> f32 {
    to_f32(to_usize(pixels))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::ops::Range;

    use super::{
        EdgeRows, Evidence, Expectation, INITIAL_ROW_STEP, JpegHeader, LEVEL_COMPONENTS, Level,
        MID_LEVEL, McuSample, Prediction, Predictor, RowLevel, Thumbnail, ThumbnailOverlay, Window,
    };
    use crate::carve::{Scratch, to_f32, to_usize};
    use crate::finding::ByteOffset;
    use crate::fixture::images::Camera;

    /// Windows of each of the stretches below: ten rows of a small photograph.
    const WINDOWS: usize = 800;

    /// How far the thumbnail is off where these photographs have one.
    const TOLERANCE: Level = [4.0, 1.5, 1.5];

    /// What a stretch has to stay under to say nothing: well below what a join
    /// has to tell.
    const NOTHING: f32 = 10.0;

    /// Numbers from -1 to 1 without an order, the same ones for each `seed`.
    fn noise(seed: u32) -> impl Iterator<Item = f32> {
        let mut state = seed;
        std::iter::repeat_with(move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [.., high] = state.to_le_bytes();
            f32::from(high) / 127.5 - 1.0
        })
    }

    /// The brightness along a picture with things in it, of `seed`.
    fn picture(seed: u32) -> Vec<f32> {
        let mut noise = noise(seed);
        let mut thing = 0.0;
        let levels = (0..WINDOWS).map(|window| {
            if window % 7 == 0 {
                thing = noise.next().unwrap_or(0.0) * 90.0;
            }
            128.0 + thing + noise.next().unwrap_or(0.0) * 3.0
        });
        levels.collect()
    }

    fn grey(brightness: f32) -> Level {
        [brightness, MID_LEVEL, MID_LEVEL]
    }

    /// How far down and how far up the evidence gets in data that is as bright as
    /// `data`, where the thumbnail shows `shown` and the row above is as bright as
    /// `above`.
    fn reach(data: &[f32], shown: &[f32], above: &[f32], is_level_known: bool) -> (f32, f32) {
        let mut evidence = Evidence::new(is_level_known, INITIAL_ROW_STEP);
        let (mut sum, mut least, mut most) = (0.0_f32, 0.0_f32, 0.0_f32);
        for ((&bright, &shown), &above) in data.iter().zip(shown).zip(above) {
            let edge = |brightness| RowLevel {
                brightness: [brightness; 2],
                color: [MID_LEVEL; LEVEL_COMPONENTS - 1],
            };
            let window = Window {
                level: grey(bright),
                top_row: edge(bright),
            };
            sum += evidence.add(
                window,
                &Expectation {
                    thumbnail: Some(Prediction {
                        level: grey(shown),
                        tolerance: TOLERANCE,
                    }),
                    row_above: Some(edge(above)),
                    ..Expectation::default()
                },
            );
            (least, most) = (least.min(sum), most.max(sum));
        }
        (least, most)
    }

    /// The most that it gets to where the row above is what the thumbnail shows.
    fn told(data: &[f32], shown: &[f32], is_level_known: bool) -> f32 {
        reach(data, shown, shown, is_level_known).1
    }

    #[test]
    fn a_picture_that_was_foretold_tells() {
        let photograph = picture(7);
        let shown: Vec<f32> = photograph
            .iter()
            .zip(noise(8))
            .map(|(level, off)| level + 2.0 * off)
            .collect();
        for is_level_known in [true, false] {
            assert!(told(&photograph, &shown, is_level_known) > 100.0);
            let other = told(&picture(9), &shown, is_level_known);
            assert!(other < NOTHING, "{is_level_known}: {other}");
        }
    }

    /// A clear sky is finer than a thumbnail shows it. That it foretells itself
    /// better than that does is nothing against it.
    #[test]
    fn what_is_finer_than_the_thumbnail_is_nothing_against_the_photograph() {
        let sky = [200.0; WINDOWS / 8];
        let shown: Vec<f32> = noise(3).take(sky.len()).map(|off| 201.0 + off).collect();
        for is_level_known in [true, false] {
            let (least, _) = reach(&sky, &shown, &shown, is_level_known);
            assert!(least > -NOTHING, "{is_level_known}: {least}");
        }
    }

    /// A bar beside a picture foretells itself without any error, and a thumbnail that
    /// shows it has those of its own coding.
    #[test]
    fn what_rests_on_one_level_is_nothing_against_a_thumbnail_that_shows_it() {
        let things = picture(7);
        for level in [0.0, 128.0, 255.0] {
            let bar = [level; WINDOWS];
            let shown = noise(11).map(|off| (level - 3.0 * off.abs()).abs());
            let shown: Vec<f32> = shown.take(WINDOWS).collect();
            for is_level_known in [true, false] {
                let least = |shown| reach(&bar, shown, &bar, is_level_known).0;
                let [own, other] = [&shown, &things].map(|shown| least(shown));
                assert!(own > -1.0, "{level}, {is_level_known}: {own}");
                assert!(other < -NOTHING, "{level}, {is_level_known}: {other}");
            }
        }
    }

    /// Any picture can end in black or in white, and goes on there like any other.
    #[test]
    fn an_end_at_black_or_white_tells_little_however_long_it_is() {
        let image = Camera::COMPACT.picture(1024, 768, "2008:07:12 15:30:00", 0x5C0E_0000);
        let (src, len) = (&mut Cursor::new(&image), image.len() as u64);
        let header = JpegHeader::read(src, ByteOffset::new(0), len, &mut Scratch::new());
        let (header, _) = header.expect("memory").expect("a header");
        let units = to_usize(header.mcu_count());
        for level in [1.0, 6.0, 249.0, 254.0] {
            let thumbnail = Thumbnail {
                width: 160,
                height: 120,
                levels: vec![grey(level); 160 * 120],
            };
            let sketch =
                ThumbnailOverlay::lay_over(&thumbnail, false, &header).expect("the same shape");
            for rough in [1.0, 3.0, 6.0] {
                let end = noise(13).take(units / 2);
                let end: Vec<McuSample> = end.map(|off| look(grey(level + rough * off))).collect();
                let guide = Predictor::without_samples(&header, Some(&sketch));
                let shown = guide.match_from_end(&end, units - end.len());
                let tells = shown.expect("a thumbnail").evidence;
                assert!(tells < 2.0 * NOTHING, "{level}, {rough}: {tells}");
            }
        }
    }

    /// Data that foretells itself is as likely wherever it comes from, however
    /// close it lies to what the thumbnail shows.
    #[test]
    fn what_goes_on_as_it_began_tells_nothing() {
        let dark: Vec<f32> = noise(5).take(WINDOWS).map(|off| 2.0 + off.abs()).collect();
        let sky: Vec<f32> = noise(6).take(WINDOWS).map(|off| 200.0 + off).collect();
        let back_to = |end: f32| -> Vec<f32> {
            let away = |(window, off): (usize, f32)| {
                if window % 9 == 0 {
                    end + (128.0 - end) * off.abs()
                } else {
                    end
                }
            };
            noise(4).take(WINDOWS).enumerate().map(away).collect()
        };
        for (name, data, shown) in [
            ("black in a dark picture", vec![0.0; WINDOWS], &dark),
            ("something that comes back to black", back_to(0.0), &dark),
            (
                "something that comes back to white",
                back_to(255.0),
                &vec![253.0; WINDOWS],
            ),
            ("a sky in a sky", vec![200.0; WINDOWS], &sky),
            (
                "a sky a little brighter than that",
                vec![204.0; WINDOWS],
                &sky,
            ),
        ] {
            for is_level_known in [true, false] {
                let most = told(&data, shown, is_level_known);
                assert!(most < NOTHING, "{name}, {is_level_known}: {most}");
            }
        }
    }

    /// Two pictures can have a sky and a ground in common, and the thumbnail of the
    /// one is not that of the other. It shows in what stands between them.
    #[test]
    fn a_view_that_goes_wrong_at_once_is_none_whatever_it_tells_behind() {
        let image = Camera::COMPACT.picture(1024, 768, "2008:07:12 15:30:00", 0x5C0E_0000);
        let (src, len) = (&mut Cursor::new(&image), image.len() as u64);
        let header = JpegHeader::read(src, ByteOffset::new(0), len, &mut Scratch::new());
        let (header, _) = header.expect("memory").expect("a header");
        // A sky, and below it things of eight pixels.
        let (width, height) = (160, 120);
        let things = picture(12);
        let shown = |x: usize, y: usize| match y.checked_sub(height / 3) {
            None => 200.0 - to_f32(y) / 4.0,
            Some(y) => things[(y / 8 * (width / 8) + x / 8) * 7 % WINDOWS],
        };
        let places = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
        let thumbnail = Thumbnail {
            width,
            height,
            levels: places.map(|(x, y)| grey(shown(x, y))).collect(),
        };
        let sketch =
            ThumbnailOverlay::lay_over(&thumbnail, false, &header).expect("the same shape");
        let is_chosen = |wall: Range<usize>| {
            let mut levels = sketch.levels.clone();
            levels[wall].fill(grey(60.0));
            let looks: Vec<McuSample> = levels.into_iter().map(look).collect();
            ThumbnailOverlay::best_match(&thumbnail, &header, &looks, looks.len()).is_some()
        };
        let row = to_usize(header.mcus_per_row());
        assert!(is_chosen(0..0));
        assert!(is_chosen(60 * row..64 * row), "something in the picture");
        assert!(!is_chosen(row..8 * row));
    }

    /// A unit all of which has one `level`.
    fn look(level: Level) -> McuSample {
        let edge = RowLevel {
            brightness: [level[0]; 2],
            color: [level[1], level[2]],
        };
        McuSample {
            level,
            edge_rows: EdgeRows {
                top: edge,
                bottom: edge,
            },
        }
    }
}
