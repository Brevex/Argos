use std::collections::BTreeMap;
use std::io::{Read, Seek};
use std::ops::{Add, Range, Sub};
use std::{array, iter, slice};

use super::compose::{
    Composed, DecodableRange, DecodedMcus, DecodedTail, EDGE_WINDOW_MCUS, LastPiece, MediumBytes,
    PieceBoundary, compose, continuation_evidence, find_picture, start_of_picture_with,
};
use super::entropy::{DcValues, JpegHeader, Level};
use super::evidence::{
    McuSample, PredictionMap, Predictor, Thumbnail, ThumbnailMatch, ThumbnailOverlay, WINDOW_MCUS,
    window_levels,
};
use super::join::{MAX_DISCONTINUITY, Photograph};
use super::raster::Raster;
use super::runs::{ImageEnd, ImageEnds, OrphanRun};
use super::{
    Cost, SECTOR_BYTES, Scratch, floor_to_usize, is_blank, raster, read_extents, to_f32, to_usize,
};
use crate::finding::{ByteOffset, ByteRange, ResumePoint, Spans, total_len};

const MIN_END_EVIDENCE: f32 = 42.0;
const EVIDENCE_PER_SQUARED_EXCESS: f32 = 400.0;

const MAX_EXCESS: f32 = 0.55;
const MAX_EXCESS_REDUCTION: f32 = 0.25;
const MIN_EXCESS: f32 = -0.5;

const UNKNOWN_RATE_ALLOWANCE: f32 = 0.4;

const MAX_ROW_SHIFT: usize = 7;
const ROW_SHIFTS: usize = 2 * MAX_ROW_SHIFT + 1;

const PICTURE_EVIDENCE_DIVISOR: f32 = 10.0;

const UNPLACED_PENALTY: f32 = 11.0;

const NO_EVIDENCE: f32 = -1.0e9;

const MIN_ROWS: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rebuilt {
    pub first_piece_len: u64,
    pub gap_len: u64,
    pub parts: Box<[Part]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    pub range: ByteRange,
    pub resume_point: ResumePoint,
    pub mcus: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Leftovers<'a> {
    pub image_ends: &'a ImageEnds<'a>,
    pub orphans: &'a [OrphanRun],
    pub taken: &'a Spans,
}

pub fn find_remaining_parts<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    first_piece: &[ByteRange],
    leftovers: Leftovers<'_>,
    scratch: &mut Scratch,
) -> (Option<Rebuilt>, Cost) {
    let mut search = LayoutSearch {
        src,
        scratch,
        photograph,
        leftovers,
        cost: Cost::default(),
    };
    let rebuilt = search.find_parts(first_piece);
    (rebuilt, search.cost)
}

struct LayoutSearch<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    photograph: &'a Photograph,
    leftovers: Leftovers<'a>,
    cost: Cost,
}

impl<R: Read + Seek> LayoutSearch<'_, R> {
    fn find_parts(&mut self, first_piece: &[ByteRange]) -> Option<Rebuilt> {
        let mut known = self.read_known(first_piece)?;
        self.extend_across_small_gaps(&mut known);
        if known.gap().mcu_index < self.photograph.mcu_count()
            && let Some(thumbnail) = self.photograph.thumbnail()
        {
            let (parts, counted) = self.find_parts_by_thumbnail(thumbnail, &known);
            self.add_consistent_parts(&mut known, parts, counted);
            self.extend_across_small_gaps(&mut known);
        }
        known.rebuilt()
    }

    fn read_known(&mut self, first_piece: &[ByteRange]) -> Option<KnownParts> {
        let data_start = self.photograph.data_start_in_file();
        let mcus_per_row = self.photograph.mcus_per_row();
        let start = first_piece.first()?.start;
        let mut extents = first_piece.to_vec();
        let mut bytes = self.read(&extents)?;
        self.cost.add_path_decode(bytes.len() as u64);
        let data = MediumBytes {
            start: start.get(),
            bytes: &bytes,
        };
        let header = self.photograph.header();
        let mut mcus = DecodedMcus::decode(data, header, data_start, self.scratch)?;
        if mcus.len() < MIN_ROWS * mcus_per_row {
            bytes.truncate(usize::try_from(data_start.byte_offset()).ok()?);
            extents = vec![ByteRange::new(start, data_start.byte_offset())];
            mcus = DecodedMcus::empty(data_start);
        }
        let data_end = extents.last()?.end_saturating().get();
        let undecoded = bytes.len() as u64 - mcus.end_position().byte_offset();
        Some(KnownParts {
            first_gap: GapStart {
                mcu_index: mcus.len(),
                offset: data_end.checked_sub(undecoded)?,
                data_end,
                bytes_per_mcu: mcus.bytes_per_mcu_at_end(mcus_per_row),
            },
            extents,
            bytes,
            mcus,
            parts: Vec::new(),
            first_piece_len: 0,
        })
    }

    fn read(&mut self, extents: &[ByteRange]) -> Option<Vec<u8>> {
        if total_len(extents) > raster::MAX_DECODE_BYTES as u64 {
            return None;
        }
        read_extents(self.src, extents)
    }

    fn extend_across_small_gaps(&mut self, known: &mut KnownParts) {
        let before = known.parts.len();
        while let Some(next) = self.next_touching_part(known) {
            known.parts.push(next);
        }
        while known.parts.len() > before {
            let discontinuous = match self.compose_with(known, &[]) {
                Some(composed) => {
                    known.first_piece_len = composed.first_part_len;
                    self.first_discontinuous_part(&composed)
                }
                None => Some(before),
            };
            let Some(discontinuous) = discontinuous else {
                break;
            };
            known.parts.truncate(discontinuous.max(before));
        }
    }

    fn next_touching_part(&mut self, known: &KnownParts) -> Option<PlacedPart> {
        let gap = known.gap();
        if gap.mcu_index >= self.photograph.mcu_count() {
            return None;
        }
        let max_row_bytes =
            to_f32(self.photograph.mcus_per_row()) * gap.bytes_per_mcu? * MAX_EXCESS.exp();
        let reach = gap
            .offset
            .saturating_add(floor_to_usize(max_row_bytes) as u64);
        let until = self.max_photograph_end(&gap);
        for orphan in self.orphans_between(gap.data_end..reach) {
            for piece in self.pieces_in_run(known, orphan, until) {
                let offset = known.offset_behind(self.photograph, &piece);
                let part = offset.and_then(|offset| piece.place(self.photograph.header(), offset));
                if part.is_some() {
                    return part;
                }
            }
        }
        None
    }

    fn find_parts_by_thumbnail(
        &mut self,
        thumbnail: &Thumbnail,
        known: &KnownParts,
    ) -> (Vec<PlacedPart>, usize) {
        let header = self.photograph.header();
        let samples = &known.mcus.samples;
        let overlay = ThumbnailOverlay::best_match(thumbnail, header, samples, samples.len());
        let overlays = overlay.map_or_else(
            || ThumbnailOverlay::layouts(thumbnail, header).collect(),
            |overlay| vec![overlay],
        );
        let mut predictors: Vec<Predictor<'_>> = overlays
            .iter()
            .map(|overlay| Predictor::new(header, Some(overlay), samples, samples.len()))
            .collect();

        let mut end = None;
        if let Some((part, predictor)) = self.find_end(known, &predictors) {
            (end, predictors) = (Some(part), vec![predictor]);
        } else if predictors.len() > 1 && !samples.is_empty() {
            return (Vec::new(), 0);
        }
        let pieces = self.find_pieces(known, end.as_ref());
        let mut chains = PieceChain::join_touching(self.photograph, pieces);
        chains.retain(|chain| !chain.ends_image() || end.is_none() && chain.pieces.len() > 1);
        let mut parts = end.map_or_else(Vec::new, |end| self.parts_up_to(end, known, &mut chains));
        let counted = parts.len();
        let middle = MiddleSearch::new(self.photograph, known, &parts);
        let between = middle.place_chains(&predictors, chains);
        parts.splice(..0, between);
        (parts, counted)
    }

    fn parts_up_to(
        &mut self,
        end: PlacedPart,
        known: &KnownParts,
        chains: &mut Vec<PieceChain>,
    ) -> Vec<PlacedPart> {
        let mut parts = Vec::new();
        let first_free = known.gap().mcu_index + 1;
        if let Some(chain) = chains.last()
            && let Some(offset) = chain.offset_before(self.photograph, &end, first_free)
            && let Some(chain) = chains.pop()
        {
            parts = chain.place(self.photograph.header(), offset);
        }
        parts.push(end);
        while parts.len() > 1 {
            let discontinuous = match self.compose_with(known, &parts) {
                Some(composed) => self.first_discontinuous_part(&composed),
                None => Some(0),
            };
            let Some(discontinuous) = discontinuous else {
                break;
            };
            parts.drain(..discontinuous.saturating_sub(known.parts.len()).max(1));
        }
        parts
    }

    fn add_consistent_parts(
        &mut self,
        known: &mut KnownParts,
        mut parts: Vec<PlacedPart>,
        counted: usize,
    ) {
        while !parts.is_empty() {
            let uncounted = parts.len().saturating_sub(counted);
            let Some(composed) = self.compose_with(known, &parts) else {
                parts.drain(
                    ..if uncounted > 0 {
                        uncounted
                    } else {
                        parts.len()
                    },
                );
                continue;
            };
            let discontinuous = self
                .first_discontinuous_part(&composed)
                .and_then(|part| part.checked_sub(known.parts.len()))
                .filter(|_| uncounted > 0);
            let Some(discontinuous) = discontinuous else {
                known.first_piece_len = composed.first_part_len;
                break;
            };
            let mcus = |part: usize| parts[part].data.mcus.len();
            let removed = discontinuous
                .checked_sub(1)
                .filter(|before| discontinuous >= uncounted || mcus(*before) < mcus(discontinuous))
                .unwrap_or(discontinuous);
            parts.remove(removed);
        }
        known.parts.append(&mut parts);
    }

    fn first_discontinuous_part(&self, composed: &Composed) -> Option<usize> {
        let missing = &composed.missing_mcus;
        let is_small = |gap: &Range<usize>| gap.len() < self.photograph.mcus_per_row();
        if !missing.iter().any(is_small) {
            return None;
        }
        let raster = Raster::decode(&composed.bytes, self.photograph.header())
            .map(|raster| raster.without_mcus(missing));
        let is_discontinuous = |part: Range<usize>| {
            let raster = raster.as_ref();
            raster.is_none_or(|raster| raster.discontinuity(part) > MAX_DISCONTINUITY)
        };
        let part_ends = missing
            .iter()
            .skip(1)
            .map(|gap| gap.start)
            .chain([self.photograph.mcu_count()]);
        missing
            .iter()
            .zip(part_ends)
            .position(|(gap, end)| is_small(gap) && is_discontinuous(gap.end..end))
    }

    fn compose_with(&mut self, known: &KnownParts, parts: &[PlacedPart]) -> Option<Composed> {
        let mut extents = known.extents.clone();
        let mut bytes = known.bytes.clone();
        let mut resume_points = Vec::new();
        for part in known.parts.iter().chain(parts) {
            resume_points.push(part.resume_point(extents.len())?);
            extents.push(part.data.range);
            bytes.extend(&part.data.bytes);
        }
        let composed = compose(None, &bytes, &extents, &resume_points, self.scratch)?;
        let is_image = composed.is_image(self.scratch, &mut self.cost);
        is_image.then_some(composed)
    }
}

