//! The walk that validates a PNG (ISO 15948, RFC 2083).
//!
//! It goes through a candidate as signature, `IHDR`, chunks, `IEND`. The length
//! and the CRC of every chunk are checked, and so are the size and the colour
//! type of `IHDR`. The `IDAT` stream is inflated as it goes by and dropped, up
//! to a limit, so that no crafted stream can fill the memory. The image breaks
//! off in the first chunk that is not whole.

use std::io::{Read, Seek};
use std::iter::successors;
use std::ops::Range;

use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

use super::{
    Assembled, Broken, Bytes, Cost, Grid, MAX_FRAGMENTS, MAX_IMAGE_BYTES, PNG_SIGNATURE, Scratch,
    Verdict,
};
use crate::finding::{ByteOffset, ByteRange, Format, MediumError, Spans, total_len};

/// Largest chunk the format allows. Source: ISO 15948 §5.3.
const MAX_CHUNK_BYTES: u32 = 0x7FFF_FFFF;

/// Largest width or height taken seriously. Panoramas of gigapixels stay under
/// 200,000 pixels on a side.
const MAX_DIMENSION: u32 = 1_000_000;

/// Most `IDAT` output inflated, more than any photograph decompresses to. It
/// bounds the time a crafted stream can take.
const MAX_DECOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;

/// Bytes of a chunk taken per step: one refill of the reader.
const PIECE_BYTES: usize = 64 * 1024;

/// Validates the PNG at `start`, reading at most `limit - start` bytes.
///
/// Without an `IHDR` that is whole there is no image.
///
/// # Errors
///
/// Fails when `src` cannot be read. A violation of the format is no error but a
/// [`Verdict`].
pub fn validate<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<Verdict, MediumError> {
    let Scratch {
        stream,
        seg,
        inflate_out,
    } = scratch;
    let mut bytes = Bytes::new(src, start.get(), limit, stream);

    if bytes.array()? != Some(PNG_SIGNATURE) {
        return Ok(Verdict::Nothing);
    }
    let Some(ihdr) = read_ihdr(&mut bytes)? else {
        return Ok(Verdict::Nothing);
    };
    // Twice the size without interlacing covers the filter bytes that Adam7
    // adds.
    let Some(inflate_cap) = ihdr
        .raw_bytes()
        .and_then(|raw| raw.checked_mul(2))
        .map(|cap| cap.min(MAX_DECOMPRESSED_BYTES))
    else {
        return Ok(Verdict::Nothing);
    };

    Ok(
        match walk_chunks(&mut bytes, seg, inflate_out, inflate_cap)? {
            Ok(end) => Verdict::Whole(end - start.get()),
            // It counts bytes and not units of the picture, so nothing is said
            // about how much of that there is.
            Err(open) => Verdict::Broken(Broken {
                header: start,
                break_at: ByteOffset::new(open.end),
                decoded_end: ByteOffset::new(open.start),
                format: Format::Png,
                declared: Some((ihdr.width, ihdr.height)),
                decoded: 0,
                required: 0,
            }),
        },
    )
}

/// Furthest that the next piece of a PNG is looked for from the one before.
///
/// Every step is a chunk to be summed up, and nothing narrows them down.
pub const MAX_GAP_BYTES: u64 = 64 * 1024 * 1024;

/// Largest number of places that the search for one PNG looks at.
///
/// Both ways in steps of [`BLOCK_BYTES`](super::BLOCK_BYTES), [`MAX_GAP_BYTES`] make 32,768 of them
/// for each join. So it finds every image of up to nine pieces, wherever they
/// lie.
pub const MAX_HYPOTHESES: u64 = 262_144;

