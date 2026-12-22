//! Full pixel decoding, as the oracle a reassembly search needs.
//!
//! Structural validation asks "could these bytes be a JPEG?". For contiguous
//! carving that is enough, because a false positive would need a whole file's
//! worth of valid structure to appear by chance behind a real `SOI`.
//! Reassembly is different: it tests thousands of hypotheses, so an oracle that
//! is wrong one time in a thousand is wrong on every scan.
//!
//! And the JPEG marker grammar *is* that permissive. Random bytes spliced into
//! an entropy-coded scan regularly produce a byte pair that reads as a
//! length-prefixed segment, which skips an arbitrary span and lets the scan
//! wander on until it meets an `FF D9` — a complete, entirely fabricated
//! image. Only entropy-decoding the scan rejects that: the Huffman tables, the
//! coefficient counts and the frame dimensions all have to agree.
//!
//! So reassembled JPEGs are accepted on a real decode. PNG needs no equivalent
//! here: its per-chunk CRC32 already makes a chance assembly impossible, and
//! the structural validator verifies every one.

use argos_core::Format;
use argos_core::ports::PixelImage;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// Largest image this module will decode.
///
/// Decoding needs the compressed bytes and the pixel plane in memory at once,
/// so the bound is what keeps a hypothesis from turning into an allocation the
/// medium chose (A-BOUNDED-ALLOC). Far above any photograph; an assembly
/// larger than this is not verifiable here and is therefore not claimed.
pub const MAX_DECODE_BYTES: usize = 64 * 1024 * 1024;

/// Largest pixel count a decoded image may have, so a crafted frame header
/// cannot demand an enormous plane.
///
/// 512 megapixels is roughly twenty times the largest consumer sensor.
const MAX_PIXELS: usize = 512 * 1024 * 1024;

/// Most pixels one byte of a whole JPEG can stand for.
///
/// Every block is coded in at least one bit, and the sampling factors that
/// spread blocks thinnest give each of them 128 pixels: one component sampled
/// four by one and another one by four, eight blocks to a unit of 32 by 32.
/// Source: ITU-T T.81, A.2.3 and F.1.2.
const MAX_PIXELS_PER_BYTE: usize = 128 * 8;

/// Rows a frame needs before a seam ratio means anything.
///
/// The ratio is against the median row difference, so a frame with only a
/// handful of rows has no reliable median to compare with.
const MIN_ROWS_FOR_SEAM: usize = 16;

/// Rows in a JPEG DCT block, and therefore the spacing of the boundaries a
/// fragment splice can land on. Fixed by the format at 8 for every baseline
/// and extended sequential frame.
const DCT_BLOCK_ROWS: usize = 8;

/// Block boundaries a frame must hold before a seam can be judged against
/// them.
///
/// [`MIN_ROWS_FOR_SEAM`] rows hold this many boundaries, so the two bounds
/// admit the same frames; stated separately because they count different
/// things.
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
    /// How much the row at `row` stands out from the picture around it.
    ///
    /// This is the stitch-row measure the reassembly spec calls for, and it is
    /// what a whole-frame average cannot do. Two photographs from one camera
    /// share Huffman tables, so a splice from one scan into the other decodes
    /// cleanly — the entropy decoder cannot tell them apart. What gives it away
    /// is the picture: the coefficients after a splice are decoded against the
    /// wrong predecessor, so the whole row moves.
    ///
    /// The result is the seam's row difference over the median row difference
    /// **of the frame's other block-boundary rows**, so a seamless frame scores
    /// `1.0` whatever its content and whatever it was quantized with. `None`
    /// when the row is not in the frame or the frame holds too few block
    /// boundaries to have a median.
    ///
    /// The comparison set is block boundaries rather than every row because a
    /// seam always lands on one, and JPEG quantizes each 8x8 block
    /// independently: the step between two blocks is larger than the step
    /// inside one, by a factor that follows the encoder's quality setting and
    /// was measured to range over 7x across a fixture sweep. Against a median
    /// over all rows that factor lands in the score, so one threshold means
    /// different things on a lightly and a heavily compressed frame.
    /// Every splice is judged against one measurement of the frame, because the
    /// comparison set is a property of the frame and not of the splice: the
    /// same block-boundary rows serve every seam in it. Measuring them once per
    /// seam instead reads the whole luma plane again for each — on a
    /// twelve-megapixel frame that is several hundred rows of four thousand
    /// columns, repeated for every join an assembly has.
    ///
    /// `None` when any of `rows` cannot be judged: an assembly is only a file
    /// when every one of its joins holds, so a seam that cannot be measured is
    /// a reason to refuse it, never to leave it out of the answer.
    #[must_use]
    pub(super) fn worst_seam(&self, rows: &[u32]) -> Option<f32> {
        let width = self.width as usize;
        let height = self.height as usize;
        if width == 0 || height < MIN_ROWS_FOR_SEAM || rows.is_empty() {
            return None;
        }
        // The expensive half, paid once: one pass over the luma plane per
        // block boundary. The per-seam work below is a few hundred floats.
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

    /// Median absolute luminance difference between row `row` and the one
    /// above, over the row's columns.
    ///
    /// Median rather than mean because the two things this has to tell apart
    /// differ in how many columns they touch. An edge in the picture is
    /// somewhere: it raises the difference in the columns it crosses and
    /// leaves the rest alone. A splice is everywhere: the coefficients after it
    /// are decoded against the wrong predecessor, so every column of the row
    /// moves. A mean cannot separate a large local change from a small global
    /// one; a median answers the question that matters, which is whether most
    /// of the row moved.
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
        // Trimmed mean over the middle half: an edge in the picture lands in
        // the top tail and is trimmed away, while a splice moves every column
        // and therefore moves the middle too. Continuous where a bare median
        // is not, so a low-contrast frame still resolves.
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

    /// Mean absolute luminance difference between vertically adjacent pixels,
    /// scaled to 0.0..=1.0.
    ///
    /// This is the pixel-boundary smoothness term the reassembly graph is
    /// weighted by: a correct assembly is a photograph, where rows resemble
    /// the row above; a wrong one has a seam where the splice landed, and its
    /// remaining rows are decoded from mismatched coefficients, which raises
    /// this sharply. Lower is smoother, so lower is better.
    #[must_use]
    pub fn roughness(&self) -> f32 {
        let width = self.width as usize;
        if width == 0 || self.height < 2 {
            return 1.0;
        }
        let mut total = 0_u64;
        let mut counted = 0_u64;
        for row in 1..self.height as usize {
            let (Some(above), Some(here)) = (
                self.luma.get((row - 1) * width..row * width),
                self.luma.get(row * width..(row + 1) * width),
            ) else {
                break;
            };
            for (a, b) in above.iter().zip(here) {
                total += u64::from(a.abs_diff(*b));
                counted += 1;
            }
        }
        if counted == 0 {
            return 1.0;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "a mean of byte differences needs no more than f32 precision"
        )]
        let mean = total as f32 / counted as f32;
        (mean / 255.0).clamp(0.0, 1.0)
    }
}

