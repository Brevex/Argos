//! Decoding of a JPEG's entropy-coded data, MCU by MCU: what tells whether bytes
//! are an image.
//!
//! Walking the segments does not tell it. Bytes without an `0xFF` pass for
//! picture data. After one, about a quarter of the byte values make the walk
//! skip a segment whose length it read from the unknown bytes themselves, up to
//! 65,533 of them. Decoding the picture data settles it:
//!
//! - **Complete** means that every MCU the frame requires decoded, and that
//!   `EOI` came next. Nothing else counts.
//! - **Progress** is MCUs decoded. Garbage meets a code that is in no Huffman
//!   table within a few bytes, so luck cannot inflate it.
//! - **Position** is the exact byte the decoder stopped on, where a fragment is
//!   cut.
//! - **Geometry** maps an MCU to a row of pixels, so that a join can be judged
//!   by the picture there.
//! - **Level** is how bright an MCU is and of what colour, on the whole. Its
//!   blocks begin with these values, so nothing has to be transformed for them.
//! - **Edges** are how bright its first and its last line of pixels are. Seven
//!   more coefficients of a block say that. Two lines that touch are alike where
//!   whole MCUs are not, so they tell best whether a row belongs under another.
//!
//! All other coefficients are decoded and dropped. The frames it knows are the
//! baseline and extended sequential Huffman ones (`SOF0`, `SOF1`) that have all
//! their components in one scan. Any other is [`ScanStop::Unsupported`] and is
//! not reassembled, because nothing here could check it.
//!
//! A decoder can go on from any place between two MCUs ([`ScanSource::follow`]), and one
//! that knows none can be let in anywhere ([`ScanSource::decode_from_unknown_offset`]).

use std::io::{self, Read, Seek};
use std::iter;
use std::ops::{ControlFlow, Range, RangeInclusive};

use super::{ByteReader, SECTOR_BYTES, Scratch, jpeg};
use crate::finding::{ByteOffset, MediumError};

/// Components a frame may declare: one for greyscale, three for colour and four
/// for CMYK. T.81 allows 255, and nothing in use has them.
const MAX_COMPONENTS: usize = 4;

/// Huffman table slots per class. Source: T.81 §B.2.4.2 — four DC, four AC.
const MAX_TABLES: usize = 4;

/// Coefficients in one 8x8 block. Source: T.81 §A.3.
const BLOCK_COEFFICIENTS: usize = 64;

/// Samples along one edge of a block. Source: T.81 §A.3.
const BLOCK_SAMPLES: u32 = 8;

/// The most bits a DC difference may take, which its category says. Source: T.81
/// §F.1.2.1.
const MAX_DC_CATEGORY: u8 = 15;

/// Longest Huffman code. Source: T.81 §B.2.4.2 — code lengths run 1..=16.
const MAX_CODE_BITS: usize = 16;

/// Sampling factors a component may have. Source: T.81 §B.2.2.
const SAMPLING_FACTORS: RangeInclusive<u16> = 1..=4;

/// Samples of a block over which its DC coefficient is spread: eight times it
/// is their sum over eight. Source: T.81 §A.3.3.
const DC_SCALE: f32 = 8.0;

/// The level of a component whose DC values are zero. Source: T.81 §A.3.1.
pub const MID_LEVEL: f32 = 128.0;

/// Where the coefficients of a block lie that change from line to line and not
/// along a line, the slowest first. Source: T.81 §A.3.6, the zig-zag order.
const VERTICAL_COEFFICIENTS: [usize; 8] = [0, 2, 3, 9, 10, 20, 21, 35];

/// How much one of them adds to the first line of a block, before it is
/// multiplied by its quantizer: `cos(v π / 16) / (4 √2)`, and for the DC
/// coefficient the share that every line has. Those of the odd ones are taken
/// from the last line. Source: T.81 §A.3.3.
const ROW_WEIGHTS: RowWeights = [
    0.125, 0.173_380, 0.163_320, 0.146_984, 0.125, 0.098_211, 0.067_650, 0.034_488,
];

/// What those that change from line to line are usually divided by, in parts of
/// what the first of them is: for brightness, and for the colours. Source: T.81
/// §K.1, the tables that most encoders scale.
const TYPICAL_QUANTIZER_RATIOS: [RowWeights; 2] = [
    [0.0, 1.0, 1.167, 1.167, 1.5, 2.0, 4.083, 6.0],
    [0.0, 1.0, 1.333, 2.611, 5.5, 5.5, 5.5, 5.5],
];

/// A number for each of [`VERTICAL_COEFFICIENTS`].
type RowWeights = [f32; VERTICAL_COEFFICIENTS.len()];

/// What these are in one block, its DC value first.
type VerticalCoefficients = [i32; VERTICAL_COEFFICIENTS.len()];

/// How much further a DC coefficient may lie than that of a white block or a
/// black one: one level, for encoders that are not exact. In 189 photographs, 97
/// of them each of another camera, no unit was darker than black, and none was
/// brighter than white by more than a tenth of a level.
const DC_SLACK: i32 = 8;

/// Why an entropy scan stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanStop {
    /// Every MCU the frame requires decoded, and the stream reached `EOI`:
    /// these bytes are this image.
    Complete,
    /// The data stopped decoding as this frame's scan.
    Broke,
    /// The image ended before its last MCU. What decoded is data of an image,
    /// and lies at another place of it.
    Short,
    /// The image went on behind its last MCU, up to its end. What decoded has a
    /// part in it that belongs to something else.
    Long,
    /// Whoever followed the decoder had enough.
    StoppedByCaller,
    /// The frame is one this decoder does not know: progressive or arithmetic,
    /// with a scan for each component, or with tables that lie elsewhere.
    /// Nothing is claimed about it. The outcome ends where the data of its first
    /// scan begins.
    Unsupported,
}

/// What decoding a candidate's entropy-coded scan established.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanOutcome {
    /// MCUs decoded before stopping.
    pub mcus_decoded: u32,
    /// MCUs the frame header requires. Zero when no frame was parsed.
    pub mcus_required: u32,
    /// MCUs per row, for mapping an MCU index to a place in the picture.
    pub mcus_per_row: u32,
    /// Pixel rows one MCU spans.
    pub mcu_height: u32,
    /// Pixel columns one MCU spans.
    pub mcu_width: u32,
    /// Pixel width the frame header declares, zero when no frame was parsed.
    /// Known before any of the data is decoded, and so for an image that never
    /// completes.
    pub width: u32,
    /// Pixel height the frame header declares. Zero when no frame was parsed.
    pub height: u32,
    /// First byte past the last one the decoder consumed, those it read while
    /// failing included: where the stream stopped being this image.
    pub end: ByteOffset,
    /// First byte past the last whole MCU: where the picture itself stops. A
    /// part of an image ends here, or it would carry a tail of whatever
    /// followed it on the medium.
    pub last_mcu_end: ByteOffset,
    /// Why it stopped.
    pub stop: ScanStop,
    /// MCUs between the restart markers the frame declares, zero when it
    /// declares none.
    pub restart_interval: u16,
}

impl ScanOutcome {
    /// Whether the bytes decoded end to end as the frame they claim to be.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.stop == ScanStop::Complete
            && self.mcus_required > 0
            && self.mcus_decoded == self.mcus_required
    }

    /// An outcome describing a candidate nothing could be established about.
    fn without_mcus(end: u64, restart_interval: u16, stop: ScanStop) -> Self {
        Self {
            mcus_decoded: 0,
            mcus_required: 0,
            mcus_per_row: 0,
            mcu_height: 0,
            mcu_width: 0,
            width: 0,
            height: 0,
            end: ByteOffset::new(end),
            last_mcu_end: ByteOffset::new(end),
            stop,
            restart_interval,
        }
    }
}

/// Decodes the entropy-coded data of the JPEG at `start`.
///
/// Reads at most `limit - start` bytes. Corruption is no error: it is
/// [`ScanStop::Broke`], with how far the decoder got.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn scan<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<ScanOutcome, MediumError> {
    let payload = &mut scratch.payload;
    let mut bytes = ByteReader::new(src, start.get(), limit, &mut scratch.read_buffer);
    let segments = HeaderSegments::read(&mut bytes, payload)?;
    let restart_interval = segments.restart_interval;
    match segments.into_header(payload) {
        Ok(header) => {
            let first = DecoderPosition::default();
            let tolerate = AnomalyPolicy::Tolerate;
            decode_scan(&mut bytes, &header, first, tolerate, |_| {
                ControlFlow::Continue(())
            })
        }
        Err(stop) => {
            let end = bytes.position();
            Ok(ScanOutcome::without_mcus(end, restart_interval, stop))
        }
    }
}

/// Entropy-coded data: where it is read from and up to which byte, and what it is
/// decoded with.
#[derive(Debug)]
pub struct ScanSource<'a, R> {
    /// Holds the data.
    pub src: &'a mut R,
    /// The coding of the data, and the image it is of.
    pub header: &'a JpegHeader,
    /// The first byte of `src` that is not read.
    pub limit: u64,
    /// Buffers.
    pub scratch: &'a mut Scratch,
}

