//! Shows pieces of photographs whose header is gone.
//!
//! The header of a JPEG has the tables that its data is read with, and says how
//! large the picture is. Cameras write the same tables, nearly all of them. So the
//! header of one photograph reads the data of others, and a [`HeaderDonor`] is that. Where
//! none is left there is what most cameras write ([`HeaderDonor::typical`]). How wide the
//! picture is the data says itself, because each row of it goes on from the one above.
//!
//! What it does not say is where in its picture a piece belongs. So each is shown as a
//! picture of its own, as wide as its photograph and as high as the piece is
//! ([`find_pieces`]). Of its levels it says how far one is from the next, in steps that only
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

use super::compose::{
    DecodableRange, DecodedMcus, DecodedTail, EDGE_SCALE_SQUARED, EDGE_WINDOW_MCUS, LastPiece,
    MAX_WIDTH_SAMPLES, MediumBytes, PieceBoundary, compose, detect_mcus_per_row, find_picture,
};
use super::entropy::{DcValues, JpegHeader, LEVEL_COMPONENTS};
use super::evidence::McuSample;
use super::join::{self, Photograph};
use super::raster::Raster;
use super::runs::OrphanRun;
use super::{
    ByteReader, ClusterGrids, Cost, ExtentReader, Scratch, Verdict, jpeg, to_f32, to_usize,
};
use crate::finding::{ByteOffset, ByteRange, DonatedHeader, MediumError, ResumePoint, Spans};

/// Most bytes that the segments of a header have together which say how its data is
/// read (`A-BOUNDED-ALLOC`). Those of a camera have less than one kilobyte.
const MAX_HEADER_BYTES: usize = 1 << 16;

/// Most units of a piece, as many as a photograph of 16 megapixels has. A longer one is
/// shown in parts.
const MAX_PIECE_MCUS: usize = 1 << 16;

/// Pixel columns that the picture of a piece has at the least. Smaller ones are those of
/// web pages and thumbnails, and a part of one shows nothing.
const MIN_WIDTH: u32 = 640;

/// Pixel columns that a picture has at the most.
const MAX_WIDTH: u32 = 6400;

/// Pixel rows of the smallest piece that is worth a file, and which part of its columns
/// they are at the least: a twentieth of a picture that is three quarters as high as it
/// is wide.
const MIN_ROWS: u32 = 64;
const MAX_COLUMNS_PER_ROW: u32 = 27;

/// Which part of what lies between black and white the picture of a piece takes up with the
/// header of its camera. For one in twenty that have a twentieth of a photograph it is less.
const PLAUSIBLE_DYNAMIC_RANGE: RangeInclusive<f64> = 0.4..=1.0;

/// What an image begins with. Source: T.81 §B.2.1.
const SOI_MARKER: [u8; 2] = [0xFF, jpeg::SOI];

/// The header of a photograph, for reading the data of others.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderDonor {
    /// Its segments that say how the data is read, from the first marker on, for a picture
    /// of no size.
    bytes: Box<[u8]>,
    /// Where in these the height of the picture stands, and behind it the width.
    size_offset: usize,
    /// Pixel columns of its own picture.
    width: u16,
    /// Pixel columns and rows of a unit.
    mcu_size: (u32, u32),
    origin: Origin,
}

/// Where a [`HeaderDonor`] comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    /// From a photograph that begins here on the medium.
    Medium(ByteOffset),
    /// From one that was given for whatever is there.
    Reference,
    /// From none: it is what most of them write.
    Typical,
}

impl HeaderDonor {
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

