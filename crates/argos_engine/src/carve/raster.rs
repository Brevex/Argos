//! Images decoded to pixels: for triage, for previews, and for what the
//! thumbnail of a photograph says of the photograph itself.
//!
//! Whether a picture is torn where one of its pieces ends and the next begins.
//!
//! Two photographs of one scene, taken a moment apart, have the same tones in
//! nearly the same places. What the `evidence` tells of the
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

use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use super::entropy::JpegHeader;
use super::evidence::{to_f32, to_usize};
use crate::finding::{Format, PixelImage};

/// Largest image this module decodes. Its bytes and its pixels are in memory at
/// once, so the bound keeps a medium from choosing an allocation
/// (`A-BOUNDED-ALLOC`). Far above any photograph.
pub const MAX_DECODE_BYTES: usize = 64 * 1024 * 1024;

/// Largest pixel count [`decode_rgba`] decodes, above every consumer sensor.
///
/// At four bytes per pixel that is 256 MiB, and a progressive frame holds up to
/// 384 MiB of coefficients besides.
pub const MAX_RGBA_PIXELS: u64 = 64 * 1024 * 1024;

/// Longest edge either decoder accepts, twice the widest consumer sensor. The
/// decoders apply this one themselves while they parse the header.
const MAX_FRAME_EDGE: usize = 32768;

/// Decodes a validated artifact to RGBA pixels.
///
/// `None` when the bytes do not decode, or when the frame is empty or exceeds
/// [`MAX_RGBA_PIXELS`]. Such an artifact is reported without a label.
///
/// The frame is checked before the decoder runs, because a decoder allocates
/// what its header asks for: a PNG of one kilobyte declaring 65,535 x 65,535 at
/// sixteen bits asks for 34 GB, and a refused allocation ends the process
/// (`A-BOUNDED-ALLOC`, `A-UNTRUSTED-ONDISK`).
#[must_use]
pub fn decode_rgba(format: Format, bytes: &[u8]) -> Option<PixelImage> {
    if bytes.len() > MAX_DECODE_BYTES {
        return None;
    }
    let (width, height, rgba) = match format {
        Format::Jpeg => jpeg_rgba(bytes)?,
        Format::Png => png_rgba(bytes)?,
    };
    // A plane that does not match its own header comes from hostile input.
    let pixels = u64::from(width) * u64::from(height);
    (rgba.len() as u64 == pixels * PixelImage::BYTES_PER_PIXEL as u64)
        .then(|| PixelImage::new(width, height, rgba))
}

/// How many rows of `image`, decoded by [`decode_rgba`], its bytes held.
///
/// A JPEG that lost its end still decodes to its whole frame. The decoder fills
/// the rows it has no data for in all four channels, and a JPEG has no
/// transparency of its own, so the alpha tells them.
pub(crate) fn rows_held(format: Format, image: &PixelImage) -> u32 {
    let row_bytes = image.width() as usize * PixelImage::BYTES_PER_PIXEL;
    let rows = image.rgba().chunks_exact(row_bytes);
    let held = rows.take_while(|row| format != Format::Jpeg || row[3] == u8::MAX);
    u32::try_from(held.count()).unwrap_or(image.height())
}

/// The frame dimensions `bytes` declares, without decoding a pixel of it, on
/// the same terms as [`decode_rgba`]. The two differ only for an image whose
/// header is whole and whose data is not.
#[must_use]
pub fn dimensions(format: Format, bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() > MAX_DECODE_BYTES {
        return None;
    }
    match format {
        Format::Jpeg => jpeg_frame(&mut jpeg_decoder(bytes)),
        Format::Png => png_frame(&mut png_decoder(bytes)),
    }
}

/// A frame as a decoder states it, or `None` when it is empty or exceeds
/// [`MAX_RGBA_PIXELS`].
fn checked_frame((width, height): (usize, usize)) -> Option<(u32, u32)> {
    let (width, height) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    let pixels = u64::from(width).checked_mul(u64::from(height))?;
    (1..=MAX_RGBA_PIXELS)
        .contains(&pixels)
        .then_some((width, height))
}