impl<R: Read + Seek> ScanSource<'_, R> {
    /// Decodes on from `from`, which the first byte of the source is at, and tells
    /// `each` of every MCU for as long as it says to go on.
    ///
    /// Behind the rest of one piece the source can hold the beginning of any other. A
    /// search tries thousands of them for one piece, which itself is decoded once.
    ///
    /// It stops at the first blank sector. An erased area decodes as flat blocks
    /// for megabytes, and a search would pay for them at every piece that runs into
    /// one. A sector of the medium begins at `sector_start`.
    ///
    /// It stops as well at a block brighter than white or darker than black. The
    /// data says only how far a block lies from the one before, so that of another
    /// image goes on from wherever the last piece ended, and soon leaves the range
    /// that a picture has.
    ///
    /// The places are those of the source, and the MCUs count from the start of the
    /// image.
    ///
    /// # Errors
    ///
    /// Fails when the source cannot be read.
    pub fn follow(
        self,
        from: DecoderPosition,
        sector_start: u64,
        each: impl FnMut(&DecodedMcu) -> ControlFlow<()>,
    ) -> Result<ScanOutcome, MediumError> {
        let mut bytes = ByteReader::new(self.src, 0, self.limit, &mut self.scratch.read_buffer);
        bytes.set_sector_start(sector_start);
        decode_scan(&mut bytes, self.header, from, AnomalyPolicy::Stop, each)
    }

    /// Decodes whatever the source holds as data of the coding of the header, and tells
    /// `each` what it meets and up to which byte that goes.
    ///
    /// A Huffman decoder that is let in between two codes is in step with the data
    /// before long, because a short code is read right by chance every few bits
    /// (Klein & Wiseman, "Parallel Huffman Decoding with Applications to JPEG
    /// Files", 2003). Measured on 93 cameras, half of the time that takes less than
    /// 100 bytes, and never took 2 KiB.
    ///
    /// Behind a fault it is let in again at the next bit, and behind a marker that
    /// belongs to no data at the next sector. Every stretch begins within `starts`, and
    /// the one under way at the end of that is read to its own end, or up to the limit.
    ///
    /// # Errors
    ///
    /// Fails when the source cannot be read.
    pub fn decode_from_unknown_offset(
        self,
        starts: Range<u64>,
        mut each: impl FnMut(WalkEvent, u64),
    ) -> Result<(), MediumError> {
        let buffer = &mut self.scratch.read_buffer;
        let mut bytes = ByteReader::new(self.src, starts.start, self.limit, buffer);
        let mut decoder = McuDecoder::new(&mut bytes, self.header, &DecoderPosition::default());
        while starts.contains(&decoder.reader.bytes.position()) {
            decoder.decode_stretch(&mut each)?;
            match decoder.reader.halt {
                Halt::None => {}
                Halt::Marker(jpeg::RST0..=jpeg::RST7) => decoder.reader.resume(),
                Halt::Marker(_) | Halt::Ended => decoder.reader.skip_to_next_sector(),
            }
        }
        Ok(())
    }
}

/// What a decoder meets that was let in anywhere
/// ([`ScanSource::decode_from_unknown_offset`]).
#[derive(Clone, Copy, Debug)]
pub enum WalkEvent {
    /// It was let in, or in again.
    Entered,
    /// An MCU, with its first line. What its level is cannot be told, only how
    /// far it lies from that of the one before.
    Mcu(DcSums, UnscaledTopRow),
    /// The first restart marker in its place. Behind it the levels are those of
    /// the image, and do not go on from the ones before it.
    Restarted,
    /// The data is not of this coding, or is so no longer.
    Faulted,
    /// An image ended, with its last marker in its place.
    ImageEnded,
}

/// The first place between two MCUs in `data` that is one whatever lies before
/// it. The data is cut anywhere, at its first byte.
///
/// A decoder that is let in at the wrong bit reads what is not there until it
/// is in step, and only one in a few hundred meets something that cannot be. But
/// all that are in step come to the same places. So this is the first that a
/// decoder comes to from each bit of the first [`SYNC_START_BYTES`]. `None` when they
/// do not come together within [`SYNC_WINDOW_BYTES`].
///
/// Of the place it is known where it lies. Its unit and its DC values are zero.
pub(super) fn synchronize(
    data: &[u8],
    header: &JpegHeader,
    scratch: &mut Scratch,
) -> Option<DecoderPosition> {
    let data = &data[..data.len().min(SYNC_WINDOW_BYTES)];
    // The places that the first of them comes to, and how many of these some other
    // did not.
    let mut known: Vec<DecoderPosition> = Vec::new();
    let mut before = 0;
    for start in 0..data.len().min(SYNC_START_BYTES) {
        for skipped in 0..8 {
            let place =
                DecoderPosition::at_bit(&data[start..], skipped, 0, DcValues::default(), header)?;
            let from = place.rebased(place.byte_offset + start as u64);
            if known.is_empty() {
                for_each_position(data, from, header, scratch, |place| {
                    known.push(place);
                    ControlFlow::Continue(())
                });
                continue;
            }
            let mut met = None;
            for_each_position(data, from, header, scratch, |place| {
                met = known
                    .binary_search_by_key(&place.bit_offset(), DecoderPosition::bit_offset)
                    .ok();
                met.map_or(ControlFlow::Continue(()), |_| ControlFlow::Break(()))
            });
            before = before.max(met?);
        }
    }
    known.get(before).copied()
}

/// Calls `each` with every place between two MCUs of `data` to which a decoder
/// comes that is let in at the place `from`, for as long as it says to go on.
fn for_each_position(
    data: &[u8],
    from: DecoderPosition,
    header: &JpegHeader,
    scratch: &mut Scratch,
    mut each: impl FnMut(DecoderPosition) -> ControlFlow<()>,
) {
    let (mut src, limit) = (io::Cursor::new(data), data.len() as u64);
    let buffer = &mut scratch.read_buffer;
    let mut bytes = ByteReader::new(&mut src, from.byte_offset, limit, buffer);
    let mut decoder = McuDecoder::new(&mut bytes, header, &from);
    // Behind a fault it goes on at the next bit.
    while decoder.reader.halt == Halt::None {
        if decoder.decode_blocks(|_, _| {}).is_some() {
            decoder.reader.return_whole_bytes();
            let place = DecoderPosition {
                dc_values: from.dc_values,
                ..decoder.position()
            };
            if each(place).is_break() {
                return;
            }
        }
    }
}

/// Bytes at whose bits decoders are let in to find the first place.
///
/// Several can agree for some MCUs on places that are none. At 6,582 ends of
/// clusters within photographs all that were let in at one byte did so 1,146
/// times, for up to 14 MCUs. Those of 32 bytes did it twice, and pass over one or
/// two of the photograph's own MCUs for that.
const SYNC_START_BYTES: usize = 32;

/// Bytes within which decoders that were let in at different bits come to the
/// same places. Half of them need fewer than 100, and one of a hundred more than
/// 640 ([`ScanSource::decode_from_unknown_offset`]).
const SYNC_WINDOW_BYTES: usize = 4096;

/// How bright an MCU is on the whole, and of what colour: the mean of its
/// samples, for each of the first three components.
pub type Level = [f32; LEVEL_COMPONENTS];

/// Components of a [`Level`].
pub const LEVEL_COMPONENTS: usize = 3;

/// The first and the last line of pixels of an MCU.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EdgeRows {
    /// The first line.
    pub top: RowLevel,
    /// The last line.
    pub bottom: RowLevel,
}

/// One line of pixels across an MCU, or across several beside each other.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowLevel {
    /// How bright its left half is, and its right one. They are the same when
    /// one block is as wide as that.
    pub brightness: [f32; ROW_HALVES],
    /// Of what colour it is.
    pub color: [f32; LEVEL_COMPONENTS - 1],
}

/// Halves of an [`RowLevel`].
pub const ROW_HALVES: usize = 2;

impl Default for RowLevel {
    /// That of an MCU whose coefficients are all zero.
    fn default() -> Self {
        Self {
            brightness: [MID_LEVEL; ROW_HALVES],
            color: [MID_LEVEL; LEVEL_COMPONENTS - 1],
        }
    }
}

impl RowLevel {
    /// The level of the whole line.
    #[must_use]
    pub fn level(&self) -> Level {
        let [left, right] = self.brightness;
        let [blue, red] = self.color;
        [left.midpoint(right), blue, red]
    }

    /// Adds how far a `component` lies from the middle in the block in `column`,
    /// of so many that lie `across` the MCU.
    fn add(&mut self, component: usize, column: u16, across: u16, off: f32) {
        if let Some(color) = component.checked_sub(1) {
            self.color[color] += off / f32::from(across);
        } else {
            add_to_halves(&mut self.brightness, column, across, off);
        }
    }
}

/// Adds `off` to what the block in `column` lies in, of so many that lie `across`
/// an MCU.
fn add_to_halves(halves: &mut [f32; ROW_HALVES], column: u16, across: u16, off: f32) {
    if across == 1 {
        *halves = halves.map(|half| half + off);
    } else {
        let half = usize::from(column * 2 >= across);
        halves[half] += off * 2.0 / f32::from(across);
    }
}

/// What the data says of the first line of pixels of an MCU.
///
/// By how much that has to be multiplied is known only of the image that it is part of
/// ([`JpegHeader::level_per_dc_step`], [`JpegHeader::vertical_scale`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UnscaledTopRow {
    /// The DC value of the blocks that it lies in, on the left and on the right.
    pub dc: [f32; ROW_HALVES],
    /// How much brighter than those it is, in slopes.
    pub above_dc: [f32; ROW_HALVES],
    /// The same for the colours.
    pub color_above_dc: [f32; LEVEL_COMPONENTS - 1],
}

/// How the edges of an MCU come from the blocks of one component.
#[derive(Clone, Copy, Debug)]
struct EdgeWeights {
    /// What one step of each coefficient adds to the first line.
    row_weights: RowWeights,
    /// Blocks beside each other in the MCU, and blocks below each other.
    blocks_across: u16,
    blocks_down: u16,
}

impl EdgeWeights {
    fn new(component: &ScanComponent, quantizers: &[VerticalQuantizers; MAX_TABLES]) -> Self {
        let quantizers = quantizers[component.quantizer].map(f32::from);
        Self {
            row_weights: std::array::from_fn(|place| ROW_WEIGHTS[place] * quantizers[place]),
            blocks_across: component.blocks_across,
            blocks_down: component.blocks_down,
        }
    }
}

/// How far from the middle the first and the last line of a block with such a
/// `column` lie.
fn edge_row_offsets(column: &VerticalCoefficients, shares: &RowWeights) -> [f32; 2] {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a coefficient of a picture takes 16 bits, and of what is no picture no digit \
                  counts"
    )]
    let added: RowWeights = std::array::from_fn(|place| column[place] as f32 * shares[place]);
    let pairs = added.as_chunks().0.iter();
    let (even, odd) = pairs.fold((0.0, 0.0), |(even, odd), [one, other]| {
        (even + one, odd + other)
    });
    [even + odd, even - odd]
}

