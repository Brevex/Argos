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
use super::raster;

/// Units whose levels are taken together. One alone shows its own texture more
/// than the picture.
pub const WINDOW_MCUS: usize = 8;

/// What is kept of a unit that was decoded.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct McuSample {
    pub(super) level: Level,
    pub(super) edge_rows: EdgeRows,
}

/// What a window shows: its level on the whole, and its first line.
#[derive(Clone, Copy, Debug)]
pub(super) struct Window {
    pub(super) level: Level,
    pub(super) top_row: RowLevel,
}

impl Window {
    /// The window of `looks` that begins at unit `at`.
    fn at(looks: &[McuSample], at: usize) -> Self {
        Self {
            level: window_level(looks, at),
            top_row: mean_row(looks, at, |edges| edges.top),
        }
    }
}

/// The last line of the window of `looks` that begins at unit `at`.
pub(super) fn bottom_row_at(looks: &[McuSample], at: usize) -> RowLevel {
    mean_row(looks, at, |edges| edges.bottom)
}

/// The line across a window that is made of the one that `which` takes of each
/// unit.
fn mean_row(looks: &[McuSample], at: usize, which: impl Fn(&EdgeRows) -> RowLevel) -> RowLevel {
    let (left, right) = looks[at..at + WINDOW_MCUS].split_at(WINDOW_MCUS / 2);
    let [left, right] = [left, right]
        .map(|units| mean_of_levels(units.iter().map(|look| which(&look.edge_rows).level())));
    RowLevel {
        brightness: [left[0], right[0]],
        color: [left[1].midpoint(right[1]), left[2].midpoint(right[2])],
    }
}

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

/// The likelihood of a level that is `off` by so much from what was foretold
/// within `scale`: a product of Student's t distributions of two degrees of
/// freedom. Their tails are heavy, because pictures have edges.
fn likelihood(off: Level, scale: Level) -> f32 {
    /// The height of one at its middle, for a scale of one: `1 / (2 √2)`.
    const PEAK: f32 = 0.353_553;
    let mut spread = 1.0;
    let mut tail = 1.0;
    for (off, scale) in off.into_iter().zip(scale) {
        let ratio = off / scale;
        spread *= scale;
        tail *= 1.0 + 0.5 * ratio * ratio;
    }
    PEAK * PEAK * PEAK / (spread * tail * tail.sqrt())
}

fn difference(a: Level, b: Level) -> Level {
    std::array::from_fn(|component| a[component] - b[component])
}

/// The same for one brightness.
fn brightness_likelihood(off: f32, scale: f32) -> f32 {
    let ratio = off / scale;
    let tail = 1.0 + 0.5 * ratio * ratio;
    0.353_553 / (scale * tail * tail.sqrt())
}

/// Moves `value` towards `sample` by `rate` of the way.
fn move_towards(value: &mut f32, sample: f32, rate: f32) {
    *value += (sample - *value) * rate;
}

/// Several ways to foretell one thing, each weighed by how well it did.
#[derive(Clone, Copy, Debug)]
struct ExpertMix<const N: usize>([f32; N]);

impl<const N: usize> ExpertMix<N> {
    /// The likelihood by those `ways` there are.
    fn mix(&self, ways: [Option<f32>; N]) -> f32 {
        let (mut sum, mut live) = (0.0, 0.0);
        for (way, weight) in ways.into_iter().zip(self.0) {
            if let Some(way) = way {
                sum += way * weight;
                live += weight;
            }
        }
        sum / live
    }

    /// The same, and learns the weights of the ways from it.
    fn mix_and_learn(&mut self, ways: [Option<f32>; N]) -> f32 {
        let blended = self.mix(ways);
        if blended > MIN_LIKELIHOOD {
            let live = self.total_weight(ways.map(|way| way.is_some()));
            let share = FIXED_SHARE * live / to_f32(ways.iter().flatten().count());
            for (weight, way) in self.0.iter_mut().zip(ways) {
                if let Some(way) = way {
                    *weight = (1.0 - FIXED_SHARE) * *weight * way / blended + share;
                }
            }
        }
        blended
    }

    /// The weight of those that are there.
    fn total_weight(&self, are_there: [bool; N]) -> f32 {
        let weights = self.0.iter().zip(are_there);
        weights
            .filter_map(|(weight, is_there)| is_there.then_some(weight))
            .sum()
    }
}

/// What is known of a window apart from the windows before it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Expectation {
    /// What the thumbnail shows there, and how far off that is taken to be.
    pub(super) thumbnail: Option<(Level, Level)>,
    /// The last line of the window above, when that belongs to what is known of
    /// the photograph.
    pub(super) row_above: Option<RowLevel>,
    /// How much more likely that line makes the way in which the first line of
    /// this window changes from unit to unit, as a logarithm. `None` when of both
    /// lines no more is known than their halves.
    pub(super) shape_log_ratio: Option<f32>,
    /// The last line of the window above and what the thumbnail shows for that
    /// window, when it belongs to the data itself. Its rows go on from each other
    /// wherever it comes from.
    pub(super) own_row_above: Option<(Level, Level)>,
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
    /// The level that it goes on from.
    resting_level: Level,
    resting_deviation: Level,
    /// Whether the last window had the level of the one before it.
    is_resting: bool,
    /// The last window, the window above, the mean of all, the level that it goes
    /// on from, black or white, and the first two again as finely as the
    /// thumbnail foretells from them.
    experts: ExpertMix<7>,
}

impl LevelTrend {
    /// Of data whose levels are known or not, and whose rows lie `row_step` apart
    /// as a rule.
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

    /// The same for data whose levels are known and that goes on from `level`.
    fn continuing_from(level: Level, row_step: Level) -> Self {
        Self {
            windows: 1,
            last: level,
            mean: level,
            resting_level: level,
            ..Self::new(true, row_step)
        }
    }

    /// How likely `level` is to come next. `None` before the first window.
    ///
    /// `fresh` is how finely the thumbnail foretells it from what came before.
    /// Where it shows no change that is no more than the data says by itself.
    fn likelihood(
        &mut self,
        level: Level,
        within: Option<Level>,
        fresh: Option<Level>,
    ) -> Option<f32> {
        let ways = self.likelihoods(level, within, fresh, |scale| scale);
        (self.windows > 0).then(|| self.experts.mix_and_learn(ways).max(MIN_LIKELIHOOD))
    }

