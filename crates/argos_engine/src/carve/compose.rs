//! Makes a file of the parts of a photograph, with grey where some of it is gone.
//!
//! The data of a JPEG says of each block by how much it is brighter than the one
//! before. So a part from the middle can stand behind any other, once what comes in
//! front of it leads up to where it begins. [`compose`] writes that: every bit of
//! the data as the medium has it, and plain grey for what is gone.
//!
//! Such a part begins at any bit of a byte. `Entered` is data of which it is known where
//! its first whole unit does.
//!
//! Where in the data of a medium the pieces of photographs begin and end.
//!
//! Pieces of several photographs can lie right behind each other, and the data goes on
//! from one to the next without a fault. What tells them apart is the picture. Each row of
//! that goes on from the one above it, which says how many units a row has ([`detect_mcus_per_row`])
//! and which units show it ([`find_picture`]). At the ends of the clusters the pixels say
//! whether it goes on there ([`PieceBoundary`]).
//!
//! What some data ends with is known sooner than what it begins with. So the last piece of
//! it is taken first, and then the one in front of that ([`pieces_backwards`]).

use std::io::Cursor;
use std::iter;
use std::ops::{ControlFlow, Range};

use super::entropy::{
    self, DcRanges, DcValues, DecoderPosition, JpegHeader, Level, MID_LEVEL, RowLevel, ScanSource,
    ScanStop,
};
use super::evidence::{McuSample, mean_level};
use super::join::{self, MAX_MCUS, MIN_SURE_ROW_EVIDENCE, Photograph};
use super::raster::Raster;
use super::{
    ClusterGrids, Cost, SECTOR_BYTES, Scratch, Verdict, jpeg, median, raster, to_f32, to_usize,
};
use crate::finding::{ByteOffset, ByteRange, Format, ResumePoint};

/// A photograph with grey where some of it is gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Composed {
    /// The file.
    pub bytes: Vec<u8>,
    /// The rows of pixels of which some or all is gone: the first of them, and the
    /// one behind the last.
    pub missing_rows: Vec<[u32; 2]>,
    /// Bytes of the first part that are in it.
    pub(super) first_part_len: u64,
    /// Units of the picture that are gone.
    pub(super) missing_mcus: Vec<Range<usize>>,
}

impl Composed {
    /// Whether the file is one image to who reads it from its first byte on, and one that
    /// can be looked at. A decoder of pictures asks more of a header than its data does.
    pub(super) fn is_image(&self, scratch: &mut Scratch, cost: &mut Cost) -> bool {
        let length = self.bytes.len() as u64;
        cost.add_exact_decode(length);
        let (src, start) = (&mut Cursor::new(&self.bytes), ByteOffset::new(0));
        let verdict = jpeg::validate(src, start, length, scratch);
        matches!(verdict, Ok(Verdict::Whole(whole)) if whole == length)
            && raster::dimensions(Format::Jpeg, &self.bytes).is_some()
    }
}

/// Makes the file of a photograph that goes on with `rests` behind what is gone.
///
/// Its `extents` hold `data`. The header is the first of that, unless one was `lent` to
/// it: then all of it are rests.
///
/// The header and the data are what the medium has, bit by bit. What is gone has
/// the shortest code there is for grey, in the coding of the photograph.
///
/// `None` when the parts do not decode as units of one image, or when its coding
/// cannot say grey.
#[must_use]
pub fn compose(
    donated_header: Option<&[u8]>,
    data: &[u8],
    extents: &[ByteRange],
    resume_points: &[ResumePoint],
    scratch: &mut Scratch,
) -> Option<Composed> {
    let own = donated_header.unwrap_or(data);
    let (src, end) = (&mut Cursor::new(own), own.len() as u64);
    let (header, first) = JpegHeader::read(src, ByteOffset::new(0), end, scratch).ok()??;
    let interval = u32::from(header.restart_interval());
    if to_usize(header.mcu_count()) > MAX_MCUS {
        return None;
    }
    let mut file = BitWriter::after_header(own.get(..usize::try_from(first.byte_offset()).ok()?)?);
    let mut missing: Vec<Range<u32>> = Vec::new();
    let mut last = first;
    let mut beginning = 0;
    for part in usize::from(donated_header.is_some())..=resume_points.len() {
        let rest = part.checked_sub(1).map(|rest| resume_points[rest]);
        let extent = rest.map_or(Some(0), |rest| usize::try_from(rest.extent).ok())?;
        let next = match resume_points.get(part) {
            Some(next) => usize::try_from(next.extent).ok()?,
            None => extents.len(),
        };
        let length = |extents: &[ByteRange]| -> Option<usize> {
            usize::try_from(extents.iter().map(|extent| extent.len).sum::<u64>()).ok()
        };
        let start = length(extents.get(..extent)?)?;
        let part = data.get(start..start.checked_add(length(extents.get(extent..next)?)?)?)?;
        let from = match rest {
            None => first,
            Some(rest) => {
                // Only what stands behind a lent header can begin with the first unit.
                let is_behind = last.mcu_index() < rest.mcu_index
                    || donated_header.is_some() && rest.mcu_index == 0;
                let is_behind = is_behind && rest.mcu_index < header.mcu_count();
                // Behind a marker the data begins anew, and nowhere else can it be
                // entered in an image that has them.
                let is_whole =
                    rest.skipped_bits == 0 && rest.mcu_index.is_multiple_of(interval.max(1));
                if !is_behind || interval > 0 && !is_whole {
                    return None;
                }
                if last.mcu_index() < rest.mcu_index {
                    missing.push(last.mcu_index()..rest.mcu_index);
                }
                file.push_grey(&header, &last, rest.mcu_index, rest.dc_values)?;
                let ResumePoint {
                    skipped_bits: skipped,
                    mcu_index: unit,
                    dc_values,
                    ..
                } = rest;
                DecoderPosition::at_bit(part, skipped, unit, dc_values, &header)?
            }
        };
        let medium_at = extents.get(extent)?.start.get();
        last = DecodedMcus::decode(part, &header, from, medium_at, scratch)?.end_position();
        file.copy_between(part, &from, &last);
        if rest.is_none() {
            beginning = last.byte_offset();
        }
    }
    if last.mcu_index() < header.mcu_count() {
        missing.push(last.mcu_index()..header.mcu_count());
        file.push_grey(&header, &last, header.mcu_count(), DcValues::default())?;
    }
    let (across, (_, rows)) = (header.mcus_per_row(), header.mcu_size());
    let (_, height) = header.dimensions();
    let rows_of = |units: &Range<u32>| {
        let first = units.start / across * rows;
        let behind = units.end.div_ceil(across).saturating_mul(rows);
        [first, behind.min(height)]
    };
    Some(Composed {
        bytes: file.finish(),
        missing_rows: missing.iter().map(rows_of).collect(),
        first_part_len: beginning,
        missing_mcus: missing
            .into_iter()
            .map(|units| to_usize(units.start)..to_usize(units.end))
            .collect(),
    })
}

