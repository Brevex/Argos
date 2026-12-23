//! What a block of the medium probably holds.
//!
//! Reassembly searches for the blocks that belong to a file, and the whole
//! medium is where it could look. A cheap measure of each block leaves it
//! thousands of candidates instead of billions (Garfinkel, DFRWS 2007).
//!
//! A class is a hint and decides no recovery: what the search assembles still
//! has to pass the real decoder.
//!
//! [`Surface`] asks a simpler question of every block of the medium: which are
//! blank, and which hold the data of a JPEG. What of the latter belongs to
//! nothing is what a scan can have missed.
//!
//! Both run over every byte of the medium, so they make one pass over a block,
//! allocate nothing for it and compute with integers.

use super::jpeg;
use crate::finding::{ByteOffset, ByteRange, join_runs, push_joined};

/// Bytes per classified block: 4 KiB is the smallest cluster in ordinary use,
/// so a fragment begins and ends on a multiple of it.
pub const BLOCK_BYTES: usize = 4096;

/// Shortest block worth classifying. A histogram of fewer bytes is too sparse
/// for its entropy to mean anything.
const MIN_BLOCK_BYTES: usize = 256;

/// Entropy, in bits per byte, from which a block counts as compressed or
/// encrypted. Compressed data measures about 7.9, text and records less than 6.
const HIGH_ENTROPY_BITS: f32 = 7.0;

/// Entropy at or below which a block is treated as sparse or padding.
const LOW_ENTROPY_BITS: f32 = 2.0;

/// Entropy, in bits per byte, from which a block counts as the data of a JPEG
/// when its `0xFF` bytes say so. A sky or a wall repeats itself, and measures
/// less than other compressed data.
///
/// With this and the next two limits, no block is missed of a photograph with
/// the noise of a sensor and a quality of 85 or more, among 106,000. Of 77,830
/// blocks of the files of a Linux system, 23 pass.
const JPEG_ENTROPY_BITS: f32 = 6.0;

/// Fewest `FF 00` pairs in a block of JPEG data.
///
/// A scan has to escape every `0xFF`. In 4 KiB of it there are about sixteen,
/// and in a smooth area only a few. One is enough: other compressed data has as
/// many `0xFF`, and a zero behind all of them happens in one block of a hundred
/// million.
const MIN_STUFFING_PER_BLOCK: u32 = 1;

/// Percentage of the `0xFF` bytes that must be followed by `0x00` or a restart
/// marker. Inside a scan all of them are.
const MIN_LEGAL_FF_PERCENT: u32 = 80;

/// zlib compression method nibble for deflate. Source: RFC 1950 §2.2.
const ZLIB_DEFLATE_METHOD: u8 = 8;

/// What a block of the medium looks like, the least useful to reassembly first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BlockClass {
    /// Zeros, padding or a long run of one byte: never file content.
    LowEntropy,
    /// Readable text or structured records: not image payload.
    TextOrSparse,
    /// Compressed or encrypted, but not recognisably image payload.
    #[default]
    HighEntropy,
    /// A zlib/deflate stream — PNG `IDAT` payload looks like this.
    Deflate,
    /// A JPEG entropy-coded scan.
    JpegStream,
}

impl BlockClass {
    /// Whether such a block can be part of an image. Leaving one out loses a
    /// recovery, and letting one in costs time, because the decoder still has
    /// to accept it.
    #[must_use]
    pub const fn can_hold_image_data(self) -> bool {
        matches!(self, Self::JpegStream | Self::Deflate | Self::HighEntropy)
    }
}

impl std::fmt::Display for BlockClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::LowEntropy => "low-entropy",
            Self::TextOrSparse => "text-or-sparse",
            Self::HighEntropy => "high-entropy",
            Self::Deflate => "deflate",
            Self::JpegStream => "jpeg-stream",
        };
        f.write_str(name)
    }
}

/// One block's class and what was measured to find it, by which blocks of one
/// class can be ordered.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlockProfile {
    /// What the block looks like.
    pub class: BlockClass,
    /// Confidence in the class, 0.0 to 1.0.
    pub score: f32,
    /// Shannon entropy of the block in bits per byte, 0.0 to 8.0.
    pub entropy: f32,
    /// `0xFF 0x00` stuffing pairs found.
    pub stuffing: u32,
    /// Restart markers found in cyclic order.
    pub restarts: u32,
}

impl Default for BlockProfile {
    fn default() -> Self {
        Self {
            class: BlockClass::LowEntropy,
            score: 0.0,
            entropy: 0.0,
            stuffing: 0,
            restarts: 0,
        }
    }
}

