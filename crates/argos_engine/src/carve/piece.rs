//! Where in the data of a medium the pieces of photographs begin and end.
//!
//! Pieces of several photographs can lie right behind each other, and the data goes on
//! from one to the next without a fault. What tells them apart is the picture. Each row of
//! that goes on from the one above it, which says how many units a row has ([`across_of`])
//! and which units show it ([`shown_in`]). At the ends of the clusters the pixels say
//! whether it goes on there ([`Border`]).
//!
//! What some data ends with is known sooner than what it begins with. So the last piece of
//! it is taken first, and then the one in front of that ([`from_the_end`]).

use std::iter;
use std::ops::Range;

use super::compose::{Entered, Units};
use super::entropy::{DcValues, JpegHeader, Level, MID_LEVEL, RowLevel};
use super::evidence::{McuSample, mean_level};
use super::join::{self, MIN_SURE_ROW_EVIDENCE, Photograph};
use super::raster::Raster;
use super::{ClusterGrids, SECTOR_BYTES, Scratch, median};

/// Bytes of some data that are read at a time, its last ones. No piece of a photograph
/// is longer.
const READ_BYTES: u64 = 16 * 1024 * 1024;

/// Bytes in which a decoder that is let in at the beginning of some data finds where a
/// unit begins. In 226 of 228 ends it took no more than two sectors.
const ENTERED: u64 = 3 * SECTOR_BYTES as u64;

/// Units that are asked at the most how wide their picture is.
pub(super) const MOST_ASKED: usize = 1 << 15;

/// Takes the data in `range` of the medium apart from its end on. An image ends there when
/// it `is_end`.
///
/// `last_of` is asked of some bytes, of where on the medium they lie and of whether they are
/// the end of an image. It says where the last piece in them begins, and what is to be
/// kept of that. When nothing says what the last of them is, it is where that begins, and
/// `None` when they are no data of an image. What lies in front of there comes next, as
/// long as `read` gives any.
pub(super) fn from_the_end<S, T>(
    search: &mut S,
    range: Range<u64>,
    is_end: bool,
    grids: &ClusterGrids,
    read: impl Fn(&mut S, Range<u64>) -> Option<Vec<u8>>,
    last_of: impl Fn(&mut S, u64, &[u8], bool) -> Option<(u64, Option<T>)>,
) -> Vec<T> {
    let Range { start, mut end } = range;
    let mut is_end = is_end;
    let mut pieces = Vec::new();
    loop {
        // What the decoder got to in front of a fault is something else's from the last
        // end of a cluster on.
        if !is_end {
            end = end_of(grids, end);
        }
        let from = start.max(end.saturating_sub(READ_BYTES));
        let bytes = (from < end).then(|| read(search, from..end)).flatten();
        let Some(bytes) = bytes else {
            return pieces;
        };
        let written = last_written(&bytes, from);
        let begins = if written.end < bytes.len() {
            from + written.end as u64
        } else {
            let at = from + written.start as u64;
            let last = last_of(search, at, &bytes[written], is_end);
            let (begins, piece) = last.unwrap_or((at, None));
            pieces.extend(piece);
            begins
        };
        is_end = false;
        // Nothing is looked at twice.
        end = begins.min(end - 1);
    }
}

/// Where data ends that goes on as something else's up to the byte `at` of the medium: at the
/// last end of a cluster in front of there.
///
/// Clusters of two volumes can end a sector apart, and nothing tells those two ends from each
/// other. So it is the first one near there.
fn end_of(grids: &ClusterGrids, at: u64) -> u64 {
    let last = grids.floor(at);
    let before = |end: &u64| Some(grids.floor(end.checked_sub(1)?));
    let near = iter::successors(Some(last), before);
    let near = near.take_while(|end| last - end < ENTERED);
    near.last().unwrap_or(last)
}

/// How much the row above tells at the least within a picture for the one below it.
///
/// It told less at one of 1,600 ends of clusters there, and at 175 of 177 where the decoder went
/// over from the data of a photograph to other data, or back. The pixels say it at the other
/// two, but not at 39 of these.
const LEAST_TOLD: f32 = 4.0;

