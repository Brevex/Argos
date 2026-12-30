use std::io::{Read, Seek};
use std::iter::successors;
use std::ops::Range;

use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

use super::{
    BrokenImage, ByteReader, ClusterGrid, Cost, ExtentReader, MAX_FRAGMENTS, MAX_IMAGE_BYTES,
    PNG_SIGNATURE, Scratch, Verdict,
};
use crate::finding::{ByteOffset, ByteRange, Format, MediumError, Spans, total_len};

const MAX_CHUNK_BYTES: u32 = 0x7FFF_FFFF;

const MAX_DIMENSION: u32 = 1_000_000;

const MAX_INFLATED_BYTES: u64 = 1024 * 1024 * 1024;

const STEP_BYTES: usize = 64 * 1024;

const IHDR: [u8; 4] = *b"IHDR";
const IDAT: [u8; 4] = *b"IDAT";
const IEND: [u8; 4] = *b"IEND";

pub fn validate<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<Verdict, MediumError> {
    let mut bytes = ByteReader::new(src, start.get(), limit, &mut scratch.read_buffer);
    if bytes.read_array()? != Some(PNG_SIGNATURE) {
        return Ok(Verdict::NotAnImage);
    }
    let Some(ihdr) = read_ihdr(&mut bytes)? else {
        return Ok(Verdict::NotAnImage);
    };
    let mut inflater = Inflater::new(&mut scratch.inflated, ihdr.max_inflated_bytes());
    let broken_chunk = find_broken_chunk(&mut bytes, &mut scratch.payload, &mut inflater)?;
    let end = bytes.position();
    Ok(match broken_chunk {
        None => Verdict::Whole(end - start.get()),
        Some(chunk_start) => Verdict::Broken(BrokenImage {
            start,
            break_at: ByteOffset::new(end),
            decoded_end: ByteOffset::new(chunk_start),
            format: Format::Png,
            declared_size: Some((ihdr.width, ihdr.height)),
            decoded_units: 0,
            required_units: 0,
        }),
    })
}

fn find_broken_chunk<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    payload: &mut Vec<u8>,
    inflater: &mut Inflater<'_>,
) -> Result<Option<u64>, MediumError> {
    let mut last_idat_end = None;
    loop {
        let start = bytes.position();
        let Some(chunk) = read_chunk_header(bytes)? else {
            return Ok(Some(start));
        };
        if chunk.kind == IDAT && last_idat_end.is_some_and(|end| end != start) {
            return Ok(Some(start));
        }
        if !read_chunk_data(bytes, &chunk, payload, inflater)? {
            return Ok(Some(start));
        }
        match chunk.kind {
            IDAT => last_idat_end = Some(bytes.position()),
            IEND => return Ok((!inflater.is_finished).then_some(start)),
            _ => {}
        }
    }
}

fn read_chunk_data<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    chunk: &ChunkHeader,
    payload: &mut Vec<u8>,
    inflater: &mut Inflater<'_>,
) -> Result<bool, MediumError> {
    let mut crc = crc32fast::Hasher::new();
    crc.update(&chunk.kind);
    let mut remaining = chunk.length as usize;
    while remaining > 0 {
        let start = bytes.position();
        let take = remaining.min(STEP_BYTES);
        payload.clear();
        if !bytes.read_into(payload, take)? {
            return Ok(false);
        }
        crc.update(payload);
        if chunk.kind == IDAT
            && let Err(consumed) = inflater.feed(payload)
        {
            bytes.move_to(start + consumed as u64);
            return Ok(false);
        }
        remaining -= take;
    }
    check_crc(bytes, crc)
}

fn check_crc<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    crc: crc32fast::Hasher,
) -> Result<bool, MediumError> {
    let stored = bytes.read_array()?.map(u32::from_be_bytes);
    Ok(stored == Some(crc.finalize()))
}

struct ChunkHeader {
    length: u32,
    kind: [u8; 4],
}

fn read_chunk_header<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
) -> Result<Option<ChunkHeader>, MediumError> {
    let (Some(length), Some(kind)) = (bytes.read_array()?, bytes.read_array::<4>()?) else {
        return Ok(None);
    };
    let length = u32::from_be_bytes(length);
    let is_legal = length <= MAX_CHUNK_BYTES
        && kind.iter().all(u8::is_ascii_alphabetic)
        && (kind != IEND || length == 0);
    Ok(is_legal.then_some(ChunkHeader { length, kind }))
}

