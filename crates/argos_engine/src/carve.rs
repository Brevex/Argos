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
pub mod entropy;
mod evidence;
pub mod graft;
pub mod join;
pub mod jpeg;
pub mod png;
pub mod raster;
pub mod rebuild;
pub mod runs;

pub const MAX_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

const JPEG_SIGNATURE: [u8; 3] = [0xFF, 0xD8, 0xFF];

pub(crate) const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

pub const MAX_SIGNATURE_BYTES: usize = PNG_SIGNATURE.len();

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Candidate {
    pub offset: ByteOffset,
    pub format: Format,
}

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
    #[must_use]
    pub fn new() -> Self {
        Self {
            jpeg_header: Finder::new(&JPEG_SIGNATURE),
            png_header: Finder::new(&PNG_SIGNATURE),
        }
    }

    pub fn find_signatures(
        &self,
        window: &[u8],
        start: ByteOffset,
        cap: usize,
        out: &mut Vec<Candidate>,
    ) -> bool {
        const LAST_BYTE: usize = JPEG_SIGNATURE.len() - 1;

        let known = out.len();
        let candidate = |at: usize, format| Candidate {
            offset: ByteOffset::new(start.get().saturating_add(at as u64)),
            format,
        };
        let jpeg_hits = self
            .jpeg_header
            .find_iter(window)
            .flat_map(|hit| [hit, hit + LAST_BYTE])
            .filter(|&at| starts_with_jpeg(&window[at..]))
            .map(|at| candidate(at, Format::Jpeg));
        out.extend(jpeg_hits);
        let png_hits = self
            .png_header
            .find_iter(window)
            .map(|at| candidate(at, Format::Png));
        out.extend(png_hits);
        out[known..].sort_unstable();
        let had_room = out.len() <= cap;
        out.truncate(cap);
        had_room
    }
}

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

