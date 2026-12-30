//! Makes a file of the parts of a photograph, with grey where some of it is gone.
//!
//! The data of a JPEG says of each block by how much it is brighter than the one
//! before. So a part from the middle can stand behind any other, once what comes in
//! front of it leads up to where it begins. [`compose`] writes that: every bit of
//! the data as the medium has it, and plain grey for what is gone.
//!
//! Such a part begins at any bit of a byte. `Entered` is data of which it is known where
//! its first whole unit does.

use std::io::Cursor;
use std::ops::{ControlFlow, Range};

use super::entropy::{self, DcRanges, DcValues, DecoderPosition, JpegHeader, ScanSource, ScanStop};
use super::evidence::{McuSample, to_f32, to_usize};
use super::join::MAX_UNITS;
use super::raster::Raster;
use super::{Cost, SECTOR_BYTES, Scratch, Verdict, jpeg, raster};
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
    pub(super) beginning: u64,
    /// Units of the picture that are gone.
    pub(super) missing: Vec<Range<usize>>,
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
    lent: Option<&[u8]>,
    data: &[u8],
    extents: &[ByteRange],
    rests: &[ResumePoint],
    scratch: &mut Scratch,
) -> Option<Composed> {
    let own = lent.unwrap_or(data);
    let (src, end) = (&mut Cursor::new(own), own.len() as u64);
    let (header, first) = JpegHeader::read(src, ByteOffset::new(0), end, scratch).ok()??;
    let interval = u32::from(header.restart_interval());
    if to_usize(header.mcu_count()) > MAX_UNITS {
        return None;
    }
    let mut file = BitWriter::behind(own.get(..usize::try_from(first.byte_offset()).ok()?)?);
    let mut missing: Vec<Range<u32>> = Vec::new();
    let mut last = first;
    let mut beginning = 0;
    for part in usize::from(lent.is_some())..=rests.len() {
        let rest = part.checked_sub(1).map(|rest| rests[rest]);
        let extent = rest.map_or(Some(0), |rest| usize::try_from(rest.extent).ok())?;
        let next = match rests.get(part) {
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
                let is_behind = last.mcu_index() < rest.unit || lent.is_some() && rest.unit == 0;
                let is_behind = is_behind && rest.unit < header.mcu_count();
                // Behind a marker the data begins anew, and nowhere else can it be
                // entered in an image that has them.
                let is_whole = rest.skipped_bits == 0 && rest.unit.is_multiple_of(interval.max(1));
                if !is_behind || interval > 0 && !is_whole {
                    return None;
                }
                if last.mcu_index() < rest.unit {
                    missing.push(last.mcu_index()..rest.unit);
                }
                file.fill(&header, &last, rest.unit, rest.dc_values)?;
                let ResumePoint {
                    skipped_bits: skipped,
                    unit,
                    dc_values,
                    ..
                } = rest;
                DecoderPosition::at_bit(part, skipped, unit, dc_values, &header)?
            }
        };
        let medium_at = extents.get(extent)?.start.get();
        last = Units::read(part, &header, from, medium_at, scratch)?.last();
        file.copy(part, &from, &last);
        if rest.is_none() {
            beginning = last.byte_offset();
        }
    }
    if last.mcu_index() < header.mcu_count() {
        missing.push(last.mcu_index()..header.mcu_count());
        file.fill(&header, &last, header.mcu_count(), DcValues::default())?;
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
        beginning,
        missing: missing
            .into_iter()
            .map(|units| to_usize(units.start)..to_usize(units.end))
            .collect(),
    })
}

/// Rows of units that say how many bytes one takes beside them.
const RATED_ROWS: usize = 4;

/// Units that were decoded one after the other from bytes in memory.
#[derive(Clone)]
pub(super) struct Units {
    pub(super) looks: Vec<McuSample>,
    pub(super) spreads: Vec<DcRanges>,
    /// The place in front of the first, and the one behind each.
    places: Vec<DecoderPosition>,
    stop: ScanStop,
    /// The first byte that was not read.
    end: u64,
}

impl Units {
    /// None yet, in front of the place `from`.
    pub(super) fn none(from: DecoderPosition) -> Self {
        Self {
            looks: Vec::new(),
            spreads: Vec::new(),
            places: vec![from],
            stop: ScanStop::Broke,
            end: from.byte_offset(),
        }
    }

