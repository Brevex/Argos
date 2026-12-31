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

const MAX_HEADER_BYTES: usize = 1 << 16;

const MAX_PIECE_MCUS: usize = 1 << 16;

const MIN_WIDTH: u32 = 640;

const MAX_WIDTH: u32 = 6400;

const MIN_HEIGHT: u32 = 64;
const MAX_ASPECT_RATIO: u32 = 27;

const PLAUSIBLE_DYNAMIC_RANGE: RangeInclusive<f64> = 0.4..=1.0;

const SOI_MARKER: [u8; 2] = [0xFF, jpeg::SOI];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderDonor {
    bytes: Box<[u8]>,
    size_offset: usize,
    width: u16,
    mcu_size: (u32, u32),
    origin: Origin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    Medium(ByteOffset),
    Reference,
    Typical,
}

impl HeaderDonor {
    pub fn read<R: Read + Seek>(
        src: &mut R,
        start: ByteOffset,
        limit: u64,
        scratch: &mut Scratch,
    ) -> Result<Option<Self>, MediumError> {
        const APP14: u8 = 0xEE;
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
        let mut bytes = SOI_MARKER.to_vec();
        let mut size = None;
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

    #[must_use]
    pub fn from_reference(photograph: &[u8]) -> Option<Self> {
        let src = &mut Cursor::new(photograph);
        let end = photograph.len() as u64;
        let donor = Self::read(src, ByteOffset::new(0), end, &mut Scratch::new()).ok()??;
        Some(Self {
            origin: Origin::Reference,
            ..donor
        })
    }

    #[must_use]
    pub fn typical() -> Vec<Self> {
        const LAYOUTS: [(u8, u8, u16); 5] = [(2, 1, 0), (1, 2, 0), (2, 2, 0), (1, 1, 0), (2, 1, 4)];

        LAYOUTS
            .into_iter()
            .filter_map(|(across, down, interval)| {
                let header = typical_header(across << 4 | down, interval);
                Some(Self {
                    origin: Origin::Typical,
                    ..Self::from_reference(&header)?.with_quantizers_scaled(0.5)
                })
            })
            .collect()
    }

    pub(crate) fn start_on_medium(&self) -> Option<ByteOffset> {
        match self.origin {
            Origin::Medium(start) => Some(start),
            Origin::Reference | Origin::Typical => None,
        }
    }

    #[must_use]
    pub fn header(&self, scratch: &mut Scratch) -> Option<JpegHeader> {
        let bytes = self.bytes_with_size(u32::from(self.width), 1)?;
        let src = &mut Cursor::new(&bytes);
        let end = bytes.len() as u64;
        let (header, _) = JpegHeader::read(src, ByteOffset::new(0), end, scratch).ok()??;
        Some(header)
    }

    fn bytes_with_size(&self, width: u32, height: u32) -> Option<Box<[u8]>> {
        let mut bytes = self.bytes.clone();
        let size = [u16::try_from(height).ok()?, u16::try_from(width).ok()?];
        let field = bytes.get_mut(self.size_offset..self.size_offset + 4)?;
        field.copy_from_slice(size.map(u16::to_be_bytes).as_flattened());
        Some(bytes)
    }

    fn with_sampling_of(&self, other: &Self) -> Self {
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

    fn mcus_per_row(&self) -> u32 {
        u32::from(self.width).div_ceil(self.mcu_size.0)
    }

    fn picture_width(&self, mcus_per_row: u32) -> u32 {
        if self.mcus_per_row() == mcus_per_row {
            u32::from(self.width)
        } else {
            mcus_per_row * self.mcu_size.0
        }
    }

    fn distance_from(&self, offset: u64) -> u64 {
        match self.origin {
            Origin::Medium(start) => start.get().abs_diff(offset),
            Origin::Reference => 0,
            Origin::Typical => u64::MAX,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Graft {
    pub range: ByteRange,
    pub donated_header: DonatedHeader,
    pub resume_point: ResumePoint,
    pub dimensions: (u32, u32),
    pub has_own_header: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct OrphanData<'a> {
    pub run: OrphanRun,
    pub grids: &'a ClusterGrids,
}

pub fn find_pieces<R: Read + Seek>(
    src: &mut R,
    orphan: OrphanData<'_>,
    donors: &[HeaderDonor],
    scratch: &mut Scratch,
    must_stop: &dyn Fn() -> bool,
) -> (Vec<Graft>, Cost) {
    let min_mcus = donors
        .iter()
        .map(|donor| {
            let (mcu_width, mcu_height) = donor.mcu_size;
            MIN_WIDTH.div_ceil(mcu_width) * MIN_HEIGHT.div_ceil(mcu_height)
        })
        .min();
    if min_mcus.is_none_or(|min| orphan.run.mcus < min) {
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

struct DonorSearch<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    donors: &'a [HeaderDonor],
    grids: &'a ClusterGrids,
    cost: Cost,
}

struct HeaderInFront {
    start: u64,
    data_start: u64,
    bytes: Box<[u8]>,
    width: u32,
    is_complete: bool,
}

struct DetectedPicture {
    mcu_size: (u32, u32),
    mcus_per_row: usize,
    mcus: Range<usize>,
}

struct RenderedTail {
    donor: HeaderDonor,
    photograph: Photograph,
    raster: Raster,
    end: usize,
}

impl<'a, R: Read + Seek> DonorSearch<'a, R> {
    fn pieces_in(&mut self, run: OrphanRun, must_stop: &dyn Fn() -> bool) -> Vec<Graft> {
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
        if let Some(header) = own_header.filter(|header| header.is_complete) {
            pieces.pop_if(|first| header.width.abs_diff(first.dimensions.0) < MAX_MCU_WIDTH);
        }
        pieces
    }

    fn header_in_front_of(&mut self, data: u64) -> Option<HeaderInFront> {
        const MAX_SYNC_BYTES: u64 = 4 * 1024;
        const MAX_TABLES_DISTANCE: u64 = 2 * MAX_SYNC_BYTES;
        const MAX_HEADER_DISTANCE: u64 = 64 * 1024 + MAX_TABLES_DISTANCE;
        const DATA_BYTES: u64 = 64;

        let near_start = data.saturating_sub(MAX_TABLES_DISTANCE);
        let near = self.read_range(near_start..data + DATA_BYTES)?;
        let (segments, width) = near
            .windows(2)
            .enumerate()
            .filter_map(|(at, pair)| {
                if pair[0] != 0xFF || !jpeg::has_segment(pair[1]) {
                    return None;
                }
                let (len, width) = jpeg::measure_header(&near[at..], self.scratch)?;
                Some((at..at + len, width))
            })
            .min_by_key(|(segments, _)| Reverse(segments.end))?;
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

    fn cut_out_piece(
        &mut self,
        mut tail: DecodedTail<'_>,
        picture: &DetectedPicture,
    ) -> Option<LastPiece<Graft>> {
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
        let max_mcus_per_row = picture.mcus_per_row + 1;
        let own_mcus_per_row = detect_mcus_per_row(&piece.mcus.samples, max_mcus_per_row);
        let piece = if own_mcus_per_row == Some(picture.mcus_per_row) {
            self.graft_from(&rendered, &mut piece)
        } else {
            None
        };
        Some(LastPiece { start, piece })
    }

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
        let (_, mcus_per_row, mcus) = layouts
            .iter()
            .filter_map(|(mcu_size, samples)| {
                let max_mcus_per_row = to_usize(MAX_WIDTH / mcu_size.0);
                let mcus_per_row = detect_mcus_per_row(samples, max_mcus_per_row)?;
                let (mcus, evidence) = find_picture(samples, mcus_per_row);
                Some((evidence, mcus_per_row, mcus))
            })
            .max_by(|(one, ..), (other, ..)| one.total_cmp(other))?;
        let (mcu_size, _) = layouts
            .iter()
            .map(|(mcu_size, samples)| {
                let distance = row_distance(&samples[mcus.clone()], mcus_per_row);
                (*mcu_size, distance)
            })
            .min_by(|(_, one), (_, other)| one.total_cmp(other))?;
        Some(DetectedPicture {
            mcu_size,
            mcus_per_row,
            mcus,
        })
    }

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
        let src = &mut Cursor::new(&file);
        let limit = file.len() as u64;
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

    fn choose_donor(
        &mut self,
        tail: &DecodedTail<'_>,
        picture: &DetectedPicture,
        sure_mcus: usize,
    ) -> Option<(&'a HeaderDonor, JpegHeader)> {
        const MAX_TRIED: usize = 8;
        const MAX_SAMPLES: usize = 4096;
        const MISMATCH_TOLERANCE: f32 = 1.15;

        let mut nearest: Vec<&HeaderDonor> = self
            .donors
            .iter()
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
        let mut fits: Vec<(f32, bool, &HeaderDonor, JpegHeader)> = tried
            .into_iter()
            .filter_map(|donor| {
                let header = donor.header(self.scratch)?;
                let mcus = tail.decode_last(count, &header.without_limits(), self.scratch)?;
                let mismatch = row_mismatch(&mcus.samples, picture.mcus_per_row);
                let range_used = header.dynamic_range_used(&mcus.dc_ranges);
                let is_plausible = PLAUSIBLE_DYNAMIC_RANGE.contains(&range_used);
                Some((mismatch, is_plausible, donor, header))
            })
            .collect();
        let least = fits
            .iter()
            .map(|(mismatch, ..)| *mismatch)
            .fold(f32::MAX, f32::min);
        fits.retain(|(mismatch, ..)| *mismatch <= MISMATCH_TOLERANCE * least);
        let plausible = fits.iter().position(|(_, is_plausible, ..)| *is_plausible);
        let (_, _, donor, header) = fits.into_iter().nth(plausible.unwrap_or(0))?;
        Some((donor, header))
    }

    fn graft_from(
        &mut self,
        rendered: &RenderedTail,
        piece: &mut DecodedTail<'_>,
    ) -> Option<Graft> {
        let header = rendered.photograph.header();
        let mut dc_values = piece.mcus.centered_dc_values(header)?;
        let mut first_mcu = rendered.first_mcu_of(piece)?;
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

    fn opens_as_image(&mut self, graft: &Graft, data: &[u8]) -> bool {
        let header = Some(&*graft.donated_header.bytes);
        compose(
            header,
            data,
            &[graft.range],
            &[graft.resume_point],
            self.scratch,
        )
        .is_some_and(|composed| composed.is_image(self.scratch, &mut self.cost))
    }

    fn read_range(&mut self, range: Range<u64>) -> Option<Vec<u8>> {
        let range = ByteRange::from(range);
        let bytes = read_extents(self.src, &[range])?;
        self.cost.add_hypothesis(range.len);
        Some(bytes)
    }
}

impl RenderedTail {
    fn first_mcu_of(&self, piece: &DecodedTail<'_>) -> Option<usize> {
        let mcus_per_row = self.photograph.mcus_per_row();
        let count = piece.mcus.len();
        let marked = piece.mcus.start_position().mcu_index();
        let mut possible = possible_first_mcus(self.photograph.header(), marked, mcus_per_row);
        if piece.ends_image {
            return possible.find(|first_mcu| (first_mcu + count).is_multiple_of(mcus_per_row));
        }
        let scores = self.raster.column_scores(count, self.end);
        let score = |first_mcu: usize| scores[first_mcu % mcus_per_row];
        possible.min_by(|one, other| score(*other).total_cmp(&score(*one)))
    }
}

fn possible_first_mcus(
    header: &JpegHeader,
    marked: u32,
    mcus_per_row: usize,
) -> impl Iterator<Item = usize> + use<> {
    let (first, step) = match usize::from(header.restart_interval()) {
        0 => (0, 1),
        interval => (to_usize(marked), 8 * interval),
    };
    (0..mcus_per_row).map(move |round| first + round * step)
}

fn is_large_enough(width: u32, height: u32) -> bool {
    width >= MIN_WIDTH && height >= MIN_HEIGHT.max(width / MAX_ASPECT_RATIO)
}

fn row_distance(samples: &[McuSample], mcus_per_row: usize) -> f32 {
    touching_mcus(samples, mcus_per_row)
        .map(|(above, below)| {
            let distance = above.edge_rows.bottom.brightness[0] - below.edge_rows.top.brightness[0];
            (1.0 + distance * distance / EDGE_SCALE_SQUARED).ln()
        })
        .sum()
}

fn row_mismatch(samples: &[McuSample], mcus_per_row: usize) -> f32 {
    let (mut edge_distance, mut level_distance) = (0.0_f32, 0.0_f32);
    for (above, below) in touching_mcus(samples, mcus_per_row) {
        let (bottom, top) = (above.edge_rows.bottom, below.edge_rows.top);
        edge_distance += bottom
            .brightness
            .iter()
            .zip(top.brightness)
            .map(|(one, other)| (one - other).abs())
            .sum::<f32>();
        level_distance += 2.0 * (above.level[0] - below.level[0]).abs();
    }
    edge_distance / level_distance.max(1.0)
}

fn touching_mcus(
    samples: &[McuSample],
    mcus_per_row: usize,
) -> impl Iterator<Item = (&McuSample, &McuSample)> {
    samples
        .iter()
        .zip(samples.get(mcus_per_row..).unwrap_or_default())
}

struct WithRestoredSoi<'a, R> {
    src: &'a mut R,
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

fn scale_quantizers(mut tables: &mut [u8], factor: f64) {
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
            let quantizer = entry
                .iter()
                .fold(0, |value, byte| value << 8 | u16::from(*byte));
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
