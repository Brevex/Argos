#![expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "sizes and levels of a fixture are small, and its patterns are cut to a byte on purpose"
)]

use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::ops::{ControlFlow, Range};

use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use miniz_oxide::deflate::compress_to_vec_zlib;

use super::{NO_BAD_SECTORS, with_bytes};
use crate::carve::entropy::{DecoderPosition, JpegHeader, ScanSource};
use crate::carve::raster::decode_rgba;
use crate::carve::{self, PNG_SIGNATURE, Scratch, Verdict};
use crate::finding::{ByteOffset, ByteRange, Format, PixelImage};
use crate::triage::TriageLabel;

pub const TAKEN: &str = "2008:07:12 15:30:00";

const JPEG_QUALITY: u8 = 85;
const GOLDEN_RATIO_64: u64 = 0x9E37_79B9_7F4A_7C15;
const FREE_SPACE_SEED: u64 = 0x5DEE_CE66_D000_0001;

#[derive(Clone, Debug)]
pub struct Jpeg {
    restart_interval: u16,
    exif: Vec<Vec<u8>>,
    entropy_bytes: usize,
    has_tables: bool,
}

impl Default for Jpeg {
    fn default() -> Self {
        Self {
            restart_interval: 0,
            exif: Vec::new(),
            entropy_bytes: 2048,
            has_tables: true,
        }
    }
}

impl Jpeg {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_restart_interval(self, restart_interval: u16) -> Self {
        Self {
            restart_interval,
            ..self
        }
    }

    #[must_use]
    pub fn with_exif_thumbnail(mut self, thumbnail: &[u8]) -> Self {
        self.exif.push(exif_payload(thumbnail, false));
        self
    }

    #[must_use]
    pub fn with_capture(
        mut self,
        make: &str,
        model: &str,
        taken: &str,
        pixels: (u32, u32),
    ) -> Self {
        self.exif.push(exif_capture(make, model, taken, pixels));
        self
    }

    #[must_use]
    pub fn with_entropy_bytes(self, entropy_bytes: usize) -> Self {
        Self {
            entropy_bytes,
            ..self
        }
    }

    #[must_use]
    pub fn without_tables(self) -> Self {
        Self {
            has_tables: false,
            ..self
        }
    }

    #[must_use]
    pub fn build(self) -> Vec<u8> {
        const NOISE_BLOCK_BYTES: usize = 45;
        let blocks = self.entropy_bytes.div_ceil(NOISE_BLOCK_BYTES).max(1);
        let across = blocks.isqrt();
        let [width, height] = [across, blocks.div_ceil(across)]
            .map(|blocks| u16::try_from(blocks * 8).expect("a JPEG has at most 65,535 rows"));
        let pixels = Noise::new(GOLDEN_RATIO_64 ^ self.entropy_bytes as u64)
            .bytes(usize::from(width) * usize::from(height));
        let size = (width, height);
        let image = encode_jpeg(&pixels, size, ColorType::Luma, JPEG_QUALITY, |encoder| {
            encoder.set_restart_interval(self.restart_interval);
            for payload in self.exif {
                encoder
                    .add_app_segment(1, payload)
                    .expect("an EXIF segment has at most 65,533 bytes");
            }
        });
        if self.has_tables {
            image
        } else {
            without_huffman_tables(image)
        }
    }
}

fn encode_jpeg(
    pixels: &[u8],
    (width, height): (u16, u16),
    color: ColorType,
    quality: u8,
    configure: impl FnOnce(&mut Encoder<&mut Vec<u8>>),
) -> Vec<u8> {
    let mut image = Vec::new();
    let mut encoder = Encoder::new(&mut image, quality);
    configure(&mut encoder);
    encoder
        .encode(pixels, width, height, color)
        .expect("the pixels fill a picture that is not empty");
    image
}

fn without_huffman_tables(mut image: Vec<u8>) -> Vec<u8> {
    const NONSTANDARD_TABLES: u8 = 0x22;
    let is_marker = |code: u8| move |pair: &[u8]| pair == [0xFF, code];
    let last = |code| image.windows(2).rposition(is_marker(code));
    let frame = last(0xC0).expect("a frame header");
    let scan = last(0xDA).expect("a scan header");
    let tables = image[frame..].windows(2).position(is_marker(0xC4));
    let tables = frame + tables.expect("tables behind the frame header");
    image.drain(tables..scan);
    with_bytes(&image, tables + 6, &[NONSTANDARD_TABLES])
}

#[must_use]
pub fn photo_jpeg(width: u16, height: u16, seed: u64) -> Vec<u8> {
    photo_jpeg_with_quality(width, height, seed, JPEG_QUALITY)
}

#[must_use]
pub fn photo_jpeg_with_quality(width: u16, height: u16, seed: u64, quality: u8) -> Vec<u8> {
    let pixels = photo_luma(width, height, seed);
    let size = (width, height);
    encode_jpeg(&pixels, size, ColorType::Luma, quality, |_| {})
}

#[must_use]
pub fn photo_jpeg_with_restarts(width: u16, height: u16, seed: u64, interval: u16) -> Vec<u8> {
    let pixels = photo_luma(width, height, seed);
    let size = (width, height);
    encode_jpeg(&pixels, size, ColorType::Luma, JPEG_QUALITY, |encoder| {
        encoder.set_restart_interval(interval);
    })
}

#[must_use]
pub fn photo_jpeg_rgb(width: u16, height: u16, seed: u64) -> Vec<u8> {
    let pixels = photo_rgb(width, height, seed);
    let size = (width, height);
    encode_jpeg(&pixels, size, ColorType::Rgb, JPEG_QUALITY, |_| {})
}

#[must_use]
pub fn photo_jpeg_non_interleaved(width: u16, height: u16, seed: u64) -> Vec<u8> {
    let pixels = photo_rgb(width, height, seed);
    let size = (width, height);
    encode_jpeg(&pixels, size, ColorType::Rgb, JPEG_QUALITY, |encoder| {
        encoder.set_optimized_huffman_tables(true);
    })
}

#[must_use]
pub fn flat_jpeg(width: u16, height: u16) -> Vec<u8> {
    let pixels = vec![0x80; usize::from(width) * usize::from(height)];
    let size = (width, height);
    encode_jpeg(&pixels, size, ColorType::Luma, JPEG_QUALITY, |encoder| {
        encoder.set_optimized_huffman_tables(true);
    })
}

