//! Shows pieces of photographs whose header is gone.
//!
//! The header of a JPEG has the tables that its data is read with, and says how
//! large the picture is. Cameras write the same tables, nearly all of them. So the
//! header of one photograph reads the data of others, and a [`Lender`] is that. Where
//! none is left there is what most cameras write ([`Lender::typical`]). How wide the
//! picture is the data says itself, because each row of it goes on from the one above.
//!
//! What it does not say is where in its picture a piece belongs. So each is shown as a
//! picture of its own, as wide as its photograph and as high as the piece is
//! ([`pieces`]). Of its levels it says how far one is from the next, in steps that only
//! the header has the size of. So the picture is as bright as leaves all of it between
//! black and white. When it takes up less of that than a photograph does, or more than
//! there is, the steps are others, and are multiplied until it does not. Behind a restart
//! marker the data says how bright it is.
//!
//! A header can also have lost its front alone. Cameras write what reads the data at its
//! end, behind the thumbnail. What is left then says all that a decoder has to know, and the
//! photograph comes back as it was, up to where something else is gone of it.
//!
//! Reference: Uzun & Sencar, *Carving Orphaned JPEG File Fragments*, IEEE TIFS
//! 10(8), 2015, which takes the tables from a large collection of photographs.

use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::ops::{Range, RangeInclusive};

use super::compose::{Entered, Units, compose};
use super::entropy::{DcValues, Header, LEVELS, MIDDLE_LEVEL};
use super::evidence::{Look, count, mean, real};
use super::join::{self, Photograph};
use super::raster::Raster;
use super::reassemble::{Assembled, Cost, Grids};
use super::rebuild::Border;
use super::strands::Stray;
use super::{Bytes, SECTOR_BYTES, Scratch, Verdict, jpeg};
use crate::finding::{ByteOffset, ByteRange, Lent, MediumError, Rest, Spans};

/// Most bytes that the segments of a header have together which say how its data is
/// read (`A-BOUNDED-ALLOC`). Those of a camera have less than one kilobyte.
const MAX_HEADER_BYTES: usize = 1 << 16;

/// Bytes of a stray that are read at a time, its last ones. No piece of a photograph
/// is longer.
const READ_BYTES: u64 = 16 * 1024 * 1024;

/// Most units of a piece, as many as a photograph of 16 megapixels has. A longer one is
/// shown in parts.
const MAX_UNITS: usize = 1 << 16;

/// Units that are asked at the most how wide their picture is.
const MOST_ASKED: usize = 1 << 15;

/// Pixel columns that the picture of a piece has at the least. Smaller ones are those of
/// web pages and thumbnails, and a part of one shows nothing.
const LEAST_COLUMNS: u32 = 640;

/// Pixel columns that a picture has at the most.
const MOST_COLUMNS: u32 = 6400;

/// Pixel rows of the smallest piece that is worth a file, and which part of its columns
/// they are at the least: a twentieth of a picture that is three quarters as high as it
/// is wide.
const LEAST_ROWS: u32 = 64;
const COLUMNS_TO_A_ROW: u32 = 27;

/// Which part of what lies between black and white the picture of a piece takes up with the
/// header of its camera. For one in twenty that have a twentieth of a photograph it is less.
const LIKELY: RangeInclusive<f64> = 0.4..=1.0;

/// What an image begins with. Source: T.81 §B.2.1.
const START: [u8; 2] = [0xFF, jpeg::SOI];

/// The header of a photograph, for reading the data of others.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lender {
    /// Its segments that say how the data is read, from the first marker on, for a picture
    /// of no size.
    bytes: Box<[u8]>,
    /// Where in these the height of the picture stands, and behind it the width.
    size_at: usize,
    /// Pixel columns of its own picture.
    width: u16,
    /// Pixel columns and rows of a unit.
    unit: (u32, u32),
    origin: Origin,
}

/// Where a [`Lender`] comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    /// From a photograph that begins here on the medium.
    Medium(ByteOffset),
    /// From one that was given for whatever is there.
    Given,
    /// From none: it is what most of them write.
    Typical,
}

impl Lender {
    /// Reads the header of the JPEG at `start`. `None` when no decoder here knows its
    /// coding.
    ///
    /// What it says of its photograph is left out: when that was taken, and with what.
    ///
    /// # Errors
    ///
    /// Fails when `src` cannot be read.
    pub fn read<R: Read + Seek>(
        src: &mut R,
        start: ByteOffset,
        limit: u64,
        scratch: &mut Scratch,
    ) -> Result<Option<Self>, MediumError> {
        /// What programs of Adobe say about the colours, which others are read as without.
        const APP14: u8 = 0xEE;

        let Scratch { stream, seg, .. } = scratch;
        let mut src = Bytes::new(src, start.get(), limit, stream);
        if !jpeg::starts_image(&mut src)? {
            return Ok(None);
        }
        let mut bytes = START.to_vec();
        let mut size = None;
        while bytes.len() <= MAX_HEADER_BYTES
            && let Some(code) = jpeg::marker(&mut src)?
            && jpeg::has_segment(code)
            && jpeg::read_segment(&mut src, seg)?
        {
            let is_frame = matches!(code, jpeg::SOF0 | jpeg::SOF1);
            if jpeg::is_frame(code) && !is_frame {
                break;
            }
            let says_how = matches!(code, jpeg::DQT | jpeg::DHT | jpeg::DRI | jpeg::SOS | APP14);
            let Some(len) = u16::try_from(seg.len() + 2)
                .ok()
                .filter(|_| is_frame || says_how)
            else {
                continue;
            };
            bytes.extend([0xFF, code]);
            bytes.extend(len.to_be_bytes());
            if is_frame
                && let Some([high, low]) = seg.get_mut(1..5).map(|size| {
                    let width = [size[2], size[3]];
                    size.fill(0);
                    width
                })
            {
                size = Some((bytes.len() + 1, u16::from_be_bytes([high, low])));
            }
            bytes.extend_from_slice(seg);
            if code == jpeg::SOS {
                let lender = size.map(|(size_at, width)| Self {
                    bytes: bytes.into(),
                    size_at,
                    width,
                    unit: (0, 0),
                    origin: Origin::Medium(start),
                });
                return Ok(lender.and_then(|lender| {
                    let unit = lender.header(scratch)?.unit_size();
                    Some(Self { unit, ..lender })
                }));
            }
        }
        Ok(None)
    }

