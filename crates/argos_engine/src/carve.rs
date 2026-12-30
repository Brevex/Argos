//! Images found by what they look like, with no help from a filesystem.
//!
//! [`Detector`] finds the signatures in a buffer, and [`validate`] takes a
//! candidate through the whole of its format ([`jpeg`], [`png`]). A signature
//! alone is never a finding. [`png`] and [`join`] look for the rest of an image that
//! breaks off on the way. What was written over is gone.
//!
//! Nothing here opens a file: the bytes come from whatever can be read and
//! sought. They are untrusted, and every read ends at a limit fixed before the
//! first, so that a corrupt length cannot lead a validator away.
//!
//! The detector runs over every byte of the medium. It is judged in bytes per
//! second, and allocates nothing per hit.

use std::io::{self, Read, Seek, SeekFrom};
use std::mem;
use std::num::NonZero;

use memchr::memmem::Finder;
use serde::{Deserialize, Serialize};

use crate::finding::{
    ByteOffset, ByteRange, Format, MediumError, meets_min_long_side, push_coalescing, read_up_to,
    sort_and_coalesce, total_len,
};

pub mod compose;
pub mod decode;
pub mod entropy;
mod evidence;
pub mod graft;
pub mod join;
pub mod jpeg;
mod piece;
pub mod png;
mod raster;
pub mod rebuild;
pub mod strands;

/// Largest image carved, in bytes. Far above any photograph, so that a corrupt
/// length or a missing end cannot make a validator walk the whole medium.
pub const MAX_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

/// How a JPEG begins: the start of the image, and the `0xFF` of the next
/// marker. Source: ITU-T T.81, Annex B.1.
const JPEG_SIGNATURE: [u8; 3] = [0xFF, 0xD8, 0xFF];

/// PNG file signature. Source: RFC 2083 / ISO 15948 §5.2.
pub(crate) const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Bytes consecutive buffers given to [`Detector::find_signatures`] have to share, or a
/// signature across the boundary is lost.
pub const SIGNATURE_OVERLAP_BYTES: usize = PNG_SIGNATURE.len() - 1;

/// A signature hit: a position that might start an image, until [`validate`]
/// says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Candidate {
    /// Absolute byte position of the signature in the medium.
    pub offset: ByteOffset,
    /// Format whose signature matched.
    pub format: Format,
}

/// Finds all signatures in a buffer in one pass.
#[derive(Debug)]
pub struct Detector {
    jpeg_header: Finder<'static>,
    png_header: Finder<'static>,
}

impl Default for Detector {
    fn default() -> Self {
        Self::new()
    }
}

impl Detector {
    /// A detector for every format Argos carves.
    #[must_use]
    pub fn new() -> Self {
        Self {
            jpeg_header: Finder::new(&JPEG_SIGNATURE),
            png_header: Finder::new(&PNG_SIGNATURE),
        }
    }

    /// Appends every signature in `window` to `out`, in order of offset, and
    /// returns whether all of them fit under `cap`.
    ///
    /// `start` is the absolute position of `window[0]`. Without the cap, free
    /// space filled with a repeated signature would exhaust the memory
    /// (`A-BOUNDED-ALLOC`).
    pub fn find_signatures(
        &self,
        window: &[u8],
        start: ByteOffset,
        cap: usize,
        out: &mut Vec<Candidate>,
    ) -> bool {
        let mark = out.len();
        let at = |i: usize, format| Candidate {
            offset: ByteOffset::new(start.get().saturating_add(i as u64)),
            format,
        };
        for i in self.jpeg_header.find_iter(window) {
            // The finder goes on behind a hit, whose last byte can be the first
            // of the next one.
            let hits = [i, i + 2].into_iter();
            let hits = hits.filter(|&i| starts_with_jpeg(&window[i..]));
            out.extend(hits.map(|i| at(i, Format::Jpeg)));
        }
        out.extend(
            self.png_header
                .find_iter(window)
                .map(|i| at(i, Format::Png)),
        );
        out[mark..].sort_unstable();
        if out.len() <= cap {
            return true;
        }
        out.truncate(cap);
        false
    }
}