fn photo_luma(width: u16, height: u16, seed: u64) -> Vec<u8> {
    let mut subject = Noise::new(seed ^ GOLDEN_RATIO_64);
    let [slope_x, slope_y, offset, bands] = [(); 4].map(|()| u32::from(subject.next_byte()));
    let slope_x = slope_x % 200 + 25;
    let slope_y = slope_y % 200 + 25;
    let bands = bands % 5 + 1;
    let (across, down) = (u32::from(width), u32::from(height));
    with_grain(across, down, seed, |x, y| {
        x * slope_x / across + y * slope_y / down + offset + x * bands / across * 40
    })
}

fn photo_rgb(width: u16, height: u16, seed: u64) -> Vec<u8> {
    let (across, down) = (u32::from(width), u32::from(height));
    with_grain(across, down, seed, |x, y| x * 200 / across + y * 40 / down)
        .into_iter()
        .flat_map(|level| [level, level.wrapping_add(17), level.wrapping_sub(23)])
        .collect()
}

fn with_grain(width: u32, height: u32, seed: u64, shade: impl Fn(u32, u32) -> u32) -> Vec<u8> {
    let mut noise = Noise::new(seed);
    (0..width * height)
        .map(|at| (shade(at % width, at / width) + u32::from(noise.next_byte()) / 24) as u8)
        .collect()
}

#[must_use]
pub fn with_brightness_shift(image: &[u8], within: Range<usize>) -> Vec<u8> {
    let before = brightness(image).expect("a photograph");
    within
        .map(|at| with_bytes(image, at, &[image[at] ^ 1]))
        .find(|other| {
            brightness(other).is_some_and(|after| (1..15).contains(&after.abs_diff(before)))
        })
        .expect("a bit that changes the rest a little")
}

fn brightness(image: &[u8]) -> Option<u64> {
    let src = &mut Cursor::new(image);
    let end = image.len() as u64;
    let scratch = &mut Scratch::new();
    match carve::validate(Format::Jpeg, src, ByteOffset::new(0), end, scratch) {
        Ok(Verdict::Whole(len)) if len == end => {}
        _ => return None,
    }
    let picture = decode_rgba(Format::Jpeg, image)?;
    let sum: u64 = picture.rgba().iter().map(|level| u64::from(*level)).sum();
    Some(sum * 100 / picture.rgba().len() as u64)
}

#[derive(Clone, Copy, Debug)]
pub struct Camera {
    pub make: &'static str,
    pub model: &'static str,
    quality: u8,
    sampling: SamplingFactor,
    restart_interval: u16,
}

impl Camera {
    pub const COMPACT: Self = Self {
        make: "Argos",
        model: "Compact",
        quality: 92,
        sampling: SamplingFactor::F_2_1,
        restart_interval: 0,
    };

    pub const MARKED: Self = Self {
        model: "Marked",
        restart_interval: 4,
        ..Self::COMPACT
    };

    pub const TURNED: Self = Self {
        model: "Turned",
        sampling: SamplingFactor::F_1_2,
        ..Self::COMPACT
    };

    pub const UNCOMMON: Self = Self {
        model: "Uncommon",
        restart_interval: 24,
        ..Self::COMPACT
    };

    pub const PHONE: Self = Self {
        model: "Phone",
        quality: 88,
        sampling: SamplingFactor::F_2_2,
        ..Self::COMPACT
    };

    #[must_use]
    pub const fn with_quality(self, quality: u8) -> Self {
        Self { quality, ..self }
    }

    #[must_use]
    pub fn picture(&self, size: (usize, usize), taken: &str, seed: u64) -> Vec<u8> {
        self.picture_moved(size, taken, seed, (0, 0))
    }

    #[must_use]
    pub fn picture_moved(
        &self,
        size: (usize, usize),
        taken: &str,
        seed: u64,
        moved: (usize, usize),
    ) -> Vec<u8> {
        let scene = render_scene(size, seed, moved);
        self.write_file(&scene, &scene, taken)
    }

    #[must_use]
    pub fn cmyk_picture(&self, size: (usize, usize), seed: u64) -> Vec<u8> {
        let scene = render_scene(size, seed, (0, 0));
        let inks: Vec<u8> = scene
            .pixels
            .as_chunks()
            .0
            .iter()
            .flat_map(|&[red, green, blue]| [!red, !green, !blue, 0])
            .collect();
        self.encode_pixels(&inks, size, ColorType::CmykAsYcck)
    }

    #[must_use]
    pub fn letterboxed_picture(
        &self,
        size: (usize, usize),
        taken: &str,
        seed: u64,
        bar_rows: usize,
    ) -> Vec<u8> {
        let mut scene = render_scene(size, seed, (0, 0));
        let bar = bar_rows * scene.width * 3;
        let below = scene.pixels.len() - bar;
        scene.pixels[..bar].fill(0);
        scene.pixels[below..].fill(0);
        self.write_file(&scene, &scene, taken)
    }

    #[must_use]
    pub fn picture_with_wider_thumbnail(
        &self,
        (width, height): (usize, usize),
        taken: &str,
        seed: u64,
        rows: usize,
    ) -> Vec<u8> {
        let columns = rows * width / height;
        let surroundings = (width + 2 * columns, height + 2 * rows);
        let shown = render_scene(surroundings, seed, (0, 0));
        let picture = shown.cropped((columns, rows), (width, height));
        self.write_file(&picture, &shown, taken)
    }

    fn write_file(&self, picture: &RgbImage, shown: &RgbImage, taken: &str) -> Vec<u8> {
        const THUMBNAIL_SIZE: (usize, usize) = (160, 120);
        const JFIF_END: usize = 20;
        let size = (picture.width as u32, picture.height as u32);
        let thumbnail = self.encode(&shown.letterboxed_into(THUMBNAIL_SIZE));
        let exif = exif_capture(self.make, self.model, taken, size);
        let exif = segment(0xE1, &with_thumbnail(exif, &thumbnail));
        let encoded = self.encode(picture);
        assert_eq!(encoded[2..6], [0xFF, 0xE0, 0, 16], "a JFIF header");
        [&encoded[..2], &exif, &encoded[JFIF_END..]].concat()
    }

