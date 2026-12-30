//! Synthetic images, and disks that hold them (`test-util` only).
//!
//! All are drawn from a seed, and none from a real photograph:
//!
//! - valid JPEG and PNG files, and deliberately corrupt ones;
//! - disks to plant them in, whole or in fragments;
//! - the labelled pictures triage is measured over ([`sample`]). A photograph
//!   there is what a sensor produces, and an asset what drawing tools produce.
//!   The pictures that grade the rules are other than those their thresholds
//!   came from (`A-EVAL-GATED`).
//!
//! What cannot be built as asked is a mistake in the test, and panics.
#![expect(
    clippy::missing_panics_doc,
    reason = "every builder here panics on what it cannot build, as the module says"
)]

use std::io::Cursor;
use std::ops::Range;

use miniz_oxide::deflate::compress_to_vec_zlib;

use crate::carve::raster::decode_rgba;
use crate::carve::{self, PNG_SIGNATURE, Scratch, Verdict};
use crate::finding::{ByteOffset, ByteRange, Format, PixelImage};
use crate::triage::TriageLabel;

/// A small JPEG that decodes: noise in grey, with what a file may carry beside
/// its picture.
#[derive(Clone, Debug)]
pub struct Jpeg {
    restart_interval: u16,
    exif: Vec<Vec<u8>>,
    entropy_bytes: usize,
    has_tables: bool,
}

impl Default for Jpeg {
    fn default() -> Self {
        Self::new()
    }
}

impl Jpeg {
    /// The quality the picture is encoded at.
    const QUALITY: u8 = 85;

    /// About how many bytes 64 pixels of noise take at [`Self::QUALITY`].
    const BLOCK_BYTES: usize = 45;

    /// A picture of about two kilobytes and nothing else.
    #[must_use]
    pub fn new() -> Self {
        Self {
            restart_interval: 0,
            exif: Vec::new(),
            entropy_bytes: 2048,
            has_tables: true,
        }
    }

    /// Puts a restart marker behind every `interval` units.
    #[must_use]
    pub fn with_restart_interval(mut self, interval: u16) -> Self {
        self.restart_interval = interval;
        self
    }

    /// Embeds `thumbnail` (itself JPEG bytes) in an EXIF `APP1` segment.
    #[must_use]
    pub fn with_exif_thumbnail(mut self, thumbnail: &[u8]) -> Self {
        self.exif.push(exif_app1_payload(thumbnail));
        self
    }

    /// Embeds an EXIF `APP1` segment describing the camera and the moment.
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

    /// Makes the picture as large as it takes for about `entropy_bytes` of
    /// data. Two numbers give two pictures, however close they are.
    #[must_use]
    pub fn with_entropy_bytes(mut self, entropy_bytes: usize) -> Self {
        self.entropy_bytes = entropy_bytes;
        self
    }

    /// Leaves out the tables its data is coded with, and names none that a
    /// decoder may know from the standard. Its markers are in order and its
    /// frame has a size, but it cannot be decoded.
    #[must_use]
    pub fn without_tables(mut self) -> Self {
        self.has_tables = false;
        self
    }

    /// Builds the JPEG byte stream.
    #[must_use]
    pub fn build(self) -> Vec<u8> {
        let blocks = self.entropy_bytes.div_ceil(Self::BLOCK_BYTES).max(1);
        let across = blocks.isqrt();
        let [width, height] = [across, blocks.div_ceil(across)]
            .map(|blocks| u16::try_from(blocks * 8).expect("a JPEG has at most 65,535 rows"));
        let mut noise = Noise::new(0x9E37_79B9_7F4A_7C15 ^ self.entropy_bytes as u64);
        let pixels: Vec<u8> = (0..usize::from(width) * usize::from(height))
            .map(|_| noise.next_byte())
            .collect();

        let mut out = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut out, Self::QUALITY);
        if self.restart_interval > 0 {
            encoder.set_restart_interval(self.restart_interval);
        }
        for payload in self.exif {
            encoder
                .add_app_segment(1, payload)
                .expect("an EXIF segment has at most 65,533 bytes");
        }
        encoder
            .encode(&pixels, width, height, jpeg_encoder::ColorType::Luma)
            .expect("the encoder takes any grey picture");
        if !self.has_tables {
            // Those of a thumbnail lie before the frame of the picture.
            let last = |code| {
                let marks = |pair: &[u8]| pair == [0xFF, code];
                out.windows(2)
                    .rposition(marks)
                    .expect("a JPEG has them all")
            };
            let (frame, scan) = (last(0xC0), last(0xDA));
            let tables = out[frame..]
                .windows(2)
                .position(|pair| pair == [0xFF, 0xC4]);
            let tables = frame + tables.expect("tables behind the frame");
            out.drain(tables..scan);
            // The numbers of its tables, behind the marker, the length, and the
            // count and number of the components. The standard has two of each
            // kind to offer (T.81 K.3), which decoders take for 0 and 1.
            out[tables + 6] = 0x22;
        }
        out
    }
}

/// A valid truecolor PNG of `width` x `height` with a pattern in a real
/// compressed `IDAT`.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    reason = "fixture byte patterns intentionally wrap modulo small primes"
)]
pub fn png(width: u32, height: u32) -> Vec<u8> {
    assert!(
        width > 0 && height > 0,
        "png fixture dimensions must be non-zero, got {width}x{height}"
    );
    let row_bytes = width as usize * 3;
    let mut raw = Vec::with_capacity((row_bytes + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0); // filter: none
        for x in 0..row_bytes {
            raw.push(((x * 7 + y * 13) % 251) as u8);
        }
    }
    png_from_scanlines(width, height, &raw)
}

/// Wraps scanlines that are already filtered into a truecolor PNG.
#[must_use]
pub fn png_from_scanlines(width: u32, height: u32, raw: &[u8]) -> Vec<u8> {
    png_in_chunks(width, height, raw, usize::MAX)
}

/// [`png_from_scanlines`] with its data in chunks of `chunk_bytes`.
fn png_in_chunks(width: u32, height: u32, raw: &[u8], chunk_bytes: usize) -> Vec<u8> {
    assert!(width > 0 && height > 0, "a png needs both dimensions");
    let mut out = PNG_SIGNATURE.to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    // 8-bit truecolor, deflate, adaptive filtering, no interlace.
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, *b"IHDR", &ihdr);
    for data in compress_to_vec_zlib(raw, 6).chunks(chunk_bytes) {
        chunk(&mut out, *b"IDAT", data);
    }
    chunk(&mut out, *b"IEND", &[]);
    out
}

/// `bytes` cut off after `keep` bytes.
#[must_use]
pub fn truncated(bytes: &[u8], keep: usize) -> Vec<u8> {
    assert!(
        keep <= bytes.len(),
        "cannot keep {keep} bytes of a {}-byte fixture",
        bytes.len()
    );
    bytes[..keep].to_vec()
}

/// `bytes` with a big-endian `u16` written at `at`.
#[must_use]
pub fn with_u16_be(bytes: &[u8], at: usize, value: u16) -> Vec<u8> {
    assert!(
        at + 2 <= bytes.len(),
        "cannot write u16 at {at} of a {}-byte fixture",
        bytes.len()
    );
    let mut out = bytes.to_vec();
    out[at..at + 2].copy_from_slice(&value.to_be_bytes());
    out
}

/// `bytes` with a big-endian `u32` written at `at`.
#[must_use]
pub fn with_u32_be(bytes: &[u8], at: usize, value: u32) -> Vec<u8> {
    assert!(
        at + 4 <= bytes.len(),
        "cannot write u32 at {at} of a {}-byte fixture",
        bytes.len()
    );
    let mut out = bytes.to_vec();
    out[at..at + 4].copy_from_slice(&value.to_be_bytes());
    out
}

/// A buffer of `len` zero bytes — the zero-filled structure variant.
#[must_use]
pub fn zero_filled(len: usize) -> Vec<u8> {
    vec![0_u8; len]
}

/// The payload of an EXIF `APP1` that embeds `thumbnail`. With `cyclic`, the
/// pointer to the next directory leads back to the first.
#[must_use]
pub fn exif_payload(thumbnail: &[u8], cyclic: bool) -> Vec<u8> {
    let mut payload = exif_app1_payload(thumbnail);
    if cyclic {
        // After the 6-byte EXIF header, the first directory begins at 8 and
        // holds a count and one entry of 12 bytes.
        const NEXT_IFD_PTR: usize = 6 + 22;
        payload[NEXT_IFD_PTR..NEXT_IFD_PTR + 4].copy_from_slice(&8_u32.to_le_bytes());
    }
    payload
}