impl<'a, R: Read + Seek> LayoutSearch<'a, R> {
    fn find_end<'t>(
        &mut self,
        known: &KnownParts,
        predictors: &[Predictor<'t>],
    ) -> Option<(PlacedPart, Predictor<'t>)> {
        let image_ends = self.likely_image_ends(&known.gap());
        image_ends.iter().find_map(|image_end| {
            let (end, predictor) = self.match_image_end(known, predictors, image_end)?;
            let composed = self.compose_with(known, slice::from_ref(&end))?;
            let is_consistent = self.first_discontinuous_part(&composed).is_none();
            is_consistent.then_some((end, predictor))
        })
    }

    fn likely_image_ends(&self, gap: &GapStart) -> Vec<ImageEnd<'a>> {
        const MAX_ENDS: usize = 8;
        const MAX_DEVIATION: f32 = 1.0;
        const PLACES: u32 = 16;

        let missing = self.photograph.mcu_count() - gap.mcu_index;
        let max_mcus = u32::try_from(missing.saturating_sub(1)).unwrap_or(u32::MAX);
        let deviation_of = |image_end: &ImageEnd<'_>| {
            let place = |share: u32| image_end.last_mcus(max_mcus / PLACES * share);
            (1..=PLACES)
                .filter_map(|share| {
                    let (start, mcus) = place(share);
                    let (next, fewer) = place(share - 1);
                    let between = mcus.checked_sub(fewer).filter(|mcus| *mcus > 0)?;
                    let bytes = usize::try_from(next.checked_sub(start)?).ok()?;
                    let rate = to_f32(bytes) / to_f32(to_usize(between));
                    let missing = missing.checked_sub(to_usize(mcus))?;
                    let is_behind = start >= gap.offset;
                    is_behind.then(|| gap.log_excess(start, missing, rate).abs())
                })
                .fold(f32::MAX, f32::min)
        };
        let range = gap.offset..self.max_photograph_end(gap);
        let mut likely: Vec<(f32, ImageEnd<'a>)> = self
            .leftovers
            .image_ends
            .within(range)
            .map(|image_end| (deviation_of(image_end), *image_end))
            .filter(|(deviation, _)| *deviation <= MAX_DEVIATION)
            .collect();
        likely.sort_by(|(one, _), (other, _)| one.total_cmp(other));
        likely.truncate(MAX_ENDS);
        likely.into_iter().map(|(_, image_end)| image_end).collect()
    }

    fn max_photograph_end(&self, gap: &GapStart) -> u64 {
        const MAX_RATE_INCREASE: f32 = 8.0;
        const MIN_RATE: f32 = 16.0;

        let missing = to_f32(self.photograph.mcu_count() - gap.mcu_index);
        let reach = missing * gap.expected_rate(0.0).max(MIN_RATE) * MAX_RATE_INCREASE;
        gap.offset.saturating_add(floor_to_usize(reach) as u64)
    }

    fn max_end_mcus(&self, gap: &GapStart) -> usize {
        self.photograph.mcu_count() - gap.mcu_index - 1
    }

    fn match_image_end<'t>(
        &mut self,
        known: &KnownParts,
        predictors: &[Predictor<'t>],
        image_end: &ImageEnd<'_>,
    ) -> Option<(PlacedPart, Predictor<'t>)> {
        let gap = known.gap();
        let header = self.photograph.header();
        let (start, bytes) = self.read_before_image_end(&gap, image_end)?;
        let bytes = bytes.as_slice();
        let data = MediumBytes { start, bytes };
        let sectors = bytes.as_chunks().0;
        let last_blank = sectors.iter().rposition(is_blank::<SECTOR_BYTES>);
        let written = last_blank.map_or(0, |sector| (sector + 1) * SECTOR_BYTES);
        let mut tail = self.decode_tail(&gap, data, written)?;
        let (shown, predictor) = predictors
            .iter()
            .filter_map(|predictor| {
                let shown = self.match_as_last(predictor, &tail.mcus.samples)?;
                Some((shown, predictor))
            })
            .max_by(|(one, _), (other, _)| one.evidence.total_cmp(&other.evidence))?;
        if shown.evidence < MIN_END_EVIDENCE {
            return None;
        }
        let dc_values = fit_dc_values(header, &mut tail.mcus, shown.level_shift)?;
        let own_start = self.find_own_start(known, &tail, dc_values, &shown)?;
        let mut tail = self.decode_tail(&gap, data, own_start)?;
        let shift = self
            .match_as_last(predictor, &tail.mcus.samples)?
            .level_shift;
        let dc_values = fit_dc_values(header, &mut tail.mcus, shift)?;
        let end = self.accept_end(&gap, tail, dc_values, shown.evidence)?;
        Some((end, *predictor))
    }

    fn read_before_image_end(
        &mut self,
        gap: &GapStart,
        image_end: &ImageEnd<'_>,
    ) -> Option<(u64, Vec<u8>)> {
        const SECTOR: u64 = SECTOR_BYTES as u64;

        let max_mcus = u32::try_from(self.max_end_mcus(gap)).ok()?;
        let (first, _) = image_end.last_mcus(max_mcus);
        let start = (first - first % SECTOR).max(gap.data_end.next_multiple_of(SECTOR));
        let length = image_end.end().checked_sub(start).filter(|len| *len > 0)?;
        let range = ByteRange::new(ByteOffset::new(start), length);
        if self.leftovers.taken.overlaps(range) {
            return None;
        }
        let bytes = self.read(&[range])?;
        self.cost.add_hypothesis(length);
        Some((start, bytes))
    }

    fn decode_tail<'b>(
        &mut self,
        gap: &GapStart,
        data: MediumBytes<'b>,
        from: usize,
    ) -> Option<DecodedTail<'b>> {
        let header = self.photograph.header();
        let mut tail = DecodedTail::decode(header, data, from, true, self.scratch)?;
        let too_many = tail.mcus.len().saturating_sub(self.max_end_mcus(gap));
        tail.mcus.drop_first(too_many);
        Some(tail)
    }

    fn match_as_last(
        &self,
        predictor: &Predictor<'_>,
        samples: &[McuSample],
    ) -> Option<ThumbnailMatch> {
        let first = self.photograph.mcu_count().checked_sub(samples.len())?;
        predictor.match_from_end(samples, first)
    }

    fn find_own_start(
        &self,
        known: &KnownParts,
        tail: &DecodedTail<'_>,
        dc_values: DcValues,
        shown: &ThumbnailMatch,
    ) -> Option<usize> {
        const WINDOW_ALLOWANCE: f32 = 0.4;

        let photograph = self.photograph;
        let mcu_count = self.photograph.mcu_count();
        let first_mcu = mcu_count.checked_sub(tail.mcus.len())?;
        let header_bytes = known.header_bytes(photograph)?;
        let raster = tail.render_alone(header_bytes, photograph.header(), first_mcu, dc_values)?;
        let boundaries = PieceBoundary::find_all(photograph, tail, &raster, mcu_count)?;
        let (best, _) = boundaries
            .iter()
            .map(|boundary| {
                shown.evidence_of_last(boundary.mcus_behind)
                    + WINDOW_ALLOWANCE * to_f32(boundary.mcus_behind / WINDOW_MCUS)
                    + boundary.discontinuity / PICTURE_EVIDENCE_DIVISOR
            })
            .enumerate()
            .max_by(|(_, one), (_, other)| one.total_cmp(other))?;
        if best > 0 && PieceBoundary::is_seamless(&boundaries, best) {
            return None;
        }
        PieceBoundary::piece_start(&boundaries[best..])
    }

    fn accept_end(
        &self,
        gap: &GapStart,
        tail: DecodedTail<'_>,
        dc_values: DcValues,
        evidence: f32,
    ) -> Option<PlacedPart> {
        let mcu_count = self.photograph.mcu_count();
        let mcus_per_row = self.photograph.mcus_per_row();
        let first_mcu = mcu_count.checked_sub(tail.mcus.len())?;
        let missing = first_mcu.checked_sub(gap.mcu_index)?;
        if missing == 0 || tail.mcus.len() < mcus_per_row {
            return None;
        }
        let data = PieceData::of(tail, mcus_per_row)?;
        let excess = gap.log_excess(data.start(), missing, data.bytes_per_mcu_at_start);
        let max_excess = MAX_EXCESS - MAX_EXCESS_REDUCTION * to_f32(missing) / to_f32(mcu_count);
        let required = MIN_END_EVIDENCE + EVIDENCE_PER_SQUARED_EXCESS * excess * excess;
        let is_accepted = evidence >= required && (gap.min_excess()..=max_excess).contains(&excess);
        is_accepted.then_some(PlacedPart {
            data,
            first_mcu,
            dc_values,
        })
    }
}