        let Scratch {
            read_buffer: stream,
            payload: seg,
            ..
        } = scratch;
        let mut src = ByteReader::new(src, start.get(), limit, stream);
        if !jpeg::read_soi(&mut src)? {
            return Ok(None);
        }
        let mut bytes = SOI_MARKER.to_vec();
        let mut size = None;
        while bytes.len() <= MAX_HEADER_BYTES
            && let Some(code) = jpeg::read_marker(&mut src)?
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
                    size_offset: size_at,
                    width,
                    mcu_size: (0, 0),
                    origin: Origin::Medium(start),
                });
                return Ok(lender.and_then(|lender| {
                    let unit = lender.header(scratch)?.mcu_size();
                    Some(Self {
                        mcu_size: unit,
                        ..lender
                    })
                }));
            }
        }
        Ok(None)
    }

    /// The header of a `photograph` that does not come from the medium, whose file this is.
    /// `None` when no decoder here knows its coding.
    #[must_use]
    pub fn from_reference(photograph: &[u8]) -> Option<Self> {
        let (src, end) = (&mut Cursor::new(photograph), photograph.len() as u64);
        let start = ByteOffset::new(0);
        let lender = Self::read(src, start, end, &mut Scratch::new()).ok()??;
        Some(Self {
            origin: Origin::Reference,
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
                SOI_MARKER.to_vec(),
                segment(
                    jpeg::DQT,
                    &[&[0], &LUMA_QUANTIZERS, &[1], &CHROMA_QUANTIZERS],
                ),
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
                        &LUMA_DC_CODE_COUNTS,
                        &DC_SYMBOLS,
                        &[0x10],
                        &LUMA_AC_CODE_COUNTS,
                        &LUMA_AC_SYMBOLS,
                        &[0x01],
                        &CHROMA_DC_CODE_COUNTS,
                        &DC_SYMBOLS,
                        &[0x11],
                        &CHROMA_AC_CODE_COUNTS,
                        &CHROMA_AC_SYMBOLS,
                    ],
                ),
                segment(jpeg::DRI, &[&interval.to_be_bytes()]),
                // All coefficients of all three.
                segment(jpeg::SOS, &[&[3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]]),
            ];
            let lender = Self::from_reference(&bytes.concat())?;
            Some(Self {
                origin: Origin::Typical,
                ..lender.with_quantizers_scaled(0.5)
            })
        });
        layouts.collect()
    }

    /// Whether it comes from a photograph that lies on the medium.
    pub(crate) fn is_on_medium(&self) -> bool {
        matches!(self.origin, Origin::Medium(_))
    }

    /// What its data is read with. `None` when no decoder here knows its coding.
    #[must_use]
    pub fn header(&self, scratch: &mut Scratch) -> Option<JpegHeader> {
        let bytes = self.bytes_with_size(u32::from(self.width), 1)?;
        let (src, end) = (&mut Cursor::new(&bytes), bytes.len() as u64);
        let read = JpegHeader::read(src, ByteOffset::new(0), end, scratch);
        Some(read.ok()??.0)
    }

    /// The header of a picture of so many pixel columns and rows.
    fn bytes_with_size(&self, width: u32, height: u32) -> Option<Box<[u8]>> {
        let mut bytes = self.bytes.clone();
        let size = [u16::try_from(height).ok()?, u16::try_from(width).ok()?];
        let field = bytes.get_mut(self.size_offset..self.size_offset + 4)?;
        field.copy_from_slice(size.map(u16::to_be_bytes).as_flattened());
        Some(bytes)
    }

    /// The same for data whose blocks lie in a unit as in one of `other`.
    fn with_sampling_of(&self, other: &Self) -> Self {
        /// Where the first component says how its blocks lie, counted from the size, and
        /// bytes from there to where the next one does. Source: T.81 §B.2.2.
        const LAYOUT_AT: usize = 6;
        const COMPONENT_BYTES: usize = 3;

        let layouts = |size_at: usize| (size_at + LAYOUT_AT..).step_by(COMPONENT_BYTES);
        let mut lender = self.clone();
        let own = layouts(self.size_offset).zip(layouts(other.size_offset));
        for (own, other_at) in own.take(LEVEL_COMPONENTS) {
            let layouts = lender.bytes.get_mut(own).zip(other.bytes.get(other_at));
            if let Some((own, layout)) = layouts {
                *own = *layout;
            }
        }
        lender.mcu_size = other.mcu_size;
        lender
    }

    /// The same with all steps multiplied by `share`: by no more for the levels of blocks, and
    /// as nearly as whole numbers allow for what is drawn on these.
    fn with_quantizers_scaled(&self, share: f64) -> Self {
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
    fn mcus_per_row(&self) -> u32 {
        u32::from(self.width).div_ceil(self.mcu_size.0)
    }

    /// Pixel columns of a picture with `across` units in a row: those of its own when it has
    /// as many.
    fn picture_width(&self, across: u32) -> u32 {
        if self.mcus_per_row() == across {
            u32::from(self.width)
        } else {
            across * self.mcu_size.0
        }
    }

    /// How far it is from the byte `at` of the medium. The nearest one is that of the same
    /// camera the soonest.
    fn distance_from(&self, at: u64) -> u64 {
        match self.origin {
            Origin::Medium(own) => own.get().abs_diff(at),
            Origin::Reference => 0,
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
    pub donated_header: DonatedHeader,
    /// How the picture begins with it.
    pub resume_point: ResumePoint,
    /// Pixel columns and rows of the picture.
    pub dimensions: (u32, u32),
    /// Whether the header is what is left of its own. Then the picture is that of the
    /// photograph, and every unit is where it belongs.
    pub has_own_header: bool,
}

/// Finds the pieces of photographs in `stray`, whose data is of the coding of all the
/// `lenders`. They begin and end on `grids`.
///
/// Pieces of several photographs can lie right behind each other, and the data goes on
/// from one to the next without a fault. So the last of them is taken first, up to where
/// the pixels say that something else ends, and then those in front of it.
///
/// Between two of them it is asked whether it `is_stopped`.
pub fn find_pieces<R: Read + Seek>(
    src: &mut R,
    stray: OrphanRun,
    lenders: &[HeaderDonor],
    grids: &ClusterGrids,
    scratch: &mut Scratch,
    is_stopped: &dyn Fn() -> bool,
) -> (Vec<Graft>, Cost) {
    let least = lenders.iter().map(|lender| {
        let (columns, rows) = lender.mcu_size;
        MIN_WIDTH.div_ceil(columns) * MIN_ROWS.div_ceil(rows)
    });
    let mut search = DonorSearch {
        src,
        scratch,
        donors: lenders,
        grids,
        cost: Cost::default(),
    };
    let grafts = match least.min() {
        Some(least) if stray.mcus >= least => search.find_all(stray, is_stopped),
        _ => Vec::new(),
    };
    (grafts, search.cost)
}

/// The search for the pieces in one stray.
struct DonorSearch<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    donors: &'a [HeaderDonor],
    grids: &'a ClusterGrids,
    cost: Cost,
}

/// The picture that the last units of some data show.
struct DetectedPicture {
    /// Pixel columns and rows of a unit of it.
    mcu_size: (u32, u32),
    /// How many a row of it has.
    mcus_per_row: usize,
    /// Which of the units show it.
    mcus: Range<usize>,
}

/// The header that some data stands behind, as far as it is left.
struct HeaderInFront {
    /// Where on the medium the first segment lies that is left, and where the data begins.
    start: u64,
    data_start: u64,
    /// The header of an image with these segments.
    bytes: Vec<u8>,
    /// Pixel columns of the picture.
    width: u32,
    /// Whether nothing of it is gone.
    is_complete: bool,
}

/// Some data as a picture of the width that it says it has.
struct RenderedTail {
    donor: HeaderDonor,
    /// What a photograph with this header and of this width would be.
    photograph: Photograph,
    raster: Raster,
    /// The unit of it behind the last one that the data has.
    end: usize,
}

impl<'a, R: Read + Seek> DonorSearch<'a, R> {
    fn find_all(&mut self, stray: OrphanRun, is_stopped: &dyn Fn() -> bool) -> Vec<Graft> {
        /// Pixel columns of the widest unit that a camera writes. The picture of a piece has
        /// whole ones.
        const WIDEST_UNIT: u32 = 32;

        let Range { mut start, end } = stray.range.into();
        let mut grafts = Vec::new();
        let front = self.header_in_front_of(start);
        let cut = front.as_ref().filter(|front| !front.is_complete);
        if let Some(own) = cut.and_then(|front| self.piece_with_own_header(front, end)) {
            start = own.range.end_saturating().get();
            grafts.push(own);
        }
        let read = |search: &mut Self, range| {
            let is_wanted = !is_stopped();
            is_wanted.then(|| search.read_range(range)).flatten()
        };
        let decodable = DecodableRange {
            range: start..end,
            ends_image: stray.ends_image,
            grids: self.grids,
        };
        grafts.extend(decodable.pieces_backwards(self, read, Self::last_piece_in));
        // Behind a header that is whole lies the picture of an image of which it is known
        // where it begins, and why nobody has it.
        let is_of = |front: &HeaderInFront| {
            let first = grafts.last();
            first.is_some_and(|first| front.width.abs_diff(first.dimensions.0) < WIDEST_UNIT)
        };
        if front.is_some_and(|front| front.is_complete && is_of(&front)) {
            grafts.pop();
        }
        grafts
    }

    /// The header that ends in front of the data in which a decoder came into step at the byte
    /// `start` of the medium.
    fn header_in_front_of(&mut self, start: u64) -> Option<HeaderInFront> {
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
        let bytes = self.read_range(from..start + INTO)?;
        let mut last: Option<(usize, usize, u32)> = None;
        for (at, pair) in bytes.windows(2).enumerate() {
            if pair[0] == 0xFF
                && jpeg::has_segment(pair[1])
                && let Some((len, width)) = jpeg::measure_header(&bytes[at..], self.scratch)
                && last.is_none_or(|(_, end, _)| end < at + len)
            {
                last = Some((at, at + len, width));
            }
        }
        let (at, end, width) = last?;
        let header = [&SOI_MARKER, &bytes[at..end]].concat();
        let (at, data_at) = (from + at as u64, from + end as u64);
        if data_at + STEP < start {
            return None;
        }
        let from = start.saturating_sub(FURTHEST);
        let before = self.read_range(from..data_at)?;
        let mut begins = before.windows(2).enumerate();
        let is_whole = begins.any(|(at, pair)| {
            let segments = &before[at + SOI_MARKER.len()..];
            pair == SOI_MARKER
                && jpeg::measure_header(segments, self.scratch)
                    .is_some_and(|(len, _)| len == segments.len())
        });
        Some(HeaderInFront {
            start: at,
            data_start: data_at,
            bytes: header,
            width,
            is_complete: is_whole,
        })
    }

    /// The photograph of which `front` is what is left of its header, as far as its data goes
    /// on behind that and up to `end` at the most. `None` when that shows too little.
    fn piece_with_own_header(&mut self, front: &HeaderInFront, end: u64) -> Option<Graft> {
        let start = ByteOffset::new(front.start.checked_sub(SOI_MARKER.len() as u64)?);
        let src = &mut WithRestoredSoi {
            src: self.src,
            soi_offset: start.get(),
        };
        let photograph = Photograph::read(src, start, end, self.grids.clone(), self.scratch);
        let photograph = photograph.ok()??;
        let (header, across) = (photograph.header(), photograph.mcus_per_row());
        let verdict = jpeg::validate(src, start, end, self.scratch).ok()?;
        let (until, units) = if let Verdict::Whole(length) = verdict {
            // With the data of another in it, it would not end behind its last unit.
            (start.get().saturating_add(length), photograph.mcu_count())
        } else {
            let nobody = Spans::default();
            let (own, cost) =
                join::follow_first_piece(src, &photograph, &nobody, end, self.scratch);
            self.cost.merge(cost);
            (own.range.end_saturating().get(), to_usize(own.mcus))
        };
        let rows = u32::try_from(units / across).ok()?;
        if !is_large_enough(
            header.dimensions().0,
            rows.checked_mul(header.mcu_size().1)?,
        ) {
            return None;
        }
        let bytes = self.read_range(front.data_start..until)?;
        let own = Graft {
            range: ByteRange::new(ByteOffset::new(front.data_start), bytes.len() as u64),
            dimensions: header.dimensions(),
            donated_header: DonatedHeader {
                bytes: front.bytes.as_slice().into(),
                donor: Some(ByteOffset::new(front.start)),
            },
            resume_point: ResumePoint {
                extent: 0,
                mcu_index: 0,
                skipped_bits: 0,
                dc_values: DcValues::default(),
            },
            has_own_header: true,
        };
        self.opens_as_image(&own, &bytes).then_some(own)
    }

    /// The last piece of `data`, with which an image ends when it says so. It is kept when it
    /// shows enough. When nothing says what the last of the data is, it is where that begins.
    /// `None` when it is no data of an image.
    fn last_piece_in(
        &mut self,
        data: MediumBytes<'_>,
        ends_image: bool,
    ) -> Option<LastPiece<Graft>> {
        let any = self.donors.first()?.header(self.scratch)?;
        let mut enter = |at| DecodedTail::decode(&any, data, at, ends_image, self.scratch);
        let mut entered = enter(0)?;
        if let Some(more @ 1..) = entered.mcus.len().checked_sub(MAX_PIECE_MCUS) {
            entered = enter(entered.offset_of_mcu(more))?;
        }
        let nothing_from = |index: usize| LastPiece {
            start: entered.mcu_on_medium(index),
            piece: None,
        };
        let Some(seen) = self.detect_picture(&entered) else {
            let asked = entered.mcus.len().min(MAX_WIDTH_SAMPLES);
            return Some(nothing_from(entered.mcus.len() - asked));
        };
        if seen.mcus.end < entered.mcus.len() {
            return Some(nothing_from(seen.mcus.end));
        }
        let nothing = nothing_from(seen.mcus.start);
        let piece = self.cut_out_piece(entered, &seen, ends_image);
        Some(piece.unwrap_or(nothing))
    }

    /// The piece that the last units of `entered` are by what was `seen` in them. It is kept when
    /// it shows enough.
    fn cut_out_piece(
        &mut self,
        mut entered: DecodedTail<'_>,
        seen: &DetectedPicture,
        is_end: bool,
    ) -> Option<LastPiece<Graft>> {
        /// Units by which the place that the rows say is off from where the piece begins.
        const NEAR: usize = 2 * EDGE_WINDOW_MCUS;

        let Range { start, end } = seen.mcus;
        let (first, sure) = (start.saturating_sub(NEAR), (start + NEAR).min(end));
        entered.mcus.drop_first(first);
        let drawn = self.render(&mut entered, seen, sure - first)?;
        let RenderedTail {
            photograph,
            raster,
            end,
            ..
        } = &drawn;
        let borders = PieceBoundary::find_all(photograph, &entered, raster, *end)?;
        let header = photograph.header();
        let (start, mut piece) =
            PieceBoundary::decode_piece(&borders, header, &entered, self.scratch)?;
        // A plain bar goes on in rows of any width, and shows nothing.
        let across = seen.mcus_per_row;
        let is_one = detect_mcus_per_row(&piece.mcus.samples, across + 1) == Some(across);
        let graft = is_one
            .then(|| self.graft_from(&drawn, &mut piece, is_end))
            .flatten();
        Some(LastPiece {
            start,
            piece: graft,
        })
    }

    /// The bytes of the medium in `range`.
    fn read_range(&mut self, range: Range<u64>) -> Option<Vec<u8>> {
        let length = range.end.checked_sub(range.start).filter(|len| *len > 0)?;
        let range = ByteRange::new(ByteOffset::new(range.start), length);
        let mut bytes = Vec::with_capacity(usize::try_from(length).ok()?);
        ExtentReader::new(self.src, &[range])
            .read_to_end(&mut bytes)
            .ok()?;
        self.cost.add_hypothesis(length);
        (bytes.len() as u64 == length).then_some(bytes)
    }

    /// What the last units of `entered` show.
    ///
    /// Their data does not say whether the blocks of a unit lie beside each other or below.
    /// So they are read as each of the lenders has it, with the same steps. The first line of
    /// the first block is the same in all of these, but another line touches it from above.
    fn detect_picture(&mut self, entered: &DecodedTail<'_>) -> Option<DetectedPicture> {
        let mut layouts: Vec<((u32, u32), DecodedMcus)> = Vec::new();
        for lender in self.donors {
            if layouts.iter().any(|(unit, _)| *unit == lender.mcu_size) {
                continue;
            }
            let laid_out = self.donors.first()?.with_sampling_of(lender);
            let header = laid_out.header(self.scratch)?.without_limits();
            let units = entered.decode_last(usize::MAX, &header, self.scratch)?;
            layouts.push((lender.mcu_size, units));
        }
        let seen = layouts.iter().filter_map(|(unit, units)| {
            let across = detect_mcus_per_row(&units.samples, to_usize(MAX_WIDTH / unit.0))?;
            let (shown, tells) = find_picture(&units.samples, across);
            Some((tells, across, shown))
        });
        let (_, across, units) = seen.max_by(|one, other| one.0.total_cmp(&other.0))?;
        let apart = |looks: &[McuSample]| -> f32 {
            let shown = &looks[units.clone()];
            let pairs = shown.iter().zip(shown.get(across..).unwrap_or_default());
            let off = pairs.map(|(above, below)| {
                let off = above.edge_rows.bottom.brightness[0] - below.edge_rows.top.brightness[0];
                (1.0 + off * off / EDGE_SCALE_SQUARED).ln()
            });
            off.sum()
        };
        let layouts = layouts.iter();
        let layouts = layouts.map(|(unit, units)| (*unit, apart(&units.samples)));
        let (unit, _) = layouts.min_by(|one, other| one.1.total_cmp(&other.1))?;
        Some(DetectedPicture {
            mcu_size: unit,
            mcus_per_row: across,
            mcus: units,
        })
    }

    /// Draws `entered` as the picture that was `seen`, by the header that fits it best. Those
    /// behind the first `sure` units are all of it.
    ///
    /// When nothing speaks for the steps of that header, they are multiplied so that the
    /// picture reaches from black to white. Of the first units those are left out that cannot
    /// be of one picture with the others.
    fn render(
        &mut self,
        entered: &mut DecodedTail<'_>,
        seen: &DetectedPicture,
        sure: usize,
    ) -> Option<RenderedTail> {
        let across = seen.mcus_per_row;
        let (lender, mut header) = self.choose_donor(entered, seen, entered.mcus.len() - sure)?;
        let mut lender = lender.clone();
        entered.decode_again(&header, self.scratch)?;
        let taken_up = header.dynamic_range_used(&entered.mcus.dc_ranges[sure..]);
        if !PLAUSIBLE_DYNAMIC_RANGE.contains(&taken_up) {
            lender = lender.with_quantizers_scaled(taken_up.recip());
            header = lender.header(self.scratch)?;
            entered.decode_again(&header, self.scratch)?;
        }
        let values = entered.mcus.centered_dc_values(&header)?;
        // Whatever it is that they begin with, the rows of a picture lie as far apart.
        let first = if header.restart_interval() > 0 {
            to_usize(entered.mcus.start_position().mcu_index())
        } else {
            across
        };
        let end = first + entered.mcus.len();
        let (columns, rows) = header.mcu_size();
        let size = |units: usize, pixels: u32| u32::try_from(units).ok()?.checked_mul(pixels);
        let (width, height) = (size(across, columns)?, size(end.div_ceil(across), rows)?);
        let head = lender.bytes_with_size(width, height)?;
        let (src, limit) = (&mut Cursor::new(&head), head.len() as u64);
        let start = ByteOffset::new(0);
        let photograph = Photograph::read(src, start, limit, self.grids.clone(), self.scratch);
        let photograph = photograph.ok()??;
        let raster = entered.render_alone(&head, photograph.header(), first, values)?;
        Some(RenderedTail {
            donor: lender,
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
    /// any it is one with which the picture is as [`PLAUSIBLE_DYNAMIC_RANGE`] as any photograph, when there is
    /// one. Of these it is the nearest on the medium, and one of a picture that is as wide
    /// comes before all others, because the same camera took that the soonest.
    fn choose_donor(
        &mut self,
        entered: &DecodedTail<'_>,
        seen: &DetectedPicture,
        sure: usize,
    ) -> Option<(&'a HeaderDonor, JpegHeader)> {
        /// Headers from photographs that are tried, and units that each is tried on.
        const MOST: usize = 8;
        const UNITS: usize = 4096;
        /// How much worse than the best one that is as good may fit.
        const AS_GOOD: f32 = 1.15;

        let is_wide = |lender: &HeaderDonor| to_usize(lender.mcus_per_row()) == seen.mcus_per_row;
        let near = self.donors.iter();
        let mut near: Vec<&HeaderDonor> = near
            .filter(|lender| lender.mcu_size == seen.mcu_size)
            .collect();
        near.sort_by_key(|lender| (!is_wide(lender), lender.distance_from(entered.data.start)));
        let mut different: Vec<&HeaderDonor> = Vec::with_capacity(MOST + 1);
        for lender in near {
            let is_tried = different.len() < MOST || lender.origin == Origin::Typical;
            if is_tried && different.iter().all(|other| other.bytes != lender.bytes) {
                different.push(lender);
            }
        }
        let asked = sure.clamp(EDGE_WINDOW_MCUS, UNITS);
        let fits = different.into_iter().filter_map(|lender| {
            let header = lender.header(self.scratch)?;
            let units = entered.decode_last(asked, &header.without_limits(), self.scratch)?;
            let is_likely =
                PLAUSIBLE_DYNAMIC_RANGE.contains(&header.dynamic_range_used(&units.dc_ranges));
            let off = row_mismatch(&units.samples, seen.mcus_per_row);
            Some((off, is_likely, lender, header))
        });
        let mut fits: Vec<(f32, bool, &HeaderDonor, JpegHeader)> = fits.collect();
        let off = fits.iter().map(|(off, ..)| *off);
        let best = off.fold(f32::MAX, f32::min);
        fits.retain(|(off, ..)| *off <= AS_GOOD * best);
        let likely = fits.iter().position(|(_, is_likely, ..)| *is_likely);
        let (_, _, lender, header) = fits.into_iter().nth(likely.unwrap_or(0))?;
        Some((lender, header))
    }

    /// The picture of `piece`, which `drawn` shows behind something else. `None` when it
    /// shows too little.
    fn graft_from(
        &mut self,
        drawn: &RenderedTail,
        piece: &mut DecodedTail<'_>,
        is_end: bool,
    ) -> Option<Graft> {
        let header = drawn.photograph.header();
        let across = drawn.photograph.mcus_per_row();
        let mut values = piece.mcus.centered_dc_values(header)?;
        let units = piece.mcus.len();
        let mut firsts =
            possible_first_mcus(header, piece.mcus.start_position().mcu_index(), across);
        let first = if is_end {
            // An image ends where a row of it does.
            firsts.find(|first| (first + units).is_multiple_of(across))?
        } else {
            // The piece can begin in front of what was drawn, so its first unit is counted
            // from the end, but for whole rows.
            let columns = drawn.raster.column_scores(units, drawn.end);
            let tells = |first: usize| columns[first % across];
            // Of those that say the same it takes the last, and the first is what is asked for.
            let firsts = firsts.rev();
            firsts.max_by(|one, other| tells(*one).total_cmp(&tells(*other)))?
        };
        // Something has to lead up to where the levels go on from.
        let mut first = first;
        if first == 0 {
            piece.mcus.drop_first(1);
            first = 1;
            values = piece.mcus.centered_dc_values(header)?;
        }

        let (_, rows) = header.mcu_size();
        let end = u32::try_from(first + piece.mcus.len()).ok()?;
        let across = u32::try_from(across).ok()?;
        let width = drawn.donor.picture_width(across);
        let height = end.div_ceil(across).checked_mul(rows)?;
        let own = height - u32::try_from(first).ok()? / across * rows;
        if !is_large_enough(width, own) {
            return None;
        }
        let (own, skipped_bits) = piece.own_data()?;
        let graft = Graft {
            range: own.range(),
            donated_header: DonatedHeader {
                bytes: drawn.donor.bytes_with_size(width, height)?,
                donor: match drawn.donor.origin {
                    Origin::Medium(start) => Some(start),
                    Origin::Reference | Origin::Typical => None,
                },
            },
            resume_point: ResumePoint {
                extent: 0,
                mcu_index: u32::try_from(first).ok()?,
                skipped_bits,
                dc_values: values,
            },
            dimensions: (width, height),
            has_own_header: false,
        };
        self.opens_as_image(&graft, own.bytes).then_some(graft)
    }

    /// Whether the file of `graft`, whose data `bytes` are, is an image.
    fn opens_as_image(&mut self, graft: &Graft, bytes: &[u8]) -> bool {
        let Graft {
            range,
            donated_header: lent,
            resume_point: rest,
            ..
        } = graft;
        let composed = compose(Some(&lent.bytes), bytes, &[*range], &[*rest], self.scratch);
        composed.is_some_and(|composed| composed.is_image(self.scratch, &mut self.cost))
    }
}

/// Whether a picture of so many pixel `columns` shows enough with that many `rows` of them.
fn is_large_enough(columns: u32, rows: u32) -> bool {
    columns >= MIN_WIDTH && rows >= MIN_ROWS.max(columns / MAX_COLUMNS_PER_ROW)
}

/// A medium with the start of an image in front of a header that has lost its own.
struct WithRestoredSoi<'a, R> {
    src: &'a mut R,
    /// Where it is put.
    soi_offset: u64,
}

impl<R: Read + Seek> Read for WithRestoredSoi<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let from = self.src.stream_position()?;
        let read = self.src.read(buf)?;
        for (at, byte) in (self.soi_offset..).zip(SOI_MARKER) {
            let into = at.checked_sub(from).map(usize::try_from);
            if let Some(place) = into.and_then(|into| buf[..read].get_mut(into.ok()?)) {
                *place = byte;
            }
        }
        Ok(read)
    }
}

impl<R: Seek> Seek for WithRestoredSoi<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.src.seek(pos)
    }
}

