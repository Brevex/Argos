//! Synthetic images, and disks that hold them (`test-util` only).
//!
//! Three kinds, all drawn from a seed and none from a real photograph:
//!
//! - structurally valid JPEG and PNG bytes, with deliberately corrupt variants;
//! - filler disks to plant them in, whole or in fragments;
//! - the labelled corpus triage is measured over ([`sample`]). A photograph
//!   there is what a sensor produces: smooth shading, hue variation and noise
//!   on every pixel. An asset is what authoring tools produce: flat fills, hard
//!   edges, transparency and noiseless gradients. The high-resolution-asset
//!   slice exists because resolution alone cannot separate the two. The set
//!   that grades the rules is fixed by its seeds, disjoint from the ones their
//!   thresholds were derived over (A-EVAL-GATED).

use miniz_oxide::deflate::compress_to_vec_zlib;

use crate::carve::PNG_SIGNATURE;
use crate::carve::blocks::{BLOCK_BYTES, classify};
use crate::finding::{ByteOffset, ByteRange, PixelImage};
use crate::triage::TriageLabel;

/// A synthetic baseline JPEG, configurable enough to exercise every branch of
/// the validator: restart markers, EXIF thumbnails, progressive-style extra
/// segments.
#[derive(Clone, Debug, Default)]
pub struct Jpeg {
    restart_interval: Option<u16>,
    thumbnail: Option<Vec<u8>>,
    capture: Option<Vec<u8>>,
    entropy_bytes: usize,
}

impl Jpeg {
    /// A minimal valid JPEG: JFIF header, tables, one scan, EOI.
    #[must_use]
    pub fn new() -> Self {
        Self {
            restart_interval: None,
            thumbnail: None,
            capture: None,
            entropy_bytes: 2048,
        }
    }

    /// Emits a `DRI` segment and cyclic `RST0..RST7` markers in the scan.
    #[must_use]
    pub fn with_restart_interval(mut self, interval: u16) -> Self {
        self.restart_interval = Some(interval);
        self
    }

    /// Embeds `thumbnail` (itself JPEG bytes) in an EXIF `APP1` segment.
    #[must_use]
    pub fn with_exif_thumbnail(mut self, thumbnail: Vec<u8>) -> Self {
        self.thumbnail = Some(thumbnail);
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
        self.capture = Some(exif_capture(make, model, taken, pixels));
        self
    }

    /// Sets the entropy-coded payload size in bytes.
    #[must_use]
    pub fn with_entropy_bytes(mut self, entropy_bytes: usize) -> Self {
        self.entropy_bytes = entropy_bytes;
        self
    }

    /// Builds the JPEG byte stream.
    #[must_use]
    pub fn build(&self) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8]; // SOI

        // APP0 / JFIF 1.1, no thumbnail.
        segment(&mut out, 0xE0, &{
            let mut app0 = b"JFIF\0".to_vec();
            app0.extend_from_slice(&[0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00]);
            app0
        });

        if let Some(thumb) = &self.thumbnail {
            segment(&mut out, 0xE1, &exif_app1_payload(thumb));
        }
        if let Some(capture) = &self.capture {
            segment(&mut out, 0xE1, capture);
        }

        // DQT: table 0, 64 unit coefficients.
        segment(&mut out, 0xDB, &{
            let mut dqt = vec![0x00];
            dqt.extend_from_slice(&[1_u8; 64]);
            dqt
        });

        // SOF0: 8-bit precision, 8x8, one component.
        segment(
            &mut out,
            0xC0,
            &[0x08, 0x00, 0x08, 0x00, 0x08, 0x01, 0x01, 0x11, 0x00],
        );

        // DHT: DC table 0 with a single one-bit code.
        segment(&mut out, 0xC4, &{
            let mut dht = vec![0x00, 0x01];
            dht.extend_from_slice(&[0_u8; 15]);
            dht.push(0x00);
            dht
        });

        if let Some(interval) = self.restart_interval {
            segment(&mut out, 0xDD, &interval.to_be_bytes());
        }

        // SOS: one component, spectral selection 0..63.
        segment(&mut out, 0xDA, &[0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);

        self.push_entropy(&mut out);
        out.extend_from_slice(&[0xFF, 0xD9]); // EOI
        out
    }

    /// Entropy payload: high-entropy bytes the way a real compressed scan is,
    /// with genuine stuffed `0xFF 0x00` pairs and cyclic restart markers when
    /// an interval is set.
    ///
    /// The payload has to be *statistically* realistic, not merely valid: a
    /// low-entropy filler would classify as something other than a JPEG scan
    /// and would let a wrong splice glide through the entropy scan, so tests
    /// built on it would flatter both the classifier and reassembly.
    fn push_entropy(&self, out: &mut Vec<u8>) {
        let mut rst = 0_u8;
        let mut noise = Noise::new(0x9E37_79B9_7F4A_7C15);
        for i in 0..self.entropy_bytes {
            if i > 0 && i % 97 == 0 {
                out.extend_from_slice(&[0xFF, 0x00]);
            } else if self.restart_interval.is_some() && i > 0 && i % 331 == 0 {
                out.extend_from_slice(&[0xFF, 0xD0 + rst]);
                rst = (rst + 1) % 8;
            } else {
                // Any byte but 0xFF: a literal 0xFF must be stuffed, and the
                // stuffing above is where that is exercised deliberately.
                let byte = noise.next_byte();
                out.push(if byte == 0xFF { 0xFE } else { byte });
            }
        }
    }
}