    /// The header of a `photograph` that does not come from the medium, whose file this is.
    /// `None` when no decoder here knows its coding.
    #[must_use]
    pub fn given(photograph: &[u8]) -> Option<Self> {
        let (src, end) = (&mut Cursor::new(photograph), photograph.len() as u64);
        let start = ByteOffset::new(0);
        let lender = Self::read(src, start, end, &mut Scratch::new()).ok()??;
        Some(Self {
            origin: Origin::Given,
            ..lender
        })
    }

    /// Headers that no photograph lends, with the tables that nearly all cameras write, for
    /// every way in which these lay out the blocks of a unit. One of them reads the data of
    /// 90 of 97 cameras.
    #[must_use]
    pub fn typical() -> Vec<Self> {
        /// Blocks of the brightness in a row of a unit and in a column, and units between two
        /// restart markers.
        const LAYOUTS: [(u8, u8, u16); 5] = [(2, 1, 0), (1, 2, 0), (2, 2, 0), (1, 1, 0), (2, 1, 4)];

        let segment = |code: u8, payloads: &[&[u8]]| {
            let payload = payloads.concat();
            let len = u16::try_from(payload.len() + 2).unwrap_or(u16::MAX);
            [&[0xFF, code], &len.to_be_bytes()[..], &payload].concat()
        };
        let layouts = LAYOUTS.into_iter().filter_map(|(across, down, interval)| {
            let bytes = [
                START.to_vec(),
                segment(jpeg::DQT, &[&[0], &STEPS_OF_LUMA, &[1], &STEPS_OF_CHROMA]),
                // Three components of eight bits, of which the first has its own tables.
                segment(
                    jpeg::SOF0,
                    &[
                        &[8, 0, 0, 0, 1, 3],
                        &[1, across << 4 | down, 0, 2, 0x11, 1, 3, 0x11, 1],
                    ],
                ),
                segment(
                    jpeg::DHT,
                    &[
                        &[0x00],
                        &DC_LUMA,
                        &DC_VALUES,
                        &[0x10],
                        &AC_LUMA,
                        &AC_LUMA_VALUES,
                        &[0x01],
                        &DC_CHROMA,
                        &DC_VALUES,
                        &[0x11],
                        &AC_CHROMA,
                        &AC_CHROMA_VALUES,
                    ],
                ),
                segment(jpeg::DRI, &[&interval.to_be_bytes()]),
                // All coefficients of all three.
                segment(jpeg::SOS, &[&[3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]]),
            ];
            let lender = Self::given(&bytes.concat())?;
            Some(Self {
                origin: Origin::Typical,
                ..lender.scaled(0.5)
            })
        });
        layouts.collect()
    }

    /// Whether it comes from a photograph that lies on the medium.
    pub(crate) fn is_found(&self) -> bool {
        matches!(self.origin, Origin::Medium(_))
    }

    /// What its data is read with. `None` when no decoder here knows its coding.
    #[must_use]
    pub fn header(&self, scratch: &mut Scratch) -> Option<Header> {
        let bytes = self.sized(u32::from(self.width), 1)?;
        let (src, end) = (&mut Cursor::new(&bytes), bytes.len() as u64);
        let read = Header::read(src, ByteOffset::new(0), end, scratch);
        Some(read.ok()??.0)
    }

    /// The header of a picture of so many pixel columns and rows.
    fn sized(&self, width: u32, height: u32) -> Option<Box<[u8]>> {
        let mut bytes = self.bytes.clone();
        let size = [u16::try_from(height).ok()?, u16::try_from(width).ok()?];
        let field = bytes.get_mut(self.size_at..self.size_at + 4)?;
        field.copy_from_slice(size.map(u16::to_be_bytes).as_flattened());
        Some(bytes)
    }

    /// The same for data whose blocks lie in a unit as in one of `other`.
    fn laid_out_as(&self, other: &Self) -> Self {
        /// Where the first component says how its blocks lie, counted from the size, and
        /// bytes from there to where the next one does. Source: T.81 §B.2.2.
        const LAYOUT_AT: usize = 6;
        const COMPONENT_BYTES: usize = 3;

        let layouts = |size_at: usize| (size_at + LAYOUT_AT..).step_by(COMPONENT_BYTES);
        let mut lender = self.clone();
        let own = layouts(self.size_at).zip(layouts(other.size_at));
        for (own, other_at) in own.take(LEVELS) {
            let layouts = lender.bytes.get_mut(own).zip(other.bytes.get(other_at));
            if let Some((own, layout)) = layouts {
                *own = *layout;
            }
        }
        lender.unit = other.unit;
        lender
    }