/// The end of a cluster at which data may begin to be a photograph's.
pub(super) struct Border {
    /// Which byte of the data it is.
    pub(super) at: usize,
    /// Units behind it.
    pub(super) own: usize,
    /// How much the pixels speak against going on there.
    pub(super) torn: f32,
}

impl Border {
    /// Those in `back`, from the last one on at which something else ends.
    ///
    /// The last unit of `back` is the one in front of unit `total` of a picture as wide as
    /// `photograph`, and `raster` shows it there.
    pub(super) fn all(
        photograph: &Photograph,
        back: &Entered<'_>,
        raster: &Raster,
        total: usize,
    ) -> Option<Vec<Self>> {
        let (units, grids) = (&back.units, photograph.grids());
        let entered = back.begins_at()?;
        let first = grids.floor(entered);
        let borders = Self::ends(grids, back)?.map(|(at, own)| Self {
            at,
            own,
            torn: raster.discontinuity(total - own..total),
        });
        let mut borders: Vec<Self> = borders.collect();
        // What was entered anywhere but at the beginning of a cluster begins with other
        // data as a rule, which decodes for some sectors by chance. In an image with
        // markers it is entered at the first of them.
        let is_at_one = entered - first < ENTERED || photograph.header().restart_interval() > 0;
        if !is_at_one && borders.len() > 1 && !Self::goes_on(&borders, 1) {
            borders.drain(..1);
        }
        // Where the picture is torn something else ends.
        let is_torn = |border: &Self| {
            let goes_on = || photograph.row_evidence(&units.looks, units.len() - border.own);
            join::is_discontinuous(border.torn, goes_on)
        };
        if let Some(last) = borders.iter().rposition(is_torn) {
            borders.drain(..last);
        }
        Some(borders)
    }

    /// The ends of clusters in `back`, from the last one in front of its units on: which byte
    /// of the data each is, and how many units come behind it.
    fn ends<'b>(
        grids: &'b ClusterGrids,
        back: &'b Entered<'_>,
    ) -> Option<impl Iterator<Item = (usize, usize)> + use<'b>> {
        let first = grids.floor(back.begins_at()?);
        let ends = iter::successors(Some(first), |end| Some(grids.next(*end)));
        let ends = ends.map_while(|end| usize::try_from(end.saturating_sub(back.start)).ok());
        let ends = ends.map(|at| (at, back.units.behind(at.saturating_sub(back.from))));
        Some(ends.take_while(|(_, own)| *own > 0))
    }

    /// Where on the medium the picture begins that the last `own` units of `back` are of, when
    /// they go on from those in front of them. `None` when the row above does not say it.
    ///
    /// That is the last end of a cluster in front of them at which this row tells nothing.
    pub(super) fn goes_back(
        photograph: &Photograph,
        back: &Entered<'_>,
        own: usize,
    ) -> Option<u64> {
        let units = &back.units;
        let tells =
            |own: usize| told_by_row(photograph, &units.looks, units.len().saturating_sub(own));
        tells(own).filter(|tells| *tells >= MIN_SURE_ROW_EVIDENCE)?;
        let ends = Self::ends(photograph.grids(), back)?;
        let ends: Vec<(usize, usize)> = ends.take_while(|(_, behind)| *behind > own).collect();
        let is_first = |behind: usize| tells(behind).is_none_or(|tells| tells < LEAST_TOLD);
        let first = ends.iter().rev().find(|(_, behind)| is_first(*behind));
        let at = first.map_or_else(|| back.begin_of(0), |(at, _)| *at);
        Some(back.start + at as u64)
    }

    /// The byte from which on data is a photograph's when the first of `borders` is the
    /// one where that begins.
    ///
    /// Clusters of two volumes can end a sector apart, and nothing tells those two ends
    /// from each other. So it is the last one near there.
    pub(super) fn begin(borders: &[Self]) -> Option<usize> {
        let first = borders.first()?.at;
        let near = borders.iter().map(|border| border.at);
        near.take_while(|at| ((at - first) as u64) < ENTERED).last()
    }

    /// The units of `back` from the first of its `borders` on, and where on the medium that
    /// lies. They are read with `header`, and an image ends with them when they say `is_end`.
    pub(super) fn cut<'b>(
        borders: &[Self],
        header: &JpegHeader,
        back: &Entered<'b>,
        is_end: bool,
        scratch: &mut Scratch,
    ) -> Option<(u64, Entered<'b>)> {
        let (at, start) = (Self::begin(borders)?, back.start);
        // Behind a border the first units are garbled, until the decoder is in step.
        let piece = Entered::up_to_the_end(header, start, back.bytes, at, is_end, scratch)?;
        let begins = start.saturating_add(at as u64).min(piece.begins_at()?);
        Some((begins, piece))
    }

    /// Whether the row above tells nothing for the one below it, among `units` of which there
    /// are a whole row in front of it.
    ///
    /// Where a plain picture meets another one the pixels say nothing. But the lines at
    /// which its rows touch do so for each of them.
    pub(super) fn is_silent(&self, photograph: &Photograph, units: &Units) -> bool {
        let tells = told_by_row(photograph, &units.looks, units.len() - self.own);
        tells.is_some_and(|tells| tells < LEAST_TOLD)
    }

    /// Whether the picture goes on at the one of `borders` at `index`.
    ///
    /// The pixels say less than nothing at any end of a cluster within a picture, and
    /// more so where it has more texture. So they are held against what they say at the
    /// next few.
    pub(super) fn goes_on(borders: &[Self], index: usize) -> bool {
        /// The share of it that they say where the picture goes on, at the least. They
        /// do so at 97 of 100 ends of clusters within a photograph, and did at one of
        /// 198 borders with data of another photograph in front of them. That one lay in
        /// a plain picture.
        const SHARE: f32 = 0.3;
        const NEXT: usize = 4;

        let next = borders.iter().skip(index + 1).take(NEXT);
        let mut next: Vec<f32> = next.map(|border| border.torn).collect();
        let usual = median(&mut next).min(0.0);
        (borders.get(index)).is_some_and(|border| border.torn < SHARE * usual)
    }
}

