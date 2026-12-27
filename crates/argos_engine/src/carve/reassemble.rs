//! Fragment reassembly: images whose bytes do not lie in one piece.
//!
//! A file is split when the filesystem finds no free run long enough for it.
//! Its signature and its footer are still there, and the pieces between them
//! have to be found. Every piece begins where a cluster does ([`Grid`]).
//!
//! How that goes depends on what the format gives away. A PNG says it itself:
//! the checksum of the chunk that goes across a join covers both sides of it,
//! so [`follow_chunks`] goes from piece to piece. A JPEG has nothing of the
//! kind, and [`join`](super::join) judges its joins by the picture.
//!
//! What either finds is [`Confidence::Reassembled`], below a contiguous carve:
//! that its bytes belong together was worked out, and not how the medium stored
//! them. The extents are recorded, so that anyone can put it together again
//! (`A-PROVENANCE`), and read it as one stream meanwhile ([`Assembled`]).
//!
//! [`Confidence::Reassembled`]: crate::finding::Confidence

use std::io::{self, Read, Seek, SeekFrom};
use std::iter::successors;
use std::num::NonZero;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::{Scratch, Verdict, blocks, png};
use crate::finding::{ByteOffset, ByteRange, Format, MediumError, Spans, clears_floor};

/// Bytes between the places where a piece may begin when no volume says it: the
/// smallest cluster in ordinary use. A larger one would pass over real
/// boundaries.
pub const BLOCK_BYTES: u64 = blocks::BLOCK_BYTES as u64;

/// Furthest that the next piece of a PNG is looked for from the one before.
///
/// Every step is a chunk to be summed up, and nothing narrows them down.
pub const MAX_GAP_BYTES: u64 = 64 * 1024 * 1024;

/// Largest number of fragments in one image.
///
/// Real ones run to a handful. The bound keeps a crafted medium from driving
/// the search (`A-BOUNDED-ALLOC`).
pub const MAX_FRAGMENTS: usize = 16;

/// Largest number of places that the search for one PNG looks at.
///
/// Both ways in steps of [`BLOCK_BYTES`], [`MAX_GAP_BYTES`] make 32,768 of them
/// for each join. So it finds every image of up to nine pieces, wherever they
/// lie.
pub const MAX_HYPOTHESES: u64 = 262_144;

/// Places looked at between two questions whether the search is to stop.
///
/// Each takes microseconds, and up to a millisecond when there is a chunk to sum
/// up. So a search ends soon after it is told to, and asking costs next to
/// nothing.
const ATTEMPTS_PER_CHECK: u64 = 16;

/// The places where the pieces of a file can begin: the clusters of the volume
/// it was written to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Grid {
    unit: NonZero<u64>,
    /// The first place, below `unit`.
    origin: u64,
}

impl Default for Grid {
    /// The blocks of the medium.
    fn default() -> Self {
        Self::of_blocks(0)
    }
}

impl Grid {
    /// The grid with a place every `unit` bytes, of which `through` is one.
    #[must_use]
    pub const fn new(unit: NonZero<u64>, through: u64) -> Self {
        let origin = through % unit.get();
        Self { unit, origin }
    }

    /// The same with [`BLOCK_BYTES`] for a unit, for when no volume says it.
    #[must_use]
    pub const fn of_blocks(through: u64) -> Self {
        const UNIT: NonZero<u64> = NonZero::new(BLOCK_BYTES).expect("a block has bytes");
        Self::new(UNIT, through)
    }

    /// Bytes from one place to the next.
    #[must_use]
    pub const fn unit(self) -> u64 {
        self.unit.get()
    }

    /// The place at or below `at`. In front of the first there is none, and every
    /// offset is its own answer.
    #[must_use]
    pub fn floor(self, at: u64) -> u64 {
        at.checked_sub(self.origin)
            .map_or(at, |into| at - into % self.unit)
    }

    /// The place at or above `at`.
    #[must_use]
    pub fn ceil(self, at: u64) -> u64 {
        if self.has(at) {
            at
        } else {
            self.floor(at).saturating_add(self.unit())
        }
    }

    /// Whether `at` is one of the places.
    #[must_use]
    pub fn has(self, at: u64) -> bool {
        self.floor(at) == at
    }
}