    /// The same with all steps multiplied by `share`: by no more for the levels of blocks, and
    /// as nearly as whole numbers allow for what is drawn on these.
    fn scaled(&self, share: f64) -> Self {
        /// Numbers of a table, of which the first is that of the levels. Source: T.81 §B.2.4.1.
        const ENTRIES: usize = 64;

        let mut lender = self.clone();
        let mut left = &mut lender.bytes[2..];
        while let Some((&mut [_, code, high, low], rest)) = left.split_first_chunk_mut() {
            let len = usize::from(u16::from_be_bytes([high, low])).saturating_sub(2);
            let Some((segment, next)) = rest.split_at_mut_checked(len) else {
                break;
            };
            let mut tables = if code == jpeg::DQT { segment } else { &mut [] };
            while let Some((&mut kind, numbers)) = tables.split_first_mut() {
                let bytes = if kind >> 4 == 0 { 1 } else { 2 };
                let Some((table, others)) = numbers.split_at_mut_checked(ENTRIES * bytes) else {
                    break;
                };
                for (entry, number) in table.chunks_exact_mut(bytes).enumerate() {
                    let step = number
                        .iter()
                        .fold(0, |all, byte| all << 8 | u16::from(*byte));
                    let step = f64::from(step) * share;
                    let step = if entry == 0 {
                        step.floor()
                    } else {
                        step.round()
                    };
                    let most = if bytes == 1 { u8::MAX.into() } else { u16::MAX };
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "between one and what fits"
                    )]
                    let step = (step.max(1.0).min(most.into()) as u16).to_be_bytes();
                    number.copy_from_slice(&step[2 - bytes..]);
                }
                tables = others;
            }
            left = next;
        }
        lender
    }

    /// Units in a row of its own picture.
    fn across(&self) -> u32 {
        u32::from(self.width).div_ceil(self.unit.0)
    }

    /// Pixel columns of a picture with `across` units in a row: those of its own when it has
    /// as many.
    fn columns(&self, across: u32) -> u32 {
        if self.across() == across {
            u32::from(self.width)
        } else {
            across * self.unit.0
        }
    }

    /// How far it is from the byte `at` of the medium. The nearest one is that of the same
    /// camera the soonest.
    fn away(&self, at: u64) -> u64 {
        match self.origin {
            Origin::Medium(own) => own.get().abs_diff(at),
            Origin::Given => 0,
            Origin::Typical => u64::MAX,
        }
    }
}

/// A piece of a photograph as a picture of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Graft {
    /// Its bytes on the medium.
    pub range: ByteRange,
    /// The header that it is read with.
    pub lent: Lent,
    /// How the picture begins with it.
    pub rest: Rest,
    /// Pixel columns and rows of the picture.
    pub dimensions: (u32, u32),
    /// Whether the header is what is left of its own. Then the picture is that of the
    /// photograph, and every unit is where it belongs.
    pub is_own: bool,
}

/// Finds the pieces of photographs in `stray`, whose data is of the coding of all the
/// `lenders`. They begin and end on `grids`.
///
/// Pieces of several photographs can lie right behind each other, and the data goes on
/// from one to the next without a fault. So the last of them is taken first, up to where
/// the pixels say that something else ends, and then those in front of it.
///
/// Between two of them it is asked whether it `is_stopped`.
pub fn pieces<R: Read + Seek>(
    src: &mut R,
    stray: Stray,
    lenders: &[Lender],
    grids: &Grids,
    scratch: &mut Scratch,
    is_stopped: &dyn Fn() -> bool,
) -> (Vec<Graft>, Cost) {
    let least = lenders.iter().map(|lender| {
        let (columns, rows) = lender.unit;
        LEAST_COLUMNS.div_ceil(columns) * LEAST_ROWS.div_ceil(rows)
    });
    let mut search = Search {
        src,
        scratch,
        lenders,
        grids,
        cost: Cost::default(),
    };
    let grafts = match least.min() {
        Some(least) if stray.units >= least => search.run(stray, is_stopped),
        _ => Vec::new(),
    };
    (grafts, search.cost)
}

/// The search for the pieces in one stray.
struct Search<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    lenders: &'a [Lender],
    grids: &'a Grids,
    cost: Cost,
}

/// The picture that the last units of some data show.
struct Seen {
    /// Pixel columns and rows of a unit of it.
    unit: (u32, u32),
    /// How many a row of it has.
    across: usize,
    /// Which of the units show it.
    units: Range<usize>,
}

/// The header that some data stands behind, as far as it is left.
struct Front {
    /// Where on the medium the first segment lies that is left, and where the data begins.
    at: u64,
    data_at: u64,
    /// The header of an image with these segments.
    header: Vec<u8>,
    /// Pixel columns of the picture.
    width: u32,
    /// Whether nothing of it is gone.
    is_whole: bool,
}

/// Some data as a picture of the width that it says it has.
struct Drawn {
    lender: Lender,
    /// What a photograph with this header and of this width would be.
    photograph: Photograph,
    raster: Raster,
    /// The unit of it behind the last one that the data has.
    end: usize,
}