/// The units of a picture that data can begin with whose first one is `unit` by what the
/// data says of it, for each column of units the first that it can be.
///
/// Nothing says it but a restart marker. One comes behind every interval, and their eight
/// numbers go round.
fn possible_first_mcus(
    header: &JpegHeader,
    unit: u32,
    across: usize,
) -> impl DoubleEndedIterator<Item = usize> + use<> {
    let interval = usize::from(header.restart_interval());
    let (first, round) = match interval {
        0 => (0, 1),
        _ => (to_usize(unit), 8 * interval),
    };
    // As many as there are columns come to each that any comes to.
    (0..across).map(move |turn| first + turn * round)
}

/// How far the lines are apart where the units of `looks` touch those above them, as a part of
/// how far these units are.
fn row_mismatch(looks: &[McuSample], across: usize) -> f32 {
    let (mut touch, mut apart) = (0.0_f32, 0.0_f32);
    for (above, below) in looks.iter().zip(looks.get(across..).unwrap_or_default()) {
        let lines = above
            .edge_rows
            .bottom
            .brightness
            .iter()
            .zip(below.edge_rows.top.brightness);
        touch += lines
            .map(|(above, below)| (above - below).abs())
            .sum::<f32>();
        apart += 2.0 * (above.level[0] - below.level[0]).abs();
    }
    touch / apart.max(to_f32(1))
}