/// Decodes a JPEG to interleaved RGBA.
fn jpeg_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = jpeg_decoder(bytes);
    let (width, height) = jpeg_frame(&mut decoder)?;
    let rgba = decoder.decode().ok()?;
    Some((width, height, rgba))
}

/// A decoder with this module's bounds. Not strict: these images passed their
/// validation, and pixels from a damaged one are better than none.
fn jpeg_decoder(bytes: &[u8]) -> JpegDecoder<std::io::Cursor<&[u8]>> {
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(MAX_FRAME_EDGE)
        .set_max_height(MAX_FRAME_EDGE);
    JpegDecoder::new_with_options(std::io::Cursor::new(bytes), options)
}

/// The frame `decoder` declares, checked before anything is allocated for it.
/// Leaves the decoder ready to decode.
fn jpeg_frame(decoder: &mut JpegDecoder<std::io::Cursor<&[u8]>>) -> Option<(u32, u32)> {
    decoder.decode_headers().ok()?;
    checked_frame(decoder.dimensions()?)
}

/// A PNG decoder over `bytes`, bounded the way this module bounds every decode.
fn png_decoder(bytes: &[u8]) -> zune_png::PngDecoder<std::io::Cursor<&[u8]>> {
    use zune_png::zune_core::options::DecoderOptions as PngOptions;

    let options = PngOptions::default()
        .set_max_width(MAX_FRAME_EDGE)
        .set_max_height(MAX_FRAME_EDGE);
    zune_png::PngDecoder::new_with_options(std::io::Cursor::new(bytes), options)
}

/// The frame `decoder` declares, checked before anything is allocated for it.
/// Leaves the decoder ready to decode.
fn png_frame(decoder: &mut zune_png::PngDecoder<std::io::Cursor<&[u8]>>) -> Option<(u32, u32)> {
    decoder.decode_headers().ok()?;
    checked_frame(decoder.dimensions()?)
}

/// Decodes a PNG and expands whatever colorspace it stored to RGBA.
fn png_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    use zune_png::zune_core::bit_depth::BitDepth;
    use zune_png::zune_core::colorspace::ColorSpace as PngColor;

    let mut decoder = png_decoder(bytes);
    let (frame_width, frame_height) = png_frame(&mut decoder)?;
    let (width, height) = (frame_width as usize, frame_height as usize);

    let samples = decoder.decode_raw().ok()?;
    let depth = decoder.depth()?;
    let color = decoder.colorspace()?;

    // 16-bit samples arrive as big-endian pairs, whose high byte is the tone.
    let samples: Vec<u8> = match depth {
        BitDepth::Sixteen => samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair[0])
            .collect(),
        _ => samples,
    };

    let pixels = width.checked_mul(height)?;
    let channels = match color {
        PngColor::Luma => 1,
        PngColor::LumaA => 2,
        PngColor::RGB => 3,
        PngColor::RGBA => 4,
        _ => return None,
    };
    if samples.len() != pixels.checked_mul(channels)? {
        return None;
    }

    let mut rgba = Vec::with_capacity(pixels.checked_mul(PixelImage::BYTES_PER_PIXEL)?);
    match channels {
        1 => {
            for luma in &samples {
                rgba.extend_from_slice(&[*luma, *luma, *luma, u8::MAX]);
            }
        }
        2 => {
            for pair in samples.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[pair[0], pair[0], pair[0], pair[1]]);
            }
        }
        3 => {
            for rgb in samples.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], u8::MAX]);
            }
        }
        _ => rgba.extend_from_slice(&samples),
    }
    Some((frame_width, frame_height, rgba))
}