impl<'a, R: Read + Seek> Search<'a, R> {
    fn run(&mut self, stray: Stray, is_stopped: &dyn Fn() -> bool) -> Vec<Graft> {
        /// Pixel columns of the widest unit that a camera writes. The picture of a piece has
        /// whole ones.
        const WIDEST_UNIT: u32 = 32;

        let Range { mut start, mut end } = stray.range.into();
        let mut is_end = stray.is_end;
        let mut grafts = Vec::new();
        let front = self.front(start);
        let cut = front.as_ref().filter(|front| !front.is_whole);
        if let Some(own) = cut.and_then(|front| self.own(front, end)) {
            start = own.range.end_saturating().get();
            grafts.push(own);
        }
        while !is_stopped() {
            // What the decoder got to in front of a fault is something else's from the last
            // end of a cluster on.
            if !is_end {
                end = self.grids.floor(end);
            }
            let Some((begins, graft)) = self.last(start, end, is_end) else {
                break;
            };
            grafts.extend(graft);
            is_end = false;
            // Nothing is looked at twice.
            end = begins.min(end - 1);
        }
        // Behind a header that is whole lies the picture of an image of which it is known
        // where it begins, and why nobody has it.
        let is_of = |front: &Front| {
            let first = grafts.last();
            first.is_some_and(|first| front.width.abs_diff(first.dimensions.0) < WIDEST_UNIT)
        };
        if front.is_some_and(|front| front.is_whole && is_of(&front)) {
            grafts.pop();
        }
        grafts
    }

    /// The header that ends in front of the data in which a decoder came into step at the byte
    /// `start` of the medium.
    fn front(&mut self, start: u64) -> Option<Front> {
        /// Bytes that a decoder needs for that at the most, and the sector that it was let in
        /// at. What lies further behind a header is not its data.
        const STEP: u64 = 4 * 1024;
        /// The same with those of the segments that say how the data is read.
        const NEAR: u64 = 2 * STEP;
        /// Bytes that the longest segment has, and these. A longer header is that of a
        /// photograph, of which it is known where it begins.
        const FURTHEST: u64 = 64 * 1024 + NEAR;
        /// Bytes behind the marker in front of the data that the decoder went on in.
        const INTO: u64 = 64;

        let from = start.saturating_sub(NEAR);
        let bytes = self.read(from..start + INTO)?;
        let mut last: Option<(usize, usize, u32)> = None;
        for (at, pair) in bytes.windows(2).enumerate() {
            if pair[0] == 0xFF
                && jpeg::has_segment(pair[1])
                && let Some((len, width)) = jpeg::header_len(&bytes[at..], self.scratch)
                && last.is_none_or(|(_, end, _)| end < at + len)
            {
                last = Some((at, at + len, width));
            }
        }
        let (at, end, width) = last?;
        let header = [&START, &bytes[at..end]].concat();
        let (at, data_at) = (from + at as u64, from + end as u64);
        if data_at + STEP < start {
            return None;
        }
        let from = start.saturating_sub(FURTHEST);
        let before = self.read(from..data_at)?;
        let mut begins = before.windows(2).enumerate();
        let is_whole = begins.any(|(at, pair)| {
            let segments = &before[at + START.len()..];
            pair == START
                && jpeg::header_len(segments, self.scratch)
                    .is_some_and(|(len, _)| len == segments.len())
        });
        Some(Front {
            at,
            data_at,
            header,
            width,
            is_whole,
        })
    }

    /// The photograph of which `front` is what is left of its header, as far as its data goes
    /// on behind that and up to `end` at the most. `None` when that shows too little.
    fn own(&mut self, front: &Front, end: u64) -> Option<Graft> {
        let start = ByteOffset::new(front.at.checked_sub(START.len() as u64)?);
        let src = &mut Headed {
            src: self.src,
            at: start.get(),
        };
        let photograph = Photograph::read(src, start, end, self.grids.clone(), self.scratch);
        let photograph = photograph.ok()??;
        let (header, across) = (photograph.header(), photograph.across());
        let verdict = jpeg::validate(src, start, end, self.scratch).ok()?;
        let (until, units) = if let Verdict::Whole(length) = verdict {
            // With the data of another in it, it would not end behind its last unit.
            (start.get().saturating_add(length), photograph.total())
        } else {
            let nobody = Spans::default();
            let (own, cost) = join::begin(src, &photograph, &nobody, end, self.scratch);
            self.cost.merge(cost);
            (own.range.end_saturating().get(), count(own.units))
        };
        let rows = u32::try_from(units / across).ok()?;
        if !is_worth_a_file(
            header.dimensions().0,
            rows.checked_mul(header.unit_size().1)?,
        ) {
            return None;
        }
        let bytes = self.read(front.data_at..until)?;
        let own = Graft {
            range: ByteRange::new(ByteOffset::new(front.data_at), bytes.len() as u64),
            dimensions: header.dimensions(),
            lent: Lent {
                header: front.header.as_slice().into(),
                by: Some(ByteOffset::new(front.at)),
            },
            rest: Rest {
                extent: 0,
                unit: 0,
                skipped_bits: 0,
                dc_values: DcValues::default(),
            },
            is_own: true,
        };
        self.is_image(&own, &bytes).then_some(own)
    }