/// What the standard gives as an example of how finely pictures are kept, for their
/// brightness and for their colours, in the order of a `DQT`. Source: T.81 §K.1.
const LUMA_QUANTIZERS: [u8; 64] = [
    16, 11, 12, 14, 12, 10, 16, 14, 13, 14, 18, 17, 16, 19, 24, 40, 26, 24, 22, 22, 24, 49, 35, 37,
    29, 40, 58, 51, 61, 60, 57, 51, 56, 55, 64, 72, 92, 78, 64, 68, 87, 69, 55, 56, 80, 109, 81,
    87, 95, 98, 103, 104, 103, 62, 77, 113, 121, 112, 100, 120, 92, 101, 103, 99,
];
const CHROMA_QUANTIZERS: [u8; 64] = [
    17, 18, 18, 24, 21, 24, 47, 26, 26, 47, 99, 66, 56, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// How many codes of each length its tables have, for the levels of blocks and for what is
/// drawn on these, and what the codes stand for. Source: T.81 §K.3.
const LUMA_DC_CODE_COUNTS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const CHROMA_DC_CODE_COUNTS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_SYMBOLS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const LUMA_AC_CODE_COUNTS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
const LUMA_AC_SYMBOLS: [u8; 162] = [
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
const CHROMA_AC_CODE_COUNTS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119];
const CHROMA_AC_SYMBOLS: [u8; 162] = [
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