/// Places looked at between two questions whether the search is to stop.
///
/// Each takes microseconds, and up to a millisecond when there is a chunk to sum
/// up. So a search ends soon after it is told to, and asking costs next to
/// nothing.
const ATTEMPTS_PER_CHECK: u64 = 16;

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
            let rest = rest.min(MAX_IMAGE_BYTES);
            path.push(ByteRange::new(ByteOffset::new(start), rest));
            let mut stream = Assembled::new(self.src, &path);
            let (from, to) = (ByteOffset::new(0), stream.len());
            let broken = match validate(&mut stream, from, to, self.scratch)? {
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
        let Some(chunk) = SplitChunk::read(self.src, open.start, ends, self.scratch)? else {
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
                && !self.spoken_for.contains(next)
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

/// The chunk in which a piece of the file ends.
///
/// What lies between that piece and the next moves the rest of the chunk by as
/// much, wherever in it the piece ends. So one look at its end rules a distance
/// out, and one pass over the rest tells which of its places is the right one.
struct SplitChunk {
    /// Where its data ends when nothing lies between the pieces.
    data_end: u64,
    /// Whether it has no data, as the last chunk of a file.
    is_empty: bool,
    /// Where the piece can end, and the checksum of the chunk up to there.
    ends: Vec<(u64, crc32fast::Hasher)>,
}

impl SplitChunk {
    /// Reads the chunk at `start`, for a piece that ends at one of `ends`, which
    /// are in ascending order. Its length is taken from that piece.
    fn read<R: Read + Seek>(
        src: &mut R,
        start: u64,
        ends: impl Iterator<Item = u64>,
        scratch: &mut Scratch,
    ) -> Result<Option<Self>, MediumError> {
        let Scratch { stream, seg, .. } = scratch;
        let mut bytes = Bytes::new(src, start, u64::MAX, stream);
        let Some(length) = bytes.array()?.map(u32::from_be_bytes) else {
            return Ok(None);
        };
        let data_end = bytes.pos().saturating_add(4 + u64::from(length));
        let mut crc = crc32fast::Hasher::new();
        let mut held = Vec::new();
        for end in ends.take_while(|end| *end <= data_end) {
            if !add_up_to(&mut bytes, end, &mut crc, seg)? {
                return Ok(None);
            }
            held.push((end, crc.clone()));
        }
        Ok(Some(Self {
            data_end,
            is_empty: length == 0,
            ends: held,
        }))
    }

    /// Bytes the rest of it has at most.
    fn rest_bytes(&self) -> u64 {
        let first = self.ends.first().map_or(self.data_end, |(end, _)| *end);
        self.data_end - first
    }

    /// Whether the rest of it can lie `distance` bytes further on: another
    /// chunk follows it there, and all of that one is in `reach`.
    ///
    /// It takes eight bytes to tell, and is so by chance at one distance in a
    /// thousand.
    fn can_go_on<R: Read + Seek>(
        &self,
        src: &mut R,
        distance: i64,
        reach: &Range<u64>,
        scratch: &mut Scratch,
    ) -> Result<bool, MediumError> {
        let Some(data_end) = moved(self.data_end, distance, reach) else {
            return Ok(false);
        };
        let mut bytes = Bytes::new(src, data_end, reach.end, &mut scratch.stream);
        if bytes.array::<4>()?.is_none() {
            return Ok(false);
        }
        let next = read_chunk_header(&mut bytes)?;
        Ok(self.is_empty || next.is_some_and(|next| bytes.skip(u64::from(next.length) + 4)))
    }

    /// Where the piece ends when the rest of it lies `distance` bytes further
    /// on. `None` when the checksum holds for no place.
    fn end_for<R: Read + Seek>(
        &self,
        src: &mut R,
        distance: i64,
        reach: &Range<u64>,
        scratch: &mut Scratch,
    ) -> Result<Option<u64>, MediumError> {
        let Scratch { stream, seg, .. } = scratch;
        // From behind, the rest can begin before the reach for the first ends.
        let out = |(end, _): &(u64, _)| moved(*end, distance, reach).is_none();
        let ends = self.ends.get(self.ends.partition_point(out)..);
        let ends = ends.unwrap_or_default();
        let Some(first) = (ends.first()).and_then(|(end, _)| moved(*end, distance, reach)) else {
            return Ok(None);
        };

        // What the chunk has between each end and the next, and behind the last.
        let mut bytes = Bytes::new(src, first, reach.end, stream);
        let mut parts = Vec::with_capacity(ends.len());
        let nexts = ends.iter().skip(1).map(|(end, _)| *end);
        for next in nexts.chain([self.data_end]) {
            let next = next.saturating_add_signed(distance);
            let mut part = crc32fast::Hasher::new();
            if !add_up_to(&mut bytes, next, &mut part, seg)? {
                return Ok(None);
            }
            parts.push(part);
        }
        let Some(stored) = bytes.array()?.map(u32::from_be_bytes) else {
            return Ok(None);
        };
        let mut rest = crc32fast::Hasher::new();
        for ((end, held), mut part) in ends.iter().zip(parts).rev() {
            part.combine(&rest);
            rest = part;
            let mut whole = held.clone();
            whole.combine(&rest);
            if whole.finalize() == stored {
                return Ok(Some(*end));
            }
        }
        Ok(None)
    }
}

/// `at` moved by `distance`, unless that is before the `reach`.
fn moved(at: u64, distance: i64, reach: &Range<u64>) -> Option<u64> {
    at.checked_add_signed(distance)
        .filter(|at| *at >= reach.start)
}

/// Adds the bytes up to `end` to `crc`. `false` when they are not there.
fn add_up_to<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    end: u64,
    crc: &mut crc32fast::Hasher,
    seg: &mut Vec<u8>,
) -> Result<bool, MediumError> {
    loop {
        let left = usize::try_from(end.saturating_sub(bytes.pos())).unwrap_or(PIECE_BYTES);
        if left == 0 {
            return Ok(true);
        }
        seg.clear();
        if !bytes.read_into(seg, left.min(PIECE_BYTES))? {
            return Ok(false);
        }
        crc.update(seg);
    }
}

/// Walks the chunk sequence after `IHDR` up to a validated `IEND`, and returns
/// where that ends. The error is where in the first chunk that is not whole the
/// image can break off: from its beginning to where the walk stopped.
fn walk_chunks<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    seg: &mut Vec<u8>,
    inflate_out: &mut Vec<u8>,
    inflate_cap: u64,
) -> Result<Result<u64, Range<u64>>, MediumError> {
    let mut inflater = InflateState::new_boxed(DataFormat::Zlib);
    inflate_out.resize(PIECE_BYTES, 0);
    let mut total_out = 0_u64;
    let mut stream_ended = false;
    let mut idat_seen = false;
    let mut idat_closed = false;

    loop {
        let start = bytes.pos();
        let Some(chunk) = read_chunk_header(bytes)? else {
            return Ok(Err(start..bytes.pos()));
        };
        let is_idat = &chunk.kind == b"IDAT";
        // IDAT chunks must be consecutive. Source: ISO 15948 §5.6.
        if is_idat && idat_closed {
            return Ok(Err(start..bytes.pos()));
        }
        if !is_idat && idat_seen {
            idat_closed = true;
        }
        idat_seen |= is_idat;

        let mut crc = crc32fast::Hasher::new();
        crc.update(&chunk.kind);
        let mut remaining = chunk.length as usize;
        while remaining > 0 {
            let take = remaining.min(PIECE_BYTES);
            seg.clear();
            let at = bytes.pos();
            if !bytes.read_into(seg, take)? {
                return Ok(Err(start..bytes.pos()));
            }
            crc.update(seg);
            if is_idat
                && let Err(consumed) = feed_inflater(
                    &mut inflater,
                    seg,
                    inflate_out,
                    &mut total_out,
                    &mut stream_ended,
                    inflate_cap,
                )
            {
                return Ok(Err(start..at + consumed as u64));
            }
            remaining -= take;
        }
        if !check_crc(bytes, crc)? {
            return Ok(Err(start..bytes.pos()));
        }

        if &chunk.kind == b"IEND" {
            if !idat_seen || !stream_ended {
                return Ok(Err(start..bytes.pos()));
            }
            return Ok(Ok(bytes.pos()));
        }
    }
}