/// A JPEG up to its data: how that is coded, and what picture it makes.
///
/// Building the Huffman tables is the expensive half of a decode, and every one
/// that goes on somewhere in the image uses them again.
#[derive(Clone, Debug)]
pub struct JpegHeader {
    scan: ScanHeader,
    tables: HuffmanTables,
    geometry: McuGeometry,
    restart_interval: u16,
    width: u32,
    height: u32,
    /// What the coefficients of [`VERTICAL_COEFFICIENTS`] of each component were
    /// divided by, and zero for one the image has not.
    quantizers: [VerticalQuantizers; LEVEL_COMPONENTS],
    /// How far from zero the DC values of each component can lie.
    dc_limits: DcLimits,
    /// How the first components make the edges of an MCU.
    edge_weights: [EdgeWeights; LEVEL_COMPONENTS],
}

impl JpegHeader {
    /// Reads the JPEG at `start` up to its data. `None` when it has a coding
    /// this decoder does not know, or is no JPEG.
    ///
    /// # Errors
    ///
    /// Fails when `src` cannot be read.
    pub fn read<R: Read + Seek>(
        src: &mut R,
        start: ByteOffset,
        limit: u64,
        scratch: &mut Scratch,
    ) -> Result<Option<(Self, DecoderPosition)>, MediumError> {
        let payload = &mut scratch.payload;
        let mut bytes = ByteReader::new(src, start.get(), limit, &mut scratch.read_buffer);
        let segments = HeaderSegments::read(&mut bytes, payload)?;
        let first = DecoderPosition {
            byte_offset: bytes.position(),
            ..DecoderPosition::default()
        };
        let header = segments.into_header(payload).ok();
        Ok(header.map(|header| (header, first)))
    }

    /// The same for data of any image of this coding. Its levels are all off by
    /// some, so they can lie anywhere, and it has as many MCUs as it likes.
    #[must_use]
    pub fn without_limits(&self) -> Self {
        let geometry = McuGeometry {
            total: u32::MAX,
            ..self.geometry
        };
        Self {
            dc_limits: NO_DC_LIMITS,
            geometry,
            ..self.clone()
        }
    }

    /// What there is to say of the image when its data was read that far.
    fn outcome(
        &self,
        stop: ScanStop,
        mcus_decoded: u32,
        last_mcu_end: u64,
        end: u64,
    ) -> ScanOutcome {
        ScanOutcome {
            mcus_decoded,
            mcus_required: self.geometry.total,
            mcus_per_row: self.geometry.per_row,
            mcu_height: self.geometry.height,
            mcu_width: self.geometry.width,
            width: self.width,
            height: self.height,
            end: ByteOffset::new(end),
            last_mcu_end: ByteOffset::new(last_mcu_end),
            stop,
            restart_interval: self.restart_interval,
        }
    }

    /// MCUs of the whole image.
    #[must_use]
    pub fn mcu_count(&self) -> u32 {
        self.geometry.total
    }

    /// MCUs in a row of the picture.
    #[must_use]
    pub fn mcus_per_row(&self) -> u32 {
        self.geometry.per_row
    }

    /// MCUs between two restart markers, and zero when there are none.
    pub(super) fn restart_interval(&self) -> u16 {
        self.restart_interval
    }

    /// Pixel columns and rows of the picture.
    #[must_use]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Pixel columns and rows of one MCU.
    #[must_use]
    pub fn mcu_size(&self) -> (u32, u32) {
        (self.geometry.width, self.geometry.height)
    }

    /// How far the level of each component moves when all its DC values do by
    /// one. A component the image has not stays at the level of no colour.
    #[must_use]
    pub fn level_per_dc_step(&self) -> Level {
        self.quantizers
            .map(|quantizers| f32::from(quantizers[0]) / DC_SCALE)
    }

    /// How many of the first MCUs that have such `spreads` cannot be of one picture
    /// with the last ones, and by how much the DC values of these can be raised: for
    /// each component the least and the most.
    ///
    /// No block is brighter than white or darker than black, so what lies in front of
    /// one that would be is something else. `None` for more components than a [`Level`]
    /// has.
    pub(super) fn dc_shift_range(&self, spreads: &[DcRanges]) -> Option<(usize, DcRanges)> {
        if self.scan.count > LEVEL_COMPONENTS {
            return None;
        }
        let mut room: DcRanges = [(i32::MIN, i32::MAX); LEVEL_COMPONENTS];
        let is_unfit = |spread: &DcRanges| {
            let mut left = room;
            for ((left, own), reach) in left.iter_mut().zip(spread).zip(self.dc_limits) {
                left.0 = left.0.max((-reach).saturating_sub(own.0));
                left.1 = left.1.min(reach.saturating_sub(own.1));
            }
            let is_unfit = left.iter().any(|(least, most)| least > most);
            if !is_unfit {
                room = left;
            }
            is_unfit
        };
        let last = spreads.iter().rposition(is_unfit);
        Some((last.map_or(0, |last| last + 1), room))
    }

    /// Which part of what lies between black and white MCUs with such `spreads` take up, by
    /// the component of which they take the most. It is more than one when no picture with
    /// these steps has them all.
    ///
    /// Behind a restart marker the data says how bright an MCU is, so there it is how far they
    /// go from the middle.
    pub(super) fn dynamic_range_used(&self, spreads: &[DcRanges]) -> f64 {
        let components = self.dc_limits.iter().take(self.scan.count).enumerate();
        let parts = components.map(|(component, reach)| {
            let ends = spreads.iter().map(|spread| spread[component]);
            let widest = ends.reduce(|all, own| (all.0.min(own.0), all.1.max(own.1)));
            let (least, most) = widest.unwrap_or_default();
            let [least, most, reach] = [least, most, *reach].map(f64::from);
            if self.restart_interval > 0 {
                most.max(-least) / reach
            } else {
                (most - least) / (2.0 * reach)
            }
        });
        parts.fold(0.0, f64::max)
    }

    /// Says of the sums of an MCU what its level is.
    pub(super) fn level_of_dc_sums(&self) -> impl Fn(&DcSums) -> Level + use<> {
        let (steps, blocks) = (
            self.level_per_dc_step(),
            self.blocks_per_mcu().map(f32::from),
        );
        move |sums| {
            std::array::from_fn(|component| {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "a level takes 15 bits, and of what is no level no digit counts"
                )]
                let sum = sums[component] as f32;
                sum / blocks[component] * steps[component] + MID_LEVEL
            })
        }
    }

    /// By what the numbers of a [`UnscaledTopRow`] have to be multiplied that say how far
    /// it is off from its blocks.
    #[must_use]
    pub fn vertical_scale(&self) -> Level {
        self.quantizers.map(|quantizers| f32::from(quantizers[1]))
    }

    /// Adds what a block says, whose place and `column` these are.
    fn add_to_edge_rows(
        &self,
        edges: &mut EdgeRows,
        place: BlockIndex,
        column: &VerticalCoefficients,
    ) {
        let BlockIndex { component, block } = place;
        let Some(map) = self.edge_weights.get(component) else {
            return;
        };
        let lines = edge_row_offsets(column, &map.row_weights);
        let (row, column) = (block / map.blocks_across, block % map.blocks_across);
        if row == 0 {
            edges
                .top
                .add(component, column, map.blocks_across, lines[0]);
        }
        if row + 1 == map.blocks_down {
            edges
                .bottom
                .add(component, column, map.blocks_across, lines[1]);
        }
    }

    /// The same for the first line alone, without the quantizers of this image.
    fn add_to_top_row(
        &self,
        line: &mut UnscaledTopRow,
        place: BlockIndex,
        column: &VerticalCoefficients,
    ) {
        let BlockIndex { component, block } = place;
        let Some(map) = self
            .edge_weights
            .get(component)
            .filter(|map| block < map.blocks_across)
        else {
            return;
        };
        let [first, _] = edge_row_offsets(column, &TYPICAL_ROW_WEIGHTS[component.min(1)]);
        if let Some(colour) = component.checked_sub(1) {
            line.color_above_dc[colour] += first / f32::from(map.blocks_across);
        } else {
            #[expect(
                clippy::cast_precision_loss,
                reason = "a DC value of a picture takes 16 bits"
            )]
            let dc = column[0] as f32;
            add_to_halves(&mut line.dc, block, map.blocks_across, dc);
            add_to_halves(&mut line.above_dc, block, map.blocks_across, first);
        }
    }

    /// Blocks of each component in an MCU, and one for a component the image has
    /// not.
    #[must_use]
    pub fn blocks_per_mcu(&self) -> [u16; LEVEL_COMPONENTS] {
        std::array::from_fn(|index| self.scan.components[index].block_count().max(1))
    }

    /// Writes an MCU without detail, piece by piece for `write`, as a number and
    /// how many bits it has.
    ///
    /// Its blocks go from `values` towards `goal`, each as far as the image has a
    /// code for. `None` when it has none for a block without detail.
    pub(super) fn encode_flat_mcu(
        &self,
        values: &mut DcValues,
        goal: &DcValues,
        mut write: impl FnMut(u32, u32),
    ) -> Option<()> {
        /// The code behind the last coefficient of a block that is not zero.
        /// Source: T.81 §F.1.2.2.
        const END_OF_BLOCK: u8 = 0x00;

        let entries = &self.scan.components[..self.scan.count];
        for (entry, (value, goal)) in entries.iter().zip(values.iter_mut().zip(goal)) {
            let dc = self.tables.dc[entry.dc_table].as_ref()?;
            let (end, end_bits) = self.tables.ac[entry.ac_table]
                .as_ref()?
                .code_of(END_OF_BLOCK)?;
            for _ in 0..entry.block_count() {
                let (category, step) = dc.dc_step_towards(goal.wrapping_sub(*value))?;
                let (code, bits) = dc.code_of(category)?;
                write(code, bits);
                // Source: T.81 §F.1.2.1: a negative one is written less one.
                let raw = step.wrapping_sub(i32::from(step < 0)).cast_unsigned();
                write(raw & ((1 << category) - 1), u32::from(category));
                write(end, end_bits);
                *value = value.wrapping_add(step);
            }
        }
        Some(())
    }

    /// What decoding the data depends on, for telling images whose data can be
    /// read as that of one another.
    ///
    /// Encoders write the same tables under different numbers and in different
    /// orders, so it is what the tables hold that is compared.
    #[must_use]
    pub fn coding_key(&self) -> Box<[u8]> {
        self.coding_key_with(|across, down| [across, down])
    }

    /// The same but for where in an MCU its blocks lie. A camera that turns a picture
    /// writes those of two columns as those of two rows, and nothing in the data says so.
    #[must_use]
    pub(crate) fn coding_key_without_layout(&self) -> Box<[u8]> {
        self.coding_key_with(|across, down| [across * down, 1])
    }

    /// What decoding depends on when the blocks of a component lie as `layout` has it.
    fn coding_key_with(&self, layout: impl Fn(u16, u16) -> [u16; 2]) -> Box<[u8]> {
        let mut coding = self.restart_interval.to_be_bytes().to_vec();
        for entry in &self.scan.components[..self.scan.count] {
            let blocks = layout(entry.blocks_across, entry.blocks_down);
            coding.extend(
                blocks
                    .map(|blocks| u32::from(blocks).to_be_bytes())
                    .as_flattened(),
            );
            let dc = self.tables.dc[entry.dc_table].iter();
            for table in dc.chain(&self.tables.ac[entry.ac_table]) {
                table.append_key(&mut coding);
            }
        }
        coding.into()
    }
}