/// Where a medium is blank and where it holds the data of a JPEG, in blocks of
/// [`BLOCK_BYTES`] counted from its start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Surface {
    /// Blocks with one value throughout: never written, or erased.
    pub blank: Vec<ByteRange>,
    /// Blocks with the data of a JPEG, whole or not.
    pub jpeg: Vec<ByteRange>,
    /// Bytes of such data for which there was no room in the list.
    pub unlisted: u64,
}

impl Surface {
    /// Most runs of each kind that one thread keeps, in 8 MB
    /// (`A-BOUNDED-ALLOC`). A disk of 1 TB full of photographs has about as
    /// many runs as it has photographs, and they are shared out.
    const MAX_RUNS: usize = 1 << 19;

    /// Adds every block that lies whole in `window`, which begins at `start`.
    /// So no block is lost when consecutive windows share [`BLOCK_BYTES`].
    pub fn scan(&mut self, window: &[u8], start: ByteOffset) {
        let start = start.get();
        let first = usize::try_from(start.wrapping_neg() % BLOCK_BYTES as u64).unwrap_or(0);
        let blocks = window.get(first..).unwrap_or_default().as_chunks().0;
        let places = (start.saturating_add(first as u64)..).step_by(BLOCK_BYTES);
        for (at, block) in places.zip(blocks) {
            let is_blank = is_blank(block);
            if !is_blank && !is_jpeg_data(block) {
                continue;
            }
            let runs = if is_blank {
                &mut self.blank
            } else {
                &mut self.jpeg
            };
            if runs.len() < Self::MAX_RUNS {
                push_joined(runs, at, BLOCK_BYTES as u64);
            } else if !is_blank {
                self.unlisted += BLOCK_BYTES as u64;
            }
        }
    }

    /// Adds what other windows held. [`Surface::normalize`] follows the last
    /// one.
    pub fn merge(&mut self, other: Self) {
        self.blank.extend(other.blank);
        self.jpeg.extend(other.jpeg);
        self.unlisted += other.unlisted;
    }

    /// Puts both lists in the order of the medium, each block in them once.
    pub fn normalize(&mut self) {
        join_runs(&mut self.blank);
        join_runs(&mut self.jpeg);
    }
}

/// Whether a block holds one value throughout.
fn is_blank(block: &[u8; BLOCK_BYTES]) -> bool {
    block[1..] == block[..BLOCK_BYTES - 1]
}

/// Whether [`classify`] says [`BlockClass::JpegStream`]. The cheaper questions
/// come first, because nearly every block of a medium fails them.
fn is_jpeg_data(block: &[u8; BLOCK_BYTES]) -> bool {
    stuffing(block) >= MIN_STUFFING_PER_BLOCK
        && jpeg_stream_features(block).is_of_a_scan()
        && entropy(block) >= JPEG_ENTROPY_BITS
}

/// How many `FF 00` pairs a block holds.
fn stuffing(block: &[u8; BLOCK_BYTES]) -> u32 {
    /// Short enough for a byte to count what is in it, so that the compiler
    /// counts as many places at once as a register has bytes.
    const GROUP_BYTES: usize = 128;

    let groups = block
        .chunks(GROUP_BYTES)
        .zip(block[1..].chunks(GROUP_BYTES));
    let counts = groups.map(|(group, after)| {
        let places = group.iter().zip(after);
        places.fold(0_u8, |count, (&byte, &next)| {
            count + u8::from(byte == 0xFF && next == 0)
        })
    });
    counts.map(u32::from).sum()
}

/// Classifies one block. One shorter than `MIN_BLOCK_BYTES` has too little in
/// it to measure and is [`BlockClass::LowEntropy`], with a score of zero.
#[must_use]
pub fn classify(block: &[u8]) -> BlockProfile {
    if block.len() < MIN_BLOCK_BYTES {
        return BlockProfile::default();
    }

    let entropy = entropy(block);
    let jpeg = jpeg_stream_features(block);

    if entropy >= JPEG_ENTROPY_BITS && jpeg.is_of_a_scan() {
        return BlockProfile {
            class: BlockClass::JpegStream,
            score: confidence_from(jpeg.legal_percent()),
            entropy,
            stuffing: jpeg.stuffing,
            restarts: jpeg.restarts,
        };
    }

    if entropy >= HIGH_ENTROPY_BITS && starts_zlib_stream(block) {
        return BlockProfile {
            class: BlockClass::Deflate,
            score: 0.75,
            entropy,
            stuffing: jpeg.stuffing,
            restarts: jpeg.restarts,
        };
    }

    let class = if entropy <= LOW_ENTROPY_BITS {
        BlockClass::LowEntropy
    } else if entropy >= HIGH_ENTROPY_BITS {
        BlockClass::HighEntropy
    } else {
        BlockClass::TextOrSparse
    };
    BlockProfile {
        class,
        score: normalized_entropy(entropy),
        entropy,
        stuffing: jpeg.stuffing,
        restarts: jpeg.restarts,
    }
}

