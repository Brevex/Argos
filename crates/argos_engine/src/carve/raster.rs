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
use super::entropy::Header;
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
    pub(super) fn decode(bytes: &[u8], header: &Header) -> Option<Self> {
        let (width, _, levels) = decode::decode_luma(bytes)?;
        let (unit_columns, unit_rows) = header.unit_size();
        Some(Self {
            width,
            levels,
            across: count(header.across()),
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
                    let left = |share: f64| 1.0 - share + LEAST_LEFT;
                    speaks += f64::from(real(WINDOW)) / 2.0 * (left(here) / left(least)).ln();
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

    /// The share of the line `y` that the one above it foretells, over a window
    /// from column `x` on: the square of their correlation, and nothing when they
    /// run against each other.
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
        // Each of these fits, for a window of bytes.
        let [mut one, mut other, mut ones, mut others, mut both] = [0_i32; 5];
        for (above, below) in above.iter().zip(below) {
            let (above, below) = (i32::from(*above), i32::from(*below));
            one += above;
            other += below;
            ones += above * above;
            others += below * below;
            both += above * below;
        }
        let pixels = i32::try_from(WINDOW).unwrap_or(i32::MAX);
        let grain = GRAIN * f64::from(pixels) * f64::from(pixels);
        let varies = f64::from(pixels * ones - one * one) + grain;
        let vary = f64::from(pixels * others - other * other) + grain;
        let common = f64::from((pixels * both - one * other).max(0));
        Some(common * common / (varies * vary))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::ops::Range;

    use super::{Header, Raster, count};
    use crate::carve::Scratch;
    use crate::finding::ByteOffset;
    use crate::fixture::images::Camera;

    /// The scene of `seed` when the camera has `moved` by so many pixels.
    fn shot(seed: u64, moved: (usize, usize)) -> Raster {
        let bytes = Camera::COMPACT.picture_moved(1024, 768, "2008:07:12 15:30:00", seed, moved);
        let (src, end) = (&mut Cursor::new(&bytes), bytes.len() as u64);
        let header = Header::read(src, ByteOffset::new(0), end, &mut Scratch::new());
        let (header, _) = header.expect("memory").expect("a header");
        assert_eq!(count(header.units()), 64 * 96);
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