/// For each component, how far from zero its DC values can lie.
type DcLimits = [i32; MAX_COMPONENTS];

/// Any of them.
const NO_DC_LIMITS: DcLimits = [i32::MAX; MAX_COMPONENTS];

/// For each component of an MCU, the sum of the DC values of its blocks.
pub type DcSums = [i32; MAX_COMPONENTS];

/// For each component of an MCU, the least and the greatest DC value of its blocks.
pub type DcRanges = [(i32, i32); LEVEL_COMPONENTS];

/// That of an MCU without blocks.
const EMPTY_DC_RANGES: DcRanges = [(i32::MAX, i32::MIN); LEVEL_COMPONENTS];

/// One MCU that decoded.
#[derive(Clone, Copy, Debug)]
pub struct DecodedMcu {
    /// What its [`Level`] comes from ([`JpegHeader::level_per_dc_step`], [`MID_LEVEL`]).
    pub dc_sums: DcSums,
    /// How far apart its blocks are, for who follows the data ([`ScanSource::follow`]).
    pub dc_ranges: DcRanges,
    /// How bright it is at its edges, for the same.
    pub edge_rows: EdgeRows,
    /// Where the next one begins.
    pub next: DecoderPosition,
}

/// A place between two MCUs, with all it takes to go on from there.
#[derive(Clone, Copy, Debug, Default)]
pub struct DecoderPosition {
    byte_offset: u64,
    /// Bits that were read and not used yet: the lowest ones, so many.
    bit_buffer: u64,
    buffered_bits: u32,
    dc_values: DcValues,
    mcu_index: u32,
    /// Which restart marker comes next, of eight.
    next_restart: u8,
}

impl DecoderPosition {
    /// First byte that was not read on the way there.
    ///
    /// An MCU rarely ends on a byte. The bits left of the one before are kept.
    #[must_use]
    pub fn byte_offset(&self) -> u64 {
        self.byte_offset
    }

    /// MCUs of the image before it.
    #[must_use]
    pub fn mcu_index(&self) -> u32 {
        self.mcu_index
    }

    /// The same place in a source where its byte lies at `at`.
    #[must_use]
    pub fn rebased(self, at: u64) -> Self {
        Self {
            byte_offset: at,
            ..self
        }
    }

    /// The place `skipped` bits behind the first one of `data`, at which so many MCUs of
    /// the image of `header` lie before it, the last of which has such DC values. `None`
    /// when no data begins there.
    pub(super) fn at_bit(
        data: &[u8],
        skipped: u8,
        mcu_index: u32,
        dc_values: DcValues,
        header: &JpegHeader,
    ) -> Option<Self> {
        let (byte_offset, bit_buffer) = match data {
            _ if skipped == 0 => (0, 0),
            [0xFF, 0x00, ..] => (2, 0xFF),
            [0xFF, ..] | [] => return None,
            [byte, ..] => (1, u64::from(*byte)),
        };
        // A marker at the place itself is yet to come.
        let mcus_before = mcu_index.saturating_sub(1);
        let restarts = mcus_before.checked_div(u32::from(header.restart_interval));
        Some(Self {
            byte_offset,
            bit_buffer,
            buffered_bits: 8_u32.checked_sub(u32::from(skipped))? % 8,
            dc_values,
            mcu_index,
            next_restart: (restarts.unwrap_or(0) % 8) as u8,
        })
    }

    /// The same place without the bits that are left of its byte. In front of a restart
    /// marker they belong to nothing.
    pub(super) fn byte_aligned(self) -> Self {
        Self {
            buffered_bits: 0,
            ..self
        }
    }

    /// Bits of the byte before [`DecoderPosition::byte_offset`] that belong to the next MCU.
    pub(super) fn buffered_bits(&self) -> u32 {
        self.buffered_bits
    }

    /// The DC values that the next MCU goes on from.
    pub(super) fn dc_values(&self) -> DcValues {
        self.dc_values
    }

    /// Bits of its source before it, those of stuffed bytes included.
    pub(super) fn bit_offset(&self) -> u64 {
        self.byte_offset * 8 - u64::from(self.buffered_bits)
    }
}

/// For each component, the DC value of its last block, which the next one
/// states how far it is from.
pub(super) type DcValues = [i32; MAX_COMPONENTS];

/// What the segments in front of the data say.
#[derive(Default)]
struct HeaderSegments {
    tables: HuffmanTables,
    quantizers: [VerticalQuantizers; MAX_TABLES],
    frame: Option<Frame>,
    restart_interval: u16,
    /// Whether a frame is progressive, lossless, hierarchical or arithmetic.
    has_unsupported_frame: bool,
    /// Whether the last of them, the `SOS`, was read.
    has_scan: bool,
}

impl HeaderSegments {
    /// Reads them up to the data, and leaves what the `SOS` holds in `payload`.
    fn read<R: Read + Seek>(
        bytes: &mut ByteReader<'_, R>,
        payload: &mut Vec<u8>,
    ) -> Result<Self, MediumError> {
        let mut segments = Self::default();
        let mut may_go_on = jpeg::read_soi(bytes)?;
        while may_go_on && let Some(code) = jpeg::read_marker(bytes)? {
            may_go_on = segments.read_segment(code, bytes, payload)?;
        }
        Ok(segments)
    }

    /// Reads the segment of the marker `code`, and says whether another may follow.
    fn read_segment<R: Read + Seek>(
        &mut self,
        code: u8,
        bytes: &mut ByteReader<'_, R>,
        payload: &mut Vec<u8>,
    ) -> Result<bool, MediumError> {
        Ok(match code {
            jpeg::DHT => {
                jpeg::read_segment(bytes, payload)? && self.tables.add_from_dht(payload).is_some()
            }
            jpeg::DQT => {
                let is_whole = jpeg::read_segment(bytes, payload)?;
                // Whether an image decodes does not depend on what these say.
                read_quantizers(payload, &mut self.quantizers);
                is_whole
            }
            jpeg::DRI => {
                let interval = jpeg::read_restart_interval(bytes)?;
                self.restart_interval = interval.unwrap_or(0);
                interval.is_some()
            }
            // Baseline and extended sequential, Huffman coded.
            jpeg::SOF0 | jpeg::SOF1 => {
                self.frame = if jpeg::read_segment(bytes, payload)? {
                    Frame::parse(code, payload)
                } else {
                    None
                };
                self.frame.is_some()
            }
            _ if jpeg::is_frame(code) => {
                self.has_unsupported_frame = true;
                jpeg::skip_segment(bytes)?
            }
            jpeg::SOS => {
                self.has_scan = jpeg::read_segment(bytes, payload)?;
                false
            }
            // Nothing the entropy decoder needs, and a length to skip that is
            // trusted only as far as the read limit.
            jpeg::DNL | jpeg::JPG | jpeg::DAC | 0xE0..=0xEF | jpeg::COM => {
                jpeg::skip_segment(bytes)?
            }
            _ => false,
        })
    }

    /// The header they make with the scan that `sos` describes, or what there is to
    /// say of an image that this decoder cannot read.
    fn into_header(self, sos: &[u8]) -> Result<JpegHeader, ScanStop> {
        if !self.has_scan {
            return Err(ScanStop::Broke);
        }
        if self.has_unsupported_frame {
            return Err(ScanStop::Unsupported);
        }
        let frame = self.frame.ok_or(ScanStop::Broke)?;
        let scan = ScanHeader::parse(sos, &frame).ok_or(ScanStop::Broke)?;
        if scan.count < frame.count || !self.tables.contain_those_of(&scan) {
            return Err(ScanStop::Unsupported);
        }
        Ok(JpegHeader {
            geometry: McuGeometry::new(&frame, &scan),
            quantizers: scan.quantizers(&self.quantizers),
            dc_limits: scan.dc_limits(&self.quantizers, frame.precision),
            edge_weights: std::array::from_fn(|component| {
                EdgeWeights::new(&scan.components[component], &self.quantizers)
            }),
            scan,
            tables: self.tables,
            restart_interval: self.restart_interval,
            width: frame.width,
            height: frame.height,
        })
    }
}

/// What the coefficients of [`VERTICAL_COEFFICIENTS`] were divided by, the DC
/// coefficient first.
type VerticalQuantizers = [u16; VERTICAL_COEFFICIENTS.len()];

/// Notes these values of every table in a `DQT` payload. Source: T.81 §B.2.4.1.
fn read_quantizers(payload: &[u8], quantizers: &mut [VerticalQuantizers; MAX_TABLES]) {
    let mut rest = payload;
    while let [selector, values @ ..] = rest {
        let wide = if selector >> 4 > 0 { 2 } else { 1 };
        let Some(values) = values.get(..BLOCK_COEFFICIENTS * wide) else {
            return;
        };
        if let Some(table) = quantizers.get_mut(usize::from(selector & 0x0F)) {
            *table = VERTICAL_COEFFICIENTS.map(|coefficient| {
                let value = &values[coefficient * wide..][..wide];
                value
                    .iter()
                    .fold(0, |sum, byte| sum << 8 | u16::from(*byte))
            });
        }
        rest = &rest[1 + values.len()..];
    }
}