    /// Where the last piece of the data between `start` and `end` begins, and that piece
    /// when it shows enough. When nothing says what the last of the data is, it is where
    /// that begins. `None` when there is none.
    fn last(&mut self, start: u64, end: u64, is_end: bool) -> Option<(u64, Option<Graft>)> {
        let start = start.max(end.saturating_sub(READ_BYTES));
        let bytes = self.read(start..end)?;
        let written = last_written(&bytes, start);
        if written.end < bytes.len() {
            return Some((start + written.end as u64, None));
        }
        let (start, bytes) = (start + written.start as u64, &bytes[written]);
        Some(self.last_of(start, bytes, is_end).unwrap_or((start, None)))
    }

    /// The same of `bytes`, which lie at `start` of the medium. `None` when they are no data
    /// of an image.
    fn last_of(&mut self, start: u64, bytes: &[u8], is_end: bool) -> Option<(u64, Option<Graft>)> {
        let any = self.lenders.first()?.header(self.scratch)?;
        let mut enter = |at| Entered::up_to_the_end(&any, start, bytes, at, is_end, self.scratch);
        let mut entered = enter(0)?;
        if let Some(more @ 1..) = entered.units.len().checked_sub(MAX_UNITS) {
            entered = enter(entered.begin_of(more))?;
        }
        let begin = |index: usize| start + entered.begin_of(index) as u64;
        let Some(seen) = self.seen(&entered) else {
            let asked = entered.units.len().min(MOST_ASKED);
            return Some((begin(entered.units.len() - asked), None));
        };
        if seen.units.end < entered.units.len() {
            return Some((begin(seen.units.end), None));
        }
        let begins = begin(seen.units.start);
        let piece = self.piece(entered, &seen, is_end);
        Some(piece.unwrap_or((begins, None)))
    }

    /// Where the piece begins that the last units of `entered` are by what was `seen` in
    /// them, and it when it shows enough.
    fn piece(
        &mut self,
        mut entered: Entered<'_>,
        seen: &Seen,
        is_end: bool,
    ) -> Option<(u64, Option<Graft>)> {
        /// Units by which the place that the rows say is off from where the piece begins.
        const NEAR: usize = 2 * WINDOW;

        let Range { start, end } = seen.units;
        let (first, sure) = (start.saturating_sub(NEAR), (start + NEAR).min(end));
        entered.units.cut(first);
        let drawn = self.drawn(&mut entered, seen, sure - first)?;
        let borders = Border::all(&drawn.photograph, &entered, &drawn.raster, drawn.end)?;
        let at = Border::begin(&borders)?;
        // Behind a border the first units are garbled, until the decoder is in step.
        let header = drawn.photograph.header();
        let Entered { start, bytes, .. } = entered;
        let mut piece = Entered::up_to_the_end(header, start, bytes, at, is_end, self.scratch)?;
        let begins = start.saturating_add(at as u64).min(piece.begins_at()?);
        // A plain bar goes on in rows of any width, and shows nothing.
        let across = seen.across;
        let is_one = across_of(&piece.units.looks, across + 1) == Some(across);
        let graft = is_one
            .then(|| self.graft(&drawn, &mut piece, is_end))
            .flatten();
        Some((begins, graft))
    }

    /// The bytes of the medium in `range`.
    fn read(&mut self, range: Range<u64>) -> Option<Vec<u8>> {
        let length = range.end.checked_sub(range.start).filter(|len| *len > 0)?;
        let range = ByteRange::new(ByteOffset::new(range.start), length);
        let mut bytes = Vec::with_capacity(usize::try_from(length).ok()?);
        Assembled::new(self.src, &[range])
            .read_to_end(&mut bytes)
            .ok()?;
        self.cost.hypotheses = self.cost.hypotheses.saturating_add(1);
        self.cost.probe_bytes = self.cost.probe_bytes.saturating_add(length);
        (bytes.len() as u64 == length).then_some(bytes)
    }

    /// What the last units of `entered` show.
    ///
    /// Their data does not say whether the blocks of a unit lie beside each other or below.
    /// So they are read as each of the lenders has it, with the same steps. The first line of
    /// the first block is the same in all of these, but another line touches it from above.
    fn seen(&mut self, entered: &Entered<'_>) -> Option<Seen> {
        let mut layouts: Vec<((u32, u32), Units)> = Vec::new();
        for lender in self.lenders {
            if layouts.iter().any(|(unit, _)| *unit == lender.unit) {
                continue;
            }
            let laid_out = self.lenders.first()?.laid_out_as(lender);
            let header = laid_out.header(self.scratch)?.of_any_image();
            let units = entered.last_units(usize::MAX, &header, self.scratch)?;
            layouts.push((lender.unit, units));
        }
        let seen = layouts.iter().filter_map(|(unit, units)| {
            let across = across_of(&units.looks, count(MOST_COLUMNS / unit.0))?;
            let (shown, tells) = shown_in(&units.looks, across);
            Some((tells, across, shown))
        });
        let (_, across, units) = seen.max_by(|one, other| one.0.total_cmp(&other.0))?;
        let apart = |looks: &[Look]| -> f32 {
            let shown = &looks[units.clone()];
            let pairs = shown.iter().zip(shown.get(across..).unwrap_or_default());
            let off = pairs.map(|(above, below)| {
                let off = above.edges.lower.halves[0] - below.edges.upper.halves[0];
                (1.0 + off * off / APART).ln()
            });
            off.sum()
        };
        let layouts = layouts.iter();
        let layouts = layouts.map(|(unit, units)| (*unit, apart(&units.looks)));
        let (unit, _) = layouts.min_by(|one, other| one.1.total_cmp(&other.1))?;
        Some(Seen {
            unit,
            across,
            units,
        })
    }

