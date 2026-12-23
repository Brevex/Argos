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
//!
//! Coefficients are decoded and dropped: the question is whether the bits are a
//! scan, not what it looks like. The frames it knows are the baseline and
//! extended sequential Huffman ones (`SOF0`, `SOF1`) that have all their
//! components in one scan. Any other is [`ScanStop::Unsupported`] and is not
//! reassembled, because nothing here could check it.

use std::io::{Read, Seek};

use super::{Bytes, Scratch, jpeg};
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
    pub mcus_across: u32,
    /// Pixel rows one MCU spans.
    pub mcu_rows: u32,
    /// Pixel columns one MCU spans.
    pub mcu_columns: u32,
    /// Pixel width the frame header declares, zero when no frame was parsed.
    /// Known before any of the data is decoded, and so for an image that never
    /// completes.
    pub width: u32,
    /// Pixel height the frame header declares. Zero when no frame was parsed.
    pub height: u32,
    /// MCU the decoder was at as the stream crossed each watched offset, in the
    /// order they were given. Zero for one it never crossed.
    pub seam_mcus: [u32; MAX_SEAMS],
    /// How many entries of [`ScanOutcome::seam_mcus`] are meaningful.
    pub seams: usize,
    /// First byte past the last one the decoder consumed, those it read while
    /// failing included: where the stream stopped being this image.
    pub end: ByteOffset,
    /// First byte past the last whole MCU: where the picture itself stops. A
    /// part of an image ends here, or it would carry a tail of whatever
    /// followed it on the medium.
    pub settled: ByteOffset,
    /// Why it stopped.
    pub stop: ScanStop,
    /// MCUs between the restart markers the frame declares, zero when it
    /// declares none (see
    /// [`Broken::restarts`](super::reassemble::Broken::restarts)).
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

    /// Where a join right before the MCU at `index` shows.
    #[must_use]
    pub fn seam_at(&self, index: u32) -> Seam {
        let across = self.mcus_across.max(1);
        Seam {
            row: (index / across).saturating_mul(self.mcu_rows),
            column: (index % across).saturating_mul(self.mcu_columns),
            unit_rows: self.mcu_rows,
        }
    }

    /// Where every watched offset the decoder crossed shows.
    #[must_use]
    pub fn seam_lines(&self) -> Vec<Seam> {
        self.seam_mcus[..self.seams]
            .iter()
            .filter(|mcu| **mcu > 0)
            .map(|mcu| self.seam_at(*mcu))
            .collect()
    }

    /// An outcome describing a candidate nothing could be established about.
    fn nothing(end: u64, restart_interval: u16, stop: ScanStop) -> Self {
        Self {
            mcus_decoded: 0,
            mcus_required: 0,
            mcus_across: 0,
            mcu_rows: 0,
            mcu_columns: 0,
            width: 0,
            height: 0,
            seam_mcus: [0; MAX_SEAMS],
            seams: 0,
            end: ByteOffset::new(end),
            settled: ByteOffset::new(end),
            stop,
            restart_interval,
        }
    }
}

/// Where in the picture a join shows: along the top of the MCUs behind it.
///
/// Those run to the end of the row they begin in, and fill the rows below. So
/// the line has a step: from `column` on it lies at `row`, and before that one
/// row of MCUs further down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seam {
    /// Pixel row where the first MCU behind the join starts.
    pub row: u32,
    /// Pixel column where it starts.
    pub column: u32,
    /// Pixel rows one MCU spans.
    pub unit_rows: u32,
}

/// Joins one scan can watch: those of the longest assembly a search makes.
pub const MAX_SEAMS: usize = 15;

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
    scan_watching(src, start, limit, &[], scratch)
}

/// Decodes as [`scan`] does, and tells which MCU the decoder was at as the
/// stream crossed each offset in `watch`.
///
/// The offsets are relative to `start` and ascending, and past [`MAX_SEAMS`]
/// they are ignored. They are the joins of an assembly. All of them are
/// reported, because one bad join makes the whole of it a fabrication.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn scan_watching<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    watch: &[u64],
    scratch: &mut Scratch,
) -> Result<ScanOutcome, MediumError> {
    let Scratch { stream, seg, .. } = scratch;
    let mut bytes = Bytes::new(src, start.get(), limit, stream);
    let header = match parse_header(&mut bytes, seg)? {
        Ok(header) => header,
        Err(outcome) => return Ok(outcome),
    };
    let (outcome, _) = decode_scan(
        &mut bytes,
        &header,
        Cursor::default(),
        watch,
        start.get(),
        Blank::MayPass,
    )?;
    Ok(outcome)
}

