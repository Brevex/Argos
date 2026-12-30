//! Whether a picture is torn where one of its pieces ends and the next begins.
//!
//! Two photographs of one scene, taken a moment apart, have the same tones in
//! nearly the same places. What the [`evidence`](super::evidence) tells of the
//! one it tells of the other, all the more as a search takes whichever cluster
//! fits best, a few units early or late. But no hand holds a camera still to
//! the pixel. A line of pixels foretells most of the next one in its picture,
//! and little of one that lies a few pixels further along or further down.
//!
//! That takes the pixels, so the photograph is decoded up to there. It is asked
//! about the places where a search would go on, and not about all it tries. And
//! it is asked about every end of a cluster within a piece, behind which the data
//! of another photograph can lie without a fault.

use std::ops::Range;

use super::decode;
use super::entropy::JpegHeader;
use super::evidence::{count, real};

/// Pixels of a line that are compared at a time. Fewer say little, and along
/// more of them the picture changes.
const WINDOW: usize = 64;

/// Lines above a join and below it that say how alike they are there. A video
/// camera draws its lines in pairs, and only the third is of another.
const NEAR: usize = 3;

/// How much of what varies along a line is grain and rounding, as a variance. A
/// line that varies by no more than that foretells nothing.
const GRAIN: f64 = 2.0;

/// The share of a line that no other foretells, however alike they are.
const LEAST_LEFT: f64 = 0.03;

/// How bright each pixel of a photograph is, as far as its data goes.
#[derive(Debug)]
pub(super) struct Raster {
    width: usize,
    levels: Vec<u8>,
    /// Units in a row of the picture, and the pixels of one.
    across: usize,
    unit_columns: usize,
    unit_rows: usize,
    /// Units that show nothing of the photograph.
    missing: Vec<Range<usize>>,
}

impl Raster {
    /// Decodes the JPEG `bytes`, whose header is `header`. `None` when no decoder
    /// for that is here.
    pub(super) fn decode(bytes: &[u8], header: &JpegHeader) -> Option<Self> {
        let (width, _, levels) = decode::decode_luma(bytes)?;
        let (unit_columns, unit_rows) = header.mcu_size();
        Some(Self {
            width,
            levels,
            across: count(header.mcus_per_row()),
            unit_columns: count(unit_columns),
            unit_rows: count(unit_rows),
            missing: Vec::new(),
        })
    }

    /// The same for a photograph of which some units are `missing`. No line in them
    /// says anything.
    pub(super) fn without(self, missing: &[Range<usize>]) -> Self {
        Self {
            missing: missing.to_vec(),
            ..self
        }
    }