    /// The same by each of the ways, whose scales `of` makes others.
    fn likelihoods(
        &self,
        level: Level,
        within: Option<Level>,
        fresh: Option<Level>,
        of: impl Fn(Level) -> Level,
    ) -> [Option<f32>; 7] {
        let from = |other: Level, scale: Level| likelihood(difference(level, other), of(scale));
        [
            Some(from(self.last, self.step)),
            within.map(|above| from(above, self.row_step)),
            Some(from(self.mean, self.spread)),
            Some(from(self.resting_level, self.resting_deviation)),
            self.is_level_known
                .then(|| from(nearest_extreme(level), MIN_DEVIATION)),
            fresh.map(|fresh| from(self.last, fresh)),
            within.zip(fresh).map(|(above, fresh)| from(above, fresh)),
        ]
    }

    /// How much more likely that is than for eyes no sharper than `tolerance`,
    /// and never less than one.
    ///
    /// What the data foretells more finely than something else can is nothing
    /// that the other speaks against.
    fn precision_gain(
        &self,
        own: f32,
        level: Level,
        within: Option<Level>,
        fresh: Option<Level>,
        tolerance: Level,
    ) -> f32 {
        if self.windows == 0 {
            return 1.0;
        }
        let blurred = self
            .experts
            .mix(self.likelihoods(level, within, fresh, |scale| {
                std::array::from_fn(|component| scale[component].max(tolerance[component]))
            }));
        (own / blurred.max(MIN_LIKELIHOOD)).max(1.0)
    }

    /// Whether the last two windows had one level, and `level` is that as well.
    fn rests_at(&self, level: Level) -> bool {
        self.is_resting && is_same_level(level, self.last)
    }

    /// Takes in what came next, and how far off that was from the row above.
    fn learn(&mut self, level: Level, row_off: Option<Level>) {
        if let Some(off) = row_off {
            update_deviation(&mut self.row_step, off, 0.15, 30.0);
        }
        if self.windows == 0 {
            (self.mean, self.resting_level) = (level, level);
        } else {
            let step = difference(level, self.last);
            update_deviation(&mut self.step, step, 0.3, 40.0);
            update_deviation(&mut self.spread, difference(level, self.mean), 0.15, 60.0);
            // Where two windows are alike the picture rests, and comes back to that level.
            let is_calm = step
                .iter()
                .zip(RESTING_DEVIATION)
                .all(|(step, most)| step.abs() < most);
            if is_calm {
                update_deviation(
                    &mut self.resting_deviation,
                    difference(level, self.resting_level),
                    0.15,
                    4.0,
                );
                for (calm, level) in self.resting_level.iter_mut().zip(level) {
                    move_towards(calm, level, 0.5);
                }
            }
            let rate = (1.0 / to_f32(self.windows + 1)).max(0.06);
            for (mean, level) in self.mean.iter_mut().zip(level) {
                move_towards(mean, level, rate);
            }
        }
        self.is_resting = self.windows > 0 && is_same_level(level, self.last);
        self.last = level;
        self.windows += 1;
    }
}

/// Whether two levels are the same but for what is rounded away of both, which
/// comes to about √2 times what is rounded away of one.
fn is_same_level(one: Level, other: Level) -> bool {
    is_within(
        difference(one, other),
        MIN_DEVIATION.map(|finest| 1.5 * finest),
    )
}

/// Whether no component is `off` by more than `most`.
fn is_within(off: Level, most: Level) -> bool {
    off.iter().zip(most).all(|(off, most)| off.abs() <= most)
}

/// Black or white, whichever `level` is nearer to.
fn nearest_extreme(level: Level) -> Level {
    let end = if level[0] < MID_LEVEL { BLACK } else { WHITE };
    [end, MID_LEVEL, MID_LEVEL]
}

/// How the first line of a unit follows from the last one of the unit above, and
/// from the first line of the unit beside it.
///
/// Each half of the line is taken as so much brighter than its unit on the whole.
/// The half beside it foretells some of that, in any data. What counts is how
/// much of the rest the line above foretells. Both are straight lines through
/// what was seen so far, because how much of the one goes over to the other
/// depends on the picture.
#[derive(Clone, Copy, Debug)]
struct SeamModel {
    /// The mean products of the half, of the line above and of the half beside.
    above_variance: f32,
    above_beside_covariance: f32,
    beside_variance: f32,
    half_above_covariance: f32,
    half_beside_covariance: f32,
    /// How far off they are as a rule: from the half beside alone, and from both.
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
    /// Learned from the last few rows of `looks`, the units of a picture with so
    /// many `across`.
    fn learn_from(looks: &[McuSample], across: usize) -> Self {
        let mut seam = Self::default();
        for at in window_starts(looks, recent_rows_start(looks, across)) {
            seam.window_log_ratio(looks, at, across);
        }
        seam
    }

    /// How much more likely the row above makes the window of `looks` that begins
    /// at unit `at`, as a logarithm.
    fn window_log_ratio(&mut self, looks: &[McuSample], at: usize, across: usize) -> f32 {
        /// What one half counts for. Neighbours tell much the same.
        const SHARE: f32 = 0.3;

        let units = looks[at..at + WINDOW_MCUS].iter();
        let mut tells = 0.0;
        for (unit, above) in units.zip(&looks[at - across..]) {
            let halves = unit
                .edge_rows
                .top
                .brightness
                .iter()
                .zip(above.edge_rows.bottom.brightness);
            for (half, above) in halves {
                tells += self.add_half(half - unit.level[0], above - unit.level[0]);
            }
        }
        (tells * SHARE).clamp(-MAX_SHAPE_LOG_RATIO, MAX_SHAPE_LOG_RATIO)
    }

    /// The same for a window of which only the halves of its line are known, in
    /// data that is `brighter` by so much than the photograph.
    fn halves_log_ratio(&mut self, window: &Window, above: &RowLevel, brighter: f32) -> f32 {
        const SHARE: f32 = 0.5;

        let level = window.level[0];
        let halves = window.top_row.brightness.iter().zip(above.brightness);
        let tells =
            halves.map(|(half, above)| self.add_half(half - level, above + brighter - level));
        (tells.sum::<f32>() * SHARE).clamp(-MAX_SHAPE_LOG_RATIO, MAX_SHAPE_LOG_RATIO)
    }