/// A chunk's length and type, as read from the stream.
struct ChunkHeader {
    length: u32,
    kind: [u8; 4],
}

/// Reads the header of a chunk. `None` when it is none that the format allows.
fn read_chunk_header<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
) -> Result<Option<ChunkHeader>, MediumError> {
    let (Some(length), Some(kind)) = (bytes.array()?, bytes.array::<4>()?) else {
        return Ok(None);
    };
    let length = u32::from_be_bytes(length);
    let is_legal = length <= MAX_CHUNK_BYTES
        && kind.iter().all(u8::is_ascii_alphabetic)
        && (&kind != b"IEND" || length == 0);
    Ok(is_legal.then_some(ChunkHeader { length, kind }))
}

/// Inflates one piece of `IDAT` data and drops the output. On failure returns
/// the offset within the piece where it stopped.
fn feed_inflater(
    inflater: &mut InflateState,
    mut input: &[u8],
    out: &mut [u8],
    total_out: &mut u64,
    stream_ended: &mut bool,
    cap: u64,
) -> Result<(), usize> {
    let mut consumed_total = 0_usize;
    while !*stream_ended {
        let result = inflate(inflater, input, out, MZFlush::None);
        // One that fails has consumed up to where it noticed.
        consumed_total += result.bytes_consumed;
        input = &input[result.bytes_consumed..];
        *total_out += result.bytes_written as u64;
        if *total_out > cap {
            return Err(consumed_total);
        }
        match result.status {
            Ok(MZStatus::StreamEnd) => *stream_ended = true,
            // With the whole piece taken in there can be more to come out.
            Ok(_) if result.bytes_consumed + result.bytes_written > 0 => {}
            Ok(_) | Err(MZError::Buf) if input.is_empty() => return Ok(()),
            Ok(_) | Err(_) => return Err(consumed_total),
        }
    }
    // Nothing follows the stream inside its chunks.
    if input.is_empty() {
        Ok(())
    } else {
        Err(consumed_total)
    }
}

