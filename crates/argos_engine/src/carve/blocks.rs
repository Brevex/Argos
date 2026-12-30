//! What a block of the medium can hold.
//!
//! [`Surface`] asks of every block of the medium whether it is blank, and whether
//! it holds the data of a JPEG. What of the latter belongs to nothing is what a
//! scan can have missed, and where the missing pieces of photographs are.
//!
//! It makes a few passes over a block, allocates nothing for it and computes with
//! integers for as long as it can.

use std::mem;

use super::jpeg;
use crate::finding::{ByteOffset, ByteRange, push_coalescing, sort_and_coalesce};

/// Bytes per block: 4 KiB is the smallest cluster in ordinary use, so a
/// fragment begins and ends on a multiple of it.
pub const BLOCK_BYTES: usize = 4096;

/// Entropy, in bits per byte, from which a block counts as the data of a JPEG
/// when its `0xFF` bytes say so. A sky or a wall repeats itself, and measures
/// less than other compressed data.
///
/// With this and the next two limits, no block is missed of a photograph with
/// the noise of a sensor and a quality of 85 or more, among 86,000. Of 77,830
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
    /// Blocks that could be a smooth part of a picture. Nothing in them says that
    /// they are, so they count only beside those that do.
    smooth: Vec<ByteRange>,
}

impl Surface {
    /// Most runs of each kind that one thread keeps, in 8 MB
    /// (`A-BOUNDED-ALLOC`). A disk of 1 TB full of photographs has about as
    /// many runs as it has photographs, and they are shared out.
    const MAX_RUNS: usize = 1 << 19;

    /// Most bytes that count on each side of the data of a JPEG because they
    /// could be a smooth part of the same picture. The sky of a photograph of ten
    /// million pixels takes less than half of it.
    const SMOOTH_BYTES: u64 = 64 * BLOCK_BYTES as u64;

    /// Adds every block that lies whole in `window`, which begins at `start`.
    /// So no block is lost when consecutive windows share [`BLOCK_BYTES`].
    /// [`Surface::normalize`] follows the last window.
    pub fn scan(&mut self, window: &[u8], start: ByteOffset) {
        let start = start.get();
        let first = usize::try_from(start.wrapping_neg() % BLOCK_BYTES as u64).unwrap_or(0);
        let blocks = window.get(first..).unwrap_or_default().as_chunks().0;
        let places = (start.saturating_add(first as u64)..).step_by(BLOCK_BYTES);
        for (at, block) in places.zip(blocks) {
            let (runs, unlisted) = if is_blank(block) {
                (&mut self.blank, 0)
            } else if is_jpeg_data(block) {
                (&mut self.jpeg, BLOCK_BYTES as u64)
            } else if is_smooth(block) {
                (&mut self.smooth, 0)
            } else {
                continue;
            };
            if runs.len() < Self::MAX_RUNS {
                push_coalescing(runs, at, BLOCK_BYTES as u64);
            } else {
                self.unlisted += unlisted;
            }
        }
    }

    /// Adds what other windows held.
    pub fn merge(&mut self, other: Self) {
        self.blank.extend(other.blank);
        self.jpeg.extend(other.jpeg);
        self.smooth.extend(other.smooth);
        self.unlisted += other.unlisted;
    }

    /// Puts both lists in the order of the medium, each block in them once, and
    /// settles which blocks are a smooth part of a picture.
    pub fn normalize(&mut self) {
        for runs in [&mut self.blank, &mut self.jpeg, &mut self.smooth] {
            sort_and_coalesce(runs);
        }
        let mut beside = Vec::new();
        for run in mem::take(&mut self.smooth) {
            let (start, end) = (run.start.get(), run.end_saturating().get());
            let next = self.jpeg.partition_point(|jpeg| jpeg.start < run.start);
            let before = next.checked_sub(1).and_then(|last| self.jpeg.get(last));
            let len = run.len.min(Self::SMOOTH_BYTES);
            if before.is_some_and(|jpeg| jpeg.end_saturating().get() == start) {
                beside.push(ByteRange::new(run.start, len));
            }
            if self
                .jpeg
                .get(next)
                .is_some_and(|jpeg| jpeg.start.get() == end)
            {
                beside.push(ByteRange::new(ByteOffset::new(end - len), len));
            }
        }
        self.jpeg.extend(beside);
        sort_and_coalesce(&mut self.jpeg);
    }
}

/// Whether a block or a sector holds one value throughout.
pub(super) fn is_blank<const BYTES: usize>(block: &[u8; BYTES]) -> bool {
    block[1..] == block[..BYTES - 1]
}

/// Whether a block holds the data of a JPEG, and not only could. The cheaper
/// questions come first, because nearly every block of a medium fails them.
pub(super) fn is_jpeg_data(block: &[u8; BLOCK_BYTES]) -> bool {
    stuffing(block) >= MIN_STUFFING_PER_BLOCK
        && data_of(block).is_some_and(|data| entropy(data) >= JPEG_ENTROPY_BITS)
}

/// Whether a block could be a smooth part of a picture: as dense as the data of
/// a JPEG, and without any `0xFF` that would have to be escaped.
fn is_smooth(block: &[u8; BLOCK_BYTES]) -> bool {
    memchr::memchr(0xFF, block).is_none() && entropy(block) >= JPEG_ENTROPY_BITS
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

/// What of `block` the data of a JPEG could be: all of it, or what lies before
/// the marker that ends the image. `None` when less than
/// [`MIN_LEGAL_FF_PERCENT`] of its `0xFF` are used as a scan uses them: escaped,
/// or restart markers in their order. Source: T.81 §B.2.1.
fn data_of(block: &[u8; BLOCK_BYTES]) -> Option<&[u8]> {
    let (mut legal, mut total) = (0_u32, 0_u32);
    // Restart markers run RST0 to RST7. A block starts anywhere in that cycle,
    // so its first marker sets the phase.
    let mut expected: Option<u8> = None;

    let mut from = 0_usize;
    while let Some(ahead) = memchr::memchr(0xFF, &block[from..]) {
        let Some(&next) = block.get(from + ahead + 1) else {
            break;
        };
        from += ahead + 2;
        let is_legal = match next {
            0x00 => true,
            jpeg::RST0..=jpeg::RST7 => {
                let follows = expected.is_none_or(|expected| expected == next);
                expected = Some(jpeg::RST0 + (next - jpeg::RST0 + 1) % 8);
                follows
            }
            // A fill byte before another marker is legal; keep scanning from it.
            0xFF => {
                from -= 1;
                continue;
            }
            // Behind the end of an image anything may stand.
            jpeg::EOI if legal > 0 && legal == total => return Some(&block[..from - 2]),
            _ => false,
        };
        legal += u32::from(is_legal);
        total += 1;
    }
    (legal * 100 >= total * MIN_LEGAL_FF_PERCENT).then_some(block)
}