/// Where the pieces of a file can begin, and where any of them can end.
///
/// A file lies on the clusters of its volume. What was written over it since can lie
/// on those of another, and they need not be the same: partitions began at sector 63
/// until about 2007, and have begun at a whole mebibyte since.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grids {
    own: Grid,
    others: Box<[Grid]>,
}

impl Grids {
    /// Those of a file that lies on `own`, where there have been volumes with the
    /// grids `others`. The blocks of the medium are one of them, for any volume that
    /// is not known.
    #[must_use]
    pub fn new(own: Grid, others: impl IntoIterator<Item = Grid>) -> Self {
        let others = others.into_iter().chain([Grid::default()]);
        Self {
            own,
            others: others.filter(|grid| *grid != own).collect(),
        }
    }

    /// The grid of the file: each of its pieces begins on it, and ends there unless
    /// something was written over it.
    #[must_use]
    pub const fn own(&self) -> Grid {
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
        let next = |grid: Grid| grid.floor(at).saturating_add(grid.unit());
        let others = self.others.iter().map(|grid| next(*grid));
        others.fold(next(self.own), u64::min)
    }
}

impl From<Grid> for Grids {
    /// Those of a file of which no volume is known but its own.
    fn from(own: Grid) -> Self {
        Self::new(own, [])
    }
}

/// How hard the search for the pieces of a PNG is allowed to try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Largest number of fragments in one assembly.
    pub max_fragments: usize,
    /// Largest number of places looked at.
    pub max_hypotheses: u64,
    /// Where a fragment can begin.
    pub grid: Grid,
    /// Lowest offset a fragment may begin at, as `medium_len` is the highest. A
    /// caller that holds a region in memory sets both to the region, so that
    /// nothing is asked of bytes it does not have.
    pub search_floor: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_fragments: MAX_FRAGMENTS,
            max_hypotheses: MAX_HYPOTHESES,
            grid: Grid::default(),
            search_floor: 0,
        }
    }
}

/// A candidate image that broke mid-stream, with what the decoder learned.
///
/// A photograph can decode to its end and break all the same, where its pixels
/// say that another one begins ([`join::torn`](super::join::torn)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Broken {
    /// Where the image starts on the medium.
    #[serde(rename = "offset")]
    pub header: ByteOffset,
    /// Where the decoder stopped, or where the pixels are torn. The fragment ends
    /// there or before, because a decoder can go on for a while in the bytes of
    /// something else.
    pub break_at: ByteOffset,
    /// First byte past the last unit that decoded whole, at or below
    /// [`Broken::break_at`]: an MCU of a JPEG, a chunk of a PNG. `[header,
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
    pub declared: Option<(u32, u32)>,
    /// Units of the image the decoder accounted for: MCUs for a JPEG, and zero
    /// for a format that does not count in them.
    pub decoded: u32,
    /// Units the whole image takes, in the same counting.
    pub required: u32,
    /// MCUs between the restart markers the frame declares, zero when it
    /// declares none.
    ///
    /// After a restart marker the DC predictors start over, so a fragment can
    /// be decoded from there without the one before it, and the number of the
    /// marker narrows down where in the picture it belongs (Uzun & Sencar,
    /// 2015).
    #[serde(default)]
    pub restarts: u16,
}

/// The two fields a manifest states [`Broken::declared`] in.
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

impl Broken {
    /// Whether the frame declares a picture at least `floor` pixels on its
    /// long side. A frame that declares nothing clears every floor.
    #[must_use]
    pub fn clears(&self, floor: u32) -> bool {
        clears_floor(self.declared, floor)
    }

    /// How much of the image the decoder reached, from 0 to 1. Zero when its
    /// size is unknown.
    #[must_use]
    pub fn progress(&self) -> f64 {
        if self.required == 0 {
            return 0.0;
        }
        f64::from(self.decoded) / f64::from(self.required)
    }
}

/// A reassembled image: which bytes, in which order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reassembly {
    /// Source extents in file order. Concatenating them yields the image.
    pub extents: Vec<ByteRange>,
    /// Image length in bytes, as the decoder confirmed it.
    pub length: u64,
}

/// What one search found and what it cost.
///
/// The cost is there whether or not anything was found, because the budget all
/// the broken images of a medium share is charged for both.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attempt {
    /// The image, when the decoder and the picture confirmed one.
    pub reassembly: Option<Reassembly>,
    /// What the search spent.
    pub cost: Cost,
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
}