/// Rows of units that say how many bytes one takes beside them.
const RATE_ROWS: usize = 4;

/// Units that were decoded one after the other from bytes in memory.
#[derive(Clone)]
pub(super) struct DecodedMcus {
    pub(super) samples: Vec<McuSample>,
    pub(super) dc_ranges: Vec<DcRanges>,
    /// The place in front of the first, and the one behind each.
    positions: Vec<DecoderPosition>,
    stop: ScanStop,
    /// The first byte that was not read.
    read_until: u64,
}

impl DecodedMcus {
    /// None yet, in front of the place `from`.
    pub(super) fn empty(from: DecoderPosition) -> Self {
        Self {
            samples: Vec::new(),
            dc_ranges: Vec::new(),
            positions: vec![from],
            stop: ScanStop::Broke,
            read_until: from.byte_offset(),
        }
    }

    /// Decodes `bytes`, which lie at `medium_at` of the medium, from the place
    /// `from` on.
    pub(super) fn decode(
        bytes: &[u8],
        header: &JpegHeader,
        from: DecoderPosition,
        medium_at: u64,
        scratch: &mut Scratch,
    ) -> Option<Self> {
        let into = from.byte_offset();
        let bytes = bytes.get(usize::try_from(into).ok()?..)?;
        let sector_at = medium_at.wrapping_add(into).wrapping_neg() % SECTOR_BYTES as u64;
        let (level, interval) = (
            header.level_of_dc_sums(),
            u32::from(header.restart_interval()),
        );
        let mut units = Self::empty(from);
        let source = ScanSource {
            src: &mut Cursor::new(bytes),
            header,
            limit: bytes.len() as u64,
            scratch,
        };
        let outcome = source.follow(from, sector_at, |unit| {
            let behind = unit.next.rebased(into + unit.next.byte_offset());
            let is_at_marker = interval > 0 && behind.mcu_index().is_multiple_of(interval);
            units.positions.push(if is_at_marker {
                behind.byte_aligned()
            } else {
                behind
            });
            units.dc_ranges.push(unit.dc_ranges);
            units.samples.push(McuSample {
                level: level(&unit.dc_sums),
                edge_rows: unit.edge_rows,
            });
            if units.samples.len() < MAX_MCUS || unit.next.mcu_index() == header.mcu_count() {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        });
        let outcome = outcome.ok()?;
        (units.stop, units.read_until) = (outcome.stop, into + outcome.end.get());
        Some(units)
    }

    pub(super) fn len(&self) -> usize {
        self.samples.len()
    }

    /// The place in front of the first one.
    pub(super) fn start_position(&self) -> DecoderPosition {
        self.positions[0]
    }

    /// The place behind the last one.
    pub(super) fn end_position(&self) -> DecoderPosition {
        self.positions[self.len()]
    }

    /// Leaves the first `count` of them out.
    pub(super) fn drop_first(&mut self, count: usize) {
        self.samples.drain(..count);
        self.dc_ranges.drain(..count);
        self.positions.drain(..count);
    }

    /// How many of them end behind the byte `at`.
    pub(super) fn count_behind(&self, at: usize) -> usize {
        let is_before = |end: &DecoderPosition| end.bit_offset() <= at as u64 * 8;
        self.len() - self.positions[1..].partition_point(is_before)
    }

    /// Bytes to a unit in the first rows of a picture that has so many `across`.
    pub(super) fn bytes_per_mcu_at_start(&self, across: usize) -> Option<f32> {
        self.bytes_per_mcu(0..RATE_ROWS * across)
    }

    /// The same in its last rows.
    pub(super) fn bytes_per_mcu_at_end(&self, across: usize) -> Option<f32> {
        self.bytes_per_mcu(self.len().saturating_sub(RATE_ROWS * across)..self.len())
    }

    /// Bytes to a unit over those in `units`, as many as there are.
    fn bytes_per_mcu(&self, units: Range<usize>) -> Option<f32> {
        let units = units.start..units.end.min(self.len());
        let bits = self.positions.get(units.end)?.bit_offset()
            - self.positions.get(units.start)?.bit_offset();
        let bytes = to_f32(usize::try_from(bits / 8).ok()?);
        (!units.is_empty()).then(|| bytes / to_f32(units.len()))
    }
}

/// Data that was entered somewhere, and the units that it has from there to its end.
#[derive(Clone)]
pub(super) struct DecodedTail<'a> {
    /// Where on the medium the bytes lie.
    pub(super) start: u64,
    pub(super) bytes: &'a [u8],
    /// Which byte of these the places of the units are counted from.
    pub(super) sync_offset: usize,
    pub(super) mcus: DecodedMcus,
}

