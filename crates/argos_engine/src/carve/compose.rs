//! Makes a file of the parts of a photograph, with grey where some of it is gone.
//!
//! The data of a JPEG says of each block by how much it is brighter than the one
//! before. So a part from the middle can stand behind any other, once what comes in
//! front of it leads up to where it begins. `compose` writes that: every bit of
//! the data as the medium has it, and plain grey for what is gone.
//!
//! Such a part begins at any bit of a byte. `DecodedTail` is data of which it is known where
//! its first whole unit does.
//!
//! Where in the data of a medium the pieces of photographs begin and end.
//!
//! Pieces of several photographs can lie right behind each other, and the data goes on
//! from one to the next without a fault. What tells them apart is the picture. Each row of
//! that goes on from the one above it, which says how many units a row has (`detect_mcus_per_row`)
//! and which units show it (`find_picture`). At the ends of the clusters the pixels say
//! whether it goes on there (`PieceBoundary`).
//!
//! What some data ends with is known sooner than what it begins with. So the last piece of
//! it is taken first, and then the one in front of that (`pieces_backwards`).

use std::io::Cursor;
use std::ops::{ControlFlow, Range};
use std::{iter, slice};

use super::entropy::{
    self, DcRanges, DcValues, DecoderPosition, JpegHeader, Level, MID_LEVEL, RowLevel, ScanSource,
    ScanStop,
};
use super::evidence::{McuSample, mean_level};
use super::join::{self, MAX_MCUS, MIN_SURE_ROW_EVIDENCE, Photograph};
use super::raster::Raster;
use super::{
    ClusterGrids, Cost, SECTOR_BYTES, Scratch, Verdict, bytes_to_next_sector, jpeg, median, raster,
    to_f32, to_usize,
};
use crate::finding::{ByteOffset, ByteRange, Format, ResumePoint, total_len};

/// Rows of units that say how many bytes one takes beside them.
const RATE_ROWS: usize = 4;

/// Bytes of some data that are read at a time, its last ones. No piece of a photograph
/// is longer.
const MAX_PIECE_BYTES: u64 = 16 * 1024 * 1024;

/// Bytes in which a decoder that is let in at the beginning of some data finds where a
/// unit begins. In 226 of 228 ends it took no more than two sectors.
const MAX_SYNC_BYTES: u64 = 3 * SECTOR_BYTES as u64;

/// How much the row above tells at the least within a picture for the one below it.
///
/// It told less at one of 1,600 ends of clusters there, and at 175 of 177 where the decoder went
/// over from the data of a photograph to other data, or back. The pixels say it at the other
/// two, but not at 39 of these.
const MIN_INNER_ROW_EVIDENCE: f32 = 4.0;

/// Units that are asked at the most how wide their picture is.
pub(super) const MAX_WIDTH_SAMPLES: usize = 1 << 15;

/// Units whose lines are compared together.
pub(super) const EDGE_WINDOW_MCUS: usize = 32;

/// How far apart two lines are that touch, as a logarithm.
pub(super) const EDGE_SCALE_SQUARED: f32 = 9.0;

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
    /// MCUs of the picture that are gone.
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

/// Makes the file of a photograph that goes on at the `resume_points` behind what is gone.
///
/// Its `extents` hold `data`. The header is the first of that, unless one was donated to it:
/// then each of its parts has a resume point.
///
/// The header and the data are what the medium has, bit by bit. What is gone has
/// the shortest code there is for grey, in the coding of the photograph.
///
/// `None` when the parts do not decode as MCUs of one image, or when its coding
/// cannot say grey.
#[must_use]
pub fn compose(
    donated_header: Option<&[u8]>,
    data: &[u8],
    extents: &[ByteRange],
    resume_points: &[ResumePoint],
    scratch: &mut Scratch,
) -> Option<Composed> {
    let header_bytes = donated_header.unwrap_or(data);
    let (src, limit) = (&mut Cursor::new(header_bytes), header_bytes.len() as u64);
    let (header, data_start) = JpegHeader::read(src, ByteOffset::new(0), limit, scratch).ok()??;
    if to_usize(header.mcu_count()) > MAX_MCUS {
        return None;
    }
    let header_len = usize::try_from(data_start.byte_offset()).ok()?;
    let mut composer = Composer {
        header: &header,
        may_begin_anew: donated_header.is_some(),
        file: BitWriter::after_header(header_bytes.get(..header_len)?),
        end: data_start,
        missing: Vec::new(),
    };
    let mut part_starts: Vec<usize> = (resume_points.iter())
        .map(|point| to_usize(point.extent))
        .collect();
    part_starts.push(extents.len());
    let mut first_part_len = 0;
    if donated_header.is_none() {
        let first_part = part_in(data, extents, 0..part_starts[0])?;
        composer.push_part(first_part, data_start, scratch)?;
        first_part_len = composer.end.byte_offset();
    }
    for (point, bounds) in resume_points.iter().zip(part_starts.windows(2)) {
        let part = part_in(data, extents, bounds[0]..bounds[1])?;
        let start = composer.resume_at(point, part.bytes)?;
        composer.push_part(part, start, scratch)?;
    }
    composer.finish(first_part_len)
}

/// The bytes of `data`, which all `extents` hold together, that those in `range` hold.
fn part_in<'a>(
    data: &'a [u8],
    extents: &[ByteRange],
    range: Range<usize>,
) -> Option<MediumBytes<'a>> {
    let before = usize::try_from(total_len(extents.get(..range.start)?)).ok()?;
    let own = extents.get(range)?;
    let len = usize::try_from(total_len(own)).ok()?;
    Some(MediumBytes {
        start: own.first()?.start.get(),
        bytes: data.get(before..before.checked_add(len)?)?,
    })
}