    /// Draws `entered` as the picture that was `seen`, by the header that fits it best. Those
    /// behind the first `sure` units are all of it.
    ///
    /// When nothing speaks for the steps of that header, they are multiplied so that the
    /// picture reaches from black to white. Of the first units those are left out that cannot
    /// be of one picture with the others.
    fn drawn(&mut self, entered: &mut Entered<'_>, seen: &Seen, sure: usize) -> Option<Drawn> {
        let across = seen.across;
        let (lender, mut header) = self.lender(entered, seen, entered.units.len() - sure)?;
        let mut lender = lender.clone();
        entered.read_again(&header, self.scratch)?;
        let taken_up = header.taken_up(&entered.units.spreads[sure..]);
        if !LIKELY.contains(&taken_up) {
            lender = lender.scaled(taken_up.recip());
            header = lender.header(self.scratch)?;
            entered.read_again(&header, self.scratch)?;
        }
        let values = values_of(&header, &mut entered.units)?;
        // Whatever it is that they begin with, the rows of a picture lie as far apart.
        let first = if header.restart_interval() > 0 {
            count(entered.units.first().unit())
        } else {
            across
        };
        let end = first + entered.units.len();
        let (columns, rows) = header.unit_size();
        let size = |units: usize, pixels: u32| u32::try_from(units).ok()?.checked_mul(pixels);
        let (width, height) = (size(across, columns)?, size(end.div_ceil(across), rows)?);
        let head = lender.sized(width, height)?;
        let (src, limit) = (&mut Cursor::new(&head), head.len() as u64);
        let start = ByteOffset::new(0);
        let photograph = Photograph::read(src, start, limit, self.grids.clone(), self.scratch);
        let photograph = photograph.ok()??;
        let raster = entered.alone(&head, photograph.header(), first, values)?;
        Some(Drawn {
            lender,
            photograph,
            raster,
            end,
        })
    }

    /// The header that fits the picture `seen` in the last `sure` units of `entered`.
    ///
    /// A camera divides by the same numbers always, or by others for each picture. With the
    /// right ones the rows go on from each other the best, which says how these numbers are to
    /// each other. It does not say how large they are. So of the headers that fit as well as
    /// any it is one with which the picture is as [`LIKELY`] as any photograph, when there is
    /// one. Of these it is the nearest on the medium, and one of a picture that is as wide
    /// comes before all others, because the same camera took that the soonest.
    fn lender(
        &mut self,
        entered: &Entered<'_>,
        seen: &Seen,
        sure: usize,
    ) -> Option<(&'a Lender, Header)> {
        /// Headers from photographs that are tried, and units that each is tried on.
        const MOST: usize = 8;
        const UNITS: usize = 4096;
        /// How much worse than the best one that is as good may fit.
        const AS_GOOD: f32 = 1.15;

        let is_wide = |lender: &Lender| count(lender.across()) == seen.across;
        let near = self.lenders.iter();
        let mut near: Vec<&Lender> = near.filter(|lender| lender.unit == seen.unit).collect();
        near.sort_by_key(|lender| (!is_wide(lender), lender.away(entered.start)));
        let mut different: Vec<&Lender> = Vec::with_capacity(MOST + 1);
        for lender in near {
            let is_tried = different.len() < MOST || lender.origin == Origin::Typical;
            if is_tried && different.iter().all(|other| other.bytes != lender.bytes) {
                different.push(lender);
            }
        }
        let asked = sure.clamp(WINDOW, UNITS);
        let fits = different.into_iter().filter_map(|lender| {
            let header = lender.header(self.scratch)?;
            let units = entered.last_units(asked, &header.of_any_image(), self.scratch)?;
            let is_likely = LIKELY.contains(&header.taken_up(&units.spreads));
            let off = misfit(&units.looks, seen.across);
            Some((off, is_likely, lender, header))
        });
        let mut fits: Vec<(f32, bool, &Lender, Header)> = fits.collect();
        let off = fits.iter().map(|(off, ..)| *off);
        let best = off.fold(f32::MAX, f32::min);
        fits.retain(|(off, ..)| *off <= AS_GOOD * best);
        let likely = fits.iter().position(|(_, is_likely, ..)| *is_likely);
        let (_, _, lender, header) = fits.into_iter().nth(likely.unwrap_or(0))?;
        Some((lender, header))
    }