impl<'a> DecodedTail<'a> {
    /// Decodes `bytes`, which lie at `start` of the medium, to their end, from the
    /// first place behind the byte `at` on from which that can be done. An image ends
    /// there when they say `is_end`.
    pub(super) fn decode(
        header: &JpegHeader,
        start: u64,
        bytes: &'a [u8],
        at: usize,
        is_end: bool,
        scratch: &mut Scratch,
    ) -> Option<Self> {
        /// Places that are tried. Decoders that were let in at different bits can
        /// agree on a wrong place, and come to a fault soon.
        const MOST: usize = 64;

        let any = header.without_limits();
        let interval = u32::from(header.restart_interval());
        let into = usize::try_from(start % SECTOR_BYTES as u64).ok()?;
        let mut at = at;
        for _ in 0..MOST {
            let (from, place) = if interval > 0 {
                let marker =
                    |pair: &[u8]| pair[0] == 0xFF && (jpeg::RST0..=jpeg::RST7).contains(&pair[1]);
                let from = at + bytes.get(at..)?.windows(2).position(marker)?;
                let unit = (u32::from(bytes[from + 1] - jpeg::RST0) + 1) * interval;
                let place =
                    DecoderPosition::at_bit(&bytes[from..], 0, unit, DcValues::default(), header);
                (from, place)
            } else {
                let from = (into + at).next_multiple_of(SECTOR_BYTES) - into;
                (
                    from,
                    entropy::synchronize(bytes.get(from..)?, &any, scratch),
                )
            };
            at = from + 1;
            let Some(place) = place else { continue };
            let medium_at = start + from as u64;
            let units = DecodedMcus::decode(&bytes[from..], &any, place, medium_at, scratch)?;
            let end = from.checked_add(usize::try_from(units.read_until).ok()?)?;
            if end == bytes.len() && (units.stop == ScanStop::Short) == is_end {
                return Some(Self {
                    start,
                    bytes,
                    sync_offset: from,
                    mcus: units,
                });
            }
            // What does not go up to the end lies in front of the fault, or it was
            // entered at a wrong place.
            at = at.max(end.saturating_sub(SECTOR_BYTES - 1));
        }
        None
    }

    /// The byte behind the one in which the unit `index` of these begins.
    pub(super) fn offset_of_mcu(&self, index: usize) -> usize {
        let place = self.mcus.positions[index].byte_offset();
        self.sync_offset + usize::try_from(place).unwrap_or(usize::MAX)
    }

    /// The last `most` of the units, decoded with `header`.
    pub(super) fn decode_last(
        &self,
        most: usize,
        header: &JpegHeader,
        scratch: &mut Scratch,
    ) -> Option<DecodedMcus> {
        let first = self.mcus.positions[self.mcus.len().saturating_sub(most)];
        let medium_at = self.start + self.sync_offset as u64;
        DecodedMcus::decode(
            self.bytes.get(self.sync_offset..)?,
            header,
            first,
            medium_at,
            scratch,
        )
    }

    /// Decodes all of them again with `header`, as data of any image of its coding.
    pub(super) fn decode_again(
        &mut self,
        header: &JpegHeader,
        scratch: &mut Scratch,
    ) -> Option<()> {
        let any = header.without_limits();
        self.mcus = self.decode_last(usize::MAX, &any, scratch)?;
        Some(())
    }

    /// Which byte the first of the units begins in, and how many bits of it lie in front
    /// of them.
    pub(super) fn first_byte(&self) -> Option<(usize, u8)> {
        let place = self.mcus.start_position();
        let at = self.sync_offset + usize::try_from(place.byte_offset()).ok()?;
        if place.buffered_bits() == 0 {
            return Some((at, 0));
        }
        let (at, _) = data_byte_before(self.bytes, at)?;
        Some((at, u8::try_from(8 - place.buffered_bits()).ok()?))
    }

    /// The same as a place of the medium.
    pub(super) fn start_on_medium(&self) -> Option<u64> {
        Some(self.start + self.first_byte()?.0 as u64)
    }

    /// Where on the medium the last of the units ends.
    pub(super) fn end_on_medium(&self) -> u64 {
        self.start + self.sync_offset as u64 + self.mcus.end_position().byte_offset()
    }