/// `bytes` with every bit of the byte at `at` flipped.
#[must_use]
pub fn with_flipped_byte(bytes: &[u8], at: usize) -> Vec<u8> {
    assert!(
        at < bytes.len(),
        "cannot flip byte {at} of a {}-byte fixture",
        bytes.len()
    );
    let mut out = bytes.to_vec();
    out[at] ^= 0xFF;
    out
}

/// A synthetic medium with images at chosen offsets.
#[derive(Clone, Debug)]
pub struct Disk {
    data: Vec<u8>,
}

impl Disk {
    /// A disk of `len` filler bytes with no signature among them, so only what
    /// is placed is ever found.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "fixture byte patterns intentionally wrap modulo small primes"
    )]
    pub fn filled(len: usize) -> Self {
        let data = (0..len)
            .map(|i| {
                let byte = ((i * 37 + 11) % 251) as u8;
                if byte == 0xFF || byte == 0x89 {
                    0x00
                } else {
                    byte
                }
            })
            .collect();
        Self { data }
    }

    /// Places `bytes` at `offset`.
    #[must_use]
    pub fn with(mut self, offset: usize, bytes: &[u8]) -> Self {
        assert!(
            offset + bytes.len() <= self.data.len(),
            "placement at {offset}+{} runs past the {}-byte disk",
            bytes.len(),
            self.data.len()
        );
        self.data[offset..offset + bytes.len()].copy_from_slice(bytes);
        self
    }

    /// A disk of `len` pseudo-random bytes, as the free space of a used one.
    ///
    /// Unlike [`Disk::filled`] it holds `0xFF` bytes, which end picture data as
    /// unrelated data does.
    ///
    /// No signature is among them, so only what is placed gives a header. False
    /// footers stay, because reassembly has to cope with those.
    #[must_use]
    pub fn noisy(len: usize, seed: u64) -> Self {
        let mut noise = Noise::new(seed);
        let mut data: Vec<u8> = (0..len).map(|_| noise.next_byte()).collect();
        for index in 0..data.len().saturating_sub(1) {
            // Break any accidental JPEG SOI, keeping the byte high-entropy.
            if data[index] == 0xFF && data[index + 1] == 0xD8 {
                data[index + 1] = 0x55;
            }
            // Break any accidental PNG signature lead.
            if data[index] == 0x89 && data.get(index + 1) == Some(&b'P') {
                data[index + 1] = 0x51;
            }
        }
        Self { data }
    }

    /// The composed disk image.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }
}

/// Deterministic xorshift64 generator, so everything drawn here is its seed.
#[derive(Clone, Debug)]
pub struct Noise(u64);

impl Noise {
    /// A generator over `seed`; zero, which would never leave zero, reads as one.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    /// Next raw value.
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// The next pseudo-random byte.
    fn next_byte(&mut self) -> u8 {
        u8::try_from(self.next_u64() >> 56).unwrap_or(0)
    }

    /// Uniform index in `0..bound` (`bound` of zero yields zero).
    pub fn below(&mut self, bound: usize) -> usize {
        let bound = u64::try_from(bound).unwrap_or(u64::MAX);
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % bound).unwrap_or(0)
    }

    /// Uniform value in `-amplitude..=amplitude`.
    fn jitter(&mut self, amplitude: i64) -> i64 {
        if amplitude <= 0 {
            return 0;
        }
        let span = amplitude.unsigned_abs().saturating_mul(2).saturating_add(1);
        i64::try_from(self.next_u64() % span).unwrap_or(0) - amplitude
    }
}

/// Appends a PNG chunk with its CRC.
fn chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len())
        .unwrap_or_else(|_| panic!("chunk data of {} bytes exceeds u32", data.len()));
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let mut crc = crc32fast::Hasher::new();
    crc.update(&kind);
    crc.update(data);
    out.extend_from_slice(&crc.finalize().to_be_bytes());
}

/// The payload of an EXIF `APP1` (little-endian, two directories) that embeds
/// `thumbnail`.
fn exif_app1_payload(thumbnail: &[u8]) -> Vec<u8> {
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42_u16.to_le_bytes());
    tiff.extend_from_slice(&8_u32.to_le_bytes()); // IFD0 offset

    // IFD0: one entry (orientation), then the pointer to IFD1 at offset 26.
    tiff.extend_from_slice(&1_u16.to_le_bytes());
    ifd_entry(&mut tiff, 0x0112, 3, 1);
    tiff.extend_from_slice(&26_u32.to_le_bytes());

    // IFD1 at 26: thumbnail offset/length entries; data starts at 56.
    let thumb_offset = 56_u32;
    tiff.extend_from_slice(&2_u16.to_le_bytes());
    ifd_entry(&mut tiff, 0x0201, 4, thumb_offset);
    ifd_entry(
        &mut tiff,
        0x0202,
        4,
        u32::try_from(thumbnail.len())
            .unwrap_or_else(|_| panic!("thumbnail of {} bytes exceeds u32", thumbnail.len())),
    );
    tiff.extend_from_slice(&0_u32.to_le_bytes());
    debug_assert_eq!(tiff.len(), thumb_offset as usize);
    tiff.extend_from_slice(thumbnail);

    let mut payload = b"Exif\0\0".to_vec();
    payload.extend_from_slice(&tiff);
    payload
}

/// The payload of an EXIF `APP1` that names the camera and the moment.
///
/// `Make` and `Model` are in the first directory, and the date and the size in
/// the Exif one it points at, as a camera writes them. Texts longer than four
/// bytes lie elsewhere and are reached through an offset, which is where a
/// crafted file misleads.
#[must_use]
pub fn exif_capture(make: &str, model: &str, taken: &str, pixels: (u32, u32)) -> Vec<u8> {
    const HEADER_BYTES: u32 = 8;
    const ENTRY_BYTES: usize = 12;
    const TAG_MAKE: u16 = 0x010F;
    const TAG_MODEL: u16 = 0x0110;
    const TAG_EXIF_IFD: u16 = 0x8769;
    const TAG_DATETIME_ORIGINAL: u16 = 0x9003;
    const TAG_PIXEL_WIDTH: u16 = 0xA002;
    const TAG_PIXEL_HEIGHT: u16 = 0xA003;
    const TYPE_LONG: u16 = 4;

    // The texts come after both directories, so that their offsets are known
    // first.
    let make_bytes = format!("{make}\0").into_bytes();
    let model_bytes = format!("{model}\0").into_bytes();
    let taken_bytes = format!("{taken}\0").into_bytes();
    let ifd0_bytes = 2 + 3 * ENTRY_BYTES + 4;
    let exif_ifd = usize::try_from(HEADER_BYTES).unwrap_or(8) + ifd0_bytes;
    let exif_ifd_bytes = 2 + 3 * ENTRY_BYTES + 4;
    let text_at = exif_ifd + exif_ifd_bytes;
    let make_at = u32::try_from(text_at).unwrap_or(0);
    let model_at = make_at + u32::try_from(make_bytes.len()).unwrap_or(0);
    let taken_at = model_at + u32::try_from(model_bytes.len()).unwrap_or(0);

    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42_u16.to_le_bytes());
    tiff.extend_from_slice(&HEADER_BYTES.to_le_bytes());

    tiff.extend_from_slice(&3_u16.to_le_bytes());
    ifd_text_entry(&mut tiff, TAG_MAKE, make_bytes.len(), make_at);
    ifd_text_entry(&mut tiff, TAG_MODEL, model_bytes.len(), model_at);
    ifd_entry(
        &mut tiff,
        TAG_EXIF_IFD,
        TYPE_LONG,
        u32::try_from(exif_ifd).unwrap_or(0),
    );
    tiff.extend_from_slice(&0_u32.to_le_bytes()); // no IFD1

    debug_assert_eq!(tiff.len(), exif_ifd);
    tiff.extend_from_slice(&3_u16.to_le_bytes());
    ifd_text_entry(
        &mut tiff,
        TAG_DATETIME_ORIGINAL,
        taken_bytes.len(),
        taken_at,
    );
    ifd_entry(&mut tiff, TAG_PIXEL_WIDTH, TYPE_LONG, pixels.0);
    ifd_entry(&mut tiff, TAG_PIXEL_HEIGHT, TYPE_LONG, pixels.1);
    tiff.extend_from_slice(&0_u32.to_le_bytes());

    debug_assert_eq!(tiff.len(), text_at);
    tiff.extend_from_slice(&make_bytes);
    tiff.extend_from_slice(&model_bytes);
    tiff.extend_from_slice(&taken_bytes);

    let mut payload = b"Exif\0\0".to_vec();
    payload.extend_from_slice(&tiff);
    payload
}