    /// The same for one half that is so much brighter than its unit, below a line
    /// that is so much brighter than that.
    fn add_half(&mut self, half: f32, above: f32) -> f32 {
        /// The square of what is rounded away.
        const ROUNDED: f32 = 0.5;
        /// Share of what the line above does that counts as chance, so that it
        /// says little as long as it says the same as the half beside.
        const CHANCE: f32 = 0.1;
        /// How fast what follows from what changes, and how fast how well.
        const SLOW: f32 = 0.02;
        const FAST: f32 = 0.2;
        /// More counts as this much.
        const MOST: f32 = 30.0;

        let beside = self.beside;
        let alone = self.beside_variance + ROUNDED;
        // What the line above has in common with the half beside.
        let common = self.above_beside_covariance / alone;
        let left = (self.above_variance - self.above_beside_covariance * common).max(0.0);
        let slope = (self.half_above_covariance - self.half_beside_covariance * common)
            / (left + ROUNDED + CHANCE * self.above_variance);
        let off_beside = half - self.half_beside_covariance / alone * beside;
        let off_both = off_beside - slope * (above - common * beside);
        let own = brightness_likelihood(off_beside, self.deviation_by_beside).max(MIN_LIKELIHOOD);
        let tells = (brightness_likelihood(off_both, self.deviation_by_both) / own)
            .max(MIN_LIKELIHOOD)
            .ln();

        self.beside = half;
        let [half, above, beside] = [half, above, beside].map(|value| value.clamp(-MOST, MOST));
        for (mean, product) in [
            (&mut self.above_variance, above * above),
            (&mut self.above_beside_covariance, above * beside),
            (&mut self.beside_variance, beside * beside),
            (&mut self.half_above_covariance, half * above),
            (&mut self.half_beside_covariance, half * beside),
        ] {
            move_towards(mean, product, SLOW);
        }
        for (scale, off) in [
            (&mut self.deviation_by_beside, off_beside),
            (&mut self.deviation_by_both, off_both),
        ] {
            move_towards(scale, off.abs().min(MOST), FAST);
            *scale = scale.max(MIN_DEVIATION[0]);
        }
        tells
    }
}

/// The running comparison of what a photograph foretells of some data with what
/// that foretells itself.
#[derive(Clone, Debug)]
pub(super) struct Evidence {
    /// Whether the levels are those of the photograph. Otherwise they are right
    /// from one to the next, and off from it by the same throughout.
    is_level_known: bool,
    // What the data tells of itself: of the windows, and of their first lines.
    levels: LevelTrend,
    top_rows: LevelTrend,
    // What the photograph tells of it.
    thumbnail_shift: LevelShift,
    row_above_shift: LevelShift,
    seam: SeamModel,
    /// The thumbnail and the row above.
    source_experts: ExpertMix<2>,
    /// What the thumbnail was off by in the last window.
    last_thumbnail_error: Option<Level>,
    /// The thumbnail by itself, and as far off as in the last window or in the
    /// window above.
    thumbnail_experts: ExpertMix<3>,
}

/// How far a source lies from the data, as far as that is known.
#[derive(Clone, Copy, Debug, Default)]
struct LevelShift {
    shift: Level,
    windows: usize,
}

impl LevelShift {
    /// Learns how far off the source is from what the data was off by there.
    fn learn(&mut self, off: Level) {
        let rate = (1.0 / to_f32(self.windows + 1)).max(0.05);
        for (shift, off) in self.shift.iter_mut().zip(off) {
            move_towards(shift, off, rate);
        }
    }
}