/// Bytes of a buffer [`identify`] needs to reach a verdict.
pub const MAX_SIGNATURE_BYTES: usize = PNG_SIGNATURE.len();

/// The format `prefix` looks like, if any. Only [`validate`] gives an answer to
/// report.
#[must_use]
pub fn identify(prefix: &[u8]) -> Option<Format> {
    if prefix.starts_with(&PNG_SIGNATURE) {
        Some(Format::Png)
    } else if starts_with_jpeg(prefix) {
        Some(Format::Jpeg)
    } else {
        None
    }
}

/// Whether `bytes` begin as a JPEG does: with its signature, and with a marker
/// that a segment follows.
///
/// The three bytes of the signature are in every 16 MB of any data, and only a
/// fifth of those places has such a marker. To look at each of the others is one
/// more place for a hard disk to go to.
fn starts_with_jpeg(bytes: &[u8]) -> bool {
    let is_marker = |code: &u8| *code == 0xFF || jpeg::has_segment(*code);
    bytes.starts_with(&JPEG_SIGNATURE) && bytes.get(JPEG_SIGNATURE.len()).is_none_or(is_marker)
}

/// Validates the candidate at `start` as `format`, reading at most `limit -
/// start` bytes. Callers cap `limit` at the end of the medium and at
/// [`MAX_IMAGE_BYTES`].
///
/// # Errors
///
/// Fails when `src` cannot be read. A violation of the format is no error but a
/// [`Verdict`].
pub fn validate<R: Read + Seek>(
    format: Format,
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<Verdict, MediumError> {
    match format {
        Format::Jpeg => jpeg::validate(src, start, limit, scratch),
        Format::Png => png::validate(src, start, limit, scratch),
    }
}

/// What the bytes at a candidate are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// One whole image of this many bytes.
    Whole(u64),
    /// The beginning of an image, up to where it breaks off.
    Broken(BrokenImage),
    /// No image: nothing behind the signature decodes.
    NotAnImage,
}

/// A candidate image that broke mid-stream, with what the decoder learned.
///
/// A photograph can decode to its end and break all the same, where its pixels
/// say that another one begins ([`join::torn`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokenImage {
    /// Where the image starts on the medium.
    #[serde(rename = "offset")]
    pub start: ByteOffset,
    /// Where the decoder stopped, or where the pixels are torn. The fragment ends
    /// there or before, because a decoder can go on for a while in the bytes of
    /// something else.
    pub break_at: ByteOffset,
    /// First byte past the last unit that decoded whole, at or below
    /// [`BrokenImage::break_at`]: an MCU of a JPEG, a chunk of a PNG. `[header,
    /// decoded_end)` is what the medium still holds of the image.
    pub decoded_end: ByteOffset,
    /// Format the header claimed.
    pub format: Format,
    /// Size the frame header declares, when the format states one before its
    /// data.
    ///
    /// Known without decoding anything, so that the search can spend its budget
    /// on photographs and not on cache entries.
    #[serde(flatten, with = "declared")]
    pub declared_size: Option<(u32, u32)>,
    /// Units of the image the decoder accounted for: MCUs for a JPEG, and zero
    /// for a format that does not count in them.
    #[serde(rename = "decoded")]
    pub decoded_units: u32,
    /// Units the whole image takes, in the same counting.
    #[serde(rename = "required")]
    pub required_units: u32,
}

/// The two fields a manifest states [`BrokenImage::declared_size`] in.
mod declared {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Frame {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declared_width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declared_height: Option<u32>,
    }

