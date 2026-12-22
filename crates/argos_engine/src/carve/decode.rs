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

/// Rows a frame needs before a join can be judged against its median row.
const MIN_ROWS_FOR_SEAM: usize = 16;

/// Rows of a JPEG block, and so the spacing of the boundaries where a join can
/// show.
const DCT_BLOCK_ROWS: usize = 8;

/// Block boundaries a frame needs before a join can be judged against them.
const MIN_BOUNDARIES_FOR_SEAM: usize = MIN_ROWS_FOR_SEAM / DCT_BLOCK_ROWS;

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
    /// How much the worst of `rows` stands out from the picture around it.
    ///
    /// Two photographs from one camera share their Huffman tables, so a splice
    /// from one into the other decodes cleanly. What gives it away is the
    /// picture: after the splice every coefficient is added to the wrong
    /// predecessor, and the whole row moves.
    ///
    /// The answer is the difference between that row and the one above, over
    /// the median difference at the frame's other block boundaries. A join
    /// always lands on such a boundary, and quantization makes the step there
    /// larger than inside a block, by a factor that follows the encoder's
    /// quality and was measured to vary seven times. Against its own kind, a
    /// frame without a join scores 1.0 whatever it shows.
    ///
    /// `None` when one of `rows` is not in the frame or has nothing to be
    /// compared with. A join that cannot be measured is a reason to refuse the
    /// assembly.
    #[must_use]
    pub(super) fn worst_seam(&self, rows: &[u32]) -> Option<f32> {
        let width = self.width as usize;
        let height = self.height as usize;
        if width == 0 || height < MIN_ROWS_FOR_SEAM || rows.is_empty() {
            return None;
        }
        // The expensive half, once per frame.
        let boundaries: Vec<(usize, f32)> = (1..height)
            .filter(|index| index.is_multiple_of(DCT_BLOCK_ROWS))
            .filter_map(|index| self.row_difference(index).map(|value| (index, value)))
            .collect();

        let mut worst = 0.0_f32;
        let mut differences = Vec::with_capacity(boundaries.len());
        for row in rows {
            if *row == 0 || *row as usize >= height {
                return None;
            }
            let seam = self.row_difference(*row as usize)?;
            differences.clear();
            differences.extend(
                boundaries
                    .iter()
                    .filter(|(index, _)| *index != *row as usize)
                    .map(|(_, value)| *value),
            );
            if differences.len() < MIN_BOUNDARIES_FOR_SEAM {
                return None;
            }
            differences.sort_by(f32::total_cmp);
            let median = differences[differences.len() / 2];
            if median <= f32::EPSILON {
                // A frame with no variation at all says nothing either way.
                return None;
            }
            worst = worst.max(seam / median);
        }
        Some(worst)
    }

    /// Luminance difference between row `row` and the one above, averaged over
    /// the middle half of the columns.
    ///
    /// An edge of the picture crosses some columns, which land in the top
    /// quarter and are left out. A splice moves all of them. A plain mean could
    /// not tell a large local change from a small global one, and a median
    /// would not resolve a frame of low contrast.
    fn row_difference(&self, row: usize) -> Option<f32> {
        let width = self.width as usize;
        let above = self.luma.get((row - 1) * width..row * width)?;
        let here = self.luma.get(row * width..(row + 1) * width)?;
        let mut differences: Vec<u8> = above
            .iter()
            .zip(here)
            .map(|(a, b)| a.abs_diff(*b))
            .collect();
        if differences.is_empty() {
            return None;
        }
        differences.sort_unstable();
        let quarter = differences.len() / 4;
        let middle = differences.get(quarter..differences.len() - quarter)?;
        if middle.is_empty() {
            return None;
        }
        let total: u32 = middle.iter().map(|d| u32::from(*d)).sum();
        #[expect(
            clippy::cast_precision_loss,
            reason = "a mean of byte differences needs no more than f32 precision"
        )]
        let mean = total as f32 / middle.len() as f32;
        Some(mean)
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

    /// A seamless frame's block boundaries, across encoder qualities.
    fn seamless_scores() -> Vec<f32> {
        let mut scores = Vec::new();
        for sample in 0..8_u64 {
            let seed = 0x51ED_2A11_0000_0001_u64.wrapping_mul(sample + 1);
            let mut frames = Vec::new();
            for quality in [50_u8, 70, 85, 95] {
                frames.push(crate::fixture::images::photo_jpeg_quality(
                    640, 480, seed, quality,
                ));
            }
            frames.push(crate::fixture::images::photo_jpeg_rgb(512, 384, seed));
            for bytes in frames {
                let Some(frame) = decode_jpeg_luma(&bytes) else {
                    continue;
                };
                scores.extend(
                    (1..frame.height)
                        .filter(|row| row.is_multiple_of(8))
                        .filter_map(|row| frame.worst_seam(&[row])),
                );
            }
        }
        scores
    }

    /// Judged against a median over every row, a whole frame scored up to 7.1:
    /// a block boundary is a sharper row than one inside a block, the more so
    /// the heavier the quantization. No threshold can tell that from a splice.
    #[test]
    fn a_frame_with_no_splice_does_not_look_spliced_at_any_block_boundary() {
        let mut scores = seamless_scores();
        assert!(
            scores.len() > 1000,
            "the sweep must produce enough boundaries to mean something, got {}",
            scores.len()
        );
        scores.sort_by(f32::total_cmp);
        let worst = scores[scores.len() - 1];
        assert!(
            worst < crate::carve::reassemble::MAX_SEAM_RATIO,
            "a seamless frame reached {worst}, at or above the {} a splice is \
             refused at: the measure cannot tell the picture's own edges from a \
             join, so correct assemblies are being refused",
            crate::carve::reassemble::MAX_SEAM_RATIO
        );
        let median = scores[scores.len() / 2];
        assert!(
            (0.8..=1.25).contains(&median),
            "a seamless boundary should measure like the boundaries it is \
             compared against, so the median should sit at 1.0, not {median}"
        );
    }
}