/// Largest pixel count [`decode_rgba`] will materialize.
///
/// Above every consumer camera sensor shipped, the largest of which are ~61
/// megapixels. The plane is four bytes per pixel, so 256 MiB at most, and
/// decoding a progressive frame holds up to 384 MiB of coefficients besides.
/// A frame claiming more is not scored rather than allowed to size an
/// allocation (A-BOUNDED-ALLOC).
pub const MAX_RGBA_PIXELS: u64 = 64 * 1024 * 1024;

/// Longest edge either decoder is allowed to report.
///
/// A second, per-axis bound below the area bound, because a decoder applies
/// its own limits while parsing the header and this is the one it understands.
/// 32768 is twice the widest consumer sensor; a frame past it on either axis
/// is not a photograph anyone took.
const MAX_FRAME_EDGE: usize = 32768;

/// Decodes a validated artifact's bytes to RGBA pixels for triage.
///
/// `None` when the bytes do not decode, when a dimension is zero, or when the
/// frame exceeds [`MAX_RGBA_PIXELS`] or `bytes` exceeds [`MAX_DECODE_BYTES`] —
/// an artifact that cannot be decoded within bounds is left unscored, never
/// dropped.
///
/// The pixel ceiling is enforced against the frame header **before** the
/// decoder is allowed to run, because a decoder sizes its output buffer from
/// that header the moment it has parsed it. Checking the returned buffer
/// instead would check a number that only exists once the allocation it was
/// meant to prevent has already been made: a one-kilobyte PNG declaring
/// 65535x65535 RGBA-16 asks for about 34 GB, and a refused allocation aborts
/// the process rather than failing the artifact (A-BOUNDED-ALLOC,
/// A-UNTRUSTED-ONDISK).
#[must_use]
pub fn decode_rgba(format: Format, bytes: &[u8]) -> Option<PixelImage> {
    if bytes.len() > MAX_DECODE_BYTES {
        return None;
    }
    let (width, height, rgba) = match format {
        Format::Jpeg => jpeg_rgba(bytes)?,
        Format::Png => png_rgba(bytes)?,
    };
    let pixels = affordable(width, height)?;
    let expected = usize::try_from(pixels.checked_mul(PixelImage::BYTES_PER_PIXEL as u64)?).ok()?;
    // An output that does not match its own header is a decoder disagreement
    // over hostile input; refuse it rather than construct a lying image.
    if rgba.len() != expected {
        return None;
    }
    Some(PixelImage::new(width, height, rgba))
}

/// The frame dimensions `bytes` declares, without decoding a pixel of it.
///
/// Same bounds as [`decode_rgba`], because it is the same header parse: a frame
/// this module would refuse to materialize has no dimensions to report either.
///
/// Where the full decode succeeds the two agree by construction —
/// [`decode_rgba`] sizes its expectation from these numbers and refuses an
/// image whose plane does not match. They differ only for bytes whose header
/// parses and whose scan data does not decode, which this answers for and
/// [`decode_rgba`] does not.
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