/// `capture`, which [`exif_capture`] made, with `thumbnail` in a second
/// directory at its end.
fn with_thumbnail(mut capture: Vec<u8>, thumbnail: &[u8]) -> Vec<u8> {
    /// Before the first byte that offsets count from.
    const PREFIX: usize = b"Exif\0\0".len();
    /// Where the first directory, of three entries, says where the next is.
    const NEXT: usize = PREFIX + 8 + 2 + 3 * 12;
    const DIRECTORY: usize = 2 + 2 * 12 + 4;

    let offset = |at: usize| u32::try_from(at - PREFIX).expect("an EXIF segment is small");
    capture.resize(capture.len().next_multiple_of(2), 0);
    let directory = capture.len();
    capture[NEXT..NEXT + 4].copy_from_slice(&offset(directory).to_le_bytes());
    capture.extend_from_slice(&2_u16.to_le_bytes());
    ifd_entry(&mut capture, 0x0201, 4, offset(directory + DIRECTORY));
    let len = u32::try_from(thumbnail.len()).expect("a thumbnail is small");
    ifd_entry(&mut capture, 0x0202, 4, len);
    capture.extend_from_slice(&0_u32.to_le_bytes());
    capture.extend_from_slice(thumbnail);
    capture
}

/// Appends one 12-byte IFD entry whose `ASCII` value sits out of line.
fn ifd_text_entry(tiff: &mut Vec<u8>, tag: u16, len: usize, at: u32) {
    tiff.extend_from_slice(&tag.to_le_bytes());
    tiff.extend_from_slice(&2_u16.to_le_bytes());
    tiff.extend_from_slice(&u32::try_from(len).unwrap_or(0).to_le_bytes());
    tiff.extend_from_slice(&at.to_le_bytes());
}

/// Appends one 12-byte IFD entry with an inline value.
fn ifd_entry(tiff: &mut Vec<u8>, tag: u16, kind: u16, value: u32) {
    tiff.extend_from_slice(&tag.to_le_bytes());
    tiff.extend_from_slice(&kind.to_le_bytes());
    tiff.extend_from_slice(&1_u32.to_le_bytes());
    tiff.extend_from_slice(&value.to_le_bytes());
}

/// `picture` with `others` appended as cameras do: each from the next multiple
/// of `align` on, where an index in the file says it is.
#[must_use]
pub fn with_appended_images(picture: &[u8], others: &[impl AsRef<[u8]>], align: usize) -> Vec<u8> {
    const PREFIX: &[u8] = b"MPF\0";
    /// Bytes of the index before its rows: its header and three entries.
    const HEAD: usize = 8 + 2 + 3 * 12 + 4;
    const ROW: usize = 16;
    let number = |value: usize| u32::try_from(value).expect("a small fixture").to_le_bytes();
    let rows = ROW * (1 + others.len());
    let segment = PREFIX.len() + HEAD + rows + 2;
    let first = picture.len() + segment + 2;
    // Places in the file count from the index itself.
    let index_at = 2 + 4 + PREFIX.len();

    let mut out = picture[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE2]);
    out.extend_from_slice(&u16::try_from(segment).expect("short").to_be_bytes());
    out.extend_from_slice(PREFIX);
    out.extend_from_slice(b"II\x2A\0\x08\0\0\0\x03\0");
    for (tag, kind, count, value) in [
        (0xB000_u16, 7_u16, 4, *b"0100"),
        (0xB001, 4, 1, number(1 + others.len())),
        (0xB002, 7, rows, number(HEAD)),
    ] {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&number(count));
        out.extend_from_slice(&value);
    }
    out.extend_from_slice(&[0; 4]);
    let mut row = |kind, len, at| {
        out.extend_from_slice(&[number(kind), number(len), number(at), [0; 4]].concat());
    };
    row(0x03_0000, first, 0);
    let mut end = first;
    for other in others {
        let at = end.next_multiple_of(align);
        let len = other.as_ref().len();
        row(0x01_0002, len, at - index_at);
        end = at + len;
    }
    out.extend_from_slice(&picture[2..]);
    assert_eq!(
        out.len(),
        first,
        "the index took another size than it states"
    );
    for other in others {
        out.resize(out.len().next_multiple_of(align), 0);
        out.extend_from_slice(other.as_ref());
    }
    out
}

/// `image` with another bit somewhere in `within`, from which on the picture is a
/// little brighter or darker.
#[must_use]
pub fn with_brightness_shift(image: &[u8], within: Range<usize>) -> Vec<u8> {
    // How bright the picture is on the whole, when `image` is all of one.
    let brightness = |image: &[u8]| {
        let (src, end) = (&mut Cursor::new(image), image.len() as u64);
        let verdict = carve::validate(
            Format::Jpeg,
            src,
            ByteOffset::new(0),
            end,
            &mut Scratch::new(),
        );
        let is_whole = matches!(verdict, Ok(Verdict::Whole(length)) if length == end);
        let picture = is_whole.then(|| decode_rgba(Format::Jpeg, image))??;
        let sum: u64 = picture.rgba().iter().map(|value| u64::from(*value)).sum();
        Some(sum * 100 / picture.rgba().len() as u64)
    };
    let before = brightness(image).expect("a photograph");
    let mut others = within.map(|at| {
        let mut other = image.to_vec();
        other[at] ^= 1;
        other
    });
    let other = others.find(|other| {
        let is_near = |after: u64| (1..15).contains(&after.abs_diff(before));
        brightness(other).is_some_and(is_near)
    });
    other.expect("a bit that changes the rest a little")
}

/// A fragmented image on a disk, and the answer to check a recovery against.
#[derive(Clone, Debug)]
pub struct Fragmented {
    /// The whole image, as it was before being split.
    pub image: Vec<u8>,
    /// Where each fragment lies, in the order of the file.
    pub extents: Vec<ByteRange>,
    /// The composed disk.
    pub disk: Vec<u8>,
}

impl Fragmented {
    /// The disk as a seekable source.
    #[must_use]
    pub fn source(&self) -> std::io::Cursor<&[u8]> {
        std::io::Cursor::new(&self.disk)
    }

    /// The planted fragments, joined.
    #[must_use]
    pub fn planted_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.image.len());
        for extent in &self.extents {
            let start = usize::try_from(extent.start.get()).unwrap_or(usize::MAX);
            let len = usize::try_from(extent.len).unwrap_or(0);
            out.extend_from_slice(&self.disk[start..start + len]);
        }
        out
    }
}

/// Splits `image` into fragments that begin at `starts`, on a disk of `len`
/// bytes.
///
/// Every fragment but the last is a whole number of `block` bytes, as a file
/// system allocates them. `starts` is in the order of the file, so a later
/// fragment may lie at a lower offset.
#[must_use]
pub fn fragmented(len: usize, image: &[u8], starts: &[usize], block: usize) -> Fragmented {
    assert!(!starts.is_empty(), "a fragmented layout needs a start");
    assert!(block > 0, "the block size must be positive");
    for &start in starts {
        assert!(
            start % block == 0,
            "fragment start {start} is not a multiple of the {block}-byte block"
        );
    }

    let pieces = starts.len();
    let per_piece = (image.len() / pieces / block).max(1) * block;
    let mut extents = Vec::with_capacity(pieces);
    let mut disk = Disk::noisy(len, 0x5DEE_CE66_D000_0001);
    let mut at = 0_usize;
    for (index, &start) in starts.iter().enumerate() {
        let take = if index + 1 == pieces {
            image.len() - at
        } else {
            per_piece.min(image.len() - at)
        };
        assert!(take > 0, "fragment {index} would be empty");
        disk = disk.with(start, &image[at..at + take]);
        extents.push(ByteRange::new(ByteOffset::new(start as u64), take as u64));
        at += take;
    }
    assert_eq!(at, image.len(), "the fragments must cover the whole image");

    Fragmented {
        image: image.to_vec(),
        extents,
        disk: disk.into_bytes(),
    }
}

/// A JPEG of `width` x `height` with content like a photograph's.
///
/// Reassembly compares neighbouring rows, so its tests need this and not the
/// noise of a [`Jpeg`]: soft gradients with a fine texture, in which a wrong
/// splice shows.
#[must_use]
pub fn photo_jpeg(width: u16, height: u16, seed: u64) -> Vec<u8> {
    photo_jpeg_quality(width, height, seed, DEFAULT_PHOTO_QUALITY)
}

/// Quality [`photo_jpeg`] encodes at. The grain survives it, as in a
/// photograph.
const DEFAULT_PHOTO_QUALITY: u8 = 85;