/// What a frame header says of the picture and of its components.
#[derive(Clone, Copy, Debug)]
struct Frame {
    /// Bits of a sample, eight or twelve.
    precision: u8,
    width: u32,
    height: u32,
    components: [Component; MAX_COMPONENTS],
    count: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct Component {
    id: u8,
    /// Sampling factors: how many of its blocks lie beside each other in an MCU of
    /// several components, and how many below each other.
    horizontal: u16,
    vertical: u16,
    /// Which quantisation table its coefficients were divided by.
    quantizer: usize,
}

impl Frame {
    /// Parses the payload of the marker `code`, which is `SOF0` or `SOF1`: precision,
    /// dimensions, then for each component its id, packed sampling factors and
    /// quantisation table. Source: T.81 §B.2.2.
    fn parse(code: u8, payload: &[u8]) -> Option<Self> {
        let (&[precision, h0, h1, w0, w1, count], declared) = payload.split_first_chunk()?;
        // No decoder opens an image with another, nor with a fifth quantisation table.
        // Source: T.81 Table B.2.
        if precision != 8 && (code != jpeg::SOF1 || precision != 12) {
            return None;
        }
        let [height, width] = [[h0, h1], [w0, w1]].map(|size| u32::from(u16::from_be_bytes(size)));
        let count = usize::from(count);
        if width == 0 || height == 0 || !(1..=MAX_COMPONENTS).contains(&count) {
            return None;
        }
        let declared = declared.as_chunks().0.get(..count)?;
        let mut components = [Component::default(); MAX_COMPONENTS];
        for (component, &[id, sampling, quantizer]) in components.iter_mut().zip(declared) {
            *component = Component {
                id,
                horizontal: u16::from(sampling >> 4),
                vertical: u16::from(sampling & 0x0F),
                quantizer: usize::from(quantizer),
            };
            let factors = [component.horizontal, component.vertical];
            if !factors
                .iter()
                .all(|factor| SAMPLING_FACTORS.contains(factor))
                || component.quantizer >= MAX_TABLES
            {
                return None;
            }
        }
        Some(Self {
            precision,
            width,
            height,
            components,
            count,
        })
    }

    /// The largest sampling factors that a component has, across and down.
    fn max_sampling(&self) -> [u16; 2] {
        let components = &self.components[..self.count];
        components.iter().fold([1; 2], |[across, down], component| {
            [
                across.max(component.horizontal),
                down.max(component.vertical),
            ]
        })
    }
}

/// The scan header: which components, and which Huffman tables each uses.
#[derive(Clone, Copy, Debug)]
struct ScanHeader {
    components: [ScanComponent; MAX_COMPONENTS],
    count: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct ScanComponent {
    quantizer: usize,
    dc_table: usize,
    ac_table: usize,
    /// Blocks of it beside each other in an MCU, and blocks below each other: as its
    /// sampling factors say in a scan of several components, and one in a scan of its
    /// own.
    blocks_across: u16,
    blocks_down: u16,
}

impl ScanComponent {
    /// Blocks of it in one MCU.
    fn block_count(&self) -> u16 {
        self.blocks_across * self.blocks_down
    }
}

impl ScanHeader {
    /// Parses an `SOS` payload. Source: T.81 §B.2.3.
    ///
    /// The three bytes behind the components tell the scans of a progressive
    /// frame apart. Some encoders write anything there, and decoders of the
    /// frames read here ignore it.
    fn parse(payload: &[u8], frame: &Frame) -> Option<Self> {
        let (&count, selected) = payload.split_first()?;
        let count = usize::from(count);
        if !(1..=frame.count).contains(&count) {
            return None;
        }
        let selected = selected.as_chunks().0.get(..count)?;
        let mut components = [ScanComponent::default(); MAX_COMPONENTS];
        for (entry, &[id, tables]) in components.iter_mut().zip(selected) {
            let mut declared = frame.components.iter().take(frame.count);
            let component = declared.find(|component| component.id == id)?;
            let [dc_table, ac_table] = [tables >> 4, tables & 0x0F].map(usize::from);
            if dc_table.max(ac_table) >= MAX_TABLES {
                return None;
            }
            let (blocks_across, blocks_down) = if count == 1 {
                (1, 1)
            } else {
                (component.horizontal, component.vertical)
            };
            *entry = ScanComponent {
                quantizer: component.quantizer,
                dc_table,
                ac_table,
                blocks_across,
                blocks_down,
            };
        }
        Some(Self { components, count })
    }

    /// Of `tables` the one of each component.
    fn quantizers(
        &self,
        tables: &[VerticalQuantizers; MAX_TABLES],
    ) -> [VerticalQuantizers; LEVEL_COMPONENTS] {
        let mut quantizers = [VerticalQuantizers::default(); LEVEL_COMPONENTS];
        for (quantizer, component) in quantizers.iter_mut().zip(&self.components[..self.count]) {
            *quantizer = tables[component.quantizer];
        }
        quantizers
    }

    /// How far from zero the DC values of each component can lie when they were
    /// divided by their entry of `tables`. Source: T.81 §A.3.3.
    fn dc_limits(&self, tables: &[VerticalQuantizers; MAX_TABLES], precision: u8) -> DcLimits {
        // Eight times half of what a sample can be.
        let furthest = 8 << (precision - 1);
        let mut limits = NO_DC_LIMITS;
        for (limit, component) in limits.iter_mut().zip(&self.components[..self.count]) {
            let quantizer = i32::from(tables[component.quantizer][0]);
            if quantizer > 0 {
                *limit = (furthest + DC_SLACK + quantizer / 2) / quantizer;
            }
        }
        limits
    }
}

/// How the frame's samples divide into minimum coded units.
#[derive(Clone, Copy, Debug)]
struct McuGeometry {
    per_row: u32,
    total: u32,
    /// Pixel columns and rows one MCU spans.
    width: u32,
    height: u32,
}

impl McuGeometry {
    /// Source: T.81 §A.2.
    fn new(frame: &Frame, scan: &ScanHeader) -> Self {
        // A scan of one component is a grid of its blocks.
        let blocks = if scan.count == 1 {
            [1, 1]
        } else {
            frame.max_sampling()
        };
        let [width, height] = blocks.map(|blocks| BLOCK_SAMPLES * u32::from(blocks));
        let per_row = frame.width.div_ceil(width);
        Self {
            per_row,
            total: per_row * frame.height.div_ceil(height),
            width,
            height,
        }
    }
}

/// The Huffman tables a frame has declared so far.
#[derive(Clone, Debug, Default)]
struct HuffmanTables {
    dc: [Option<HuffmanTable>; MAX_TABLES],
    ac: [Option<HuffmanTable>; MAX_TABLES],
}

impl HuffmanTables {
    /// Whether every table `scan` uses has been declared. A frame of a video can
    /// leave them out.
    fn contain_those_of(&self, scan: &ScanHeader) -> bool {
        let mut entries = scan.components.iter().take(scan.count);
        entries.all(|entry| self.dc[entry.dc_table].is_some() && self.ac[entry.ac_table].is_some())
    }

    /// Takes in a `DHT` payload, which may hold several tables back to back.
    /// Source: T.81 §B.2.4.2.
    fn add_from_dht(&mut self, mut payload: &[u8]) -> Option<()> {
        while let Some((&selector, rest)) = payload.split_first() {
            let tables = match selector >> 4 {
                0 => &mut self.dc,
                1 => &mut self.ac,
                _ => return None,
            };
            let slot = tables.get_mut(usize::from(selector & 0x0F))?;
            let (counts, rest) = rest.split_first_chunk()?;
            let symbols = counts.iter().copied().map(usize::from).sum();
            let (symbols, rest) = rest.split_at_checked(symbols)?;
            *slot = Some(HuffmanTable::build(counts, symbols)?);
            payload = rest;
        }
        Some(())
    }
}

/// Symbols one Huffman table may hold: codes map to byte values. Source: T.81
/// §B.2.4.2.
const MAX_SYMBOLS: usize = 256;

/// Code bits one lookup resolves. Ten covers most of the codes an encoder
/// emits, for two kilobytes per table; longer ones are walked bit by bit.
const LUT_BITS: u32 = 10;

/// Entries in a direct-lookup table: one per possible `LUT_BITS` prefix.
const LUT_SIZE: usize = 1 << LUT_BITS;

/// The low bits that a prefix takes.
const LUT_MASK: u64 = (1 << LUT_BITS) - 1;

/// A prefix that no code of `LUT_BITS` or fewer bits matches. A real entry has
/// its length in the high byte, so it is never zero.
const LUT_MISS: u16 = 0;

/// A canonical Huffman decoding table, in the form T.81 §F.2.2.3 uses. All
/// inline, because a search copies the tables of an image once per fragment it
/// keeps.
#[derive(Clone, Debug)]
struct HuffmanTable {
    /// Symbol and code length for every `LUT_BITS`-bit prefix, packed as
    /// `(length << 8) | symbol`, or [`LUT_MISS`].
    lut: [u16; LUT_SIZE],
    /// Smallest code of each length, indexed by length.
    min_code: [i32; MAX_CODE_BITS + 1],
    /// Largest code of each length; `-1` when the length has no codes.
    max_code: [i32; MAX_CODE_BITS + 1],
    /// Index into `values` of the first symbol of each length.
    first_symbol_index: [usize; MAX_CODE_BITS + 1],
    symbols: [u8; MAX_SYMBOLS],
    symbol_count: usize,
}

impl HuffmanTable {
    /// The table that has so many codes of each length, for these `symbols` in the
    /// order of the codes. `None` for more symbols than there can be, or more codes
    /// than their lengths leave room for.
    fn build(counts: &[u8; MAX_CODE_BITS], symbols: &[u8]) -> Option<Self> {
        let mut table = Self {
            lut: [LUT_MISS; LUT_SIZE],
            min_code: [0; MAX_CODE_BITS + 1],
            max_code: [-1; MAX_CODE_BITS + 1],
            first_symbol_index: [0; MAX_CODE_BITS + 1],
            symbols: [0; MAX_SYMBOLS],
            symbol_count: symbols.len(),
        };
        table
            .symbols
            .get_mut(..symbols.len())?
            .copy_from_slice(symbols);
        let (mut code, mut index) = (0, 0);
        for (length, &count) in (1..).zip(counts) {
            if count > 0 {
                table.first_symbol_index[length] = index;
                table.min_code[length] = code;
                index += usize::from(count);
                code += i32::from(count);
                table.max_code[length] = code - 1;
                if code > 1 << length {
                    return None;
                }
            }
            code <<= 1;
        }
        table.fill_lut(counts);
        Some(table)
    }