impl Evidence {
    /// Nothing said yet, of data whose levels are those of the photograph or not
    /// and whose rows lie `row_step` apart as a rule.
    pub(super) fn new(is_level_known: bool, row_step: Level) -> Self {
        Self {
            is_level_known,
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

    /// What one more window of the data adds: how much more likely it is as part
    /// of the photograph than as more of the same data, as a logarithm.
    pub(super) fn add(&mut self, window: Window, told: &Expectation) -> f32 {
        let (level, upper) = (window.level, window.top_row.level());
        let within = told.own_row_above.map(|(above, _)| above);
        let sketch = told.thumbnail.map(|(shown, tolerance)| {
            // How far the thumbnail is off on the whole is less sure after few windows.
            let widened = if self.is_level_known {
                1.0
            } else {
                1.0 + 0.5 / to_f32(self.thumbnail_shift.windows + 1)
            };
            (shown, tolerance.map(|tolerance| tolerance * widened))
        });
        let fresh = sketch.map(|(_, tolerance)| new_error_deviation(tolerance));
        let levels = self.levels.likelihood(level, within, fresh);
        let uppers = self.top_rows.likelihood(upper, None, None);

        let by_sketch =
            sketch.map(|sketch| self.ratio_by_thumbnail(level, sketch, told.own_row_above, levels));
        self.last_thumbnail_error = told
            .thumbnail
            .map(|(shown, _)| difference(difference(level, shown), self.thumbnail_shift.shift));
        let above = told.row_above.map(|above| above.level());
        let off =
            above.map(|above| difference(difference(upper, above), self.row_above_shift.shift));
        // Of the first window nobody can tell how much brighter the data is.
        let is_first = self.row_above_shift.windows == 0 && !self.is_level_known;
        let by_above = told
            .row_above
            .zip(off)
            .filter(|_| !is_first)
            .map(|(above, off)| {
                let brighter = self.row_above_shift.shift[0];
                let shape = told
                    .shape_log_ratio
                    .unwrap_or_else(|| self.seam.halves_log_ratio(&window, &above, brighter));
                self.ratio_by_row_above(upper, off, uppers) * shape.exp()
            });
        let tells = if by_sketch.is_some() || by_above.is_some() {
            let blended = self.source_experts.mix_and_learn([by_sketch, by_above]);
            ((1.0 - UNPREDICTED_PROBABILITY) * blended + UNPREDICTED_PROBABILITY).ln()
        } else {
            0.0
        };

        for (source, shown, level) in [
            (
                &mut self.thumbnail_shift,
                told.thumbnail.map(|(shown, _)| shown),
                level,
            ),
            (&mut self.row_above_shift, above, upper),
        ] {
            if let Some(shown) = shown {
                if !self.is_level_known {
                    source.learn(difference(level, shown));
                }
                source.windows += 1;
            }
        }
        self.top_rows.learn(upper, off);
        let row_off = within.map(|above| difference(level, above));
        self.levels.learn(level, row_off);
        tells
    }

    /// How much more likely the first line of a window that is `off` by so much
    /// from the last one above is by that than by the data itself, for which it
    /// is `own`.
    fn ratio_by_row_above(&self, upper: Level, off: Level, own: Option<f32>) -> f32 {
        let own = own.unwrap_or_else(|| first_level_likelihood(upper));
        let row_step = self.top_rows.row_step;
        let lift = self
            .top_rows
            .precision_gain(own, upper, None, None, row_step);
        (likelihood(off, row_step) * lift / own).min(MAX_LEVEL_RATIO)
    }

    /// The same for a window and what the thumbnail shows there. `within` is the
    /// window above, when that belongs to the data.
    fn ratio_by_thumbnail(
        &mut self,
        level: Level,
        (shown, tolerance): (Level, Level),
        within: Option<(Level, Level)>,
        own: Option<f32>,
    ) -> f32 {
        if own.is_none() && !self.is_level_known {
            return 1.0;
        }
        let own = own.unwrap_or_else(|| first_level_likelihood(level));
        let source = self.thumbnail_shift;
        let off = difference(difference(level, shown), source.shift);
        let above = within.map(|(above, _)| above);
        let fresh = new_error_deviation(tolerance);
        let lift = |scale| {
            self.levels
                .precision_gain(own, level, above, Some(fresh), scale)
        };
        let by_itself = likelihood(off, tolerance) * lift(tolerance);
        let lift = lift(fresh);
        let going_on = |was_off: Level| {
            let lasting = was_off.map(|off| off * PERSISTING_ERROR_SHARE);
            likelihood(difference(off, lasting), fresh) * lift
        };
        let ways = self.thumbnail_experts.mix_and_learn([
            Some(by_itself),
            self.last_thumbnail_error.map(going_on),
            within
                .map(|(above, shown)| going_on(difference(difference(above, shown), source.shift))),
        ]);
        // Data at rest foretells itself without any error, and a thumbnail has those of
        // its own coding. They are nothing against the photograph.
        let is_shown = is_within(
            off,
            tolerance.map(|tolerance| RESTING_TOLERANCE_FACTOR * tolerance),
        );
        let least = if is_shown && self.levels.rests_at(level) {
            1.0
        } else {
            0.0
        };
        (ways / own).max(least)
    }
}

/// How far what the thumbnail is off by, within `tolerance`, goes from one window
/// to the next.
fn new_error_deviation(tolerance: Level) -> Level {
    std::array::from_fn(|component| {
        (tolerance[component] * NEW_ERROR_SHARE).max(MIN_DEVIATION[component])
    })
}

/// How likely `level` is as the first one of anything.
fn first_level_likelihood(level: Level) -> f32 {
    likelihood(
        difference(level, [MID_LEVEL; LEVEL_COMPONENTS]),
        FIRST_LEVEL_SPREAD,
    )
}

/// Moves a scale by `rate` of the way to how far `off` something was. More than
/// `most` counts as that, because one edge does not make a rough picture.
fn update_deviation(scale: &mut Level, off: Level, rate: f32, most: f32) {
    for ((scale, off), finest) in scale.iter_mut().zip(off).zip(MIN_DEVIATION) {
        move_towards(scale, off.abs().min(most), rate);
        *scale = scale.max(finest);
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
    /// Decodes a JPEG. `None` when it does not decode, or has no colours.
    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        let (width, height, samples) = raster::decode_ycbcr(bytes)?;
        let pixels = samples.as_chunks::<LEVEL_COMPONENTS>().0;
        Some(Self {
            width,
            height,
            levels: pixels.iter().map(|pixel| pixel.map(f32::from)).collect(),
        })
    }

    /// The same turned by so many quarters.
    fn rotated(&self, quarters: usize) -> Self {
        let (width, height) = if quarters.is_multiple_of(2) {
            (self.width, self.height)
        } else {
            (self.height, self.width)
        };
        let (right, bottom) = (self.width - 1, self.height - 1);
        let places = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
        let levels = places.map(|(x, y)| {
            let (x, y) = match quarters % 4 {
                0 => (x, y),
                1 => (y, bottom - x),
                2 => (right - x, bottom - y),
                _ => (right - y, x),
            };
            self.levels[y * self.width + x]
        });
        Self {
            width,
            height,
            levels: levels.collect(),
        }
    }

    /// The level at a place between four pixels, or the nearest one inside.
    fn interpolate(&self, x: f32, y: f32) -> Level {
        let (left, right, over) = neighbors(x, self.width);
        let (above, below, down) = neighbors(y, self.height);
        let pixel = |x: usize, y: usize| self.levels[y * self.width + x];
        let mix = |a: Level, b: Level, share: f32| -> Level {
            std::array::from_fn(|component| a[component] + (b[component] - a[component]) * share)
        };
        mix(
            mix(pixel(left, above), pixel(right, above), over),
            mix(pixel(left, below), pixel(right, below), over),
            down,
        )
    }
}

/// The two pixels of `size` in a row around `at`, and how far it is from the
/// first to the second.
fn neighbors(at: f32, size: usize) -> (usize, usize, f32) {
    let last = size - 1;
    let at = at.clamp(0.0, to_f32(last));
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to the pixels there are, and the fraction is kept"
    )]
    let first = at as usize;
    (first, (first + 1).min(last), at - to_f32(first))
}

/// What the thumbnail of a photograph shows for each of its units.
#[derive(Clone, Debug)]
pub(super) struct ThumbnailOverlay {
    levels: Vec<Level>,
    /// How far what is around lies from that. Next to an edge the thumbnail says
    /// little.
    roughness: Vec<Level>,
}

impl ThumbnailOverlay {
    /// The view of `thumbnail` that foretells `looks`, the first ones of the
    /// photograph, best by itself. The rows say that the first `whole` of them are
    /// one picture. `None` when no view tells enough of that.
    ///
    /// By itself, because where a picture is smooth the row above foretells so
    /// much that a wrong view does no harm to it.
    pub(super) fn best_match(
        thumbnail: &Thumbnail,
        header: &JpegHeader,
        looks: &[McuSample],
        whole: usize,
    ) -> Option<Self> {
        /// The least that the view has to tell before it goes wrong anywhere, and
        /// what one window may be asked for when few are known. Nearly every
        /// thumbnail is that of its picture, but one in fifty shows too little of
        /// it: a page of text, or a fence before the sky.
        const LEAST: f32 = 15.0;
        const BY_WINDOW: f32 = 1.0;
        /// What a turned one has to tell more. Nearly every thumbnail stands as
        /// its picture does.
        const TURNED: f32 = 10.0;
        /// The furthest off that a view of the same picture is, as a rule, where
        /// it tells most.
        const FURTHEST: Level = [12.0, 5.0, 5.0];

        struct View {
            sketch: ThumbnailOverlay,
            /// The most that it tells, and up to which unit.
            tells: f32,
            until: usize,
            /// The most before it falls from that for the first time.
            at_first: f32,
        }

        let mut best: Option<View> = None;
        for quarters in 0..4 {
            let less = if quarters > 0 { TURNED } else { 0.0 };
            for sketch in Self::layouts(&thumbnail.rotated(quarters), header) {
                let (mut tells, mut until, mut at_first) = (0.0, 0, None);
                let guide = Predictor::without_samples(header, Some(&sketch));
                guide.walk_evidence(looks, 0, RowsAbove::BeforeData, |sum, unit| {
                    if sum > tells {
                        (tells, until) = (sum, unit);
                    }
                    if tells - sum > MAX_EVIDENCE_DROP {
                        at_first.get_or_insert(tells);
                    }
                    true
                });
                let at_first = at_first.unwrap_or(tells) - less;
                tells -= less;
                if best.as_ref().is_none_or(|best| tells > best.tells) {
                    best = Some(View {
                        sketch,
                        tells,
                        until,
                        at_first,
                    });
                }
            }
        }
        let View {
            sketch,
            until,
            at_first,
            ..
        } = best?;
        let least = LEAST.min(BY_WINDOW * to_f32(until.max(whole) / WINDOW_MCUS));
        if at_first <= 0.0 || at_first < least {
            return None;
        }
        let fit = ToneFit::of_recent(&sketch, looks, until);
        let is_same_picture = fit
            .deviation
            .iter()
            .zip(FURTHEST)
            .all(|(off, most)| *off <= most);
        is_same_picture.then_some(sketch)
    }