    #[expect(clippy::ref_option, reason = "the signature serde calls")]
    pub(super) fn serialize<S: Serializer>(
        size: &Option<(u32, u32)>,
        out: S,
    ) -> Result<S::Ok, S::Error> {
        let (declared_width, declared_height) = size.unzip();
        Frame {
            declared_width,
            declared_height,
        }
        .serialize(out)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> Result<Option<(u32, u32)>, D::Error> {
        let frame = Frame::deserialize(from)?;
        Ok(frame.declared_width.zip(frame.declared_height))
    }
}

impl BrokenImage {
    /// Whether the frame declares a picture at least `floor` pixels on its
    /// long side. A frame that declares nothing clears every floor.
    #[must_use]
    pub fn meets_min_long_side(&self, floor: u32) -> bool {
        meets_min_long_side(self.declared_size, floor)
    }

    /// How much of the image the decoder reached, from 0 to 1. Zero when its
    /// size is unknown.
    #[must_use]
    pub fn decoded_fraction(&self) -> f64 {
        if self.required_units == 0 {
            return 0.0;
        }
        f64::from(self.decoded_units) / f64::from(self.required_units)
    }
}

/// What a search spent, by kind of work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    /// Places where a piece was tried.
    pub hypotheses: u64,
    /// Bytes that were decoded there, or had to be summed up for a PNG. Data of
    /// one encoder goes on decoding wherever it comes from, and then the number
    /// of places says little about the work.
    pub probe_bytes: u64,
    /// Pieces decoded to their end, once they were taken.
    pub path_decodes: u64,
    /// Bytes those decodes covered.
    pub path_bytes: u64,
    /// Images decoded again from their first byte: complete ones, and photographs
    /// up to a join whose pixels are looked at.
    pub exact_decodes: u64,
    /// Bytes those decodes covered.
    pub exact_bytes: u64,
}

impl Cost {
    /// Adds what another search spent. The sums saturate: a total that wrapped
    /// would misreport a long run.
    pub fn merge(&mut self, other: Self) {
        self.hypotheses = self.hypotheses.saturating_add(other.hypotheses);
        self.probe_bytes = self.probe_bytes.saturating_add(other.probe_bytes);
        self.path_decodes = self.path_decodes.saturating_add(other.path_decodes);
        self.path_bytes = self.path_bytes.saturating_add(other.path_bytes);
        self.exact_decodes = self.exact_decodes.saturating_add(other.exact_decodes);
        self.exact_bytes = self.exact_bytes.saturating_add(other.exact_bytes);
    }

    fn add_hypothesis(&mut self, probe_bytes: u64) {
        self.merge(Self {
            hypotheses: 1,
            probe_bytes,
            ..Self::default()
        });
    }

    fn add_probe_bytes(&mut self, bytes: u64) {
        self.probe_bytes = self.probe_bytes.saturating_add(bytes);
    }

    fn add_path_decode(&mut self, path_bytes: u64) {
        self.merge(Self {
            path_decodes: 1,
            path_bytes,
            ..Self::default()
        });
    }

    fn add_exact_decode(&mut self, exact_bytes: u64) {
        self.merge(Self {
            exact_decodes: 1,
            exact_bytes,
            ..Self::default()
        });
    }
}

/// Memory the validators use again for each candidate.
#[derive(Debug, Default)]
pub struct Scratch {
    read_buffer: Vec<u8>,
    payload: Vec<u8>,
    inflated: Vec<u8>,
}

impl Scratch {
    /// Fresh working memory; buffers grow on first use and are reused after.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Bytes of one refill of the reader once it has grown: the largest JPEG
/// segment takes two.
const REFILL_BYTES: usize = 64 * 1024;

/// Bytes the first refill reads. A wrong hypothesis fails within a few bytes,
/// and reading 64 KiB for them is where a search would spend its time. Each
/// refill doubles, so a real image reaches the full size within a few.
const FIRST_REFILL_BYTES: usize = 1024;

/// Bytes of the smallest piece a disk is written in.
const SECTOR_BYTES: usize = 512;

/// Forward-only bounded cursor; positions are absolute source offsets.
struct ByteReader<'a, R> {
    src: &'a mut R,
    /// Absolute offset of `buf[0]`.
    buffer_start: u64,
    /// Valid length of `buf`.
    buffer_len: usize,
    /// Next unread index into `buf`.
    next_index: usize,
    /// Absolute end limit; no byte at or past it is ever returned.
    end: u64,
    /// Reused refill buffer, owned by the caller's `Scratch`.
    buffer: &'a mut Vec<u8>,
    /// Bytes the next refill reads, doubling up to [`REFILL_BYTES`].
    refill_bytes: usize,
    /// How far behind a multiple of [`SECTOR_BYTES`] the sectors of the medium
    /// begin in this source.
    sector_phase: usize,
    /// Where the first blank sector read begins ([`ByteReader::find_blank_sector`]), past
    /// every offset as long as none is known.
    first_blank_sector: u64,
}

