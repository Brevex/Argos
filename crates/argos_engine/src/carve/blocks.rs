//! What a block of the medium probably holds.
//!
//! Reassembly searches for the blocks that belong to a file, and the whole
//! medium is where it could look. A cheap measure of each block leaves it
//! thousands of candidates instead of billions (Garfinkel, DFRWS 2007).
//!
//! A class is a hint and decides no recovery: what the search assembles still
//! has to pass the real decoder.
//!
//! This runs over every byte of the medium, so it makes one pass over a block,
//! allocates nothing and computes with integers.

use super::jpeg;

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

/// Fewest `FF 00` pairs in a block of JPEG data.
///
/// A scan has to escape every `0xFF`, which comes about once in 256 bytes of
/// compressed data, so 4 KiB of it hold about sixteen pairs. Asking for several
/// keeps other data of high entropy out.
const MIN_STUFFING_PER_BLOCK: u32 = 4;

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

/// Classifies one block. One shorter than `MIN_BLOCK_BYTES` has too little in
/// it to measure and is [`BlockClass::LowEntropy`], with a score of zero.
#[must_use]
pub fn classify(block: &[u8]) -> BlockProfile {
    if block.len() < MIN_BLOCK_BYTES {
        return BlockProfile::default();
    }

    let mut histogram = [0_u32; 256];
    for &byte in block {
        histogram[usize::from(byte)] += 1;
    }
    let entropy = shannon_entropy(&histogram, block.len());
    let jpeg = jpeg_stream_features(block);

    // What no other data of high entropy has: every `0xFF` escaped, and restart
    // markers in order.
    if entropy >= HIGH_ENTROPY_BITS
        && jpeg.stuffing >= MIN_STUFFING_PER_BLOCK
        && jpeg.legal_percent() >= MIN_LEGAL_FF_PERCENT
    {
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

/// Shannon entropy of a byte histogram, in bits per byte.
fn shannon_entropy(histogram: &[u32; 256], len: usize) -> f32 {
    if len == 0 {
        return 0.0;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "entropy is a heuristic score; f32 precision is far beyond what it needs"
    )]
    let total = len as f32;
    let mut entropy = 0.0_f32;
    for &count in histogram {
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

    let mut index = 0_usize;
    while index + 1 < block.len() {
        if block[index] != 0xFF {
            index += 1;
            continue;
        }
        let next = block[index + 1];
        match next {
            0x00 => {
                features.stuffing += 1;
                index += 2;
            }
            // RST0..RST7. Source: T.81 Table B.1.
            jpeg::RST0..=jpeg::RST7 => {
                let marker = next - jpeg::RST0;
                match expected {
                    None => features.restarts += 1,
                    Some(want) if want == marker => features.restarts += 1,
                    Some(_) => features.illegal += 1,
                }
                expected = Some((marker + 1) % 8);
                index += 2;
            }
            // A fill byte before another marker is legal; keep scanning from it.
            0xFF => index += 1,
            _ => {
                features.illegal += 1;
                index += 2;
            }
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
