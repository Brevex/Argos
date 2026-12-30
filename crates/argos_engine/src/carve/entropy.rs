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
//! A decoder can go on from any place between two MCUs ([`follow`]), and one
//! that knows none can be let in anywhere ([`decode_from_unknown_offset`]).

use std::io::{self, Read, Seek};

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

/// Longest Huffman code. Source: T.81 §B.2.4.2 — code lengths run 1..=16.
const MAX_CODE_BITS: usize = 16;

/// Largest sampling factor. Source: T.81 §B.2.2 — `H` and `V` are 1..=4.
const MAX_SAMPLING: u32 = 4;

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

/// Largest MCU count a frame may require (`A-BOUNDED-ALLOC`). It lies above the
/// 67 million of a 65,535 x 65,535 frame with the smallest MCUs.
const MAX_MCUS: u32 = 1 << 27;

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
    let Scratch {
        read_buffer: stream,
        payload: seg,
        ..
    } = scratch;
    let mut bytes = ByteReader::new(src, start.get(), limit, stream);
    let header = match parse_header(&mut bytes, seg)? {
        Ok(header) => header,
        Err(outcome) => return Ok(outcome),
    };
    decode_scan(
        &mut bytes,
        &header,
        DecoderState::default(),
        AnomalyPolicy::Tolerate,
        |_| true,
    )
}

/// Decodes on from `from` over `src`, whose first byte is the one that `from`
/// stands at, and tells `each` of every MCU for as long as it says to go on.
///
/// Behind the rest of one piece `src` can hold the beginning of any other. A
/// search tries thousands of them for one piece, which itself is decoded once.
///
/// It stops at the first blank sector. An erased area decodes as flat blocks
/// for megabytes, and a search would pay for them at every piece that runs into
/// one. A sector of the medium begins at `sector_at`.
///
/// It stops as well at a block brighter than white or darker than black. The
/// data says only how far a block lies from the one before, so that of another
/// image goes on from wherever the last piece ended, and soon leaves the range
/// that a picture has.
///
/// The places are those of `src`, and the MCUs count from the start of the
/// image.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn follow<R: Read + Seek>(
    src: &mut R,
    header: &JpegHeader,
    from: DecoderPosition,
    sector_at: u64,
    limit: u64,
    scratch: &mut Scratch,
    each: impl FnMut(&DecodedMcu) -> bool,
) -> Result<ScanOutcome, MediumError> {
    let mut bytes = ByteReader::new(src, 0, limit, &mut scratch.read_buffer);
    bytes.set_sector_start(sector_at);
    decode_scan(&mut bytes, header, from.state, AnomalyPolicy::Stop, each)
}

/// What a decoder meets that was let in anywhere ([`decode_from_unknown_offset`]).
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

/// Decodes whatever `src` holds from `from` on as data of the coding of
/// `header`, and tells `each` what it meets and up to which byte that goes.
///
/// A Huffman decoder that is let in between two codes is in step with the data
/// before long, because a short code is read right by chance every few bits
/// (Klein & Wiseman, "Parallel Huffman Decoding with Applications to JPEG
/// Files", 2003). Measured on 93 cameras, half of the time that takes less than
/// 100 bytes, and never took 2 KiB.
///
/// Behind a fault it is let in again at the next bit, and behind a marker that
/// belongs to no data at the next sector. No stretch begins at `until` or behind
/// it. The one under way there is read to its end, or up to `limit`.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn decode_from_unknown_offset<R: Read + Seek>(
    src: &mut R,
    header: &JpegHeader,
    from: u64,
    until: u64,
    limit: u64,
    scratch: &mut Scratch,
    mut each: impl FnMut(WalkEvent, u64),
) -> Result<(), MediumError> {
    let interval = u32::from(header.restart_interval);
    let mut bytes = ByteReader::new(src, from, limit, &mut scratch.read_buffer);
    let mut reader = BitReader::new(&mut bytes, DecoderState::default());
    let mut at = from;
    while at < until {
        each(WalkEvent::Entered, at);
        let mut predictors = [0; MAX_COMPONENTS];
        // MCUs since the last restart marker, and which one comes next, as soon
        // as one has been met.
        let (mut since, mut expected) = (0_u32, None);
        loop {
            let mut line = UnscaledTopRow::default();
            let predictors = &mut predictors;
            let unit = decode_mcu(
                &mut reader,
                header,
                predictors,
                &NO_DC_LIMITS,
                |place, column| {
                    header.add_to_top_row(&mut line, place, column);
                },
            );
            if let Some(sums) = unit.filter(|_| interval == 0 || since < interval) {
                since += 1;
                reader.return_whole_bytes();
                at = reader.bytes.position();
                each(WalkEvent::Mcu(sums, line), at);
                continue;
            }
            reader.check_medium()?;
            let marker = reader.marker_at(at);
            if let Some(code @ jpeg::RST0..=jpeg::RST7) = marker
                && interval > 0
                && expected.is_none_or(|expected| expected == code && since == interval)
            {
                reader.pass_marker();
                at = reader.bytes.position();
                if expected.is_none() {
                    each(WalkEvent::Restarted, at);
                }
                expected = Some(jpeg::RST0 + (code - jpeg::RST0 + 1) % 8);
                since = 0;
                *predictors = [0; MAX_COMPONENTS];
                continue;
            }
            let is_end = marker == Some(jpeg::EOI) && (interval == 0 || expected.is_some());
            if is_end {
                each(WalkEvent::ImageEnded, at);
            } else {
                reader.return_whole_bytes();
                each(WalkEvent::Faulted, reader.data_end());
            }
            break;
        }
        match reader.halt {
            Halt::None => {}
            Halt::Marker(jpeg::RST0..=jpeg::RST7) => reader.pass_marker(),
            Halt::Marker(_) | Halt::Ended => reader.skip_to_next_sector(),
        }
        at = reader.bytes.position();
    }
    Ok(())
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
                    true
                });
                continue;
            }
            let mut met = None;
            for_each_position(data, from, header, scratch, |place| {
                met = known
                    .binary_search_by_key(&place.bit_offset(), DecoderPosition::bit_offset)
                    .ok();
                met.is_none()
            });
            before = before.max(met?);
        }
    }
    known.get(before).copied()
}