impl<'a, R: Read + Seek> LayoutSearch<'a, R> {
    fn find_pieces(&mut self, known: &KnownParts, end: Option<&PlacedPart>) -> Vec<UnplacedPiece> {
        let gap = known.gap();
        let until = end.map_or_else(|| self.max_photograph_end(&gap), |end| end.data.start());
        let orphans = self.orphans_between(gap.data_end..until);
        orphans
            .flat_map(|orphan| self.pieces_in_run(known, orphan, until))
            .collect()
    }

    fn orphans_between(
        &self,
        range: Range<u64>,
    ) -> impl Iterator<Item = &'a OrphanRun> + use<'a, R> {
        let orphans = self.leftovers.orphans;
        let first =
            orphans.partition_point(|orphan| orphan.range.end_saturating().get() <= range.start);
        orphans[first..]
            .iter()
            .take_while(move |orphan| orphan.range.start.get() < range.end)
    }

    fn pieces_in_run(
        &mut self,
        known: &KnownParts,
        orphan: &OrphanRun,
        until: u64,
    ) -> Vec<UnplacedPiece> {
        if to_usize(orphan.mcus) < MIN_ROWS * self.photograph.mcus_per_row() {
            return Vec::new();
        }
        let Range { start, end } = orphan.range.into();
        let decodable = DecodableRange {
            range: start.max(known.gap().data_end)..end.min(until),
            ends_image: orphan.ends_image && end <= until,
            grids: self.photograph.grids(),
        };
        let last_piece = |search: &mut Self, data: MediumBytes<'_>, ends_image| {
            search.last_piece_in(known, data, ends_image)
        };
        let mut pieces = decodable.pieces_backwards(self, Self::read_range, last_piece);
        pieces.reverse();
        pieces
    }

    fn read_range(&mut self, range: Range<u64>) -> Option<Vec<u8>> {
        let range = ByteRange::from(range);
        self.cost.add_hypothesis(range.len);
        self.read(&[range])
    }

    fn last_piece_in(
        &mut self,
        known: &KnownParts,
        data: MediumBytes<'_>,
        ends_image: bool,
    ) -> Option<LastPiece<UnplacedPiece>> {
        let header = self.photograph.header();
        let mcus_per_row = self.photograph.mcus_per_row();
        let tail = DecodedTail::decode(header, data, 0, ends_image, self.scratch)?;
        let too_many = tail
            .mcus
            .len()
            .saturating_sub(self.max_end_mcus(&known.gap()));
        let (shown, _) = find_picture(&tail.mcus.samples[too_many..], mcus_per_row);
        if shown.is_empty() {
            return None;
        }
        let nothing_from = |mcu: usize| LastPiece {
            start: tail.mcu_on_medium(too_many + mcu),
            piece: None,
        };
        if too_many + shown.end < tail.mcus.len() {
            return Some(nothing_from(shown.end));
        }
        if shown.len() < MIN_ROWS * mcus_per_row {
            return Some(nothing_from(shown.start));
        }
        let first = shown.start.saturating_sub(2 * EDGE_WINDOW_MCUS);
        let piece = self.cut_out_piece(known, &tail, too_many + first);
        Some(piece.unwrap_or(nothing_from(first)))
    }

    fn cut_out_piece(
        &mut self,
        known: &KnownParts,
        tail: &DecodedTail<'_>,
        first: usize,
    ) -> Option<LastPiece<UnplacedPiece>> {
        let photograph = self.photograph;
        let header = self.photograph.header();
        let mcus_per_row = photograph.mcus_per_row();
        let mut fitting = tail.clone();
        fitting.mcus.drop_first(first);
        let shown = fitting.mcus.len();
        let dc_values = fitting.mcus.centered_dc_values(header)?;
        let first_mcu = if header.restart_interval() > 0 {
            to_usize(fitting.mcus.start_position().mcu_index())
        } else {
            mcus_per_row.min(photograph.mcu_count() - fitting.mcus.len())
        };
        let header_bytes = known.header_bytes(photograph)?;
        let raster = fitting.render_alone(header_bytes, header, first_mcu, dc_values)?;
        let end = first_mcu + fitting.mcus.len();
        let mut boundaries = PieceBoundary::find_all(photograph, &fitting, &raster, end)?;
        let last_without_evidence = boundaries
            .iter()
            .rposition(|boundary| boundary.lacks_row_evidence(photograph, &fitting.mcus));
        boundaries.drain(..last_without_evidence.unwrap_or(0));
        let (start, mut piece) =
            PieceBoundary::decode_piece(&boundaries, header, &fitting, self.scratch)?;
        if fitting.mcus.len() < shown
            && let Some(start) = start_of_picture_with(photograph, tail, piece.mcus.len())
        {
            return Some(LastPiece { start, piece: None });
        }
        piece.mcus.centered_dc_values(header)?;
        if piece.mcus.len() < MIN_ROWS * mcus_per_row {
            return Some(LastPiece { start, piece: None });
        }
        let piece = UnplacedPiece {
            ends_image: tail.ends_image,
            window_levels: window_levels(&piece.mcus.samples),
            column_scores: raster.column_scores(piece.mcus.len(), end),
            data: PieceData::of(piece, mcus_per_row)?,
        };
        Some(LastPiece {
            start,
            piece: Some(piece),
        })
    }
}