struct Inflater<'a> {
    state: Box<InflateState>,
    output: &'a mut Vec<u8>,
    max_output_bytes: u64,
    output_bytes: u64,
    is_finished: bool,
}

impl<'a> Inflater<'a> {
    fn new(output: &'a mut Vec<u8>, max_output_bytes: u64) -> Self {
        output.resize(STEP_BYTES, 0);
        Self {
            state: InflateState::new_boxed(DataFormat::Zlib),
            output,
            max_output_bytes,
            output_bytes: 0,
            is_finished: false,
        }
    }

    fn feed(&mut self, data: &[u8]) -> Result<(), usize> {
        let mut consumed = 0;
        while !self.is_finished {
            let input = &data[consumed..];
            let step = inflate(&mut self.state, input, self.output, MZFlush::None);
            consumed += step.bytes_consumed;
            self.output_bytes += step.bytes_written as u64;
            if self.output_bytes > self.max_output_bytes {
                return Err(consumed);
            }
            match step.status {
                Ok(MZStatus::StreamEnd) => self.is_finished = true,
                Ok(_) if step.bytes_consumed + step.bytes_written > 0 => {}
                Ok(_) | Err(MZError::Buf) if consumed == data.len() => return Ok(()),
                Ok(_) | Err(_) => return Err(consumed),
            }
        }
        if consumed == data.len() {
            Ok(())
        } else {
            Err(consumed)
        }
    }
}

fn read_ihdr<R: Read + Seek>(bytes: &mut ByteReader<'_, R>) -> Result<Option<Ihdr>, MediumError> {
    let Some(ChunkHeader {
        kind: IHDR,
        length: IHDR_BYTES,
    }) = read_chunk_header(bytes)?
    else {
        return Ok(None);
    };
    let Some(payload) = bytes.read_array()? else {
        return Ok(None);
    };
    let Some(ihdr) = Ihdr::parse(payload) else {
        return Ok(None);
    };
    let mut crc = crc32fast::Hasher::new();
    crc.update(&IHDR);
    crc.update(&payload);
    Ok(check_crc(bytes, crc)?.then_some(ihdr))
}

const IHDR_BYTES: u32 = 13;

const GRAYSCALE: u8 = 0;
const RGB: u8 = 2;
const PALETTE: u8 = 3;
const GRAYSCALE_ALPHA: u8 = 4;
const RGBA: u8 = 6;

struct Ihdr {
    width: u32,
    height: u32,
    bits_per_pixel: u64,
}

impl Ihdr {
    fn parse(payload: [u8; IHDR_BYTES as usize]) -> Option<Self> {
        let [w0, w1, w2, w3, h0, h1, h2, h3, rest @ ..] = payload;
        let [bit_depth, color_type, compression, filter, interlace] = rest;
        let width = u32::from_be_bytes([w0, w1, w2, w3]);
        let height = u32::from_be_bytes([h0, h1, h2, h3]);
        let (samples_per_pixel, bit_depths): (u64, &[u8]) = match color_type {
            GRAYSCALE => (1, &[1, 2, 4, 8, 16]),
            PALETTE => (1, &[1, 2, 4, 8]),
            GRAYSCALE_ALPHA => (2, &[8, 16]),
            RGB => (3, &[8, 16]),
            RGBA => (4, &[8, 16]),
            _ => return None,
        };
        let is_legal = (1..=MAX_DIMENSION).contains(&width)
            && (1..=MAX_DIMENSION).contains(&height)
            && bit_depths.contains(&bit_depth)
            && (compression, filter) == (0, 0)
            && interlace <= 1;
        is_legal.then_some(Self {
            width,
            height,
            bits_per_pixel: samples_per_pixel * u64::from(bit_depth),
        })
    }

    fn max_inflated_bytes(&self) -> u64 {
        let row_bytes = 1 + (u64::from(self.width) * self.bits_per_pixel).div_ceil(8);
        (2 * u64::from(self.height) * row_bytes).min(MAX_INFLATED_BYTES)
    }
}

pub const MAX_GAP_BYTES: u64 = 64 * 1024 * 1024;

pub const MAX_HYPOTHESES: u64 = 262_144;

