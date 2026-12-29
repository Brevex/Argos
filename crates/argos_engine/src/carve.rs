//! Images found by what they look like, with no help from a filesystem.
//!
//! [`Detector`] finds the signatures in a buffer, and [`validate`] takes a
//! candidate through the whole of its format ([`jpeg`], [`png`]). A signature
//! alone is never a finding. [`reassemble`] looks for the rest of an image that
//! breaks off on the way. What was written over is gone.
//!
//! Nothing here opens a file: the bytes come from whatever can be read and
//! sought. They are untrusted, and every read ends at a limit fixed before the
//! first, so that a corrupt length cannot lead a validator away.
//!
//! The detector runs over every byte of the medium. It is judged in bytes per
//! second, and allocates nothing per hit.

use std::io::{Read, Seek};

use memchr::memmem::Finder;

use crate::finding::{ByteOffset, Format, MediumError, read_up_to};
use reassemble::Broken;

pub mod blocks;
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
pub mod reassemble;
pub mod rebuild;
pub mod strands;

/// Largest image carved, in bytes. Far above any photograph, so that a corrupt
/// length or a missing end cannot make a validator walk the whole medium.
pub const MAX_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

/// How a JPEG begins: the start of the image, and the `0xFF` of the next
/// marker. Source: ITU-T T.81, Annex B.1.
const JPEG_SOI: [u8; 3] = [0xFF, 0xD8, 0xFF];