struct KnownParts {
    extents: Vec<ByteRange>,
    bytes: Vec<u8>,
    mcus: DecodedMcus,
    first_gap: GapStart,
    parts: Vec<PlacedPart>,
    first_piece_len: u64,
}

impl KnownParts {
    fn gap(&self) -> GapStart {
        self.parts
            .last()
            .map_or(self.first_gap, PlacedPart::gap_behind)
    }

    fn header_bytes(&self, photograph: &Photograph) -> Option<&[u8]> {
        let header_len = photograph.data_start_in_file().byte_offset();
        self.bytes.get(..usize::try_from(header_len).ok()?)
    }

    fn offset_behind(
        &self,
        photograph: &Photograph,
        piece: &UnplacedPiece,
    ) -> Option<PictureOffset> {
        let gap = self.gap();
        let header = photograph.header();
        let (samples, level_shift) = match self.parts.last() {
            Some(last) => (&last.data.mcus.samples, last.level_shift(header)),
            None => (&self.mcus.samples, Level::default()),
        };
        let above = BottomEdge { samples, gap };
        let step = above.step_to(&piece.data, photograph.mcus_per_row(), |missing| {
            let first_mcu = gap.mcu_index + missing;
            let left = photograph
                .mcu_count()
                .checked_sub(first_mcu + piece.data.mcus.len());
            left.is_some_and(|left| (left == 0) == piece.ends_image)
                && piece.can_begin_at(header, first_mcu)
        })?;
        let end = PictureOffset {
            mcus: gap.mcu_index,
            level_shift,
        };
        Some(end + step)
    }

    fn rebuilt(&self) -> Option<Rebuilt> {
        let first_part = self.parts.first()?;
        let parts = (self.extents.len()..)
            .zip(&self.parts)
            .map(|(extent, part)| {
                Some(Part {
                    range: part.data.range,
                    resume_point: part.resume_point(extent)?,
                    mcus: u32::try_from(part.data.mcus.len()).ok()?,
                })
            })
            .collect::<Option<_>>()?;
        Some(Rebuilt {
            first_piece_len: self.first_piece_len,
            gap_len: first_part
                .data
                .start()
                .saturating_sub(self.first_gap.offset),
            parts,
        })
    }
}

#[derive(Clone, Copy)]
struct GapStart {
    mcu_index: usize,
    offset: u64,
    data_end: u64,
    bytes_per_mcu: Option<f32>,
}

impl GapStart {
    fn expected_rate(&self, rate_behind: f32) -> f32 {
        self.bytes_per_mcu
            .map_or(rate_behind, |own| own.midpoint(rate_behind))
    }

    fn log_excess(&self, end: u64, missing: usize, rate_behind: f32) -> f32 {
        let bytes = usize::try_from(end.saturating_sub(self.offset)).unwrap_or(usize::MAX);
        let expected = to_f32(missing.max(1)) * self.expected_rate(rate_behind);
        (to_f32(bytes).max(1.0) / expected.max(1.0)).ln()
    }

    fn min_excess(&self) -> f32 {
        match self.bytes_per_mcu {
            Some(_) => MIN_EXCESS,
            None => MIN_EXCESS - UNKNOWN_RATE_ALLOWANCE,
        }
    }

    fn log_likelihood(&self, end: u64, missing: usize, rate_behind: f32) -> f32 {
        const MIN_DEVIATION: f32 = 0.02;
        const DEVIATION_PER_LOG_RATIO: f32 = 0.25;

        let log_ratio = self
            .bytes_per_mcu
            .map_or(1.0, |own| (own / rate_behind).ln().abs());
        let usual = MIN_DEVIATION + DEVIATION_PER_LOG_RATIO * log_ratio;
        let deviation = self.log_excess(end, missing, rate_behind) / usual;
        -2.5 * (1.0 + deviation * deviation / 4.0).ln()
    }
}

struct PieceData {
    range: ByteRange,
    bytes: Vec<u8>,
    mcus: DecodedMcus,
    end: u64,
    skipped_bits: u8,
    bytes_per_mcu_at_start: f32,
    bytes_per_mcu_at_end: f32,
}

impl PieceData {
    fn of(tail: DecodedTail<'_>, mcus_per_row: usize) -> Option<Self> {
        let (own, skipped_bits) = tail.own_data()?;
        Some(Self {
            range: own.range(),
            bytes: own.bytes.to_vec(),
            end: tail.end_on_medium(),
            skipped_bits,
            bytes_per_mcu_at_start: tail.mcus.bytes_per_mcu_at_start(mcus_per_row)?,
            bytes_per_mcu_at_end: tail.mcus.bytes_per_mcu_at_end(mcus_per_row)?,
            mcus: tail.mcus,
        })
    }