/// [`photo_jpeg`] with restart markers every `interval` units.
///
/// A decoder can begin at one of them, so a fragment of such a file decodes
/// without the one before it.
#[must_use]
pub fn photo_jpeg_with_restarts(width: u16, height: u16, seed: u64, interval: u16) -> Vec<u8> {
    assert!(width > 0 && height > 0, "a photo needs both dimensions");
    assert!(interval > 0, "a restart interval of zero writes no markers");
    let pixels = photo_pixels(width, height, seed);
    let mut out = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, DEFAULT_PHOTO_QUALITY);
    encoder.set_restart_interval(interval);
    encoder
        .encode(&pixels, width, height, jpeg_encoder::ColorType::Luma)
        .expect("the fixture encoder accepts its own pixels");
    out
}

/// [`photo_jpeg`] at a chosen quality. Two qualities of one seed are one
/// picture in different bytes, which only a perceptual hash can tell.
#[must_use]
pub fn photo_jpeg_quality(width: u16, height: u16, seed: u64, quality: u8) -> Vec<u8> {
    let pixels = photo_pixels(width, height, seed);
    let mut out = Vec::new();
    let encoder = jpeg_encoder::Encoder::new(&mut out, quality);
    encoder
        .encode(&pixels, width, height, jpeg_encoder::ColorType::Luma)
        .expect("encoding a fixture photo must succeed");
    out
}

/// The luma [`photo_jpeg`] and its variants encode.
#[must_use]
fn photo_pixels(width: u16, height: u16, seed: u64) -> Vec<u8> {
    assert!(width > 0 && height > 0, "a photo needs both dimensions");
    let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height));
    let mut noise = Noise::new(seed);
    // The seed chooses the subject and not only the grain. Between two pictures
    // that differ in grain alone, a splice has no seam to find.
    let subject = Noise::new(seed ^ 0x9E37_79B9_7F4A_7C15);
    let mut subject = subject;
    let slope_x = u32::from(subject.next_byte()) % 200 + 25;
    let slope_y = u32::from(subject.next_byte()) % 200 + 25;
    let offset = u32::from(subject.next_byte());
    let bands = u32::from(subject.next_byte()) % 5 + 1;
    for y in 0..u32::from(height) {
        for x in 0..u32::from(width) {
            // Neighbouring rows are alike, which is what a seam breaks.
            let base = (x * slope_x / u32::from(width)
                + y * slope_y / u32::from(height)
                + offset
                + (x * bands / u32::from(width)) * 40)
                % 256;
            let texture = u32::from(noise.next_byte()) / 24;
            pixels.push(u8::try_from((base + texture) % 256).unwrap_or(0));
        }
    }
    pixels
}

/// A color JPEG that decodes, with the 2x2 chroma subsampling a camera writes.
#[must_use]
pub fn photo_jpeg_rgb(width: u16, height: u16, seed: u64) -> Vec<u8> {
    encoded_rgb(width, height, seed, |_| {})
}

/// [`photo_jpeg_rgb`] with each color in a scan of its own.
#[must_use]
pub fn photo_jpeg_non_interleaved(width: u16, height: u16, seed: u64) -> Vec<u8> {
    // Tables made for the picture are what this encoder does it for.
    encoded_rgb(width, height, seed, |encoder| {
        encoder.set_optimized_huffman_tables(true);
    })
}

/// The color picture of `seed`, encoded as `set_up` says.
fn encoded_rgb(
    width: u16,
    height: u16,
    seed: u64,
    set_up: impl FnOnce(&mut jpeg_encoder::Encoder<&mut Vec<u8>>),
) -> Vec<u8> {
    assert!(width > 0 && height > 0, "a photo needs both dimensions");
    let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height) * 3);
    let mut noise = Noise::new(seed);
    for y in 0..u32::from(height) {
        for x in 0..u32::from(width) {
            let base = (x * 200 / u32::from(width) + y * 40 / u32::from(height)) % 256;
            let texture = u32::from(noise.next_byte()) / 24;
            let value = u8::try_from((base + texture) % 256).unwrap_or(0);
            pixels.extend_from_slice(&[value, value.wrapping_add(17), value.wrapping_sub(23)]);
        }
    }

    let mut out = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, 85);
    set_up(&mut encoder);
    encoder
        .encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb)
        .expect("encoding a fixture photo must succeed");
    out
}

/// A camera, by what all of its files have in common.
///
/// Two pictures of one camera have the same tables and the same sampling, so
/// that the data of one decodes behind the beginning of the other.
#[derive(Clone, Copy, Debug)]
pub struct Camera {
    pub make: &'static str,
    pub model: &'static str,
    quality: u8,
    /// How many blocks of the brightness there are for one of each color.
    sampling: jpeg_encoder::SamplingFactor,
    /// MCUs between two restart markers, and none for zero.
    restarts: u16,
}

impl Camera {
    /// A compact camera of about 2008.
    pub const COMPACT: Self = Self {
        make: "Argos",
        model: "Compact",
        quality: 92,
        sampling: jpeg_encoder::SamplingFactor::F_2_1,
        restarts: 0,
    };

    /// Another one, which puts a restart marker behind every four units. One in
    /// eight did.
    pub const MARKED: Self = Self {
        model: "Marked",
        restarts: 4,
        ..Self::COMPACT
    };

    /// One that turns the pictures it took upright. The two blocks of a unit then lie one
    /// below the other. One in eight did.
    pub const TURNED: Self = Self {
        model: "Turned",
        sampling: jpeg_encoder::SamplingFactor::F_1_2,
        ..Self::COMPACT
    };

    /// One whose restart markers are as far apart as those of no other. So nothing but the
    /// header of one of its photographs reads the data of another.
    pub const UNCOMMON: Self = Self {
        model: "Uncommon",
        restarts: 24,
        ..Self::COMPACT
    };

    /// A telephone of some years later.
    pub const PHONE: Self = Self {
        make: "Argos",
        model: "Phone",
        quality: 88,
        sampling: jpeg_encoder::SamplingFactor::F_2_2,
        restarts: 0,
    };

    /// The same one with its pictures set to another `quality`. Only its quantizers are others
    /// then, so the data of either reads with the header of the other.
    #[must_use]
    pub const fn with_quality(self, quality: u8) -> Self {
        Self { quality, ..self }
    }

    /// The file it writes for a picture of `width` x `height`, `taken` at a date
    /// as EXIF has it. What is in the picture follows from `seed`.
    ///
    /// The EXIF comes first and holds a thumbnail. So what it takes to decode
    /// the picture lies some clusters into the file.
    #[must_use]
    pub fn picture(&self, width: u16, height: u16, taken: &str, seed: u64) -> Vec<u8> {
        self.picture_moved(width, height, taken, seed, (0, 0))
    }

    /// The file it writes for the same scene a moment later, when whoever holds
    /// the camera has `moved` it by so many pixels to the right and down.
    ///
    /// The noise of the sensor is another one unless nothing moved.
    #[must_use]
    pub fn picture_moved(
        &self,
        width: u16,
        height: u16,
        taken: &str,
        seed: u64,
        moved: (usize, usize),
    ) -> Vec<u8> {
        let pixels = scene(width.into(), height.into(), seed, moved);
        self.file(&pixels, (width, height), taken)
    }

    /// The file of a picture that has a black bar above and one below, both of `rows`
    /// pixels.
    #[must_use]
    pub fn letterboxed_picture(
        &self,
        width: u16,
        height: u16,
        taken: &str,
        seed: u64,
        rows: u16,
    ) -> Vec<u8> {
        let mut pixels = scene(width.into(), height.into(), seed, (0, 0));
        let bar = usize::from(width) * usize::from(rows) * 3;
        let below = pixels.len() - bar;
        pixels[..bar].fill(0);
        pixels[below..].fill(0);
        self.file(&pixels, (width, height), taken)
    }

    /// The file of a picture whose thumbnail shows more of the scene than it does: so many
    /// `rows` of pixels above and below, and as much more on both sides.
    ///
    /// Sensors have more pixels than the pictures of a camera, and it makes the thumbnail
    /// from what it likes.
    #[must_use]
    pub fn picture_with_wider_thumbnail(
        &self,
        width: u16,
        height: u16,
        taken: &str,
        seed: u64,
        rows: u16,
    ) -> Vec<u8> {
        let beside = u32::from(rows) * u32::from(width) / u32::from(height);
        let beside = u16::try_from(beside).expect("as many as the rows, about");
        let all = (width + 2 * beside, height + 2 * rows);
        let around = scene(all.0.into(), all.1.into(), seed, (0, 0));
        let lines = around.chunks_exact(usize::from(all.0) * 3);
        let lines = lines.skip(rows.into()).take(height.into());
        let own = usize::from(beside) * 3..usize::from(beside + width) * 3;
        let pixels: Vec<u8> = lines.flat_map(|line| &line[own.clone()]).copied().collect();
        self.file_with(&pixels, (width, height), taken, (&around, all))
    }