/// A file with the parts of a photograph that are in it so far.
struct Composer<'h> {
    header: &'h JpegHeader,
    /// Whether a part can begin with the first MCU: only one behind a donated header can.
    may_begin_anew: bool,
    file: BitWriter,
    /// Where the last part ends.
    end: DecoderPosition,
    missing: Vec<Range<u32>>,
}

impl Composer<'_> {
    /// Fills what is gone in front of the part that begins at `point`, and says where in its
    /// `bytes` a decoder goes on. `None` when it cannot do so there.
    ///
    /// Behind a marker the data begins anew, and nowhere else can it be entered in an image
    /// that has them.
    fn resume_at(&mut self, point: &ResumePoint, bytes: &[u8]) -> Option<DecoderPosition> {
        let &ResumePoint {
            mcu_index,
            skipped_bits,
            dc_values,
            ..
        } = point;
        let interval = u32::from(self.header.restart_interval());
        let is_behind = self.end.mcu_index() < mcu_index || self.may_begin_anew && mcu_index == 0;
        let is_at_marker = skipped_bits == 0 && mcu_index.is_multiple_of(interval.max(1));
        if !is_behind || mcu_index >= self.header.mcu_count() || interval > 0 && !is_at_marker {
            return None;
        }
        self.push_gap(mcu_index, dc_values)?;
        DecoderPosition::at_bit(bytes, skipped_bits, mcu_index, dc_values, self.header)
    }

    fn push_part(
        &mut self,
        part: MediumBytes<'_>,
        start: DecoderPosition,
        scratch: &mut Scratch,
    ) -> Option<()> {
        self.end = DecodedMcus::decode(part, self.header, start, scratch)?.end_position();
        self.file.copy_between(part.bytes, &start, &self.end);
        Some(())
    }

    /// Fills what is gone in front of the MCU `until`, whose data goes on from `dc_values`.
    fn push_gap(&mut self, until: u32, dc_values: DcValues) -> Option<()> {
        if self.end.mcu_index() < until {
            self.missing.push(self.end.mcu_index()..until);
        }
        (self.file).push_grey(self.header, &self.end, until, dc_values)
    }

    fn finish(mut self, first_part_len: u64) -> Option<Composed> {
        let mcu_count = self.header.mcu_count();
        if self.end.mcu_index() < mcu_count {
            self.push_gap(mcu_count, DcValues::default())?;
        }
        let mcus_per_row = self.header.mcus_per_row();
        let ((_, mcu_height), (_, height)) = (self.header.mcu_size(), self.header.dimensions());
        let missing_rows = self.missing.iter().map(|mcus| {
            let first = mcus.start / mcus_per_row * mcu_height;
            let end = mcus.end.div_ceil(mcus_per_row).saturating_mul(mcu_height);
            [first, end.min(height)]
        });
        let missing_mcus = self.missing.iter();
        let missing_mcus = missing_mcus.map(|mcus| to_usize(mcus.start)..to_usize(mcus.end));
        Some(Composed {
            missing_rows: missing_rows.collect(),
            first_part_len,
            missing_mcus: missing_mcus.collect(),
            bytes: self.file.finish(),
        })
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

    /// Copies the data of `bytes` between two places of it.
    fn copy_between(&mut self, bytes: &[u8], from: &DecoderPosition, to: &DecoderPosition) {
        let offset_of = |position: &DecoderPosition| {
            usize::try_from(position.byte_offset()).unwrap_or(usize::MAX)
        };
        let (mut at, end) = (offset_of(from), offset_of(to));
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
        let split_byte =
            data_byte_before(bytes, end).filter(|_| to.buffered_bits() > 0 && end > at);
        let whole_bytes_end = split_byte.map_or(end, |(at, _)| at);
        if self.pending_bits == 0 {
            (self.bytes).extend(bytes.get(at..whole_bytes_end).unwrap_or_default());
        } else {
            while let Some(byte) = bytes.get(at..whole_bytes_end).and_then(<[u8]>::first) {
                self.push_bits(u32::from(*byte), 8);
                at += 1 + usize::from(*byte == 0xFF);
            }
        }
        if let Some((_, byte)) = split_byte {
            let left = to.buffered_bits();
            self.push_bits(u32::from(byte) >> left, 8 - left);
        }
    }

    /// Writes plain grey from the place `from` up to the MCU `until`, the last of it so that
    /// the data there can go on from `dc_values`.
    fn push_grey(
        &mut self,
        header: &JpegHeader,
        from: &DecoderPosition,
        until: u32,
        dc_values: DcValues,
    ) -> Option<()> {
        /// MCUs that it can take to get from grey to the values. With the tables of
        /// nearly all images it is one.
        const MAX_LEAD_MCUS: u32 = 16;

        let mut reached = DcValues::default();
        let lead = (1..=MAX_LEAD_MCUS).find(|_| {
            header.encode_flat_mcu(&mut reached, &dc_values, |_, _| {});
            reached == dc_values
        })?;
        let interval = u32::from(header.restart_interval());
        let mut reached = from.dc_values();
        for mcu_index in from.mcu_index()..until {
            if mcu_index > 0 && mcu_index.is_multiple_of(interval) {
                let number = u8::try_from((mcu_index / interval - 1) % 8).unwrap_or(0);
                self.push_marker(jpeg::RST0 + number);
                reached = DcValues::default();
            }
            let goal = if until - mcu_index <= lead {
                dc_values
            } else {
                DcValues::default()
            };
            header.encode_flat_mcu(&mut reached, &goal, |value, bits| {
                self.push_bits(value, bits);
            })?;
        }
        if interval > 0 {
            // The marker is the first of what follows.
            self.pad_to_byte();
            return Some(());
        }
        (reached == dc_values).then_some(())
    }

    fn finish(mut self) -> Vec<u8> {
        self.push_marker(jpeg::EOI);
        self.bytes
    }

    fn push_marker(&mut self, code: u8) {
        self.pad_to_byte();
        self.bytes.extend([0xFF, code]);
    }

    /// Fills the last byte with ones, as T.81 §F.1.2.3 has it.
    fn pad_to_byte(&mut self) {
        if self.pending_bits > 0 {
            self.push_bits(u32::MAX, 8 - self.pending_bits);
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
}

/// The byte of data that ends in front of `end`, and where it begins: one byte before,
/// or two when it is an `0xFF`.
fn data_byte_before(bytes: &[u8], end: usize) -> Option<(usize, u8)> {
    match bytes.get(..end)? {
        [.., 0xFF, 0x00] => Some((end - 2, 0xFF)),
        [.., byte] => Some((end - 1, *byte)),
        [] => None,
    }
}

/// Bytes, and where on the medium they lie.
#[derive(Clone, Copy)]
pub(super) struct MediumBytes<'a> {
    pub(super) start: u64,
    pub(super) bytes: &'a [u8],
}

impl MediumBytes<'_> {
    /// Those behind the first `len`.
    pub(super) fn skip(self, len: usize) -> Option<Self> {
        Some(Self {
            start: self.start.wrapping_add(len as u64),
            bytes: self.bytes.get(len..)?,
        })
    }

    pub(super) fn range(self) -> ByteRange {
        ByteRange::new(ByteOffset::new(self.start), self.bytes.len() as u64)
    }
}