/// A decode stopped inside a fragment, ready to be carried on over whatever
/// follows.
///
/// A search proposes thousands of continuations for one fragment. Decoded once
/// by [`resume_at`] and restored for each by [`scan_resumed`], a fragment of a
/// megabyte costs its size once, and each continuation costs its own.
#[derive(Clone, Debug)]
pub struct Resume {
    header: Header,
    cursor: Cursor,
    /// Offset of the first byte the resumed decode has to read: the last MCU
    /// boundary before the end of the fragment, so at most one MCU is read
    /// again.
    replay_from: u64,
}

impl Resume {
    /// Where the resumed decode has to start reading.
    #[must_use]
    pub fn replay_from(&self) -> ByteOffset {
        ByteOffset::new(self.replay_from)
    }

    /// MCUs already accounted for when the decode stopped here.
    #[must_use]
    pub fn mcus_decoded(&self) -> u32 {
        self.cursor.decoded
    }

    /// MCUs the frame requires in total.
    #[must_use]
    pub fn mcus_required(&self) -> u32 {
        self.header.geometry.total
    }

    /// Pixel dimensions the frame header declares.
    #[must_use]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.header.width, self.header.height)
    }

    /// The same decode carried on to `reached`, whose offsets count from where
    /// this one stands. Costs one copy of the tables.
    #[must_use]
    pub fn carry(&self, reached: Reached) -> Self {
        Self {
            header: self.header.clone(),
            cursor: reached.cursor,
            replay_from: self.replay_from.saturating_add(reached.at),
        }
    }
}

/// Decodes the image at `start` up to `until`, keeping the position.
///
/// `None` when not one whole MCU decoded: no frame, one with a coding this
/// decoder does not know, or too few bytes.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn resume_at<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    until: u64,
    scratch: &mut Scratch,
) -> Result<Option<Resume>, MediumError> {
    if until <= start.get() {
        return Ok(None);
    }
    let Scratch { stream, seg, .. } = scratch;
    let mut bytes = Bytes::new(src, start.get(), until, stream);
    let Ok(header) = parse_header(&mut bytes, seg)? else {
        return Ok(None);
    };
    let (_, snapshot) = decode_scan(
        &mut bytes,
        &header,
        Cursor::default(),
        &[],
        start.get(),
        Blank::MayPass,
    )?;
    Ok(snapshot.map(|snapshot| Resume {
        header,
        cursor: snapshot.cursor,
        replay_from: snapshot.at,
    }))
}

/// Carries a [`Resume`] on over `src`, which holds the bytes to replay followed
/// by the continuation to test. That begins at `joined_at`, and where a sector
/// of the medium does.
///
/// It stops at the first blank sector. An erased area decodes as flat blocks
/// for megabytes, and a search would pay for them at every continuation that
/// runs into one.
///
/// The offsets returned are those of that stream. The MCUs count from the start
/// of the image, as those of an unresumed scan do.
///
/// The second half of the answer is where the decode got to, for a caller that
/// keeps this continuation and goes on from there. `None` when it passed no MCU
/// boundary, so that the place to go on from is still the one it resumed at.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn scan_resumed<R: Read + Seek>(
    resume: &Resume,
    src: &mut R,
    joined_at: u64,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<(ScanOutcome, Option<Reached>), MediumError> {
    let Scratch { stream, .. } = scratch;
    let mut bytes = Bytes::new(src, 0, limit, stream);
    bytes.align_sectors(joined_at);
    let (outcome, snapshot) = decode_scan(
        &mut bytes,
        &resume.header,
        resume.cursor,
        &[],
        0,
        Blank::Ends,
    )?;
    let reached = snapshot.map(|snapshot| Reached {
        cursor: snapshot.cursor,
        at: snapshot.at,
    });
    Ok((outcome, reached))
}