/// Calls `each` with every place between two MCUs of `data` to which a decoder
/// comes that is let in at the place `from`, until it returns `false`.
fn for_each_position(
    data: &[u8],
    from: DecoderPosition,
    header: &JpegHeader,
    scratch: &mut Scratch,
    mut each: impl FnMut(DecoderPosition) -> bool,
) {
    let mut src = io::Cursor::new(data);
    let mut bytes = ByteReader::new(
        &mut src,
        from.byte_offset,
        data.len() as u64,
        &mut scratch.read_buffer,
    );
    let mut reader = BitReader::new(&mut bytes, from.state);
    // Behind a fault it goes on at the next bit.
    while reader.halt == Halt::None {
        let predictors = &mut DcValues::default();
        let unit = decode_mcu(&mut reader, header, predictors, &NO_DC_LIMITS, |_, _| {});
        if unit.is_none() {
            continue;
        }
        reader.return_whole_bytes();
        let (accumulator, bits) = (reader.bit_buffer, reader.buffered_bits);
        let place = DecoderPosition {
            state: DecoderState {
                bit_buffer: accumulator,
                buffered_bits: bits,
                ..from.state
            },
            byte_offset: reader.bytes.position(),
        };
        if !each(place) {
            return;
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
/// 640 ([`decode_from_unknown_offset`]).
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
    #[expect(
        clippy::cast_precision_loss,
        reason = "an MCU has at most four blocks in a row"
    )]
    fn add(&mut self, component: usize, column: u32, across: u32, off: f32) {
        if let Some(colour) = component.checked_sub(1) {
            self.color[colour] += off / across as f32;
        } else {
            add_to_halves(&mut self.brightness, column, across, off);
        }
    }
}