/// MCUs that were decoded one after the other from bytes in memory.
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
    /// None yet, in front of the place `start`.
    pub(super) fn empty(start: DecoderPosition) -> Self {
        Self {
            samples: Vec::new(),
            dc_ranges: Vec::new(),
            positions: vec![start],
            stop: ScanStop::Broke,
            read_until: start.byte_offset(),
        }
    }

    /// Decodes `data` from the place `start` on.
    pub(super) fn decode(
        data: MediumBytes<'_>,
        header: &JpegHeader,
        start: DecoderPosition,
        scratch: &mut Scratch,
    ) -> Option<Self> {
        let skipped = start.byte_offset();
        let data = data.skip(usize::try_from(skipped).ok()?)?;
        let source = ScanSource {
            src: &mut Cursor::new(data.bytes),
            header,
            limit: data.bytes.len() as u64,
            scratch,
        };
        let level_of = header.level_of_dc_sums();
        let interval = u32::from(header.restart_interval());
        let mut mcus = Self::empty(start);
        let outcome = source.follow(start, bytes_to_next_sector(data.start), |mcu| {
            let end = mcu.next.rebased(skipped + mcu.next.byte_offset());
            let is_at_marker = end.mcu_index().is_multiple_of(interval);
            (mcus.positions).push(if is_at_marker {
                end.byte_aligned()
            } else {
                end
            });
            mcus.dc_ranges.push(mcu.dc_ranges);
            mcus.samples.push(McuSample {
                level: level_of(&mcu.dc_sums),
                edge_rows: mcu.edge_rows,
            });
            if mcus.len() < MAX_MCUS || end.mcu_index() == header.mcu_count() {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        });
        let outcome = outcome.ok()?;
        mcus.stop = outcome.stop;
        mcus.read_until = skipped + outcome.end.get();
        Some(mcus)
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

    /// How many of them end behind the byte `offset`.
    fn count_behind(&self, offset: usize) -> usize {
        let is_before = |end: &DecoderPosition| end.bit_offset() <= offset as u64 * 8;
        self.len() - self.positions[1..].partition_point(is_before)
    }

    /// Bytes to an MCU in the first rows of a picture that has so many in a row.
    pub(super) fn bytes_per_mcu_at_start(&self, mcus_per_row: usize) -> Option<f32> {
        self.bytes_per_mcu(0..RATE_ROWS * mcus_per_row)
    }

    /// The same in its last rows.
    pub(super) fn bytes_per_mcu_at_end(&self, mcus_per_row: usize) -> Option<f32> {
        let first = self.len().saturating_sub(RATE_ROWS * mcus_per_row);
        self.bytes_per_mcu(first..self.len())
    }

    /// Bytes to an MCU over those in `range`, as many as there are.
    fn bytes_per_mcu(&self, range: Range<usize>) -> Option<f32> {
        let range = range.start..range.end.min(self.len());
        let (start, end) = (
            self.positions.get(range.start)?,
            self.positions.get(range.end)?,
        );
        let bytes = usize::try_from((end.bit_offset() - start.bit_offset()) / 8).ok()?;
        (!range.is_empty()).then(|| to_f32(bytes) / to_f32(range.len()))
    }

    /// Leaves the first `count` of them out.
    pub(super) fn drop_first(&mut self, count: usize) {
        self.samples.drain(..count);
        self.dc_ranges.drain(..count);
        self.positions.drain(..count);
    }

    /// The DC values from which they go on as a picture that is neither darker than black nor
    /// brighter than white. The first of them that cannot be of one picture with the others are
    /// left out.
    ///
    /// Its brightness is the middle of what leaves it so, and its colours are none on the whole.
    /// Behind a restart marker the data says it itself.
    pub(super) fn centered_dc_values(&mut self, header: &JpegHeader) -> Option<DcValues> {
        if header.restart_interval() > 0 {
            return Some(DcValues::default());
        }
        let shifts = self.drop_unfit(header)?;
        let levels: Vec<Level> = self.samples.iter().map(|sample| sample.level).collect();
        let to_grey = mean_level(&levels)?.map(|level| MID_LEVEL - level);
        let mut shift = header.dc_values_of_shift(to_grey);
        let (darkest, brightest) = shifts[0];
        shift[0] = darkest.midpoint(brightest);
        Some(self.shifted_dc_values(shift, shifts))
    }

    /// Leaves out the first of them that cannot be of one picture with the last ones, and says
    /// by how much the DC values of the others can be shifted.
    pub(super) fn drop_unfit(&mut self, header: &JpegHeader) -> Option<DcRanges> {
        let (unfit, shifts) = header.dc_shift_range(&self.dc_ranges)?;
        self.drop_first(unfit);
        Some(shifts)
    }

    /// The DC values from which they go on when these are shifted by `shift`, or by as little
    /// more or less as is within the `limits`.
    pub(super) fn shifted_dc_values(&self, shift: DcValues, limits: DcRanges) -> DcValues {
        let mut values = self.start_position().dc_values();
        for ((value, shift), (least, most)) in values.iter_mut().zip(shift).zip(limits) {
            *value = value.wrapping_add(shift.clamp(least, most));
        }
        values
    }
}

/// Data that was entered somewhere, and the MCUs that it has from there to its end.
#[derive(Clone)]
pub(super) struct DecodedTail<'a> {
    pub(super) data: MediumBytes<'a>,
    /// Whether an image ends with the data.
    pub(super) ends_image: bool,
    /// Which byte of the data the places of the MCUs are counted from.
    sync_offset: usize,
    pub(super) mcus: DecodedMcus,
}