impl<'a, R: Read + Seek> ByteReader<'a, R> {
    /// A cursor over `src` from `start` (absolute) up to `end` (exclusive).
    fn new(src: &'a mut R, start: u64, end: u64, buffer: &'a mut Vec<u8>) -> Self {
        buffer.clear();
        Self {
            src,
            buffer_start: start,
            buffer_len: 0,
            next_index: 0,
            end,
            buffer,
            refill_bytes: FIRST_REFILL_BYTES,
            sector_phase: 0,
            first_blank_sector: u64::MAX,
        }
    }

    /// States that a sector of the medium begins at `at`, for a source that is
    /// no medium itself.
    fn set_sector_start(&mut self, at: u64) {
        self.sector_phase = usize::try_from(at % SECTOR_BYTES as u64).unwrap_or(0);
    }

    /// Absolute offset of the next unread byte.
    fn position(&self) -> u64 {
        self.buffer_start + self.next_index as u64
    }

    /// Next byte, or `None` at the end limit or source EOF.
    #[inline]
    fn next(&mut self) -> Result<Option<u8>, MediumError> {
        if self.next_index == self.buffer_len && !self.refill()? {
            return Ok(None);
        }
        let byte = self.buffer[self.next_index];
        self.next_index += 1;
        Ok(Some(byte))
    }

    /// The next `N` bytes, or `None` when the limit or EOF cuts them short.
    fn read_array<const N: usize>(&mut self) -> Result<Option<[u8; N]>, MediumError> {
        let mut out = [0_u8; N];
        for slot in &mut out {
            let Some(byte) = self.next()? else {
                return Ok(None);
            };
            *slot = byte;
        }
        Ok(Some(out))
    }

    /// Takes `n` buffered bytes, packed big-endian, when that many are there
    /// and none is `0xFF`. Each is then one byte of the data as well as of the
    /// medium, and [`ByteReader::rewind`] can give them back.
    #[inline]
    fn take_unescaped(&mut self, n: usize) -> Option<u64> {
        debug_assert!(n <= 8, "a window wider than a u64 cannot be packed: {n}");
        let end = self.next_index.checked_add(n)?;
        if end > self.buffer_len {
            return None;
        }
        let window = self.buffer.get(self.next_index..end)?;
        let mut packed = 0_u64;
        for byte in window {
            if *byte == 0xFF {
                return None;
            }
            packed = (packed << 8) | u64::from(*byte);
        }
        self.next_index = end;
        Some(packed)
    }

    /// Gives back `n` bytes taken with [`ByteReader::take_unescaped`] since the last
    /// refill.
    #[inline]
    fn rewind(&mut self, n: usize) {
        self.next_index = self.next_index.saturating_sub(n);
    }

    /// Goes to `at`, in front of or behind what was read.
    fn move_to(&mut self, at: u64) {
        (self.buffer_start, self.buffer_len, self.next_index) = (at, 0, 0);
    }

    /// Appends exactly `n` bytes to `out`. `false`, and nothing appended, when
    /// the limit or the end of the medium comes first.
    fn read_into(&mut self, out: &mut Vec<u8>, n: usize) -> Result<bool, MediumError> {
        let mark = out.len();
        out.reserve(n);
        let mut remaining = n;
        while remaining > 0 {
            if self.next_index == self.buffer_len && !self.refill()? {
                out.truncate(mark);
                return Ok(false);
            }
            let take = remaining.min(self.buffer_len - self.next_index);
            out.extend_from_slice(&self.buffer[self.next_index..self.next_index + take]);
            self.next_index += take;
            remaining -= take;
        }
        Ok(true)
    }