/// Adds `off` to what the block in `column` lies in, of so many that lie `across`
/// an MCU.
#[expect(
    clippy::cast_precision_loss,
    reason = "an MCU has at most four blocks in a row"
)]
fn add_to_halves(halves: &mut [f32; ROW_HALVES], column: u32, across: u32, off: f32) {
    if across == 1 {
        *halves = halves.map(|half| half + off);
    } else {
        let half = usize::from(column * 2 >= across);
        halves[half] += off * ROW_HALVES as f32 / across as f32;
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
    blocks_across: u32,
    blocks_down: u32,
}

impl EdgeWeights {
    fn new(entry: &ScanComponent, quantizers: &[VerticalQuantizers; MAX_TABLES]) -> Self {
        let quantizers = quantizers.get(usize::from(entry.component.quantizer));
        let quantizers = quantizers.copied().unwrap_or_default().map(f32::from);
        let (blocks_across, blocks_down) = entry.block_layout();
        Self {
            row_weights: std::array::from_fn(|place| ROW_WEIGHTS[place] * quantizers[place]),
            blocks_across,
            blocks_down,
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
        let Scratch {
            read_buffer: stream,
            payload: seg,
            ..
        } = scratch;
        let mut bytes = ByteReader::new(src, start.get(), limit, stream);
        let header = parse_header(&mut bytes, seg)?.ok();
        let first = DecoderPosition {
            state: DecoderState::default(),
            byte_offset: bytes.position(),
        };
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
            #[expect(
                clippy::cast_precision_loss,
                reason = "an MCU has at most four blocks in a row"
            )]
            let share = first / map.blocks_across as f32;
            line.color_above_dc[colour] += share;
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
        std::array::from_fn(|index| {
            let blocks = self.scan.components[index].block_count;
            u16::try_from(blocks).unwrap_or(1).max(1)
        })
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
            for _ in 0..entry.block_count {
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
    fn coding_key_with(&self, layout: impl Fn(u32, u32) -> [u32; 2]) -> Box<[u8]> {
        let mut coding = self.restart_interval.to_be_bytes().to_vec();
        for entry in &self.scan.components[..self.scan.count] {
            let (across, down) = entry.block_layout();
            coding.extend(layout(across, down).into_iter().flat_map(u32::to_be_bytes));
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
    /// How far apart its blocks are, for who follows the data ([`follow`]).
    pub dc_ranges: DcRanges,
    /// How bright it is at its edges, for the same.
    pub edge_rows: EdgeRows,
    /// Where the next one begins.
    pub next: DecoderPosition,
}

/// A place between two MCUs, with all it takes to go on from there.
#[derive(Clone, Copy, Debug)]
pub struct DecoderPosition {
    state: DecoderState,
    byte_offset: u64,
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
        self.state.mcus_decoded
    }

    /// The same place in a source where its byte lies at `at`.
    #[must_use]
    pub fn rebased(self, at: u64) -> Self {
        Self {
            byte_offset: at,
            ..self
        }
    }

    /// The place `skipped` bits behind the first one of `data`, at which `unit`
    /// MCUs of the image of `header` lie before it, the last of which has such DC
    /// `values`. `None` when no data begins there.
    pub(super) fn at_bit(
        data: &[u8],
        skipped: u8,
        unit: u32,
        values: DcValues,
        header: &JpegHeader,
    ) -> Option<Self> {
        let (at, accumulator) = match data {
            _ if skipped == 0 => (0, 0),
            [0xFF, 0x00, ..] => (2, 0xFF),
            [0xFF, ..] | [] => return None,
            [byte, ..] => (1, u64::from(*byte)),
        };
        // A marker at the place itself is yet to come.
        let interval = u32::from(header.restart_interval);
        let restarts = unit.saturating_sub(1).checked_div(interval).unwrap_or(0);
        Some(Self {
            state: DecoderState {
                predictors: values,
                mcus_decoded: unit,
                next_restart: u8::try_from(restarts % 8).unwrap_or(0),
                bit_buffer: accumulator,
                buffered_bits: if skipped == 0 {
                    0
                } else {
                    8_u32.checked_sub(u32::from(skipped))?
                },
                halt: Halt::None,
            },
            byte_offset: at,
        })
    }

    /// The same place without the bits that are left of its byte. In front of a restart
    /// marker they belong to nothing.
    pub(super) fn byte_aligned(self) -> Self {
        let cursor = DecoderState {
            bit_buffer: 0,
            buffered_bits: 0,
            ..self.state
        };
        Self {
            state: cursor,
            ..self
        }
    }

    /// Bits of the byte before [`DecoderPosition::byte_offset`] that belong to the next MCU.
    pub(super) fn buffered_bits(&self) -> u32 {
        self.state.buffered_bits
    }

    /// The DC values that the next MCU goes on from.
    pub(super) fn dc_values(&self) -> DcValues {
        self.state.predictors
    }

    /// Bits of its source before it, those of stuffed bytes included.
    pub(super) fn bit_offset(&self) -> u64 {
        self.byte_offset * 8 - u64::from(self.state.buffered_bits)
    }
}

/// For each component, the DC value of its last block, which the next one
/// states how far it is from.
pub(super) type DcValues = [i32; MAX_COMPONENTS];

/// How far a scan had got, with all it takes to go on from there.
#[derive(Clone, Copy, Debug, Default)]
struct DecoderState {
    predictors: DcValues,
    mcus_decoded: u32,
    next_restart: u8,
    /// Bits pulled but not yet consumed, most significant first.
    bit_buffer: u64,
    /// How many of `accumulator`'s low bits are valid.
    buffered_bits: u32,
    halt: Halt,
}

/// Walks the marker segments up to and including `SOS`. The other half of the
/// answer is what there is to say of an image that ends the matter there.
fn parse_header<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    seg: &mut Vec<u8>,
) -> Result<Result<JpegHeader, ScanOutcome>, MediumError> {
    let mut tables = HuffmanTables::default();
    let mut frame: Option<Frame> = None;
    let mut quantizers = [VerticalQuantizers::default(); MAX_TABLES];
    let mut restart_interval = 0_u16;
    // Whether the frame is progressive, lossless, hierarchical or arithmetic.
    let mut is_foreign = false;
    let mut stop = ScanStop::Broke;

    let mut goes_on = jpeg::read_soi(bytes)?;
    while goes_on && let Some(code) = jpeg::read_marker(bytes)? {
        goes_on = match code {
            jpeg::DHT => jpeg::read_segment(bytes, seg)? && tables.add_from_dht(seg).is_some(),
            jpeg::DQT => {
                let is_whole = jpeg::read_segment(bytes, seg)?;
                // Whether an image decodes does not depend on what these say.
                read_quantizers(seg, &mut quantizers);
                is_whole
            }
            jpeg::DRI => {
                let interval = jpeg::read_restart_interval(bytes)?;
                restart_interval = interval.unwrap_or(0);
                interval.is_some()
            }
            // Baseline and extended sequential, Huffman coded.
            jpeg::SOF0 | jpeg::SOF1 => {
                frame = if jpeg::read_segment(bytes, seg)? {
                    Frame::parse(code, seg)
                } else {
                    None
                };
                frame.is_some()
            }
            _ if jpeg::is_frame(code) => {
                is_foreign = true;
                jpeg::skip_segment(bytes)?
            }
            jpeg::SOS => {
                if !jpeg::read_segment(bytes, seg)? {
                    break;
                }
                if is_foreign {
                    stop = ScanStop::Unsupported;
                    break;
                }
                let Some(frame) = frame else {
                    break;
                };
                let Some(scan) = ScanHeader::parse(seg, &frame) else {
                    break;
                };
                if scan.count < frame.count || !tables.contain_those_of(&scan) {
                    stop = ScanStop::Unsupported;
                    break;
                }
                let Some(geometry) = McuGeometry::new(&frame, &scan) else {
                    break;
                };
                return Ok(Ok(JpegHeader {
                    quantizers: scan.quantizers(&quantizers),
                    dc_limits: scan.dc_limits(&quantizers, frame.precision),
                    edge_weights: std::array::from_fn(|component| {
                        EdgeWeights::new(&scan.components[component], &quantizers)
                    }),
                    scan,
                    tables,
                    geometry,
                    restart_interval,
                    width: frame.width,
                    height: frame.height,
                }));
            }
            // Nothing the entropy decoder needs, and a length to skip that is
            // trusted only as far as the read limit.
            jpeg::DNL | jpeg::JPG | jpeg::DAC | 0xE0..=0xEF | jpeg::COM => {
                jpeg::skip_segment(bytes)?
            }
            _ => false,
        };
    }
    let end = bytes.position();
    Ok(Err(ScanOutcome::without_mcus(end, restart_interval, stop)))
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

/// The frame header's geometry and components.
#[derive(Clone, Copy, Debug)]
struct Frame {
    /// Bits of a sample, eight or twelve.
    precision: u8,
    width: u32,
    height: u32,
    components: [Component; MAX_COMPONENTS],
    count: usize,
    max_horizontal: u32,
    max_vertical: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Component {
    id: u8,
    horizontal: u32,
    vertical: u32,
    /// Which quantisation table its coefficients were divided by.
    quantizer: u8,
}

impl Frame {
    /// Parses the payload of the marker `code`, which is `SOF0` or `SOF1`: precision,
    /// dimensions, then for each component its id, packed sampling factors and
    /// quantisation table. Source: T.81 §B.2.2.
    fn parse(code: u8, payload: &[u8]) -> Option<Self> {
        let precision = *payload.first()?;
        // No decoder opens an image with another, nor with a fifth quantisation table.
        // Source: T.81 Table B.2.
        if precision != 8 && (code != jpeg::SOF1 || precision != 12) {
            return None;
        }
        let height = u32::from(u16::from_be_bytes([*payload.get(1)?, *payload.get(2)?]));
        let width = u32::from(u16::from_be_bytes([*payload.get(3)?, *payload.get(4)?]));
        let count = usize::from(*payload.get(5)?);
        if width == 0 || height == 0 || count == 0 || count > MAX_COMPONENTS {
            return None;
        }

        let mut components = [Component::default(); MAX_COMPONENTS];
        let mut hmax = 1_u32;
        let mut vmax = 1_u32;
        for (index, component) in components.iter_mut().take(count).enumerate() {
            let at = 6 + index * 3;
            let sampling = *payload.get(at + 1)?;
            let horizontal = u32::from(sampling >> 4);
            let vertical = u32::from(sampling & 0x0F);
            let quantizer = *payload.get(at + 2)?;
            if horizontal == 0
                || vertical == 0
                || horizontal > MAX_SAMPLING
                || vertical > MAX_SAMPLING
                || usize::from(quantizer) >= MAX_TABLES
            {
                return None;
            }
            *component = Component {
                id: *payload.get(at)?,
                horizontal,
                vertical,
                quantizer,
            };
            hmax = hmax.max(horizontal);
            vmax = vmax.max(vertical);
        }

        Some(Self {
            precision,
            width,
            height,
            components,
            count,
            max_horizontal: hmax,
            max_vertical: vmax,
        })
    }

    fn component(&self, id: u8) -> Option<Component> {
        self.components
            .iter()
            .take(self.count)
            .copied()
            .find(|component| component.id == id)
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
    component: Component,
    dc_table: usize,
    ac_table: usize,
    /// Blocks of it in one MCU: as many as its sampling factors make in a scan
    /// of several components, and one in a scan of its own.
    block_count: u32,
}

impl ScanComponent {
    /// Blocks of it beside each other in an MCU, and blocks below each other.
    fn block_layout(&self) -> (u32, u32) {
        if self.block_count > 1 {
            (self.component.horizontal, self.component.vertical)
        } else {
            (1, 1)
        }
    }
}

impl ScanHeader {
    /// Parses an `SOS` payload. Source: T.81 §B.2.3.
    ///
    /// The three bytes behind the components tell the scans of a progressive
    /// frame apart. Some encoders write anything there, and decoders of the
    /// frames read here ignore it.
    fn parse(payload: &[u8], frame: &Frame) -> Option<Self> {
        let count = usize::from(*payload.first()?);
        if count == 0 || count > MAX_COMPONENTS || count > frame.count {
            return None;
        }
        let mut entries = [ScanComponent::default(); MAX_COMPONENTS];
        for (index, entry) in entries.iter_mut().take(count).enumerate() {
            let at = 1 + index * 2;
            let selector = *payload.get(at + 1)?;
            let dc_table = usize::from(selector >> 4);
            let ac_table = usize::from(selector & 0x0F);
            if dc_table >= MAX_TABLES || ac_table >= MAX_TABLES {
                return None;
            }
            let component = frame.component(*payload.get(at)?)?;
            *entry = ScanComponent {
                component,
                dc_table,
                ac_table,
                block_count: if count == 1 {
                    1
                } else {
                    component.horizontal * component.vertical
                },
            };
        }
        Some(Self {
            components: entries,
            count,
        })
    }

    /// Of `tables` the one of each component.
    fn quantizers(
        &self,
        tables: &[VerticalQuantizers; MAX_TABLES],
    ) -> [VerticalQuantizers; LEVEL_COMPONENTS] {
        std::array::from_fn(|index| {
            let entry = self.components[..self.count].get(index);
            let table = entry.map(|entry| usize::from(entry.component.quantizer));
            let table = table.and_then(|table| tables.get(table));
            table.copied().unwrap_or_default()
        })
    }

    /// How far from zero the DC values of each component can lie when they were
    /// divided by their entry of `tables`. Source: T.81 §A.3.3.
    fn dc_limits(&self, tables: &[VerticalQuantizers; MAX_TABLES], precision: u8) -> DcLimits {
        // Eight times half of what a sample can be.
        let furthest = 8 << (precision - 1);
        let mut reach = NO_DC_LIMITS;
        for (reach, entry) in reach.iter_mut().zip(&self.components[..self.count]) {
            let table = tables.get(usize::from(entry.component.quantizer));
            if let Some(table) = table.filter(|table| table[0] > 0) {
                let quantizer = i32::from(table[0]);
                *reach = (furthest + DC_SLACK + quantizer / 2) / quantizer;
            }
        }
        reach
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

    /// Absorbs a `DHT` payload, which may hold several tables back to back.
    /// Source: T.81 §B.2.4.2.
    fn add_from_dht(&mut self, payload: &[u8]) -> Option<()> {
        let mut at = 0_usize;
        while at < payload.len() {
            let selector = *payload.get(at)?;
            let class = selector >> 4;
            let slot = usize::from(selector & 0x0F);
            if class > 1 || slot >= MAX_TABLES {
                return None;
            }
            let counts = payload.get(at + 1..at + 1 + MAX_CODE_BITS)?;
            let total: usize = counts.iter().map(|&count| usize::from(count)).sum();
            // A Huffman table cannot hold more values than there are symbols.
            if total > 256 {
                return None;
            }
            let values = payload.get(at + 1 + MAX_CODE_BITS..at + 1 + MAX_CODE_BITS + total)?;
            let table = HuffmanTable::build(counts, values)?;
            if class == 0 {
                self.dc[slot] = Some(table);
            } else {
                self.ac[slot] = Some(table);
            }
            at += 1 + MAX_CODE_BITS + total;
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
    fn build(counts: &[u8], values: &[u8]) -> Option<Self> {
        let mut mincode = [0_i32; MAX_CODE_BITS + 1];
        let mut maxcode = [-1_i32; MAX_CODE_BITS + 1];
        let mut valptr = [0_usize; MAX_CODE_BITS + 1];

        let mut code = 0_i32;
        let mut index = 0_usize;
        for length in 1..=MAX_CODE_BITS {
            let count = usize::from(*counts.get(length - 1)?);
            if count == 0 {
                // No codes of this length: `maxcode` stays -1, which matches
                // nothing.
                code <<= 1;
                continue;
            }
            valptr[length] = index;
            mincode[length] = code;
            code = code.checked_add(i32::try_from(count).ok()?)?;
            maxcode[length] = code - 1;
            index += count;
            // A canonical table's codes must stay within their bit width.
            if code > 1 << length {
                return None;
            }
            code <<= 1;
        }

        let mut symbols = [0_u8; MAX_SYMBOLS];
        let taken = values.len().min(MAX_SYMBOLS);
        symbols[..taken].copy_from_slice(&values[..taken]);
        let mut table = Self {
            lut: [LUT_MISS; LUT_SIZE],
            min_code: mincode,
            max_code: maxcode,
            first_symbol_index: valptr,
            symbols,
            symbol_count: taken,
        };
        table.fill_lut();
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
        /// The largest category that a decoder takes.
        const MOST: u8 = 15;

        let has = |category: &u8| self.code_of(*category).is_some();
        let category = i32::BITS - off.unsigned_abs().leading_zeros();
        let category = u8::try_from(category).unwrap_or(u8::MAX);
        if category <= MOST && has(&category) {
            return Some((category, off));
        }
        let sign = if off < 0 { -1 } else { 1 };
        // As far as it gets.
        if let Some(less) = (1..=MOST.min(category)).rev().find(has) {
            return Some((less, sign * ((1 << less) - 1)));
        }
        // Too far, so that the next step leads back there.
        let more = (category..=MOST).find(has)?;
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

    /// Records, for every short prefix, what the walk over the code would
    /// decide.
    ///
    /// A code of `length` bits answers for every prefix that begins with it.
    /// One the walk would refuse, because its symbol lies outside the table,
    /// stays [`LUT_MISS`].
    fn fill_lut(&mut self) {
        for length in 1..=LUT_BITS as usize {
            if self.max_code[length] < 0 {
                continue;
            }
            for code in self.min_code[length]..=self.max_code[length] {
                let Ok(offset) = usize::try_from(code - self.min_code[length]) else {
                    continue;
                };
                let Some(symbol) = self
                    .first_symbol_index
                    .get(length)
                    .and_then(|base| base.checked_add(offset))
                    .filter(|at| *at < self.symbol_count)
                    .and_then(|at| self.symbols.get(at))
                    .copied()
                else {
                    continue;
                };
                let Ok(code) = usize::try_from(code) else {
                    continue;
                };
                let shift = LUT_BITS as usize - length;
                let first = code << shift;
                let length = u16::try_from(length).unwrap_or(u16::MAX);
                let entry = (length << 8) | u16::from(symbol);
                let end = (first + (1 << shift)).min(LUT_SIZE);
                if let Some(slots) = self.lut.get_mut(first..end) {
                    slots.fill(entry);
                }
            }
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
    /// Bits pulled but not yet consumed, most significant first.
    bit_buffer: u64,
    /// How many of `accumulator`'s low bits are valid.
    buffered_bits: u32,
    /// Whole bytes at the end of `accumulator` that a fast refill pulled, which
    /// [`BitReader::return_whole_bytes`] may give back. Each took one byte of the source;
    /// one the slow path pulled may have taken two, as `FF 00`, and is not
    /// counted.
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
    /// A reader carrying on from where `cursor` left off, leftover bits
    /// included: an MCU rarely ends on a byte.
    fn new(bytes: &'a mut ByteReader<'b, R>, cursor: DecoderState) -> Self {
        Self {
            bytes,
            bit_buffer: cursor.bit_buffer,
            buffered_bits: cursor.buffered_bits,
            // A cursor is taken settled, with no whole byte to hand back.
            returnable_bytes: 0,
            halt: cursor.halt,
            failure: None,
            fill_bytes: 0,
            has_stray_fill: false,
        }
    }

    /// Pulls [`FAST_FILL_BYTES`] at once when none of them is `0xFF`. Called
    /// only with an empty accumulator, so that everything in it is whole, clean
    /// bytes and [`BitReader::return_whole_bytes`] can count them.
    #[inline]
    fn fast_fill(&mut self) -> bool {
        debug_assert_eq!(
            self.buffered_bits, 0,
            "a fast refill assumes an empty accumulator"
        );
        let Some(packed) = self.bytes.take_unescaped(FAST_FILL_BYTES as usize) else {
            return false;
        };
        self.bit_buffer = packed;
        self.buffered_bits = FAST_FILL_BYTES * 8;
        self.returnable_bytes = FAST_FILL_BYTES;
        true
    }

    /// Gives back every whole buffered byte. At every MCU boundary, where the
    /// position is looked at, the reader is then within one byte of what was
    /// really consumed.
    #[inline]
    fn return_whole_bytes(&mut self) {
        let whole = (self.buffered_bits / 8).min(self.returnable_bytes);
        if whole == 0 {
            return;
        }
        let shift = whole * 8;
        self.bytes.rewind(whole as usize);
        self.bit_buffer >>= shift;
        self.buffered_bits -= shift;
        self.returnable_bytes -= whole;
    }

    /// The next byte of entropy data. `None` once that has ended, or could not be
    /// read ([`BitReader::check_medium`]).
    fn next_data_byte(&mut self) -> Option<u8> {
        if self.halt != Halt::None {
            return None;
        }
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
    fn read_bit(&mut self) -> Option<u32> {
        if self.buffered_bits == 0 && !self.fast_fill() {
            self.bit_buffer = u64::from(self.next_data_byte()?);
            self.buffered_bits = 8;
            self.returnable_bytes = 0;
        }
        self.buffered_bits -= 1;
        Some(((self.bit_buffer >> self.buffered_bits) & 1) as u32)
    }

    /// `count` bits as an unsigned value: in one piece when they are buffered,
    /// and otherwise bit by bit, which refills and meets the markers.
    #[inline]
    fn read_bits(&mut self, count: u32) -> Option<u32> {
        if count == 0 {
            return Some(0);
        }
        if self.buffered_bits >= count {
            self.buffered_bits -= count;
            let mask = (1_u64 << count) - 1;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "count is at most the 16 bits a coefficient category can ask for"
            )]
            return Some(((self.bit_buffer >> self.buffered_bits) & mask) as u32);
        }
        let mut value = 0_u32;
        for _ in 0..count {
            value = (value << 1) | self.read_bit()?;
        }
        Some(value)
    }

    /// Decodes one Huffman-coded symbol. Source: T.81 §F.2.2.3.
    ///
    /// Most codes are short and buffered, and the lookup resolves them without
    /// reading anything. The walk below decides the others.
    #[inline]
    fn read_symbol(&mut self, table: &HuffmanTable) -> Option<u8> {
        if self.buffered_bits >= LUT_BITS {
            // The mask bounds the value to LUT_SIZE, so the table indexes it.
            let prefix = usize::try_from(
                (self.bit_buffer >> (self.buffered_bits - LUT_BITS)) & (LUT_SIZE as u64 - 1),
            )
            .unwrap_or(0);
            let entry = table.lut[prefix];
            if entry != LUT_MISS {
                self.buffered_bits -= u32::from(entry >> 8);
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "the low byte of the entry is the symbol"
                )]
                return Some(entry as u8);
            }
        }
        let mut code = 0_i32;
        for length in 1..=MAX_CODE_BITS {
            code = (code << 1) | i32::try_from(self.read_bit()?).unwrap_or(0);
            if table.max_code[length] >= code {
                let offset = usize::try_from(code - table.min_code[length]).unwrap_or(usize::MAX);
                return table
                    .first_symbol_index
                    .get(length)
                    .and_then(|base| base.checked_add(offset))
                    .filter(|at| *at < table.symbol_count)
                    .and_then(|at| table.symbols.get(at))
                    .copied();
            }
        }
        // Sixteen bits without matching a code: not this table's data.
        None
    }

    /// Drops the bits up to the next byte boundary, as a restart marker or the
    /// end of a scan requires. Source: T.81 §B.1.1.5.
    fn align_to_byte(&mut self) {
        // First the whole bytes go back, or they would be dropped with the
        // bits.
        self.return_whole_bytes();
        self.buffered_bits = 0;
        self.returnable_bytes = 0;
    }

    /// The marker that stopped the scan, read now if it has not been met yet.
    fn read_marker(&mut self) -> Result<Option<u8>, MediumError> {
        if self.halt == Halt::None {
            // Nothing has ended the data yet, so the next bytes must be the
            // marker.
            self.align_to_byte();
            let second = self.bytes.position() + 1;
            let code = jpeg::read_marker(self.bytes)?;
            self.halt_at(code, second);
        }
        Ok(match self.halt {
            Halt::Marker(code) => Some(code),
            Halt::Ended | Halt::None => None,
        })
    }

    /// The marker that ended the data, when it began at `at`, where the last MCU
    /// ended. One further on cut another short.
    fn marker_at(&self, at: u64) -> Option<u8> {
        let Halt::Marker(code) = self.halt else {
            return None;
        };
        (self.data_end() == at).then_some(code)
    }

    /// The byte behind what was read of data that does not go on: its position, or
    /// where the marker began that ended it.
    fn data_end(&self) -> u64 {
        let marker = match self.halt {
            Halt::Marker(_) => self.fill_bytes + 2,
            Halt::None | Halt::Ended => 0,
        };
        self.bytes.position().saturating_sub(marker)
    }

    /// Goes to the next sector, to read whatever is there as data.
    fn skip_to_next_sector(&mut self) {
        let into = self.bytes.position() % SECTOR_BYTES as u64;
        self.bytes.skip(SECTOR_BYTES as u64 - into);
        self.halt = Halt::None;
        self.fill_bytes = 0;
        self.bit_buffer = 0;
        self.buffered_bits = 0;
        self.returnable_bytes = 0;
    }

    /// What there is to say of data that did not decode.
    fn stop_reason(&self) -> ScanStop {
        if self.halt == Halt::Marker(jpeg::EOI) {
            ScanStop::Short
        } else {
            ScanStop::Broke
        }
    }

    /// The place it is at, `decoded` MCUs into the scan. It has to be settled.
    fn position(
        &self,
        predictors: DcValues,
        decoded: u32,
        expected_restart: u8,
    ) -> DecoderPosition {
        DecoderPosition {
            state: DecoderState {
                predictors,
                mcus_decoded: decoded,
                next_restart: expected_restart,
                bit_buffer: self.bit_buffer,
                buffered_bits: self.buffered_bits,
                halt: self.halt,
            },
            byte_offset: self.bytes.position(),
        }
    }

    /// Clears a consumed restart marker so decoding can resume after it.
    fn pass_marker(&mut self) {
        if matches!(self.halt, Halt::Marker(_)) {
            self.halt = Halt::None;
            self.fill_bytes = 0;
        }
        self.align_to_byte();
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

/// Decodes the scan from `start` on, telling `each` of every MCU until it says
/// `false`, and returns how much of the frame that accounted for.
fn decode_scan<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    header: &JpegHeader,
    start: DecoderState,
    odd: AnomalyPolicy,
    mut each: impl FnMut(&DecodedMcu) -> bool,
) -> Result<ScanOutcome, MediumError> {
    let (geometry, restart_interval) = (header.geometry, header.restart_interval);
    let (width, height) = (header.width, header.height);
    let reach = match odd {
        AnomalyPolicy::Tolerate => NO_DC_LIMITS,
        AnomalyPolicy::Stop => header.dc_limits,
    };

    bytes.restart_blank_search();
    let mut reader = BitReader::new(bytes, start);
    let mut predictors = start.predictors;
    let mut decoded = start.mcus_decoded;
    let mut expected_restart = start.next_restart;
    // The last MCU boundary reached, where a later decode may go on. Inside an
    // MCU the predictors and the bits describe a block that is half read.
    let mut snapshot: Option<DecoderPosition> = None;
    // The last one before the first blank sector, once the decoder is past that.
    let mut before_blank = None;
    let mut is_past_blank = false;

    let stop = loop {
        if decoded >= geometry.total {
            break check_image_end(&mut reader, header, snapshot)?;
        }
        if restart_interval > 0
            && decoded > 0
            && decoded.is_multiple_of(u32::from(restart_interval))
        {
            // They run RST0 to RST7 in order. A stream that skips one is not
            // this scan.
            reader.align_to_byte();
            if reader.read_marker()? != Some(jpeg::RST0 + expected_restart) {
                break reader.stop_reason();
            }
            expected_restart = (expected_restart + 1) % 8;
            predictors = [0_i32; MAX_COMPONENTS];
            reader.pass_marker();
        }

        let (mut edges, mut spread) = (EdgeRows::default(), EMPTY_DC_RANGES);
        let unit = match odd {
            AnomalyPolicy::Tolerate => {
                decode_mcu(&mut reader, header, &mut predictors, &reach, |_, _| {})
            }
            AnomalyPolicy::Stop => decode_mcu(
                &mut reader,
                header,
                &mut predictors,
                &reach,
                |place, column| {
                    if let Some((least, greatest)) = spread.get_mut(place.component) {
                        (*least, *greatest) = ((*least).min(column[0]), (*greatest).max(column[0]));
                    }
                    header.add_to_edge_rows(&mut edges, place, column);
                },
            ),
        };
        let Some(sums) = unit else {
            reader.check_medium()?;
            break reader.stop_reason();
        };
        if odd == AnomalyPolicy::Stop && reader.has_stray_fill {
            break ScanStop::Broke;
        }
        decoded += 1;
        reader.return_whole_bytes();
        let at = reader.bytes.position();
        if at > reader.bytes.first_blank_sector && !is_past_blank {
            is_past_blank = true;
            before_blank = snapshot;
            if odd == AnomalyPolicy::Stop {
                break ScanStop::Broke;
            }
        }
        let behind = reader.position(predictors, decoded, expected_restart);
        snapshot = Some(behind);
        if !each(&DecodedMcu {
            dc_sums: sums,
            dc_ranges: spread,
            edge_rows: edges,
            next: behind,
        }) {
            break ScanStop::StoppedByCaller;
        }
    };

    reader.return_whole_bytes();
    let mut end = reader.bytes.position();
    if matches!(stop, ScanStop::Broke | ScanStop::Short | ScanStop::Long) {
        // An erased area reads as fill, or as flat blocks. Behind a scan that
        // broke off, it is no part of the image.
        end = (end - reader.fill_bytes).min(reader.bytes.first_blank_sector);
        if is_past_blank {
            snapshot = before_blank;
            decoded = snapshot.map_or(start.mcus_decoded, |last| last.state.mcus_decoded);
        }
    }
    Ok(ScanOutcome {
        mcus_decoded: decoded,
        mcus_required: geometry.total,
        mcus_per_row: geometry.per_row,
        mcu_height: geometry.height,
        mcu_width: geometry.width,
        restart_interval,
        width,
        height,
        end: ByteOffset::new(end),
        last_mcu_end: ByteOffset::new(snapshot.map_or(end, |last| last.byte_offset)),
        stop,
    })
}

/// How a scan ends once every MCU is accounted for, the `last` of them included. The
/// frame must end there.
fn check_image_end<R: Read + Seek>(
    reader: &mut BitReader<'_, '_, R>,
    header: &JpegHeader,
    last: Option<DecoderPosition>,
) -> Result<ScanStop, MediumError> {
    reader.align_to_byte();
    if reader.read_marker()? == Some(jpeg::EOI) {
        return Ok(ScanStop::Complete);
    }
    // A `DNL` segment may follow by the letter of T.81, and a frame that needs one
    // has stated its height already.
    let at = reader.bytes.position();
    let is_long = match last {
        Some(last) => has_more_mcus(reader.bytes, header, last)?,
        None => false,
    };
    reader.bytes.move_to(at);
    Ok(if is_long {
        ScanStop::Long
    } else {
        ScanStop::Broke
    })
}

/// Whether more MCUs follow the `last` one of a frame, up to the end of the image.
fn has_more_mcus<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    header: &JpegHeader,
    last: DecoderPosition,
) -> Result<bool, MediumError> {
    /// Most MCUs that are looked at. When more follow, an image is broken for the
    /// bytes they take.
    const MOST: usize = 512;

    // No MCU follows the last one of an interval, only a marker.
    let interval = u32::from(header.restart_interval);
    if interval > 0 && last.state.mcus_decoded.is_multiple_of(interval) {
        return Ok(false);
    }
    bytes.move_to(last.byte_offset);
    let mut reader = BitReader::new(bytes, last.state);
    let mut predictors = last.state.predictors;
    let mut end = None;
    for _ in 0..MOST {
        let unit = decode_mcu(
            &mut reader,
            header,
            &mut predictors,
            &NO_DC_LIMITS,
            |_, _| {},
        );
        if unit.is_none() {
            reader.check_medium()?;
            break;
        }
        reader.return_whole_bytes();
        end = Some(reader.bytes.position());
    }
    Ok(end.is_some_and(|end| reader.marker_at(end) == Some(jpeg::EOI)))
}

/// Which block of an MCU one is: of which component, and which of those.
#[derive(Clone, Copy)]
struct BlockIndex {
    component: usize,
    block: u32,
}

/// Decodes one minimum coded unit, and tells `each` what its blocks say; `None`
/// when the data is not one, or one of its DC values lies further from zero than
/// `reach`.
fn decode_mcu<R: Read + Seek>(
    reader: &mut BitReader<'_, '_, R>,
    header: &JpegHeader,
    predictors: &mut [i32; MAX_COMPONENTS],
    reach: &DcLimits,
    mut each: impl FnMut(BlockIndex, &VerticalCoefficients),
) -> Option<DcSums> {
    let JpegHeader { scan, tables, .. } = header;
    let mut sums: DcSums = [0; MAX_COMPONENTS];
    let entries = scan.components.iter().take(scan.count).zip(reach);
    let entries = entries.zip(predictors.iter_mut()).zip(&mut sums);
    for (component, (((entry, reach), predictor), sum)) in entries.enumerate() {
        let dc = tables.dc[entry.dc_table].as_ref()?;
        let ac = tables.ac[entry.ac_table].as_ref()?;
        for block in 0..entry.block_count {
            let mut column = VerticalCoefficients::default();
            decode_block(reader, dc, ac, predictor, |coefficient, raw, size| {
                if let Some(value) = column.get_mut(VERTICAL_INDEX[coefficient]) {
                    *value = sign_extend(raw, size);
                }
            })?;
            if predictor.saturating_abs() > *reach {
                return None;
            }
            column[0] = *predictor;
            each(BlockIndex { component, block }, &column);
            *sum = sum.wrapping_add(*predictor);
        }
    }
    Some(sums)
}

/// Which of `LINE_COEFFICIENTS` each coefficient of a block is, and more than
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

/// What `LINE_SHARES` become with the usual quantizers, without the DC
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

/// Decodes the coefficients of one 8x8 block and drops them, but for telling
/// `each` where every one behind the first lies, with its bits and how many they
/// are. After a wrong splice a code that is in no table, or a run that leaves the
/// block, comes within a handful of bytes.
fn decode_block<R: Read + Seek>(
    reader: &mut BitReader<'_, '_, R>,
    dc: &HuffmanTable,
    ac: &HuffmanTable,
    predictor: &mut i32,
    mut each: impl FnMut(usize, u32, u32),
) -> Option<()> {
    // DC coefficient: a category, then that many bits of difference.
    // Source: T.81 §F.2.2.1.
    let category = reader.read_symbol(dc)?;
    // The difference category cannot exceed the coefficient's bit width.
    if category > 15 {
        return None;
    }
    if category > 0 {
        let raw = reader.read_bits(u32::from(category))?;
        *predictor = predictor.wrapping_add(sign_extend(raw, u32::from(category)));
    }

    // AC coefficients: run-length pairs until end of block.
    // Source: T.81 §F.2.2.2.
    let mut coefficient = 1_usize;
    while coefficient < BLOCK_COEFFICIENTS {
        let symbol = reader.read_symbol(ac)?;
        let run = usize::from(symbol >> 4);
        let size = u32::from(symbol & 0x0F);
        if size == 0 {
            if run == 15 {
                // A run of sixteen zeroes, which still has to fit the block.
                coefficient += 16;
                continue;
            }
            // End of block.
            return Some(());
        }
        coefficient += run;
        if coefficient >= BLOCK_COEFFICIENTS {
            return None;
        }
        let raw = reader.read_bits(size)?;
        each(coefficient, raw, size);
        coefficient += 1;
    }
    (coefficient == BLOCK_COEFFICIENTS).then_some(())
}

/// Sign-extends a `size`-bit value the way T.81 §F.2.2.1 defines.
fn sign_extend(value: u32, size: u32) -> i32 {
    if size == 0 {
        return 0;
    }
    let threshold = 1_u32 << (size - 1);
    let value = i64::from(value);
    if value < i64::from(threshold) {
        i32::try_from(value - (1_i64 << size) + 1).unwrap_or(0)
    } else {
        i32::try_from(value).unwrap_or(0)
    }
}

/// How the frame's samples divide into minimum coded units.
#[derive(Clone, Copy, Debug)]
struct McuGeometry {
    per_row: u32,
    total: u32,
    /// Pixel rows and columns one MCU spans.
    height: u32,
    width: u32,
}

impl McuGeometry {
    /// Source: T.81 §A.2.2 (interleaved) and §A.2.3 (non-interleaved).
    fn new(frame: &Frame, scan: &ScanHeader) -> Option<Self> {
        let (across, down, rows, columns) = if scan.count == 1 {
            // A single-component scan is a grid of that component's blocks.
            let component = scan.components[0].component;
            let width = ceil_div(
                frame.width.checked_mul(component.horizontal)?,
                frame.max_horizontal,
            );
            let height = ceil_div(
                frame.height.checked_mul(component.vertical)?,
                frame.max_vertical,
            );
            (
                ceil_div(width, BLOCK_SAMPLES),
                ceil_div(height, BLOCK_SAMPLES),
                BLOCK_SAMPLES.checked_mul(frame.max_vertical)? / component.vertical.max(1),
                BLOCK_SAMPLES.checked_mul(frame.max_horizontal)? / component.horizontal.max(1),
            )
        } else {
            let mcu_width = BLOCK_SAMPLES.checked_mul(frame.max_horizontal)?;
            let mcu_height = BLOCK_SAMPLES.checked_mul(frame.max_vertical)?;
            (
                ceil_div(frame.width, mcu_width),
                ceil_div(frame.height, mcu_height),
                mcu_height,
                mcu_width,
            )
        };
        let total = across.checked_mul(down)?;
        if total == 0 || total > MAX_MCUS {
            return None;
        }
        Some(Self {
            per_row: across,
            total,
            height: rows.max(1),
            width: columns.max(1),
        })
    }
}

fn ceil_div(value: u32, divisor: u32) -> u32 {
    if divisor == 0 {
        return 0;
    }
    value.div_ceil(divisor)
}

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