    /// The picture that the units show alone when they go on from `values` and the first
    /// of them is unit `first`: behind the first `known` bytes of an image with `header`,
    /// and grey in front of them.
    pub(super) fn render_alone(
        &self,
        known: &[u8],
        header: &JpegHeader,
        first: usize,
        values: DcValues,
    ) -> Option<Raster> {
        let (at, skipped) = self.first_byte()?;
        let (bytes, last) = (self.bytes.get(at..)?, self.mcus.end_position());
        let unit = u32::try_from(first).ok()?;
        let place = DecoderPosition::at_bit(bytes, skipped, unit, values, header)?;

        let data = DecoderPosition::at_bit(known, 0, 0, DcValues::default(), header)?;
        let mut file = BitWriter::after_header(known);
        file.push_grey(header, &data, unit, values)?;
        let last_at = (self.sync_offset as u64 + last.byte_offset()).checked_sub(at as u64)?;
        file.copy_between(bytes, &place, &last.rebased(last_at));
        let raster = Raster::decode(&file.finish(), header)?;
        Some(raster.without_mcus(std::slice::from_ref(&(0..first))))
    }
}

/// Writes entropy-coded data bit by bit. Source: T.81 §F.1.2.3, for the byte that
/// follows each `0xFF`.
struct BitWriter {
    bytes: Vec<u8>,
    /// Bits that do not fill a byte yet, the last ones of it.
    pending: u32,
    pending_bits: u32,
}

impl BitWriter {
    /// Goes on behind the bytes of a header.
    fn after_header(header: &[u8]) -> Self {
        Self {
            bytes: header.to_vec(),
            pending: 0,
            pending_bits: 0,
        }
    }

    /// Writes the last `bits` of `value`, 16 at the most.
    fn push_bits(&mut self, value: u32, bits: u32) {
        debug_assert!(bits <= 16, "{bits} bits do not fit beside those held");
        self.pending = (self.pending << bits) | (value & ((1 << bits) - 1));
        self.pending_bits += bits;
        while self.pending_bits >= 8 {
            self.pending_bits -= 8;
            #[expect(clippy::cast_possible_truncation, reason = "one byte of them is taken")]
            let byte = (self.pending >> self.pending_bits) as u8;
            self.bytes.push(byte);
            if byte == 0xFF {
                self.bytes.push(0x00);
            }
        }
        self.pending &= (1 << self.pending_bits) - 1;
    }

    /// Fills the last byte with ones, as T.81 §F.1.2.3 has it.
    fn pad_to_byte(&mut self) {
        if self.pending_bits > 0 {
            let left = 8 - self.pending_bits;
            self.push_bits(u32::MAX, left);
        }
    }

    fn push_marker(&mut self, code: u8) {
        self.pad_to_byte();
        self.bytes.extend([0xFF, code]);
    }

    /// Copies the data of `bytes` between two places of it.
    fn copy_between(&mut self, bytes: &[u8], from: &DecoderPosition, to: &DecoderPosition) {
        let place =
            |place: &DecoderPosition| usize::try_from(place.byte_offset()).unwrap_or(usize::MAX);
        let (mut at, end) = (place(from), place(to));
        if from.buffered_bits() > 0 {
            let byte = data_byte_before(bytes, at).map_or(0, |(_, byte)| u32::from(byte));
            if at == end {
                // Both lie in one byte.
                let bits = from.buffered_bits() - to.buffered_bits();
                self.push_bits(byte >> to.buffered_bits(), bits);
                return;
            }
            self.push_bits(byte, from.buffered_bits());
        }
        // The last byte that is not all of it.
        let part = data_byte_before(bytes, end).filter(|_| to.buffered_bits() > 0 && end > at);
        let whole = part.map_or(end, |(at, _)| at);
        if self.pending_bits == 0 {
            self.bytes.extend(bytes.get(at..whole).unwrap_or_default());
        } else {
            while let Some(byte) = bytes.get(at..whole).and_then(<[u8]>::first) {
                self.push_bits(u32::from(*byte), 8);
                at += 1 + usize::from(*byte == 0xFF);
            }
        }
        if let Some((_, byte)) = part {
            self.push_bits(
                u32::from(byte) >> to.buffered_bits(),
                8 - to.buffered_bits(),
            );
        }
    }

    /// Writes plain grey from the place `from` up to `unit`, the last of it so that the
    /// data there can go on from `values`.
    fn push_grey(
        &mut self,
        header: &JpegHeader,
        from: &DecoderPosition,
        unit: u32,
        values: DcValues,
    ) -> Option<()> {
        /// Units that it can take to get from grey to `values`. With the tables of
        /// nearly all images it is one.
        const MOST: u32 = 16;

        let mut grey = DcValues::default();
        let lead = (1..=MOST).find(|_| {
            header.encode_flat_mcu(&mut grey, &values, |_, _| {});
            grey == values
        })?;
        let interval = u32::from(header.restart_interval());
        let mut last = from.dc_values();
        for at in from.mcu_index()..unit {
            if interval > 0 && at > 0 && at.is_multiple_of(interval) {
                let number = u8::try_from((at / interval - 1) % 8).unwrap_or(0);
                self.push_marker(jpeg::RST0 + number);
                last = DcValues::default();
            }
            let goal = if unit - at <= lead {
                values
            } else {
                DcValues::default()
            };
            header.encode_flat_mcu(&mut last, &goal, |value, bits| self.push_bits(value, bits))?;
        }
        if interval > 0 {
            // The marker is the first of what follows.
            self.pad_to_byte();
            return Some(());
        }
        (last == values).then_some(())
    }