    /// The file it writes for `pixels`, three bytes each.
    fn file(&self, pixels: &[u8], size: (u16, u16), taken: &str) -> Vec<u8> {
        self.file_with(pixels, size, taken, (pixels, size))
    }

    /// The same with a thumbnail of what is `shown`, which is as large as that says.
    fn file_with(
        &self,
        pixels: &[u8],
        size: (u16, u16),
        taken: &str,
        (shown, shown_size): (&[u8], (u16, u16)),
    ) -> Vec<u8> {
        /// The size of the thumbnail in the EXIF of every camera. One of another shape
        /// has bars beside it.
        const THUMBNAIL: (u16, u16) = (160, 120);

        let small = letterboxed(shown, shown_size, THUMBNAIL);
        let thumbnail = self.encoded(&small, THUMBNAIL);
        let stated = (u32::from(size.0), u32::from(size.1));
        let exif = exif_capture(self.make, self.model, taken, stated);
        let exif = with_thumbnail(exif, &thumbnail);

        // Where others have the segment of JFIF, a camera has its EXIF.
        let bare = self.encoded(pixels, size);
        assert_eq!(bare[2..4], [0xFF, 0xE0], "the encoder begins with JFIF");
        let jfif = 2 + usize::from(u16::from_be_bytes([bare[4], bare[5]]));
        let segment = u16::try_from(exif.len() + 2).expect("a small thumbnail");
        let mut out = bare[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&segment.to_be_bytes());
        out.extend_from_slice(&exif);
        out.extend_from_slice(&bare[2 + jfif..]);
        out
    }

    fn encoded(&self, pixels: &[u8], (width, height): (u16, u16)) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut out, self.quality);
        encoder.set_sampling_factor(self.sampling);
        if self.restarts > 0 {
            encoder.set_restart_interval(self.restarts);
        }
        encoder
            .encode(pixels, width, height, jpeg_encoder::ColorType::Rgb)
            .expect("encoding a fixture photo must succeed");
        out
    }
}

/// What a camera sees outdoors: a plain sky, ground with texture of every size,
/// things with edges in front of both, and the noise of its sensor.
///
/// These take different numbers of bytes, and the horizon is a line across the
/// whole picture, as a wrong join is. The camera has `moved` by so many pixels to
/// the right and down.
fn scene(width: usize, height: usize, seed: u64, moved: (usize, usize)) -> Vec<u8> {
    /// Something in front: where it is, its color, and how rough it is.
    struct SceneObject {
        columns: std::ops::Range<usize>,
        rows: std::ops::Range<usize>,
        color: [i64; 3],
        grain: i64,
    }
    let color = |noise: &mut Noise, from: i64| {
        [(); 3].map(|()| from + i64::try_from(noise.below(90)).unwrap_or(0))
    };

    let mut noise = Noise::new(seed);
    let sky = color(&mut noise, 130);
    let ground = color(&mut noise, 50);
    let horizon = height * (30 + noise.below(40)) / 100;
    let objects: Vec<SceneObject> = (0..3 + noise.below(5))
        .map(|_| {
            let (left, top) = (noise.below(width), noise.below(height));
            let across = width / 12 + noise.below(width / 4);
            let down = height / 12 + noise.below(height / 3);
            SceneObject {
                columns: left..left + across,
                rows: top..top + down,
                color: color(&mut noise, 40),
                grain: i64::try_from(noise.below(3)).unwrap_or(0),
            }
        })
        .collect();
    if moved != (0, 0) {
        noise = Noise::new(!seed);
    }

    let mut pixels = Vec::with_capacity(width * height * 3);
    for y in moved.1..moved.1 + height {
        // The sky is brighter towards the horizon.
        let shade = i64::try_from(y * 40 / height).unwrap_or(0);
        let behind = if y < horizon {
            (sky.map(|level| level + shade), 0)
        } else {
            (ground, 2)
        };
        for x in moved.0..moved.0 + width {
            let covers =
                |object: &&SceneObject| object.rows.contains(&y) && object.columns.contains(&x);
            let in_front = objects.iter().rfind(covers);
            let (color, grain) = in_front.map_or(behind, |object| (object.color, object.grain));
            // Clouds everywhere, and what is rough at three sizes besides.
            let mut level = texture(seed, x, y, 8) / 8;
            if grain > 0 {
                let layers = [(5, 5), (3, 5), (1, 6)];
                let layers = layers.map(|(size, part)| part * texture(seed, x, y, size));
                level += grain * layers.iter().sum::<i64>() / 48;
            }
            pixels.extend(color.map(|color| clamp_channel(color + level + noise.jitter(5))));
        }
    }
    pixels
}

/// Smooth noise from -128 to 127: a random value at every corner of a grid of
/// `1 << size` pixels, and in between what lies between them.
fn texture(seed: u64, x: usize, y: usize, size: u32) -> i64 {
    let cell = 1_usize << size;
    let corner = |right: usize, down: usize| {
        let place = ((y >> size) + down) << 32 | ((x >> size) + right);
        i64::from(position_noise(seed, place as u64).to_le_bytes()[0]) - 128
    };
    let (across, down) = (x % cell, y % cell);
    let interpolate = |near: i64, far: i64, at: usize| {
        let at = i64::try_from(at).unwrap_or(0);
        near * ((1 << size) - at) + far * at
    };
    let above = interpolate(corner(0, 0), corner(1, 0), across);
    let below = interpolate(corner(0, 1), corner(1, 1), across);
    interpolate(above, below, down) >> (2 * size)
}

/// `pixels`, three bytes each, downscaled from one size to what fits into another, in
/// the middle of black bars where that has another shape.
fn letterboxed(pixels: &[u8], from: (u16, u16), to: (u16, u16)) -> Vec<u8> {
    let [width, height, across, down] = [from.0, from.1, to.0, to.1].map(u32::from);
    let within = |size: u32, most: u16| u16::try_from(size).unwrap_or(most).min(most);
    let filled = (
        within(down * width / height, to.0),
        within(across * height / width, to.1),
    );
    let small = downscaled(pixels, from, filled);
    let mut small = small.chunks_exact(usize::from(filled.0) * 3).peekable();
    let (left, top) = ((to.0 - filled.0) / 2, (to.1 - filled.1) / 2);
    let mut out = Vec::with_capacity(usize::from(to.0) * usize::from(to.1) * 3);
    for y in 0..to.1 {
        let row = small.next_if(|_| y >= top);
        let mut line = vec![0; usize::from(to.0) * 3];
        if let Some(row) = row {
            line[usize::from(left) * 3..][..row.len()].copy_from_slice(row);
        }
        out.extend(line);
    }
    out
}

/// `pixels`, three bytes each, downscaled from one size to another by the mean of
/// what each new pixel stands for.
fn downscaled(pixels: &[u8], from: (u16, u16), to: (u16, u16)) -> Vec<u8> {
    let [width, height, across, down] = [from.0, from.1, to.0, to.1].map(usize::from);
    let mut out = Vec::with_capacity(across * down * 3);
    for y in 0..down {
        let rows = y * height / down..(y + 1) * height / down;
        for x in 0..across {
            let columns = x * width / across..(x + 1) * width / across;
            let count = u32::try_from(rows.len() * columns.len())
                .unwrap_or(1)
                .max(1);
            for channel in 0..3 {
                let sum: u32 = rows
                    .clone()
                    .flat_map(|row| columns.clone().map(move |column| row * width + column))
                    .map(|pixel| u32::from(pixels[pixel * 3 + channel]))
                    .sum();
                out.push(u8::try_from(sum / count).unwrap_or(u8::MAX));
            }
        }
    }
    out
}

/// A grey JPEG without any detail, encoded with tables made for it, so that its
/// data is one long row of zeros.
#[must_use]
pub fn flat_jpeg(width: u16, height: u16) -> Vec<u8> {
    let pixels = vec![0x80; usize::from(width) * usize::from(height)];
    let mut out = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, DEFAULT_PHOTO_QUALITY);
    encoder.set_optimized_huffman_tables(true);
    encoder
        .encode(&pixels, width, height, jpeg_encoder::ColorType::Luma)
        .expect("encoding a fixture photo must succeed");
    out
}

