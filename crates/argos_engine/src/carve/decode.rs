//! Images decoded to pixels, for what the bytes alone cannot tell.
//!
//! Reassembly tests thousands of hypotheses, and one wrong in a thousand would
//! be a wrong result on every scan. Structure is too permissive for that:
//! random bytes regularly read as a segment to skip, after which the walk
//! wanders on to some `FF D9` and calls the whole an image. Entropy decoding
//! refuses that, and the picture itself refuses what decodes and is not one
//! photograph. A PNG needs none of this, because every chunk carries a CRC.
//!
//! Triage, previews and labels take their pixels here too.

use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use super::entropy::Seam;
use crate::finding::{Format, PixelImage};

/// Largest image this module decodes. Its bytes and its pixels are in memory at
/// once, so the bound keeps a medium from choosing an allocation
/// (`A-BOUNDED-ALLOC`). Far above any photograph.
pub const MAX_DECODE_BYTES: usize = 64 * 1024 * 1024;

/// Largest pixel count a decoded image may have: about twenty times the largest
/// consumer sensor.
const MAX_PIXELS: usize = 512 * 1024 * 1024;

/// Most pixels one byte of a whole JPEG can stand for.
///
/// Every block takes at least one bit, and the sampling factors that spread
/// blocks thinnest give each of them 128 pixels: one component sampled four by
/// one and another one by four, eight blocks to a unit of 32 by 32. Source:
/// ITU-T T.81, A.2.3 and F.1.2.
const MAX_PIXELS_PER_BYTE: usize = 128 * 8;

/// Rows of a JPEG block, and so the spacing of the lines where a join can show.
const BLOCK_ROWS: i64 = 8;

/// Lines a join is compared with. From four to twenty-four gave the same
/// answers.
const LINES_COMPARED: usize = 8;

/// Fewest lines whose median says how sharp the picture is around a join.
const MIN_LINES_COMPARED: usize = 2;

/// Fewest columns that say whether a join shows.
///
/// Noise decoded behind a photograph passed for its end in up to one case of
/// nine along fewer, and in one of thirty along these.
const MIN_COLUMNS_COMPARED: usize = 64;

/// A decoded image, reduced to what reassembly needs to judge it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Luma plane, one byte per pixel, row-major.
    luma: Vec<u8>,
}

impl Decoded {
    /// How much the worst of `seams` stands out from the picture around it.
    ///
    /// Two photographs from one camera share their Huffman tables, so a splice
    /// from one into the other decodes cleanly. What gives it away is the
    /// picture: along the whole line of the join, what is below does not go on
    /// from what is above.
    ///
    /// Without a join the answer is about 1.0, whatever the picture shows.
    /// `None` when one of `seams` cannot be measured, which is a reason to
    /// refuse the assembly.
    #[must_use]
    pub(super) fn worst_seam(&self, seams: &[Seam]) -> Option<f32> {
        seams.iter().try_fold(0.0_f32, |worst, seam| {
            Some(worst.max(self.sharpness_of(*seam)?))
        })
    }

    /// The difference across the line of `seam`, over the median difference
    /// across the nearest lines of its shape.
    ///
    /// Those run along block boundaries as well. Quantization makes the step
    /// there larger than inside a block, by a factor that follows the encoder's
    /// quality and was measured to vary seven times.
    fn sharpness_of(&self, seam: Seam) -> Option<f32> {
        let here = self.difference_along(seam, 0)?;
        let mut around: Vec<f32> = (1..=i64::from(self.height) / BLOCK_ROWS)
            .flat_map(|blocks| [-blocks, blocks])
            .filter_map(|blocks| self.difference_along(seam, blocks * BLOCK_ROWS))
            .take(LINES_COMPARED)
            .collect();
        if around.len() < MIN_LINES_COMPARED {
            return None;
        }
        around.sort_by(f32::total_cmp);
        let median = around[around.len() / 2];
        // Where the picture is flat all around, nothing can be told.
        (median > f32::EPSILON).then_some(here / median)
    }