/// What the headers of the image settled, shared by every decode resumed inside
/// it. Building the Huffman tables is the expensive half; the position is
/// copied.
#[derive(Clone, Debug)]
struct Header {
    scan: ScanHeader,
    tables: Tables,
    geometry: McuGeometry,
    restart_interval: u16,
    width: u32,
    height: u32,
}

/// How far a scan had got, with all it takes to go on from there.
#[derive(Clone, Copy, Debug, Default)]
struct Cursor {
    predictors: [i32; MAX_COMPONENTS],
    decoded: u32,
    expected_restart: u8,
    /// Bits pulled but not yet consumed, most significant first.
    accumulator: u64,
    /// How many of `accumulator`'s low bits are valid.
    bits: u32,
    halt: Halt,
}

/// How far a resumed decode got, for carrying it on again from there.
///
/// Only the position: the tables of the [`Resume`] it came from do not change
/// as the decode advances.
#[derive(Clone, Copy, Debug)]
pub struct Reached {
    cursor: Cursor,
    /// First byte the decode had not consumed, counted in the resumed stream.
    at: u64,
}

/// A decode position at an MCU boundary, and where on the medium it sits.
#[derive(Clone, Copy)]
struct Snapshot {
    cursor: Cursor,
    /// First byte the decode had not consumed.
    at: u64,
}