    /// Decodes `bytes`, which lie at `medium_at` of the medium, from the place
    /// `from` on.
    pub(super) fn read(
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
        let mut units = Self::none(from);
        let source = ScanSource {
            src: &mut Cursor::new(bytes),
            header,
            limit: bytes.len() as u64,
            scratch,
        };
        let outcome = source.follow(from, sector_at, |unit| {
            let behind = unit.next.rebased(into + unit.next.byte_offset());
            let is_at_marker = interval > 0 && behind.mcu_index().is_multiple_of(interval);
            units.places.push(if is_at_marker {
                behind.byte_aligned()
            } else {
                behind
            });
            units.spreads.push(unit.dc_ranges);
            units.looks.push(McuSample {
                level: level(&unit.dc_sums),
                edge_rows: unit.edge_rows,
            });
            if units.looks.len() < MAX_UNITS || unit.next.mcu_index() == header.mcu_count() {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        });
        let outcome = outcome.ok()?;
        (units.stop, units.end) = (outcome.stop, into + outcome.end.get());
        Some(units)
    }

    pub(super) fn len(&self) -> usize {
        self.looks.len()
    }

    /// The place in front of the first one.
    pub(super) fn first(&self) -> DecoderPosition {
        self.places[0]
    }

    /// The place behind the last one.
    pub(super) fn last(&self) -> DecoderPosition {
        self.places[self.len()]
    }

    /// Leaves the first `count` of them out.
    pub(super) fn cut(&mut self, count: usize) {
        self.looks.drain(..count);
        self.spreads.drain(..count);
        self.places.drain(..count);
    }

    /// How many of them end behind the byte `at`.
    pub(super) fn behind(&self, at: usize) -> usize {
        let is_before = |end: &DecoderPosition| end.bit_offset() <= at as u64 * 8;
        self.len() - self.places[1..].partition_point(is_before)
    }

    /// Bytes to a unit in the first rows of a picture that has so many `across`.
    pub(super) fn first_rate(&self, across: usize) -> Option<f32> {
        self.rate(0..RATED_ROWS * across)
    }

    /// The same in its last rows.
    pub(super) fn last_rate(&self, across: usize) -> Option<f32> {
        self.rate(self.len().saturating_sub(RATED_ROWS * across)..self.len())
    }

    /// Bytes to a unit over those in `units`, as many as there are.
    fn rate(&self, units: Range<usize>) -> Option<f32> {
        let units = units.start..units.end.min(self.len());
        let bits =
            self.places.get(units.end)?.bit_offset() - self.places.get(units.start)?.bit_offset();
        let bytes = to_f32(usize::try_from(bits / 8).ok()?);
        (!units.is_empty()).then(|| bytes / to_f32(units.len()))
    }
}

/// Data that was entered somewhere, and the units that it has from there to its end.
#[derive(Clone)]
pub(super) struct Entered<'a> {
    /// Where on the medium the bytes lie.
    pub(super) start: u64,
    pub(super) bytes: &'a [u8],
    /// Which byte of these the places of the units are counted from.
    pub(super) from: usize,
    pub(super) units: Units,
}

impl<'a> Entered<'a> {
    /// Decodes `bytes`, which lie at `start` of the medium, to their end, from the
    /// first place behind the byte `at` on from which that can be done. An image ends
    /// there when they say `is_end`.
    pub(super) fn up_to_the_end(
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
            let units = Units::read(&bytes[from..], &any, place, medium_at, scratch)?;
            let end = from.checked_add(usize::try_from(units.end).ok()?)?;
            if end == bytes.len() && (units.stop == ScanStop::Short) == is_end {
                return Some(Self {
                    start,
                    bytes,
                    from,
                    units,
                });
            }
            // What does not go up to the end lies in front of the fault, or it was
            // entered at a wrong place.
            at = at.max(end.saturating_sub(SECTOR_BYTES - 1));
        }
        None
    }

    /// The byte behind the one in which the unit `index` of these begins.
    pub(super) fn begin_of(&self, index: usize) -> usize {
        let place = self.units.places[index].byte_offset();
        self.from + usize::try_from(place).unwrap_or(usize::MAX)
    }

    /// The last `most` of the units, decoded with `header`.
    pub(super) fn last_units(
        &self,
        most: usize,
        header: &JpegHeader,
        scratch: &mut Scratch,
    ) -> Option<Units> {
        let first = self.units.places[self.units.len().saturating_sub(most)];
        let medium_at = self.start + self.from as u64;
        Units::read(
            self.bytes.get(self.from..)?,
            header,
            first,
            medium_at,
            scratch,
        )
    }

    /// Decodes all of them again with `header`, as data of any image of its coding.
    pub(super) fn read_again(&mut self, header: &JpegHeader, scratch: &mut Scratch) -> Option<()> {
        let any = header.without_limits();
        self.units = self.last_units(usize::MAX, &any, scratch)?;
        Some(())
    }

    /// Which byte the first of the units begins in, and how many bits of it lie in front
    /// of them.
    pub(super) fn begins(&self) -> Option<(usize, u8)> {
        let place = self.units.first();
        let at = self.from + usize::try_from(place.byte_offset()).ok()?;
        if place.buffered_bits() == 0 {
            return Some((at, 0));
        }
        let (at, _) = last_data_byte(self.bytes, at)?;
        Some((at, u8::try_from(8 - place.buffered_bits()).ok()?))
    }

    /// The same as a place of the medium.
    pub(super) fn begins_at(&self) -> Option<u64> {
        Some(self.start + self.begins()?.0 as u64)
    }

    /// Where on the medium the last of the units ends.
    pub(super) fn ends_at(&self) -> u64 {
        self.start + self.from as u64 + self.units.last().byte_offset()
    }

    /// The picture that the units show alone when they go on from `values` and the first
    /// of them is unit `first`: behind the first `known` bytes of an image with `header`,
    /// and grey in front of them.
    pub(super) fn alone(
        &self,
        known: &[u8],
        header: &JpegHeader,
        first: usize,
        values: DcValues,
    ) -> Option<Raster> {
        let (at, skipped) = self.begins()?;
        let (bytes, last) = (self.bytes.get(at..)?, self.units.last());
        let unit = u32::try_from(first).ok()?;
        let place = DecoderPosition::at_bit(bytes, skipped, unit, values, header)?;

        let data = DecoderPosition::at_bit(known, 0, 0, DcValues::default(), header)?;
        let mut file = BitWriter::behind(known);
        file.fill(header, &data, unit, values)?;
        let last_at = (self.from as u64 + last.byte_offset()).checked_sub(at as u64)?;
        file.copy(bytes, &place, &last.rebased(last_at));
        let raster = Raster::decode(&file.finish(), header)?;
        Some(raster.without_mcus(std::slice::from_ref(&(0..first))))
    }
}