    fn encode(&self, image: &RgbImage) -> Vec<u8> {
        let size = (image.width, image.height);
        self.encode_pixels(&image.pixels, size, ColorType::Rgb)
    }

    fn encode_pixels(
        &self,
        pixels: &[u8],
        (width, height): (usize, usize),
        color: ColorType,
    ) -> Vec<u8> {
        let size = (width as u16, height as u16);
        encode_jpeg(pixels, size, color, self.quality, |encoder| {
            encoder.set_sampling_factor(self.sampling);
            encoder.set_restart_interval(self.restart_interval);
        })
    }
}

struct RgbImage {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl RgbImage {
    fn cropped(&self, (left, top): (usize, usize), (width, height): (usize, usize)) -> Self {
        let pixels = (top..top + height)
            .flat_map(|y| &self.pixels[(y * self.width + left) * 3..][..width * 3])
            .copied()
            .collect();
        Self {
            width,
            height,
            pixels,
        }
    }

    fn letterboxed_into(&self, (width, height): (usize, usize)) -> Self {
        let small = self.downscaled(
            width.min(height * self.width / self.height),
            height.min(width * self.height / self.width),
        );
        let (left, top) = ((width - small.width) / 2, (height - small.height) / 2);
        let mut pixels = vec![0; width * height * 3];
        for (row, y) in small.pixels.chunks_exact(small.width * 3).zip(top..) {
            let at = (y * width + left) * 3;
            pixels[at..at + row.len()].copy_from_slice(row);
        }
        Self {
            width,
            height,
            pixels,
        }
    }

    fn downscaled(&self, width: usize, height: usize) -> Self {
        let pixels = (0..width * height)
            .flat_map(|at| {
                let (x, y) = (at % width, at / width);
                let columns = x * self.width / width..(x + 1) * self.width / width;
                let rows = y * self.height / height..(y + 1) * self.height / height;
                self.mean_color(&columns, &rows)
            })
            .collect();
        Self {
            width,
            height,
            pixels,
        }
    }

    fn mean_color(&self, columns: &Range<usize>, rows: &Range<usize>) -> [u8; 3] {
        let count = (columns.len() * rows.len()).max(1);
        [0, 1, 2].map(|channel| {
            let sum: usize = rows
                .clone()
                .flat_map(|y| columns.clone().map(move |x| y * self.width + x))
                .map(|at| usize::from(self.pixels[at * 3 + channel]))
                .sum();
            (sum / count) as u8
        })
    }
}

struct Scene {
    sky: [i64; 3],
    ground: [i64; 3],
    horizon: usize,
    objects: Vec<SceneObject>,
}

struct SceneObject {
    columns: Range<usize>,
    rows: Range<usize>,
    color: [i64; 3],
    roughness: i64,
}

impl Scene {
    fn random((width, height): (usize, usize), noise: &mut Noise) -> Self {
        Self {
            sky: scene_color(noise, 130),
            ground: scene_color(noise, 50),
            horizon: height * (30 + noise.below(40)) / 100,
            objects: (0..3 + noise.below(5))
                .map(|_| SceneObject::random((width, height), noise))
                .collect(),
        }
    }