    /// How much the pixels speak against going on with `units` behind those
    /// before them.
    ///
    /// Where the first row of these units touches the one above, that foretells
    /// so much of it. The lines around there foretell so much of each other, and
    /// where that is less it says nothing: a leaf ends somewhere, and a sky is
    /// all grain. This is by how much more that leaves open, as a logarithm, and
    /// it is less than nothing where the picture goes on.
    pub(super) fn torn(&self, units: Range<usize>) -> f32 {
        /// Units that are garbled in any join but the right one: the one that
        /// goes across it, and the next.
        const GARBLED: usize = 2;

        let mut unit = units.start + GARBLED;
        let end = units.end.min(units.start + self.across);
        let mut speaks = 0.0;
        while unit < end {
            let row = unit / self.across;
            let row_end = end.min((row + 1) * self.across);
            let (y, first) = (row * self.unit_rows, row * self.across);
            let columns = (unit - first) * self.unit_columns..(row_end - first) * self.unit_columns;
            let columns = columns.start..columns.end.min(self.width);
            for x in columns.clone().step_by(WINDOW) {
                if x + WINDOW > columns.end {
                    break;
                }
                let next = first + self.across + (x + WINDOW).div_ceil(self.unit_columns);
                let near = (1..=NEAR).flat_map(|off| [y.checked_sub(off), Some(y + off)]);
                // Where the rows of units above and below meet the next ones.
                let rows = [
                    y.checked_sub(self.unit_rows),
                    (next <= units.end).then_some(y + self.unit_rows),
                ];
                let around = near.chain(rows).flatten();
                let around = around.filter_map(|y| self.foretold(x, y));
                let least = around.fold(1.0, f64::min);
                if let Some(here) = self.foretold(x, y) {
                    speaks += foretells_less(here, least, WINDOW);
                }
            }
            unit = row_end;
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "of a logarithm no such digit counts"
        )]
        let speaks = speaks as f32;
        speaks
    }

    /// How much the pixels speak for each column of units to be the one that the first of
    /// the last `units` in front of `end` belongs in.
    ///
    /// A picture that is drawn with its rows cut at the wrong unit goes on across the edges
    /// of the drawing, and not at its own.
    pub(super) fn columns(&self, units: usize, end: usize) -> Vec<f32> {
        let seams = self.seams(end.saturating_sub(units)..end);
        // The column that it was drawn in, but for whole rows.
        let drawn = end + units * (self.across - 1);
        let last = |first: usize| (drawn + self.across - first - 1) % self.across;
        (0..self.across).map(|first| seams[last(first)]).collect()
    }

    /// How much the pixels speak against going on from a unit to the one behind it, for
    /// each column of units in the rows that lie in `units` as a whole. The last unit
    /// of a row goes on with the first of the next.
    ///
    /// It is the same as [`Raster::torn`] asks, of columns of pixels.
    fn seams(&self, units: Range<usize>) -> Vec<f32> {
        /// Lines that are compared at a time.
        const LINES: usize = 32;

        let rows = units.start.div_ceil(self.across)..units.end / self.across;
        let at_once = (LINES / self.unit_rows).max(1);
        let last = self.unit_columns - 1;
        let mut seams = vec![0.0; self.across];
        for (column, seam) in seams.iter_mut().enumerate() {
            let mut speaks = 0.0;
            for first in rows.clone().step_by(at_once) {
                let of_rows = |row: usize| row * self.across + column;
                let shown = (first..first + at_once).map(of_rows);
                if shown.clone().any(|unit| unit + 1 >= units.end) {
                    break;
                }
                // How much of a column of pixels, `x` behind the left edge of these units, the
                // one before it foretells.
                let foretold = |x: usize| {
                    let pairs = shown.clone().flat_map(|unit| {
                        let lines = 0..self.unit_rows;
                        lines.map(move |y| (self.level(unit, x - 1, y), self.level(unit, x, y)))
                    });
                    share(pairs)
                };
                let here = foretold(last + 1);
                let near = [last - 1, last, last + 2, last + 3].map(foretold);
                speaks += foretells_less(here, near.into_iter().fold(1.0, f64::min), LINES);
            }
            #[expect(
                clippy::cast_possible_truncation,
                reason = "of a logarithm no such digit counts"
            )]
            let speaks = speaks as f32;
            *seam = speaks;
        }
        seams
    }

    /// The pixel that lies `x` columns and `y` lines behind the first one of `unit`. Those
    /// behind its last column are in the unit behind it.
    fn level(&self, unit: usize, x: usize, y: usize) -> u8 {
        let (unit, x) = (unit + x / self.unit_columns, x % self.unit_columns);
        let (row, column) = (unit / self.across, unit % self.across);
        let line = row * self.unit_rows + y;
        let at = line * self.width + column * self.unit_columns + x;
        self.levels.get(at).copied().unwrap_or(0)
    }

    /// The share of the line `y` that the one above it foretells, over a window
    /// from column `x` on.
    fn foretold(&self, x: usize, y: usize) -> Option<f64> {
        let line = |y: usize| {
            let row = y / self.unit_rows * self.across;
            let units = row + x / self.unit_columns..row + (x + WINDOW).div_ceil(self.unit_columns);
            let mut missing = self.missing.iter();
            if missing.any(|gone| gone.start < units.end && units.start < gone.end) {
                return None;
            }
            self.levels
                .get(y * self.width + x..)?
                .first_chunk::<WINDOW>()
        };
        let (above, below) = (line(y.checked_sub(1)?)?, line(y)?);
        Some(share(above.iter().copied().zip(below.iter().copied())))
    }
}

/// How much more a line leaves open that `here` tells its share of, than the one
/// of which the least is told around there does. Both have so many `pixels`.
fn foretells_less(here: f64, least: f64, pixels: usize) -> f64 {
    let left = |share: f64| 1.0 - share + LEAST_LEFT;
    f64::from(real(pixels)) / 2.0 * (left(here) / left(least)).ln()
}