    /// The code of `symbol`, and how many bits it has. `None` when there is none.
    fn code_of(&self, symbol: u8) -> Option<(u32, u32)> {
        let index = self.symbols[..self.symbol_count]
            .iter()
            .position(|value| *value == symbol)?;
        (1..=MAX_CODE_BITS).find_map(|length| {
            let into = i32::try_from(index.checked_sub(self.first_symbol_index[length])?).ok()?;
            let code = self.min_code[length].checked_add(into)?;
            let is_one = code <= self.max_code[length];
            is_one.then_some((u32::try_from(code).ok()?, u32::try_from(length).ok()?))
        })
    }

    /// How a DC value goes `off` from the one before, or on the way there as this
    /// table lets it: the category of the step, and the step.
    fn dc_step_towards(&self, off: i32) -> Option<(u8, i32)> {
        let has = |category: &u8| self.code_of(*category).is_some();
        let category = i32::BITS - off.unsigned_abs().leading_zeros();
        let category = u8::try_from(category).unwrap_or(u8::MAX);
        if category <= MAX_DC_CATEGORY && has(&category) {
            return Some((category, off));
        }
        let sign = if off < 0 { -1 } else { 1 };
        // As far as it gets.
        if let Some(less) = (1..=MAX_DC_CATEGORY.min(category)).rev().find(has) {
            return Some((less, sign * ((1 << less) - 1)));
        }
        // Too far, so that the next step leads back there.
        let more = (category..=MAX_DC_CATEGORY).find(has)?;
        Some((more, sign * (1 << (more - 1)) + off))
    }

    /// Appends how many codes of each length there are, and what they stand for.
    fn append_key(&self, out: &mut Vec<u8>) {
        let codes = self.min_code.iter().zip(&self.max_code).skip(1);
        out.extend(codes.flat_map(|(first, last)| {
            let count = if *last < 0 { 0 } else { last - first + 1 };
            u16::try_from(count).unwrap_or(u16::MAX).to_be_bytes()
        }));
        out.extend(&self.symbols[..self.symbol_count]);
    }

    /// Records for every prefix the code that it begins with, which the walk over the
    /// bits would come to.
    ///
    /// The codes are in the order of their symbols, and so are the prefixes that begin
    /// with each. Codes without a symbol are the last ones, and stay [`LUT_MISS`].
    fn fill_lut(&mut self, counts: &[u8; MAX_CODE_BITS]) {
        let codes = (1..).zip(counts);
        let lengths = codes.flat_map(|(length, &count)| iter::repeat_n(length, count.into()));
        let mut unfilled = self.lut.iter_mut();
        for (length, &symbol) in lengths.zip(&self.symbols[..self.symbol_count]) {
            let entry = u16::from_be_bytes([length, symbol]);
            let prefixes = unfilled.by_ref().take(LUT_SIZE >> length);
            prefixes.for_each(|slot| *slot = entry);
        }
    }
}

/// Where the bit reader stopped feeding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Halt {
    /// Still inside entropy-coded data.
    #[default]
    None,
    /// A marker was met; the scan cannot continue through it.
    Marker(u8),
    /// The read limit or the medium ended.
    Ended,
}

/// Bytes one fast refill pulls: enough for about eleven symbols before the next
/// check. Eight would leave no room in a `u64` for the leftover bits of a
/// partial byte.
const FAST_FILL_BYTES: u32 = 7;

/// Reads entropy-coded bits, undoing byte stuffing and stopping at markers.
///
/// Fragments are cut at the position this reports, so what was read ahead is
/// handed back ([`BitReader::return_whole_bytes`]) wherever that position is looked at.
struct BitReader<'a, 'b, R> {
    bytes: &'a mut ByteReader<'b, R>,
    /// Bits that were read and not used yet: the lowest ones, so many. There are none
    /// where the data has ended.
    bit_buffer: u64,
    buffered_bits: u32,
    /// How many of the whole bytes among them may be given back, because each took one
    /// byte of the source. One that was read alone may have taken two, as `FF 00`.
    returnable_bytes: u32,
    halt: Halt,
    /// Why the medium could not be read, when that ended the data.
    failure: Option<MediumError>,
    /// Fill bytes in the marker that ended the data.
    fill_bytes: u64,
    /// Whether there was fill in the data itself, where no marker followed it.
    has_stray_fill: bool,
}

impl<'a, 'b, R: Read + Seek> BitReader<'a, 'b, R> {
    /// A reader that goes on from the place `from`, which `bytes` stands at.
    fn new(bytes: &'a mut ByteReader<'b, R>, from: &DecoderPosition) -> Self {
        Self {
            bytes,
            bit_buffer: from.bit_buffer,
            buffered_bits: from.buffered_bits,
            returnable_bytes: 0,
            halt: Halt::None,
            failure: None,
            fill_bytes: 0,
            has_stray_fill: false,
        }
    }

    /// Reads on when no bits are left: [`FAST_FILL_BYTES`] at once when none of them is
    /// `0xFF`, and one byte otherwise.
    #[inline]
    fn refill(&mut self) -> Option<()> {
        let unescaped = self.bytes.take_unescaped(FAST_FILL_BYTES as usize);
        (self.bit_buffer, self.buffered_bits, self.returnable_bytes) = match unescaped {
            Some(packed) => (packed, FAST_FILL_BYTES * 8, FAST_FILL_BYTES),
            None => (u64::from(self.next_data_byte()?), 8, 0),
        };
        Some(())
    }

    /// Gives back every whole buffered byte. At every MCU boundary, where the
    /// position is looked at, the reader is then within one byte of what was
    /// really consumed.
    #[inline]
    fn return_whole_bytes(&mut self) {
        let whole = (self.buffered_bits / 8).min(self.returnable_bytes);
        self.bytes.rewind(whole as usize);
        self.bit_buffer >>= whole * 8;
        self.buffered_bits -= whole * 8;
        self.returnable_bytes -= whole;
    }

    /// The next byte of entropy data. `None` once that has ended, or could not be
    /// read ([`BitReader::check_medium`]).
    fn next_data_byte(&mut self) -> Option<u8> {
        self.read_data_byte().unwrap_or_else(|failure| {
            self.halt = Halt::Ended;
            self.failure = Some(failure);
            None
        })
    }

    /// Fails when the data ended because the medium could not be read.
    fn check_medium(&mut self) -> Result<(), MediumError> {
        self.failure.take().map_or(Ok(()), Err)
    }

    /// Pulls the next byte of entropy data, resolving `FF 00` and noting the
    /// marker that ends the scan. Source: T.81 §B.1.1.5.
    fn read_data_byte(&mut self) -> Result<Option<u8>, MediumError> {
        match self.bytes.next()? {
            // It introduces either stuffing, fill bytes, or a marker.
            Some(0xFF) => {}
            Some(byte) => return Ok(Some(byte)),
            None => {
                self.halt = Halt::Ended;
                return Ok(None);
            }
        }
        let second = self.bytes.position();
        let code = jpeg::read_marker_code(self.bytes)?;
        if code == Some(0x00) {
            self.has_stray_fill |= self.bytes.position() > second + 1;
            return Ok(Some(0xFF));
        }
        self.halt_at(code, second);
        Ok(None)
    }

    /// Notes the marker that ended the data and was just read. Without fill,
    /// its second byte was at `second` and its last.
    // Out of line, because inlined it slows the loop that reads the bytes.
    #[inline(never)]
    fn halt_at(&mut self, code: Option<u8>, second: u64) {
        self.halt = code.map_or(Halt::Ended, Halt::Marker);
        self.fill_bytes = self.bytes.position().saturating_sub(second + 1);
    }

    /// One bit, most significant first; `None` once the data ends.
    #[inline]
    fn read_bit(&mut self) -> Option<i32> {
        if self.buffered_bits == 0 {
            self.refill()?;
        }
        self.buffered_bits -= 1;
        Some(((self.bit_buffer >> self.buffered_bits) & 1) as i32)
    }

    /// A coefficient of so many bits, one at the least and fifteen at the most: in one
    /// piece when they are buffered, and otherwise bit by bit, which refills and meets
    /// the markers. Source: T.81 §F.2.2.1.
    #[inline]
    fn read_coefficient(&mut self, size: u32) -> Option<i32> {
        let bits = if self.buffered_bits >= size {
            self.buffered_bits -= size;
            ((self.bit_buffer >> self.buffered_bits) & 0xFFFF) as i32 & ((1 << size) - 1)
        } else {
            (0..size).try_fold(0, |bits, _| Some(bits << 1 | self.read_bit()?))?
        };
        Some(if bits < 1 << (size - 1) {
            bits - (1 << size) + 1
        } else {
            bits
        })
    }

    /// Decodes one Huffman-coded symbol. Source: T.81 §F.2.2.3.
    ///
    /// Most codes are short and buffered, and the lookup resolves them without
    /// reading anything. The walk below decides the others.
    #[inline]
    fn read_symbol(&mut self, table: &HuffmanTable) -> Option<u8> {
        if self.buffered_bits >= LUT_BITS {
            let prefix = (self.bit_buffer >> (self.buffered_bits - LUT_BITS)) & LUT_MASK;
            let entry = table.lut[prefix as usize];
            if entry != LUT_MISS {
                let [length, symbol] = entry.to_be_bytes();
                self.buffered_bits -= u32::from(length);
                return Some(symbol);
            }
        }
        let mut code = 0;
        for length in 1..=MAX_CODE_BITS {
            code = code << 1 | self.read_bit()?;
            if code <= table.max_code[length] {
                let offset = usize::try_from(code - table.min_code[length]).ok()?;
                let symbols = &table.symbols[..table.symbol_count];
                return symbols
                    .get(table.first_symbol_index[length] + offset)
                    .copied();
            }
        }
        // Sixteen bits without matching a code: not this table's data.
        None
    }