/// How much the row above tells for the picture that `looks` show to go on behind the first
/// `front` of them. `None` when these are less than a row, or too few come behind them.
fn told_by_row(photograph: &Photograph, looks: &[McuSample], front: usize) -> Option<f32> {
    /// Rows in front that say how much one tells of the next. All of them say the same.
    const ROWS: usize = 4;

    let across = photograph.mcus_per_row();
    let is_told = front >= across && looks.len() >= front + WINDOW;
    let known = front.min(ROWS * across);
    is_told.then(|| photograph.row_evidence(&looks[front - known..], known))
}

/// The last of `bytes`, which lie at `start` of the medium, that have no sector of zeroes
/// among them. A decoder goes on through one, but no image has it in its data.
fn last_written(bytes: &[u8], start: u64) -> Range<usize> {
    let into = usize::try_from(start % SECTOR_BYTES as u64).unwrap_or(0);
    let first = (SECTOR_BYTES - into) % SECTOR_BYTES;
    let sectors = bytes.get(first..).unwrap_or_default();
    let (sectors, rest) = sectors.as_chunks::<SECTOR_BYTES>();
    let is_written = |sector: &[u8; SECTOR_BYTES]| sector.iter().any(|byte| *byte != 0);
    let end = |sectors: usize| first + sectors * SECTOR_BYTES;
    let (last, behind) = if rest.iter().any(|byte| *byte != 0) {
        (sectors.len(), bytes.len())
    } else {
        let last = sectors.iter().rposition(is_written);
        let last = last.map_or(0, |last| last + 1);
        (last, end(last))
    };
    let blank = sectors[..last]
        .iter()
        .rposition(|sector| !is_written(sector));
    blank.map_or(0, |blank| end(blank + 1))..behind.min(bytes.len())
}