fn starts_with_jpeg(bytes: &[u8]) -> bool {
    let is_marker = |code: &u8| *code == 0xFF || jpeg::has_segment(*code);
    bytes.starts_with(&JPEG_SIGNATURE) && bytes.get(JPEG_SIGNATURE.len()).is_none_or(is_marker)
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Whole(u64),
    Broken(BrokenImage),
    NotAnImage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokenImage {
    #[serde(rename = "offset")]
    pub start: ByteOffset,
    pub break_at: ByteOffset,
    pub decoded_end: ByteOffset,
    pub format: Format,
    #[serde(flatten, with = "declared")]
    pub declared_size: Option<(u32, u32)>,
    #[serde(rename = "decoded")]
    pub decoded_mcus: u32,
    #[serde(rename = "required")]
    pub required_mcus: u32,
}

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
    #[must_use]
    pub fn meets_min_long_side(&self, floor: u32) -> bool {
        meets_min_long_side(self.declared_size, floor)
    }

    #[must_use]
    pub fn decoded_fraction(&self) -> f64 {
        if self.required_mcus == 0 {
            return 0.0;
        }
        f64::from(self.decoded_mcus) / f64::from(self.required_mcus)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    pub hypotheses: u64,
    pub probe_bytes: u64,
    pub path_decodes: u64,
    pub path_bytes: u64,
    pub exact_decodes: u64,
    pub exact_bytes: u64,
}

impl Cost {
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

#[derive(Debug, Default)]
pub struct Scratch {
    read_buffer: Vec<u8>,
    payload: Vec<u8>,
    inflated: Vec<u8>,
}

impl Scratch {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

const REFILL_BYTES: usize = 64 * 1024;

const FIRST_REFILL_BYTES: usize = 1024;

const SECTOR_BYTES: usize = 512;

struct ByteReader<'a, R> {
    src: &'a mut R,
    buffer_start: u64,
    buffer_len: usize,
    next_index: usize,
    end: u64,
    buffer: &'a mut Vec<u8>,
    refill_bytes: usize,
    sector_start: u64,
    first_blank_sector: u64,
}

impl<'a, R: Read + Seek> ByteReader<'a, R> {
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
            sector_start: 0,
            first_blank_sector: u64::MAX,
        }
    }

    fn set_sector_start(&mut self, at: u64) {
        self.sector_start = at;
    }

    fn position(&self) -> u64 {
        self.buffer_start + self.next_index as u64
    }

    #[inline]
    fn next(&mut self) -> Result<Option<u8>, MediumError> {
        if self.next_index == self.buffer_len && !self.refill()? {
            return Ok(None);
        }
        let byte = self.buffer[self.next_index];
        self.next_index += 1;
        Ok(Some(byte))
    }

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

    #[inline]
    fn rewind(&mut self, n: usize) {
        self.next_index = self.next_index.saturating_sub(n);
    }

    fn move_to(&mut self, at: u64) {
        (self.buffer_start, self.buffer_len, self.next_index) = (at, 0, 0);
    }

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

    fn skip(&mut self, n: u64) -> bool {
        let target = self.position().saturating_add(n);
        match usize::try_from(n) {
            Ok(n) if n <= self.buffer_len - self.next_index => self.next_index += n,
            _ => self.move_to(target.min(self.end)),
        }
        target <= self.end
    }

    fn refill(&mut self) -> Result<bool, MediumError> {
        let pos = self.position();
        if pos >= self.end {
            return Ok(false);
        }
        let left = usize::try_from(self.end - pos).unwrap_or(usize::MAX);
        let want = left.min(self.refill_bytes - self.offset_in_sector(pos));
        self.refill_bytes = self.refill_bytes.saturating_mul(2).min(REFILL_BYTES);
        let last_two = self.buffer[..self.buffer_len].last_chunk().copied();
        self.buffer.resize(want, 0);
        let filled = read_up_to(self.src, pos, self.buffer)?;
        self.buffer.truncate(filled);
        self.buffer_start = pos;
        self.buffer_len = filled;
        self.next_index = 0;
        if self.first_blank_sector == u64::MAX {
            self.find_blank_sector(last_two);
        }
        Ok(filled > 0)
    }

    fn restart_blank_search(&mut self) {
        self.first_blank_sector = u64::MAX;
        self.find_blank_sector(None);
    }

    fn offset_in_sector(&self, pos: u64) -> usize {
        let distance = pos.wrapping_sub(self.sector_start);
        usize::try_from(distance % SECTOR_BYTES as u64).unwrap_or(0)
    }

    fn find_blank_sector(&mut self, last_two: Option<[u8; 2]>) {
        let pos = self.position();
        let unread = &self.buffer[self.next_index..self.buffer_len];
        let begun = (SECTOR_BYTES - self.offset_in_sector(pos)) % SECTOR_BYTES;
        let Some((begun, sectors)) = unread.split_at_checked(begun) else {
            return;
        };
        let mut last_two = begun.last_chunk().copied().or(last_two);
        let mut at = pos + begun.len() as u64;
        for sector in sectors.as_chunks::<SECTOR_BYTES>().0 {
            let continues_a_run = last_two == Some([sector[0]; 2]);
            if !continues_a_run && is_blank(sector) {
                self.first_blank_sector = at;
                return;
            }
            last_two = sector.last_chunk().copied();
            at += SECTOR_BYTES as u64;
        }
    }
}

pub const BLOCK_BYTES: usize = 4096;

const MIN_JPEG_ENTROPY_BITS: f32 = 6.0;

const MIN_ESCAPED_FF_PER_BLOCK: u32 = 1;

const MIN_LEGAL_FF_PERCENT: u32 = 80;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockMap {
    pub blank: Vec<ByteRange>,
    pub jpeg: Vec<ByteRange>,
    pub unlisted_jpeg_bytes: u64,
    maybe_jpeg: Vec<ByteRange>,
}

impl BlockMap {
    const MAX_RUNS: usize = 1 << 19;

    const MAX_SMOOTH_BYTES: u64 = 64 * BLOCK_BYTES as u64;