    fn finish(mut self) -> Vec<u8> {
        self.push_marker(jpeg::EOI);
        self.bytes
    }
}

/// The byte of data that ends in front of `at`, and where it begins: one byte before,
/// or two when it is an `0xFF`.
fn data_byte_before(bytes: &[u8], at: usize) -> Option<(usize, u8)> {
    let before = bytes.get(..at)?;
    match before {
        [.., 0xFF, 0x00] => Some((at - 2, 0xFF)),
        [.., byte] => Some((at - 1, *byte)),
        [] => None,
    }
}

/// Bytes of some data that are read at a time, its last ones. No piece of a photograph
/// is longer.
const MAX_PIECE_BYTES: u64 = 16 * 1024 * 1024;

/// Bytes in which a decoder that is let in at the beginning of some data finds where a
/// unit begins. In 226 of 228 ends it took no more than two sectors.
const MAX_SYNC_BYTES: u64 = 3 * SECTOR_BYTES as u64;

/// Units that are asked at the most how wide their picture is.
pub(super) const MAX_WIDTH_SAMPLES: usize = 1 << 15;

/// Takes the data in `range` of the medium apart from its end on. An image ends there when
/// it `is_end`.
///
/// `last_piece` is asked of some bytes, of where on the medium they lie and of whether they are
/// the end of an image. It says where the last piece in them begins, and what is to be
/// kept of that. When nothing says what the last of them is, it is where that begins, and
/// `None` when they are no data of an image. What lies in front of there comes next, as
/// long as `read` gives any.
pub(super) fn pieces_backwards<S, T>(
    search: &mut S,
    range: Range<u64>,
    is_end: bool,
    grids: &ClusterGrids,
    read: impl Fn(&mut S, Range<u64>) -> Option<Vec<u8>>,
    last_piece: impl Fn(&mut S, u64, &[u8], bool) -> Option<(u64, Option<T>)>,
) -> Vec<T> {
    let Range { start, mut end } = range;
    let mut is_end = is_end;
    let mut pieces = Vec::new();
    loop {
        // What the decoder got to in front of a fault is something else's from the last
        // end of a cluster on.
        if !is_end {
            end = last_cluster_end(grids, end);
        }
        let from = start.max(end.saturating_sub(MAX_PIECE_BYTES));
        let bytes = (from < end).then(|| read(search, from..end)).flatten();
        let Some(bytes) = bytes else {
            return pieces;
        };
        let written = last_written_range(&bytes, from);
        let begins = if written.end < bytes.len() {
            from + written.end as u64
        } else {
            let at = from + written.start as u64;
            let last = last_piece(search, at, &bytes[written], is_end);
            let (begins, piece) = last.unwrap_or((at, None));
            pieces.extend(piece);
            begins
        };
        is_end = false;
        // Nothing is looked at twice.
        end = begins.min(end - 1);
    }
}

/// Where data ends that goes on as something else's up to the byte `at` of the medium: at the
/// last end of a cluster in front of there.
///
/// Clusters of two volumes can end a sector apart, and nothing tells those two ends from each
/// other. So it is the first one near there.
fn last_cluster_end(grids: &ClusterGrids, at: u64) -> u64 {
    let last = grids.floor(at);
    let before = |end: &u64| Some(grids.floor(end.checked_sub(1)?));
    let near = iter::successors(Some(last), before);
    let near = near.take_while(|end| last - end < MAX_SYNC_BYTES);
    near.last().unwrap_or(last)
}

/// How much the row above tells at the least within a picture for the one below it.
///
/// It told less at one of 1,600 ends of clusters there, and at 175 of 177 where the decoder went
/// over from the data of a photograph to other data, or back. The pixels say it at the other
/// two, but not at 39 of these.
const MIN_INNER_ROW_EVIDENCE: f32 = 4.0;

/// The end of a cluster at which data may begin to be a photograph's.
pub(super) struct PieceBoundary {
    /// Which byte of the data it is.
    pub(super) offset: usize,
    /// Units behind it.
    pub(super) mcus_behind: usize,
    /// How much the pixels speak against going on there.
    pub(super) discontinuity: f32,
}

impl PieceBoundary {
    /// Those in `back`, from the last one on at which something else ends.
    ///
    /// The last unit of `back` is the one in front of unit `total` of a picture as wide as
    /// `photograph`, and `raster` shows it there.
    pub(super) fn find_all(
        photograph: &Photograph,
        back: &DecodedTail<'_>,
        raster: &Raster,
        total: usize,
    ) -> Option<Vec<Self>> {
        let (units, grids) = (&back.mcus, photograph.grids());
        let entered = back.start_on_medium()?;
        let first = grids.floor(entered);
        let borders = Self::cluster_ends(grids, back)?.map(|(at, own)| Self {
            offset: at,
            mcus_behind: own,
            discontinuity: raster.discontinuity(total - own..total),
        });
        let mut borders: Vec<Self> = borders.collect();
        // What was entered anywhere but at the beginning of a cluster begins with other
        // data as a rule, which decodes for some sectors by chance. In an image with
        // markers it is entered at the first of them.
        let is_at_one =
            entered - first < MAX_SYNC_BYTES || photograph.header().restart_interval() > 0;
        if !is_at_one && borders.len() > 1 && !Self::is_seamless(&borders, 1) {
            borders.drain(..1);
        }
        // Where the picture is torn something else ends.
        let is_torn = |border: &Self| {
            let goes_on =
                || photograph.row_evidence(&units.samples, units.len() - border.mcus_behind);
            join::is_discontinuous(border.discontinuity, goes_on)
        };
        if let Some(last) = borders.iter().rposition(is_torn) {
            borders.drain(..last);
        }
        Some(borders)
    }