/// PNG file signature. Source: RFC 2083 / ISO 15948 §5.2.
pub(crate) const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Bytes consecutive buffers given to [`Detector::hits_in`] have to share, or a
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
            jpeg_header: Finder::new(&JPEG_SOI),
            png_header: Finder::new(&PNG_SIGNATURE),
        }
    }

    /// Appends every signature in `window` to `out`, in order of offset, and
    /// returns whether all of them fit under `cap`.
    ///
    /// `start` is the absolute position of `window[0]`. Without the cap, free
    /// space filled with a repeated signature would exhaust the memory
    /// (`A-BOUNDED-ALLOC`).
    pub fn hits_in(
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
            let hits = hits.filter(|&i| begins_jpeg(&window[i..]));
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
    } else if begins_jpeg(prefix) {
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
fn begins_jpeg(bytes: &[u8]) -> bool {
    let is_marker = |code: &u8| *code == 0xFF || jpeg::has_segment(*code);
    bytes.starts_with(&JPEG_SOI) && bytes.get(JPEG_SOI.len()).is_none_or(is_marker)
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
    Broken(Broken),
    /// No image: nothing behind the signature decodes.
    Nothing,
}

/// Memory the validators use again for each candidate.
#[derive(Debug, Default)]
pub struct Scratch {
    stream: Vec<u8>,
    seg: Vec<u8>,
    inflate_out: Vec<u8>,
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
struct Bytes<'a, R> {
    src: &'a mut R,
    /// Absolute offset of `buf[0]`.
    buf_start: u64,
    /// Valid length of `buf`.
    buf_len: usize,
    /// Next unread index into `buf`.
    idx: usize,
    /// Absolute end limit; no byte at or past it is ever returned.
    end: u64,
    /// Reused refill buffer, owned by the caller's `Scratch`.
    buf: &'a mut Vec<u8>,
    /// Bytes the next refill reads, doubling up to [`REFILL_BYTES`].
    step: usize,
    /// How far behind a multiple of [`SECTOR_BYTES`] the sectors of the medium
    /// begin in this source.
    sector_at: usize,
    /// Where the first blank sector read begins ([`Bytes::note_blank`]), past
    /// every offset as long as none is known.
    blank: u64,
}

impl<'a, R: Read + Seek> Bytes<'a, R> {
    /// A cursor over `src` from `start` (absolute) up to `end` (exclusive).
    fn new(src: &'a mut R, start: u64, end: u64, buf: &'a mut Vec<u8>) -> Self {
        buf.clear();
        Self {
            src,
            buf_start: start,
            buf_len: 0,
            idx: 0,
            end,
            buf,
            step: FIRST_REFILL_BYTES,
            sector_at: 0,
            blank: u64::MAX,
        }
    }

    /// States that a sector of the medium begins at `at`, for a source that is
    /// no medium itself.
    fn align_sectors(&mut self, at: u64) {
        self.sector_at = usize::try_from(at % SECTOR_BYTES as u64).unwrap_or(0);
    }

    /// Absolute offset of the next unread byte.
    fn pos(&self) -> u64 {
        self.buf_start + self.idx as u64
    }

    /// Next byte, or `None` at the end limit or source EOF.
    #[inline]
    fn next(&mut self) -> Result<Option<u8>, MediumError> {
        if self.idx == self.buf_len && !self.refill()? {
            return Ok(None);
        }
        let byte = self.buf[self.idx];
        self.idx += 1;
        Ok(Some(byte))
    }

    /// The next `N` bytes, or `None` when the limit or EOF cuts them short.
    fn array<const N: usize>(&mut self) -> Result<Option<[u8; N]>, MediumError> {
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
    /// medium, and [`Bytes::rewind`] can give them back.
    #[inline]
    fn take_clean(&mut self, n: usize) -> Option<u64> {
        debug_assert!(n <= 8, "a window wider than a u64 cannot be packed: {n}");
        let end = self.idx.checked_add(n)?;
        if end > self.buf_len {
            return None;
        }
        let window = self.buf.get(self.idx..end)?;
        let mut packed = 0_u64;
        for byte in window {
            if *byte == 0xFF {
                return None;
            }
            packed = (packed << 8) | u64::from(*byte);
        }
        self.idx = end;
        Some(packed)
    }

    /// Gives back `n` bytes taken with [`Bytes::take_clean`] since the last
    /// refill.
    #[inline]
    fn rewind(&mut self, n: usize) {
        self.idx = self.idx.saturating_sub(n);
    }

    /// Goes to `at`, in front of or behind what was read.
    fn go_to(&mut self, at: u64) {
        (self.buf_start, self.buf_len, self.idx) = (at, 0, 0);
    }

    /// Appends exactly `n` bytes to `out`. `false`, and nothing appended, when
    /// the limit or the end of the medium comes first.
    fn read_into(&mut self, out: &mut Vec<u8>, n: usize) -> Result<bool, MediumError> {
        let mark = out.len();
        out.reserve(n);
        let mut remaining = n;
        while remaining > 0 {
            if self.idx == self.buf_len && !self.refill()? {
                out.truncate(mark);
                return Ok(false);
            }
            let take = remaining.min(self.buf_len - self.idx);
            out.extend_from_slice(&self.buf[self.idx..self.idx + take]);
            self.idx += take;
            remaining -= take;
        }
        Ok(true)
    }

    /// Skips `n` bytes; `false` when the limit is hit first.
    fn skip(&mut self, n: u64) -> bool {
        let buffered = (self.buf_len - self.idx) as u64;
        if n <= buffered {
            self.idx += usize::try_from(n).unwrap_or_else(|_| {
                unreachable!("n <= buffered bytes, which fits usize");
            });
            return true;
        }
        let target = self.pos().saturating_add(n);
        if target > self.end {
            // Position past the limit: consume what is buffered and report short.
            self.idx = self.buf_len;
            self.buf_start = target.min(self.end);
            self.buf_len = 0;
            self.idx = 0;
            return false;
        }
        self.buf_start = target;
        self.buf_len = 0;
        self.idx = 0;
        true
    }

    /// Refills the buffer at the current position; `false` at the limit or the
    /// end. A failure names that position and leaves it where it was.
    fn refill(&mut self) -> Result<bool, MediumError> {
        let pos = self.pos();
        if pos >= self.end {
            return Ok(false);
        }
        let left = usize::try_from(self.end - pos).unwrap_or(usize::MAX);
        // Up to the end of a sector, so that each is seen in one piece.
        let want = left.min(self.step - self.within_sector(pos));
        self.step = self.step.saturating_mul(2).min(REFILL_BYTES);
        let before = self.buf.get(..self.buf_len);
        let before = before.and_then(<[u8]>::last_chunk).copied();
        self.buf.resize(want, 0);
        let filled = read_up_to(self.src, pos, self.buf)?;
        self.buf.truncate(filled);
        self.buf_start = pos;
        self.buf_len = filled;
        self.idx = 0;
        if self.blank == u64::MAX {
            self.note_blank(before);
        }
        Ok(filled > 0)
    }

    /// Looks for a blank sector anew, in what is unread and what follows.
    fn watch_for_blank(&mut self) {
        self.blank = u64::MAX;
        self.note_blank(None);
    }

    /// How far into a sector of the medium `pos` lies.
    fn within_sector(&self, pos: u64) -> usize {
        let within = usize::try_from(pos % SECTOR_BYTES as u64).unwrap_or(0);
        (within + SECTOR_BYTES - self.sector_at) % SECTOR_BYTES
    }

    /// Notes the first blank sector among the unread bytes. `before` are the two
    /// in front of them.
    ///
    /// What was never written, or was erased, reads as one byte repeated, from
    /// the start of a sector on. Data can hold such a row too, but it hardly
    /// ever begins there. It may well end on one such byte, and seldom on two.
    fn note_blank(&mut self, before: Option<[u8; 2]>) {
        let pos = self.pos();
        let unread = &self.buf[self.idx..self.buf_len];
        let begun = (SECTOR_BYTES - self.within_sector(pos)) % SECTOR_BYTES;
        let Some((begun, sectors)) = unread.split_at_checked(begun) else {
            return;
        };
        let mut before = begun.last_chunk().copied().or(before);
        let mut at = pos + begun.len() as u64;
        for sector in sectors.as_chunks::<SECTOR_BYTES>().0 {
            let first = sector[0];
            if before != Some([first; 2]) && sector.iter().all(|byte| *byte == first) {
                self.blank = at;
                return;
            }
            before = sector.last_chunk().copied();
            at += SECTOR_BYTES as u64;
        }
    }
}