    /// The picture of `piece`, which `drawn` shows behind something else. `None` when it
    /// shows too little.
    fn graft(&mut self, drawn: &Drawn, piece: &mut Entered<'_>, is_end: bool) -> Option<Graft> {
        let header = drawn.photograph.header();
        let across = drawn.photograph.across();
        let mut values = values_of(header, &mut piece.units)?;
        let units = piece.units.len();
        let mut firsts = first_units(header, piece.units.first().unit(), across);
        let first = if is_end {
            // An image ends where a row of it does.
            firsts.find(|first| (first + units).is_multiple_of(across))?
        } else {
            // The piece can begin in front of what was drawn, so its first unit is counted
            // from the end, but for whole rows.
            let seams = (drawn.raster).seams(drawn.end.saturating_sub(units)..drawn.end);
            let shown = drawn.end + units * (across - 1);
            let tells = |first: usize| seams[(shown + across - first % across - 1) % across];
            // Of those that say the same it takes the last, and the first is what is asked for.
            let firsts = firsts.rev();
            firsts.max_by(|one, other| tells(*one).total_cmp(&tells(*other)))?
        };
        // Something has to lead up to where the levels go on from.
        let mut first = first;
        if first == 0 {
            piece.units.cut(1);
            first = 1;
            values = values_of(header, &mut piece.units)?;
        }

        let (_, rows) = header.unit_size();
        let end = u32::try_from(first + piece.units.len()).ok()?;
        let across = u32::try_from(across).ok()?;
        let width = drawn.lender.columns(across);
        let height = end.div_ceil(across).checked_mul(rows)?;
        let own = height - u32::try_from(first).ok()? / across * rows;
        if !is_worth_a_file(width, own) {
            return None;
        }
        let (at, skipped_bits) = piece.begins()?;
        let bytes = piece.bytes.get(at..)?;
        let graft = Graft {
            range: ByteRange::new(ByteOffset::new(piece.begins_at()?), bytes.len() as u64),
            lent: Lent {
                header: drawn.lender.sized(width, height)?,
                by: match drawn.lender.origin {
                    Origin::Medium(start) => Some(start),
                    Origin::Given | Origin::Typical => None,
                },
            },
            rest: Rest {
                extent: 0,
                unit: u32::try_from(first).ok()?,
                skipped_bits,
                dc_values: values,
            },
            dimensions: (width, height),
            is_own: false,
        };
        self.is_image(&graft, bytes).then_some(graft)
    }

    /// Whether the file of `graft`, whose data `bytes` are, is an image.
    fn is_image(&mut self, graft: &Graft, bytes: &[u8]) -> bool {
        let Graft {
            range, lent, rest, ..
        } = graft;
        let composed = compose(Some(&lent.header), bytes, &[*range], &[*rest], self.scratch);
        composed.is_some_and(|composed| composed.is_image(self.scratch, &mut self.cost))
    }
}

/// Whether a picture of so many pixel `columns` shows enough with that many `rows` of them.
fn is_worth_a_file(columns: u32, rows: u32) -> bool {
    columns >= LEAST_COLUMNS && rows >= LEAST_ROWS.max(columns / COLUMNS_TO_A_ROW)
}

/// A medium with the start of an image in front of a header that has lost its own.
struct Headed<'a, R> {
    src: &'a mut R,
    /// Where it is put.
    at: u64,
}

impl<R: Read + Seek> Read for Headed<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let from = self.src.stream_position()?;
        let read = self.src.read(buf)?;
        for (at, byte) in (self.at..).zip(START) {
            let into = at.checked_sub(from).map(usize::try_from);
            if let Some(place) = into.and_then(|into| buf[..read].get_mut(into.ok()?)) {
                *place = byte;
            }
        }
        Ok(read)
    }
}

impl<R: Seek> Seek for Headed<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.src.seek(pos)
    }
}