    /// The ends of clusters in `back`, from the last one in front of its units on: which byte
    /// of the data each is, and how many units come behind it.
    fn cluster_ends<'b>(
        grids: &'b ClusterGrids,
        back: &'b DecodedTail<'_>,
    ) -> Option<impl Iterator<Item = (usize, usize)> + use<'b>> {
        let first = grids.floor(back.start_on_medium()?);
        let ends = iter::successors(Some(first), |end| Some(grids.next(*end)));
        let ends = ends.map_while(|end| usize::try_from(end.saturating_sub(back.start)).ok());
        let ends = ends.map(|at| {
            (
                at,
                back.mcus.count_behind(at.saturating_sub(back.sync_offset)),
            )
        });
        Some(ends.take_while(|(_, own)| *own > 0))
    }

    /// Where on the medium the picture begins that the last `own` units of `back` are of, when
    /// they go on from those in front of them. `None` when the row above does not say it.
    ///
    /// That is the last end of a cluster in front of them at which this row tells nothing.
    pub(super) fn picture_start(
        photograph: &Photograph,
        back: &DecodedTail<'_>,
        own: usize,
    ) -> Option<u64> {
        let units = &back.mcus;
        let tells = |own: usize| {
            row_evidence_at(photograph, &units.samples, units.len().saturating_sub(own))
        };
        tells(own).filter(|tells| *tells >= MIN_SURE_ROW_EVIDENCE)?;
        let ends = Self::cluster_ends(photograph.grids(), back)?;
        let ends: Vec<(usize, usize)> = ends.take_while(|(_, behind)| *behind > own).collect();
        let is_first =
            |behind: usize| tells(behind).is_none_or(|tells| tells < MIN_INNER_ROW_EVIDENCE);
        let first = ends.iter().rev().find(|(_, behind)| is_first(*behind));
        let at = first.map_or_else(|| back.offset_of_mcu(0), |(at, _)| *at);
        Some(back.start + at as u64)
    }

    /// The byte from which on data is a photograph's when the first of `borders` is the
    /// one where that begins.
    ///
    /// Clusters of two volumes can end a sector apart, and nothing tells those two ends
    /// from each other. So it is the last one near there.
    pub(super) fn piece_start(borders: &[Self]) -> Option<usize> {
        let first = borders.first()?.offset;
        let near = borders.iter().map(|border| border.offset);
        near.take_while(|at| ((at - first) as u64) < MAX_SYNC_BYTES)
            .last()
    }

    /// The units of `back` from the first of its `borders` on, and where on the medium that
    /// lies. They are read with `header`, and an image ends with them when they say `is_end`.
    pub(super) fn decode_piece<'b>(
        borders: &[Self],
        header: &JpegHeader,
        back: &DecodedTail<'b>,
        is_end: bool,
        scratch: &mut Scratch,
    ) -> Option<(u64, DecodedTail<'b>)> {
        let (at, start) = (Self::piece_start(borders)?, back.start);
        // Behind a border the first units are garbled, until the decoder is in step.
        let piece = DecodedTail::decode(header, start, back.bytes, at, is_end, scratch)?;
        let begins = start
            .saturating_add(at as u64)
            .min(piece.start_on_medium()?);
        Some((begins, piece))
    }

    /// Whether the row above tells nothing for the one below it, among `units` of which there
    /// are a whole row in front of it.
    ///
    /// Where a plain picture meets another one the pixels say nothing. But the lines at
    /// which its rows touch do so for each of them.
    pub(super) fn lacks_row_evidence(&self, photograph: &Photograph, units: &DecodedMcus) -> bool {
        let tells = row_evidence_at(photograph, &units.samples, units.len() - self.mcus_behind);
        tells.is_some_and(|tells| tells < MIN_INNER_ROW_EVIDENCE)
    }

    /// Whether the picture goes on at the one of `borders` at `index`.
    ///
    /// The pixels say less than nothing at any end of a cluster within a picture, and
    /// more so where it has more texture. So they are held against what they say at the
    /// next few.
    pub(super) fn is_seamless(borders: &[Self], index: usize) -> bool {
        /// The share of it that they say where the picture goes on, at the least. They
        /// do so at 97 of 100 ends of clusters within a photograph, and did at one of
        /// 198 borders with data of another photograph in front of them. That one lay in
        /// a plain picture.
        const SHARE: f32 = 0.3;
        const NEXT: usize = 4;

        let next = borders.iter().skip(index + 1).take(NEXT);
        let mut next: Vec<f32> = next.map(|border| border.discontinuity).collect();
        let usual = median(&mut next).min(0.0);
        (borders.get(index)).is_some_and(|border| border.discontinuity < SHARE * usual)
    }
}

/// How much the row above tells for the picture that `looks` show to go on behind the first
/// `front` of them. `None` when these are less than a row, or too few come behind them.
fn row_evidence_at(photograph: &Photograph, looks: &[McuSample], front: usize) -> Option<f32> {
    /// Rows in front that say how much one tells of the next. All of them say the same.
    const ROWS: usize = 4;

    let across = photograph.mcus_per_row();
    let is_told = front >= across && looks.len() >= front + EDGE_WINDOW_MCUS;
    let known = front.min(ROWS * across);
    is_told.then(|| photograph.row_evidence(&looks[front - known..], known))
}