/// The pixel count of a `width` by `height` frame, when it is one this module
/// will materialize.
///
/// `None` for an empty frame, one whose dimensions overflow, or one past
/// [`MAX_RGBA_PIXELS`].
fn affordable(width: u32, height: u32) -> Option<u64> {
    let pixels = u64::from(width).checked_mul(u64::from(height))?;
    (pixels > 0 && pixels <= MAX_RGBA_PIXELS).then_some(pixels)
}

/// Decodes a JPEG to interleaved RGBA.
fn jpeg_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = jpeg_decoder(bytes);
    let (width, height) = jpeg_frame(&mut decoder)?;
    let rgba = decoder.decode().ok()?;
    Some((width, height, rgba))
}

/// A decoder over `bytes`, bounded the way this module bounds every decode.
///
/// Not strict: triage scores images that already passed structural validation,
/// so a tolerant decode that yields pixels is the useful one — this is
/// scoring, not the reassembly oracle above.
fn jpeg_decoder(bytes: &[u8]) -> JpegDecoder<std::io::Cursor<&[u8]>> {
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(MAX_FRAME_EDGE)
        .set_max_height(MAX_FRAME_EDGE);
    JpegDecoder::new_with_options(std::io::Cursor::new(bytes), options)
}

/// The frame `decoder` declares, checked against what this module will
/// materialize, leaving the decoder ready to decode it.
///
/// Headers first: this parses the frame header without sizing anything from
/// it, so the area check happens before the decoder allocates.
fn jpeg_frame(decoder: &mut JpegDecoder<std::io::Cursor<&[u8]>>) -> Option<(u32, u32)> {
    decoder.decode_headers().ok()?;
    let (width, height) = decoder.dimensions()?;
    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    affordable(width, height)?;
    Some((width, height))
}

/// A PNG decoder over `bytes`, bounded the way this module bounds every decode.
fn png_decoder(bytes: &[u8]) -> zune_png::PngDecoder<std::io::Cursor<&[u8]>> {
    use zune_png::zune_core::options::DecoderOptions as PngOptions;

    let options = PngOptions::default()
        .set_max_width(MAX_FRAME_EDGE)
        .set_max_height(MAX_FRAME_EDGE);
    zune_png::PngDecoder::new_with_options(std::io::Cursor::new(bytes), options)
}

/// The frame `decoder` declares, checked against what this module will
/// materialize, leaving the decoder ready to decode it.
///
/// Same reasoning as the JPEG path: `IHDR` is parsed here, and the area it
/// declares is checked before `decode_raw` sizes a buffer from it.
fn png_frame(decoder: &mut zune_png::PngDecoder<std::io::Cursor<&[u8]>>) -> Option<(u32, u32)> {
    decoder.decode_headers().ok()?;
    let (width, height) = decoder.dimensions()?;
    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    affordable(width, height)?;
    Some((width, height))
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

    // 16-bit samples arrive as big-endian byte pairs; keep the high byte.
    // Triage needs tone, not tonal depth.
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

/// Decodes `bytes` as a JPEG, to its luma plane.
///
/// `None` when the bytes are not a decodable image — which, for a reassembly
/// hypothesis, is the answer that matters. Nothing here trusts a dimension or
/// a length read from the stream: the decoder is given explicit bounds and its
/// output is checked against them.
#[must_use]
pub fn decode_jpeg_luma(bytes: &[u8]) -> Option<Decoded> {
    if bytes.len() > MAX_DECODE_BYTES {
        return None;
    }
    // Strict mode is the whole point. Left lenient, the decoder pads a
    // truncated or spliced scan with flat grey and returns success — and flat
    // grey is *smooth*, so it would sail through the roughness check as well.
    // Strict makes a stream that does not match its own frame an error, which
    // is what turns "decoded" into evidence.
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::Luma)
        .set_strict_mode(true)
        .set_max_width(u16::MAX as usize)
        .set_max_height(u16::MAX as usize);
    let mut decoder = JpegDecoder::new_with_options(std::io::Cursor::new(bytes), options);
    // Judged before decoding, because the decoder sizes its planes from the
    // header: a frame its bytes are too few to describe is not a whole image.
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

    /// A frame with no splice in it must not look spliced at any of its block
    /// boundaries, whatever the encoder quantized it with.
    ///
    /// This is the property the seam measure exists to have and the one it did
    /// not have: judged against a median over every row, a seamless frame
    /// scored up to 7.1 here, because a block boundary is a sharper row than a
    /// row inside a block and heavier quantization makes it sharper still. Any
    /// threshold clearing that also clears a real splice, and every threshold
    /// below it refuses correct assemblies — which is what the search was
    /// doing to one candidate in eight.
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