/// A structurally valid truecolour PNG of `width` x `height` with a patterned
/// payload and a real zlib-compressed `IDAT`.
///
/// # Panics
///
/// Panics if either dimension is zero — a fixture bug, not a medium condition.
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
    let mut out = PNG_SIGNATURE.to_vec();

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    // 8-bit truecolour, deflate, adaptive filtering, no interlace.
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, *b"IHDR", &ihdr);

    let row_bytes = width as usize * 3;
    let mut raw = Vec::with_capacity((row_bytes + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0); // filter: none
        for x in 0..row_bytes {
            raw.push(((x * 7 + y * 13) % 251) as u8);
        }
    }
    chunk(&mut out, *b"IDAT", &compress_to_vec_zlib(&raw, 6));
    chunk(&mut out, *b"IEND", &[]);
    out
}

/// Wraps already-filtered raw scanlines into a truecolour PNG.
///
/// # Panics
///
/// Panics if either dimension is zero.
#[must_use]
pub fn png_from_raw(width: u32, height: u32, raw: &[u8]) -> Vec<u8> {
    assert!(width > 0 && height > 0, "a png needs both dimensions");
    let mut out = PNG_SIGNATURE.to_vec();
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, *b"IHDR", &ihdr);
    chunk(&mut out, *b"IDAT", &compress_to_vec_zlib(raw, 6));
    chunk(&mut out, *b"IEND", &[]);
    out
}

/// `bytes` cut off after `keep` bytes — truncation at an arbitrary boundary.
///
/// # Panics
///
/// Panics if `keep` exceeds the input length, with both values.
#[must_use]
pub fn truncated(bytes: &[u8], keep: usize) -> Vec<u8> {
    assert!(
        keep <= bytes.len(),
        "cannot keep {keep} bytes of a {}-byte fixture",
        bytes.len()
    );
    bytes[..keep].to_vec()
}

/// `bytes` with a big-endian `u16` written at `at` — for overflowing 16-bit
/// length/count fields.
///
/// # Panics
///
/// Panics if the write runs past the end, with the values.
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

/// `bytes` with a big-endian `u32` written at `at` — for overflowing 32-bit
/// length fields.
///
/// # Panics
///
/// Panics if the write runs past the end, with the values.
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

/// An EXIF `APP1` payload (after the JPEG segment length) embedding
/// `thumbnail`; `cyclic` makes IFD0's next-IFD pointer point back at IFD0,
/// the crafted chain a bounded walker must terminate on.
#[must_use]
pub fn exif_payload(thumbnail: &[u8], cyclic: bool) -> Vec<u8> {
    let mut payload = exif_app1_payload(thumbnail);
    if cyclic {
        // The next-IFD pointer sits after IFD0's single 12-byte entry:
        // TIFF offset 8 (IFD0) + 2 (count) + 12 (entry) = 22; +6 EXIF header.
        const NEXT_IFD_PTR: usize = 6 + 22;
        payload[NEXT_IFD_PTR..NEXT_IFD_PTR + 4].copy_from_slice(&8_u32.to_le_bytes());
    }
    payload
}