/// Puts `broken`, a PNG, together, in however many pieces it is.
///
/// The checksum of the chunk that goes across a join covers both sides of it.
/// So the first distance at which that chunk is whole is the right one, and no
/// step is reconsidered. A piece inside one chunk joins nothing, and an image
/// with such a piece is not found.
///
/// The bytes in `spoken_for` are those of other recoveries. Offered again, one
/// file could be reported twice, under two hashes that nothing can merge
/// (`A-PROVENANCE`).
///
/// `cancelled` is asked every so often, and a search it ends finds nothing.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn follow_chunks<R: Read + Seek>(
    src: &mut R,
    broken: Broken,
    spoken_for: &Spans,
    medium_len: u64,
    limits: Limits,
    scratch: &mut Scratch,
    cancelled: &dyn Fn() -> bool,
) -> Result<Attempt, MediumError> {
    let mut search = Search {
        src,
        scratch,
        spoken_for,
        medium_len,
        limits,
        cancelled,
        cost: Cost::default(),
    };
    let reassembly = search.pieces_from(broken.header.get())?;
    Ok(Attempt {
        reassembly,
        cost: search.cost,
    })
}

/// The search for the pieces of one PNG, as it stands.
struct Search<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    spoken_for: &'a Spans,
    medium_len: u64,
    limits: Limits,
    cancelled: &'a dyn Fn() -> bool,
    cost: Cost,
}

impl<R: Read + Seek> Search<'_, R> {
    /// Whether the search has to end: it looked at every place it may, or was
    /// told to stop.
    fn is_over(&self) -> bool {
        let is_asked = self.cost.hypotheses.is_multiple_of(ATTEMPTS_PER_CHECK);
        self.cost.hypotheses >= self.limits.max_hypotheses || is_asked && (self.cancelled)()
    }

    /// The image whose first piece is at `start`.
    fn pieces_from(&mut self, mut start: u64) -> Result<Option<Reassembly>, MediumError> {
        let mut path: Vec<ByteRange> = Vec::new();
        while path.len() < self.limits.max_fragments {
            // Everything that the last piece may run to.
            let rest = self.medium_len.saturating_sub(start);
            let rest = rest.min(super::MAX_IMAGE_BYTES);
            path.push(ByteRange::new(ByteOffset::new(start), rest));
            let mut stream = Assembled::new(self.src, &path);
            let (from, to) = (ByteOffset::new(0), stream.len());
            let broken = match png::validate(&mut stream, from, to, self.scratch)? {
                Verdict::Whole(length) => {
                    let extents = trim_to(&path, length);
                    let is_file = extents.len() == path.len() && disjoint(&extents);
                    return Ok(is_file.then_some(Reassembly { extents, length }));
                }
                Verdict::Broken(broken) => broken,
                Verdict::Nothing => break,
            };
            self.cost.path_decodes = self.cost.path_decodes.saturating_add(1);
            let read = broken.break_at.get();
            self.cost.path_bytes = self.cost.path_bytes.saturating_add(read);

            // From places in the file to places on the medium. A chunk whose
            // checksum holds can still break off before the join it proved.
            path.pop();
            let before = total_len(&path);
            let on_medium =
                |at: ByteOffset| Some(start.saturating_add(at.get().checked_sub(before)?));
            let open = on_medium(broken.decoded_end).zip(on_medium(broken.break_at));
            let Some((open, stopped)) = open else { break };
            let Some((end, next)) = self.next_piece(start, open..stopped)? else {
                break;
            };
            path.push(ByteRange::new(ByteOffset::new(start), end - start));
            start = next;
        }
        Ok(None)
    }

    /// Where the piece at `start` ends and where the file goes on, when the
    /// piece ends inside the chunk that is `open`.
    fn next_piece(
        &mut self,
        start: u64,
        open: Range<u64>,
    ) -> Result<Option<(u64, u64)>, MediumError> {
        let grid = self.limits.grid;
        let first = grid.ceil(open.start.max(start.saturating_add(1)));
        let ends = successors(Some(first), |end| end.checked_add(grid.unit()));
        let ends = ends.take_while(|end| *end <= open.end);
        let Some(chunk) = png::SplitChunk::read(self.src, open.start, ends, self.scratch)? else {
            return Ok(None);
        };
        // The nearest first, and those ahead before those behind.
        let furthest = i64::try_from(MAX_GAP_BYTES).unwrap_or(i64::MAX);
        let step = i64::try_from(grid.unit()).unwrap_or(i64::MAX);
        let ahead = successors(Some(step), |distance| distance.checked_add(step))
            .take_while(|distance| *distance <= furthest);
        let reach = self.limits.search_floor..self.medium_len;
        for distance in ahead.clone().chain(ahead.map(|distance| -distance)) {
            if self.is_over() {
                break;
            }
            self.cost.hypotheses += 1;
            if !chunk.can_go_on(self.src, distance, &reach, self.scratch)? {
                continue;
            }
            self.cost.probe_bytes = self.cost.probe_bytes.saturating_add(chunk.rest_bytes());
            let end = chunk.end_for(self.src, distance, &reach, self.scratch)?;
            let next = end.and_then(|end| end.checked_add_signed(distance));
            if let Some((end, next)) = end.zip(next)
                && !self.spoken_for.has(next)
            {
                return Ok(Some((end, next)));
            }
        }
        Ok(None)
    }
}