    /// The ways to lay `thumbnail` over the photograph as it stands: as all picture,
    /// and with bars when that has another shape.
    pub(super) fn layouts(
        thumbnail: &Thumbnail,
        header: &JpegHeader,
    ) -> impl Iterator<Item = Self> {
        [false, true]
            .into_iter()
            .filter_map(|has_bars| Self::lay_over(thumbnail, has_bars, header))
    }

    /// What the thumbnail shows for each unit when it is all picture, or has
    /// bars where that has another shape. `None` when it has the same.
    fn lay_over(thumbnail: &Thumbnail, has_bars: bool, header: &JpegHeader) -> Option<Self> {
        /// Pixels of a thumbnail next to a bar that show some of it.
        const BLEED: f32 = 2.0;

        let (width, height) = header.dimensions();
        let (width, height) = (pixels_to_f32(width), pixels_to_f32(height));
        let (across, down) = (to_f32(thumbnail.width), to_f32(thumbnail.height));
        let filled = (across / width, down / height);
        let scale = if has_bars {
            let least = filled.0.min(filled.1);
            (least, least)
        } else {
            filled
        };
        // Half of what the bars take.
        let bars = (
            (across - width * scale.0) / 2.0,
            (down - height * scale.1) / 2.0,
        );
        if has_bars && bars.0 < 1.0 && bars.1 < 1.0 {
            return None;
        }
        let inside = |at: f32, bar: f32, size: f32| {
            if bar > 1.0 {
                // Of a picture thinner than this there is nothing inside.
                at.min(size - bar - BLEED - 1.0).max(bar + BLEED)
            } else {
                at
            }
        };
        let look = |x: f32, y: f32| {
            thumbnail.interpolate(inside(x, bars.0, across), inside(y, bars.1, down))
        };

        let (unit_columns, unit_rows) = header.mcu_size();
        let (unit_columns, unit_rows) = (pixels_to_f32(unit_columns), pixels_to_f32(unit_rows));
        let (in_row, total) = (
            to_usize(header.mcus_per_row()),
            to_usize(header.mcu_count()),
        );
        let mut sketch = Self {
            levels: Vec::with_capacity(total),
            roughness: Vec::with_capacity(total),
        };
        for unit in 0..total {
            // The middle of the unit, and of the last ones of a row or column
            // the middle or the edge of the picture.
            let column = (to_f32(unit % in_row) + 0.5) * unit_columns;
            let row = (to_f32(unit / in_row) + 0.5) * unit_rows;
            let x = column.min(width) * scale.0 + bars.0 - 0.5;
            let y = row.min(height) * scale.1 + bars.1 - 0.5;
            let here = look(x, y);
            let around = [
                look(x - 1.0, y),
                look(x + 1.0, y),
                look(x, y - 1.0),
                look(x, y + 1.0),
            ];
            sketch.roughness.push(std::array::from_fn(|component| {
                let off = around.map(|level| (level[component] - here[component]).abs());
                off.iter().sum::<f32>() / 4.0
            }));
            sketch.levels.push(here);
        }
        Some(sketch)
    }
}

/// How far the evidence may fall below the highest it was before the data is
/// taken to be something else's from there on.
pub(super) const MAX_EVIDENCE_DROP: f32 = 14.0;

/// Units a sketch is fitted to at the least, and after how many it is fitted
/// anew.
const REFIT_MCUS: usize = 64 * WINDOW_MCUS;

/// How the tones of a thumbnail become those of the photograph: a line for each
/// component, and how far off it is as a rule.
///
/// A camera may draw its thumbnail in other tones than the picture. What fits no
/// line, such as a lamp that the thumbnail blurs, is left out of it.
#[derive(Clone, Copy, Debug)]
struct ToneFit {
    slope: Level,
    bias: Level,
    deviation: Level,
}

impl ToneFit {
    /// The line through the last windows of `levels` before unit `until`.
    fn of_recent(sketch: &ThumbnailOverlay, looks: &[McuSample], until: usize) -> Self {
        /// Windows it is taken through. Light changes over a picture.
        const RECENT: usize = 256;

        let until = until.min(looks.len()).min(sketch.levels.len()) / WINDOW_MCUS;
        let windows = until.saturating_sub(RECENT)..until;
        let pairs: Vec<(Level, Level)> = windows
            .map(|window| {
                let at = window * WINDOW_MCUS;
                let shown = mean_level(&sketch.levels[at..at + WINDOW_MCUS]);
                (shown.unwrap_or_default(), window_level(looks, at))
            })
            .collect();
        let mut fit = Self {
            slope: [1.0; LEVEL_COMPONENTS],
            bias: [0.0; LEVEL_COMPONENTS],
            deviation: [0.0; LEVEL_COMPONENTS],
        };
        let mut lines = Vec::with_capacity(pairs.len());
        for component in 0..LEVEL_COMPONENTS {
            lines.clear();
            let of_component = |(shown, real): &(Level, Level)| (shown[component], real[component]);
            lines.extend(pairs.iter().map(of_component));
            let line = ToneLine::through(&lines, component);
            fit.slope[component] = line.slope;
            fit.bias[component] = line.bias;
            fit.deviation[component] = line.deviation;
        }
        fit
    }
}

/// [`ToneFit`] for one component.
struct ToneLine {
    slope: f32,
    bias: f32,
    deviation: f32,
}