/// Writes entropy-coded data bit by bit. Source: T.81 §F.1.2.3, for the byte that
/// follows each `0xFF`.
struct BitWriter {
    out: Vec<u8>,
    /// Bits that do not fill a byte yet, the last ones of it.
    held: u32,
    bits: u32,
}

impl BitWriter {
    /// Goes on behind the bytes of a header.
    fn behind(header: &[u8]) -> Self {
        Self {
            out: header.to_vec(),
            held: 0,
            bits: 0,
        }
    }

    /// Writes the last `bits` of `value`, 16 at the most.
    fn push(&mut self, value: u32, bits: u32) {
        debug_assert!(bits <= 16, "{bits} bits do not fit beside those held");
        self.held = (self.held << bits) | (value & ((1 << bits) - 1));
        self.bits += bits;
        while self.bits >= 8 {
            self.bits -= 8;
            #[expect(clippy::cast_possible_truncation, reason = "one byte of them is taken")]
            let byte = (self.held >> self.bits) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00);
            }
        }
        self.held &= (1 << self.bits) - 1;
    }

    /// Fills the last byte with ones, as T.81 §F.1.2.3 has it.
    fn align(&mut self) {
        if self.bits > 0 {
            let left = 8 - self.bits;
            self.push(u32::MAX, left);
        }
    }

    fn marker(&mut self, code: u8) {
        self.align();
        self.out.extend([0xFF, code]);
    }

    /// Copies the data of `bytes` between two places of it.
    fn copy(&mut self, bytes: &[u8], from: &DecoderPosition, to: &DecoderPosition) {
        let place =
            |place: &DecoderPosition| usize::try_from(place.byte_offset()).unwrap_or(usize::MAX);
        let (mut at, end) = (place(from), place(to));
        if from.buffered_bits() > 0 {
            let byte = last_data_byte(bytes, at).map_or(0, |(_, byte)| u32::from(byte));
            if at == end {
                // Both lie in one byte.
                let bits = from.buffered_bits() - to.buffered_bits();
                self.push(byte >> to.buffered_bits(), bits);
                return;
            }
            self.push(byte, from.buffered_bits());
        }
        // The last byte that is not all of it.
        let part = last_data_byte(bytes, end).filter(|_| to.buffered_bits() > 0 && end > at);
        let whole = part.map_or(end, |(at, _)| at);
        if self.bits == 0 {
            self.out.extend(bytes.get(at..whole).unwrap_or_default());
        } else {
            while let Some(byte) = bytes.get(at..whole).and_then(<[u8]>::first) {
                self.push(u32::from(*byte), 8);
                at += 1 + usize::from(*byte == 0xFF);
            }
        }
        if let Some((_, byte)) = part {
            self.push(
                u32::from(byte) >> to.buffered_bits(),
                8 - to.buffered_bits(),
            );
        }
    }

    /// Writes plain grey from the place `from` up to `unit`, the last of it so that the
    /// data there can go on from `values`.
    fn fill(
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
                self.marker(jpeg::RST0 + number);
                last = DcValues::default();
            }
            let goal = if unit - at <= lead {
                values
            } else {
                DcValues::default()
            };
            header.encode_flat_mcu(&mut last, &goal, |value, bits| self.push(value, bits))?;
        }
        if interval > 0 {
            // The marker is the first of what follows.
            self.align();
            return Some(());
        }
        (last == values).then_some(())
    }

    fn finish(mut self) -> Vec<u8> {
        self.marker(jpeg::EOI);
        self.out
    }
}

/// The byte of data that ends in front of `at`, and where it begins: one byte before,
/// or two when it is an `0xFF`.
fn last_data_byte(bytes: &[u8], at: usize) -> Option<(usize, u8)> {
    let before = bytes.get(..at)?;
    match before {
        [.., 0xFF, 0x00] => Some((at - 2, 0xFF)),
        [.., byte] => Some((at - 1, *byte)),
        [] => None,
    }
}