    /// Reads the marker that has to follow the data here, at the next whole byte.
    /// Source: T.81 §B.1.1.5.
    fn read_marker(&mut self) -> Result<Option<u8>, MediumError> {
        self.return_whole_bytes();
        self.buffered_bits = 0;
        let second = self.bytes.position() + 1;
        let code = jpeg::read_marker(self.bytes)?;
        self.halt_at(code, second);
        Ok(code)
    }

    /// The marker that ended the data, when it began at `at`, where the last MCU
    /// ended. One further on cut another short.
    fn marker_at(&self, at: u64) -> Option<u8> {
        match self.halt {
            Halt::Marker(code) if self.data_end() == at => Some(code),
            _ => None,
        }
    }

    /// The byte behind what was read of data that does not go on: its position, or
    /// where the marker began that ended it.
    fn data_end(&self) -> u64 {
        let marker_bytes = match self.halt {
            Halt::Marker(_) => self.fill_bytes + 2,
            Halt::None | Halt::Ended => 0,
        };
        self.bytes.position() - marker_bytes
    }

    /// Goes on behind what ended the data.
    fn resume(&mut self) {
        self.halt = Halt::None;
        self.fill_bytes = 0;
    }

    /// Goes to the next sector, to read whatever is there as data.
    fn skip_to_next_sector(&mut self) {
        let into_sector = self.bytes.position() % SECTOR_BYTES as u64;
        self.bytes.skip(SECTOR_BYTES as u64 - into_sector);
        self.resume();
    }

    /// What there is to say of data that did not decode.
    fn stop_reason(&self) -> ScanStop {
        if self.halt == Halt::Marker(jpeg::EOI) {
            ScanStop::Short
        } else {
            ScanStop::Broke
        }
    }

    /// Reads the coefficients of one 8x8 block and drops them, but for telling `each` of
    /// every one behind the first which it is and what it says. After a wrong splice a
    /// code that is in no table, or a run that leaves the block, comes within a handful
    /// of bytes.
    fn read_block(
        &mut self,
        dc_table: &HuffmanTable,
        ac_table: &HuffmanTable,
        dc_value: &mut i32,
        mut each: impl FnMut(usize, i32),
    ) -> Option<()> {
        // A category, then that many bits of difference. Source: T.81 §F.2.2.1.
        let category = self.read_symbol(dc_table)?;
        if category > MAX_DC_CATEGORY {
            return None;
        }
        if category > 0 {
            let difference = self.read_coefficient(category.into())?;
            *dc_value = dc_value.wrapping_add(difference);
        }
        // Pairs of a run of zeroes and a coefficient until the end of the block.
        // Source: T.81 §F.2.2.2.
        let mut coefficient = 1;
        while coefficient < BLOCK_COEFFICIENTS {
            let symbol = self.read_symbol(ac_table)?;
            match (symbol >> 4, symbol & 0x0F) {
                // Sixteen zeroes, which still have to fit the block.
                (15, 0) => coefficient += 16,
                (_, 0) => return Some(()),
                (run, size) => {
                    coefficient += usize::from(run);
                    if coefficient >= BLOCK_COEFFICIENTS {
                        return None;
                    }
                    each(coefficient, self.read_coefficient(size.into())?);
                    coefficient += 1;
                }
            }
        }
        (coefficient == BLOCK_COEFFICIENTS).then_some(())
    }
}

/// What a decode does at what hardly any image holds: a sector of one value
/// throughout, a block brighter than white or darker than black, or fill bytes that
/// no marker follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnomalyPolicy {
    /// It goes on, since a flat picture can hold the first and a careless encoder
    /// write the others, and an image that decodes to its end keeps all of it.
    Tolerate,
    /// It ends there.
    Stop,
}

/// Decodes the scan from `from` on, which `bytes` stands at, and tells `each` of every
/// MCU for as long as it says to go on. Returns how much of the frame that accounted for.
fn decode_scan<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    header: &JpegHeader,
    from: DecoderPosition,
    anomalies: AnomalyPolicy,
    mut each: impl FnMut(&DecodedMcu) -> ControlFlow<()>,
) -> Result<ScanOutcome, MediumError> {
    bytes.restart_blank_search();
    let mut decoder = McuDecoder::new(bytes, header, &from);
    if anomalies == AnomalyPolicy::Stop {
        decoder.dc_limits = header.dc_limits;
    }
    // The last MCU boundary reached, where a later decode may go on, and the last one
    // before the first blank sector.
    let (mut last, mut last_before_blank) = (None, None);
    let stop = loop {
        if decoder.mcu_index >= header.mcu_count() {
            break decoder.check_image_end(last)?;
        }
        if !decoder.pass_restart()? {
            break decoder.reader.stop_reason();
        }
        let Some(mcu) = decoder.next_measured(anomalies)? else {
            break decoder.reader.stop_reason();
        };
        let is_past_blank = mcu.next.byte_offset > decoder.reader.bytes.first_blank_sector;
        if anomalies == AnomalyPolicy::Stop && (is_past_blank || decoder.reader.has_stray_fill) {
            break ScanStop::Broke;
        }
        last = Some(mcu.next);
        if !is_past_blank {
            last_before_blank = last;
        }
        if each(&mcu).is_break() {
            break ScanStop::StoppedByCaller;
        }
    };

    let McuDecoder { mut reader, .. } = decoder;
    reader.return_whole_bytes();
    let mut end = reader.bytes.position();
    if matches!(stop, ScanStop::Broke | ScanStop::Short | ScanStop::Long) {
        // An erased area reads as fill, or as flat blocks. Behind a scan that
        // broke off, it is no part of the image.
        end = (end - reader.fill_bytes).min(reader.bytes.first_blank_sector);
        last = last_before_blank;
    }
    let (mcus_decoded, last_mcu_end) = last.map_or((from.mcu_index, end), |last| {
        (last.mcu_index, last.byte_offset)
    });
    Ok(header.outcome(stop, mcus_decoded, last_mcu_end, end))
}

/// Which block of an MCU one is: of which component, and which of those.
#[derive(Clone, Copy)]
struct BlockIndex {
    component: usize,
    block: u16,
}

/// Decodes the MCUs of a scan one after the other.
struct McuDecoder<'a, 'b, R> {
    header: &'a JpegHeader,
    reader: BitReader<'a, 'b, R>,
    /// How far from zero a DC value may lie.
    dc_limits: DcLimits,
    dc_values: DcValues,
    mcu_index: u32,
    next_restart: u8,
}

impl<'a, 'b, R: Read + Seek> McuDecoder<'a, 'b, R> {
    /// One that goes on from the place `from`, which `bytes` stands at.
    fn new(
        bytes: &'a mut ByteReader<'b, R>,
        header: &'a JpegHeader,
        from: &DecoderPosition,
    ) -> Self {
        Self {
            header,
            reader: BitReader::new(bytes, from),
            dc_limits: NO_DC_LIMITS,
            dc_values: from.dc_values,
            mcu_index: from.mcu_index,
            next_restart: from.next_restart,
        }
    }

    /// Where the next MCU begins.
    fn position(&self) -> DecoderPosition {
        DecoderPosition {
            byte_offset: self.reader.bytes.position(),
            bit_buffer: self.reader.bit_buffer,
            buffered_bits: self.reader.buffered_bits,
            dc_values: self.dc_values,
            mcu_index: self.mcu_index,
            next_restart: self.next_restart,
        }
    }

    /// Decodes the blocks of an MCU, and tells `each` what they say; `None` when the
    /// data is not one, or one of its DC values lies further from zero than it may.
    #[inline]
    fn decode_blocks(
        &mut self,
        mut each: impl FnMut(BlockIndex, &VerticalCoefficients),
    ) -> Option<DcSums> {
        let JpegHeader { scan, tables, .. } = self.header;
        let mut dc_sums: DcSums = [0; MAX_COMPONENTS];
        let components = scan.components[..scan.count].iter().zip(self.dc_limits);
        let components = components.zip(&mut self.dc_values).zip(&mut dc_sums);
        for (component, (((entry, limit), dc_value), dc_sum)) in components.enumerate() {
            let dc_table = tables.dc[entry.dc_table].as_ref()?;
            let ac_table = tables.ac[entry.ac_table].as_ref()?;
            for block in 0..entry.block_count() {
                let mut coefficients = VerticalCoefficients::default();
                let reader = &mut self.reader;
                reader.read_block(dc_table, ac_table, dc_value, |coefficient, value| {
                    if let Some(vertical) = coefficients.get_mut(VERTICAL_INDEX[coefficient]) {
                        *vertical = value;
                    }
                })?;
                if dc_value.saturating_abs() > limit {
                    return None;
                }
                coefficients[0] = *dc_value;
                each(BlockIndex { component, block }, &coefficients);
                *dc_sum = dc_sum.wrapping_add(*dc_value);
            }
        }
        Some(dc_sums)
    }

    /// The same, with the position behind it. Fails when the medium cannot be read.
    #[inline]
    fn next_mcu(
        &mut self,
        each: impl FnMut(BlockIndex, &VerticalCoefficients),
    ) -> Result<Option<DcSums>, MediumError> {
        let dc_sums = self.decode_blocks(each);
        if dc_sums.is_some() {
            self.reader.return_whole_bytes();
        } else {
            self.reader.check_medium()?;
        }
        Ok(dc_sums)
    }

    /// The next MCU of the image. Only one that anomalies end is measured, for who
    /// compares pieces.
    fn next_measured(
        &mut self,
        anomalies: AnomalyPolicy,
    ) -> Result<Option<DecodedMcu>, MediumError> {
        let header = self.header;
        let (mut dc_ranges, mut edge_rows) = (EMPTY_DC_RANGES, EdgeRows::default());
        let dc_sums = match anomalies {
            AnomalyPolicy::Tolerate => self.next_mcu(|_, _| {}),
            AnomalyPolicy::Stop => self.next_mcu(|block, coefficients| {
                if let Some((least, most)) = dc_ranges.get_mut(block.component) {
                    *least = (*least).min(coefficients[0]);
                    *most = (*most).max(coefficients[0]);
                }
                header.add_to_edge_rows(&mut edge_rows, block, coefficients);
            }),
        }?;
        Ok(dc_sums.map(|dc_sums| {
            self.mcu_index += 1;
            DecodedMcu {
                dc_sums,
                dc_ranges,
                edge_rows,
                next: self.position(),
            }
        }))
    }