impl<'a> DecodedTail<'a> {
    /// Decodes `data` to its end, from the first place behind the byte `from` on from which
    /// that can be done.
    pub(super) fn decode(
        header: &JpegHeader,
        data: MediumBytes<'a>,
        from: usize,
        ends_image: bool,
        scratch: &mut Scratch,
    ) -> Option<Self> {
        /// Places that are tried. Decoders that were let in at different bits can
        /// agree on a wrong place, and come to a fault soon.
        const MAX_ATTEMPTS: usize = 64;

        let header = header.without_limits();
        let mut from = from;
        for _ in 0..MAX_ATTEMPTS {
            let (sync_offset, start) = if header.restart_interval() > 0 {
                let (ahead, start) = first_restart(data.bytes.get(from..)?, &header)?;
                (from + ahead, Some(start))
            } else {
                let ahead = bytes_to_next_sector(data.start + from as u64);
                let sector = from + usize::try_from(ahead).ok()?;
                let start = entropy::synchronize(data.bytes.get(sector..)?, &header, scratch);
                (sector, start)
            };
            from = sync_offset + 1;
            let Some(start) = start else { continue };
            let mcus = DecodedMcus::decode(data.skip(sync_offset)?, &header, start, scratch)?;
            let read_until = sync_offset.checked_add(usize::try_from(mcus.read_until).ok()?)?;
            if read_until == data.bytes.len() && (mcus.stop == ScanStop::Short) == ends_image {
                return Some(Self {
                    data,
                    ends_image,
                    sync_offset,
                    mcus,
                });
            }
            // What does not go up to the end lies in front of the fault, or it was
            // entered at a wrong place.
            from = from.max(read_until.saturating_sub(SECTOR_BYTES - 1));
        }
        None
    }

    /// Decodes all of them again with `header`, as data of any image of its coding.
    pub(super) fn decode_again(
        &mut self,
        header: &JpegHeader,
        scratch: &mut Scratch,
    ) -> Option<()> {
        self.mcus = self.decode_last(usize::MAX, &header.without_limits(), scratch)?;
        Some(())
    }

    /// The last `max_mcus` of them, decoded with `header`.
    pub(super) fn decode_last(
        &self,
        max_mcus: usize,
        header: &JpegHeader,
        scratch: &mut Scratch,
    ) -> Option<DecodedMcus> {
        let start = self.mcus.positions[self.mcus.len().saturating_sub(max_mcus)];
        DecodedMcus::decode(self.data.skip(self.sync_offset)?, header, start, scratch)
    }

    /// The byte behind the one in which the MCU `index` of these begins.
    pub(super) fn offset_of_mcu(&self, index: usize) -> usize {
        let offset = self.mcus.positions[index].byte_offset();
        self.sync_offset + usize::try_from(offset).unwrap_or(usize::MAX)
    }

    /// The same as a place of the medium.
    pub(super) fn mcu_on_medium(&self, index: usize) -> u64 {
        self.data.start + self.offset_of_mcu(index) as u64
    }

    /// Where on the medium the last of the MCUs ends.
    pub(super) fn end_on_medium(&self) -> u64 {
        self.mcu_on_medium(self.mcus.len())
    }

    /// Where on the medium the byte lies in which the first of the MCUs begins.
    pub(super) fn start_on_medium(&self) -> Option<u64> {
        Some(self.own_data()?.0.start)
    }