    fn object_at(&self, x: usize, y: usize) -> Option<&SceneObject> {
        self.objects
            .iter()
            .rfind(|object| object.rows.contains(&y) && object.columns.contains(&x))
    }
}

impl SceneObject {
    fn random((width, height): (usize, usize), noise: &mut Noise) -> Self {
        let (left, top) = (noise.below(width), noise.below(height));
        let across = width / 12 + noise.below(width / 4);
        let down = height / 12 + noise.below(height / 3);
        Self {
            columns: left..left + across,
            rows: top..top + down,
            color: scene_color(noise, 40),
            roughness: noise.below(3) as i64,
        }
    }
}

fn scene_color(noise: &mut Noise, darkest: i64) -> [i64; 3] {
    [(); 3].map(|()| darkest + noise.below(90) as i64)
}

fn render_scene((width, height): (usize, usize), seed: u64, moved: (usize, usize)) -> RgbImage {
    let mut noise = Noise::new(seed);
    let scene = Scene::random((width, height), &mut noise);
    if moved != (0, 0) {
        noise = Noise::new(!seed);
    }
    let mut pixels = Vec::with_capacity(width * height * 3);
    for y in moved.1..moved.1 + height {
        let haze = (y * 40 / height) as i64;
        let background = if y < scene.horizon {
            (scene.sky.map(|level| level + haze), 0)
        } else {
            (scene.ground, 2)
        };
        for x in moved.0..moved.0 + width {
            let (color, roughness) = scene
                .object_at(x, y)
                .map_or(background, |object| (object.color, object.roughness));
            let texture = surface_texture(seed, x, y, roughness);
            pixels.extend(color.map(|level| clamp_channel(level + texture + noise.jitter(5))));
        }
    }
    RgbImage {
        width,
        height,
        pixels,
    }
}

fn surface_texture(seed: u64, x: usize, y: usize, roughness: i64) -> i64 {
    let clouds = value_noise(seed, x, y, 8) / 8;
    if roughness == 0 {
        return clouds;
    }
    let grain = 5 * value_noise(seed, x, y, 5)
        + 5 * value_noise(seed, x, y, 3)
        + 6 * value_noise(seed, x, y, 1);
    clouds + roughness * grain / 48
}

fn value_noise(seed: u64, x: usize, y: usize, cell_bits: u32) -> i64 {
    let cell = 1 << cell_bits;
    let (across, down) = ((x % cell) as i64, (y % cell) as i64);
    let corner = |right: usize, below: usize| {
        let place = (y / cell + below) << 32 | (x / cell + right);
        i64::from(noise_at(seed, place as u64) as u8) - 128
    };
    let interpolate = |near: i64, far: i64, at: i64| near * (cell as i64 - at) + far * at;
    let above = interpolate(corner(0, 0), corner(1, 0), across);
    let below = interpolate(corner(0, 1), corner(1, 1), across);
    interpolate(above, below, down) >> (2 * cell_bits)
}

const EXIF_PREFIX: &[u8] = b"Exif\0\0";
const TIFF_HEADER: &[u8] = b"II\x2A\0\x08\0\0\0";
const TIFF_ASCII: u16 = 2;
const TIFF_SHORT: u16 = 3;
const TIFF_LONG: u16 = 4;
const TIFF_UNDEFINED: u16 = 7;

type TiffEntry = (u16, u16, u32, u32);

fn tiff_directory(entries: &[TiffEntry], next_at: u32) -> Vec<u8> {
    let mut directory = (entries.len() as u16).to_le_bytes().to_vec();
    for (tag, kind, count, value) in entries {
        directory.extend_from_slice(&tag.to_le_bytes());
        directory.extend_from_slice(&kind.to_le_bytes());
        directory.extend_from_slice(&count.to_le_bytes());
        directory.extend_from_slice(&value.to_le_bytes());
    }
    directory.extend_from_slice(&next_at.to_le_bytes());
    directory
}

fn thumbnail_directory(at: u32, thumbnail: &[u8]) -> Vec<u8> {
    const DIRECTORY_BYTES: u32 = 2 + 2 * 12 + 4;
    let entries = [
        (0x0201, TIFF_LONG, 1, at + DIRECTORY_BYTES),
        (0x0202, TIFF_LONG, 1, thumbnail.len() as u32),
    ];
    [&tiff_directory(&entries, 0), thumbnail].concat()
}

#[must_use]
pub fn exif_payload(thumbnail: &[u8], is_cyclic: bool) -> Vec<u8> {
    const FIRST_DIRECTORY_AT: u32 = 8;
    const SECOND_DIRECTORY_AT: u32 = 26;
    let next_at = if is_cyclic {
        FIRST_DIRECTORY_AT
    } else {
        SECOND_DIRECTORY_AT
    };
    let orientation = (0x0112, TIFF_SHORT, 1, 1);
    [
        EXIF_PREFIX,
        TIFF_HEADER,
        &tiff_directory(&[orientation], next_at),
        &thumbnail_directory(SECOND_DIRECTORY_AT, thumbnail),
    ]
    .concat()
}

#[must_use]
pub fn exif_capture(make: &str, model: &str, taken: &str, (width, height): (u32, u32)) -> Vec<u8> {
    const CAPTURE_AT: u32 = 50;
    const MAKE_AT: u32 = 92;
    let [make, model, taken] = [make, model, taken].map(|text| [text, "\0"].concat());
    let model_at = MAKE_AT + make.len() as u32;
    let taken_at = model_at + model.len() as u32;
    let camera = [
        (0x010F, TIFF_ASCII, make.len() as u32, MAKE_AT),
        (0x0110, TIFF_ASCII, model.len() as u32, model_at),
        (0x8769, TIFF_LONG, 1, CAPTURE_AT),
    ];
    let capture = [
        (0x9003, TIFF_ASCII, taken.len() as u32, taken_at),
        (0xA002, TIFF_LONG, 1, width),
        (0xA003, TIFF_LONG, 1, height),
    ];
    [
        EXIF_PREFIX,
        TIFF_HEADER,
        &tiff_directory(&camera, 0),
        &tiff_directory(&capture, 0),
        make.as_bytes(),
        model.as_bytes(),
        taken.as_bytes(),
    ]
    .concat()
}

fn with_thumbnail(mut exif: Vec<u8>, thumbnail: &[u8]) -> Vec<u8> {
    const NEXT_DIRECTORY_FIELD: usize = 52;
    exif.resize(exif.len().next_multiple_of(2), 0);
    let at = (exif.len() - EXIF_PREFIX.len()) as u32;
    [
        with_bytes(&exif, NEXT_DIRECTORY_FIELD, &at.to_le_bytes()),
        thumbnail_directory(at, thumbnail),
    ]
    .concat()
}

fn segment(marker: u8, payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len() + 2).expect("a segment has at most 65,535 bytes");
    [&[0xFF, marker], &len.to_be_bytes()[..], payload].concat()
}

#[must_use]
pub fn exif_end(picture: &[u8]) -> usize {
    assert_eq!(picture[2..4], [0xFF, 0xE1], "the EXIF comes first");
    4 + usize::from(u16::from_be_bytes([picture[4], picture[5]]))
}

#[must_use]
pub fn without_exif(picture: &[u8]) -> Vec<u8> {
    [&picture[..2], &picture[exif_end(picture)..]].concat()
}

#[must_use]
pub fn jpeg_header(image: &[u8]) -> (JpegHeader, DecoderPosition) {
    let src = &mut Cursor::new(image);
    let len = image.len() as u64;
    JpegHeader::read(src, ByteOffset::new(0), len, &mut Scratch::new())
        .expect(NO_BAD_SECTORS)
        .expect("a header")
}

#[must_use]
pub fn mcu_boundaries(image: &[u8]) -> Vec<usize> {
    let (header, data) = jpeg_header(image);
    let begin = data.byte_offset() as usize;
    let mut boundaries = vec![begin];
    let source = ScanSource {
        src: &mut Cursor::new(&image[begin..]),
        header: &header,
        limit: (image.len() - begin) as u64,
        scratch: &mut Scratch::new(),
    };
    let scan = source.follow(data, 0, |mcu| {
        boundaries.push(begin + mcu.next.byte_offset() as usize);
        ControlFlow::Continue(())
    });
    assert!(scan.expect(NO_BAD_SECTORS).is_complete());
    boundaries
}

#[must_use]
pub fn with_comment_aligning(image: &[u8], at: usize, align: usize) -> Vec<u8> {
    let spare = align - (at + 4) % align;
    let comment = segment(0xFE, &vec![b' '; spare]);
    [&image[..2], &comment, &image[2..]].concat()
}