/// The DC values from which `units` go on as a picture that is neither darker than black nor
/// brighter than white. The first of them that cannot be of one picture with the others are
/// left out.
///
/// Its brightness is the middle of what leaves it so, and its colours are none on the whole.
/// Behind a restart marker the data says it itself.
pub(super) fn values_of(header: &JpegHeader, units: &mut Units) -> Option<DcValues> {
    if header.restart_interval() > 0 {
        return Some(DcValues::default());
    }
    let (unfit, room) = header.dc_shift_range(&units.spreads)?;
    units.cut(unfit);
    let levels: Vec<_> = units.looks.iter().map(|look| look.level).collect();
    let (level, steps) = (mean_level(&levels)?, header.level_per_dc_step());
    let mut values = units.first().dc_values();
    for (component, (least, most)) in room.into_iter().enumerate() {
        let raised = if component == 0 {
            least.midpoint(most)
        } else if steps[component] > 0.0 {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "a few thousand steps at the most"
            )]
            let raised = ((MID_LEVEL - level[component]) / steps[component]).round() as i32;
            raised.clamp(least, most)
        } else {
            0
        };
        values[component] = values[component].wrapping_add(raised);
    }
    Some(values)
}

/// How many units a row of the picture has that the last of `looks` show: `most` at the
/// most. `None` when nothing says it.
///
/// The first line of a unit goes on from the last line of the one above it, and that is as
/// many units before. With any other width it goes on from it no better than it does from
/// its own unit.
///
/// The last twentieth of a photograph said it right for all of 94 cameras, and with the
/// quantizers of another one in all of 264 cases.
pub(super) fn across_of(looks: &[McuSample], most: usize) -> Option<usize> {
    /// Units that are asked, at first and at the most. They double in between.
    const FIRST: usize = 512;
    const MOST: usize = MOST_ASKED;
    /// The narrowest picture, and how much more than any other width the right one tells.
    const LEAST_ACROSS: usize = 8;
    const MARGIN: f32 = 20.0;

    let lines = Lines::of(&looks[looks.len().saturating_sub(MOST)..]);
    let mut asked = FIRST;
    loop {
        let windows = (asked / WINDOW).min(lines.own.len());
        let (mut best, mut second) = ((0.0, None), 0.0);
        for across in LEAST_ACROSS..=most.min(windows * WINDOW / 2) {
            // Data that is of no such picture tells against every width.
            let tells = lines.tell_of(across).take(windows);
            let tells: f32 = tells.map(|told| told.max(0.0)).sum();
            if tells > best.0 {
                second = best.0;
                best = (tells, Some(across));
            } else if tells > second {
                second = tells;
            }
        }
        if best.0 >= second + MARGIN {
            return best.1;
        }
        if windows * WINDOW < asked || asked >= MOST {
            return None;
        }
        asked *= 2;
    }
}

/// Which of `looks` show a picture with `across` units in a row, the last ones that do, and
/// how much they tell for it.
///
/// Data of another width, or that was written with other tables, tells against it wherever
/// it has any detail.
pub(super) fn shown_in(looks: &[McuSample], across: usize) -> (Range<usize>, f32) {
    /// How much a window of a picture tells against its width at the most, on the whole.
    const ORDINARY: f32 = 16.0;
    /// How much has to tell against it for the picture to end: what a row of others does.
    const ENOUGH: f32 = 100.0;

    let lines = Lines::of(looks);
    let (mut sum, mut from) = (0.0_f32, 0);
    let (mut most, mut windows) = (0.0, 0..0);
    for (window, told) in lines.tell_of(across).enumerate() {
        if sum <= 0.0 {
            (sum, from) = (0.0, window);
        }
        sum += told + ORDINARY;
        if sum > most {
            (most, windows) = (sum, from..window + 1);
        } else if most > ENOUGH && sum < most - ENOUGH {
            break;
        }
    }
    // The first row has none above it to be held against.
    let last = looks.len() - windows.start * WINDOW;
    let first = looks.len() - windows.end * WINDOW;
    let is_first = windows.end == lines.tell_of(across).count();
    let shown = if is_first { 0 } else { first }..last;
    (shown, most)
}

/// Units whose lines are compared together.
pub(super) const WINDOW: usize = 32;

/// How far apart two lines are that touch, as a logarithm.
pub(super) const APART: f32 = 9.0;

/// The lines at which units touch those above and below them, each in two halves.
struct Lines {
    upper: Vec<[f32; 2]>,
    lower: Vec<[f32; 2]>,
    /// For each window, from the last one on, how far the first lines of its units are from
    /// the levels of these.
    own: Vec<f32>,
}