    pub fn add_window(&mut self, window: &[u8], start: ByteOffset) {
        let start = start.get();
        let first = usize::try_from(start.wrapping_neg() % BLOCK_BYTES as u64).unwrap_or(0);
        let blocks = window.get(first..).unwrap_or_default().as_chunks().0;
        let offsets = (start.saturating_add(first as u64)..).step_by(BLOCK_BYTES);
        for (at, block) in offsets.zip(blocks) {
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

    pub fn merge(&mut self, other: Self) {
        self.blank.extend(other.blank);
        self.jpeg.extend(other.jpeg);
        self.maybe_jpeg.extend(other.maybe_jpeg);
        self.unlisted_jpeg_bytes += other.unlisted_jpeg_bytes;
    }

    pub fn normalize(&mut self) {
        for runs in [&mut self.blank, &mut self.jpeg, &mut self.maybe_jpeg] {
            sort_and_coalesce(runs);
        }
        let mut beside = Vec::new();
        for run in mem::take(&mut self.maybe_jpeg) {
            let end = run.end_saturating();
            let next = self.jpeg.partition_point(|jpeg| jpeg.start < run.start);
            let (before, after) = self.jpeg.split_at(next);
            let len = run.len.min(Self::MAX_SMOOTH_BYTES);
            if before
                .last()
                .is_some_and(|jpeg| jpeg.end_saturating() == run.start)
            {
                beside.push(ByteRange::new(run.start, len));
            }
            if after.first().is_some_and(|jpeg| jpeg.start == end) {
                beside.push(ByteRange::new(ByteOffset::new(end.get() - len), len));
            }
        }
        self.jpeg.extend(beside);
        sort_and_coalesce(&mut self.jpeg);
    }
}

pub(super) fn is_blank<const BYTES: usize>(block: &[u8; BYTES]) -> bool {
    block[1..] == block[..BYTES - 1]
}

pub(super) fn is_jpeg_data(block: &[u8; BLOCK_BYTES]) -> bool {
    count_escaped_ff(block) >= MIN_ESCAPED_FF_PER_BLOCK
        && jpeg_data_in(block).is_some_and(|data| shannon_entropy(data) >= MIN_JPEG_ENTROPY_BITS)
}

fn could_be_jpeg_data(block: &[u8; BLOCK_BYTES]) -> bool {
    memchr::memchr(0xFF, block).is_none() && shannon_entropy(block) >= MIN_JPEG_ENTROPY_BITS
}

fn count_escaped_ff(block: &[u8; BLOCK_BYTES]) -> u32 {
    const GROUP_BYTES: usize = 128;

    block
        .chunks(GROUP_BYTES)
        .zip(block[1..].chunks(GROUP_BYTES))
        .map(|(group, after)| {
            let escaped = group.iter().zip(after).fold(0_u8, |count, (&byte, &next)| {
                count + u8::from(byte == 0xFF && next == 0)
            });
            u32::from(escaped)
        })
        .sum()
}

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

fn jpeg_data_in(block: &[u8; BLOCK_BYTES]) -> Option<&[u8]> {
    let (mut legal, mut total) = (0_u32, 0_u32);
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
            0xFF => {
                from -= 1;
                continue;
            }
            jpeg::EOI if legal > 0 && legal == total => return Some(&block[..from - 2]),
            _ => false,
        };
        legal += u32::from(is_legal);
        total += 1;
    }
    (legal * 100 >= total * MIN_LEGAL_FF_PERCENT).then_some(block)
}

pub const MAX_FRAGMENTS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClusterGrid {
    cluster_bytes: NonZero<u64>,
    origin: u64,
}

impl Default for ClusterGrid {
    fn default() -> Self {
        Self::of_blocks(0)
    }
}

impl ClusterGrid {
    #[must_use]
    pub const fn new(cluster_bytes: NonZero<u64>, any_cluster: u64) -> Self {
        let origin = any_cluster % cluster_bytes.get();
        Self {
            cluster_bytes,
            origin,
        }
    }

    #[must_use]
    pub const fn of_blocks(any_block: u64) -> Self {
        const CLUSTER_BYTES: NonZero<u64> =
            NonZero::new(BLOCK_BYTES as u64).expect("a block has bytes");
        Self::new(CLUSTER_BYTES, any_block)
    }

    #[must_use]
    pub const fn cluster_bytes(self) -> u64 {
        self.cluster_bytes.get()
    }

    #[must_use]
    pub fn floor(self, at: u64) -> u64 {
        at.checked_sub(self.origin)
            .map_or(at, |into| at - into % self.cluster_bytes)
    }

    #[must_use]
    pub fn ceil(self, at: u64) -> u64 {
        if self.contains(at) { at } else { self.next(at) }
    }

    fn next(self, at: u64) -> u64 {
        self.floor(at).saturating_add(self.cluster_bytes())
    }