/// The last of `bytes`, which lie at `start` of the medium, that have no sector of zeroes
/// among them. A decoder goes on through one, but no image has it in its data.
fn last_written_range(bytes: &[u8], start: u64) -> Range<usize> {
    let into = usize::try_from(start % SECTOR_BYTES as u64).unwrap_or(0);
    let first = (SECTOR_BYTES - into) % SECTOR_BYTES;
    let sectors = bytes.get(first..).unwrap_or_default();
    let (sectors, rest) = sectors.as_chunks::<SECTOR_BYTES>();
    let is_written = |sector: &[u8; SECTOR_BYTES]| sector.iter().any(|byte| *byte != 0);
    let end = |sectors: usize| first + sectors * SECTOR_BYTES;
    let (last, behind) = if rest.iter().any(|byte| *byte != 0) {
        (sectors.len(), bytes.len())
    } else {
        let last = sectors.iter().rposition(is_written);
        let last = last.map_or(0, |last| last + 1);
        (last, end(last))
    };
    let blank = sectors[..last]
        .iter()
        .rposition(|sector| !is_written(sector));
    blank.map_or(0, |blank| end(blank + 1))..behind.min(bytes.len())
}

/// The DC values from which `units` go on as a picture that is neither darker than black nor
/// brighter than white. The first of them that cannot be of one picture with the others are
/// left out.
///
/// Its brightness is the middle of what leaves it so, and its colours are none on the whole.
/// Behind a restart marker the data says it itself.
pub(super) fn starting_dc_values(header: &JpegHeader, units: &mut DecodedMcus) -> Option<DcValues> {
    if header.restart_interval() > 0 {
        return Some(DcValues::default());
    }
    let (unfit, room) = header.dc_shift_range(&units.dc_ranges)?;
    units.drop_first(unfit);
    let levels: Vec<_> = units.samples.iter().map(|look| look.level).collect();
    let (level, steps) = (mean_level(&levels)?, header.level_per_dc_step());
    let mut values = units.start_position().dc_values();
    for (component, (least, most)) in room.into_iter().enumerate() {
        let raised = if component == 0 {
            least.midpoint(most)
        } else if steps[component] > 0.0 {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "a few thousand steps at the most"
            )]
            let raised = ((MID_LEVEL - level[component]) / steps[component]).round() as i32;
            raised.clamp(least, most)
        } else {
            0
        };
        values[component] = values[component].wrapping_add(raised);
    }
    Some(values)
}

/// How many units a row of the picture has that the last of `looks` show: `most` at the
/// most. `None` when nothing says it.
///
/// The first line of a unit goes on from the last line of the one above it, and that is as
/// many units before. With any other width it goes on from it no better than it does from
/// its own unit.
///
/// The last twentieth of a photograph said it right for all of 94 cameras, and with the
/// quantizers of another one in all of 264 cases.
pub(super) fn detect_mcus_per_row(looks: &[McuSample], most: usize) -> Option<usize> {
    /// Units that are asked, at first and at the most. They double in between.
    const FIRST: usize = 512;
    const MOST: usize = MAX_WIDTH_SAMPLES;
    /// The narrowest picture, and how much more than any other width the right one tells.
    const LEAST_ACROSS: usize = 8;
    const MARGIN: f32 = 20.0;

    let lines = EdgeLines::of(&looks[looks.len().saturating_sub(MOST)..]);
    let mut asked = FIRST;
    loop {
        let windows = (asked / EDGE_WINDOW_MCUS).min(lines.own_distances.len());
        let (mut best, mut second) = ((0.0, None), 0.0);
        for across in LEAST_ACROSS..=most.min(windows * EDGE_WINDOW_MCUS / 2) {
            // Data that is of no such picture tells against every width.
            let tells = lines.width_evidence(across).take(windows);
            let tells: f32 = tells.map(|told| told.max(0.0)).sum();
            if tells > best.0 {
                second = best.0;
                best = (tells, Some(across));
            } else if tells > second {
                second = tells;
            }
        }
        if best.0 >= second + MARGIN {
            return best.1;
        }
        if windows * EDGE_WINDOW_MCUS < asked || asked >= MOST {
            return None;
        }
        asked *= 2;
    }
}

/// Which of `looks` show a picture with `across` units in a row, the last ones that do, and
/// how much they tell for it.
///
/// Data of another width, or that was written with other tables, tells against it wherever
/// it has any detail.
pub(super) fn find_picture(looks: &[McuSample], across: usize) -> (Range<usize>, f32) {
    /// How much a window of a picture tells against its width at the most, on the whole.
    const ORDINARY: f32 = 16.0;
    /// How much has to tell against it for the picture to end: what a row of others does.
    const ENOUGH: f32 = 100.0;

    let lines = EdgeLines::of(looks);
    let (mut sum, mut from) = (0.0_f32, 0);
    let (mut most, mut windows) = (0.0, 0..0);
    for (window, told) in lines.width_evidence(across).enumerate() {
        if sum <= 0.0 {
            (sum, from) = (0.0, window);
        }
        sum += told + ORDINARY;
        if sum > most {
            (most, windows) = (sum, from..window + 1);
        } else if most > ENOUGH && sum < most - ENOUGH {
            break;
        }
    }
    // The first row has none above it to be held against.
    let last = looks.len() - windows.start * EDGE_WINDOW_MCUS;
    let first = looks.len() - windows.end * EDGE_WINDOW_MCUS;
    let is_first = windows.end == lines.width_evidence(across).count();
    let shown = if is_first { 0 } else { first }..last;
    (shown, most)
}

