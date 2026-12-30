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

use std::cmp::Reverse;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::ops::{Range, RangeInclusive};

use super::compose::{
    DecodableRange, DecodedTail, EDGE_SCALE_SQUARED, EDGE_WINDOW_MCUS, LastPiece,
    MAX_WIDTH_SAMPLES, MediumBytes, PieceBoundary, compose, detect_mcus_per_row, find_picture,
};
use super::entropy::{DcValues, JpegHeader, LEVEL_COMPONENTS};
use super::evidence::McuSample;
use super::join::{self, Photograph};
use super::raster::Raster;
use super::runs::OrphanRun;
use super::{ByteReader, ClusterGrids, Cost, Scratch, Verdict, jpeg, read_extents, to_usize};
use crate::finding::{ByteOffset, ByteRange, DonatedHeader, MediumError, ResumePoint, Spans};

/// Most bytes that the segments of a header have together which say how its data is
/// read. Those of a camera have less than one kilobyte.
const MAX_HEADER_BYTES: usize = 1 << 16;

/// Most MCUs of a piece, as many as a photograph of 16 megapixels has. A longer one is
/// shown in parts.
const MAX_PIECE_MCUS: usize = 1 << 16;

/// Pixel columns that the picture of a piece has at the least. Smaller ones are those of
/// web pages and thumbnails, and a part of one shows nothing.
const MIN_WIDTH: u32 = 640;

/// Pixel columns that a picture has at the most.
const MAX_WIDTH: u32 = 6400;