impl Lines {
    fn of(looks: &[McuSample]) -> Self {
        let upper = looks.iter().map(|look| look.edge_rows.top.brightness);
        let upper: Vec<[f32; 2]> = upper.collect();
        let levels: Vec<[f32; 2]> = looks.iter().map(|look| [look.level[0]; 2]).collect();
        let windows = upper.rchunks_exact(WINDOW);
        Self {
            own: windows
                .zip(levels.rchunks_exact(WINDOW))
                .map(|(upper, own)| apart(upper, own))
                .collect(),
            lower: looks
                .iter()
                .map(|look| look.edge_rows.bottom.brightness)
                .collect(),
            upper,
        }
    }

    /// How much each window tells for a picture with `across` units in a row, from the last
    /// one on: by how much better the first line of a unit goes on from the unit so many
    /// before it than from the level of its own.
    fn tell_of(&self, across: usize) -> impl Iterator<Item = f32> {
        let above = &self.lower[..self.lower.len().saturating_sub(across)];
        let windows = self.upper.rchunks_exact(WINDOW);
        let windows = windows.zip(above.rchunks_exact(WINDOW)).zip(&self.own);
        windows.map(|((upper, above), own)| 0.5 * (own - apart(upper, above)))
    }
}

/// How much the lines tell for `below` to go on from `above` when so many units are `gone`
/// between the two, and by how much the levels of the first have to be raised for that. `None`
/// when none of them lies under one of the others, which are as many `across`.
pub(super) fn goes_on(
    above: &[McuSample],
    below: &[McuSample],
    across: usize,
    gone: usize,
) -> Option<(f32, Level)> {
    let touching = above.get((above.len() + gone).checked_sub(across)?..)?;
    let pairs: Vec<(RowLevel, &McuSample)> = (touching.iter().map(|look| look.edge_rows.bottom))
        .zip(below)
        .collect();
    if pairs.is_empty() {
        return None;
    }
    let off = |of: fn(&RowLevel) -> [f32; 2]| {
        let offs = pairs.iter().map(|(lower, look)| {
            let (lower, upper) = (of(lower), of(&look.edge_rows.top));
            [lower[0] - upper[0], lower[1] - upper[1]]
        });
        offs.collect::<Vec<[f32; 2]>>()
    };
    let brighter = median(off(|edge| edge.brightness).as_flattened_mut());
    let colours = off(|edge| edge.color);
    let colour = |of: usize| median(&mut colours.iter().map(|off| off[of]).collect::<Vec<f32>>());

    let lines = pairs.iter().map(|(_, look)| look.edge_rows.top.brightness);
    let own = pairs.iter().map(|(_, look)| [look.level[0]; 2]);
    let others = pairs.iter();
    let others = others.map(|(lower, _)| lower.brightness.map(|half| half - brighter));
    let (lines, own): (Vec<[f32; 2]>, Vec<[f32; 2]>) = lines.zip(own).unzip();
    let others: Vec<[f32; 2]> = others.collect();
    let windows = lines.chunks(WINDOW).zip(own.chunks(WINDOW));
    let windows = windows.zip(others.chunks(WINDOW));
    let tells = windows.map(|((lines, own), others)| apart(lines, own) - apart(lines, others));
    Some((0.5 * tells.sum::<f32>(), [brighter, colour(0), colour(1)]))
}

/// How far each of `lines`, those of a window, is from the one of `others` at the same place,
/// all together: the logarithms of a distribution that has some far off.
fn apart(lines: &[[f32; 2]], others: &[[f32; 2]]) -> f32 {
    /// What a distance that is larger is taken for, so that a product of eight is a number.
    const FURTHEST: f32 = 1.0e4;

    // One logarithm of a product takes the time of many products.
    let mut products = [1.0_f32; 8];
    for (lines, others) in lines.chunks(4).zip(others.chunks(4)) {
        let pairs = lines.as_flattened().iter().zip(others.as_flattened());
        for (product, (line, other)) in products.iter_mut().zip(pairs) {
            let off = line - other;
            *product *= 1.0 + (off * off / APART).min(FURTHEST);
        }
    }
    products.iter().map(|product| product.ln()).sum()
}
