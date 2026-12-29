//! Images decoded to pixels: for triage, for previews, and for what the
//! thumbnail of a photograph says of the photograph itself.

use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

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