    /// Passes the restart marker, where one is due. Whether the data goes on: they run
    /// RST0 to RST7 in order, and a stream that skips one is not this scan.
    fn pass_restart(&mut self) -> Result<bool, MediumError> {
        let interval = u32::from(self.header.restart_interval);
        if self.mcu_index == 0 || !self.mcu_index.is_multiple_of(interval) {
            return Ok(true);
        }
        if self.reader.read_marker()? != Some(jpeg::RST0 + self.next_restart) {
            return Ok(false);
        }
        self.reader.resume();
        self.next_restart = (self.next_restart + 1) % 8;
        self.dc_values = DcValues::default();
        Ok(true)
    }

    /// How a scan ends once every MCU is accounted for, the `last` of them included. The
    /// frame must end there.
    fn check_image_end(&mut self, last: Option<DecoderPosition>) -> Result<ScanStop, MediumError> {
        if self.reader.read_marker()? == Some(jpeg::EOI) {
            return Ok(ScanStop::Complete);
        }
        // A `DNL` segment may follow by the letter of T.81, and a frame that needs one
        // has stated its height already.
        let at = self.reader.bytes.position();
        let is_long = match last {
            Some(last) => self.has_more_mcus(&last)?,
            None => false,
        };
        self.reader.bytes.move_to(at);
        Ok(if is_long {
            ScanStop::Long
        } else {
            ScanStop::Broke
        })
    }

    /// Whether more MCUs follow the `last` one of a frame, up to the end of the image.
    fn has_more_mcus(&mut self, last: &DecoderPosition) -> Result<bool, MediumError> {
        /// Most MCUs that are looked at. When more follow, an image is broken for the
        /// bytes they take.
        const MOST: usize = 512;

        // No MCU follows the last one of an interval, only a marker.
        if last
            .mcu_index
            .is_multiple_of(u32::from(self.header.restart_interval))
        {
            return Ok(false);
        }
        self.reader.bytes.move_to(last.byte_offset);
        let mut decoder = McuDecoder::new(self.reader.bytes, self.header, last);
        let mut end = None;
        for _ in 0..MOST {
            if decoder.next_mcu(|_, _| {})?.is_none() {
                break;
            }
            end = Some(decoder.reader.bytes.position());
        }
        Ok(end.is_some_and(|end| decoder.reader.marker_at(end) == Some(jpeg::EOI)))
    }

    /// Decodes what lies at the position of a decoder that was let in there, up to where
    /// it is of this coding no longer.
    fn decode_stretch(&mut self, each: &mut impl FnMut(WalkEvent, u64)) -> Result<(), MediumError> {
        let header = self.header;
        let interval = u32::from(header.restart_interval);
        let mut at = self.reader.bytes.position();
        each(WalkEvent::Entered, at);
        self.dc_values = DcValues::default();
        // MCUs since the last restart marker, and which one comes next, as soon
        // as one has been met.
        let (mut since_restart, mut next_restart) = (0, None);
        loop {
            let mut top_row = UnscaledTopRow::default();
            let dc_sums = self.next_mcu(|block, coefficients| {
                header.add_to_top_row(&mut top_row, block, coefficients);
            })?;
            if let Some(dc_sums) = dc_sums.filter(|_| interval == 0 || since_restart < interval) {
                since_restart += 1;
                at = self.reader.bytes.position();
                each(WalkEvent::Mcu(dc_sums, top_row), at);
                continue;
            }
            match self.reader.marker_at(at) {
                Some(code @ jpeg::RST0..=jpeg::RST7)
                    if interval > 0
                        && next_restart
                            .is_none_or(|next| next == code && since_restart == interval) =>
                {
                    self.reader.resume();
                    at = self.reader.bytes.position();
                    if next_restart.is_none() {
                        each(WalkEvent::Restarted, at);
                    }
                    next_restart = Some(jpeg::RST0 + (code - jpeg::RST0 + 1) % 8);
                    since_restart = 0;
                    self.dc_values = DcValues::default();
                }
                Some(jpeg::EOI) if interval == 0 || next_restart.is_some() => {
                    each(WalkEvent::ImageEnded, at);
                    return Ok(());
                }
                _ => {
                    self.reader.return_whole_bytes();
                    each(WalkEvent::Faulted, self.reader.data_end());
                    return Ok(());
                }
            }
        }
    }
}

/// Which of `VERTICAL_COEFFICIENTS` each coefficient of a block is, and more than
/// there are for all others.
const VERTICAL_INDEX: [usize; BLOCK_COEFFICIENTS] = {
    let mut places = [VERTICAL_COEFFICIENTS.len(); BLOCK_COEFFICIENTS];
    let mut place = 0;
    while place < VERTICAL_COEFFICIENTS.len() {
        places[VERTICAL_COEFFICIENTS[place]] = place;
        place += 1;
    }
    places
};

/// What `ROW_WEIGHTS` become with the usual quantizers, without the DC
/// coefficient.
const TYPICAL_ROW_WEIGHTS: [RowWeights; TYPICAL_QUANTIZER_RATIOS.len()] = {
    let mut shares = TYPICAL_QUANTIZER_RATIOS;
    let mut shape = 0;
    while shape < shares.len() {
        let mut place = 0;
        while place < ROW_WEIGHTS.len() {
            shares[shape][place] *= ROW_WEIGHTS[place];
            place += 1;
        }
        shape += 1;
    }
    shares
};

#[cfg(test)]
mod tests {
    use super::{HuffmanTable, LUT_BITS, LUT_MISS, LUT_SIZE, MAX_CODE_BITS};

    /// What the walk of T.81 §F.2.2.3 decides for a short prefix, written a
    /// second time from the loop in [`BitReader::read_symbol`], so that the lookup
    /// is compared with something other than itself.
    fn canonical(table: &HuffmanTable, prefix: u16) -> Option<(u8, u32)> {
        let mut code = 0_i32;
        for length in 1..=LUT_BITS as usize {
            let bit = i32::from((prefix >> (LUT_BITS as usize - length)) & 1);
            code = (code << 1) | bit;
            if table.max_code[length] >= code {
                let offset = usize::try_from(code - table.min_code[length]).unwrap_or(usize::MAX);
                let symbol = table
                    .first_symbol_index
                    .get(length)
                    .and_then(|base| base.checked_add(offset))
                    .filter(|at| *at < table.symbol_count)
                    .and_then(|at| table.symbols.get(at))
                    .copied()?;
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "length is bounded by LUT_BITS"
                )]
                return Some((symbol, length as u32));
            }
        }
        None
    }

    /// Tables of every shape: codes of one length, of many lengths, a single
    /// code, a full byte of codes, and counts that describe more symbols than
    /// there are.
    fn tables() -> Vec<HuffmanTable> {
        let mut built = Vec::new();
        let values: Vec<u8> = (0..=255_u8).collect();

        for length in 1..=MAX_CODE_BITS {
            let mut counts = [0_u8; MAX_CODE_BITS];
            let available = 1_usize << length.min(8);
            counts[length - 1] = u8::try_from(available.min(255)).unwrap_or(255);
            if let Some(table) = HuffmanTable::build(&counts, &values) {
                built.push(table);
            }
        }

        // One code of every length.
        let spread = [1_u8; MAX_CODE_BITS];
        if let Some(table) = HuffmanTable::build(&spread, &values) {
            built.push(table);
        }

        // Counts that promise more symbols than there are, which the walk
        // refuses.
        let mut greedy = [0_u8; MAX_CODE_BITS];
        greedy[7] = 200;
        if let Some(table) = HuffmanTable::build(&greedy, &values[..4]) {
            built.push(table);
        }

        assert!(built.len() > 4, "the shapes must actually build");
        built
    }

    /// A table need not have a code for how far a value lies. Whichever it has, some
    /// of them lead there, and each is read as what was written.
    #[test]
    fn a_dc_value_is_come_to_with_the_codes_there_are() {
        for categories in [
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11][..],
            &[0, 3, 7],
            &[0, 11],
            &[0, 1],
        ] {
            let mut counts = [0; MAX_CODE_BITS];
            counts[3] = u8::try_from(categories.len()).expect("a few");
            let table = HuffmanTable::build(&counts, categories).expect("a table");
            for goal in [0_i32, 1, -1, 6, -7, 100, -1023, 1024, 2047] {
                let [mut value, mut steps] = [0; 2];
                while value != goal || steps == 0 {
                    let (category, step) = table.dc_step_towards(goal - value).expect("a way");
                    let (code, bits) = table.code_of(category).expect("one it has");
                    let prefix = u16::try_from(code << (LUT_BITS - bits)).expect("a prefix");
                    assert_eq!(canonical(&table, prefix), Some((category, bits)));
                    let bits = i32::BITS - step.unsigned_abs().leading_zeros();
                    assert_eq!(bits, u32::from(category), "{step} is of another category");
                    value += step;
                    steps += 1;
                    assert!(
                        steps <= goal.abs() + 1,
                        "{categories:?} never come to {goal}"
                    );
                }
            }
        }
    }

    /// The lookup stands in front of what decides whether bytes are a
    /// photograph, so it has to be the answer of the walk and no approximation.
    /// Every prefix there is gets compared.
    #[test]
    fn the_lookup_agrees_with_the_canonical_walk_on_every_prefix() {
        for table in tables() {
            for prefix in 0..LUT_SIZE {
                let byte = u16::try_from(prefix).expect("LUT_SIZE fits a u16");
                let entry = table.lut[prefix];
                match canonical(&table, byte) {
                    Some((symbol, length)) => assert_eq!(
                        entry,
                        (u16::try_from(length).expect("bounded by LUT_BITS") << 8)
                            | u16::from(symbol),
                        "prefix {byte:08b}: the walk decodes {symbol} in {length} bits and the \
                         table does not agree"
                    ),
                    None => assert_eq!(
                        entry, LUT_MISS,
                        "prefix {byte:08b}: the walk resolves nothing here, so the table must \
                         send it to the walk rather than answer for it"
                    ),
                }
            }
        }
    }
}