#[must_use]
pub fn with_appended_images(picture: &[u8], others: &[impl AsRef<[u8]>], align: usize) -> Vec<u8> {
    const PREFIX: &[u8] = b"MPF\0";
    const INDEX_AT: usize = 2 + 4 + PREFIX.len();
    const ROWS_AT: usize = 50;
    const ROW_BYTES: usize = 16;
    const PRIMARY_IMAGE: u32 = 0x03_0000;
    const LARGE_THUMBNAIL: u32 = 0x01_0002;
    let rows_len = (1 + others.len()) * ROW_BYTES;
    let first_len = picture.len() + 4 + PREFIX.len() + ROWS_AT + rows_len;
    let entries = [
        (0xB000, TIFF_UNDEFINED, 4, u32::from_le_bytes(*b"0100")),
        (0xB001, TIFF_LONG, 1, 1 + others.len() as u32),
        (0xB002, TIFF_UNDEFINED, rows_len as u32, ROWS_AT as u32),
    ];
    let mut index = [PREFIX, TIFF_HEADER, &tiff_directory(&entries, 0)].concat();
    let mut add_row = |kind: u32, len: usize, at: usize| {
        let row = [kind, len as u32, at as u32, 0];
        index.extend(row.iter().flat_map(|value| value.to_le_bytes()));
    };
    add_row(PRIMARY_IMAGE, first_len, 0);
    let mut end = first_len;
    for other in others {
        let at = end.next_multiple_of(align);
        let len = other.as_ref().len();
        add_row(LARGE_THUMBNAIL, len, at - INDEX_AT);
        end = at + len;
    }
    let mut file = [&picture[..2], &segment(0xE2, &index), &picture[2..]].concat();
    assert_eq!(file.len(), first_len, "the index states another size");
    for other in others {
        file.resize(file.len().next_multiple_of(align), 0);
        file.extend_from_slice(other.as_ref());
    }
    file
}

#[must_use]
pub fn png(width: u32, height: u32) -> Vec<u8> {
    let scanlines = unfiltered_scanlines(width, height, |x, y| {
        [0, 1, 2].map(|channel| (((x * 3 + channel) * 7 + y * 13) % 251) as u8)
    });
    png_from_scanlines(width, height, &scanlines)
}

#[must_use]
pub fn noisy_png(width: u32, height: u32, seed: u64) -> Vec<u8> {
    let mut noise = Noise::new(seed);
    let scanlines = unfiltered_scanlines(width, height, |_, _| [(); 3].map(|()| noise.next_byte()));
    png_from_scanlines(width, height, &scanlines)
}

#[must_use]
pub fn photo_png(width: u16, height: u16, seed: u64, chunk_bytes: usize) -> Vec<u8> {
    let pixels = photo_luma(width, height, seed);
    let (width, height) = (u32::from(width), u32::from(height));
    let scanlines = unfiltered_scanlines(width, height, |x, y| {
        let luma = pixels[(y * width + x) as usize];
        [luma, luma / 2, !luma]
    });
    png_in_chunks(width, height, &scanlines, chunk_bytes)
}

#[must_use]
pub fn icon_png(size: u32, seed: u32) -> Vec<u8> {
    const PALETTE: [[u8; 3]; 4] = [[44, 62, 80], [52, 152, 219], [231, 76, 60], [236, 240, 241]];
    let cell = (size / 4).max(1);
    let scanlines = unfiltered_scanlines(size, size, |x, y| {
        let color = (x / cell + y / cell * 4 + seed) % 4;
        let [red, green, blue] = PALETTE[color as usize];
        [red, green, blue.wrapping_add((seed % 23) as u8)]
    });
    png_from_scanlines(size, size, &scanlines)
}

#[must_use]
pub fn png_from_scanlines(width: u32, height: u32, scanlines: &[u8]) -> Vec<u8> {
    png_in_chunks(width, height, scanlines, usize::MAX)
}

fn unfiltered_scanlines(
    width: u32,
    height: u32,
    mut pixel: impl FnMut(u32, u32) -> [u8; 3],
) -> Vec<u8> {
    const NO_FILTER: u8 = 0;
    let mut scanlines = Vec::new();
    for y in 0..height {
        scanlines.push(NO_FILTER);
        scanlines.extend((0..width).flat_map(|x| pixel(x, y)));
    }
    scanlines
}

fn png_in_chunks(width: u32, height: u32, scanlines: &[u8], chunk_bytes: usize) -> Vec<u8> {
    const TRUECOLOR: [u8; 5] = [8, 2, 0, 0, 0];
    assert!(width > 0 && height > 0, "a PNG needs both dimensions");
    let [width, height] = [width, height].map(u32::to_be_bytes);
    let mut image = PNG_SIGNATURE.to_vec();
    image.extend(png_chunk(
        *b"IHDR",
        &[&width[..], &height, &TRUECOLOR].concat(),
    ));
    for data in compress_to_vec_zlib(scanlines, 6).chunks(chunk_bytes) {
        image.extend(png_chunk(*b"IDAT", data));
    }
    image.extend(png_chunk(*b"IEND", &[]));
    image
}

fn png_chunk(kind: [u8; 4], data: &[u8]) -> Vec<u8> {
    let length = (data.len() as u32).to_be_bytes();
    let covered = [&kind, data].concat();
    let checksum = crc32fast::hash(&covered).to_be_bytes();
    [length.as_slice(), &covered, &checksum].concat()
}

pub fn update_png_checksums(image: &mut [u8]) {
    let mut at = PNG_SIGNATURE.len();
    while let Some(length) = image.get(at..).and_then(<[u8]>::first_chunk) {
        let checksum_at = at + 8 + u32::from_be_bytes(*length) as usize;
        let Some(covered) = image.get(at + 4..checksum_at) else {
            return;
        };
        let checksum = crc32fast::hash(covered).to_be_bytes();
        let Some(stored) = image.get_mut(checksum_at..checksum_at + 4) else {
            return;
        };
        stored.copy_from_slice(&checksum);
        at = checksum_at + 4;
    }
}

#[must_use]
pub fn idat_payload_offset(image: &[u8]) -> usize {
    let kind_at = image.windows(4).position(|kind| kind == b"IDAT");
    kind_at.expect("a PNG has an IDAT chunk") + 4
}

#[derive(Clone, Debug)]
pub struct Noise(u64);

impl Noise {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn next_byte(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_byte()).collect()
    }

    pub fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        (self.next_u64() % bound as u64) as usize
    }

    fn jitter(&mut self, amplitude: usize) -> i64 {
        self.below(2 * amplitude + 1) as i64 - amplitude as i64
    }
}

#[must_use]
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut noise = Noise::new(seed);
    (0..len).map(|_| noise.next_u64() as u8).collect()
}

fn noise_at(seed: u64, index: u64) -> u64 {
    let mut mixed = (seed ^ index).wrapping_add(GOLDEN_RATIO_64);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^ (mixed >> 31)
}

fn without_signature(previous: u8, byte: u8) -> u8 {
    match (previous, byte) {
        (0xFF, 0xD8) => 0x55,
        (0x89, b'P') => 0x51,
        _ => byte,
    }
}