/// A PNG whose `IDAT` does not compress, as that of a photograph. The one
/// [`png`] makes shrinks to almost nothing.
#[must_use]
pub fn noisy_png(width: u32, height: u32, seed: u64) -> Vec<u8> {
    assert!(width > 0 && height > 0, "a png needs both dimensions");
    let mut noise = Noise::new(seed);
    let mut raw = Vec::with_capacity((width as usize * 3 + 1) * height as usize);
    for _ in 0..height {
        // Filter type 0 (none), then the row's pixels.
        raw.extend_from_slice(&[0]);
        for _ in 0..width {
            raw.extend_from_slice(&[noise.next_byte(), noise.next_byte(), noise.next_byte()]);
        }
    }
    png_from_scanlines(width, height, &raw)
}

/// A PNG with content like a photograph's, its data in chunks of
/// `chunk_bytes`. Encoders write them of 8 to 64 KiB, or a single one.
#[must_use]
pub fn photo_png(width: u16, height: u16, seed: u64, chunk_bytes: usize) -> Vec<u8> {
    let pixels = photo_pixels(width, height, seed);
    let mut raw = Vec::with_capacity(pixels.len() * 3 + usize::from(height));
    for row in pixels.chunks(usize::from(width)) {
        raw.push(0); // PNG per-row filter: none.
        raw.extend(row.iter().flat_map(|&luma| [luma, luma / 2, !luma]));
    }
    png_in_chunks(u32::from(width), u32::from(height), &raw, chunk_bytes)
}

/// A PNG of flat colors with hard edges, as an icon: what every rule for
/// assets agrees on. `seed` varies the colors, so that a disk full of these
/// holds no two alike.
#[must_use]
pub fn icon_png(size: u32, seed: u32) -> Vec<u8> {
    assert!(size > 0, "an icon needs a non-zero size");
    let palette: [[u8; 3]; 4] = [[44, 62, 80], [52, 152, 219], [231, 76, 60], [236, 240, 241]];
    let block = (size / 4).max(1);
    let mut raw = Vec::with_capacity((size as usize * 3 + 1) * size as usize);
    for y in 0..size {
        raw.push(0); // PNG per-row filter: none.
        for x in 0..size {
            let cell = (x / block) + (y / block) * 4 + seed;
            let color = palette[(cell % 4) as usize];
            // The seed is in the colors themselves, or two seeds would give
            // one picture in another order.
            raw.extend_from_slice(&[color[0], color[1], color[2].wrapping_add((seed % 23) as u8)]);
        }
    }
    png_from_scanlines(size, size, &raw)
}

/// The filler of the eight bytes at `index`.
///
/// It depends on the position alone (`splitmix64`), so a medium is the same in
/// whatever order it is read. [`Noise`] is a stream and could not do that.
fn position_noise(seed: u64, index: u64) -> u64 {
    let mut z = (seed ^ index).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Bytes one [`position_noise`] supplies.
const FILLER_WORD_BYTES: u64 = 8;

/// The raw filler byte at `at`, before signatures are scrubbed.
fn filler_raw(seed: u64, at: u64) -> u8 {
    let lane = usize::try_from(at % FILLER_WORD_BYTES).unwrap_or(0);
    position_noise(seed, at / FILLER_WORD_BYTES).to_le_bytes()[lane]
}

/// Removes a signature that came about by chance, so that only placed images
/// give headers. `0xFF` itself stays, because it is what breaks an entropy
/// scan.
fn without_signature(previous: u8, byte: u8) -> u8 {
    match (previous, byte) {
        (0xFF, 0xD8) => 0x55,
        (0x89, b'P') => 0x51,
        _ => byte,
    }
}

/// A large medium that is never held in memory.
///
/// A test of how far reassembly searches needs a medium larger than the search.
/// This one makes its filler as it is read and holds only what was placed, so
/// fragments may lie hundreds of megabytes apart. Past its end it reads
/// nothing.
#[derive(Clone, Debug)]
pub struct SparseDisk {
    len: u64,
    seed: u64,
    /// Placements in ascending offset order, non-overlapping.
    placed: Vec<(u64, Vec<u8>)>,
    pos: u64,
}

impl SparseDisk {
    /// A medium of `len` filler bytes.
    #[must_use]
    pub fn noisy(len: u64, seed: u64) -> Self {
        Self {
            len,
            seed: if seed == 0 { 1 } else { seed },
            placed: Vec::new(),
            pos: 0,
        }
    }

    /// Places `bytes` at `offset`, where nothing lies yet.
    #[must_use]
    pub fn with(mut self, offset: u64, bytes: &[u8]) -> Self {
        let end = offset
            .checked_add(bytes.len() as u64)
            .expect("placement offset and length must not overflow");
        assert!(
            end <= self.len,
            "placement at {offset}+{} runs past the {}-byte medium",
            bytes.len(),
            self.len
        );
        let at = self.placed.partition_point(|(start, _)| *start < offset);
        if let Some((start, earlier)) = at.checked_sub(1).and_then(|i| self.placed.get(i)) {
            assert!(
                start + earlier.len() as u64 <= offset,
                "placement at {offset} overlaps the one at {start}"
            );
        }
        if let Some((start, _)) = self.placed.get(at) {
            assert!(
                end <= *start,
                "placement at {offset}+{} overlaps the one at {start}",
                bytes.len()
            );
        }
        self.placed.insert(at, (offset, bytes.to_vec()));
        self
    }

    /// Length of the medium in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the medium holds no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bytes `extents` name, joined.
    #[must_use]
    pub fn read_extents(&self, extents: &[ByteRange]) -> Vec<u8> {
        let mut out = Vec::new();
        for extent in extents {
            let len = usize::try_from(extent.len).expect("fixture extent lengths fit usize");
            let at = out.len();
            out.resize(at + len, 0);
            self.fill(extent.start.get(), &mut out[at..]);
        }
        out
    }

    /// Writes the medium's bytes from `start` into `buf`.
    fn fill(&self, start: u64, buf: &mut [u8]) {
        assert!(
            start.saturating_add(buf.len() as u64) <= self.len,
            "read of {} bytes at {start} runs past the {}-byte medium",
            buf.len(),
            self.len
        );
        let mut lane = usize::try_from(start % FILLER_WORD_BYTES).unwrap_or(0);
        let mut word = position_noise(self.seed, start / FILLER_WORD_BYTES).to_le_bytes();
        // Whether a byte is scrubbed depends on the one before it.
        let mut previous = if start == 0 {
            0
        } else {
            filler_raw(self.seed, start - 1)
        };
        for (at, slot) in (start..).zip(buf.iter_mut()) {
            if lane == word.len() {
                lane = 0;
                word = position_noise(self.seed, at / FILLER_WORD_BYTES).to_le_bytes();
            }
            let raw = word[lane];
            *slot = without_signature(previous, raw);
            previous = raw;
            lane += 1;
        }

        // Placements overwrite the filler under them.
        let end = start + buf.len() as u64;
        let first = self
            .placed
            .partition_point(|(offset, bytes)| offset + bytes.len() as u64 <= start);
        for (offset, bytes) in self.placed.iter().skip(first) {
            if *offset >= end {
                break;
            }
            let from = offset.max(&start);
            let to = (offset + bytes.len() as u64).min(end);
            let into = usize::try_from(from - start).unwrap_or(0);
            let taken = usize::try_from(to - from).unwrap_or(0);
            let cut = usize::try_from(from - offset).unwrap_or(0);
            buf[into..into + taken].copy_from_slice(&bytes[cut..cut + taken]);
        }
    }
}

impl std::io::Read for SparseDisk {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.len.saturating_sub(self.pos);
        let want = (buf.len() as u64).min(remaining);
        let want = usize::try_from(want).unwrap_or(0);
        if want == 0 {
            return Ok(0);
        }
        self.fill(self.pos, &mut buf[..want]);
        self.pos += want as u64;
        Ok(want)
    }
}

impl std::io::Seek for SparseDisk {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom;
        let target = match pos {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
        };
        let Some(target) = target else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek before the start of the medium",
            ));
        };
        self.pos = target;
        Ok(target)
    }
}

/// A fragmented image planted on a [`SparseDisk`], with the answer.
#[derive(Clone, Debug)]
pub struct Planted {
    /// The whole image, as it was before being split.
    pub image: Vec<u8>,
    /// Where each fragment lies, in the order of the file.
    pub extents: Vec<ByteRange>,
    /// The composed medium.
    pub disk: SparseDisk,
}

impl Planted {
    /// The medium as a seekable source.
    #[must_use]
    pub fn source(&self) -> SparseDisk {
        self.disk.clone()
    }