    /// Skips `n` bytes; `false` when the limit is hit first.
    fn skip(&mut self, n: u64) -> bool {
        let buffered = (self.buffer_len - self.next_index) as u64;
        if n <= buffered {
            self.next_index += usize::try_from(n).unwrap_or_else(|_| {
                unreachable!("n <= buffered bytes, which fits usize");
            });
            return true;
        }
        let target = self.position().saturating_add(n);
        if target > self.end {
            // Position past the limit: consume what is buffered and report short.
            self.next_index = self.buffer_len;
            self.buffer_start = target.min(self.end);
            self.buffer_len = 0;
            self.next_index = 0;
            return false;
        }
        self.buffer_start = target;
        self.buffer_len = 0;
        self.next_index = 0;
        true
    }

    /// Refills the buffer at the current position; `false` at the limit or the
    /// end. A failure names that position and leaves it where it was.
    fn refill(&mut self) -> Result<bool, MediumError> {
        let pos = self.position();
        if pos >= self.end {
            return Ok(false);
        }
        let left = usize::try_from(self.end - pos).unwrap_or(usize::MAX);
        // Up to the end of a sector, so that each is seen in one piece.
        let want = left.min(self.refill_bytes - self.offset_in_sector(pos));
        self.refill_bytes = self.refill_bytes.saturating_mul(2).min(REFILL_BYTES);
        let before = self.buffer.get(..self.buffer_len);
        let before = before.and_then(<[u8]>::last_chunk).copied();
        self.buffer.resize(want, 0);
        let filled = read_up_to(self.src, pos, self.buffer)?;
        self.buffer.truncate(filled);
        self.buffer_start = pos;
        self.buffer_len = filled;
        self.next_index = 0;
        if self.first_blank_sector == u64::MAX {
            self.find_blank_sector(before);
        }
        Ok(filled > 0)
    }

    /// Looks for a blank sector anew, in what is unread and what follows.
    fn restart_blank_search(&mut self) {
        self.first_blank_sector = u64::MAX;
        self.find_blank_sector(None);
    }

    /// How far into a sector of the medium `pos` lies.
    fn offset_in_sector(&self, pos: u64) -> usize {
        let within = usize::try_from(pos % SECTOR_BYTES as u64).unwrap_or(0);
        (within + SECTOR_BYTES - self.sector_phase) % SECTOR_BYTES
    }

    /// Notes the first blank sector among the unread bytes. `before` are the two
    /// in front of them.
    ///
    /// What was never written, or was erased, reads as one byte repeated, from
    /// the start of a sector on. Data can hold such a row too, but it hardly
    /// ever begins there. It may well end on one such byte, and seldom on two.
    fn find_blank_sector(&mut self, before: Option<[u8; 2]>) {
        let pos = self.position();
        let unread = &self.buffer[self.next_index..self.buffer_len];
        let begun = (SECTOR_BYTES - self.offset_in_sector(pos)) % SECTOR_BYTES;
        let Some((begun, sectors)) = unread.split_at_checked(begun) else {
            return;
        };
        let mut before = begun.last_chunk().copied().or(before);
        let mut at = pos + begun.len() as u64;
        for sector in sectors.as_chunks::<SECTOR_BYTES>().0 {
            let first = sector[0];
            if before != Some([first; 2]) && sector.iter().all(|byte| *byte == first) {
                self.first_blank_sector = at;
                return;
            }
            before = sector.last_chunk().copied();
            at += SECTOR_BYTES as u64;
        }
    }
}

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
const MIN_JPEG_ENTROPY_BITS: f32 = 6.0;