impl ToneLine {
    /// The line through `pairs`, of what a thumbnail shows and what is there.
    fn through(pairs: &[(f32, f32)], component: usize) -> Self {
        /// What a thumbnail is off by before anything is known, and for how many
        /// windows that counts.
        const USUAL: Level = [3.0, 1.2, 1.2];
        const USUAL_WINDOWS: f32 = 16.0;
        /// Fewest pairs that a line is taken through.
        const LEAST_PAIRS: usize = 8;
        /// What the slope of one counts for, in squared levels: much in a sky,
        /// and nothing in a street.
        const UPRIGHT: f32 = 2000.0;

        let windows = to_f32(pairs.len());
        let mut offs: Vec<f32> = pairs.iter().map(|(shown, real)| real - shown).collect();
        let mut line = Self {
            slope: 1.0,
            bias: median(&mut offs) * windows / (windows + USUAL_WINDOWS / 4.0),
            deviation: 0.0,
        };
        // Least squares through what is not far off, three times over, because
        // each line says anew what is.
        for _ in 0..3 {
            let far = 3.0 * line.median_error(pairs, &mut offs).max(1.0);
            let near = pairs
                .iter()
                .filter(|(shown, real)| line.error_of(*shown, *real) <= far);
            let (mut kept, mut shown_sum, mut real_sum) = (0, 0.0, 0.0);
            for (shown, real) in near.clone() {
                kept += 1;
                shown_sum += shown;
                real_sum += real;
            }
            if kept < LEAST_PAIRS {
                break;
            }
            let (shown_mean, real_mean) = (shown_sum / to_f32(kept), real_sum / to_f32(kept));
            let (mut squares, mut products) = (UPRIGHT, UPRIGHT);
            for (shown, real) in near {
                squares += (shown - shown_mean) * (shown - shown_mean);
                products += (shown - shown_mean) * (real - real_mean);
            }
            line.slope = (products / squares).clamp(0.4, 2.5);
            line.bias = real_mean - line.slope * shown_mean;
        }
        let off = line.median_error(pairs, &mut offs);
        let usual = USUAL[component] * USUAL_WINDOWS;
        line.deviation =
            ((off * windows + usual) / (windows + USUAL_WINDOWS)).max(MIN_DEVIATION[component]);
        line
    }

    fn error_of(&self, shown: f32, real: f32) -> f32 {
        (real - shown * self.slope - self.bias).abs()
    }

    fn median_error(&self, pairs: &[(f32, f32)], offs: &mut Vec<f32>) -> f32 {
        offs.clear();
        offs.extend(
            pairs
                .iter()
                .map(|(shown, real)| self.error_of(*shown, *real)),
        );
        median(offs)
    }
}

/// Which rows above a window speak for the photograph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RowsAbove {
    /// All of them. It asks whether the data goes on as one picture.
    All,
    /// Those that lie in front of the data. It asks whether that is the
    /// photograph's, and rows of the data go on from each other wherever it
    /// comes from.
    BeforeData,
}

/// What foretells the units of a photograph: its thumbnail and the rows above.
#[derive(Clone, Copy, Debug)]
pub(super) struct Predictor<'a> {
    overlay: Option<(&'a ThumbnailOverlay, ToneFit)>,
    /// Units in a row of the picture.
    mcus_per_row: usize,
    /// How far a row lies from the one above, as a rule.
    row_step: Level,
    seam: SeamModel,
}

impl<'a> Predictor<'a> {
    /// For a photograph of which `looks` are known, up to the unit `until`.
    pub(super) fn new(
        header: &JpegHeader,
        sketch: Option<&'a ThumbnailOverlay>,
        looks: &[McuSample],
        until: usize,
    ) -> Self {
        let mcus_per_row = to_usize(header.mcus_per_row());
        let known = &looks[..until.min(looks.len())];
        Self {
            overlay: sketch.map(|sketch| {
                (
                    sketch,
                    ToneFit::of_recent(sketch, looks, until.max(REFIT_MCUS)),
                )
            }),
            mcus_per_row,
            row_step: row_step(known, mcus_per_row),
            seam: SeamModel::learn_from(known, mcus_per_row),
        }
    }

    /// For a photograph of which nothing is known.
    fn without_samples(header: &JpegHeader, sketch: Option<&'a ThumbnailOverlay>) -> Self {
        Self::new(header, sketch, &[], 0)
    }

    pub(super) fn row_step(&self) -> Level {
        self.row_step
    }

    /// What the thumbnail shows for the window from unit `at` on, in the tones
    /// of the photograph, and how far off that is taken to be.
    pub(super) fn thumbnail_at(&self, at: usize) -> Option<(Level, Level)> {
        let (sketch, fit) = self.overlay.as_ref()?;
        let end = (at + WINDOW_MCUS).min(sketch.levels.len());
        let shown = mean_level(sketch.levels.get(at..end)?)?;
        let rough = mean_level(sketch.roughness.get(at..end)?)?;
        let level =
            |component: usize| shown[component] * fit.slope[component] + fit.bias[component];
        let tolerance = |component: usize| {
            0.5 * rough[component] * fit.slope[component] + fit.deviation[component]
        };
        Some((std::array::from_fn(level), std::array::from_fn(tolerance)))
    }

    /// What the photograph tells of the window of `looks` from unit `at` on, when
    /// what is asked about begins at `from`.
    fn expectation_at(
        &self,
        looks: &[McuSample],
        at: usize,
        from: usize,
        rows: RowsAbove,
    ) -> Expectation {
        let mut told = Expectation {
            thumbnail: self.thumbnail_at(at),
            ..Expectation::default()
        };
        if let Some(up) = at.checked_sub(self.mcus_per_row) {
            let above = bottom_row_at(looks, up);
            if rows == RowsAbove::All || up + WINDOW_MCUS <= from {
                told.row_above = Some(above);
            } else if up >= from {
                let shown = self
                    .thumbnail_at(up)
                    .map_or([0.0; LEVEL_COMPONENTS], |(shown, _)| shown);
                told.own_row_above = Some((above.level(), shown));
            }
        }
        told
    }

    /// Nothing said yet of what follows the unit before `from` of `looks`.
    fn evidence_from(&self, looks: &[McuSample], from: usize) -> Evidence {
        let evidence = Evidence {
            seam: self.seam,
            ..Evidence::new(true, self.row_step)
        };
        match from.checked_sub(1).and_then(|last| looks.get(last)) {
            Some(last) => Evidence {
                levels: LevelTrend::continuing_from(last.level, self.row_step),
                top_rows: LevelTrend::continuing_from(last.edge_rows.top.level(), self.row_step),
                ..evidence
            },
            None => evidence,
        }
    }

    /// What the window of `looks` from unit `at` on adds to `evidence`, when what
    /// is asked about begins at `from`.
    fn add_window(
        &self,
        evidence: &mut Evidence,
        looks: &[McuSample],
        at: usize,
        from: usize,
        rows: RowsAbove,
    ) -> f32 {
        let mut told = self.expectation_at(looks, at, from, rows);
        if told.row_above.is_some() {
            told.shape_log_ratio =
                Some(evidence.seam.window_log_ratio(looks, at, self.mcus_per_row));
        }
        evidence.add(Window::at(looks, at), &told)
    }