/// Whether an extent list describes each byte at most once. A fragment proposed
/// behind the header can run on across it, and no allocator gives a file the
/// same bytes twice (`A-PROVENANCE`).
fn disjoint(extents: &[ByteRange]) -> bool {
    extents.iter().enumerate().all(|(index, first)| {
        extents[index + 1..]
            .iter()
            .all(|second| !first.overlaps(*second))
    })
}

/// Cuts an extent list down to `length` bytes, where the decoder found the end
/// of the image. The manifest must not claim bytes the file does not contain.
fn trim_to(extents: &[ByteRange], length: u64) -> Vec<ByteRange> {
    let mut kept = Vec::with_capacity(extents.len());
    let mut remaining = length;
    for extent in extents {
        if remaining == 0 {
            break;
        }
        let take = extent.len.min(remaining);
        kept.push(ByteRange::new(extent.start, take));
        remaining -= take;
    }
    kept
}

/// Extents of a medium read as one stream, so that a decoder need not know the
/// bytes were ever apart. Offsets are those of the file: zero is its first
/// byte, wherever that lies.
#[derive(Debug)]
pub struct Assembled<'a, R> {
    src: &'a mut R,
    extents: &'a [ByteRange],
    /// Extent currently being read.
    index: usize,
    /// Bytes already produced from the current extent.
    consumed: u64,
    /// Whether the source is positioned for the current extent.
    positioned: bool,
}

impl<'a, R: Read + Seek> Assembled<'a, R> {
    /// Presents `extents` of `src` as one stream, in the given order. That is
    /// the order of the file, whose later bytes often lie at lower offsets.
    pub fn new(src: &'a mut R, extents: &'a [ByteRange]) -> Self {
        Self {
            src,
            extents,
            index: 0,
            consumed: 0,
            positioned: false,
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
            .take(self.index)
            .fold(0_u64, |sum, extent| sum.saturating_add(extent.len))
            .saturating_add(self.consumed)
    }
}

/// Length of an extent list. It saturates: one that overflows can only come
/// from a corrupt medium.
#[must_use]
fn total_len(extents: &[ByteRange]) -> u64 {
    extents
        .iter()
        .fold(0_u64, |sum, extent| sum.saturating_add(extent.len))
}

impl<R: Read + Seek> Read for Assembled<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(extent) = self.extents.get(self.index) else {
                return Ok(0);
            };
            let remaining = extent.len.saturating_sub(self.consumed);
            if remaining == 0 {
                self.index += 1;
                self.consumed = 0;
                self.positioned = false;
                continue;
            }
            if !self.positioned {
                let at = extent
                    .start
                    .checked_add(self.consumed)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "extent position overflows the medium's address space",
                        )
                    })?
                    .get();
                self.src.seek(SeekFrom::Start(at))?;
                self.positioned = true;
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
            self.consumed = self.consumed.saturating_add(read as u64);
            return Ok(read);
        }
    }
}

impl<R: Read + Seek> Seek for Assembled<'_, R> {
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
        self.index = self.extents.len();
        self.consumed = 0;
        self.positioned = false;
        for (index, extent) in self.extents.iter().enumerate() {
            if remaining < extent.len {
                self.index = index;
                self.consumed = remaining;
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