    /// The data from the byte on in which the first of the MCUs begins, and how many bits of
    /// that lie in front of it.
    pub(super) fn own_data(&self) -> Option<(MediumBytes<'a>, u8)> {
        let (at, buffered) = (
            self.offset_of_mcu(0),
            self.mcus.positions[0].buffered_bits(),
        );
        if buffered == 0 {
            return Some((self.data.skip(at)?, 0));
        }
        let (at, _) = data_byte_before(self.data.bytes, at)?;
        Some((self.data.skip(at)?, u8::try_from(8 - buffered).ok()?))
    }

    /// The picture that the MCUs show alone when they go on from `dc_values` and the first of
    /// them is `first_mcu`: behind the `header_bytes` of an image, and grey in front of them.
    pub(super) fn render_alone(
        &self,
        header_bytes: &[u8],
        header: &JpegHeader,
        first_mcu: usize,
        dc_values: DcValues,
    ) -> Option<Raster> {
        let (own, skipped_bits) = self.own_data()?;
        let mcu_index = u32::try_from(first_mcu).ok()?;
        let start = DecoderPosition::at_bit(own.bytes, skipped_bits, mcu_index, dc_values, header)?;
        let len = self.end_on_medium().checked_sub(own.start)?;
        let mut file = BitWriter::after_header(header_bytes);
        file.push_grey(header, &DecoderPosition::default(), mcu_index, dc_values)?;
        file.copy_between(own.bytes, &start, &self.mcus.end_position().rebased(len));
        let raster = Raster::decode(&file.finish(), header)?;
        Some(raster.without_mcus(slice::from_ref(&(0..first_mcu))))
    }
}

/// The first restart marker in `bytes`, and the place of a decoder that is let in at it.
fn first_restart(bytes: &[u8], header: &JpegHeader) -> Option<(usize, DecoderPosition)> {
    let is_restart = |pair: &[u8]| pair[0] == 0xFF && (jpeg::RST0..=jpeg::RST7).contains(&pair[1]);
    let at = bytes.windows(2).position(is_restart)?;
    let intervals = u32::from(bytes[at + 1] - jpeg::RST0) + 1;
    let mcu_index = intervals * u32::from(header.restart_interval());
    let start = DecoderPosition::at_bit(&bytes[at..], 0, mcu_index, DcValues::default(), header)?;
    Some((at, start))
}

/// Data of the medium that a decoder goes through without a fault, and where the clusters of
/// that end.
pub(super) struct DecodableRange<'a> {
    pub(super) range: Range<u64>,
    pub(super) ends_image: bool,
    pub(super) grids: &'a ClusterGrids,
}

/// Where the last piece of some data begins, and what is kept of it.
pub(super) struct LastPiece<T> {
    pub(super) start: u64,
    pub(super) piece: Option<T>,
}

impl DecodableRange<'_> {
    /// Takes the data apart from its end on.
    ///
    /// `last_piece` is asked of some bytes and of whether they are the end of an image. When
    /// nothing says what the last of them is, it is where that begins, and `None` when they are
    /// no data of an image. What lies in front of there comes next, as long as `read` gives any.
    pub(super) fn pieces_backwards<S, T>(
        self,
        search: &mut S,
        read: impl Fn(&mut S, Range<u64>) -> Option<Vec<u8>>,
        last_piece: impl Fn(&mut S, MediumBytes<'_>, bool) -> Option<LastPiece<T>>,
    ) -> Vec<T> {
        let Range { start, mut end } = self.range;
        let mut ends_image = self.ends_image;
        let mut pieces = Vec::new();
        loop {
            // What the decoder got to in front of a fault is something else's from the last
            // end of a cluster on.
            if !ends_image {
                end = last_cluster_end(self.grids, end);
            }
            let from = start.max(end.saturating_sub(MAX_PIECE_BYTES));
            let Some(bytes) = (from < end).then(|| read(search, from..end)).flatten() else {
                return pieces;
            };
            let written = last_written_range(from, &bytes);
            let rest_end = if written.end < bytes.len() {
                from + written.end as u64
            } else {
                let start = from + written.start as u64;
                let bytes = &bytes[written];
                let last = last_piece(search, MediumBytes { start, bytes }, ends_image);
                let last = last.unwrap_or(LastPiece { start, piece: None });
                pieces.extend(last.piece);
                last.start
            };
            ends_image = false;
            // Nothing is looked at twice.
            end = rest_end.min(end - 1);
        }
    }
}

/// Where data ends that goes on as something else's up to the byte `at` of the medium: at the
/// last end of a cluster in front of there.
///
/// Clusters of two volumes can end a sector apart, and nothing tells those two ends from each
/// other. So it is the first one near there.
fn last_cluster_end(grids: &ClusterGrids, at: u64) -> u64 {
    let last = grids.floor(at);
    let ends = iter::successors(Some(last), |end| Some(grids.floor(end.checked_sub(1)?)));
    let near = ends.take_while(|end| last - end < MAX_SYNC_BYTES);
    near.last().unwrap_or(last)
}

/// The last of `bytes`, which lie at `start` of the medium, that have no sector of zeroes
/// among them. A decoder goes on through one, but no image has it in its data.
fn last_written_range(start: u64, bytes: &[u8]) -> Range<usize> {
    let first = usize::try_from(bytes_to_next_sector(start)).unwrap_or(0);
    let sectors = bytes.get(first..).unwrap_or_default();
    let (sectors, rest) = sectors.as_chunks::<SECTOR_BYTES>();
    let is_zero = |sector: &[u8; SECTOR_BYTES]| sector.iter().all(|byte| *byte == 0);
    let end_of = |sectors: usize| first + sectors * SECTOR_BYTES;
    let (written, end) = if rest.iter().any(|byte| *byte != 0) {
        (sectors.len(), bytes.len())
    } else {
        let last = sectors.iter().rposition(|sector| !is_zero(sector));
        let written = last.map_or(0, |last| last + 1);
        (written, end_of(written).min(bytes.len()))
    };
    let blank = sectors[..written].iter().rposition(is_zero);
    blank.map_or(0, |blank| end_of(blank + 1))..end
}