/// `bytes` with the byte at `at` bit-flipped — a single-byte corruption.
///
/// # Panics
///
/// Panics if `at` is out of range, with both values.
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

/// A synthetic medium: patterned filler guaranteed free of image signatures,
/// with images placed at chosen offsets.
#[derive(Clone, Debug)]
pub struct Disk {
    data: Vec<u8>,
}

impl Disk {
    /// A disk of `len` filler bytes containing no `0xFF` and no PNG
    /// signature lead byte, so only placed images produce signature hits.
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
    ///
    /// # Panics
    ///
    /// Panics if the placement runs past the end of the disk, with the values.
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

    /// A disk of `len` pseudo-random bytes: what free space on a used medium
    /// actually looks like.
    ///
    /// Unlike [`Disk::filled`], this contains `0xFF` bytes followed by
    /// arbitrary ones, so it breaks a JPEG entropy scan the way real
    /// unrelated data does. That is what makes a fragmented fixture actually
    /// fragmented: filler with no `0xFF` would let the scan glide across the
    /// gap and the image would carve as if it were contiguous.
    ///
    /// File *signatures* are scrubbed so only deliberately placed images
    /// produce header hits; footers are left alone, because false footers are
    /// a real condition reassembly has to cope with.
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

/// Appends a JPEG marker segment: `FF <code> <len> <payload>`.
fn segment(out: &mut Vec<u8>, code: u8, payload: &[u8]) {
    out.extend_from_slice(&[0xFF, code]);
    let len = u16::try_from(payload.len() + 2)
        .unwrap_or_else(|_| panic!("segment payload of {} bytes exceeds u16", payload.len()));
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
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

/// An EXIF `APP1` payload (little-endian TIFF, IFD0 → IFD1) embedding
/// `thumbnail` via the `JPEGInterchangeFormat` tags.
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

/// An EXIF `APP1` payload describing the camera and the moment.
///
/// The shape a camera writes: `Make` and `Model` in IFD0, a pointer to the Exif
/// private IFD, and `DateTimeOriginal` and the pixel dimensions inside it. Text
/// values are longer than four bytes, so they are stored out of line and
/// reached through an offset — the case a walker has to get right and the one a
/// crafted file abuses.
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
    const TYPE_ASCII: u16 = 2;
    const TYPE_LONG: u16 = 4;

    // Text values, `NUL`-terminated as the format requires, laid out after both
    // IFDs so their offsets are known before either is written.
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
    let _ = TYPE_ASCII;

    let mut payload = b"Exif\0\0".to_vec();
    payload.extend_from_slice(&tiff);
    payload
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

/// A fragmented image planted on a disk, with the ground truth to check
/// against.
#[derive(Clone, Debug)]
pub struct Fragmented {
    /// The whole image, as it was before being split.
    pub image: Vec<u8>,
    /// Where each fragment landed, in file order — the answer a reassembly
    /// has to arrive at.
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

    /// Concatenates the planted fragments, so a test can assert that its
    /// recovered extents describe these exact bytes.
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

    /// The blocks that could hold image data, as a walk is offered them.
    #[must_use]
    pub fn candidates(&self) -> Vec<ByteOffset> {
        (0..)
            .step_by(BLOCK_BYTES)
            .zip(self.disk.chunks(BLOCK_BYTES))
            .filter(|(_, block)| classify(block).class.can_hold_image_data())
            .map(|(at, _)| ByteOffset::new(at))
            .collect()
    }
}

/// Splits `image` into fragments starting at `starts` and plants them on a
/// disk of `len` bytes.
///
/// Every fragment but the last is a whole number of `block` bytes, which is
/// how a filesystem allocates, and therefore what a reassembly search assumes.
/// `starts` is in **file order**: the second entry holds the bytes that follow
/// the first, wherever it sits on the medium, so a test can deliberately place
/// a later fragment at a lower offset.
///
/// # Panics
///
/// Panics if the fragments do not fit, overlap, or if `starts` is empty.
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

    // Every fragment but the last is a whole number of blocks; the remainder
    // is the tail.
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

/// A real, decodable JPEG of `width` x `height` with photograph-like content.
///
/// Unlike [`Jpeg`], which builds a structurally valid stream to exercise the
/// state machine, this is an actual encoded image: it survives a full pixel
/// decode. Reassembly is accepted on a real decode, so any test that measures
/// reassembly has to work on images that can be decoded.
///
/// The content is smooth gradients with gentle texture — what a photograph
/// looks like to the vertical-difference measure reassembly ranks by — so a
/// correct assembly scores far below a spliced one.
///
/// # Panics
///
/// Panics if either dimension is zero, or if encoding fails, which would be a
/// fixture bug rather than a medium condition.
#[must_use]
pub fn photo_jpeg(width: u16, height: u16, seed: u64) -> Vec<u8> {
    photo_jpeg_quality(width, height, seed, DEFAULT_PHOTO_QUALITY)
}

/// Quality [`photo_jpeg`] encodes at: high enough that the grain survives
/// quantization, which is what makes the fixture behave like a photograph.
const DEFAULT_PHOTO_QUALITY: u8 = 85;

/// [`photo_jpeg`] with `RST` markers every `interval` MCUs.
///
/// A camera that writes restart markers leaves re-entry points a decoder can
/// resynchronize on, which is what makes a fragment of one decodable without
/// the fragment before it. A fixture without them cannot pose that case.
///
/// # Panics
///
/// Panics if either dimension is zero, if `interval` is zero, or if encoding
/// fails, which would be a fixture bug rather than a medium condition.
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

/// [`photo_jpeg`] at a chosen encoder quality.
///
/// Two qualities of one seed are the same picture in different bytes — a
/// re-encoded copy, which is exactly what perceptual-hash dedup exists to
/// recognize and content-hash dedup cannot.
///
/// # Panics
///
/// Panics if either dimension is zero, or if encoding fails.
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

/// The luma plane [`photo_jpeg`] and its variants encode.
///
/// # Panics
///
/// Panics if either dimension is zero.
#[must_use]
fn photo_pixels(width: u16, height: u16, seed: u64) -> Vec<u8> {
    assert!(width > 0 && height > 0, "a photo needs both dimensions");
    let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height));
    let mut noise = Noise::new(seed);
    // The subject has to depend on the seed, not just the grain. Two fixtures
    // that differ only in texture are effectively the same photograph, and a
    // splice between them has no seam to find — which would let a reassembly
    // test pass while proving nothing about telling two files apart.
    let subject = Noise::new(seed ^ 0x9E37_79B9_7F4A_7C15);
    let mut subject = subject;
    let slope_x = u32::from(subject.next_byte()) % 200 + 25;
    let slope_y = u32::from(subject.next_byte()) % 200 + 25;
    let offset = u32::from(subject.next_byte());
    let bands = u32::from(subject.next_byte()) % 5 + 1;
    for y in 0..u32::from(height) {
        for x in 0..u32::from(width) {
            // Smooth gradients so adjacent rows stay similar — the property a
            // seam breaks — but with a subject the seed chooses.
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

/// A real, decodable colour JPEG with chroma subsampling.
///
/// Three components with 2x2 luma sampling is what a camera writes, and it is
/// the interleaved-MCU geometry a single-component fixture never exercises.
///
/// # Panics
///
/// Panics if either dimension is zero, or if encoding fails.
#[must_use]
pub fn photo_jpeg_rgb(width: u16, height: u16, seed: u64) -> Vec<u8> {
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
    let encoder = jpeg_encoder::Encoder::new(&mut out, 85);
    encoder
        .encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb)
        .expect("encoding a fixture photo must succeed");
    out
}

/// A real PNG whose `IDAT` payload is incompressible, the way photographic
/// data is.
///
/// [`png`] builds a patterned image that compresses to almost nothing, which
/// makes its payload low-entropy and unrepresentative of what a block
/// classifier meets on a medium.
///
/// # Panics
///
/// Panics if either dimension is zero.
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
    png_from_raw(width, height, &raw)
}

/// A PNG of flat colour blocks with hard edges: the shape of an icon.
///
/// Not [`png`], which draws a dithered gradient and is genuinely unclear to
/// the triage rules. This is the shape those rules were measured against — a
/// handful of exact colours, long runs of identical pixels, no high-frequency
/// content anywhere — so a test that needs an artifact every asset rule agrees
/// on can plant one. `seed` varies the palette, so a disk full of these does
/// not deduplicate to a single artifact.
///
/// # Panics
///
/// Panics if `size` is zero.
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
            let colour = palette[(cell % 4) as usize];
            // One channel carries the seed so different seeds are different
            // images rather than the same four colours in a different order.
            raw.extend_from_slice(&[
                colour[0],
                colour[1],
                colour[2].wrapping_add((seed % 23) as u8),
            ]);
        }
    }
    png_from_raw(size, size, &raw)
}