    fn start(&self) -> u64 {
        self.range.start.get()
    }

    fn gap_behind(&self, first_mcu: usize) -> GapStart {
        GapStart {
            mcu_index: first_mcu + self.mcus.len(),
            offset: self.end,
            data_end: self.range.end_saturating().get(),
            bytes_per_mcu: Some(self.bytes_per_mcu_at_end),
        }
    }
}

struct PlacedPart {
    data: PieceData,
    first_mcu: usize,
    dc_values: DcValues,
}

impl PlacedPart {
    fn gap_behind(&self) -> GapStart {
        self.data.gap_behind(self.first_mcu)
    }

    fn level_shift(&self, header: &JpegHeader) -> Level {
        let steps = header.level_per_dc_step();
        let own = self.data.mcus.start_position().dc_values();
        array::from_fn(|component| {
            let shift = self.dc_values[component].wrapping_sub(own[component]);
            #[expect(
                clippy::cast_precision_loss,
                reason = "a few thousand steps at the most"
            )]
            let shift = shift as f32;
            shift * steps[component]
        })
    }

    fn resume_point(&self, extent: usize) -> Option<ResumePoint> {
        Some(ResumePoint {
            extent: u32::try_from(extent).ok()?,
            mcu_index: u32::try_from(self.first_mcu).ok()?,
            skipped_bits: self.data.skipped_bits,
            dc_values: self.dc_values,
        })
    }
}

struct UnplacedPiece {
    data: PieceData,
    ends_image: bool,
    window_levels: Vec<Level>,
    column_scores: Vec<f32>,
}

impl UnplacedPiece {
    fn can_begin_at(&self, header: &JpegHeader, first_mcu: usize) -> bool {
        let cycle = 8 * usize::from(header.restart_interval());
        let own_index = to_usize(self.data.mcus.start_position().mcu_index());
        cycle == 0 || first_mcu % cycle == own_index % cycle
    }

    fn place(mut self, header: &JpegHeader, offset: PictureOffset) -> Option<PlacedPart> {
        let mcu_count = self.data.mcus.len();
        let dc_values = fit_dc_values(header, &mut self.data.mcus, offset.level_shift)?;
        (self.data.mcus.len() == mcu_count).then_some(PlacedPart {
            data: self.data,
            first_mcu: offset.mcus,
            dc_values,
        })
    }
}

fn fit_dc_values(
    header: &JpegHeader,
    mcus: &mut DecodedMcus,
    level_shift: Level,
) -> Option<DcValues> {
    const MAX_THUMBNAIL_DEVIATION: f32 = 12.0;

    if header.restart_interval() > 0 {
        let is_near = |shift: &f32| shift.abs() <= MAX_THUMBNAIL_DEVIATION;
        return level_shift.iter().all(is_near).then(DcValues::default);
    }
    let limits = mcus.drop_unfit(header)?;
    Some(mcus.shifted_dc_values(header.dc_values_of_shift(level_shift), limits))
}

#[derive(Clone, Copy, Default)]
struct PictureOffset {
    mcus: usize,
    level_shift: Level,
}

impl Add for PictureOffset {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        let level = |component| self.level_shift[component] + rhs.level_shift[component];
        Self {
            mcus: self.mcus + rhs.mcus,
            level_shift: array::from_fn(level),
        }
    }
}

impl Sub for PictureOffset {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self {
        let level = |component| self.level_shift[component] - rhs.level_shift[component];
        Self {
            mcus: self.mcus - rhs.mcus,
            level_shift: array::from_fn(level),
        }
    }
}

struct BottomEdge<'a> {
    samples: &'a [McuSample],
    gap: GapStart,
}

impl BottomEdge<'_> {
    fn step_to(
        &self,
        below: &PieceData,
        mcus_per_row: usize,
        is_possible: impl Fn(usize) -> bool,
    ) -> Option<PictureOffset> {
        const MIN_EVIDENCE: f32 = 5.0;
        const MIN_MARGIN: f32 = 5.0;

        let start = below.start();
        let rate = below.bytes_per_mcu_at_start;
        let is_near = |missing: &usize| {
            let excess = self.gap.log_excess(start, *missing, rate);
            (MIN_EXCESS..=MAX_EXCESS).contains(&excess) && is_possible(*missing)
        };
        let by_bytes = |missing: usize| self.gap.log_likelihood(start, missing, rate);
        let below = &below.mcus.samples;
        let mut steps: Vec<(f32, f32, PictureOffset)> = (1..mcus_per_row)
            .filter(is_near)
            .filter_map(|mcus| {
                let (evidence, level_shift) =
                    continuation_evidence(self.samples, below, mcus_per_row, mcus)?;
                let step = PictureOffset { mcus, level_shift };
                Some((evidence + by_bytes(mcus), evidence, step))
            })
            .collect();
        steps.sort_by(|(one, ..), (other, ..)| other.total_cmp(one));
        let (&(most, evidence, step), others) = steps.split_first()?;
        let further = (mcus_per_row..2 * mcus_per_row)
            .filter(is_near)
            .map(by_bytes);
        let second = others
            .iter()
            .map(|(all, ..)| *all)
            .chain(further)
            .fold(f32::MIN, f32::max);
        (evidence >= MIN_EVIDENCE && most >= second + MIN_MARGIN).then_some(step)
    }
}

struct PieceChain {
    pieces: Vec<ChainedPiece>,
}

struct ChainedPiece {
    piece: UnplacedPiece,
    offset: PictureOffset,
}

impl PieceChain {
    fn join_touching(photograph: &Photograph, pieces: Vec<UnplacedPiece>) -> Vec<Self> {
        let mut chains: Vec<Self> = Vec::new();
        for piece in pieces {
            let last = chains.last_mut().and_then(|chain| {
                let offset = chain.offset_behind(photograph, &piece)?;
                Some((chain, offset))
            });
            if let Some((chain, offset)) = last {
                chain.pieces.push(ChainedPiece { piece, offset });
            } else {
                let offset = PictureOffset::default();
                let pieces = vec![ChainedPiece { piece, offset }];
                chains.push(Self { pieces });
            }
        }
        chains
    }

    fn first(&self) -> &ChainedPiece {
        &self.pieces[0]
    }

    fn last(&self) -> &ChainedPiece {
        &self.pieces[self.pieces.len() - 1]
    }

    fn longest(&self) -> &ChainedPiece {
        let longest = self
            .pieces
            .iter()
            .max_by_key(|chained| chained.piece.data.mcus.len());
        longest.unwrap_or(self.first())
    }

    fn ends_image(&self) -> bool {
        self.last().piece.ends_image
    }

    fn end(&self) -> PictureOffset {
        let ChainedPiece { piece, offset } = self.last();
        PictureOffset {
            mcus: offset.mcus + piece.data.mcus.len(),
            level_shift: offset.level_shift,
        }
    }

    fn gap_behind(&self, first_mcu: usize) -> GapStart {
        let ChainedPiece { piece, offset } = self.last();
        piece.data.gap_behind(first_mcu + offset.mcus)
    }