/// The end of a cluster at which data may begin to be a photograph's.
pub(super) struct PieceBoundary {
    /// Which byte of the data it is.
    offset: usize,
    /// MCUs behind it.
    pub(super) mcus_behind: usize,
    /// How much the pixels speak against going on there.
    pub(super) discontinuity: f32,
}

impl PieceBoundary {
    /// Those in `tail`, from the last one on at which something else ends.
    ///
    /// The last MCU of `tail` is the one in front of the MCU `end` of a picture as wide as
    /// `photograph`, and `raster` shows it there.
    pub(super) fn find_all(
        photograph: &Photograph,
        tail: &DecodedTail<'_>,
        raster: &Raster,
        end: usize,
    ) -> Option<Vec<Self>> {
        let (mcus, start) = (&tail.mcus, tail.start_on_medium()?);
        let mut boundaries: Vec<Self> = cluster_ends(photograph.grids(), tail)?
            .map(|(offset, mcus_behind)| Self {
                offset,
                mcus_behind,
                discontinuity: raster.discontinuity(end - mcus_behind..end),
            })
            .collect();
        // What was entered anywhere but at the beginning of a cluster begins with other
        // data as a rule, which decodes for some sectors by chance. In an image with
        // markers it is entered at the first of them.
        let is_at_cluster = start - photograph.grids().floor(start) < MAX_SYNC_BYTES
            || photograph.header().restart_interval() > 0;
        if !is_at_cluster && boundaries.len() > 1 && !Self::is_seamless(&boundaries, 1) {
            boundaries.drain(..1);
        }
        // Where the picture is torn something else ends.
        let last = boundaries.iter().rposition(|boundary| {
            let first = mcus.len() - boundary.mcus_behind;
            join::is_discontinuous(boundary.discontinuity, || {
                photograph.row_evidence(&mcus.samples, first)
            })
        });
        if let Some(last) = last {
            boundaries.drain(..last);
        }
        Some(boundaries)
    }

    /// Whether the picture goes on at the one of `boundaries` at `index`.
    ///
    /// The pixels say less than nothing at any end of a cluster within a picture, and
    /// more so where it has more texture. So they are held against what they say at the
    /// next few.
    pub(super) fn is_seamless(boundaries: &[Self], index: usize) -> bool {
        /// The share of it that they say where the picture goes on, at the least. They
        /// do so at 97 of 100 ends of clusters within a photograph, and did at one of
        /// 198 borders with data of another photograph in front of them. That one lay in
        /// a plain picture.
        const MIN_SHARE: f32 = 0.3;
        const COMPARED: usize = 4;

        let next = boundaries.iter().skip(index + 1).take(COMPARED);
        let mut next: Vec<f32> = next.map(|boundary| boundary.discontinuity).collect();
        let usual = median(&mut next).min(0.0);
        (boundaries.get(index)).is_some_and(|own| own.discontinuity < MIN_SHARE * usual)
    }

    /// Whether the row above tells nothing for the one below it, among `mcus` of which there
    /// are a whole row in front of it.
    ///
    /// Where a plain picture meets another one the pixels say nothing. But the lines at
    /// which its rows touch do so for each of them.
    pub(super) fn lacks_row_evidence(&self, photograph: &Photograph, mcus: &DecodedMcus) -> bool {
        let evidence = row_evidence_at(photograph, mcus, self.mcus_behind);
        evidence.is_some_and(|evidence| evidence < MIN_INNER_ROW_EVIDENCE)
    }

    /// The MCUs of `tail` from the first of its `boundaries` on, decoded with `header`, and
    /// where on the medium their data begins.
    pub(super) fn decode_piece<'a>(
        boundaries: &[Self],
        header: &JpegHeader,
        tail: &DecodedTail<'a>,
        scratch: &mut Scratch,
    ) -> Option<(u64, DecodedTail<'a>)> {
        let offset = Self::piece_start(boundaries)?;
        // Behind a boundary the first MCUs are garbled, until the decoder is in step.
        let piece = DecodedTail::decode(header, tail.data, offset, tail.ends_image, scratch)?;
        let start = tail.data.start.saturating_add(offset as u64);
        Some((start.min(piece.start_on_medium()?), piece))
    }

    /// The byte from which on data is a photograph's when the first of `boundaries` is the
    /// one where that begins.
    ///
    /// Clusters of two volumes can end a sector apart, and nothing tells those two ends
    /// from each other. So it is the last one near there.
    pub(super) fn piece_start(boundaries: &[Self]) -> Option<usize> {
        let first = boundaries.first()?.offset;
        let offsets = boundaries.iter().map(|boundary| boundary.offset);
        (offsets.take_while(|offset| ((offset - first) as u64) < MAX_SYNC_BYTES)).last()
    }
}