#[derive(Clone, Debug)]
pub struct Disk {
    data: Vec<u8>,
}

impl Disk {
    #[must_use]
    pub fn zeroed(len: usize) -> Self {
        Self { data: vec![0; len] }
    }

    #[must_use]
    pub fn filled(len: usize) -> Self {
        let data = (0..len)
            .map(|at| ((at * 37 + 11) % 251) as u8)
            .map(|byte| if byte == PNG_SIGNATURE[0] { 0 } else { byte })
            .collect();
        Self { data }
    }

    #[must_use]
    pub fn noisy(len: usize, seed: u64) -> Self {
        let mut data = Noise::new(seed).bytes(len);
        for at in 1..len {
            data[at] = without_signature(data[at - 1], data[at]);
        }
        Self { data }
    }

    #[must_use]
    pub fn with(mut self, offset: usize, bytes: &[u8]) -> Self {
        self.data[offset..offset + bytes.len()].copy_from_slice(bytes);
        self
    }

    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }
}

#[derive(Clone, Debug)]
pub struct SparseDisk {
    pub len: u64,
    placed: Vec<(u64, Vec<u8>)>,
    position: u64,
}

impl SparseDisk {
    #[must_use]
    pub fn noisy(len: u64) -> Self {
        Self {
            len,
            placed: Vec::new(),
            position: 0,
        }
    }

    #[must_use]
    pub fn with(mut self, offset: u64, bytes: &[u8]) -> Self {
        let end = offset + bytes.len() as u64;
        assert!(end <= self.len, "{offset}..{end} runs past the medium");
        assert!(
            self.placed
                .iter()
                .all(|(start, placed)| { end <= *start || start + placed.len() as u64 <= offset }),
            "{offset}..{end} overlaps what was placed before"
        );
        self.placed.push((offset, bytes.to_vec()));
        self
    }

    #[must_use]
    pub fn read_extents(&self, extents: &[ByteRange]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for extent in extents {
            let at = bytes.len();
            bytes.resize(at + extent.len as usize, 0);
            self.fill(extent.start.get(), &mut bytes[at..]);
        }
        bytes
    }

    fn fill(&self, start: u64, buf: &mut [u8]) {
        const WORD_BYTES: u64 = 8;
        let word = |index| noise_at(FREE_SPACE_SEED, index).to_le_bytes();
        let end = start + buf.len() as u64;
        let filler = (start / WORD_BYTES..end.div_ceil(WORD_BYTES))
            .flat_map(word)
            .skip((start % WORD_BYTES) as usize);
        let mut previous = start.checked_sub(1).map_or(0, |before| {
            word(before / WORD_BYTES)[(before % WORD_BYTES) as usize]
        });
        for (slot, byte) in buf.iter_mut().zip(filler) {
            *slot = without_signature(previous, byte);
            previous = byte;
        }
        for (offset, placed) in &self.placed {
            let from = start.max(*offset);
            let to = end.min(offset + placed.len() as u64);
            if from < to {
                buf[(from - start) as usize..(to - start) as usize]
                    .copy_from_slice(&placed[(from - offset) as usize..(to - offset) as usize]);
            }
        }
    }
}

impl Read for SparseDisk {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.len.saturating_sub(self.position);
        let count = remaining.min(buf.len() as u64);
        self.fill(self.position, &mut buf[..count as usize]);
        self.position += count;
        Ok(count as usize)
    }
}

impl Seek for SparseDisk {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        };
        self.position = target.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

#[derive(Clone, Debug)]
pub struct Fragmented<D = Vec<u8>> {
    pub image: Vec<u8>,
    pub extents: Vec<ByteRange>,
    pub disk: D,
}

impl Fragmented {
    #[must_use]
    pub fn source(&self) -> Cursor<&[u8]> {
        Cursor::new(&self.disk)
    }

    #[must_use]
    pub fn planted_bytes(&self) -> Vec<u8> {
        self.extents
            .iter()
            .flat_map(|extent| &self.disk[extent.start.get() as usize..][..extent.len as usize])
            .copied()
            .collect()
    }
}

#[must_use]
pub fn fragmented(len: usize, image: &[u8], starts: &[usize], block: usize) -> Fragmented {
    let starts: Vec<u64> = starts.iter().map(|start| *start as u64).collect();
    let pieces = split_at_blocks(image, &starts, block);
    let disk = pieces
        .iter()
        .fold(Disk::noisy(len, FREE_SPACE_SEED), |disk, (start, piece)| {
            disk.with(*start as usize, piece)
        });
    Fragmented {
        image: image.to_vec(),
        extents: extents_of(&pieces),
        disk: disk.into_bytes(),
    }
}

#[must_use]
pub fn fragmented_on_sparse_disk(
    len: u64,
    image: &[u8],
    starts: &[u64],
    block: usize,
) -> Fragmented<SparseDisk> {
    let pieces = split_at_blocks(image, starts, block);
    let disk = pieces
        .iter()
        .fold(SparseDisk::noisy(len), |disk, (start, piece)| {
            disk.with(*start, piece)
        });
    Fragmented {
        image: image.to_vec(),
        extents: extents_of(&pieces),
        disk,
    }
}

fn split_at_blocks<'a>(image: &'a [u8], starts: &[u64], block: usize) -> Vec<(u64, &'a [u8])> {
    let (last, others) = starts.split_last().expect("an image has a piece");
    let piece_len = (image.len() / starts.len() / block).max(1) * block;
    let mut rest = image;
    let mut pieces = Vec::with_capacity(starts.len());
    for start in others {
        let (piece, behind) = rest.split_at(piece_len);
        pieces.push((*start, piece));
        rest = behind;
    }
    pieces.push((*last, rest));
    assert!(
        pieces
            .iter()
            .all(|(start, piece)| start % block as u64 == 0 && !piece.is_empty()),
        "every piece has bytes and begins at a block"
    );
    pieces
}