    fn bottom_edge(&self) -> BottomEdge<'_> {
        BottomEdge {
            samples: &self.last().piece.data.mcus.samples,
            gap: self.gap_behind(0),
        }
    }

    fn offset_behind(
        &self,
        photograph: &Photograph,
        piece: &UnplacedPiece,
    ) -> Option<PictureOffset> {
        let above = self.bottom_edge();
        let end = self.end();
        let marked_end = to_usize(self.last().piece.data.mcus.end_position().mcu_index());
        let step = above.step_to(&piece.data, photograph.mcus_per_row(), |missing| {
            end.mcus + missing + piece.data.mcus.len() < photograph.mcu_count()
                && piece.can_begin_at(photograph.header(), marked_end + missing)
        })?;
        Some(end + step)
    }

    fn offset_before(
        &self,
        photograph: &Photograph,
        below: &PlacedPart,
        first_free: usize,
    ) -> Option<PictureOffset> {
        let above = self.bottom_edge();
        let end = self.end();
        let header = photograph.header();
        let ChainedPiece { piece, offset } = self.last();
        let step = above.step_to(&below.data, photograph.mcus_per_row(), |missing| {
            let first_mcu = below.first_mcu.checked_sub(missing + end.mcus);
            first_mcu.is_some_and(|first_mcu| {
                first_mcu >= first_free && piece.can_begin_at(header, first_mcu + offset.mcus)
            })
        })?;
        let below = PictureOffset {
            mcus: below.first_mcu,
            level_shift: below.level_shift(header),
        };
        Some(below - (end + step))
    }

    fn place(self, header: &JpegHeader, offset: PictureOffset) -> Vec<PlacedPart> {
        self.pieces
            .into_iter()
            .filter_map(|chained| chained.piece.place(header, offset + chained.offset))
            .collect()
    }

    fn column_score(&self, first_mcu: usize, mcus_per_row: usize) -> f32 {
        self.pieces
            .iter()
            .map(|ChainedPiece { piece, offset }| {
                piece.column_scores[(first_mcu + offset.mcus) % mcus_per_row]
            })
            .sum()
    }

    fn thumbnail_evidence(&self, predictor: &Predictor<'_>, first_mcu: usize) -> Option<f32> {
        self.pieces
            .iter()
            .map(|ChainedPiece { piece, offset }| {
                let samples = &piece.data.mcus.samples;
                let shown = predictor.match_from_end(samples, first_mcu + offset.mcus)?;
                Some(shown.evidence)
            })
            .sum()
    }
}

struct MiddleSearch<'a> {
    photograph: &'a Photograph,
    gap: GapStart,
    end: Option<&'a PlacedPart>,
    known: Vec<(usize, Vec<Level>)>,
}

struct ChainPlacements<'c> {
    chain: &'c PieceChain,
    evidence: f32,
    all: Vec<Placement>,
}

struct Placement {
    first_mcu: usize,
    column_score: f32,
    bands: Vec<RowBand>,
}

#[derive(Clone, Copy)]
struct RowBand {
    vertical_position: f32,
    evidence_by_shift: [f32; ROW_SHIFTS],
}

struct Layout {
    evidence: f32,
    alignment: ThumbnailAlignment,
    first_mcus: Vec<Option<usize>>,
}

#[derive(Clone, Copy, Debug)]
struct ThumbnailAlignment {
    top: f32,
    bottom: f32,
}

impl<'a> MiddleSearch<'a> {
    fn new(photograph: &'a Photograph, known: &KnownParts, behind: &'a [PlacedPart]) -> Self {
        let first_piece = (0, window_levels(&known.mcus.samples));
        let parts = known
            .parts
            .iter()
            .chain(behind)
            .map(|part| (part.first_mcu, window_levels(&part.data.mcus.samples)));
        Self {
            photograph,
            gap: known.gap(),
            end: behind.first(),
            known: iter::once(first_piece).chain(parts).collect(),
        }
    }