/// The ends of clusters in `tail`, from the last one in front of its MCUs on: which byte of the
/// data each is, and how many MCUs come behind it.
fn cluster_ends<'t>(
    grids: &'t ClusterGrids,
    tail: &'t DecodedTail<'_>,
) -> Option<impl Iterator<Item = (usize, usize)> + use<'t>> {
    let first = grids.floor(tail.start_on_medium()?);
    let ends = iter::successors(Some(first), |end| Some(grids.next(*end)))
        .map_while(|end| usize::try_from(end.saturating_sub(tail.data.start)).ok())
        .map(|offset| {
            let decoded = offset.saturating_sub(tail.sync_offset);
            (offset, tail.mcus.count_behind(decoded))
        });
    Some(ends.take_while(|(_, mcus_behind)| *mcus_behind > 0))
}

/// Where on the medium the picture begins that the last `count` MCUs of `tail` are of, when
/// they go on from those in front of them. `None` when the row above does not say it.
///
/// That is the last end of a cluster in front of them at which this row tells nothing.
pub(super) fn start_of_picture_with(
    photograph: &Photograph,
    tail: &DecodedTail<'_>,
    count: usize,
) -> Option<u64> {
    let evidence_at = |mcus_behind| row_evidence_at(photograph, &tail.mcus, mcus_behind);
    evidence_at(count).filter(|evidence| *evidence >= MIN_SURE_ROW_EVIDENCE)?;
    let ends: Vec<(usize, usize)> = cluster_ends(photograph.grids(), tail)?
        .take_while(|(_, mcus_behind)| *mcus_behind > count)
        .collect();
    let first = ends.iter().rfind(|(_, mcus_behind)| {
        evidence_at(*mcus_behind).is_none_or(|evidence| evidence < MIN_INNER_ROW_EVIDENCE)
    });
    let offset = first.map_or_else(|| tail.offset_of_mcu(0), |(offset, _)| *offset);
    Some(tail.data.start + offset as u64)
}

/// How much the row above tells for the picture that `mcus` show to go on with the last
/// `mcus_behind` of them. `None` when those in front are less than a row, or when these are
/// too few.
fn row_evidence_at(photograph: &Photograph, mcus: &DecodedMcus, mcus_behind: usize) -> Option<f32> {
    /// Rows in front that say how much one tells of the next. All of them say the same.
    const ROWS_BEFORE: usize = 4;

    let mcus_per_row = photograph.mcus_per_row();
    let first = mcus.len().saturating_sub(mcus_behind);
    if first < mcus_per_row || mcus.len() < first + EDGE_WINDOW_MCUS {
        return None;
    }
    let before = first.min(ROWS_BEFORE * mcus_per_row);
    Some(photograph.row_evidence(&mcus.samples[first - before..], before))
}

/// How many MCUs a row of the picture has that the last of `samples` show: at the most
/// `max_mcus_per_row`. `None` when nothing says it.
///
/// The first line of an MCU goes on from the last line of the one above it, and that is as
/// many MCUs before. With any other width it goes on from it no better than it does from
/// its own.
///
/// The last twentieth of a photograph said it right for all of 94 cameras, and with the
/// quantizers of another one in all of 264 cases.
pub(super) fn detect_mcus_per_row(samples: &[McuSample], max_mcus_per_row: usize) -> Option<usize> {
    /// MCUs that are asked at first. They double.
    const FIRST_SAMPLES: usize = 512;

    let lines = EdgeLines::of(&samples[samples.len().saturating_sub(MAX_WIDTH_SAMPLES)..]);
    let mut count = FIRST_SAMPLES;
    loop {
        let windows = (count / EDGE_WINDOW_MCUS).min(lines.own_distances.len());
        let width = lines.clearest_width(windows, max_mcus_per_row);
        if width.is_some() {
            return width;
        }
        if windows * EDGE_WINDOW_MCUS < count || count >= MAX_WIDTH_SAMPLES {
            return None;
        }
        count *= 2;
    }
}

/// Which of `samples` show a picture with so many MCUs in a row, the last ones that do, and
/// how much they tell for it.
///
/// Data of another width, or that was written with other tables, tells against it wherever
/// it has any detail.
pub(super) fn find_picture(samples: &[McuSample], mcus_per_row: usize) -> (Range<usize>, f32) {
    /// How much a window of a picture tells against its width at the most, on the whole.
    const MAX_COUNTEREVIDENCE: f32 = 16.0;
    /// How much has to tell against it for the picture to end: what a row of others does.
    const MIN_FALL_BEHIND_PICTURE: f32 = 100.0;

    let lines = EdgeLines::of(samples);
    let evidence = lines.width_evidence(mcus_per_row);
    let window_count = evidence.len();
    let (mut sum, mut from) = (0.0_f32, 0);
    let (mut highest, mut windows) = (0.0, 0..0);
    for (window, evidence) in evidence.enumerate() {
        if sum <= 0.0 {
            (sum, from) = (0.0, window);
        }
        sum += evidence + MAX_COUNTEREVIDENCE;
        if sum > highest {
            (highest, windows) = (sum, from..window + 1);
        } else if highest > MIN_FALL_BEHIND_PICTURE && sum < highest - MIN_FALL_BEHIND_PICTURE {
            break;
        }
    }
    let end = samples.len() - windows.start * EDGE_WINDOW_MCUS;
    // The first row has none above it to be held against.
    let first = if windows.end == window_count {
        0
    } else {
        samples.len() - windows.end * EDGE_WINDOW_MCUS
    };
    (first..end, highest)
}