const HYPOTHESES_PER_STOP_CHECK: u64 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchLimits {
    pub max_fragments: usize,
    pub max_hypotheses: u64,
    pub grid: ClusterGrid,
    pub search_start: u64,
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            max_fragments: MAX_FRAGMENTS,
            max_hypotheses: MAX_HYPOTHESES,
            grid: ClusterGrid::default(),
            search_start: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reassembly {
    pub extents: Vec<ByteRange>,
    pub length: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attempt {
    pub reassembly: Option<Reassembly>,
    pub cost: Cost,
}

#[derive(Debug)]
pub struct PieceSearch<'a, R, F> {
    pub src: &'a mut R,
    pub medium_len: u64,
    pub taken: &'a Spans,
    pub limits: SearchLimits,
    pub must_stop: F,
    pub scratch: &'a mut Scratch,
}

impl<R: Read + Seek, F: Fn() -> bool> PieceSearch<'_, R, F> {
    pub fn run(mut self, broken: BrokenImage) -> Result<Attempt, MediumError> {
        let mut cost = Cost::default();
        let reassembly = self.find_pieces(broken.start.get(), &mut cost)?;
        Ok(Attempt { reassembly, cost })
    }

    fn find_pieces(
        &mut self,
        mut start: u64,
        cost: &mut Cost,
    ) -> Result<Option<Reassembly>, MediumError> {
        let mut path: Vec<ByteRange> = Vec::new();
        while path.len() < self.limits.max_fragments {
            let rest = self.medium_len.saturating_sub(start).min(MAX_IMAGE_BYTES);
            let before = total_len(&path);
            path.push(ByteRange::new(ByteOffset::new(start), rest));
            let mut stream = ExtentReader::new(self.src, &path);
            let end = stream.len();
            let broken = match validate(&mut stream, ByteOffset::new(0), end, self.scratch)? {
                Verdict::Whole(length) => {
                    let extents = truncate_extents(&path, length);
                    let is_file = extents.len() == path.len() && are_disjoint(&extents);
                    return Ok(is_file.then_some(Reassembly { extents, length }));
                }
                Verdict::Broken(broken) => broken,
                Verdict::NotAnImage => break,
            };
            cost.add_path_decode(broken.break_at.get());

            let Some(piece_len) = broken.decoded_end.get().checked_sub(before) else {
                break;
            };
            let chunk = start + piece_len..start + (broken.break_at.get() - before);
            let Some((end, next)) = self.next_piece(start, chunk, cost)? else {
                break;
            };
            path.pop();
            path.push(ByteRange::from(start..end));
            start = next;
        }
        Ok(None)
    }

    fn next_piece(
        &mut self,
        start: u64,
        chunk: Range<u64>,
        cost: &mut Cost,
    ) -> Result<Option<(u64, u64)>, MediumError> {
        let cluster = self.limits.grid.cluster_bytes();
        let first_end = chunk.start.max(start.saturating_add(1));
        let ends = successors(Some(self.limits.grid.ceil(first_end)), |end| {
            end.checked_add(cluster)
        })
        .take_while(|end| *end <= chunk.end);
        let Some(chunk) = SplitChunk::read(self.src, chunk.start, ends, self.scratch)? else {
            return Ok(None);
        };
        let gaps = (1..=MAX_GAP_BYTES / cluster).map(|count| (count * cluster).cast_signed());
        let area = self.limits.search_start..self.medium_len;
        for distance in gaps.clone().chain(gaps.map(|gap| -gap)) {
            if self.is_over(cost) {
                break;
            }
            cost.hypotheses += 1;
            if !chunk.may_continue_at(self.src, distance, &area, self.scratch)? {
                continue;
            }
            cost.add_probe_bytes(chunk.max_rest_bytes());
            let end = chunk.find_split(self.src, distance, &area, self.scratch)?;
            if let Some(end) = end
                && let Some(next) = end.checked_add_signed(distance)
                && !self.taken.contains(next)
            {
                return Ok(Some((end, next)));
            }
        }
        Ok(None)
    }

    fn is_over(&self, cost: &Cost) -> bool {
        cost.hypotheses >= self.limits.max_hypotheses
            || cost.hypotheses.is_multiple_of(HYPOTHESES_PER_STOP_CHECK) && (self.must_stop)()
    }
}

struct SplitChunk {
    data_end: u64,
    is_empty: bool,
    possible_ends: Vec<PossibleEnd>,
}

struct PossibleEnd {
    at: u64,
    crc: crc32fast::Hasher,
}