    /// The planted fragments, joined.
    #[must_use]
    pub fn planted_bytes(&self) -> Vec<u8> {
        self.disk.read_extents(&self.extents)
    }
}

/// [`fragmented`] on a [`SparseDisk`].
#[must_use]
pub fn planted(len: u64, image: &[u8], starts: &[u64], block: u64) -> Planted {
    assert!(!starts.is_empty(), "a planted layout needs a start");
    assert!(block > 0, "the block size must be positive");
    for &start in starts {
        assert!(
            start % block == 0,
            "fragment start {start} is not a multiple of the {block}-byte block"
        );
    }

    let pieces = starts.len();
    let block_len = usize::try_from(block).expect("fixture block sizes fit usize");
    let per_piece = (image.len() / pieces / block_len).max(1) * block_len;
    let mut extents = Vec::with_capacity(pieces);
    let mut disk = SparseDisk::noisy(len, 0x5DEE_CE66_D000_0001);
    let mut at = 0_usize;
    for (index, &start) in starts.iter().enumerate() {
        let take = if index + 1 == pieces {
            image.len() - at
        } else {
            per_piece.min(image.len() - at)
        };
        assert!(take > 0, "fragment {index} would be empty");
        disk = disk.with(start, &image[at..at + take]);
        extents.push(ByteRange::new(ByteOffset::new(start), take as u64));
        at += take;
    }
    assert_eq!(at, image.len(), "the fragments must cover the whole image");

    Planted {
        image: image.to_vec(),
        extents,
        disk,
    }
}

/// Recomputes the checksum of every chunk of the PNG in `image`, for as long as
/// the lengths they state stay inside it.
pub fn update_png_checksums(image: &mut [u8]) {
    let mut at = PNG_SIGNATURE.len();
    while let Some(raw) = image.get(at..at + 4) {
        let length = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
        let Some(covered) = image.get(at + 4..at + 8 + length) else {
            return;
        };
        let checksum = crc32fast::hash(covered).to_be_bytes();
        at += 8 + length;
        let Some(stored) = image.get_mut(at..at + 4) else {
            return;
        };
        stored.copy_from_slice(&checksum);
        at += 4;
    }
}

/// Where the content of the first `IDAT` begins in a PNG.
#[must_use]
pub fn idat_payload_offset(bytes: &[u8]) -> usize {
    let mut at = 8; // past the signature
    while at + 8 <= bytes.len() {
        let len =
            u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
        let kind = &bytes[at + 4..at + 8];
        if kind == b"IDAT" {
            return at + 8;
        }
        at += 12 + len;
    }
    panic!("the fixture PNG has no IDAT chunk");
}

/// The kinds the corpus is measured over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SampleKind {
    /// A camera-class photograph.
    Photograph,
    /// A photograph at thumbnail resolution — small is not synthetic.
    PhotographThumbnail,
    /// A monochrome photograph. Without color, it is the one most easily taken
    /// for flat artwork.
    PhotographGreyscale,
    /// A small icon: flat shapes, transparency.
    Icon,
    /// Pixel-art sprite: few colors, transparent background.
    Sprite,
    /// Application or web UI chrome: bars, cards, separators, text-like rows.
    UiChrome,
    /// A large vector-like asset, which its size cannot tell from a photograph.
    HighResAsset,
}

impl SampleKind {
    /// Every kind, in a fixed order.
    pub const ALL: [Self; 7] = [
        Self::Photograph,
        Self::PhotographThumbnail,
        Self::PhotographGreyscale,
        Self::Icon,
        Self::Sprite,
        Self::UiChrome,
        Self::HighResAsset,
    ];

    /// The label that triage has to give it.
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

    /// Its position in [`SampleKind::ALL`], which keeps the seeds of two kinds
    /// apart.
    #[must_use]
    pub fn index(self) -> u8 {
        Self::ALL
            .iter()
            .position(|other| *other == self)
            .and_then(|at| u8::try_from(at).ok())
            .unwrap_or(0)
    }

