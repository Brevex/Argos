use std::io::Cursor;
use std::ops::Range;

use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bit_depth::BitDepth;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_png::PngDecoder;

use super::entropy::JpegHeader;
use super::{to_f32, to_usize};
use crate::finding::{Format, PixelImage};

pub const MAX_DECODE_BYTES: usize = 64 * 1024 * 1024;

pub const MAX_RGBA_PIXELS: u64 = 64 * 1024 * 1024;

type FrameSize = (u32, u32);

#[derive(Clone, Copy)]
struct FrameLimits {
    edge: usize,
    pixels: u64,
}

const IMAGE_LIMITS: FrameLimits = FrameLimits {
    edge: 32 * 1024,
    pixels: MAX_RGBA_PIXELS,
};

const THUMBNAIL_LIMITS: FrameLimits = FrameLimits {
    edge: 16 * 1024,
    pixels: 1024 * 1024,
};

impl FrameLimits {
    fn decoder_options(self) -> DecoderOptions {
        DecoderOptions::default()
            .set_max_width(self.edge)
            .set_max_height(self.edge)
    }

    fn check(self, (width, height): (usize, usize)) -> Option<FrameSize> {
        let (width, height) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
        let pixels = u64::from(width) * u64::from(height);
        (1..=self.pixels)
            .contains(&pixels)
            .then_some((width, height))
    }
}

#[must_use]
pub fn decode_rgba(format: Format, bytes: &[u8]) -> Option<PixelImage> {
    let ((width, height), rgba) = match format {
        Format::Jpeg => decode_jpeg(bytes, ColorSpace::RGBA, IMAGE_LIMITS)?,
        Format::Png => decode_png(bytes)?,
    };
    Some(PixelImage::new(width, height, rgba))
}

#[must_use]
pub fn dimensions(format: Format, bytes: &[u8]) -> Option<FrameSize> {
    match format {
        Format::Jpeg => Some(open_jpeg(bytes, ColorSpace::RGBA, IMAGE_LIMITS)?.1),
        Format::Png => Some(open_png(bytes)?.1),
    }
}

pub(crate) fn rows_held(format: Format, image: &PixelImage) -> u32 {
    let row_bytes = image.width() as usize * PixelImage::BYTES_PER_PIXEL;
    let held = image
        .rgba()
        .chunks_exact(row_bytes)
        .take_while(|row| format != Format::Jpeg || row[3] == u8::MAX)
        .count();
    u32::try_from(held).unwrap_or(image.height())
}

pub(super) fn decode_ycbcr(bytes: &[u8]) -> Option<(FrameSize, Vec<u8>)> {
    decode_jpeg(bytes, ColorSpace::YCbCr, THUMBNAIL_LIMITS)
}

fn decode_jpeg(
    bytes: &[u8],
    color: ColorSpace,
    limits: FrameLimits,
) -> Option<(FrameSize, Vec<u8>)> {
    let (mut decoder, frame) = open_jpeg(bytes, color, limits)?;
    let samples = decoder.decode().ok()?;
    fills_frame(&samples, frame, color).then_some((frame, samples))
}