    /// Luminance difference across the line of `seam`, had it been `moved` rows
    /// further down: the mean over the middle half of its columns.
    ///
    /// An edge of the picture crosses some columns, which land in the top
    /// quarter and are left out. A splice moves all of them. A plain mean could
    /// not tell a large local change from a small global one, and a median
    /// would not resolve a frame of low contrast.
    fn difference_along(&self, seam: Seam, moved: i64) -> Option<f32> {
        let width = self.width as usize;
        let column = (seam.column as usize).min(width);
        let row = i64::from(seam.row) + moved;
        let mut differences: Vec<u8> = Vec::with_capacity(width);
        for (row, columns) in [
            (row, column..width),
            (row + i64::from(seam.unit_rows), 0..column),
        ] {
            // Above the first row and below the last there is nothing to see.
            if let (Some(above), Some(below)) = (self.row(row - 1), self.row(row)) {
                let pairs = above[columns.clone()].iter().zip(&below[columns]);
                differences.extend(pairs.map(|(above, below)| above.abs_diff(*below)));
            }
        }
        if differences.len() < MIN_COLUMNS_COMPARED {
            return None;
        }
        differences.sort_unstable();
        let quarter = differences.len() / 4;
        let middle = &differences[quarter..differences.len() - quarter];
        let total: u32 = middle.iter().map(|d| u32::from(*d)).sum();
        #[expect(
            clippy::cast_precision_loss,
            reason = "a mean of byte differences needs no more than f32 precision"
        )]
        let mean = total as f32 / middle.len() as f32;
        Some(mean)
    }

    /// The pixels of row `index`, when the picture has it.
    fn row(&self, index: i64) -> Option<&[u8]> {
        let height = self.height as usize;
        let index = usize::try_from(index).ok().filter(|row| *row < height)?;
        let width = self.width as usize;
        self.luma.get(index * width..(index + 1) * width)
    }
}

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
fn affordable((width, height): (usize, usize)) -> Option<(u32, u32)> {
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
    affordable(decoder.dimensions()?)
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
    affordable(decoder.dimensions()?)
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

/// Decodes `bytes` as a whole JPEG to its luma plane, or `None` when they are
/// not one.
#[must_use]
pub fn decode_jpeg_luma(bytes: &[u8]) -> Option<Decoded> {
    if bytes.len() > MAX_DECODE_BYTES {
        return None;
    }
    // Strict, or the decoder would fill what is missing or wrong with flat grey
    // and call it a success, and flat grey passes for a smooth join.
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::Luma)
        .set_strict_mode(true)
        .set_max_width(u16::MAX as usize)
        .set_max_height(u16::MAX as usize);
    let mut decoder = JpegDecoder::new_with_options(std::io::Cursor::new(bytes), options);
    // The decoder sizes its planes from the header, so a frame its bytes are
    // too few to describe is refused first.
    decoder.decode_headers().ok()?;
    let (width, height) = decoder.dimensions()?;
    let pixels = width.checked_mul(height)?;
    let ceiling = MAX_PIXELS.min(bytes.len().saturating_mul(MAX_PIXELS_PER_BYTE));
    if pixels == 0 || pixels > ceiling {
        return None;
    }
    let luma = decoder.decode().ok()?;
    if luma.len() < pixels {
        return None;
    }
    Some(Decoded {
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        luma,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::images;

    /// What every line a join could show along measures in whole pictures of
    /// several encoder qualities.
    fn seamless_scores() -> Vec<f32> {
        let mut scores = Vec::new();
        for sample in 0..8_u64 {
            let seed = 0x51ED_2A11_0000_0001_u64.wrapping_mul(sample + 1);
            let mut frames: Vec<(Vec<u8>, u32)> = [50_u8, 70, 85, 95]
                .into_iter()
                .map(|quality| (images::photo_jpeg_quality(640, 480, seed, quality), 8))
                .collect();
            frames.push((images::photo_jpeg_rgb(512, 384, seed), 16));
            for (bytes, unit) in frames {
                let frame = decode_jpeg_luma(&bytes).expect("a fixture photograph decodes");
                for row in (0..frame.height).step_by(unit as usize) {
                    for column in (0..frame.width).step_by(4 * unit as usize) {
                        scores.extend(frame.worst_seam(&[Seam {
                            row,
                            column,
                            unit_rows: unit,
                        }]));
                    }
                }
            }
        }
        scores
    }

    /// The few lines that do are short ones, in the first and the last row of
    /// units.
    #[test]
    fn a_whole_picture_hardly_ever_shows_a_join() {
        let mut scores = seamless_scores();
        scores.sort_by(f32::total_cmp);
        let limit = crate::carve::reassemble::MAX_SEAM_RATIO;
        let refused = scores.iter().filter(|score| **score > limit).count();
        assert!(
            scores.len() > 20_000 && refused * 1000 < scores.len(),
            "{refused} of {} lines",
            scores.len()
        );
        let median = scores[scores.len() / 2];
        assert!((0.95..=1.05).contains(&median), "the median is {median}");
    }

    #[test]
    fn a_join_with_nothing_to_judge_it_by_has_no_answer() {
        let picture = |shade: fn(u8) -> u8| Decoded {
            width: 128,
            height: 64,
            luma: (0..=250).cycle().map(shade).take(128 * 64).collect(),
        };
        let at = |row, column| {
            [Seam {
                row,
                column,
                unit_rows: 8,
            }]
        };

        let drawn = picture(|value| value);
        assert!(drawn.worst_seam(&at(56, 64)).is_some());
        assert_eq!(drawn.worst_seam(&at(56, 72)), None, "56 columns");
        assert_eq!(drawn.worst_seam(&at(64, 0)), None, "below the picture");
        let flat = picture(|_| 90);
        assert_eq!(flat.worst_seam(&at(32, 0)), None, "a flat picture");
    }
}