    /// The evidence that the units of `looks` from `from` on stand where they
    /// belong, summed up window by window.
    pub(super) fn evidence_curve(
        &self,
        looks: &[McuSample],
        from: usize,
        rows: RowsAbove,
    ) -> Vec<f32> {
        let mut evidence = self.evidence_from(looks, from);
        let mut sum = 0.0;
        window_starts(looks, from)
            .map(|at| {
                sum += self.add_window(&mut evidence, looks, at, from, rows);
                sum
            })
            .collect()
    }

    /// Goes over the same windows with the sketch fitted anew to what was passed
    /// so far, and tells `each` the evidence and up to which unit it goes, for
    /// as long as it says to go on.
    pub(super) fn walk_evidence(
        mut self,
        looks: &[McuSample],
        from: usize,
        rows: RowsAbove,
        mut each: impl FnMut(f32, usize) -> bool,
    ) {
        let mut evidence = self.evidence_from(looks, from);
        let mut sum = 0.0;
        for at in window_starts(looks, from) {
            if let Some((sketch, fit)) = &mut self.overlay
                && (at - from).is_multiple_of(REFIT_MCUS)
            {
                *fit = ToneFit::of_recent(sketch, looks, at.max(REFIT_MCUS));
            }
            sum += self.add_window(&mut evidence, looks, at, from, rows);
            if !each(sum, at + WINDOW_MCUS) {
                return;
            }
        }
    }
}

/// How far back some data shows a photograph that ends with it.
#[derive(Clone, Debug)]
pub(super) struct ThumbnailMatch {
    /// By how much its levels have to be raised to be those of the photograph.
    pub(super) level_shift: Level,
    /// How much its last units tell the photograph.
    pub(super) evidence: f32,
    /// How many of its last units are the photograph's.
    pub(super) mcus: usize,
    /// What speaks for its last window, for the last two, and so on.
    curve: Vec<f32>,
}

impl ThumbnailMatch {
    /// What speaks for the last `units` of the data, all of them together.
    pub(super) fn evidence_of_last(&self, units: usize) -> f32 {
        let windows = (units / WINDOW_MCUS).min(self.curve.len());
        windows.checked_sub(1).map_or(0.0, |last| self.curve[last])
    }
}

impl Predictor<'_> {
    /// What the thumbnail shows for every window of the photograph. `None` when there is none.
    pub(super) fn prediction_map(&self) -> Option<PredictionMap> {
        let (sketch, _) = self.overlay.as_ref()?;
        let shown = (0..sketch.levels.len()).map(|at| self.thumbnail_at(at));
        shown.collect::<Option<_>>().map(PredictionMap)
    }

    /// How far back `looks` show the photograph when they are its last units, the
    /// first of them unit `first`. `None` when no thumbnail says so.
    ///
    /// Data that was entered anywhere has levels that are all off by the same.
    /// That is the median of what the thumbnail shows less what is there, over
    /// all windows that are the photograph's. How many these are is not known
    /// before, so it is asked with the last few, and with twice as many each time.
    pub(super) fn match_from_end(
        &self,
        looks: &[McuSample],
        first: usize,
    ) -> Option<ThumbnailMatch> {
        /// Windows it is asked with at first.
        const FEW: usize = 16;

        let offs: Option<Vec<Level>> = window_starts_from_end(looks)
            .map(|at| {
                Some(difference(
                    self.thumbnail_at(first + at)?.0,
                    window_level(looks, at),
                ))
            })
            .collect();
        let offs = offs.filter(|offs| !offs.is_empty())?;
        let off_by = |windows: usize| median_level(&offs[..windows].iter().copied());
        let shown_with = |windows: usize| self.extend_backwards(looks, first, off_by(windows));
        let more = |windows: &usize| (*windows < offs.len()).then(|| windows * 2);
        let tries = std::iter::successors(Some(FEW), more);
        let tries = tries.map(|windows| shown_with(windows.min(offs.len())));
        let most = |shown: &ThumbnailMatch| shown.curve.iter().copied().fold(0.0, f32::max);
        let best = tries.max_by(|a, b| most(a).total_cmp(&most(b)))?;
        let own = best.mcus / WINDOW_MCUS;
        Some(if own > 0 { shown_with(own) } else { best })
    }

    /// How far back the evidence rises from the last of `looks`. The first of them is
    /// unit `first` of the photograph, and their levels are `off` by so much.
    ///
    /// Nothing is known of the row in front of them. What foretells a window from
    /// this side is the row below, so its last line is the one that is asked.
    fn extend_backwards(&self, looks: &[McuSample], first: usize, off: Level) -> ThumbnailMatch {
        /// What a window may tell against the photograph and be part of it. Where a
        /// picture is plain it foretells itself better than a thumbnail does, and
        /// the evidence falls all along it. In nine of ten of 716 ends no 16 windows
        /// told less than -20. In data of another photograph 16 windows told -42 as
        /// a rule, and less than -9 in all but one of a hundred.
        const IN_PLAIN: f32 = 0.4;
        /// The same when it is asked whether any of them are the photograph's. The
        /// more of it, the more do long plain ends of other pictures tell. So there
        /// is none of it where the thumbnail shows black or white, which any picture
        /// has, up to `ENDS` levels away from these.
        const IN_ANY: f32 = 0.15;
        const ENDS: f32 = 8.0;
        /// What the last windows may tell less than all, because in data of
        /// anything a few are right by chance.
        const BY_CHANCE: f32 = 3.0;

        let mut evidence = Evidence::new(true, self.row_step);
        let raised = |level: Level| -> Level {
            std::array::from_fn(|component| level[component] + off[component])
        };
        let (mut sum, mut highest) = (0.0_f32, 0.0_f32);
        let (mut passed, mut furthest) = (0.0_f32, 0.0_f32);
        let mut curve = Vec::with_capacity(looks.len() / WINDOW_MCUS);
        for at in window_starts_from_end(looks) {
            let line = bottom_row_at(looks, at);
            let window = Window {
                level: raised(window_level(looks, at)),
                top_row: RowLevel {
                    brightness: line.brightness.map(|half| half + off[0]),
                    color: [line.color[0] + off[1], line.color[1] + off[2]],
                },
            };
            let below = at + self.mcus_per_row;
            let within = (below + WINDOW_MCUS <= looks.len()).then(|| {
                let line = mean_row(looks, below, |edges| edges.top);
                let shown = self.thumbnail_at(first + below);
                let shown = shown.map_or([0.0; LEVEL_COMPONENTS], |(shown, _)| shown);
                (raised(line.level()), shown)
            });
            let told = Expectation {
                thumbnail: self.thumbnail_at(first + at),
                own_row_above: within,
                ..Expectation::default()
            };
            // At rest it tells nothing against it, and needs neither.
            let is_at_rest = evidence.levels.rests_at(window.level);
            let is_end = told
                .thumbnail
                .is_some_and(|(shown, _)| !(BLACK + ENDS..=WHITE - ENDS).contains(&shown[0]));
            let tells = evidence.add(window, &told);
            sum += tells + if is_at_rest || is_end { 0.0 } else { IN_ANY };
            highest = highest.max(sum);
            passed += tells + if is_at_rest { 0.0 } else { IN_PLAIN };
            furthest = furthest.max(passed);
            curve.push(passed);
        }
        let own = curve.iter().position(|sum| *sum >= furthest - BY_CHANCE);
        ThumbnailMatch {
            level_shift: off,
            evidence: highest,
            mcus: own.map_or(0, |own| (own + 1) * WINDOW_MCUS),
            curve,
        }
    }
}