/// Filler byte at `at`, from a position-keyed generator.
///
/// [`Noise`] is a stream: reaching byte *n* costs *n* steps, so it cannot fill
/// a medium a search reads out of order. This is `splitmix64` over the offset
/// instead, which makes any byte reachable in constant time and keeps the
/// medium identical however it is read.
fn filler_word(seed: u64, index: u64) -> u64 {
    let mut z = (seed ^ index).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Bytes one [`filler_word`] supplies.
const FILLER_WORD_BYTES: u64 = 8;

/// The raw filler byte at `at`, before signatures are scrubbed.
fn filler_raw(seed: u64, at: u64) -> u8 {
    let lane = usize::try_from(at % FILLER_WORD_BYTES).unwrap_or(0);
    filler_word(seed, at / FILLER_WORD_BYTES).to_le_bytes()[lane]
}

/// Removes an accidental file signature from the filler.
///
/// Only placed images may produce header hits, or a fixture would be measuring
/// the medium's luck. `0xFF` itself is kept: filler that breaks a JPEG entropy
/// scan the way unrelated data does is what makes a fragmented fixture
/// fragmented.
fn scrub_signature(previous: u8, byte: u8) -> u8 {
    match (previous, byte) {
        (0xFF, 0xD8) => 0x55,
        (0x89, b'P') => 0x51,
        _ => byte,
    }
}

/// A large synthetic medium that is never materialized.
///
/// Reassembly is bounded by how far it searches, so a fixture that measures it
/// has to be bigger than the search. Holding one in a `Vec` costs its length
/// per sample; generating it per byte read costs the placed images only, which
/// is what lets a suite plant fragments hundreds of megabytes apart.
///
/// Reads outside a placement yield filler, and reads past the end yield
/// nothing, so a search that runs off the medium fails rather than wrapping.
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

    /// Places `bytes` at `offset`.
    ///
    /// # Panics
    ///
    /// Panics if the placement runs past the end of the medium or overlaps an
    /// earlier one, with the values — both are fixture bugs.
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

    /// Concatenates the bytes `extents` name, in the order given.
    ///
    /// # Panics
    ///
    /// Panics if an extent runs past the end of the medium — a fixture bug.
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
    ///
    /// # Panics
    ///
    /// Panics if the span runs past the end of the medium.
    fn fill(&self, start: u64, buf: &mut [u8]) {
        assert!(
            start.saturating_add(buf.len() as u64) <= self.len,
            "read of {} bytes at {start} runs past the {}-byte medium",
            buf.len(),
            self.len
        );
        let mut lane = usize::try_from(start % FILLER_WORD_BYTES).unwrap_or(0);
        let mut word = filler_word(self.seed, start / FILLER_WORD_BYTES).to_le_bytes();
        // The scrub looks at the byte before the one being written, so a span
        // starting mid-pattern has to fetch it rather than assume it.
        let mut previous = if start == 0 {
            0
        } else {
            filler_raw(self.seed, start - 1)
        };
        for (at, slot) in (start..).zip(buf.iter_mut()) {
            if lane == word.len() {
                lane = 0;
                word = filler_word(self.seed, at / FILLER_WORD_BYTES).to_le_bytes();
            }
            let raw = word[lane];
            *slot = scrub_signature(previous, raw);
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

/// A fragmented image planted on a [`SparseDisk`], with the ground truth.
#[derive(Clone, Debug)]
pub struct Planted {
    /// The whole image, as it was before being split.
    pub image: Vec<u8>,
    /// Where each fragment landed, in file order — the answer a reassembly has
    /// to arrive at.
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

    /// Concatenates the planted fragments, so a test can assert that its
    /// recovered extents describe these exact bytes.
    #[must_use]
    pub fn planted_bytes(&self) -> Vec<u8> {
        self.disk.read_extents(&self.extents)
    }
}

/// Splits `image` into fragments starting at `starts` and plants them on a
/// medium of `len` bytes.
///
/// The [`fragmented`] layout at a scale no `Vec` would hold. `starts` is in
/// **file order**, so a test can place a later fragment at a lower offset.
///
/// # Panics
///
/// Panics if the fragments do not fit, overlap, or if `starts` is empty.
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

/// Recomputes the CRC32 of every chunk of the PNG in `image`, for as long as
/// the lengths they state stay inside it.
pub fn png_reseal(image: &mut [u8]) {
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

/// Absolute offset of the first `IDAT` chunk's payload in a PNG.
///
/// # Panics
///
/// Panics if `bytes` holds no `IDAT` chunk — a fixture bug.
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

/// The slices the corpus is measured over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Slice {
    /// A camera-class photograph.
    Photograph,
    /// A photograph at thumbnail resolution — small is not synthetic.
    PhotographThumbnail,
    /// A monochrome photograph. Its own slice because greyscale collapses
    /// every colour statistic a rule could use, so it is the shape most
    /// likely to be mistaken for flat artwork — and a black-and-white
    /// photograph is evidence like any other.
    PhotographGreyscale,
    /// A small icon: flat shapes, transparency.
    Icon,
    /// Pixel-art sprite: few colors, transparent background.
    Sprite,
    /// Application or web UI chrome: bars, cards, separators, text-like rows.
    UiChrome,
    /// A high-resolution vector-style asset — the slice resolution alone
    /// cannot decide.
    HighResAsset,
}

impl Slice {
    /// Every slice, in a fixed order.
    pub const ALL: [Self; 7] = [
        Self::Photograph,
        Self::PhotographThumbnail,
        Self::PhotographGreyscale,
        Self::Icon,
        Self::Sprite,
        Self::UiChrome,
        Self::HighResAsset,
    ];

    /// Ground-truth label of the slice.
    #[must_use]
    pub fn truth(self) -> TriageLabel {
        match self {
            Self::Photograph | Self::PhotographThumbnail | Self::PhotographGreyscale => {
                TriageLabel::Photograph
            }
            Self::Icon | Self::Sprite | Self::UiChrome | Self::HighResAsset => {
                TriageLabel::SyntheticAsset
            }
        }
    }

    /// Position of the slice in [`Slice::ALL`], used to decorrelate seeds
    /// between slices.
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
    /// The slice it was drawn from; its truth is [`Slice::truth`].
    pub slice: Slice,
}

/// Draws the sample of `slice` at `seed`.
#[must_use]
pub fn sample(slice: Slice, seed: u64) -> Labeled {
    let mut noise = Noise::new(seed ^ u64::from(slice.index()).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let image = match slice {
        Slice::Photograph => {
            let (w, h) = [(640, 480), (800, 600), (1024, 768)][noise.below(3)];
            photograph(w, h, &mut noise)
        }
        Slice::PhotographThumbnail => photograph(160, 120, &mut noise),
        Slice::PhotographGreyscale => {
            let (w, h) = [(640, 480), (800, 600)][noise.below(2)];
            desaturated(&photograph(w, h, &mut noise))
        }
        Slice::Icon => icon(&mut noise),
        Slice::Sprite => sprite(&mut noise),
        Slice::UiChrome => ui_chrome(&mut noise),
        Slice::HighResAsset => high_res_asset(&mut noise),
    };
    Labeled { image, slice }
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

/// What a sensor produces: smooth shading, hue variation, objects, and noise
/// on every pixel.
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

/// Collapses an image to grey, keeping its luminance and its grain.
///
/// This is what a monochrome camera mode or a desaturating edit produces: the
/// picture is intact, but every colour statistic a rule might use is gone.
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

/// Application chrome: flat panels, one gradient bar, separators and
/// text-like dashes.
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

/// A wallpaper-class vector asset: smooth noiseless gradient plus large flat
/// shapes. Large on purpose — this is the slice resolution cannot decide.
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