/// The share that one of two lines foretells of the other, whose pixels these are: the
/// square of their correlation, and nothing when they run against each other.
fn share(pixels: impl Iterator<Item = (u8, u8)>) -> f64 {
    // Each of these fits, for a window of bytes.
    let [
        mut one,
        mut other,
        mut ones,
        mut others,
        mut both,
        mut pairs,
    ] = [0_i32; 6];
    for (first, second) in pixels {
        let (first, second) = (i32::from(first), i32::from(second));
        one += first;
        other += second;
        ones += first * first;
        others += second * second;
        both += first * second;
        pairs += 1;
    }
    let grain = GRAIN * f64::from(pairs) * f64::from(pairs);
    let varies = f64::from(pairs * ones - one * one) + grain;
    let vary = f64::from(pairs * others - other * other) + grain;
    let common = f64::from((pairs * both - one * other).max(0));
    common * common / (varies * vary)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::ops::Range;

    use super::{JpegHeader, Raster, count};
    use crate::carve::Scratch;
    use crate::finding::ByteOffset;
    use crate::fixture::images::Camera;

    /// The scene of `seed` when the camera has `moved` by so many pixels.
    fn shot(seed: u64, moved: (usize, usize)) -> Raster {
        let bytes = Camera::COMPACT.picture_moved(1024, 768, "2008:07:12 15:30:00", seed, moved);
        let (src, end) = (&mut Cursor::new(&bytes), bytes.len() as u64);
        let header = JpegHeader::read(src, ByteOffset::new(0), end, &mut Scratch::new());
        let (header, _) = header.expect("memory").expect("a header");
        assert_eq!(count(header.mcu_count()), 64 * 96);
        Raster::decode(&bytes, &header).expect("a picture")
    }

    /// `first` up to `unit`, and `second` from there on.
    fn joined(first: &Raster, second: &Raster, unit: usize) -> Raster {
        let at = |pixel: usize| {
            let (x, y) = (pixel % first.width, pixel / first.width);
            y / first.unit_rows * first.across + x / first.unit_columns
        };
        let levels = first.levels.iter().zip(&second.levels).enumerate();
        let levels =
            levels.map(|(pixel, (one, other))| if at(pixel) < unit { *one } else { *other });
        Raster {
            levels: levels.collect(),
            missing: Vec::new(),
            ..*first
        }
    }

    /// Places in every part of a row between two rows of units, each with as many
    /// units behind it as a search looks at.
    fn places(rows: Range<usize>) -> impl Iterator<Item = Range<usize>> {
        let units = (rows.start * 64..rows.end * 64).step_by(97);
        units.map(|unit| unit..unit + 512)
    }

    /// The camera moved by two pixels at the least. That is a fifth of a percent
    /// of the picture, and its thumbnail shows no difference.
    #[test]
    fn a_picture_with_texture_goes_on_as_itself_and_as_no_other_shot() {
        let own = shot(0x5C0E_0000, (0, 0));
        // Below its horizon.
        for units in places(42..88) {
            let itself = own.torn(units.clone());
            assert!(itself < -60.0, "{units:?}: {itself}");
        }
        for moved in [(2, 0), (0, 2), (6, 4), (20, 9)] {
            let other = shot(0x5C0E_0000, moved);
            for units in places(42..88) {
                let speaks = joined(&own, &other, units.start).torn(units.clone());
                assert!(speaks > 60.0, "{moved:?}, {units:?}: {speaks}");
            }
        }
    }

    /// What is all noise is as much so in any picture.
    #[test]
    fn a_plain_sky_says_nothing_of_either() {
        let [own, other] = [(0, 0), (6, 4)].map(|moved| shot(0x5C0E_0000, moved));
        for units in places(2..37) {
            for picture in [&own, &joined(&own, &other, units.start)] {
                let speaks = picture.torn(units.clone());
                assert!(speaks.abs() < 30.0, "{units:?}: {speaks}");
            }
        }
    }

    /// A picture that was drawn larger than it was taken repeats its lines, and
    /// where a new one begins it is less like the one above than others are.
    #[test]
    fn lines_that_come_in_threes_do_not_speak_against_a_picture() {
        let mut drawn = shot(0x5C0E_0000, (0, 0));
        let lines = drawn.levels.chunks(drawn.width);
        let larger = lines.flat_map(|line| [line; 3]).take(768);
        drawn.levels = larger.flatten().copied().collect();
        for units in places(2..88) {
            let speaks = drawn.torn(units.clone());
            assert!(speaks < 10.0, "{units:?}: {speaks}");
        }
    }
}