/// Units whose lines are compared together.
pub(super) const EDGE_WINDOW_MCUS: usize = 32;

/// How far apart two lines are that touch, as a logarithm.
pub(super) const EDGE_SCALE_SQUARED: f32 = 9.0;

/// The lines at which units touch those above and below them, each in two halves.
struct EdgeLines {
    top: Vec<[f32; 2]>,
    bottom: Vec<[f32; 2]>,
    /// For each window, from the last one on, how far the first lines of its units are from
    /// the levels of these.
    own_distances: Vec<f32>,
}

impl EdgeLines {
    fn of(looks: &[McuSample]) -> Self {
        let upper = looks.iter().map(|look| look.edge_rows.top.brightness);
        let top: Vec<[f32; 2]> = upper.collect();
        let levels: Vec<[f32; 2]> = looks.iter().map(|look| [look.level[0]; 2]).collect();
        let windows = top.rchunks_exact(EDGE_WINDOW_MCUS);
        Self {
            own_distances: windows
                .zip(levels.rchunks_exact(EDGE_WINDOW_MCUS))
                .map(|(upper, own)| robust_distance(upper, own))
                .collect(),
            bottom: looks
                .iter()
                .map(|look| look.edge_rows.bottom.brightness)
                .collect(),
            top,
        }
    }

    /// How much each window tells for a picture with `across` units in a row, from the last
    /// one on: by how much better the first line of a unit goes on from the unit so many
    /// before it than from the level of its own.
    fn width_evidence(&self, across: usize) -> impl Iterator<Item = f32> {
        let above = &self.bottom[..self.bottom.len().saturating_sub(across)];
        let windows = self.top.rchunks_exact(EDGE_WINDOW_MCUS);
        let windows = windows
            .zip(above.rchunks_exact(EDGE_WINDOW_MCUS))
            .zip(&self.own_distances);
        windows.map(|((upper, above), own)| 0.5 * (own - robust_distance(upper, above)))
    }
}

/// How much the lines tell for `below` to go on from `above` when so many units are `gone`
/// between the two, and by how much the levels of the first have to be raised for that. `None`
/// when none of them lies under one of the others, which are as many `across`.
pub(super) fn continuation_evidence(
    above: &[McuSample],
    below: &[McuSample],
    across: usize,
    gone: usize,
) -> Option<(f32, Level)> {
    let touching = above.get((above.len() + gone).checked_sub(across)?..)?;
    let pairs: Vec<(RowLevel, &McuSample)> = (touching.iter().map(|look| look.edge_rows.bottom))
        .zip(below)
        .collect();
    if pairs.is_empty() {
        return None;
    }
    let off = |of: fn(&RowLevel) -> [f32; 2]| {
        let offs = pairs.iter().map(|(lower, look)| {
            let (lower, upper) = (of(lower), of(&look.edge_rows.top));
            [lower[0] - upper[0], lower[1] - upper[1]]
        });
        offs.collect::<Vec<[f32; 2]>>()
    };
    let brighter = median(off(|edge| edge.brightness).as_flattened_mut());
    let colours = off(|edge| edge.color);
    let colour = |of: usize| median(&mut colours.iter().map(|off| off[of]).collect::<Vec<f32>>());

    let lines = pairs.iter().map(|(_, look)| look.edge_rows.top.brightness);
    let own = pairs.iter().map(|(_, look)| [look.level[0]; 2]);
    let others = pairs.iter();
    let others = others.map(|(lower, _)| lower.brightness.map(|half| half - brighter));
    let (lines, own): (Vec<[f32; 2]>, Vec<[f32; 2]>) = lines.zip(own).unzip();
    let others: Vec<[f32; 2]> = others.collect();
    let windows = lines
        .chunks(EDGE_WINDOW_MCUS)
        .zip(own.chunks(EDGE_WINDOW_MCUS));
    let windows = windows.zip(others.chunks(EDGE_WINDOW_MCUS));
    let tells = windows
        .map(|((lines, own), others)| robust_distance(lines, own) - robust_distance(lines, others));
    Some((0.5 * tells.sum::<f32>(), [brighter, colour(0), colour(1)]))
}

/// How far each of `lines`, those of a window, is from the one of `others` at the same place,
/// all together: the logarithms of a distribution that has some far off.
fn robust_distance(lines: &[[f32; 2]], others: &[[f32; 2]]) -> f32 {
    /// What a distance that is larger is taken for, so that a product of eight is a number.
    const FURTHEST: f32 = 1.0e4;

    // One logarithm of a product takes the time of many products.
    let mut products = [1.0_f32; 8];
    for (lines, others) in lines.chunks(4).zip(others.chunks(4)) {
        let pairs = lines.as_flattened().iter().zip(others.as_flattened());
        for (product, (line, other)) in products.iter_mut().zip(pairs) {
            let off = line - other;
            *product *= 1.0 + (off * off / EDGE_SCALE_SQUARED).min(FURTHEST);
        }
    }
    products.iter().map(|product| product.ln()).sum()
}