/// Decodes the brightness of a JPEG alone, a byte to a pixel in rows, with its
/// width and its height. What the data no longer reaches is of one brightness.
///
/// `None` on the same terms as [`decode_rgba`], and for a JPEG whose components
/// are no brightness and two colours.
#[must_use]
pub(super) fn decode_luma(bytes: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    if bytes.len() > MAX_DECODE_BYTES {
        return None;
    }
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::Luma)
        .set_max_width(MAX_FRAME_EDGE)
        .set_max_height(MAX_FRAME_EDGE);
    let mut decoder = JpegDecoder::new_with_options(std::io::Cursor::new(bytes), options);
    jpeg_frame(&mut decoder)?;
    let (width, height) = decoder.dimensions()?;
    let levels = decoder.decode().ok()?;
    (levels.len() == width * height).then_some((width, height, levels))
}

/// Most pixels [`decode_ycbcr`] decodes: fifty times those of a thumbnail as
/// cameras write them, whose bytes have to fit a segment of 64 KiB.
const MAX_YCBCR_PIXELS: usize = 1024 * 1024;

/// Decodes a small colour JPEG to its own samples, three to a pixel in rows:
/// brightness and the two colours, as its encoder made them. With its width and
/// its height, neither of which is zero.
#[must_use]
pub(super) fn decode_ycbcr(bytes: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::YCbCr);
    let mut decoder = JpegDecoder::new_with_options(std::io::Cursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let (width, height) = decoder.dimensions()?;
    let pixels = width.checked_mul(height)?;
    if !(1..=MAX_YCBCR_PIXELS).contains(&pixels) {
        return None;
    }
    let samples = decoder.decode().ok()?;
    (samples.len() == pixels * 3).then_some((width, height, samples))
}

/// Pixels of a line that are compared at a time. Fewer say little, and along
/// more of them the picture changes.
const WINDOW_PIXELS: usize = 64;

/// Lines above a join and below it that say how alike they are there. A video
/// camera draws its lines in pairs, and only the third is of another.
const NEIGHBOR_ROWS: usize = 3;

/// How much of what varies along a line is grain and rounding, as a variance. A
/// line that varies by no more than that foretells nothing.
const NOISE_VARIANCE: f64 = 2.0;

/// The share of a line that no other foretells, however alike they are.
const MIN_UNEXPLAINED: f64 = 0.03;

/// How bright each pixel of a photograph is, as far as its data goes.
#[derive(Debug)]
pub(super) struct Raster {
    width: usize,
    brightness: Vec<u8>,
    /// Units in a row of the picture, and the pixels of one.
    mcus_per_row: usize,
    mcu_width: usize,
    mcu_height: usize,
    /// Units that show nothing of the photograph.
    missing_mcus: Vec<Range<usize>>,
}

impl Raster {
    /// Decodes the JPEG `bytes`, whose header is `header`. `None` when no decoder
    /// for that is here.
    pub(super) fn decode(bytes: &[u8], header: &JpegHeader) -> Option<Self> {
        let (width, _, levels) = decode_luma(bytes)?;
        let (unit_columns, unit_rows) = header.mcu_size();
        Some(Self {
            width,
            brightness: levels,
            mcus_per_row: to_usize(header.mcus_per_row()),
            mcu_width: to_usize(unit_columns),
            mcu_height: to_usize(unit_rows),
            missing_mcus: Vec::new(),
        })
    }