/// Fewest `FF 00` pairs in a block of JPEG data.
///
/// A scan has to escape every `0xFF`. In 4 KiB of it there are about sixteen,
/// and in a smooth area only a few. One is enough: other compressed data has as
/// many `0xFF`, and a zero behind all of them happens in one block of a hundred
/// million.
const MIN_ESCAPED_FF_PER_BLOCK: u32 = 1;

/// Percentage of the `0xFF` bytes that must be followed by `0x00` or a restart
/// marker. Inside a scan all of them are.
const MIN_LEGAL_FF_PERCENT: u32 = 80;

/// Where a medium is blank and where it holds the data of a JPEG, in blocks of
/// [`BLOCK_BYTES`] counted from its start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockMap {
    /// Blocks with one value throughout: never written, or erased.
    pub blank: Vec<ByteRange>,
    /// Blocks with the data of a JPEG, whole or not.
    pub jpeg: Vec<ByteRange>,
    /// Bytes of such data for which there was no room in the list.
    pub unlisted_jpeg_bytes: u64,
    /// Blocks that could be a smooth part of a picture. Nothing in them says that
    /// they are, so they count only beside those that do.
    maybe_jpeg: Vec<ByteRange>,
}

impl BlockMap {
    /// Most runs of each kind that one thread keeps, in 8 MB
    /// (`A-BOUNDED-ALLOC`). A disk of 1 TB full of photographs has about as
    /// many runs as it has photographs, and they are shared out.
    const MAX_RUNS: usize = 1 << 19;

    /// Most bytes that count on each side of the data of a JPEG because they
    /// could be a smooth part of the same picture. The sky of a photograph of ten
    /// million pixels takes less than half of it.
    const MAX_SMOOTH_BYTES: u64 = 64 * BLOCK_BYTES as u64;

    /// Adds every block that lies whole in `window`, which begins at `start`.
    /// So no block is lost when consecutive windows share [`BLOCK_BYTES`].
    /// [`BlockMap::normalize`] follows the last window.
    pub fn add_window(&mut self, window: &[u8], start: ByteOffset) {
        let start = start.get();
        let first = usize::try_from(start.wrapping_neg() % BLOCK_BYTES as u64).unwrap_or(0);
        let blocks = window.get(first..).unwrap_or_default().as_chunks().0;
        let places = (start.saturating_add(first as u64)..).step_by(BLOCK_BYTES);
        for (at, block) in places.zip(blocks) {
            let (runs, unlisted) = if is_blank(block) {
                (&mut self.blank, 0)
            } else if is_jpeg_data(block) {
                (&mut self.jpeg, BLOCK_BYTES as u64)
            } else if could_be_jpeg_data(block) {
                (&mut self.maybe_jpeg, 0)
            } else {
                continue;
            };
            if runs.len() < Self::MAX_RUNS {
                push_coalescing(runs, at, BLOCK_BYTES as u64);
            } else {
                self.unlisted_jpeg_bytes += unlisted;
            }
        }
    }

    /// Adds what other windows held.
    pub fn merge(&mut self, other: Self) {
        self.blank.extend(other.blank);
        self.jpeg.extend(other.jpeg);
        self.maybe_jpeg.extend(other.maybe_jpeg);
        self.unlisted_jpeg_bytes += other.unlisted_jpeg_bytes;
    }