fn extents_of(pieces: &[(u64, &[u8])]) -> Vec<ByteRange> {
    pieces
        .iter()
        .map(|(start, piece)| ByteRange::new(ByteOffset::new(*start), piece.len() as u64))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SampleKind {
    Photograph,
    PhotographThumbnail,
    PhotographGreyscale,
    Icon,
    Sprite,
    UiChrome,
    HighResAsset,
}

impl SampleKind {
    pub const ALL: [Self; 7] = [
        Self::Photograph,
        Self::PhotographThumbnail,
        Self::PhotographGreyscale,
        Self::Icon,
        Self::Sprite,
        Self::UiChrome,
        Self::HighResAsset,
    ];

    #[must_use]
    pub fn expected_label(self) -> TriageLabel {
        match self {
            Self::Photograph | Self::PhotographThumbnail | Self::PhotographGreyscale => {
                TriageLabel::Photograph
            }
            Self::Icon | Self::Sprite | Self::UiChrome | Self::HighResAsset => {
                TriageLabel::SyntheticAsset
            }
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Photograph => "photograph",
            Self::PhotographThumbnail => "photo-thumbnail",
            Self::PhotographGreyscale => "photo-greyscale",
            Self::Icon => "icon",
            Self::Sprite => "sprite",
            Self::UiChrome => "ui-chrome",
            Self::HighResAsset => "high-res asset",
        }
    }
}

#[must_use]
pub fn sample(kind: SampleKind, seed: u64) -> PixelImage {
    let noise = &mut Noise::new(seed ^ (kind as u64).wrapping_mul(GOLDEN_RATIO_64));
    match kind {
        SampleKind::Photograph => {
            let size = [(640, 480), (800, 600), (1024, 768)][noise.below(3)];
            photograph(size, noise)
        }
        SampleKind::PhotographThumbnail => photograph((160, 120), noise),
        SampleKind::PhotographGreyscale => {
            let size = [(640, 480), (800, 600)][noise.below(2)];
            desaturated(&photograph(size, noise))
        }
        SampleKind::Icon => icon(noise),
        SampleKind::Sprite => sprite(noise),
        SampleKind::UiChrome => ui_chrome(noise),
        SampleKind::HighResAsset => high_res_asset(noise),
    }
}

struct Lighting {
    width: i64,
    height: i64,
    base: [i64; 3],
    slope_x: [i64; 3],
    slope_y: [i64; 3],
    bands: i64,
    band_amplitude: i64,
    spots: Vec<Spot>,
}

struct Spot {
    radius: i64,
    x: i64,
    y: i64,
    tint: [i64; 3],
}

impl Lighting {
    fn random((width, height): (usize, usize), noise: &mut Noise) -> Self {
        let shorter = width.min(height);
        Self {
            width: width as i64,
            height: height as i64,
            base: [(); 3].map(|()| 60 + noise.below(120) as i64),
            slope_x: [(); 3].map(|()| noise.jitter(60)),
            slope_y: [(); 3].map(|()| noise.jitter(60)),
            bands: 2 + noise.below(4) as i64,
            band_amplitude: 15 + noise.below(25) as i64,
            spots: (0..2 + noise.below(3))
                .map(|_| Spot {
                    radius: (shorter / 8 + noise.below(shorter / 4)) as i64,
                    x: noise.below(width) as i64,
                    y: noise.below(height) as i64,
                    tint: [(); 3].map(|()| noise.jitter(70)),
                })
                .collect(),
        }
    }

    fn levels_at(&self, x: i64, y: i64) -> [i64; 3] {
        let (half_width, half_height) = (self.width / 2, self.height / 2);
        let phase = x * self.bands * 314 / self.width + y * 157 / self.height;
        let band = self.band_amplitude * milli_sine(phase) / 1000;
        let corner = half_width * half_width + half_height * half_height;
        let vignette = -40 * squared_distance((x, y), (half_width, half_height)) / corner;
        let mut levels = [0, 1, 2].map(|channel: usize| {
            let across = self.slope_x[channel] * x / self.width;
            let down = self.slope_y[channel] * y / self.height;
            self.base[channel] + across + down + band + vignette
        });
        for spot in &self.spots {
            let reach = spot.radius * spot.radius;
            let distance = squared_distance((x, y), (spot.x, spot.y));
            if distance <= reach {
                for (level, tint) in levels.iter_mut().zip(spot.tint) {
                    *level += tint * (reach - distance) / reach;
                }
            }
        }
        levels
    }
}

fn squared_distance((x, y): (i64, i64), (other_x, other_y): (i64, i64)) -> i64 {
    let (across, down) = (x - other_x, y - other_y);
    across * across + down * down
}

fn milli_sine(centiradians: i64) -> i64 {
    const HALF_TURN: i64 = 314;
    let phase = centiradians % HALF_TURN;
    let product = 4 * phase * (HALF_TURN - phase);
    let sine = product * 1000 / (49_348 * 5 - product);
    if centiradians / HALF_TURN % 2 == 0 {
        sine
    } else {
        -sine
    }
}

fn photograph((width, height): (usize, usize), noise: &mut Noise) -> PixelImage {
    let lighting = Lighting::random((width, height), noise);
    let mut rgba = Vec::with_capacity(width * height * PixelImage::BYTES_PER_PIXEL);
    for y in 0..height as i64 {
        for x in 0..width as i64 {
            let levels = lighting.levels_at(x, y);
            rgba.extend(levels.map(|level| clamp_channel(level + noise.jitter(10))));
            rgba.push(u8::MAX);
        }
    }
    PixelImage::new(width as u32, height as u32, rgba)
}

fn desaturated(image: &PixelImage) -> PixelImage {
    let mut rgba = image.rgba().to_vec();
    for pixel in rgba.as_chunks_mut::<{ PixelImage::BYTES_PER_PIXEL }>().0 {
        let [red, green, blue, _] = pixel.map(u32::from);
        pixel[..3].fill(((77 * red + 150 * green + 29 * blue) >> 8) as u8);
    }
    PixelImage::new(image.width(), image.height(), rgba)
}

struct Canvas {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

impl Canvas {
    const TRANSPARENT: [u8; 4] = [0; 4];

    fn new(width: usize, height: usize, fill: [u8; 4]) -> Self {
        Self {
            width,
            height,
            rgba: fill.repeat(width * height),
        }
    }

    fn put(&mut self, x: usize, y: usize, color: [u8; 4]) {
        if x < self.width && y < self.height {
            let at = (y * self.width + x) * 4;
            self.rgba[at..at + 4].copy_from_slice(&color);
        }
    }

    fn fill_rect(
        &mut self,
        (left, top): (usize, usize),
        (width, height): (usize, usize),
        color: [u8; 4],
    ) {
        for y in top..top + height {
            for x in left..left + width {
                self.put(x, y, color);
            }
        }
    }

    fn fill_circle(&mut self, center: (usize, usize), radius: usize, color: [u8; 4]) {
        for y in center.1.saturating_sub(radius)..=center.1 + radius {
            for x in center.0.saturating_sub(radius)..=center.0 + radius {
                let (across, down) = (x.abs_diff(center.0), y.abs_diff(center.1));
                if across * across + down * down <= radius * radius {
                    self.put(x, y, color);
                }
            }
        }
    }

    fn into_image(self) -> PixelImage {
        PixelImage::new(self.width as u32, self.height as u32, self.rgba)
    }
}

fn icon(noise: &mut Noise) -> PixelImage {
    let edge = [16, 24, 32, 48, 64][noise.below(5)];
    let background = if noise.below(4) == 0 {
        flat_color(noise)
    } else {
        Canvas::TRANSPARENT
    };
    let mut canvas = Canvas::new(edge, edge, background);
    for _ in 0..=noise.below(3) {
        let color = flat_color(noise);
        if noise.below(2) == 0 {
            let radius = edge / 4 + noise.below(edge / 4);
            let center = [(); 2].map(|()| edge / 2 + noise.below(edge / 4));
            canvas.fill_circle(center.into(), radius, color);
        } else {
            let size = [(); 2].map(|()| edge / 3 + noise.below(edge / 3));
            let corner = size.map(|side| noise.below(edge - side + 1));
            canvas.fill_rect(corner.into(), size.into(), color);
        }
    }
    canvas.into_image()
}

fn sprite(noise: &mut Noise) -> PixelImage {
    let edge = 16 + noise.below(33);
    let cell = 2 + noise.below(3);
    let mut palette = vec![Canvas::TRANSPARENT];
    palette.extend((0..3 + noise.below(5)).map(|_| flat_color(noise)));
    let mut canvas = Canvas::new(edge, edge, Canvas::TRANSPARENT);
    for y in (0..edge).step_by(cell) {
        for x in (0..edge).step_by(cell) {
            let color = palette[noise.below(palette.len())];
            canvas.fill_rect((x, y), (cell, cell), color);
        }
    }
    canvas.into_image()
}

fn ui_chrome(noise: &mut Noise) -> PixelImage {
    let (width, height) = [(360, 640), (800, 600), (1280, 720)][noise.below(3)];
    let mut canvas = Canvas::new(width, height, flat_gray(noise, 230, 25));
    let bar_height = height / 12;
    let [red, green, blue, _] = flat_color(noise).map(i64::from);
    for y in 0..bar_height {
        let shade = (y * 40 / bar_height) as i64;
        let [red, green, blue] = [red, green, blue].map(|level| clamp_channel(level - shade));
        canvas.fill_rect((0, y), (width, 1), [red, green, blue, u8::MAX]);
    }
    for _ in 0..2 + noise.below(4) {
        let across = width / 3 + noise.below(width / 3);
        let down = height / 8 + noise.below(height / 6);
        let left = noise.below(width - across);
        let top = bar_height + noise.below(height - bar_height - down);
        draw_card(&mut canvas, (left, top), (across, down), noise);
    }
    for _ in 0..2 + noise.below(3) {
        let y = noise.below(height);
        canvas.fill_rect((0, y), (width, 1), flat_gray(noise, 180, 40));
    }
    canvas.into_image()
}

fn draw_card(
    canvas: &mut Canvas,
    (left, top): (usize, usize),
    (width, height): (usize, usize),
    noise: &mut Noise,
) {
    let border = flat_gray(noise, 120, 60);
    let paper = flat_gray(noise, 245, 10);
    let ink = flat_gray(noise, 60, 40);
    canvas.fill_rect((left, top), (width, height), border);
    canvas.fill_rect((left + 1, top + 1), (width - 2, height - 2), paper);
    for y in (top + 8..top + height - 4).step_by(9) {
        let dash = width / 2 + noise.below(width / 3);
        canvas.fill_rect((left + 8, y), (dash.min(width - 16), 3), ink);
    }
}

fn high_res_asset(noise: &mut Noise) -> PixelImage {
    let (width, height) = [(1920, 1080), (2560, 1440)][noise.below(2)];
    let [from, to] = [(); 2].map(|()| flat_color(noise));
    let is_radial = noise.below(2) == 0;
    let mut canvas = Canvas::new(width, height, Canvas::TRANSPARENT);
    for y in 0..height {
        for x in 0..width {
            let thousandths = if is_radial {
                let (across, down) = (x.abs_diff(width / 2), y.abs_diff(height / 2));
                let farthest = (width * width + height * height) / 4;
                ((across * across + down * down) * 1000 / farthest).min(1000)
            } else {
                x * 500 / width + y * 500 / height
            };
            canvas.put(x, y, blended(from, to, thousandths as i64));
        }
    }
    for _ in 0..3 + noise.below(4) {
        let color = flat_color(noise);
        if noise.below(2) == 0 {
            let radius = height / 8 + noise.below(height / 4);
            let center = [width, height].map(|side| noise.below(side));
            canvas.fill_circle(center.into(), radius, color);
        } else {
            let size = [width, height].map(|side| side / 6 + noise.below(side / 4));
            let corner = [width, height].map(|side| noise.below(side));
            canvas.fill_rect(corner.into(), size.into(), color);
        }
    }
    canvas.into_image()
}

fn blended(from: [u8; 4], to: [u8; 4], thousandths: i64) -> [u8; 4] {
    [0, 1, 2, 3].map(|channel: usize| {
        let [from, to] = [from, to].map(|color| i64::from(color[channel]));
        clamp_channel(from + (to - from) * thousandths / 1000)
    })
}

fn flat_color(noise: &mut Noise) -> [u8; 4] {
    let [red, green, blue] = [(); 3].map(|()| (40 + noise.below(200)) as u8);
    [red, green, blue, u8::MAX]
}

fn flat_gray(noise: &mut Noise, center: i64, spread: usize) -> [u8; 4] {
    let level = clamp_channel(center + noise.jitter(spread));
    [level, level, level, u8::MAX]
}

fn clamp_channel(level: i64) -> u8 {
    level.clamp(0, 255) as u8
}