/// The last of `bytes`, which lie at `start` of the medium, that have no sector of zeroes
/// among them. A decoder goes on through one, but no image has it in its data.
fn last_written(bytes: &[u8], start: u64) -> Range<usize> {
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

/// The units of a picture that data can begin with whose first one is `unit` by what the
/// data says of it, for each column of units the first that it can be.
///
/// Nothing says it but a restart marker. One comes behind every interval, and their eight
/// numbers go round.
fn first_units(
    header: &Header,
    unit: u32,
    across: usize,
) -> impl DoubleEndedIterator<Item = usize> + use<> {
    let interval = usize::from(header.restart_interval());
    let (first, round) = match interval {
        0 => (0, 1),
        _ => (count(unit), 8 * interval),
    };
    // As many as there are columns come to each that any comes to.
    (0..across).map(move |turn| first + turn * round)
}

/// The DC values from which `units` go on as a picture that is neither darker than black nor
/// brighter than white. The first of them that cannot be of one picture with the others are
/// left out.
///
/// Its brightness is the middle of what leaves it so, and its colours are none on the whole.
/// Behind a restart marker the data says it itself.
fn values_of(header: &Header, units: &mut Units) -> Option<DcValues> {
    if header.restart_interval() > 0 {
        return Some(DcValues::default());
    }
    let (unfit, room) = header.room(&units.spreads)?;
    units.cut(unfit);
    let levels: Vec<_> = units.looks.iter().map(|look| look.level).collect();
    let (level, steps) = (mean(&levels)?, header.steps());
    let mut values = units.first().values();
    for (component, (least, most)) in room.into_iter().enumerate() {
        let raised = if component == 0 {
            least.midpoint(most)
        } else if steps[component] > 0.0 {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "a few thousand steps at the most"
            )]
            let raised = ((MIDDLE_LEVEL - level[component]) / steps[component]).round() as i32;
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
fn across_of(looks: &[Look], most: usize) -> Option<usize> {
    /// Units that are asked, at first and at the most. They double in between.
    const FIRST: usize = 512;
    const MOST: usize = MOST_ASKED;
    /// The narrowest picture, and how much more than any other width the right one tells.
    const LEAST_ACROSS: usize = 8;
    const MARGIN: f32 = 20.0;

    let lines = Lines::of(&looks[looks.len().saturating_sub(MOST)..]);
    let mut asked = FIRST;
    loop {
        let windows = (asked / WINDOW).min(lines.own.len());
        let (mut best, mut second) = ((0.0, None), 0.0);
        for across in LEAST_ACROSS..=most.min(windows * WINDOW / 2) {
            // Data that is of no such picture tells against every width.
            let tells = lines.tell_of(across).take(windows);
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
        if windows * WINDOW < asked || asked >= MOST {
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
fn shown_in(looks: &[Look], across: usize) -> (Range<usize>, f32) {
    /// How much a window of a picture tells against its width at the most, on the whole.
    const ORDINARY: f32 = 16.0;
    /// How much has to tell against it for the picture to end: what a row of others does.
    const ENOUGH: f32 = 100.0;

    let lines = Lines::of(looks);
    let (mut sum, mut from) = (0.0_f32, 0);
    let (mut most, mut windows) = (0.0, 0..0);
    for (window, told) in lines.tell_of(across).enumerate() {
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
    let last = looks.len() - windows.start * WINDOW;
    let first = looks.len() - windows.end * WINDOW;
    let is_first = windows.end == lines.tell_of(across).count();
    let shown = if is_first { 0 } else { first }..last;
    (shown, most)
}

/// Units whose lines are compared together.
const WINDOW: usize = 32;

/// How far apart two lines are that touch, as a logarithm.
const APART: f32 = 9.0;

/// The lines at which units touch those above and below them, each in two halves.
struct Lines {
    upper: Vec<[f32; 2]>,
    lower: Vec<[f32; 2]>,
    /// For each window, from the last one on, how far the first lines of its units are from
    /// the levels of these.
    own: Vec<f32>,
}

impl Lines {
    fn of(looks: &[Look]) -> Self {
        let upper = looks.iter().map(|look| look.edges.upper.halves);
        let upper: Vec<[f32; 2]> = upper.collect();
        let levels: Vec<[f32; 2]> = looks.iter().map(|look| [look.level[0]; 2]).collect();
        let windows = upper.rchunks_exact(WINDOW);
        Self {
            own: windows
                .zip(levels.rchunks_exact(WINDOW))
                .map(|(upper, own)| apart(upper, own))
                .collect(),
            lower: looks.iter().map(|look| look.edges.lower.halves).collect(),
            upper,
        }
    }

    /// How much each window tells for a picture with `across` units in a row, from the last
    /// one on: by how much better the first line of a unit goes on from the unit so many
    /// before it than from the level of its own.
    fn tell_of(&self, across: usize) -> impl Iterator<Item = f32> {
        let above = &self.lower[..self.lower.len().saturating_sub(across)];
        let windows = self.upper.rchunks_exact(WINDOW);
        let windows = windows.zip(above.rchunks_exact(WINDOW)).zip(&self.own);
        windows.map(|((upper, above), own)| 0.5 * (own - apart(upper, above)))
    }
}

/// How far each of `lines`, those of a window, is from the one of `others` at the same place,
/// all together: the logarithms of a distribution that has some far off.
fn apart(lines: &[[f32; 2]], others: &[[f32; 2]]) -> f32 {
    /// What a distance that is larger is taken for, so that a product of eight is a number.
    const FURTHEST: f32 = 1.0e4;

    // One logarithm of a product takes the time of many products.
    let mut products = [1.0_f32; 8];
    for (lines, others) in lines.chunks(4).zip(others.chunks(4)) {
        let pairs = lines.as_flattened().iter().zip(others.as_flattened());
        for (product, (line, other)) in products.iter_mut().zip(pairs) {
            let off = line - other;
            *product *= 1.0 + (off * off / APART).min(FURTHEST);
        }
    }
    products.iter().map(|product| product.ln()).sum()
}

/// How far the lines are apart where the units of `looks` touch those above them, as a part of
/// how far these units are.
fn misfit(looks: &[Look], across: usize) -> f32 {
    let (mut touch, mut apart) = (0.0_f32, 0.0_f32);
    for (above, below) in looks.iter().zip(looks.get(across..).unwrap_or_default()) {
        let lines = above
            .edges
            .lower
            .halves
            .iter()
            .zip(below.edges.upper.halves);
        touch += lines
            .map(|(above, below)| (above - below).abs())
            .sum::<f32>();
        apart += 2.0 * (above.level[0] - below.level[0]).abs();
    }
    touch / apart.max(real(1))
}

/// What the standard gives as an example of how finely pictures are kept, for their
/// brightness and for their colours, in the order of a `DQT`. Source: T.81 §K.1.
const STEPS_OF_LUMA: [u8; 64] = [
    16, 11, 12, 14, 12, 10, 16, 14, 13, 14, 18, 17, 16, 19, 24, 40, 26, 24, 22, 22, 24, 49, 35, 37,
    29, 40, 58, 51, 61, 60, 57, 51, 56, 55, 64, 72, 92, 78, 64, 68, 87, 69, 55, 56, 80, 109, 81,
    87, 95, 98, 103, 104, 103, 62, 77, 113, 121, 112, 100, 120, 92, 101, 103, 99,
];
const STEPS_OF_CHROMA: [u8; 64] = [
    17, 18, 18, 24, 21, 24, 47, 26, 26, 47, 99, 66, 56, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// How many codes of each length its tables have, for the levels of blocks and for what is
/// drawn on these, and what the codes stand for. Source: T.81 §K.3.
const DC_LUMA: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_CHROMA: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_VALUES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const AC_LUMA: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
const AC_LUMA_VALUES: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];
const AC_CHROMA: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119];
const AC_CHROMA_VALUES: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
    0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
    0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
    0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
    0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];