    fn place_chains(
        &self,
        predictors: &[Predictor<'_>],
        chains: Vec<PieceChain>,
    ) -> Vec<PlacedPart> {
        if chains.is_empty() {
            return Vec::new();
        }
        let Some((_, map, placements)) = predictors
            .iter()
            .filter_map(|predictor| self.placements(predictor, &chains))
            .max_by(|(one, ..), (other, ..)| one.total_cmp(other))
        else {
            return Vec::new();
        };
        let layout = self.most_likely_layout(&map, &placements);
        chains
            .into_iter()
            .zip(layout)
            .filter_map(|(chain, place)| {
                let (first_mcu, alignment) = place?;
                let offset = self.offset_by_thumbnail(&map, alignment, &chain, first_mcu)?;
                Some(chain.place(self.photograph.header(), offset))
            })
            .flatten()
            .collect()
    }

    fn placements<'c>(
        &self,
        predictor: &Predictor<'_>,
        chains: &'c [PieceChain],
    ) -> Option<(f32, PredictionMap, Vec<ChainPlacements<'c>>)> {
        let placements_in = |map: &PredictionMap| -> Vec<ChainPlacements<'c>> {
            chains
                .iter()
                .map(|chain| {
                    let (evidence, all) = self
                        .find_placements(predictor, map, chain)
                        .unwrap_or_default();
                    ChainPlacements {
                        chain,
                        evidence,
                        all,
                    }
                })
                .collect()
        };
        let mut map = predictor.prediction_map()?;
        let mut placements = placements_in(&map);
        let shift = self.horizontal_shift(&map, &placements);
        if shift != 0 {
            map = map.shifted_left(shift);
            placements = placements_in(&map);
        }
        let evidence: f32 = placements.iter().map(|chain| chain.evidence).sum();
        (evidence > 0.0).then_some((evidence, map, placements))
    }

    fn horizontal_shift(&self, map: &PredictionMap, chains: &[ChainPlacements<'_>]) -> isize {
        const MAX_SHIFT: isize = 2;

        let mcus_per_row = self.photograph.mcus_per_row();
        let shifts = -MAX_SHIFT..=MAX_SHIFT;
        let placed: Vec<(&PieceChain, usize)> = chains
            .iter()
            .filter_map(|ChainPlacements { chain, all, .. }| {
                let best = all
                    .iter()
                    .max_by(|one, other| one.best_evidence().total_cmp(&other.best_evidence()))?;
                Some((*chain, best.first_mcu))
            })
            .collect();
        let evidence_of = |shift: isize| -> f32 {
            let map = map.shifted_left(shift);
            let shown = |levels: &[Level], first_mcu: usize| -> f32 {
                let bands = self.evidence_bands(&map, levels, first_mcu, 1);
                let best =
                    |band: RowBand| band.evidence_by_shift.into_iter().fold(f32::MIN, f32::max);
                bands.into_iter().flatten().map(best).sum()
            };
            let of_known = self
                .known
                .iter()
                .map(|(first, levels)| shown(levels, *first));
            let of_placed = placed.iter().map(|(chain, first_mcu)| {
                shifts
                    .clone()
                    .filter_map(|other_shift| first_mcu.checked_add_signed(other_shift))
                    .map(|first_mcu| {
                        let of_pieces =
                            chain.pieces.iter().map(|ChainedPiece { piece, offset }| {
                                shown(&piece.window_levels, first_mcu + offset.mcus)
                            });
                        of_pieces.sum::<f32>() + chain.column_score(first_mcu, mcus_per_row)
                    })
                    .fold(f32::MIN, f32::max)
            });
            of_known.chain(of_placed).sum()
        };
        let best = shifts
            .clone()
            .map(|shift| (evidence_of(shift), shift))
            .max_by(|one, other| {
                let is_nearer = other.1.abs().cmp(&one.1.abs());
                one.0.total_cmp(&other.0).then(is_nearer)
            });
        best.map_or(0, |(_, shift)| shift)
    }

    fn find_placements(
        &self,
        predictor: &Predictor<'_>,
        map: &PredictionMap,
        chain: &PieceChain,
    ) -> Option<(f32, Vec<Placement>)> {
        const MAX_ASKED: usize = 20;

        let possible = self.possible_first_mcus(chain)?;
        let mut all: Vec<Placement> = self
            .likely_columns(map, chain, &possible)
            .into_iter()
            .flat_map(|first_mcu| self.placements_in_column(map, chain, first_mcu..possible.end))
            .collect();
        all.sort_by(|one, other| (other.unshifted_evidence()).total_cmp(&one.unshifted_evidence()));
        let required = MIN_END_EVIDENCE + to_f32(all.len()).ln();
        let evidence = all
            .iter()
            .take(MAX_ASKED)
            .filter_map(|placement| chain.thumbnail_evidence(predictor, placement.first_mcu))
            .find(|evidence| *evidence >= required)?;

        let best = all
            .iter()
            .map(Placement::best_evidence)
            .fold(NO_EVIDENCE, f32::max);
        for placement in &mut all {
            placement.column_score -= best;
        }
        let min_evidence = -UNPLACED_PENALTY * PICTURE_EVIDENCE_DIVISOR;
        all.retain(|placement| placement.best_evidence() > min_evidence);
        Some((evidence, all))
    }

    fn possible_first_mcus(&self, chain: &PieceChain) -> Option<Range<usize>> {
        let known = self.gap.mcu_index;
        let first = &chain.first().piece.data;
        let bytes = usize::try_from(first.start().checked_sub(self.gap.offset)?).ok()?;
        let rate = self
            .gap
            .expected_rate(first.bytes_per_mcu_at_start)
            .max(1.0);
        let expected = to_f32(bytes) / rate;
        let start = known + 1 + floor_to_usize(expected * (-MAX_EXCESS).exp());
        let end = known
            + floor_to_usize(expected * (-self.gap.min_excess()).exp())
            + 2 * self.photograph.mcus_per_row();
        let behind = self
            .end
            .map_or(self.photograph.mcu_count(), |end| end.first_mcu);
        let last = behind.checked_sub(chain.end().mcus)?;
        Some(if chain.ends_image() {
            start.max(last)..end.min(last + 1)
        } else {
            start..end.min(last)
        })
    }

    fn likely_columns(
        &self,
        map: &PredictionMap,
        chain: &PieceChain,
        possible: &Range<usize>,
    ) -> Vec<usize> {
        const MAX_COLUMNS: usize = 4;
        const MAX_WINDOWS: usize = 128;

        let mcus_per_row = self.photograph.mcus_per_row();
        let ChainedPiece { piece, offset } = chain.longest();
        let step = piece.window_levels.len().div_ceil(MAX_WINDOWS).max(1);
        let levels: Vec<Level> = piece.window_levels.iter().copied().step_by(step).collect();
        let mut best_fits = vec![NO_EVIDENCE; mcus_per_row];
        for first_mcu in possible.clone() {
            let best = &mut best_fits[first_mcu % mcus_per_row];
            if let Some((fit, _)) = map.fit(&levels, step * WINDOW_MCUS, first_mcu + offset.mcus) {
                *best = best.max(fit * to_f32(step));
            }
        }
        let mut columns: Vec<(f32, usize)> = possible
            .clone()
            .take(mcus_per_row)
            .filter(|first_mcu| {
                (*first_mcu..possible.end)
                    .step_by(mcus_per_row)
                    .any(|first_mcu| self.can_begin_at(chain, first_mcu))
            })
            .map(|first_mcu| {
                let fit = best_fits[first_mcu % mcus_per_row];
                (fit + chain.column_score(first_mcu, mcus_per_row), first_mcu)
            })
            .collect();
        columns.sort_by(|(one, _), (other, _)| other.total_cmp(one));
        columns.truncate(MAX_COLUMNS);
        columns
            .into_iter()
            .map(|(_, first_mcu)| first_mcu)
            .collect()
    }

    fn placements_in_column(
        &self,
        map: &PredictionMap,
        chain: &PieceChain,
        column: Range<usize>,
    ) -> Vec<Placement> {
        let mcus_per_row = self.photograph.mcus_per_row();
        let rows = column.clone().step_by(mcus_per_row);
        let bands: Vec<Vec<Vec<RowBand>>> = chain
            .pieces
            .iter()
            .map(|ChainedPiece { piece, offset }| {
                let first_mcu = column.start + offset.mcus;
                self.evidence_bands(map, &piece.window_levels, first_mcu, rows.len())
            })
            .collect();
        rows.enumerate()
            .filter_map(|(row, first_mcu)| {
                if !self.can_begin_at(chain, first_mcu) {
                    return None;
                }
                let bands = bands
                    .iter()
                    .map(|rows| Some(rows.get(row)?.as_slice()))
                    .collect::<Option<Vec<_>>>()?
                    .concat();
                Some(Placement {
                    first_mcu,
                    column_score: chain.column_score(first_mcu, mcus_per_row),
                    bands,
                })
            })
            .collect()
    }

    fn can_begin_at(&self, chain: &PieceChain, first_mcu: usize) -> bool {
        let ChainedPiece { piece, offset } = chain.longest();
        piece.can_begin_at(self.photograph.header(), first_mcu + offset.mcus)
    }

    fn evidence_bands(
        &self,
        map: &PredictionMap,
        levels: &[Level],
        first_mcu: usize,
        rows: usize,
    ) -> Vec<Vec<RowBand>> {
        const BAND_ROWS: usize = 8;

        let mcus_per_row = self.photograph.mcus_per_row();
        let windows_per_band = (BAND_ROWS * mcus_per_row / WINDOW_MCUS).max(1);
        let band_count = (levels.len() / windows_per_band).max(1);
        let mut bands_by_row: Vec<Vec<RowBand>> = vec![Vec::new(); rows];
        for band in 0..band_count {
            let first_window = band * windows_per_band;
            let end = if band + 1 == band_count {
                levels.len()
            } else {
                first_window + windows_per_band
            };
            let levels = &levels[first_window..end];
            let first_mcu = first_mcu + first_window * WINDOW_MCUS;
            let fits: Vec<Option<f32>> = (0..rows + 2 * MAX_ROW_SHIFT)
                .map(|row| {
                    let lowest = first_mcu + row * mcus_per_row;
                    let first_mcu = lowest.checked_sub(MAX_ROW_SHIFT * mcus_per_row)?;
                    Some(map.fit(levels, WINDOW_MCUS, first_mcu)?.0)
                })
                .collect();
            let (first, last) = (
                fits.iter().position(Option::is_some),
                fits.iter().rposition(Option::is_some),
            );
            let Some((first, last)) = first.zip(last) else {
                return Vec::new();
            };
            let middle = first_mcu + levels.len() * WINDOW_MCUS / 2;
            for (row, bands) in bands_by_row.iter_mut().enumerate() {
                let fit_at =
                    |shift: usize| fits[(row + shift).clamp(first, last)].unwrap_or_default();
                bands.push(RowBand {
                    vertical_position: self.vertical_position(middle + row * mcus_per_row),
                    evidence_by_shift: array::from_fn(fit_at),
                });
            }
        }
        bands_by_row
    }

    fn vertical_position(&self, mcu_index: usize) -> f32 {
        to_f32(mcu_index) / to_f32(self.photograph.mcu_count())
    }

    fn most_likely_layout(
        &self,
        map: &PredictionMap,
        chains: &[ChainPlacements<'_>],
    ) -> Vec<Option<(usize, ThumbnailAlignment)>> {
        let known: Vec<RowBand> = self
            .known
            .iter()
            .flat_map(|(first_mcu, levels)| self.evidence_bands(map, levels, *first_mcu, 1))
            .flatten()
            .collect();
        let mut layouts: Vec<Layout> = ThumbnailAlignment::all()
            .map(|alignment| self.lay_out(alignment, &known, chains))
            .collect();
        layouts.sort_by(|one, other| other.evidence.total_cmp(&one.evidence));
        let highest = layouts.first().map_or(0.0, |layout| layout.evidence);
        let likelihoods: Vec<f32> = layouts
            .iter()
            .map(|layout| (layout.evidence - highest).exp())
            .collect();
        let half = likelihoods.iter().sum::<f32>() / 2.0;
        (0..chains.len())
            .map(|chain| {
                let mut places: BTreeMap<usize, (f32, ThumbnailAlignment)> = BTreeMap::new();
                for (likelihood, layout) in likelihoods.iter().zip(&layouts) {
                    if let Some(first_mcu) = layout.first_mcus[chain] {
                        let place = places.entry(first_mcu).or_insert((0.0, layout.alignment));
                        place.0 += likelihood;
                    }
                }
                places
                    .into_iter()
                    .find(|(_, (likelihood, _))| *likelihood > half)
                    .map(|(first_mcu, (_, alignment))| (first_mcu, alignment))
            })
            .collect()
    }

    fn lay_out(
        &self,
        alignment: ThumbnailAlignment,
        known: &[RowBand],
        chains: &[ChainPlacements<'_>],
    ) -> Layout {
        let rows = self.photograph.mcu_count() / self.photograph.mcus_per_row();
        let mut evidence =
            alignment.log_prior(rows) + alignment.evidence(known) / PICTURE_EVIDENCE_DIVISOR;
        let mut gap = SkippingGap::behind(self.gap);
        let mut first_mcus = Vec::with_capacity(chains.len());
        for ChainPlacements { chain, all, .. } in chains {
            let first = &chain.first().piece.data;
            let best = all
                .iter()
                .filter(|placement| placement.first_mcu > gap.start.mcu_index)
                .map(|placement| {
                    let shown = alignment.evidence(&placement.bands) + placement.column_score;
                    let by_bytes = gap.log_likelihood(placement.first_mcu, first);
                    let evidence = shown / PICTURE_EVIDENCE_DIVISOR + by_bytes;
                    (evidence, placement.first_mcu)
                })
                .max_by(|(one, _), (other, _)| one.total_cmp(other))
                .filter(|(evidence, _)| *evidence > -UNPLACED_PENALTY);
            if let Some((shown, first_mcu)) = best {
                evidence += shown;
                gap = SkippingGap::behind(chain.gap_behind(first_mcu));
            } else {
                evidence -= UNPLACED_PENALTY;
                gap.skipped_bytes += chain.last().piece.data.end - first.start();
                gap.skipped_mcus += chain.end().mcus;
            }
            first_mcus.push(best.map(|(_, first_mcu)| first_mcu));
        }
        if let Some(end) = self.end {
            evidence += gap.log_likelihood(end.first_mcu, &end.data);
        }
        Layout {
            evidence,
            alignment,
            first_mcus,
        }
    }

    fn offset_by_thumbnail(
        &self,
        map: &PredictionMap,
        alignment: ThumbnailAlignment,
        chain: &PieceChain,
        first_mcu: usize,
    ) -> Option<PictureOffset> {
        let mcus_per_row = self.photograph.mcus_per_row();
        let ChainedPiece { piece, offset } = chain.longest();
        let mcus = first_mcu + offset.mcus;
        let middle = self.vertical_position(mcus + piece.data.mcus.len() / 2);
        let row = alignment.row_shift_at(middle) + to_f32(MAX_ROW_SHIFT);
        let lowest = mcus + floor_to_usize(row.round()) * mcus_per_row;
        let shift_at = |at: usize| Some(map.fit(&piece.window_levels, WINDOW_MCUS, at)?.1);
        let shown_at = lowest.checked_sub(MAX_ROW_SHIFT * mcus_per_row);
        let level_shift = shown_at.and_then(shift_at).or_else(|| shift_at(mcus))?;
        Some(PictureOffset { mcus, level_shift } - *offset)
    }
}

struct SkippingGap {
    start: GapStart,
    skipped_bytes: u64,
    skipped_mcus: usize,
}

impl SkippingGap {
    fn behind(start: GapStart) -> Self {
        Self {
            start,
            skipped_bytes: 0,
            skipped_mcus: 0,
        }
    }

    fn log_likelihood(&self, first_mcu: usize, behind: &PieceData) -> f32 {
        let end = behind.start();
        let rate = behind.bytes_per_mcu_at_start;
        let missing = first_mcu - self.start.mcu_index;
        let all = self.start.log_likelihood(end, missing, rate);
        if self.skipped_mcus == 0 {
            return all;
        }
        let others = missing
            .checked_sub(self.skipped_mcus)
            .filter(|others| *others > 0);
        let around = others.map_or(0.0, |others| {
            let end = end.saturating_sub(self.skipped_bytes);
            let surer = to_f32(missing) / to_f32(others);
            self.start.log_likelihood(end, others, rate).exp() * surer
        });
        all.exp().midpoint(around).ln()
    }
}

impl Placement {
    fn unshifted_evidence(&self) -> f32 {
        self.column_score + self.evidence_at(MAX_ROW_SHIFT)
    }

    fn best_evidence(&self) -> f32 {
        let highest = (0..ROW_SHIFTS)
            .map(|shift| self.evidence_at(shift))
            .fold(f32::MIN, f32::max);
        self.column_score + highest
    }

    fn evidence_at(&self, shift: usize) -> f32 {
        self.bands
            .iter()
            .map(|band| band.evidence_by_shift[shift])
            .sum()
    }
}

impl ThumbnailAlignment {
    fn all() -> impl Iterator<Item = Self> {
        const STEPS_PER_ROW: usize = 4;

        let max_shift = MAX_ROW_SHIFT - 1;
        let shifts = move || {
            let steps = 0..=2 * max_shift * STEPS_PER_ROW;
            steps.map(move |step| to_f32(step) / to_f32(STEPS_PER_ROW) - to_f32(max_shift))
        };
        shifts().flat_map(move |top| shifts().map(move |bottom| Self { top, bottom }))
    }

    fn log_prior(self, rows: usize) -> f32 {
        const THUMBNAIL_HEIGHT: f32 = 120.0;
        const MIDDLE_DEVIATION: f32 = 0.3;
        const STRETCH_DEVIATION: f32 = 0.3;

        let pixel = to_f32(rows) / THUMBNAIL_HEIGHT;
        let middle = self.row_shift_at(0.5) / (MIDDLE_DEVIATION * pixel);
        let stretch = (self.bottom - self.top) / (STRETCH_DEVIATION * pixel);
        -0.5 * middle * middle - (1.0 + stretch * stretch).ln()
    }

    fn row_shift_at(self, vertical_position: f32) -> f32 {
        self.top + (self.bottom - self.top) * vertical_position
    }

    fn evidence(self, bands: &[RowBand]) -> f32 {
        bands
            .iter()
            .map(|band| {
                let row = self.row_shift_at(band.vertical_position) + to_f32(MAX_ROW_SHIFT);
                let nearest = floor_to_usize(row.round()).clamp(1, ROW_SHIFTS - 2);
                let off = row - to_f32(nearest);
                let here = band.evidence_by_shift[nearest];
                let above = band.evidence_by_shift[nearest - 1] - here;
                let below = band.evidence_by_shift[nearest + 1] - here;
                here + 0.5 * off * (below - above) + 0.5 * off * off * (above + below)
            })
            .sum()
    }
}