    /// Puts both lists in the order of the medium, each block in them once, and
    /// settles which blocks are a smooth part of a picture.
    pub fn normalize(&mut self) {
        for runs in [&mut self.blank, &mut self.jpeg, &mut self.maybe_jpeg] {
            sort_and_coalesce(runs);
        }
        let mut beside = Vec::new();
        for run in mem::take(&mut self.maybe_jpeg) {
            let (start, end) = (run.start.get(), run.end_saturating().get());
            let next = self.jpeg.partition_point(|jpeg| jpeg.start < run.start);
            let before = next.checked_sub(1).and_then(|last| self.jpeg.get(last));
            let len = run.len.min(Self::MAX_SMOOTH_BYTES);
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
    count_escaped_ff(block) >= MIN_ESCAPED_FF_PER_BLOCK
        && jpeg_data_in(block).is_some_and(|data| shannon_entropy(data) >= MIN_JPEG_ENTROPY_BITS)
}

/// Whether a block could be a smooth part of a picture: as dense as the data of
/// a JPEG, and without any `0xFF` that would have to be escaped.
fn could_be_jpeg_data(block: &[u8; BLOCK_BYTES]) -> bool {
    memchr::memchr(0xFF, block).is_none() && shannon_entropy(block) >= MIN_JPEG_ENTROPY_BITS
}

/// How many `FF 00` pairs a block holds.
fn count_escaped_ff(block: &[u8; BLOCK_BYTES]) -> u32 {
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
fn shannon_entropy(block: &[u8]) -> f32 {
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
fn jpeg_data_in(block: &[u8; BLOCK_BYTES]) -> Option<&[u8]> {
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

/// Largest number of fragments in one image.
///
/// Real ones run to a handful. The bound keeps a crafted medium from driving
/// the search (`A-BOUNDED-ALLOC`).
pub const MAX_FRAGMENTS: usize = 16;

/// The places where the pieces of a file can begin: the clusters of the volume
/// it was written to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClusterGrid {
    cluster_bytes: NonZero<u64>,
    /// The first place, below `cluster_bytes`.
    origin: u64,
}

impl Default for ClusterGrid {
    /// The blocks of the medium.
    fn default() -> Self {
        Self::of_blocks(0)
    }
}

impl ClusterGrid {
    /// The grid with a place every `cluster_bytes` bytes, of which `any_cluster` is one.
    #[must_use]
    pub const fn new(cluster_bytes: NonZero<u64>, any_cluster: u64) -> Self {
        let origin = any_cluster % cluster_bytes.get();
        Self {
            cluster_bytes,
            origin,
        }
    }

    /// The same with [`BLOCK_BYTES`] for a unit, for when no volume says it.
    #[must_use]
    pub const fn of_blocks(any_block: u64) -> Self {
        const CLUSTER_BYTES: NonZero<u64> =
            NonZero::new(BLOCK_BYTES as u64).expect("a block has bytes");
        Self::new(CLUSTER_BYTES, any_block)
    }

    /// Bytes from one place to the next.
    #[must_use]
    pub const fn cluster_bytes(self) -> u64 {
        self.cluster_bytes.get()
    }

    /// The place at or below `at`. In front of the first there is none, and every
    /// offset is its own answer.
    #[must_use]
    pub fn floor(self, at: u64) -> u64 {
        at.checked_sub(self.origin)
            .map_or(at, |into| at - into % self.cluster_bytes)
    }

    /// The place at or above `at`.
    #[must_use]
    pub fn ceil(self, at: u64) -> u64 {
        if self.contains(at) {
            at
        } else {
            self.floor(at).saturating_add(self.cluster_bytes())
        }
    }

    /// Whether `at` is one of the places.
    #[must_use]
    pub fn contains(self, at: u64) -> bool {
        self.floor(at) == at
    }
}

/// Where the pieces of a file can begin, and where any of them can end.
///
/// A file lies on the clusters of its volume. What was written over it since can lie
/// on those of another, and they need not be the same: partitions began at sector 63
/// until about 2007, and have begun at a whole mebibyte since.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterGrids {
    own: ClusterGrid,
    others: Box<[ClusterGrid]>,
}

impl ClusterGrids {
    /// Those of a file that lies on `own`, where there have been volumes with the
    /// grids `others`. The blocks of the medium are one of them, for any volume that
    /// is not known.
    #[must_use]
    pub fn new(own: ClusterGrid, others: impl IntoIterator<Item = ClusterGrid>) -> Self {
        let others = others.into_iter().chain([ClusterGrid::default()]);
        Self {
            own,
            others: others.filter(|grid| *grid != own).collect(),
        }
    }

    /// The grid of the file: each of its pieces begins on it, and ends there unless
    /// something was written over it.
    #[must_use]
    pub const fn own(&self) -> ClusterGrid {
        self.own
    }

    /// The last place on any of them that is not behind `at`.
    #[must_use]
    pub fn floor(&self, at: u64) -> u64 {
        let others = self.others.iter().map(|grid| grid.floor(at));
        others.fold(self.own.floor(at), u64::max)
    }

    /// The first place on any of them that is behind `at`.
    #[must_use]
    pub fn next(&self, at: u64) -> u64 {
        let next = |grid: ClusterGrid| grid.floor(at).saturating_add(grid.cluster_bytes());
        let others = self.others.iter().map(|grid| next(*grid));
        others.fold(next(self.own), u64::min)
    }
}

impl From<ClusterGrid> for ClusterGrids {
    /// Those of a file of which no volume is known but its own.
    fn from(own: ClusterGrid) -> Self {
        Self::new(own, [])
    }
}

/// Extents of a medium read as one stream, so that a decoder need not know the
/// bytes were ever apart. Offsets are those of the file: zero is its first
/// byte, wherever that lies.
#[derive(Debug)]
pub struct ExtentReader<'a, R> {
    src: &'a mut R,
    extents: &'a [ByteRange],
    /// Extent currently being read.
    extent_index: usize,
    /// Bytes already produced from the current extent.
    offset_in_extent: u64,
    /// Whether the source is positioned for the current extent.
    is_positioned: bool,
}

impl<'a, R: Read + Seek> ExtentReader<'a, R> {
    /// Presents `extents` of `src` as one stream, in the given order. That is
    /// the order of the file, whose later bytes often lie at lower offsets.
    pub fn new(src: &'a mut R, extents: &'a [ByteRange]) -> Self {
        Self {
            src,
            extents,
            extent_index: 0,
            offset_in_extent: 0,
            is_positioned: false,
        }
    }

    /// Total length of the assembled stream.
    #[must_use]
    pub fn len(&self) -> u64 {
        total_len(self.extents)
    }

    /// Whether the assembled stream holds no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Position in the assembled stream: bytes produced so far.
    fn position(&self) -> u64 {
        self.extents
            .iter()
            .take(self.extent_index)
            .fold(0_u64, |sum, extent| sum.saturating_add(extent.len))
            .saturating_add(self.offset_in_extent)
    }
}

impl<R: Read + Seek> Read for ExtentReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(extent) = self.extents.get(self.extent_index) else {
                return Ok(0);
            };
            let remaining = extent.len.saturating_sub(self.offset_in_extent);
            if remaining == 0 {
                self.extent_index += 1;
                self.offset_in_extent = 0;
                self.is_positioned = false;
                continue;
            }
            if !self.is_positioned {
                let at = extent
                    .start
                    .checked_add(self.offset_in_extent)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "extent position overflows the medium's address space",
                        )
                    })?
                    .get();
                self.src.seek(SeekFrom::Start(at))?;
                self.is_positioned = true;
            }
            let want = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            if want == 0 {
                return Ok(0);
            }
            let read = self.src.read(&mut buf[..want])?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the medium ends inside an extent this file claims",
                ));
            }
            self.offset_in_extent = self.offset_in_extent.saturating_add(read as u64);
            return Ok(read);
        }
    }
}

impl<R: Read + Seek> Seek for ExtentReader<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.len().checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position().checked_add_signed(delta),
        };
        let Some(target) = target else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a position before the start of the assembled file",
            ));
        };

        // Extent lists are short: a fragment budget bounds them, or the run
        // count of a filesystem.
        let mut remaining = target;
        self.extent_index = self.extents.len();
        self.offset_in_extent = 0;
        self.is_positioned = false;
        for (index, extent) in self.extents.iter().enumerate() {
            if remaining < extent.len {
                self.extent_index = index;
                self.offset_in_extent = remaining;
                break;
            }
            remaining = remaining.saturating_sub(extent.len);
        }
        Ok(target)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.position())
    }
}