/// Shannon entropy of `block`, in bits per byte.
fn entropy(block: &[u8]) -> f32 {
    let mut histogram = [0_u32; 256];
    for &byte in block {
        histogram[usize::from(byte)] += 1;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "entropy is a heuristic score; f32 precision is far beyond what it needs"
    )]
    let total = block.len() as f32;
    let mut entropy = 0.0_f32;
    for count in histogram {
        if count == 0 {
            continue;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "a per-block symbol count is far below f32's exact-integer range"
        )]
        let probability = count as f32 / total;
        entropy -= probability * probability.log2();
    }
    entropy
}

/// Entropy scaled to 0.0..=1.0, for use as a score.
fn normalized_entropy(entropy: f32) -> f32 {
    (entropy / 8.0).clamp(0.0, 1.0)
}

/// A percentage turned into a 0.0..=1.0 score.
fn confidence_from(percent: u32) -> f32 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a percentage is exactly representable in f32"
    )]
    let value = percent as f32 / 100.0;
    value.clamp(0.0, 1.0)
}

/// What the JPEG-stream detector measured in a block.
struct JpegFeatures {
    /// `0xFF 0x00` pairs: the escape a scan must use for a literal `0xFF`.
    stuffing: u32,
    /// Restart markers appearing in cyclic `RST0..RST7` order.
    restarts: u32,
    /// `0xFF` bytes followed by something a scan does not allow.
    illegal: u32,
}

impl JpegFeatures {
    /// Whether the block is of a scan: every `0xFF` escaped, and restart markers
    /// in order.
    fn is_of_a_scan(&self) -> bool {
        self.stuffing >= MIN_STUFFING_PER_BLOCK && self.legal_percent() >= MIN_LEGAL_FF_PERCENT
    }

    /// Percentage of `0xFF` bytes that a scan would accept.
    fn legal_percent(&self) -> u32 {
        let legal = self.stuffing.saturating_add(self.restarts);
        let total = legal.saturating_add(self.illegal);
        if total == 0 {
            return 0;
        }
        legal.saturating_mul(100) / total
    }
}

/// Measures how a block uses `0xFF`, which tells a scan from other data of high
/// entropy. Source: T.81 §B.2.1.
fn jpeg_stream_features(block: &[u8]) -> JpegFeatures {
    let mut features = JpegFeatures {
        stuffing: 0,
        restarts: 0,
        illegal: 0,
    };
    // Restart markers run RST0 to RST7. A block starts anywhere in that cycle,
    // so its first marker sets the phase.
    let mut expected: Option<u8> = None;

    let mut from = 0_usize;
    while let Some(ahead) = memchr::memchr(0xFF, &block[from..]) {
        let Some(&next) = block.get(from + ahead + 1) else {
            break;
        };
        from += ahead + 2;
        match next {
            0x00 => features.stuffing += 1,
            // RST0..RST7. Source: T.81 Table B.1.
            jpeg::RST0..=jpeg::RST7 => {
                let marker = next - jpeg::RST0;
                match expected {
                    None => features.restarts += 1,
                    Some(want) if want == marker => features.restarts += 1,
                    Some(_) => features.illegal += 1,
                }
                expected = Some((marker + 1) % 8);
            }
            // A fill byte before another marker is legal; keep scanning from it.
            0xFF => from -= 1,
            _ => features.illegal += 1,
        }
    }
    features
}

/// Whether a block opens with a plausible zlib header, as the first block of a
/// PNG's image data does. Later ones are deflate without a header and count as
/// high entropy. Source: RFC 1950 §2.2.
fn starts_zlib_stream(block: &[u8]) -> bool {
    let (Some(&cmf), Some(&flg)) = (block.first(), block.get(1)) else {
        return false;
    };
    if cmf & 0x0F != ZLIB_DEFLATE_METHOD {
        return false;
    }
    // The window size must be one deflate defines, and the two bytes a multiple
    // of 31.
    if cmf >> 4 > 7 {
        return false;
    }
    (u16::from(cmf) * 256 + u16::from(flg)).is_multiple_of(31)
}