/// How much the lines tell for `below` to go on from `above` when so many MCUs are `missing`
/// between the two, and by how much the levels of the first have to be raised for that. `None`
/// when none of them lies under one of the others.
pub(super) fn continuation_evidence(
    above: &[McuSample],
    below: &[McuSample],
    mcus_per_row: usize,
    missing: usize,
) -> Option<(f32, Level)> {
    let touching = above.get((above.len() + missing).checked_sub(mcus_per_row)?..)?;
    let pairs: Vec<(RowLevel, &McuSample)> = (touching.iter())
        .map(|sample| sample.edge_rows.bottom)
        .zip(below)
        .collect();
    if pairs.is_empty() {
        return None;
    }
    let differences = |halves: fn(&RowLevel) -> [f32; 2]| -> Vec<[f32; 2]> {
        let pairs = pairs.iter();
        let pairs = pairs.map(|(bottom, sample)| (halves(bottom), halves(&sample.edge_rows.top)));
        pairs
            .map(|(bottom, top)| [bottom[0] - top[0], bottom[1] - top[1]])
            .collect()
    };
    let brightness = median(differences(|row| row.brightness).as_flattened_mut());
    let colors = differences(|row| row.color);
    let color = |index: usize| {
        let mut differences: Vec<f32> = colors.iter().map(|color| color[index]).collect();
        median(&mut differences)
    };

    let mut evidence = 0.0;
    for pairs in pairs.chunks(EDGE_WINDOW_MCUS) {
        let pairs = pairs.iter();
        let top = pairs
            .clone()
            .map(|(_, sample)| sample.edge_rows.top.brightness);
        let level = pairs.clone().map(|(_, sample)| [sample.level[0]; 2]);
        let bottom = pairs.map(|(bottom, _)| bottom.brightness.map(|half| half - brightness));
        let [top, level, bottom]: [Vec<[f32; 2]>; 3] =
            [top.collect(), level.collect(), bottom.collect()];
        evidence += robust_distance(&top, &level) - robust_distance(&top, &bottom);
    }
    Some((0.5 * evidence, [brightness, color(0), color(1)]))
}

/// The lines at which MCUs touch those above and below them, each in two halves.
struct EdgeLines {
    top: Vec<[f32; 2]>,
    bottom: Vec<[f32; 2]>,
    /// For each window, from the last one on, how far the first lines of its MCUs are from
    /// the levels of these.
    own_distances: Vec<f32>,
}

impl EdgeLines {
    fn of(samples: &[McuSample]) -> Self {
        let rows = samples.iter().map(|sample| sample.edge_rows);
        let top: Vec<[f32; 2]> = rows.clone().map(|rows| rows.top.brightness).collect();
        let levels: Vec<[f32; 2]> = samples.iter().map(|sample| [sample.level[0]; 2]).collect();
        let windows = top.rchunks_exact(EDGE_WINDOW_MCUS);
        let windows = windows.zip(levels.rchunks_exact(EDGE_WINDOW_MCUS));
        Self {
            own_distances: windows
                .map(|(top, levels)| robust_distance(top, levels))
                .collect(),
            bottom: rows.map(|rows| rows.bottom.brightness).collect(),
            top,
        }
    }

    /// The width that the last `windows` tell the most for, when they do so clearly.
    fn clearest_width(&self, windows: usize, max_mcus_per_row: usize) -> Option<usize> {
        /// The narrowest picture, and how much more than any other width the right one tells.
        const MIN_MCUS_PER_ROW: usize = 8;
        const MIN_MARGIN: f32 = 20.0;

        let widest = max_mcus_per_row.min(windows * EDGE_WINDOW_MCUS / 2);
        let (mut best, mut second) = ((0.0, None), 0.0);
        for mcus_per_row in MIN_MCUS_PER_ROW..=widest {
            // Data that is of no such picture tells against every width.
            let evidence = self.width_evidence(mcus_per_row).take(windows);
            let evidence: f32 = evidence.map(|evidence| evidence.max(0.0)).sum();
            if evidence > best.0 {
                second = best.0;
                best = (evidence, Some(mcus_per_row));
            } else if evidence > second {
                second = evidence;
            }
        }
        best.1.filter(|_| best.0 >= second + MIN_MARGIN)
    }

    /// How much each window tells for a picture with so many MCUs in a row, from the last
    /// one on: by how much better the first line of an MCU goes on from the one so many
    /// before it than from the level of its own.
    fn width_evidence(&self, mcus_per_row: usize) -> impl ExactSizeIterator<Item = f32> {
        let above = &self.bottom[..self.bottom.len().saturating_sub(mcus_per_row)];
        let windows = self.top.rchunks_exact(EDGE_WINDOW_MCUS);
        let windows = windows.zip(above.rchunks_exact(EDGE_WINDOW_MCUS));
        (windows.zip(&self.own_distances))
            .map(|((top, above), own)| 0.5 * (own - robust_distance(top, above)))
    }
}

/// How far each of `lines`, those of a window, is from the one of `others` at the same place,
/// all together: the logarithms of a distribution that has some far off.
fn robust_distance(lines: &[[f32; 2]], others: &[[f32; 2]]) -> f32 {
    /// What a distance that is larger is taken for, so that a product of eight is a number.
    const MAX_DISTANCE: f32 = 1.0e4;

    // One logarithm of a product takes the time of many products.
    let mut products = [1.0_f32; 8];
    for (lines, others) in lines.chunks(4).zip(others.chunks(4)) {
        let pairs = lines.as_flattened().iter().zip(others.as_flattened());
        for (product, (line, other)) in products.iter_mut().zip(pairs) {
            let difference = line - other;
            *product *= 1.0 + (difference * difference / EDGE_SCALE_SQUARED).min(MAX_DISTANCE);
        }
    }
    products.iter().map(|product| product.ln()).sum()
}