/// What a thumbnail shows for the window from each unit of a photograph on, and how far off
/// that is taken to be.
pub(super) struct PredictionMap(Vec<(Level, Level)>);

impl PredictionMap {
    /// The same of a thumbnail that shows everything so many units further to the left.
    pub(super) fn shifted_left(&self, aside: isize) -> Self {
        let last = self.0.len().saturating_sub(1);
        let from = |unit: usize| unit.saturating_add_signed(aside).min(last);
        Self((0..self.0.len()).map(|unit| self.0[from(unit)]).collect())
    }

    /// How well it shows some windows with these `levels`, and by how much they have to be
    /// raised for that. The first of them begins with unit `first`, and each lies so many
    /// units `apart` from the next. `None` when it shows nothing there.
    ///
    /// Of the rows it says nothing, which go on from each other wherever the data belongs.
    /// So two places of the same data can be held against each other by it, and data of two
    /// pictures cannot.
    pub(super) fn fit(&self, levels: &[Level], apart: usize, first: usize) -> Option<(f32, Level)> {
        let offs = levels.iter().enumerate().map(|(window, level)| {
            let (shown, tolerance) = self.0.get(first + window * apart)?;
            Some((difference(*shown, *level), *tolerance))
        });
        let offs: Vec<(Level, Level)> = offs.collect::<Option<_>>()?;
        if offs.is_empty() {
            return None;
        }
        let raised = median_level(&offs.iter().map(|(off, _)| *off));
        let fits = offs.iter().map(|(off, tolerance)| {
            let likely = likelihood(difference(*off, raised), *tolerance);
            likely.max(MIN_LIKELIHOOD).ln()
        });
        Some((fits.sum(), raised))
    }
}

/// The levels of the windows of `looks`, from the first unit on.
pub(super) fn window_levels(looks: &[McuSample]) -> Vec<Level> {
    window_starts(looks, 0)
        .map(|at| window_level(looks, at))
        .collect()
}

/// Where the windows of `looks` begin from the last one back.
fn window_starts_from_end(looks: &[McuSample]) -> impl Iterator<Item = usize> + use<> {
    let last = looks.len();
    (1..=last / WINDOW_MCUS).map(move |windows| last - windows * WINDOW_MCUS)
}

/// Where the windows of `looks` begin from unit `from` on.
fn window_starts(looks: &[McuSample], from: usize) -> impl Iterator<Item = usize> + use<> {
    let last = looks.len().checked_sub(WINDOW_MCUS);
    let ends = last.map_or(from, |last| last + 1);
    (from..ends).step_by(WINDOW_MCUS)
}

/// The unit from which on the last few rows of `looks` say what holds as a rule.
fn recent_rows_start(looks: &[McuSample], across: usize) -> usize {
    const ROWS: usize = 6;

    looks.len().saturating_sub(ROWS * across).max(across)
}

/// How far the first line of a row of `looks` lies from the last one above it,
/// over the last few rows.
fn row_step(looks: &[McuSample], across: usize) -> Level {
    /// Fewest windows that say it.
    const LEAST_WINDOWS: usize = 8;
    /// Less counts as this much.
    const LEAST: Level = [1.0, 0.5, 0.5];

    let offs: Vec<Level> = window_starts(looks, recent_rows_start(looks, across))
        .map(|at| {
            let (upper, lower) = (
                Window::at(looks, at).top_row,
                bottom_row_at(looks, at - across),
            );
            difference(upper.level(), lower.level())
        })
        .collect();
    if offs.len() < LEAST_WINDOWS {
        return INITIAL_ROW_STEP;
    }
    std::array::from_fn(|component| {
        let mut offs: Vec<f32> = offs.iter().map(|off| off[component].abs()).collect();
        median(&mut offs).max(LEAST[component])
    })
}

/// The mean of `levels`, or `None` when there is none.
pub(super) fn mean_level(levels: &[Level]) -> Option<Level> {
    (!levels.is_empty()).then(|| mean_of_levels(levels.iter().copied()))
}

/// The same for some that there are.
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

/// The level of the window of `looks` that begins at unit `at`.
fn window_level(looks: &[McuSample], at: usize) -> Level {
    mean_of_levels(looks[at..at + WINDOW_MCUS].iter().map(|look| look.level))
}

/// The medians of the components of `levels`.
fn median_level(levels: &(impl Iterator<Item = Level> + Clone)) -> Level {
    std::array::from_fn(|component| {
        let values = levels.clone().map(|level| level[component]);
        median(&mut values.collect::<Vec<f32>>())
    })
}

/// The median of `values`, which are put out of order. Zero when there is none.
pub(super) fn median(values: &mut [f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let middle = values.len() / 2;
    *values.select_nth_unstable_by(middle, f32::total_cmp).1
}

/// A count as a number to compute with.
#[expect(
    clippy::cast_precision_loss,
    reason = "every count here is below 2^24, up to which they are exact"
)]
pub(super) fn to_f32(count: usize) -> f32 {
    count as f32
}

/// The whole part of a number that is not negative.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the callers keep it from being negative, and a cast saturates"
)]
pub(super) fn floor_to_usize(number: f32) -> usize {
    number as usize
}

/// The same for pixels.
fn pixels_to_f32(pixels: u32) -> f32 {
    to_f32(to_usize(pixels))
}

/// Units or pixels as a place in memory.
pub(super) fn to_usize(units: u32) -> usize {
    usize::try_from(units).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::ops::Range;

    use super::{
        EdgeRows, Evidence, Expectation, INITIAL_ROW_STEP, JpegHeader, LEVEL_COMPONENTS, Level,
        MID_LEVEL, McuSample, Predictor, RowLevel, Thumbnail, ThumbnailOverlay, Window, to_f32,
        to_usize,
    };
    use crate::carve::Scratch;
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
                    thumbnail: Some((grey(shown), TOLERANCE)),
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