/// Walks the marker segments up to and including `SOS`. The other half of the
/// answer is what there is to say of an image that ends the matter there.
fn parse_header<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    seg: &mut Vec<u8>,
) -> Result<Result<Header, ScanOutcome>, MediumError> {
    let mut tables = Tables::default();
    let mut frame: Option<Frame> = None;
    let mut restart_interval = 0_u16;
    // Whether the frame is progressive, lossless, hierarchical or arithmetic.
    let mut is_foreign = false;
    let mut stop = ScanStop::Broke;

    let mut goes_on = jpeg::starts_image(bytes)?;
    while goes_on && let Some(code) = jpeg::marker(bytes)? {
        goes_on = match code {
            jpeg::DHT => jpeg::read_segment(bytes, seg)? && tables.absorb(seg).is_some(),
            jpeg::DRI => {
                let interval = jpeg::read_interval(bytes)?;
                restart_interval = interval.unwrap_or(0);
                interval.is_some()
            }
            // Baseline and extended sequential, Huffman coded.
            jpeg::SOF0 | jpeg::SOF1 => {
                frame = if jpeg::read_segment(bytes, seg)? {
                    Frame::parse(seg)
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
                if scan.count < frame.count || !tables.hold_those_of(&scan) {
                    stop = ScanStop::Unsupported;
                    break;
                }
                let Some(geometry) = McuGeometry::of(&frame, &scan) else {
                    break;
                };
                return Ok(Ok(Header {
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
            jpeg::DQT | jpeg::DNL | jpeg::JPG | jpeg::DAC | 0xE0..=0xEF | jpeg::COM => {
                jpeg::skip_segment(bytes)?
            }
            _ => false,
        };
    }
    let end = bytes.pos();
    Ok(Err(ScanOutcome::nothing(end, restart_interval, stop)))
}

/// The frame header's geometry and components.
#[derive(Clone, Copy, Debug)]
struct Frame {
    width: u32,
    height: u32,
    components: [Component; MAX_COMPONENTS],
    count: usize,
    hmax: u32,
    vmax: u32,
}

#[derive(Clone, Copy, Debug, Default)]
struct Component {
    id: u8,
    horizontal: u32,
    vertical: u32,
}

impl Frame {
    /// Parses an `SOFn` payload: precision, dimensions, then for each component
    /// its id, packed sampling factors and quantisation table. Source: T.81
    /// §B.2.2.
    fn parse(payload: &[u8]) -> Option<Self> {
        // Precision at 0 is not used here; dimensions follow it.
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
            if horizontal == 0
                || vertical == 0
                || horizontal > MAX_SAMPLING
                || vertical > MAX_SAMPLING
            {
                return None;
            }
            *component = Component {
                id: *payload.get(at)?,
                horizontal,
                vertical,
            };
            hmax = hmax.max(horizontal);
            vmax = vmax.max(vertical);
        }

        Some(Self {
            width,
            height,
            components,
            count,
            hmax,
            vmax,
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
    entries: [ScanComponent; MAX_COMPONENTS],
    count: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct ScanComponent {
    component: Component,
    dc_table: usize,
    ac_table: usize,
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
            *entry = ScanComponent {
                component: frame.component(*payload.get(at)?)?,
                dc_table,
                ac_table,
            };
        }
        Some(Self { entries, count })
    }
}

/// The Huffman tables a frame has declared so far.
#[derive(Clone, Debug, Default)]
struct Tables {
    dc: [Option<HuffTable>; MAX_TABLES],
    ac: [Option<HuffTable>; MAX_TABLES],
}

impl Tables {
    /// Whether every table `scan` uses has been declared. A frame of a video can
    /// leave them out.
    fn hold_those_of(&self, scan: &ScanHeader) -> bool {
        let mut entries = scan.entries.iter().take(scan.count);
        entries.all(|entry| self.dc[entry.dc_table].is_some() && self.ac[entry.ac_table].is_some())
    }

    /// Absorbs a `DHT` payload, which may hold several tables back to back.
    /// Source: T.81 §B.2.4.2.
    fn absorb(&mut self, payload: &[u8]) -> Option<()> {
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
            let table = HuffTable::build(counts, values)?;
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
struct HuffTable {
    /// Symbol and code length for every `LUT_BITS`-bit prefix, packed as
    /// `(length << 8) | symbol`, or [`LUT_MISS`].
    lut: [u16; LUT_SIZE],
    /// Smallest code of each length, indexed by length.
    mincode: [i32; MAX_CODE_BITS + 1],
    /// Largest code of each length; `-1` when the length has no codes.
    maxcode: [i32; MAX_CODE_BITS + 1],
    /// Index into `values` of the first symbol of each length.
    valptr: [usize; MAX_CODE_BITS + 1],
    values: [u8; MAX_SYMBOLS],
    symbols: usize,
}

impl HuffTable {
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
            mincode,
            maxcode,
            valptr,
            values: symbols,
            symbols: taken,
        };
        table.fill_lut();
        Some(table)
    }

    /// Records, for every short prefix, what the walk over the code would
    /// decide.
    ///
    /// A code of `length` bits answers for every prefix that begins with it.
    /// One the walk would refuse, because its symbol lies outside the table,
    /// stays [`LUT_MISS`].
    fn fill_lut(&mut self) {
        for length in 1..=LUT_BITS as usize {
            if self.maxcode[length] < 0 {
                continue;
            }
            for code in self.mincode[length]..=self.maxcode[length] {
                let Ok(offset) = usize::try_from(code - self.mincode[length]) else {
                    continue;
                };
                let Some(symbol) = self
                    .valptr
                    .get(length)
                    .and_then(|base| base.checked_add(offset))
                    .filter(|at| *at < self.symbols)
                    .and_then(|at| self.values.get(at))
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
/// handed back ([`BitReader::settle`]) wherever that position is looked at.
struct BitReader<'a, 'b, R> {
    bytes: &'a mut Bytes<'b, R>,
    /// Bits pulled but not yet consumed, most significant first.
    accumulator: u64,
    /// How many of `accumulator`'s low bits are valid.
    bits: u32,
    /// Whole bytes at the end of `accumulator` that a fast refill pulled, which
    /// [`BitReader::settle`] may give back. Each took one byte of the source;
    /// one the slow path pulled may have taken two, as `FF 00`, and is not
    /// counted.
    clean: u32,
    halt: Halt,
    /// Fill bytes in the marker that ended the data.
    fill: u64,
}

impl<'a, 'b, R: Read + Seek> BitReader<'a, 'b, R> {
    /// A reader carrying on from where `cursor` left off, leftover bits
    /// included: an MCU rarely ends on a byte.
    fn resuming(bytes: &'a mut Bytes<'b, R>, cursor: Cursor) -> Self {
        Self {
            bytes,
            accumulator: cursor.accumulator,
            bits: cursor.bits,
            // A cursor is taken settled, with no whole byte to hand back.
            clean: 0,
            halt: cursor.halt,
            fill: 0,
        }
    }

    /// Pulls [`FAST_FILL_BYTES`] at once when none of them is `0xFF`. Called
    /// only with an empty accumulator, so that everything in it is whole, clean
    /// bytes and [`BitReader::settle`] can count them.
    #[inline]
    fn fast_fill(&mut self) -> bool {
        debug_assert_eq!(self.bits, 0, "a fast refill assumes an empty accumulator");
        let Some(packed) = self.bytes.take_clean(FAST_FILL_BYTES as usize) else {
            return false;
        };
        self.accumulator = packed;
        self.bits = FAST_FILL_BYTES * 8;
        self.clean = FAST_FILL_BYTES;
        true
    }

    /// Gives back every whole buffered byte. At every MCU boundary, where the
    /// position is looked at, the reader is then within one byte of what was
    /// really consumed.
    #[inline]
    fn settle(&mut self) {
        let whole = (self.bits / 8).min(self.clean);
        if whole == 0 {
            return;
        }
        let shift = whole * 8;
        self.bytes.rewind(whole as usize);
        self.accumulator >>= shift;
        self.bits -= shift;
        self.clean -= whole;
    }

    /// Pulls the next byte of entropy data, resolving `FF 00` and noting the
    /// marker that ends the scan. Source: T.81 §B.1.1.5.
    fn next_data_byte(&mut self) -> Result<Option<u8>, MediumError> {
        if self.halt != Halt::None {
            return Ok(None);
        }
        match self.bytes.next()? {
            // It introduces either stuffing, fill bytes, or a marker.
            Some(0xFF) => {}
            Some(byte) => return Ok(Some(byte)),
            None => {
                self.halt = Halt::Ended;
                return Ok(None);
            }
        }
        let second = self.bytes.pos();
        let code = jpeg::marker_code(self.bytes)?;
        if code == Some(0x00) {
            return Ok(Some(0xFF));
        }
        self.end(code, second);
        Ok(None)
    }

    /// Notes the marker that ended the data and was just read. Without fill,
    /// its second byte was at `second` and its last.
    // Out of line, because inlined it slows the loop that reads the bytes.
    #[inline(never)]
    fn end(&mut self, code: Option<u8>, second: u64) {
        self.halt = code.map_or(Halt::Ended, Halt::Marker);
        self.fill = self.bytes.pos().saturating_sub(second + 1);
    }

    /// One bit, most significant first; `None` once the data ends.
    #[inline]
    fn bit(&mut self) -> Result<Option<u32>, MediumError> {
        if self.bits == 0 && !self.fast_fill() {
            let Some(byte) = self.next_data_byte()? else {
                return Ok(None);
            };
            self.accumulator = u64::from(byte);
            self.bits = 8;
            self.clean = 0;
        }
        self.bits -= 1;
        Ok(Some(((self.accumulator >> self.bits) & 1) as u32))
    }

    /// `count` bits as an unsigned value: in one piece when they are buffered,
    /// and otherwise bit by bit, which refills and meets the markers.
    #[inline]
    fn receive(&mut self, count: u32) -> Result<Option<u32>, MediumError> {
        if count == 0 {
            return Ok(Some(0));
        }
        if self.bits >= count {
            self.bits -= count;
            let mask = (1_u64 << count) - 1;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "count is at most the 16 bits a coefficient category can ask for"
            )]
            return Ok(Some(((self.accumulator >> self.bits) & mask) as u32));
        }
        let mut value = 0_u32;
        for _ in 0..count {
            let Some(bit) = self.bit()? else {
                return Ok(None);
            };
            value = (value << 1) | bit;
        }
        Ok(Some(value))
    }

    /// Decodes one Huffman-coded symbol. Source: T.81 §F.2.2.3.
    ///
    /// Most codes are short and buffered, and the lookup resolves them without
    /// reading anything. The walk below decides the others.
    #[inline]
    fn symbol(&mut self, table: &HuffTable) -> Result<Option<u8>, MediumError> {
        if self.bits >= LUT_BITS {
            // The mask bounds the value to LUT_SIZE, so the table indexes it.
            let prefix = usize::try_from(
                (self.accumulator >> (self.bits - LUT_BITS)) & (LUT_SIZE as u64 - 1),
            )
            .unwrap_or(0);
            let entry = table.lut[prefix];
            if entry != LUT_MISS {
                self.bits -= u32::from(entry >> 8);
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "the low byte of the entry is the symbol"
                )]
                return Ok(Some(entry as u8));
            }
        }
        let mut code = 0_i32;
        for length in 1..=MAX_CODE_BITS {
            let Some(bit) = self.bit()? else {
                return Ok(None);
            };
            code = (code << 1) | i32::try_from(bit).unwrap_or(0);
            if table.maxcode[length] >= code {
                let offset = usize::try_from(code - table.mincode[length]).unwrap_or(usize::MAX);
                return Ok(table
                    .valptr
                    .get(length)
                    .and_then(|base| base.checked_add(offset))
                    .filter(|at| *at < table.symbols)
                    .and_then(|at| table.values.get(at))
                    .copied());
            }
        }
        // Sixteen bits without matching a code: not this table's data.
        Ok(None)
    }

    /// Drops the bits up to the next byte boundary, as a restart marker or the
    /// end of a scan requires. Source: T.81 §B.1.1.5.
    fn align(&mut self) {
        // First the whole bytes go back, or they would be dropped with the
        // bits.
        self.settle();
        self.bits = 0;
        self.clean = 0;
    }

    /// The marker that stopped the scan, read now if it has not been met yet.
    fn marker(&mut self) -> Result<Option<u8>, MediumError> {
        if self.halt == Halt::None {
            // Nothing has ended the data yet, so the next bytes must be the
            // marker.
            self.align();
            let second = self.bytes.pos() + 1;
            let code = jpeg::marker(self.bytes)?;
            self.end(code, second);
        }
        Ok(match self.halt {
            Halt::Marker(code) => Some(code),
            Halt::Ended | Halt::None => None,
        })
    }

    /// Clears a consumed restart marker so decoding can resume after it.
    fn resume(&mut self) {
        if matches!(self.halt, Halt::Marker(_)) {
            self.halt = Halt::None;
            self.fill = 0;
        }
        self.align();
    }
}

/// What a decode does at a sector that holds one value throughout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Blank {
    /// It goes on, since a flat picture can hold one, and an image that decodes
    /// to its end keeps all of it.
    MayPass,
    /// It ends there.
    Ends,
}

/// Decodes the scan, returning how much of the frame it accounted for.
fn decode_scan<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    header: &Header,
    start: Cursor,
    watch: &[u64],
    origin: u64,
    blank: Blank,
) -> Result<(ScanOutcome, Option<Snapshot>), MediumError> {
    let Header {
        scan,
        tables,
        geometry,
        restart_interval,
        ..
    } = header;

    let geometry = *geometry;
    let restart_interval = *restart_interval;
    let (width, height) = (header.width, header.height);

    bytes.watch_for_blank();
    let mut reader = BitReader::resuming(bytes, start);
    let mut predictors = start.predictors;
    let mut decoded = start.decoded;
    let mut expected_restart = start.expected_restart;
    // Absolute offsets of the joins to watch, and the MCU the decoder was at as
    // it crossed each.
    let mut watched = [0_u64; MAX_SEAMS];
    let seams = watch.len().min(MAX_SEAMS);
    for (slot, at) in watched[..seams].iter_mut().zip(watch) {
        *slot = origin.saturating_add(*at);
    }
    let mut seam_mcus = [0_u32; MAX_SEAMS];
    let mut crossed = 0_usize;
    // The last MCU boundary reached, where a later decode may go on. Inside an
    // MCU the predictors and the bits describe a block that is half read.
    let mut snapshot: Option<Snapshot> = None;
    // The last one before the first blank sector, once the decoder is past that.
    let mut before_blank = None;
    let mut is_past_blank = false;

    let stop = loop {
        if decoded >= geometry.total {
            // Every MCU accounted for; the frame must now end.
            reader.align();
            break match reader.marker()? {
                Some(jpeg::EOI) => ScanStop::Complete,
                // A `DNL` segment may follow by the letter of T.81, and a frame
                // that needs one has stated its height already.
                _ => ScanStop::Broke,
            };
        }
        if restart_interval > 0
            && decoded > 0
            && decoded.is_multiple_of(u32::from(restart_interval))
        {
            // They run RST0 to RST7 in order. A stream that skips one is not
            // this scan.
            reader.align();
            if reader.marker()? != Some(jpeg::RST0 + expected_restart) {
                break ScanStop::Broke;
            }
            expected_restart = (expected_restart + 1) % 8;
            predictors = [0_i32; MAX_COMPONENTS];
            reader.resume();
        }

        if !decode_mcu(&mut reader, scan, tables, &mut predictors)? {
            break ScanStop::Broke;
        }
        decoded += 1;
        reader.settle();
        let at = reader.bytes.pos();
        if at > reader.bytes.blank && !is_past_blank {
            is_past_blank = true;
            before_blank = snapshot;
            if blank == Blank::Ends {
                break ScanStop::Broke;
            }
        }
        snapshot = Some(Snapshot {
            cursor: Cursor {
                predictors,
                decoded,
                expected_restart,
                accumulator: reader.accumulator,
                bits: reader.bits,
                halt: reader.halt,
            },
            at,
        });
        // The boundaries ascend, so each is crossed in turn.
        while crossed < seams && at >= watched[crossed] {
            seam_mcus[crossed] = decoded;
            crossed += 1;
        }
    };

    reader.settle();
    let mut end = reader.bytes.pos();
    if stop == ScanStop::Broke {
        // An erased area reads as fill, or as flat blocks. Behind a scan that
        // broke off, it is no part of the image.
        end = (end - reader.fill).min(reader.bytes.blank);
        if is_past_blank {
            snapshot = before_blank;
            decoded = snapshot.map_or(start.decoded, |last| last.cursor.decoded);
        }
    }
    let outcome = ScanOutcome {
        mcus_decoded: decoded,
        mcus_required: geometry.total,
        mcus_across: geometry.across,
        mcu_rows: geometry.rows,
        mcu_columns: geometry.columns,
        restart_interval,
        width,
        height,
        seam_mcus,
        seams,
        end: ByteOffset::new(end),
        settled: ByteOffset::new(snapshot.map_or(end, |last| last.at)),
        stop,
    };
    Ok((outcome, snapshot))
}

/// Decodes one minimum coded unit; `false` when the data is not one.
fn decode_mcu<R: Read + Seek>(
    reader: &mut BitReader<'_, '_, R>,
    scan: &ScanHeader,
    tables: &Tables,
    predictors: &mut [i32; MAX_COMPONENTS],
) -> Result<bool, MediumError> {
    for (entry, predictor) in scan
        .entries
        .iter()
        .take(scan.count)
        .zip(predictors.iter_mut())
    {
        let (Some(dc), Some(ac)) = (
            tables.dc[entry.dc_table].as_ref(),
            tables.ac[entry.ac_table].as_ref(),
        ) else {
            return Ok(false);
        };
        // An interleaved scan carries a component's sampling factors' worth of
        // blocks per MCU, and a scan of one component one.
        let blocks = if scan.count == 1 {
            1
        } else {
            entry.component.horizontal * entry.component.vertical
        };
        for _ in 0..blocks {
            if !decode_block(reader, dc, ac, predictor)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Decodes the coefficients of one 8x8 block and drops them. After a wrong
/// splice a code that is in no table, or a run that leaves the block, comes
/// within a handful of bytes.
fn decode_block<R: Read + Seek>(
    reader: &mut BitReader<'_, '_, R>,
    dc: &HuffTable,
    ac: &HuffTable,
    predictor: &mut i32,
) -> Result<bool, MediumError> {
    // DC coefficient: a category, then that many bits of difference.
    // Source: T.81 §F.2.2.1.
    let Some(category) = reader.symbol(dc)? else {
        return Ok(false);
    };
    // The difference category cannot exceed the coefficient's bit width.
    if category > 15 {
        return Ok(false);
    }
    if category > 0 {
        let Some(raw) = reader.receive(u32::from(category))? else {
            return Ok(false);
        };
        *predictor = predictor.wrapping_add(extend(raw, u32::from(category)));
    }

    // AC coefficients: run-length pairs until end of block.
    // Source: T.81 §F.2.2.2.
    let mut coefficient = 1_usize;
    while coefficient < BLOCK_COEFFICIENTS {
        let Some(symbol) = reader.symbol(ac)? else {
            return Ok(false);
        };
        let run = usize::from(symbol >> 4);
        let size = u32::from(symbol & 0x0F);
        if size == 0 {
            if run == 15 {
                // A run of sixteen zeroes, which still has to fit the block.
                coefficient += 16;
                continue;
            }
            // End of block.
            return Ok(true);
        }
        coefficient += run;
        if coefficient >= BLOCK_COEFFICIENTS {
            return Ok(false);
        }
        if reader.receive(size)?.is_none() {
            return Ok(false);
        }
        coefficient += 1;
    }
    Ok(coefficient == BLOCK_COEFFICIENTS)
}

/// Sign-extends a `size`-bit value the way T.81 §F.2.2.1 defines.
fn extend(value: u32, size: u32) -> i32 {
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
    across: u32,
    total: u32,
    /// Pixel rows and columns one MCU spans.
    rows: u32,
    columns: u32,
}

impl McuGeometry {
    /// Source: T.81 §A.2.2 (interleaved) and §A.2.3 (non-interleaved).
    fn of(frame: &Frame, scan: &ScanHeader) -> Option<Self> {
        let (across, down, rows, columns) = if scan.count == 1 {
            // A single-component scan is a grid of that component's blocks.
            let component = scan.entries[0].component;
            let width = ceil_div(frame.width.checked_mul(component.horizontal)?, frame.hmax);
            let height = ceil_div(frame.height.checked_mul(component.vertical)?, frame.vmax);
            (
                ceil_div(width, BLOCK_SAMPLES),
                ceil_div(height, BLOCK_SAMPLES),
                BLOCK_SAMPLES.checked_mul(frame.vmax)? / component.vertical.max(1),
                BLOCK_SAMPLES.checked_mul(frame.hmax)? / component.horizontal.max(1),
            )
        } else {
            let mcu_width = BLOCK_SAMPLES.checked_mul(frame.hmax)?;
            let mcu_height = BLOCK_SAMPLES.checked_mul(frame.vmax)?;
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
            across,
            total,
            rows: rows.max(1),
            columns: columns.max(1),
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
    use super::{HuffTable, LUT_BITS, LUT_MISS, LUT_SIZE, MAX_CODE_BITS};

    /// What the walk of T.81 §F.2.2.3 decides for a short prefix, written a
    /// second time from the loop in [`BitReader::symbol`], so that the lookup
    /// is compared with something other than itself.
    fn canonical(table: &HuffTable, prefix: u16) -> Option<(u8, u32)> {
        let mut code = 0_i32;
        for length in 1..=LUT_BITS as usize {
            let bit = i32::from((prefix >> (LUT_BITS as usize - length)) & 1);
            code = (code << 1) | bit;
            if table.maxcode[length] >= code {
                let offset = usize::try_from(code - table.mincode[length]).unwrap_or(usize::MAX);
                let symbol = table
                    .valptr
                    .get(length)
                    .and_then(|base| base.checked_add(offset))
                    .filter(|at| *at < table.symbols)
                    .and_then(|at| table.values.get(at))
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
    fn tables() -> Vec<HuffTable> {
        let mut built = Vec::new();
        let values: Vec<u8> = (0..=255_u8).collect();

        for length in 1..=MAX_CODE_BITS {
            let mut counts = [0_u8; MAX_CODE_BITS];
            let available = 1_usize << length.min(8);
            counts[length - 1] = u8::try_from(available.min(255)).unwrap_or(255);
            if let Some(table) = HuffTable::build(&counts, &values) {
                built.push(table);
            }
        }

        // One code of every length.
        let spread = [1_u8; MAX_CODE_BITS];
        if let Some(table) = HuffTable::build(&spread, &values) {
            built.push(table);
        }

        // Counts that promise more symbols than there are, which the walk
        // refuses.
        let mut greedy = [0_u8; MAX_CODE_BITS];
        greedy[7] = 200;
        if let Some(table) = HuffTable::build(&greedy, &values[..4]) {
            built.push(table);
        }

        assert!(built.len() > 4, "the shapes must actually build");
        built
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