/// Pixel rows of the smallest piece that is worth a file, and how many times as wide it is at
/// the most: a twentieth of a picture that is three quarters as high as it is wide.
const MIN_HEIGHT: u32 = 64;
const MAX_ASPECT_RATIO: u32 = 27;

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
    /// Pixel columns and rows of an MCU.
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
        /// Where the size stands in the segment of a frame. Source: T.81 §B.2.2.
        const SIZE_OFFSET: usize = 5;

        let Scratch {
            read_buffer,
            payload,
            ..
        } = scratch;
        let mut src = ByteReader::new(src, start.get(), limit, read_buffer);
        if !jpeg::read_soi(&mut src)? {
            return Ok(None);
        }
        let (mut bytes, mut size) = (SOI_MARKER.to_vec(), None);
        while bytes.len() <= MAX_HEADER_BYTES
            && let Some(code) = jpeg::read_marker(&mut src)?
            && jpeg::has_segment(code)
            && jpeg::read_segment(&mut src, payload)?
        {
            match code {
                jpeg::SOF0 | jpeg::SOF1 => {
                    if let Some(field) = payload.get_mut(1..5) {
                        let width = u16::from_be_bytes([field[2], field[3]]);
                        size = Some((bytes.len() + SIZE_OFFSET, width));
                        field.fill(0);
                    }
                }
                jpeg::DQT | jpeg::DHT | jpeg::DRI | jpeg::SOS | APP14 => {}
                _ if jpeg::is_frame(code) => break,
                _ => continue,
            }
            bytes.extend(segment(code, payload));
            if code == jpeg::SOS {
                return Ok(size.and_then(|(size_offset, width)| {
                    let donor = Self {
                        bytes: bytes.into(),
                        size_offset,
                        width,
                        mcu_size: (0, 0),
                        origin: Origin::Medium(start),
                    };
                    let mcu_size = donor.header(scratch)?.mcu_size();
                    Some(Self { mcu_size, ..donor })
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
        let donor = Self::read(src, ByteOffset::new(0), end, &mut Scratch::new()).ok()??;
        Some(Self {
            origin: Origin::Reference,
            ..donor
        })
    }

    /// Headers that no photograph donates, with the tables that nearly all cameras write, for
    /// every way in which these lay out the blocks of an MCU. One of them reads the data of
    /// 90 of 97 cameras.
    #[must_use]
    pub fn typical() -> Vec<Self> {
        /// Blocks of the brightness in a row of an MCU and in a column, and MCUs between two
        /// restart markers.
        const LAYOUTS: [(u8, u8, u16); 5] = [(2, 1, 0), (1, 2, 0), (2, 2, 0), (1, 1, 0), (2, 1, 4)];

        let donors = LAYOUTS.into_iter().filter_map(|(across, down, interval)| {
            let header = typical_header(across << 4 | down, interval);
            Some(Self {
                origin: Origin::Typical,
                ..Self::from_reference(&header)?.with_quantizers_scaled(0.5)
            })
        });
        donors.collect()
    }

    /// Where the photograph begins that it comes from, when that lies on the medium.
    pub(crate) fn start_on_medium(&self) -> Option<ByteOffset> {
        match self.origin {
            Origin::Medium(start) => Some(start),
            Origin::Reference | Origin::Typical => None,
        }
    }

    /// What its data is read with. `None` when no decoder here knows its coding.
    #[must_use]
    pub fn header(&self, scratch: &mut Scratch) -> Option<JpegHeader> {
        let bytes = self.bytes_with_size(u32::from(self.width), 1)?;
        let (src, end) = (&mut Cursor::new(&bytes), bytes.len() as u64);
        let (header, _) = JpegHeader::read(src, ByteOffset::new(0), end, scratch).ok()??;
        Some(header)
    }

    /// The header of a picture of so many pixel columns and rows.
    fn bytes_with_size(&self, width: u32, height: u32) -> Option<Box<[u8]>> {
        let mut bytes = self.bytes.clone();
        let size = [u16::try_from(height).ok()?, u16::try_from(width).ok()?];
        let field = bytes.get_mut(self.size_offset..self.size_offset + 4)?;
        field.copy_from_slice(size.map(u16::to_be_bytes).as_flattened());
        Some(bytes)
    }

    /// The same for data whose blocks lie in an MCU as in one of `other`.
    fn with_sampling_of(&self, other: &Self) -> Self {
        /// Where the first component says how its blocks lie, counted from the size, and
        /// bytes from there to where the next one does. Source: T.81 §B.2.2.
        const FIRST_SAMPLING_OFFSET: usize = 6;
        const COMPONENT_BYTES: usize = 3;

        let mut donor = self.clone();
        for component in 0..LEVEL_COMPONENTS {
            let offset = FIRST_SAMPLING_OFFSET + component * COMPONENT_BYTES;
            let own = donor.bytes.get_mut(self.size_offset + offset);
            if let Some((own, other)) = own.zip(other.bytes.get(other.size_offset + offset)) {
                *own = *other;
            }
        }
        donor.mcu_size = other.mcu_size;
        donor
    }

    /// The same with all quantizers multiplied by `factor`.
    fn with_quantizers_scaled(&self, factor: f64) -> Self {
        let mut donor = self.clone();
        let mut rest = &mut donor.bytes[SOI_MARKER.len()..];
        while let Some((&mut [_, code, high, low], behind)) = rest.split_first_chunk_mut() {
            let len = usize::from(u16::from_be_bytes([high, low])).saturating_sub(2);
            let Some((payload, next)) = behind.split_at_mut_checked(len) else {
                break;
            };
            if code == jpeg::DQT {
                scale_quantizers(payload, factor);
            }
            rest = next;
        }
        donor
    }

    /// MCUs in a row of its own picture.
    fn mcus_per_row(&self) -> u32 {
        u32::from(self.width).div_ceil(self.mcu_size.0)
    }

    /// Pixel columns of a picture with so many MCUs in a row: those of its own when it has
    /// as many.
    fn picture_width(&self, mcus_per_row: u32) -> u32 {
        if self.mcus_per_row() == mcus_per_row {
            u32::from(self.width)
        } else {
            mcus_per_row * self.mcu_size.0
        }
    }

    /// How far it is from the byte `offset` of the medium. The nearest one is that of the same
    /// camera the soonest.
    fn distance_from(&self, offset: u64) -> u64 {
        match self.origin {
            Origin::Medium(start) => start.get().abs_diff(offset),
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
    /// photograph, and every MCU is where it belongs.
    pub has_own_header: bool,
}

/// Data that no photograph has, and the clusters on which its pieces begin and end.
#[derive(Clone, Copy, Debug)]
pub struct OrphanData<'a> {
    pub run: OrphanRun,
    pub grids: &'a ClusterGrids,
}

/// Finds the pieces of photographs in `orphan`, whose data is of the coding of all the
/// `donors`.
///
/// Pieces of several photographs can lie right behind each other, and the data goes on
/// from one to the next without a fault. So the last of them is taken first, up to where
/// the pixels say that something else ends, and then those in front of it.
///
/// Between two of them it is asked whether it `must_stop`.
pub fn find_pieces<R: Read + Seek>(
    src: &mut R,
    orphan: OrphanData<'_>,
    donors: &[HeaderDonor],
    scratch: &mut Scratch,
    must_stop: &dyn Fn() -> bool,
) -> (Vec<Graft>, Cost) {
    let min_mcus = donors.iter().map(|donor| {
        let (mcu_width, mcu_height) = donor.mcu_size;
        MIN_WIDTH.div_ceil(mcu_width) * MIN_HEIGHT.div_ceil(mcu_height)
    });
    if min_mcus.min().is_none_or(|min| orphan.run.mcus < min) {
        return (Vec::new(), Cost::default());
    }
    let mut search = DonorSearch {
        src,
        scratch,
        donors,
        grids: orphan.grids,
        cost: Cost::default(),
    };
    let pieces = search.pieces_in(orphan.run, must_stop);
    (pieces, search.cost)
}

/// The search for the pieces in one run.
struct DonorSearch<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    donors: &'a [HeaderDonor],
    grids: &'a ClusterGrids,
    cost: Cost,
}

/// The header that some data stands behind, as far as it is left.
struct HeaderInFront {
    /// Where on the medium the first segment lies that is left, and where the data begins.
    start: u64,
    data_start: u64,
    /// The header of an image with these segments.
    bytes: Box<[u8]>,
    /// Pixel columns of the picture.
    width: u32,
    /// Whether nothing of it is gone.
    is_complete: bool,
}

/// The picture that the last MCUs of some data show.
struct DetectedPicture {
    /// Pixel columns and rows of an MCU of it.
    mcu_size: (u32, u32),
    mcus_per_row: usize,
    /// Which of the MCUs show it.
    mcus: Range<usize>,
}

/// Some data as a picture of the width that it says it has.
struct RenderedTail {
    donor: HeaderDonor,
    /// What a photograph with this header and of this width would be.
    photograph: Photograph,
    raster: Raster,
    /// The MCU of it behind the last one that the data has.
    end: usize,
}

impl<'a, R: Read + Seek> DonorSearch<'a, R> {
    fn pieces_in(&mut self, run: OrphanRun, must_stop: &dyn Fn() -> bool) -> Vec<Graft> {
        /// Pixel columns of the widest MCU that a camera writes. The picture of a piece has
        /// whole ones.
        const MAX_MCU_WIDTH: u32 = 32;

        let Range { mut start, end } = run.range.into();
        let mut pieces = Vec::new();
        let own_header = self.header_in_front_of(start);
        if let Some(header) = &own_header
            && !header.is_complete
            && let Some(piece) = self.piece_with_own_header(header, end)
        {
            start = piece.range.end_saturating().get();
            pieces.push(piece);
        }
        let read = |search: &mut Self, range| {
            if must_stop() {
                None
            } else {
                search.read_range(range)
            }
        };
        let rest = DecodableRange {
            range: start..end,
            ends_image: run.ends_image,
            grids: self.grids,
        };
        pieces.extend(rest.pieces_backwards(self, read, Self::last_piece_in));
        // Behind a header that is complete lies the picture of an image of which it is known
        // where it begins, and why nobody has it.
        if let Some(header) = own_header.filter(|header| header.is_complete) {
            pieces.pop_if(|first| header.width.abs_diff(first.dimensions.0) < MAX_MCU_WIDTH);
        }
        pieces
    }

    /// The header that ends in front of the data in which a decoder came into step at the byte
    /// `data` of the medium.
    fn header_in_front_of(&mut self, data: u64) -> Option<HeaderInFront> {
        /// Bytes that a decoder needs for that at the most, and the sector that it was let in
        /// at. What lies further behind a header is not its data.
        const MAX_SYNC_BYTES: u64 = 4 * 1024;
        /// The same with those of the segments that say how the data is read.
        const MAX_TABLES_DISTANCE: u64 = 2 * MAX_SYNC_BYTES;
        /// Bytes that the longest segment has, and these. A longer header is that of a
        /// photograph, of which it is known where it begins.
        const MAX_HEADER_DISTANCE: u64 = 64 * 1024 + MAX_TABLES_DISTANCE;
        /// Bytes behind the marker in front of the data that the decoder went on in.
        const DATA_BYTES: u64 = 64;

        let near_start = data.saturating_sub(MAX_TABLES_DISTANCE);
        let near = self.read_range(near_start..data + DATA_BYTES)?;
        let headers = near.windows(2).enumerate().filter_map(|(at, pair)| {
            if pair[0] != 0xFF || !jpeg::has_segment(pair[1]) {
                return None;
            }
            let (len, width) = jpeg::measure_header(&near[at..], self.scratch)?;
            Some((at..at + len, width))
        });
        // The one that ends last, from its first segment on.
        let (segments, width) = headers.min_by_key(|(segments, _)| Reverse(segments.end))?;
        let data_start = near_start + segments.end as u64;
        if data_start + MAX_SYNC_BYTES < data {
            return None;
        }
        let before = self.read_range(data.saturating_sub(MAX_HEADER_DISTANCE)..data_start)?;
        let is_complete = before.windows(2).enumerate().any(|(at, pair)| {
            let segments = &before[at + SOI_MARKER.len()..];
            pair == SOI_MARKER
                && jpeg::measure_header(segments, self.scratch)
                    .is_some_and(|(len, _)| len == segments.len())
        });
        Some(HeaderInFront {
            start: near_start + segments.start as u64,
            data_start,
            bytes: [&SOI_MARKER, &near[segments]].concat().into(),
            width,
            is_complete,
        })
    }

    /// The photograph of which `header` is what is left of its own, as far as its data goes
    /// on behind that and up to `end` at the most. `None` when that shows too little.
    fn piece_with_own_header(&mut self, header: &HeaderInFront, end: u64) -> Option<Graft> {
        let start = ByteOffset::new(header.start.checked_sub(SOI_MARKER.len() as u64)?);
        let src = &mut WithRestoredSoi {
            src: self.src,
            soi_offset: start.get(),
        };
        let photograph =
            Photograph::read(src, start, end, self.grids.clone(), self.scratch).ok()??;
        let verdict = jpeg::validate(src, start, end, self.scratch).ok()?;
        let (data_end, mcus) = if let Verdict::Whole(len) = verdict {
            // With the data of another in it, it would not end behind its last MCU.
            (start.get().saturating_add(len), photograph.mcu_count())
        } else {
            let nobody = Spans::default();
            let (own, cost) =
                join::follow_first_piece(src, &photograph, &nobody, end, self.scratch);
            self.cost.merge(cost);
            (own.range.end_saturating().get(), to_usize(own.mcus))
        };
        let dimensions = photograph.header().dimensions();
        let (_, mcu_height) = photograph.header().mcu_size();
        let rows = u32::try_from(mcus / photograph.mcus_per_row()).ok()?;
        if !is_large_enough(dimensions.0, rows.checked_mul(mcu_height)?) {
            return None;
        }
        let data = self.read_range(header.data_start..data_end)?;
        let piece = Graft {
            range: ByteRange::from(header.data_start..data_end),
            donated_header: DonatedHeader {
                bytes: header.bytes.clone(),
                donor: Some(ByteOffset::new(header.start)),
            },
            resume_point: ResumePoint {
                extent: 0,
                mcu_index: 0,
                skipped_bits: 0,
                dc_values: DcValues::default(),
            },
            dimensions,
            has_own_header: true,
        };
        self.opens_as_image(&piece, &data).then_some(piece)
    }

    /// The last piece of `data`, with which an image ends when it says so. It is kept when it
    /// shows enough. When nothing says what the last of the data is, it is where that begins.
    /// `None` when it is no data of an image.
    fn last_piece_in(
        &mut self,
        data: MediumBytes<'_>,
        ends_image: bool,
    ) -> Option<LastPiece<Graft>> {
        let header = self.donors.first()?.header(self.scratch)?;
        let mut tail = DecodedTail::decode(&header, data, 0, ends_image, self.scratch)?;
        if let Some(surplus @ 1..) = tail.mcus.len().checked_sub(MAX_PIECE_MCUS) {
            let from = tail.offset_of_mcu(surplus);
            tail = DecodedTail::decode(&header, data, from, ends_image, self.scratch)?;
        }
        let nothing_from = |index: usize| LastPiece {
            start: tail.mcu_on_medium(index),
            piece: None,
        };
        let Some(picture) = self.detect_picture(&tail) else {
            let asked_from = tail.mcus.len().saturating_sub(MAX_WIDTH_SAMPLES);
            return Some(nothing_from(asked_from));
        };
        if picture.mcus.end < tail.mcus.len() {
            return Some(nothing_from(picture.mcus.end));
        }
        let nothing = nothing_from(picture.mcus.start);
        Some(self.cut_out_piece(tail, &picture).unwrap_or(nothing))
    }

    /// The piece that the last MCUs of `tail` are by the `picture` in them. It is kept when
    /// it shows enough.
    fn cut_out_piece(
        &mut self,
        mut tail: DecodedTail<'_>,
        picture: &DetectedPicture,
    ) -> Option<LastPiece<Graft>> {
        /// MCUs by which the place that the rows say is off from where the piece begins.
        const MAX_START_ERROR: usize = 2 * EDGE_WINDOW_MCUS;

        let Range { start, end } = picture.mcus;
        let first = start.saturating_sub(MAX_START_ERROR);
        let first_sure = (start + MAX_START_ERROR).min(end) - first;
        tail.mcus.drop_first(first);
        let rendered = self.render(&mut tail, picture, first_sure)?;
        let photograph = &rendered.photograph;
        let boundaries =
            PieceBoundary::find_all(photograph, &tail, &rendered.raster, rendered.end)?;
        let (start, mut piece) =
            PieceBoundary::decode_piece(&boundaries, photograph.header(), &tail, self.scratch)?;
        // A plain bar goes on in rows of any width, and shows nothing.
        let max_mcus_per_row = picture.mcus_per_row + 1;
        let own_mcus_per_row = detect_mcus_per_row(&piece.mcus.samples, max_mcus_per_row);
        let piece = if own_mcus_per_row == Some(picture.mcus_per_row) {
            self.graft_from(&rendered, &mut piece)
        } else {
            None
        };
        Some(LastPiece { start, piece })
    }

    /// What the last MCUs of `tail` show.
    ///
    /// Their data does not say whether the blocks of an MCU lie beside each other or below.
    /// So they are read as each of the donors has it, with the same quantizers. The first line
    /// of the first block is the same in all of these, but another line touches it from above.
    fn detect_picture(&mut self, tail: &DecodedTail<'_>) -> Option<DetectedPicture> {
        let mut layouts: Vec<((u32, u32), Vec<McuSample>)> = Vec::new();
        for donor in self.donors {
            if layouts.iter().all(|(size, _)| *size != donor.mcu_size) {
                let laid_out = self.donors.first()?.with_sampling_of(donor);
                let header = laid_out.header(self.scratch)?.without_limits();
                let mcus = tail.decode_last(usize::MAX, &header, self.scratch)?;
                layouts.push((donor.mcu_size, mcus.samples));
            }
        }
        let pictures = layouts.iter().filter_map(|(mcu_size, samples)| {
            let max_mcus_per_row = to_usize(MAX_WIDTH / mcu_size.0);
            let mcus_per_row = detect_mcus_per_row(samples, max_mcus_per_row)?;
            let (mcus, evidence) = find_picture(samples, mcus_per_row);
            Some((evidence, mcus_per_row, mcus))
        });
        let (_, mcus_per_row, mcus) =
            pictures.max_by(|(one, ..), (other, ..)| one.total_cmp(other))?;
        let distances = layouts.iter().map(|(mcu_size, samples)| {
            let distance = row_distance(&samples[mcus.clone()], mcus_per_row);
            (*mcu_size, distance)
        });
        let (mcu_size, _) = distances.min_by(|(_, one), (_, other)| one.total_cmp(other))?;
        Some(DetectedPicture {
            mcu_size,
            mcus_per_row,
            mcus,
        })
    }

    /// Draws `tail` as the `picture` that it shows, by the header that fits it best. Those from
    /// its MCU `first_sure` on are all of it.
    ///
    /// When nothing speaks for the quantizers of that header, they are multiplied so that the
    /// picture reaches from black to white. Of the first MCUs those are left out that cannot
    /// be of one picture with the others.
    fn render(
        &mut self,
        tail: &mut DecodedTail<'_>,
        picture: &DetectedPicture,
        first_sure: usize,
    ) -> Option<RenderedTail> {
        let mcus_per_row = picture.mcus_per_row;
        let (donor, mut header) = self.choose_donor(tail, picture, tail.mcus.len() - first_sure)?;
        let mut donor = donor.clone();
        tail.decode_again(&header, self.scratch)?;
        let range_used = header.dynamic_range_used(&tail.mcus.dc_ranges[first_sure..]);
        if !PLAUSIBLE_DYNAMIC_RANGE.contains(&range_used) {
            donor = donor.with_quantizers_scaled(range_used.recip());
            header = donor.header(self.scratch)?;
            tail.decode_again(&header, self.scratch)?;
        }
        let dc_values = tail.mcus.centered_dc_values(&header)?;
        // Whatever it is that they begin with, the rows of a picture lie as far apart.
        let first_mcu = if header.restart_interval() > 0 {
            to_usize(tail.mcus.start_position().mcu_index())
        } else {
            mcus_per_row
        };
        let end = first_mcu + tail.mcus.len();
        let (mcu_width, mcu_height) = header.mcu_size();
        let pixels = |mcus: usize, size: u32| u32::try_from(mcus).ok()?.checked_mul(size);
        let (width, height) = (
            pixels(mcus_per_row, mcu_width)?,
            pixels(end.div_ceil(mcus_per_row), mcu_height)?,
        );
        let file = donor.bytes_with_size(width, height)?;
        let (src, limit) = (&mut Cursor::new(&file), file.len() as u64);
        let start = ByteOffset::new(0);
        let photograph =
            Photograph::read(src, start, limit, self.grids.clone(), self.scratch).ok()??;
        let raster = tail.render_alone(&file, photograph.header(), first_mcu, dc_values)?;
        Some(RenderedTail {
            donor,
            photograph,
            raster,
            end,
        })
    }

    /// The header that fits the `picture` in the last `sure_mcus` of `tail`.
    ///
    /// A camera divides by the same numbers always, or by others for each picture. With the
    /// right ones the rows go on from each other the best, which says how these numbers are to
    /// each other. It does not say how large they are. So of the headers that fit as well as
    /// any it is one with which the picture is as plausible as any photograph, when there is
    /// one. Of these it is the nearest on the medium, and one of a picture that is as wide
    /// comes before all others, because the same camera took that the soonest.
    fn choose_donor(
        &mut self,
        tail: &DecodedTail<'_>,
        picture: &DetectedPicture,
        sure_mcus: usize,
    ) -> Option<(&'a HeaderDonor, JpegHeader)> {
        /// Headers from photographs that are tried, and MCUs that each is tried on.
        const MAX_TRIED: usize = 8;
        const MAX_SAMPLES: usize = 4096;
        /// How much worse than the best one that is as good may fit.
        const MISMATCH_TOLERANCE: f32 = 1.15;

        let mut nearest: Vec<&HeaderDonor> = (self.donors.iter())
            .filter(|donor| donor.mcu_size == picture.mcu_size)
            .collect();
        nearest.sort_by_key(|donor| {
            let has_other_width = to_usize(donor.mcus_per_row()) != picture.mcus_per_row;
            (has_other_width, donor.distance_from(tail.data.start))
        });
        let mut tried: Vec<&HeaderDonor> = Vec::with_capacity(MAX_TRIED + 1);
        for donor in nearest {
            let is_wanted = tried.len() < MAX_TRIED || donor.origin == Origin::Typical;
            if is_wanted && tried.iter().all(|other| other.bytes != donor.bytes) {
                tried.push(donor);
            }
        }
        let count = sure_mcus.clamp(EDGE_WINDOW_MCUS, MAX_SAMPLES);
        let fits = tried.into_iter().filter_map(|donor| {
            let header = donor.header(self.scratch)?;
            let mcus = tail.decode_last(count, &header.without_limits(), self.scratch)?;
            let mismatch = row_mismatch(&mcus.samples, picture.mcus_per_row);
            let range_used = header.dynamic_range_used(&mcus.dc_ranges);
            let is_plausible = PLAUSIBLE_DYNAMIC_RANGE.contains(&range_used);
            Some((mismatch, is_plausible, donor, header))
        });
        let mut fits: Vec<(f32, bool, &HeaderDonor, JpegHeader)> = fits.collect();
        let least = (fits.iter().map(|(mismatch, ..)| *mismatch)).fold(f32::MAX, f32::min);
        fits.retain(|(mismatch, ..)| *mismatch <= MISMATCH_TOLERANCE * least);
        let plausible = fits.iter().position(|(_, is_plausible, ..)| *is_plausible);
        let (_, _, donor, header) = fits.into_iter().nth(plausible.unwrap_or(0))?;
        Some((donor, header))
    }

    /// The picture of `piece`, which is `rendered` behind something else. `None` when it
    /// shows too little.
    fn graft_from(
        &mut self,
        rendered: &RenderedTail,
        piece: &mut DecodedTail<'_>,
    ) -> Option<Graft> {
        let header = rendered.photograph.header();
        let mut dc_values = piece.mcus.centered_dc_values(header)?;
        let mut first_mcu = rendered.first_mcu_of(piece)?;
        // Something has to lead up to where the levels go on from.
        if first_mcu == 0 {
            piece.mcus.drop_first(1);
            first_mcu = 1;
            dc_values = piece.mcus.centered_dc_values(header)?;
        }
        let end = u32::try_from(first_mcu + piece.mcus.len()).ok()?;
        let mcu_index = u32::try_from(first_mcu).ok()?;
        let mcus_per_row = u32::try_from(rendered.photograph.mcus_per_row()).ok()?;
        let (_, mcu_height) = header.mcu_size();
        let width = rendered.donor.picture_width(mcus_per_row);
        let height = end.div_ceil(mcus_per_row).checked_mul(mcu_height)?;
        if !is_large_enough(width, height - mcu_index / mcus_per_row * mcu_height) {
            return None;
        }
        let (data, skipped_bits) = piece.own_data()?;
        let graft = Graft {
            range: data.range(),
            donated_header: DonatedHeader {
                bytes: rendered.donor.bytes_with_size(width, height)?,
                donor: rendered.donor.start_on_medium(),
            },
            resume_point: ResumePoint {
                extent: 0,
                mcu_index,
                skipped_bits,
                dc_values,
            },
            dimensions: (width, height),
            has_own_header: false,
        };
        self.opens_as_image(&graft, data.bytes).then_some(graft)
    }

    /// Whether the file of `graft`, whose `data` this is, is an image.
    fn opens_as_image(&mut self, graft: &Graft, data: &[u8]) -> bool {
        let header = Some(&*graft.donated_header.bytes);
        let (extents, resume_points) = (&[graft.range], &[graft.resume_point]);
        compose(header, data, extents, resume_points, self.scratch)
            .is_some_and(|composed| composed.is_image(self.scratch, &mut self.cost))
    }

    /// The bytes of the medium in `range`.
    fn read_range(&mut self, range: Range<u64>) -> Option<Vec<u8>> {
        let range = ByteRange::from(range);
        let bytes = read_extents(self.src, &[range])?;
        self.cost.add_hypothesis(range.len);
        Some(bytes)
    }
}

impl RenderedTail {
    /// Which MCU of its picture the first of `piece` is, in the first rows of that.
    fn first_mcu_of(&self, piece: &DecodedTail<'_>) -> Option<usize> {
        let (mcus_per_row, count) = (self.photograph.mcus_per_row(), piece.mcus.len());
        let marked = piece.mcus.start_position().mcu_index();
        let mut possible = possible_first_mcus(self.photograph.header(), marked, mcus_per_row);
        if piece.ends_image {
            // An image ends where a row of it does.
            return possible.find(|first_mcu| (first_mcu + count).is_multiple_of(mcus_per_row));
        }
        // The piece can begin in front of what was drawn, so its first MCU is counted from the
        // end, but for whole rows.
        let scores = self.raster.column_scores(count, self.end);
        let score = |first_mcu: usize| scores[first_mcu % mcus_per_row];
        // The first of those that say the most.
        possible.min_by(|one, other| score(*other).total_cmp(&score(*one)))
    }
}

/// The MCUs of a picture that data can begin with whose first one is `marked` by what the
/// data says of it, for each column of MCUs the first that it can be.
///
/// Nothing says it but a restart marker. One comes behind every interval, and their eight
/// numbers go round.
fn possible_first_mcus(
    header: &JpegHeader,
    marked: u32,
    mcus_per_row: usize,
) -> impl Iterator<Item = usize> + use<> {
    let (first, step) = match usize::from(header.restart_interval()) {
        0 => (0, 1),
        interval => (to_usize(marked), 8 * interval),
    };
    // As many as there are columns come to each that any comes to.
    (0..mcus_per_row).map(move |round| first + round * step)
}

/// Whether a picture of so many pixel columns shows enough with that many rows of them.
fn is_large_enough(width: u32, height: u32) -> bool {
    width >= MIN_WIDTH && height >= MIN_HEIGHT.max(width / MAX_ASPECT_RATIO)
}

/// How far the lines are apart at which the rows of a picture touch, all together.
fn row_distance(samples: &[McuSample], mcus_per_row: usize) -> f32 {
    let distances = touching_mcus(samples, mcus_per_row).map(|(above, below)| {
        let distance = above.edge_rows.bottom.brightness[0] - below.edge_rows.top.brightness[0];
        (1.0 + distance * distance / EDGE_SCALE_SQUARED).ln()
    });
    distances.sum()
}

/// How far the lines are apart at which the rows of a picture touch, as a part of how far the
/// MCUs of these are.
fn row_mismatch(samples: &[McuSample], mcus_per_row: usize) -> f32 {
    let (mut edge_distance, mut level_distance) = (0.0_f32, 0.0_f32);
    for (above, below) in touching_mcus(samples, mcus_per_row) {
        let (bottom, top) = (above.edge_rows.bottom, below.edge_rows.top);
        let halves = bottom.brightness.iter().zip(top.brightness);
        edge_distance += halves.map(|(one, other)| (one - other).abs()).sum::<f32>();
        level_distance += 2.0 * (above.level[0] - below.level[0]).abs();
    }
    edge_distance / level_distance.max(1.0)
}

/// Each of `samples` with the one below it.
fn touching_mcus(
    samples: &[McuSample],
    mcus_per_row: usize,
) -> impl Iterator<Item = (&McuSample, &McuSample)> {
    (samples.iter()).zip(samples.get(mcus_per_row..).unwrap_or_default())
}

/// A medium with the start of an image in front of a header that has lost its own.
struct WithRestoredSoi<'a, R> {
    src: &'a mut R,
    /// Where it is put.
    soi_offset: u64,
}

impl<R: Read + Seek> Read for WithRestoredSoi<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let start = self.src.stream_position()?;
        let read = self.src.read(buf)?;
        for (offset, byte) in (self.soi_offset..).zip(SOI_MARKER) {
            let index = offset.checked_sub(start).map(usize::try_from);
            if let Some(Ok(index)) = index
                && let Some(place) = buf[..read].get_mut(index)
            {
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

fn segment(code: u8, payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len() + 2).unwrap_or(u16::MAX);
    [&[0xFF, code], &len.to_be_bytes()[..], payload].concat()
}

/// Multiplies the quantizers in `tables` by `factor`: by no more for the levels of blocks, and
/// as nearly as whole numbers allow for what is drawn on these.
fn scale_quantizers(mut tables: &mut [u8], factor: f64) {
    /// Numbers of a table, of which the first is that of the levels. Source: T.81 §B.2.4.1.
    const ENTRIES: usize = 64;

    while let Some((&mut kind, entries)) = tables.split_first_mut() {
        let entry_bytes = if kind >> 4 == 0 { 1 } else { 2 };
        let Some((table, others)) = entries.split_at_mut_checked(ENTRIES * entry_bytes) else {
            return;
        };
        let max = if entry_bytes == 1 {
            u8::MAX.into()
        } else {
            u16::MAX
        };
        for (index, entry) in table.chunks_exact_mut(entry_bytes).enumerate() {
            let quantizer = (entry.iter()).fold(0, |value, byte| value << 8 | u16::from(*byte));
            let exact = f64::from(quantizer) * factor;
            let whole = if index == 0 {
                exact.floor()
            } else {
                exact.round()
            };
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "between one and what fits"
            )]
            let scaled = whole.max(1.0).min(max.into()) as u16;
            entry.copy_from_slice(&scaled.to_be_bytes()[2 - entry_bytes..]);
        }
        tables = others;
    }
}

/// The header of an image of no size with the tables of the standard: three components of eight
/// bits, of which the first has its own tables and is laid out as `luma_sampling` says.
fn typical_header(luma_sampling: u8, restart_interval: u16) -> Vec<u8> {
    let frame = [
        &[8, 0, 0, 0, 1, 3][..],
        &[1, luma_sampling, 0, 2, 0x11, 1, 3, 0x11, 1],
    ];
    let quantizers = [&[0][..], &LUMA_QUANTIZERS, &[1], &CHROMA_QUANTIZERS];
    let luma_codes = [
        &[0x00][..],
        &LUMA_DC_CODE_COUNTS,
        &DC_SYMBOLS,
        &[0x10],
        &LUMA_AC_CODE_COUNTS,
        &LUMA_AC_SYMBOLS,
    ];
    let chroma_codes = [
        &[0x01][..],
        &CHROMA_DC_CODE_COUNTS,
        &DC_SYMBOLS,
        &[0x11],
        &CHROMA_AC_CODE_COUNTS,
        &CHROMA_AC_SYMBOLS,
    ];
    // All coefficients of all three.
    let scan = [3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0];
    let segments = [
        segment(jpeg::DQT, &quantizers.concat()),
        segment(jpeg::SOF0, &frame.concat()),
        segment(
            jpeg::DHT,
            &[luma_codes.concat(), chroma_codes.concat()].concat(),
        ),
        segment(jpeg::DRI, &restart_interval.to_be_bytes()),
        segment(jpeg::SOS, &scan),
    ];
    [&SOI_MARKER[..], &segments.concat()].concat()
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