    /// Short name for tables.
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

/// One labeled sample.
#[derive(Clone, Debug)]
pub struct Labeled {
    /// The image.
    pub image: PixelImage,
    /// The kind it was drawn from.
    pub kind: SampleKind,
}

/// Draws the sample of `kind` at `seed`.
#[must_use]
pub fn sample(kind: SampleKind, seed: u64) -> Labeled {
    let mut noise = Noise::new(seed ^ u64::from(kind.index()).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let image = match kind {
        SampleKind::Photograph => {
            let (w, h) = [(640, 480), (800, 600), (1024, 768)][noise.below(3)];
            photograph(w, h, &mut noise)
        }
        SampleKind::PhotographThumbnail => photograph(160, 120, &mut noise),
        SampleKind::PhotographGreyscale => {
            let (w, h) = [(640, 480), (800, 600)][noise.below(2)];
            desaturated(&photograph(w, h, &mut noise))
        }
        SampleKind::Icon => icon(&mut noise),
        SampleKind::Sprite => sprite(&mut noise),
        SampleKind::UiChrome => ui_chrome(&mut noise),
        SampleKind::HighResAsset => high_res_asset(&mut noise),
    };
    Labeled { image, kind }
}

/// A mutable RGBA canvas the generators draw on.
struct Canvas {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

impl Canvas {
    fn new(width: usize, height: usize, fill: [u8; 4]) -> Self {
        let mut rgba = Vec::with_capacity(width * height * 4);
        for _ in 0..width * height {
            rgba.extend_from_slice(&fill);
        }
        Self {
            width,
            height,
            rgba,
        }
    }

    fn put(&mut self, x: usize, y: usize, color: [u8; 4]) {
        if x < self.width && y < self.height {
            let at = (y * self.width + x) * 4;
            self.rgba[at..at + 4].copy_from_slice(&color);
        }
    }

    fn fill_rect(&mut self, x0: usize, y0: usize, w: usize, h: usize, color: [u8; 4]) {
        for y in y0..(y0 + h).min(self.height) {
            for x in x0..(x0 + w).min(self.width) {
                self.put(x, y, color);
            }
        }
    }

    fn fill_circle(&mut self, cx: usize, cy: usize, radius: usize, color: [u8; 4]) {
        let radius_squared = radius.saturating_mul(radius);
        for y in cy.saturating_sub(radius)..(cy + radius + 1).min(self.height) {
            let dy = y.abs_diff(cy);
            for x in cx.saturating_sub(radius)..(cx + radius + 1).min(self.width) {
                let dx = x.abs_diff(cx);
                if dx * dx + dy * dy <= radius_squared {
                    self.put(x, y, color);
                }
            }
        }
    }

    fn into_image(self) -> PixelImage {
        PixelImage::new(
            u32::try_from(self.width).unwrap_or(0),
            u32::try_from(self.height).unwrap_or(0),
            self.rgba,
        )
    }
}

fn clamp_channel(value: i64) -> u8 {
    u8::try_from(value.clamp(0, 255)).unwrap_or(0)
}

/// What a sensor produces: soft shading, varied hues, objects, and noise on
/// every pixel.
fn photograph(width: usize, height: usize, noise: &mut Noise) -> PixelImage {
    let span_x = i64::try_from(width).unwrap_or(1).max(1);
    let span_y = i64::try_from(height).unwrap_or(1).max(1);

    // Scene parameters: per-channel gradients and band structure.
    let base: [i64; 3] = std::array::from_fn(|_| 60 + i64::try_from(noise.below(120)).unwrap_or(0));
    let slope_x: [i64; 3] = std::array::from_fn(|_| noise.jitter(60));
    let slope_y: [i64; 3] = std::array::from_fn(|_| noise.jitter(60));
    let bands = 2 + i64::try_from(noise.below(4)).unwrap_or(0);
    let band_amp = 15 + i64::try_from(noise.below(25)).unwrap_or(0);

    // A few soft blobs standing in for subjects.
    let short = span_x.min(span_y);
    let mut blobs = Vec::new();
    for _ in 0..2 + noise.below(3) {
        let radius = short / 8 + i64::try_from(noise.below(width.min(height) / 4)).unwrap_or(0);
        blobs.push((
            i64::try_from(noise.below(width)).unwrap_or(0),
            i64::try_from(noise.below(height)).unwrap_or(0),
            radius.max(1),
            [noise.jitter(70), noise.jitter(70), noise.jitter(70)],
        ));
    }

    let half_x = span_x / 2;
    let half_y = span_y / 2;
    let corner = half_x * half_x + half_y * half_y;
    let mut rgba = Vec::with_capacity(width * height * PixelImage::BYTES_PER_PIXEL);
    for fy in 0..span_y {
        for fx in 0..span_x {
            // Low-frequency band shading shared by the channels.
            let phase = (fx * bands * 314 / span_x + fy * 157 / span_y) % 628;
            let band = band_amp * sin_milli(phase) / 1000;
            // Vignette: darker toward the corners, as lenses are.
            let dx = fx - half_x;
            let dy = fy - half_y;
            let vignette = -40 * (dx * dx + dy * dy) / corner.max(1);

            let mut px = [0_u8; 4];
            px[3] = u8::MAX;
            for (channel, value) in px[..3].iter_mut().enumerate() {
                let mut level = base[channel]
                    + slope_x[channel] * fx / span_x
                    + slope_y[channel] * fy / span_y
                    + band
                    + vignette;
                for (bx, by, radius, tint) in &blobs {
                    let (dx, dy) = (fx - bx, fy - by);
                    let distance = dx * dx + dy * dy;
                    let reach = radius * radius;
                    if distance <= reach {
                        // Soft falloff toward the blob edge.
                        level += tint[channel] * (reach - distance) / reach;
                    }
                }
                // Sensor noise: independent per pixel and channel.
                level += noise.jitter(10);
                *value = clamp_channel(level);
            }
            rgba.extend_from_slice(&px);
        }
    }
    PixelImage::new(
        u32::try_from(width).unwrap_or(0),
        u32::try_from(height).unwrap_or(0),
        rgba,
    )
}

/// `image` in grey, with its luminance and its grain.
fn desaturated(image: &PixelImage) -> PixelImage {
    let mut rgba = image.rgba().to_vec();
    for px in rgba.as_chunks_mut::<{ PixelImage::BYTES_PER_PIXEL }>().0 {
        let luma = u8::try_from(
            ((77 * u32::from(px[0]) + 150 * u32::from(px[1]) + 29 * u32::from(px[2])) >> 8)
                .min(255),
        )
        .unwrap_or(0);
        px[0] = luma;
        px[1] = luma;
        px[2] = luma;
    }
    PixelImage::new(image.width(), image.height(), rgba)
}

/// Integer sine: `sin(phase/100)` scaled by 1000, phase in `0..628`.
fn sin_milli(phase: i64) -> i64 {
    // Bhaskara I approximation, exact enough for shading.
    let phase = phase.rem_euclid(628);
    let (phase, sign) = if phase < 314 {
        (phase, 1)
    } else {
        (phase - 314, -1)
    };
    sign * 4 * phase * (314 - phase) * 1000 / (49348 * 5 - phase * (314 - phase) * 4)
}

/// A flat-shape icon, usually on a transparent canvas.
fn icon(noise: &mut Noise) -> PixelImage {
    let edge = [16_usize, 24, 32, 48, 64][noise.below(5)];
    let transparent = noise.below(4) != 0;
    let background = if transparent {
        [0, 0, 0, 0]
    } else {
        flat_color(noise)
    };
    let mut canvas = Canvas::new(edge, edge, background);
    for _ in 0..=noise.below(3) {
        let color = flat_color(noise);
        if noise.below(2) == 0 {
            let radius = edge / 4 + noise.below(edge / 4);
            let spread = edge / 4;
            canvas.fill_circle(
                edge / 2 + noise.below(spread),
                edge / 2 + noise.below(spread),
                radius.max(1),
                color,
            );
        } else {
            let w = edge / 3 + noise.below(edge / 3);
            let h = edge / 3 + noise.below(edge / 3);
            canvas.fill_rect(
                noise.below(edge - w + 1),
                noise.below(edge - h + 1),
                w,
                h,
                color,
            );
        }
    }
    canvas.into_image()
}

/// Pixel art: a coarse grid of cells from a small palette over transparency.
fn sprite(noise: &mut Noise) -> PixelImage {
    let edge = 16 + noise.below(33);
    let cell = 2 + noise.below(3);
    let mut palette = vec![[0, 0, 0, 0]];
    for _ in 0..3 + noise.below(5) {
        palette.push(flat_color(noise));
    }
    let mut canvas = Canvas::new(edge, edge, [0, 0, 0, 0]);
    for cy in 0..edge.div_ceil(cell) {
        for cx in 0..edge.div_ceil(cell) {
            let color = palette[noise.below(palette.len())];
            canvas.fill_rect(cx * cell, cy * cell, cell, cell, color);
        }
    }
    canvas.into_image()
}

/// The frame of an application: flat panels, a gradient bar, separators, dashes
/// in place of text.
fn ui_chrome(noise: &mut Noise) -> PixelImage {
    let (width, height) = [(360, 640), (800, 600), (1280, 720)][noise.below(3)];
    let background = flat_gray(noise, 230, 25);
    let mut canvas = Canvas::new(width, height, background);

    // Header bar with a vertical linear gradient.
    let bar_h = height / 12;
    let top = flat_color(noise);
    for y in 0..bar_h {
        let drop = i64::try_from(y * 40 / bar_h.max(1)).unwrap_or(0);
        let shade = |c: u8| clamp_channel(i64::from(c) - drop);
        let row = [shade(top[0]), shade(top[1]), shade(top[2]), 255];
        canvas.fill_rect(0, y, width, 1, row);
    }

    // Cards with 1px borders and text-like rows of dashes.
    for _ in 0..2 + noise.below(4) {
        let w = width / 3 + noise.below(width / 3);
        let h = height / 8 + noise.below(height / 6);
        let x0 = noise.below(width - w);
        let y0 = bar_h + noise.below(height - bar_h - h);
        let border = flat_gray(noise, 120, 60);
        canvas.fill_rect(x0, y0, w, h, border);
        canvas.fill_rect(x0 + 1, y0 + 1, w - 2, h - 2, flat_gray(noise, 245, 10));
        let ink = flat_gray(noise, 60, 40);
        let mut y = y0 + 8;
        while y + 4 < y0 + h {
            let dash_w = w / 2 + noise.below(w / 3);
            canvas.fill_rect(x0 + 8, y, dash_w.min(w - 16), 3, ink);
            y += 9;
        }
    }

    // Thin separators.
    for _ in 0..2 + noise.below(3) {
        let y = noise.below(height);
        canvas.fill_rect(0, y, width, 1, flat_gray(noise, 180, 40));
    }
    canvas.into_image()
}

/// A wallpaper: a gradient without noise and large flat shapes.
fn high_res_asset(noise: &mut Noise) -> PixelImage {
    let (width, height) = [(1920, 1080), (2560, 1440)][noise.below(2)];
    let from = flat_color(noise);
    let to = flat_color(noise);
    let radial = noise.below(2) == 0;
    let mut canvas = Canvas::new(width, height, [0, 0, 0, 255]);

    let max_d2 = ((width * width + height * height) / 4).max(1);
    for y in 0..height {
        for x in 0..width {
            // Interpolation weight in 0..=1000, linear or radial.
            let weight = if radial {
                let dx = x.abs_diff(width / 2);
                let dy = y.abs_diff(height / 2);
                ((dx * dx + dy * dy) * 1000 / max_d2).min(1000)
            } else {
                (x * 500 / width.max(1)) + (y * 500 / height.max(1))
            };
            let t = i64::try_from(weight).unwrap_or(0);
            let mut px = [0_u8; 4];
            px[3] = 255;
            for channel in 0..3 {
                let a = i64::from(from[channel]);
                let b = i64::from(to[channel]);
                px[channel] = clamp_channel(a + (b - a) * t / 1000);
            }
            canvas.put(x, y, px);
        }
    }

    // Large flat geometry over the gradient.
    for _ in 0..3 + noise.below(4) {
        let color = flat_color(noise);
        if noise.below(2) == 0 {
            let radius = height / 8 + noise.below(height / 4);
            canvas.fill_circle(
                noise.below(width),
                noise.below(height),
                radius.max(1),
                color,
            );
        } else {
            let w = width / 6 + noise.below(width / 4);
            let h = height / 6 + noise.below(height / 4);
            canvas.fill_rect(noise.below(width), noise.below(height), w, h, color);
        }
    }
    canvas.into_image()
}

/// A saturated flat color.
fn flat_color(noise: &mut Noise) -> [u8; 4] {
    let mut channel = || u8::try_from(40 + noise.below(200)).unwrap_or(u8::MAX);
    [channel(), channel(), channel(), u8::MAX]
}

/// A flat gray around `center` with `spread` of variation.
fn flat_gray(noise: &mut Noise, center: i64, spread: i64) -> [u8; 4] {
    let level = clamp_channel(center + noise.jitter(spread));
    [level, level, level, 255]
}