/// Reads the `IHDR` chunk, which must follow the signature. `None` when it is
/// anything else, declares an image the format does not allow, or does not
/// match its CRC.
fn read_ihdr<R: Read + Seek>(bytes: &mut Bytes<'_, R>) -> Result<Option<Ihdr>, MediumError> {
    match read_chunk_header(bytes)? {
        Some(ChunkHeader { length, kind }) if &kind == b"IHDR" && length == IHDR_BYTES => {}
        _ => return Ok(None),
    }
    let Some(payload) = bytes.array()? else {
        return Ok(None);
    };
    let Some(ihdr) = Ihdr::parse(payload) else {
        return Ok(None);
    };
    let mut crc = crc32fast::Hasher::new();
    crc.update(b"IHDR");
    crc.update(&payload);
    Ok(check_crc(bytes, crc)?.then_some(ihdr))
}

/// Reads the stored chunk CRC and compares it to the computed one.
fn check_crc<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    crc: crc32fast::Hasher,
) -> Result<bool, MediumError> {
    let stored = bytes.array()?.map(u32::from_be_bytes);
    Ok(stored == Some(crc.finalize()))
}

/// Length of the `IHDR` payload. Source: ISO 15948 §11.2.2.
const IHDR_BYTES: u32 = 13;

/// The `IHDR` fields the validator checks. Source: ISO 15948 §11.2.2.
struct Ihdr {
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
}

impl Ihdr {
    fn parse(payload: [u8; IHDR_BYTES as usize]) -> Option<Self> {
        let [
            w0,
            w1,
            w2,
            w3,
            h0,
            h1,
            h2,
            h3,
            bit_depth,
            color_type,
            compression,
            filter,
            interlace,
        ] = payload;
        let width = u32::from_be_bytes([w0, w1, w2, w3]);
        let height = u32::from_be_bytes([h0, h1, h2, h3]);

        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return None;
        }
        // Legal bit-depth/colour-type combinations. Source: ISO 15948 §11.2.2.
        let depth_ok = match color_type {
            0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
            2 | 4 | 6 => matches!(bit_depth, 8 | 16),
            3 => matches!(bit_depth, 1 | 2 | 4 | 8),
            _ => false,
        };
        if !depth_ok || compression != 0 || filter != 0 || interlace > 1 {
            return None;
        }
        Some(Self {
            width,
            height,
            bit_depth,
            color_type,
        })
    }

    /// Samples per pixel for the colour type. Source: ISO 15948 §6.1.
    fn channels(&self) -> u64 {
        match self.color_type {
            2 => 3,
            4 => 2,
            6 => 4,
            _ => 1,
        }
    }

    /// Size of the image decompressed: per row, one filter byte and the bits of
    /// the pixels rounded up to bytes.
    fn raw_bytes(&self) -> Option<u64> {
        let row_bits = u64::from(self.width)
            .checked_mul(self.channels())?
            .checked_mul(u64::from(self.bit_depth))?;
        let row_bytes = row_bits.div_ceil(8).checked_add(1)?;
        u64::from(self.height).checked_mul(row_bytes)
    }
}