    /// The same for a photograph of which some units are `missing`. No line in them
    /// says anything.
    pub(super) fn without_mcus(self, missing: &[Range<usize>]) -> Self {
        Self {
            missing_mcus: missing.to_vec(),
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
    pub(super) fn discontinuity(&self, units: Range<usize>) -> f32 {
        /// Units that are garbled in any join but the right one: the one that
        /// goes across it, and the next.
        const GARBLED: usize = 2;

        let mut unit = units.start + GARBLED;
        let end = units.end.min(units.start + self.mcus_per_row);
        let mut speaks = 0.0;
        while unit < end {
            let row = unit / self.mcus_per_row;
            let row_end = end.min((row + 1) * self.mcus_per_row);
            let (y, first) = (row * self.mcu_height, row * self.mcus_per_row);
            let columns = (unit - first) * self.mcu_width..(row_end - first) * self.mcu_width;
            let columns = columns.start..columns.end.min(self.width);
            for x in columns.clone().step_by(WINDOW_PIXELS) {
                if x + WINDOW_PIXELS > columns.end {
                    break;
                }
                let next = first + self.mcus_per_row + (x + WINDOW_PIXELS).div_ceil(self.mcu_width);
                let near = (1..=NEIGHBOR_ROWS).flat_map(|off| [y.checked_sub(off), Some(y + off)]);
                // Where the rows of units above and below meet the next ones.
                let rows = [
                    y.checked_sub(self.mcu_height),
                    (next <= units.end).then_some(y + self.mcu_height),
                ];
                let around = near.chain(rows).flatten();
                let around = around.filter_map(|y| self.explained_by_row_above(x, y));
                let least = around.fold(1.0, f64::min);
                if let Some(here) = self.explained_by_row_above(x, y) {
                    speaks += explanation_loss(here, least, WINDOW_PIXELS);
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
    pub(super) fn column_scores(&self, units: usize, end: usize) -> Vec<f32> {
        let seams = self.column_discontinuities(end.saturating_sub(units)..end);
        // The column that it was drawn in, but for whole rows.
        let drawn = end + units * (self.mcus_per_row - 1);
        let last = |first: usize| (drawn + self.mcus_per_row - first - 1) % self.mcus_per_row;
        (0..self.mcus_per_row)
            .map(|first| seams[last(first)])
            .collect()
    }

    /// How much the pixels speak against going on from a unit to the one behind it, for
    /// each column of units in the rows that lie in `units` as a whole. The last unit
    /// of a row goes on with the first of the next.
    ///
    /// It is the same as [`Raster::discontinuity`] asks, of columns of pixels.
    fn column_discontinuities(&self, units: Range<usize>) -> Vec<f32> {
        /// Lines that are compared at a time.
        const LINES: usize = 32;

        let rows = units.start.div_ceil(self.mcus_per_row)..units.end / self.mcus_per_row;
        let at_once = (LINES / self.mcu_height).max(1);
        let last = self.mcu_width - 1;
        let mut seams = vec![0.0; self.mcus_per_row];
        for (column, seam) in seams.iter_mut().enumerate() {
            let mut speaks = 0.0;
            for first in rows.clone().step_by(at_once) {
                let of_rows = |row: usize| row * self.mcus_per_row + column;
                let shown = (first..first + at_once).map(of_rows);
                if shown.clone().any(|unit| unit + 1 >= units.end) {
                    break;
                }
                // How much of a column of pixels, `x` behind the left edge of these units, the
                // one before it foretells.
                let foretold = |x: usize| {
                    let pairs = shown.clone().flat_map(|unit| {
                        let lines = 0..self.mcu_height;
                        lines.map(move |y| (self.pixel(unit, x - 1, y), self.pixel(unit, x, y)))
                    });
                    squared_correlation(pairs)
                };
                let here = foretold(last + 1);
                let near = [last - 1, last, last + 2, last + 3].map(foretold);
                speaks += explanation_loss(here, near.into_iter().fold(1.0, f64::min), LINES);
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
    fn pixel(&self, unit: usize, x: usize, y: usize) -> u8 {
        let (unit, x) = (unit + x / self.mcu_width, x % self.mcu_width);
        let (row, column) = (unit / self.mcus_per_row, unit % self.mcus_per_row);
        let line = row * self.mcu_height + y;
        let at = line * self.width + column * self.mcu_width + x;
        self.brightness.get(at).copied().unwrap_or(0)
    }

    /// The share of the line `y` that the one above it foretells, over a window
    /// from column `x` on.
    fn explained_by_row_above(&self, x: usize, y: usize) -> Option<f64> {
        let line = |y: usize| {
            let row = y / self.mcu_height * self.mcus_per_row;
            let units =
                row + x / self.mcu_width..row + (x + WINDOW_PIXELS).div_ceil(self.mcu_width);
            let mut missing = self.missing_mcus.iter();
            if missing.any(|gone| gone.start < units.end && units.start < gone.end) {
                return None;
            }
            self.brightness
                .get(y * self.width + x..)?
                .first_chunk::<WINDOW_PIXELS>()
        };
        let (above, below) = (line(y.checked_sub(1)?)?, line(y)?);
        Some(squared_correlation(
            above.iter().copied().zip(below.iter().copied()),
        ))
    }
}

/// How much more a line leaves open that `here` tells its share of, than the one
/// of which the least is told around there does. Both have so many `pixels`.
fn explanation_loss(here: f64, least: f64, pixels: usize) -> f64 {
    let left = |share: f64| 1.0 - share + MIN_UNEXPLAINED;
    f64::from(to_f32(pixels)) / 2.0 * (left(here) / left(least)).ln()
}

/// The share that one of two lines foretells of the other, whose pixels these are: the
/// square of their correlation, and nothing when they run against each other.
fn squared_correlation(pixels: impl Iterator<Item = (u8, u8)>) -> f64 {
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
    let grain = NOISE_VARIANCE * f64::from(pairs) * f64::from(pairs);
    let varies = f64::from(pairs * ones - one * one) + grain;
    let vary = f64::from(pairs * others - other * other) + grain;
    let common = f64::from((pairs * both - one * other).max(0));
    common * common / (varies * vary)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::ops::Range;

    use super::{JpegHeader, Raster, to_usize};
    use crate::carve::Scratch;
    use crate::finding::ByteOffset;
    use crate::fixture::images::Camera;

    /// The scene of `seed` when the camera has `moved` by so many pixels.
    fn shot(seed: u64, moved: (usize, usize)) -> Raster {
        let bytes = Camera::COMPACT.picture_moved(1024, 768, "2008:07:12 15:30:00", seed, moved);
        let (src, end) = (&mut Cursor::new(&bytes), bytes.len() as u64);
        let header = JpegHeader::read(src, ByteOffset::new(0), end, &mut Scratch::new());
        let (header, _) = header.expect("memory").expect("a header");
        assert_eq!(to_usize(header.mcu_count()), 64 * 96);
        Raster::decode(&bytes, &header).expect("a picture")
    }

    /// `first` up to `unit`, and `second` from there on.
    fn joined(first: &Raster, second: &Raster, unit: usize) -> Raster {
        let at = |pixel: usize| {
            let (x, y) = (pixel % first.width, pixel / first.width);
            y / first.mcu_height * first.mcus_per_row + x / first.mcu_width
        };
        let levels = first.brightness.iter().zip(&second.brightness).enumerate();
        let levels =
            levels.map(|(pixel, (one, other))| if at(pixel) < unit { *one } else { *other });
        Raster {
            brightness: levels.collect(),
            missing_mcus: Vec::new(),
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
            let itself = own.discontinuity(units.clone());
            assert!(itself < -60.0, "{units:?}: {itself}");
        }
        for moved in [(2, 0), (0, 2), (6, 4), (20, 9)] {
            let other = shot(0x5C0E_0000, moved);
            for units in places(42..88) {
                let speaks = joined(&own, &other, units.start).discontinuity(units.clone());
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
                let speaks = picture.discontinuity(units.clone());
                assert!(speaks.abs() < 30.0, "{units:?}: {speaks}");
            }
        }
    }

    /// A picture that was drawn larger than it was taken repeats its lines, and
    /// where a new one begins it is less like the one above than others are.
    #[test]
    fn lines_that_come_in_threes_do_not_speak_against_a_picture() {
        let mut drawn = shot(0x5C0E_0000, (0, 0));
        let lines = drawn.brightness.chunks(drawn.width);
        let larger = lines.flat_map(|line| [line; 3]).take(768);
        drawn.brightness = larger.flatten().copied().collect();
        for units in places(2..88) {
            let speaks = drawn.discontinuity(units.clone());
            assert!(speaks < 10.0, "{units:?}: {speaks}");
        }
    }
}