impl SplitChunk {
    fn read<R: Read + Seek>(
        src: &mut R,
        start: u64,
        ends: impl Iterator<Item = u64>,
        scratch: &mut Scratch,
    ) -> Result<Option<Self>, MediumError> {
        let mut bytes = ByteReader::new(src, start, u64::MAX, &mut scratch.read_buffer);
        let Some(length) = bytes.read_array()?.map(u32::from_be_bytes) else {
            return Ok(None);
        };
        let data_end = bytes.position().saturating_add(4 + u64::from(length));
        let mut crc = crc32fast::Hasher::new();
        let mut possible_ends = Vec::new();
        for at in ends.take_while(|end| *end <= data_end) {
            if !checksum_up_to(&mut bytes, at, &mut crc, &mut scratch.payload)? {
                return Ok(None);
            }
            let crc = crc.clone();
            possible_ends.push(PossibleEnd { at, crc });
        }
        Ok(Some(Self {
            data_end,
            is_empty: length == 0,
            possible_ends,
        }))
    }

    fn max_rest_bytes(&self) -> u64 {
        let first_end = self.possible_ends.first();
        self.data_end - first_end.map_or(self.data_end, |end| end.at)
    }

    fn may_continue_at<R: Read + Seek>(
        &self,
        src: &mut R,
        distance: i64,
        area: &Range<u64>,
        scratch: &mut Scratch,
    ) -> Result<bool, MediumError> {
        let Some(data_end) = shift_within(self.data_end, distance, area) else {
            return Ok(false);
        };
        let mut bytes = ByteReader::new(src, data_end, area.end, &mut scratch.read_buffer);
        if bytes.read_array::<4>()?.is_none() {
            return Ok(false);
        }
        let next = read_chunk_header(&mut bytes)?;
        Ok(self.is_empty || next.is_some_and(|next| bytes.skip(u64::from(next.length) + 4)))
    }

    fn find_split<R: Read + Seek>(
        &self,
        src: &mut R,
        distance: i64,
        area: &Range<u64>,
        scratch: &mut Scratch,
    ) -> Result<Option<u64>, MediumError> {
        let rest_start = |end: &PossibleEnd| shift_within(end.at, distance, area);
        let before = |end: &PossibleEnd| rest_start(end).is_none();
        let ends = &self.possible_ends[self.possible_ends.partition_point(before)..];
        let Some(start) = ends.first().and_then(rest_start) else {
            return Ok(None);
        };

        let mut bytes = ByteReader::new(src, start, area.end, &mut scratch.read_buffer);
        let mut parts = Vec::with_capacity(ends.len());
        let nexts = ends.iter().skip(1).map(|end| end.at);
        for next in nexts.chain([self.data_end]) {
            let next = next.saturating_add_signed(distance);
            let mut part = crc32fast::Hasher::new();
            if !checksum_up_to(&mut bytes, next, &mut part, &mut scratch.payload)? {
                return Ok(None);
            }
            parts.push(part);
        }
        let Some(stored) = bytes.read_array()?.map(u32::from_be_bytes) else {
            return Ok(None);
        };
        let mut rest = crc32fast::Hasher::new();
        for (end, mut part) in ends.iter().zip(parts).rev() {
            part.combine(&rest);
            rest = part;
            let mut whole = end.crc.clone();
            whole.combine(&rest);
            if whole.finalize() == stored {
                return Ok(Some(end.at));
            }
        }
        Ok(None)
    }
}

fn shift_within(at: u64, distance: i64, area: &Range<u64>) -> Option<u64> {
    at.checked_add_signed(distance)
        .filter(|at| *at >= area.start)
}

fn checksum_up_to<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    end: u64,
    crc: &mut crc32fast::Hasher,
    payload: &mut Vec<u8>,
) -> Result<bool, MediumError> {
    loop {
        let left = usize::try_from(end.saturating_sub(bytes.position())).unwrap_or(STEP_BYTES);
        if left == 0 {
            return Ok(true);
        }
        payload.clear();
        if !bytes.read_into(payload, left.min(STEP_BYTES))? {
            return Ok(false);
        }
        crc.update(payload);
    }
}

fn are_disjoint(extents: &[ByteRange]) -> bool {
    extents.iter().enumerate().all(|(index, first)| {
        extents[index + 1..]
            .iter()
            .all(|second| !first.overlaps(*second))
    })
}

fn truncate_extents(extents: &[ByteRange], length: u64) -> Vec<ByteRange> {
    let mut remaining = length;
    let kept = extents.iter().map_while(|extent| {
        let len = extent.len.min(remaining);
        remaining -= len;
        (len > 0).then_some(ByteRange::new(extent.start, len))
    });
    kept.collect()
}