    #[must_use]
    pub fn contains(self, at: u64) -> bool {
        self.floor(at) == at
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterGrids {
    own: ClusterGrid,
    others: Box<[ClusterGrid]>,
}

impl ClusterGrids {
    #[must_use]
    pub fn new(own: ClusterGrid, others: impl IntoIterator<Item = ClusterGrid>) -> Self {
        let others = others
            .into_iter()
            .chain([ClusterGrid::default()])
            .filter(|grid| *grid != own)
            .collect();
        Self { own, others }
    }

    #[must_use]
    pub const fn own(&self) -> ClusterGrid {
        self.own
    }

    #[must_use]
    pub fn floor(&self, at: u64) -> u64 {
        self.others
            .iter()
            .map(|grid| grid.floor(at))
            .fold(self.own.floor(at), u64::max)
    }

    #[must_use]
    pub fn next(&self, at: u64) -> u64 {
        self.others
            .iter()
            .map(|grid| grid.next(at))
            .fold(self.own.next(at), u64::min)
    }
}

impl From<ClusterGrid> for ClusterGrids {
    fn from(own: ClusterGrid) -> Self {
        Self::new(own, [])
    }
}

#[derive(Debug)]
pub struct ExtentReader<'a, R> {
    src: &'a mut R,
    extents: &'a [ByteRange],
    extent_index: usize,
    offset_in_extent: u64,
    is_positioned: bool,
}

impl<'a, R: Read + Seek> ExtentReader<'a, R> {
    pub fn new(src: &'a mut R, extents: &'a [ByteRange]) -> Self {
        Self {
            src,
            extents,
            extent_index: 0,
            offset_in_extent: 0,
            is_positioned: false,
        }
    }

    #[must_use]
    pub fn len(&self) -> u64 {
        total_len(self.extents)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn move_to(&mut self, extent_index: usize, offset_in_extent: u64) {
        self.extent_index = extent_index;
        self.offset_in_extent = offset_in_extent;
        self.is_positioned = false;
    }

    fn position(&self) -> u64 {
        total_len(&self.extents[..self.extent_index]).saturating_add(self.offset_in_extent)
    }
}

impl<R: Read + Seek> Read for ExtentReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let extent = loop {
            match self.extents.get(self.extent_index) {
                None => return Ok(0),
                Some(extent) if self.offset_in_extent < extent.len => break extent,
                Some(_) => self.move_to(self.extent_index + 1, 0),
            }
        };
        if !self.is_positioned {
            let at = extent
                .start
                .checked_add(self.offset_in_extent)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "extent position overflows the medium's address space",
                    )
                })?;
            self.src.seek(SeekFrom::Start(at.get()))?;
            self.is_positioned = true;
        }
        let unread = usize::try_from(extent.len - self.offset_in_extent).unwrap_or(usize::MAX);
        let wanted = unread.min(buf.len());
        if wanted == 0 {
            return Ok(0);
        }
        let read = self.src.read(&mut buf[..wanted])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the medium ends inside an extent this file claims",
            ));
        }
        self.offset_in_extent += read as u64;
        Ok(read)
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

        let mut offset = target;
        for (index, extent) in self.extents.iter().enumerate() {
            if offset < extent.len {
                self.move_to(index, offset);
                return Ok(target);
            }
            offset -= extent.len;
        }
        self.move_to(self.extents.len(), 0);
        Ok(target)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.position())
    }
}

fn read_extents<R: Read + Seek>(src: &mut R, extents: &[ByteRange]) -> Option<Vec<u8>> {
    let mut stream = ExtentReader::new(src, extents);
    let mut bytes = Vec::with_capacity(usize::try_from(stream.len()).ok()?);
    stream.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn bytes_to_next_sector(offset: u64) -> u64 {
    offset.wrapping_neg() % SECTOR_BYTES as u64
}

fn median(values: &mut [f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let middle = values.len() / 2;
    *values.select_nth_unstable_by(middle, f32::total_cmp).1
}

#[expect(
    clippy::cast_precision_loss,
    reason = "every count here is below 2^24, up to which f32 is exact"
)]
fn to_f32(count: usize) -> f32 {
    count as f32
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "no caller passes a negative number, and the cast saturates"
)]
fn floor_to_usize(number: f32) -> usize {
    number as usize
}

fn to_usize(count: u32) -> usize {
    usize::try_from(count).unwrap_or(usize::MAX)
}