fn open_jpeg(
    bytes: &[u8],
    color: ColorSpace,
    limits: FrameLimits,
) -> Option<(JpegDecoder<Cursor<&[u8]>>, FrameSize)> {
    if bytes.len() > MAX_DECODE_BYTES {
        return None;
    }
    let options = limits.decoder_options().jpeg_set_out_colorspace(color);
    let mut decoder = JpegDecoder::new_with_options(Cursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let frame = limits.check(decoder.dimensions()?)?;
    Some((decoder, frame))
}

fn open_png(bytes: &[u8]) -> Option<(PngDecoder<Cursor<&[u8]>>, FrameSize)> {
    if bytes.len() > MAX_DECODE_BYTES {
        return None;
    }
    let options = IMAGE_LIMITS.decoder_options();
    let mut decoder = PngDecoder::new_with_options(Cursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let frame = IMAGE_LIMITS.check(decoder.dimensions()?)?;
    Some((decoder, frame))
}

fn decode_png(bytes: &[u8]) -> Option<(FrameSize, Vec<u8>)> {
    let (mut decoder, frame) = open_png(bytes)?;
    let samples = decoder.decode_raw().ok()?;
    let samples = match decoder.depth()? {
        BitDepth::Sixteen => samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair[0])
            .collect(),
        _ => samples,
    };
    let color = decoder.colorspace()?;
    if !fills_frame(&samples, frame, color) {
        return None;
    }
    let rgba = match color {
        ColorSpace::Luma => to_rgba(&samples, |[luma]| [luma, luma, luma, u8::MAX]),
        ColorSpace::LumaA => to_rgba(&samples, |[luma, alpha]| [luma, luma, luma, alpha]),
        ColorSpace::RGB => to_rgba(&samples, |[red, green, blue]| [red, green, blue, u8::MAX]),
        ColorSpace::RGBA => samples,
        _ => return None,
    };
    Some((frame, rgba))
}

fn fills_frame(samples: &[u8], (width, height): FrameSize, color: ColorSpace) -> bool {
    samples.len() == to_usize(width) * to_usize(height) * color.num_components()
}

fn to_rgba<const N: usize>(samples: &[u8], convert: impl Fn([u8; N]) -> [u8; 4]) -> Vec<u8> {
    let (pixels, _) = samples.as_chunks();
    let rgba: Vec<[u8; 4]> = pixels.iter().map(|pixel| convert(*pixel)).collect();
    rgba.into_flattened()
}

const WINDOW_PIXELS: usize = 64;

const WINDOW_ROWS: usize = 32;

const NEIGHBOR_ROWS: usize = 3;

const NOISE_VARIANCE: f64 = 2.0;

const MIN_UNEXPLAINED: f64 = 0.03;

const GARBLED_MCUS: usize = 2;

#[derive(Debug)]
pub(super) struct Raster {
    width: usize,
    brightness: Vec<u8>,
    mcus_per_row: usize,
    mcu_width: usize,
    mcu_height: usize,
    missing_mcus: Vec<Range<usize>>,
}

impl Raster {
    pub(super) fn decode(bytes: &[u8], header: &JpegHeader) -> Option<Self> {
        let ((width, _), brightness) = decode_jpeg(bytes, ColorSpace::Luma, IMAGE_LIMITS)?;
        let (mcu_width, mcu_height) = header.mcu_size();
        Some(Self {
            width: to_usize(width),
            brightness,
            mcus_per_row: to_usize(header.mcus_per_row()),
            mcu_width: to_usize(mcu_width),
            mcu_height: to_usize(mcu_height),
            missing_mcus: Vec::new(),
        })
    }

    pub(super) fn without_mcus(self, missing: &[Range<usize>]) -> Self {
        Self {
            missing_mcus: missing.to_vec(),
            ..self
        }
    }

    pub(super) fn discontinuity(&self, mcus: Range<usize>) -> f32 {
        let first = mcus.start + GARBLED_MCUS;
        let end = mcus.end.min(mcus.start + self.mcus_per_row);
        let mut discontinuity = 0.0;
        for row in first / self.mcus_per_row..end.div_ceil(self.mcus_per_row) {
            let row_start = row * self.mcus_per_row;
            let next_row_start = row_start + self.mcus_per_row;
            let left = (first.max(row_start) - row_start) * self.mcu_width;
            let right = (end.min(next_row_start) - row_start) * self.mcu_width;
            let right = right.min(self.width);
            for x in (left..right).step_by(WINDOW_PIXELS) {
                let window_end = x + WINDOW_PIXELS;
                if window_end > right {
                    break;
                }
                let has_next_row = next_row_start + window_end.div_ceil(self.mcu_width) <= mcus.end;
                let y = row * self.mcu_height;
                discontinuity += self.row_explanation_loss(x, y, has_next_row).unwrap_or(0.0);
            }
        }
        narrow(discontinuity)
    }

    fn row_explanation_loss(&self, x: usize, y: usize, has_next_row: bool) -> Option<f64> {
        let here = self.explained_by_row_above(x, y)?;
        let nearby = (1..=NEIGHBOR_ROWS)
            .flat_map(|distance| [y.checked_sub(distance), Some(y + distance)])
            .chain([
                y.checked_sub(self.mcu_height),
                has_next_row.then_some(y + self.mcu_height),
            ])
            .flatten()
            .filter_map(|y| self.explained_by_row_above(x, y));
        Some(explanation_loss(here, nearby, WINDOW_PIXELS))
    }

    fn explained_by_row_above(&self, x: usize, y: usize) -> Option<f64> {
        let above = self.row_window(x, y.checked_sub(1)?)?;
        let below = self.row_window(x, y)?;
        let pairs = above.iter().copied().zip(below.iter().copied());
        Some(squared_correlation(pairs))
    }

    fn row_window(&self, x: usize, y: usize) -> Option<&[u8; WINDOW_PIXELS]> {
        let row_start = y / self.mcu_height * self.mcus_per_row;
        let first = row_start + x / self.mcu_width;
        let end = row_start + (x + WINDOW_PIXELS).div_ceil(self.mcu_width);
        let is_missing = |missing: &Range<usize>| missing.start < end && first < missing.end;
        if self.missing_mcus.iter().any(is_missing) {
            return None;
        }
        self.brightness.get(y * self.width + x..)?.first_chunk()
    }

    pub(super) fn column_scores(&self, count: usize, end: usize) -> Vec<f32> {
        let discontinuities = self.column_discontinuities(end.saturating_sub(count)..end);
        let drawn = end + count * (self.mcus_per_row - 1);
        let last = |first: usize| (drawn + self.mcus_per_row - first - 1) % self.mcus_per_row;
        (0..self.mcus_per_row)
            .map(|first| discontinuities[last(first)])
            .collect()
    }

    fn column_discontinuities(&self, mcus: Range<usize>) -> Vec<f32> {
        let rows = mcus.start.div_ceil(self.mcus_per_row)..mcus.end / self.mcus_per_row;
        let rows_at_once = (WINDOW_ROWS / self.mcu_height).max(1);
        let discontinuity_at = |column: usize| {
            let mut discontinuity = 0.0;
            for first_row in rows.clone().step_by(rows_at_once) {
                let window = first_row..first_row + rows_at_once;
                if (window.end - 1) * self.mcus_per_row + column + 1 >= mcus.end {
                    break;
                }
                discontinuity += self.column_explanation_loss(window, column);
            }
            narrow(discontinuity)
        };
        (0..self.mcus_per_row).map(discontinuity_at).collect()
    }

    fn column_explanation_loss(&self, rows: Range<usize>, column: usize) -> f64 {
        let explained = |x: usize| self.explained_by_column_before(rows.clone(), column, x);
        let edge = self.mcu_width;
        let nearby = [edge - 2, edge - 1, edge + 1, edge + 2]
            .into_iter()
            .map(explained);
        explanation_loss(explained(edge), nearby, WINDOW_ROWS)
    }

    fn explained_by_column_before(&self, rows: Range<usize>, column: usize, x: usize) -> f64 {
        squared_correlation(rows.flat_map(|row| {
            let mcu = row * self.mcus_per_row + column;
            (0..self.mcu_height).map(move |y| (self.pixel(mcu, x - 1, y), self.pixel(mcu, x, y)))
        }))
    }

    fn pixel(&self, mcu: usize, x: usize, y: usize) -> u8 {
        let (mcu, x) = (mcu + x / self.mcu_width, x % self.mcu_width);
        let (row, column) = (mcu / self.mcus_per_row, mcu % self.mcus_per_row);
        let y = row * self.mcu_height + y;
        let x = column * self.mcu_width + x;
        self.brightness
            .get(y * self.width + x)
            .copied()
            .unwrap_or(0)
    }
}

fn explanation_loss(here: f64, nearby: impl Iterator<Item = f64>, pixels: usize) -> f64 {
    let unexplained = |share: f64| 1.0 - share + MIN_UNEXPLAINED;
    let least_nearby = nearby.fold(1.0, f64::min);
    f64::from(to_f32(pixels)) / 2.0 * (unexplained(here) / unexplained(least_nearby)).ln()
}

fn squared_correlation(pairs: impl Iterator<Item = (u8, u8)>) -> f64 {
    let mut count = 0;
    let (mut sum, mut square_sum) = ([0, 0], [0, 0]);
    let mut product_sum = 0;
    for (first, second) in pairs {
        let (first, second) = (i32::from(first), i32::from(second));
        count += 1;
        sum[0] += first;
        sum[1] += second;
        square_sum[0] += first * first;
        square_sum[1] += second * second;
        product_sum += first * second;
    }
    let noise = NOISE_VARIANCE * f64::from(count) * f64::from(count);
    let variance = |of: usize| f64::from(count * square_sum[of] - sum[of] * sum[of]) + noise;
    let covariance = f64::from((count * product_sum - sum[0] * sum[1]).max(0));
    covariance * covariance / (variance(0) * variance(1))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "of a logarithm no such digit counts"
)]
fn narrow(value: f64) -> f32 {
    value as f32
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::ops::Range;

    use super::{JpegHeader, Raster};
    use crate::carve::{Scratch, to_usize};
    use crate::finding::ByteOffset;
    use crate::fixture::images::{Camera, TAKEN};

    fn shot(moved: (usize, usize)) -> Raster {
        let image = Camera::COMPACT.picture_moved((1024, 768), TAKEN, 0x5C0E_0000, moved);
        let src = &mut Cursor::new(&image);
        let len = image.len() as u64;
        let (header, _) = JpegHeader::read(src, ByteOffset::new(0), len, &mut Scratch::new())
            .expect("memory")
            .expect("a header");
        assert_eq!(to_usize(header.mcu_count()), 64 * 96);
        Raster::decode(&image, &header).expect("a picture")
    }

    fn joined(first: &Raster, second: &Raster, cut_mcu: usize) -> Raster {
        let brightness = (0..first.brightness.len())
            .map(|pixel| {
                let (x, y) = (pixel % first.width, pixel / first.width);
                let mcu = y / first.mcu_height * first.mcus_per_row + x / first.mcu_width;
                let shown = if mcu < cut_mcu { first } else { second };
                shown.brightness[pixel]
            })
            .collect();
        Raster {
            brightness,
            missing_mcus: Vec::new(),
            ..*first
        }
    }

    fn windows_in(rows: Range<usize>) -> impl Iterator<Item = Range<usize>> {
        (rows.start * 64..rows.end * 64)
            .step_by(97)
            .map(|mcu| mcu..mcu + 512)
    }

    #[test]
    fn a_picture_with_texture_goes_on_as_itself_and_as_no_other_shot() {
        let own = shot((0, 0));
        for mcus in windows_in(42..88) {
            let discontinuity = own.discontinuity(mcus.clone());
            assert!(discontinuity < -60.0, "{mcus:?}: {discontinuity}");
        }
        for moved in [(2, 0), (0, 2), (6, 4), (20, 9)] {
            let other = shot(moved);
            for mcus in windows_in(42..88) {
                let discontinuity = joined(&own, &other, mcus.start).discontinuity(mcus.clone());
                assert!(discontinuity > 60.0, "{moved:?}, {mcus:?}: {discontinuity}");
            }
        }
    }

    #[test]
    fn a_plain_sky_is_evidence_for_neither() {
        let [own, other] = [(0, 0), (6, 4)].map(shot);
        for mcus in windows_in(2..37) {
            for picture in [&own, &joined(&own, &other, mcus.start)] {
                let discontinuity = picture.discontinuity(mcus.clone());
                assert!(discontinuity.abs() < 30.0, "{mcus:?}: {discontinuity}");
            }
        }
    }

    #[test]
    fn lines_that_come_in_threes_are_no_discontinuity() {
        let own = shot((0, 0));
        let enlarged = Raster {
            brightness: own
                .brightness
                .chunks(own.width)
                .flat_map(|line| [line; 3])
                .take(768)
                .flatten()
                .copied()
                .collect(),
            ..own
        };
        for mcus in windows_in(2..88) {
            let discontinuity = enlarged.discontinuity(mcus.clone());
            assert!(discontinuity < 10.0, "{mcus:?}: {discontinuity}");
        }
    }
}
