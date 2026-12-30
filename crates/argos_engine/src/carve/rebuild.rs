//! Puts a photograph together around what is gone of it.
//!
//! Of a photograph of which some was written over, the beginning says what it is
//! and the rest is still its data. The header states how many units it has. So the
//! units of the end are counted from the last one back, and each has its place in
//! the picture, whatever became of those in between.
//!
//! An end belongs to a beginning when two things say so that know nothing of each
//! other: the bytes that lie between the two are as many as the missing units
//! take, and the thumbnail shows what the end does.
//!
//! Where less than a row is gone, what lies below the hole touches what lies above
//! it. The lines at which they do say how many units are missing, and no thumbnail
//! has to show these. So parts can go on from the beginning like a chain.
//!
//! What lies between two larger holes is counted from neither side. The bytes and
//! the thumbnail say together in which row of the picture it belongs, and the
//! pixels say in which column its first unit does, because each row goes on from
//! the one above it.
//!
//! The data of a part says how much brighter each block is than the one before it,
//! and that one is gone. How bright they are on the whole the thumbnail says, or
//! the part that it touches.

use std::collections::BTreeMap;
use std::io::{Read, Seek};
use std::ops::Range;

use super::compose::{
    Composed, DecodedMcus, DecodedTail, EDGE_WINDOW_MCUS, PieceBoundary, compose,
    continuation_evidence, find_picture, pieces_backwards, starting_dc_values,
};
use super::entropy::{DcValues, Level};
use super::evidence::{
    McuSample, PredictionMap, Predictor, Thumbnail, ThumbnailMatch, ThumbnailOverlay, WINDOW_MCUS,
    window_levels,
};
use super::join::{MAX_DISCONTINUITY, Photograph};
use super::raster::Raster;
use super::runs::{ImageEnd, ImageEnds, OrphanRun};
use super::{
    Cost, ExtentReader, SECTOR_BYTES, Scratch, floor_to_usize, is_blank, raster, to_f32, to_usize,
};
use crate::finding::{ByteOffset, ByteRange, ResumePoint, Spans};

/// What the thumbnail has to tell for an end to be the photograph's, and how much more
/// by the square of how far the bytes in between are from what is expected.
///
/// Of 864 ends 98 in 100 tell as much, and the others have one of 150 units that are
/// left. Of 41 among 16,197 ends of other scenes that told half of it three do so,
/// when their bytes are off by anything. Another shot of the scene tells as much as its
/// own. Only the bytes refuse that.
const MIN_END_EVIDENCE: f32 = 42.0;
const EVIDENCE_PER_SQUARED_EXCESS: f32 = 400.0;

/// The logarithm of how many times more bytes may lie between the two parts than
/// the units take that are missing, and of how many times fewer.
///
/// The first is by [`MAX_EXCESS_REDUCTION`] less for a photograph of which all is missing,
/// and by a share of that for any other. The end of the next file lies behind all
/// of that one as well. So what is between has at least twice the bytes when all
/// is missing, and many times as many when little is.
const MAX_EXCESS: f32 = 0.55;
const MAX_EXCESS_REDUCTION: f32 = 0.25;
const MIN_EXCESS: f32 = -0.5;

/// How much fewer they may be when nothing of the beginning says how many bytes a
/// unit takes there. Above a meadow lies a sky.
const UNKNOWN_RATE_ALLOWANCE: f32 = 0.4;

/// Rows of units by which a thumbnail is asked how it lies over its picture, up and down.
///
/// Those of cameras lie up to three rows too low or too high at one end, and in a hundred
/// one by more than six.
const MAX_ROW_SHIFT: usize = 7;
const ROW_SHIFTS: usize = 2 * MAX_ROW_SHIFT + 1;

/// By how much less than the bytes the thumbnail and the pixels count for a place in the
/// picture. Units that lie beside each other tell nearly the same.
const PICTURE_EVIDENCE_DIVISOR: f32 = 10.0;

/// How much may speak against a piece in the best of its places before it has none.
///
/// Of 784 pieces that got their place nothing spoke by more than 9 against that but for one,
/// and by 20 at the least against seven of another shot of the scene.
const UNPLACED_PENALTY: f32 = 11.0;

/// Rows of units that a beginning has at the least, and what lies between two holes. Fewer
/// say too little of whose they are.
const MIN_ROWS: usize = 2;

/// A photograph of which some is gone, put together around that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rebuilt {
    /// Bytes of its beginning that the file has, in the order of the photograph.
    pub first_piece_len: u64,
    /// Bytes of the medium between that and the first of the `parts`.
    pub gap_len: u64,
    /// What it goes on with, in its order.
    pub parts: Box<[Part]>,
}

/// A part of a photograph with a hole in front of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Part {
    /// Its bytes, from the first on that the file has.
    pub range: ByteRange,
    /// How the photograph goes on with it. The first part is the extent behind those of the
    /// beginning, and each of the others the next one.
    pub resume_point: ResumePoint,
    /// Units that it has.
    pub mcus: u32,
}

/// Looks for what is left of `photograph` behind its beginning, which lies in `head`.
///
/// `endings` are where images end in the leftovers of the medium that have its coding, and
/// `strays` what lies in these. `taken` are bytes that somebody has.
pub fn find_remaining_parts<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    head: &[ByteRange],
    endings: &ImageEnds<'_>,
    strays: &[OrphanRun],
    taken: &Spans,
    scratch: &mut Scratch,
) -> (Option<Rebuilt>, Cost) {
    let mut search = LayoutSearch {
        src,
        scratch,
        photograph,
        taken,
        cost: Cost::default(),
    };
    let rebuilt = search.find_parts(head, endings, strays);
    (rebuilt, search.cost)
}

/// The search for the parts of one photograph.
struct LayoutSearch<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    photograph: &'a Photograph,
    taken: &'a Spans,
    cost: Cost,
}

/// The beginning of the photograph, with the parts that go on from it.
struct KnownParts {
    extents: Vec<ByteRange>,
    bytes: Vec<u8>,
    mcus: DecodedMcus,
    /// Where these end.
    first_gap: GapStart,
    /// Those that have their place, in the order of the photograph.
    parts: Vec<PlacedPart>,
    /// Where the last of all these ends.
    gap: GapStart,
    /// Bytes of the beginning that the file of the photograph has with them.
    first_piece_len: u64,
}

/// Where what is known of the photograph ends, in front of a hole.
#[derive(Clone, Copy)]
struct GapStart {
    /// How many units of the photograph lie in front of there.
    mcu_index: usize,
    /// Where on the medium the last whole one ends, and where the data does.
    offset: u64,
    data_end: u64,
    /// Bytes to a unit in the last rows. `None` when there are no units.
    bytes_per_mcu: Option<f32>,
}

impl GapStart {
    /// Bytes to a unit in what lies between it and data that has so many at its
    /// beginning.
    fn expected_rate(&self, rate: f32) -> f32 {
        self.bytes_per_mcu.map_or(rate, |own| own.midpoint(rate))
    }

    /// The least that [`log_excess`] is of the bytes between it and any other part.
    fn min_excess(&self) -> f32 {
        match self.bytes_per_mcu {
            Some(_) => MIN_EXCESS,
            None => MIN_EXCESS - UNKNOWN_RATE_ALLOWANCE,
        }
    }
}

/// Data that may be a part of the photograph, with its place in that.
struct PlacedPart {
    range: ByteRange,
    bytes: Vec<u8>,
    mcus: DecodedMcus,
    /// Where on the medium the last whole one of these ends.
    end: u64,
    first_mcu: usize,
    skipped_bits: u8,
    dc_values: DcValues,
}

/// A piece of a picture as wide as the photograph's, with something else on both sides.
struct UnplacedPiece {
    range: ByteRange,
    bytes: Vec<u8>,
    mcus: DecodedMcus,
    /// Where on the medium the last whole one of these ends.
    end: u64,
    skipped_bits: u8,
    /// Whether an image ends with it.
    ends_image: bool,
    /// The levels of its windows.
    window_levels: Vec<Level>,
    /// How much the pixels speak for each column of units to be that of its first one.
    column_scores: Vec<f32>,
    /// Bytes to a unit in its first rows.
    bytes_per_mcu: f32,
}

/// Pieces that touch, with less than a row gone between each and the next. So they have one
/// place in the picture together.
struct PieceChain {
    pieces: Vec<ChainedPiece>,
    /// Units from the first to the last, with those that are gone in between.
    mcu_count: usize,
    /// Where on the medium the first one begins, and where the last whole one ends.
    start: u64,
    end: u64,
    /// Bytes to a unit in its first rows and in its last ones.
    bytes_per_mcu: (f32, Option<f32>),
    /// Whether an image ends with it.
    ends_image: bool,
}

/// A piece of a run.
struct ChainedPiece {
    piece: UnplacedPiece,
    /// Units of the run in front of it.
    first_mcu: usize,
    /// By how much its levels are raised when those of the first piece are not.
    level_shift: Level,
}

/// Where in the picture a run can lie by one view of the thumbnail.
#[derive(Default)]
struct Placements {
    /// How much that tells of the run in the best of them. Nought when there are none.
    evidence: f32,
    all: Vec<Placement>,
}

/// A place in the picture that a run can have.
struct Placement {
    first_mcu: usize,
    /// How much the pixels speak for it, less what everything together says for the best one.
    column_score: f32,
    bands: Vec<RowBand>,
}

/// Some rows of units, and how well a thumbnail shows them by how it lies.
#[derive(Clone, Copy)]
struct RowBand {
    /// Where in the picture their middle is: nought at the top, and one at the bottom.
    vertical_position: f32,
    /// How well when it lies so many rows lower than the picture, from `-ROWS_OFF` to
    /// `ROWS_OFF`.
    evidence_by_shift: [f32; ROW_SHIFTS],
}

/// How a thumbnail lies over its picture: how many rows too low at the top, and how many
/// at the bottom.
#[derive(Clone, Copy, Debug)]
struct ThumbnailAlignment {
    top: f32,
    bottom: f32,
}

impl<R: Read + Seek> LayoutSearch<'_, R> {
    fn find_parts(
        &mut self,
        extents: &[ByteRange],
        endings: &ImageEnds<'_>,
        strays: &[OrphanRun],
    ) -> Option<Rebuilt> {
        let mut head = self.read_known(extents)?;
        self.extend_across_small_gaps(&mut head, strays);
        if head.gap.mcu_index < self.photograph.mcu_count()
            && let Some(thumbnail) = self.photograph.thumbnail()
        {
            let (parts, counted) = self.find_parts_by_thumbnail(thumbnail, &head, endings, strays);
            self.add_consistent_parts(&mut head, parts, counted);
            self.extend_across_small_gaps(&mut head, strays);
        }
        let first = u32::try_from(head.extents.len()).ok()?;
        let start = head.parts.first()?.range.start.get();
        let parts = (first..).zip(&head.parts);
        let parts = parts.map(|(extent, part)| part.at_extent(extent));
        Some(Rebuilt {
            first_piece_len: head.first_piece_len,
            gap_len: start.saturating_sub(head.first_gap.offset),
            parts: parts.collect::<Option<_>>()?,
        })
    }

    /// The parts that lie behind those of `head` by what the `thumbnail` shows, and how many
    /// of the last ones have their place by the end of the photograph.
    fn find_parts_by_thumbnail(
        &mut self,
        thumbnail: &Thumbnail,
        head: &KnownParts,
        endings: &ImageEnds<'_>,
        strays: &[OrphanRun],
    ) -> (Vec<PlacedPart>, usize) {
        let header = self.photograph.header();
        let looks = &head.mcus.samples;
        // When the beginning does not say how the thumbnail lies, the end has to.
        let sketches = match ThumbnailOverlay::best_match(thumbnail, header, looks, looks.len()) {
            Some(sketch) => vec![sketch],
            None => ThumbnailOverlay::layouts(thumbnail, header).collect(),
        };
        let views = sketches.iter();
        let views = views.map(|sketch| Predictor::new(header, Some(sketch), looks, looks.len()));
        let views: Vec<Predictor<'_>> = views.collect();

        let near = self.likely_image_ends(&head.gap, endings);
        let end = near.iter().find_map(|ending| {
            let (end, guide) = self.match_image_end(head, &views, ending)?;
            self.is_consistent_end(head, &end).then_some((end, guide))
        });
        let (end, views) = match end {
            Some((end, guide)) => (Some(end), vec![guide]),
            // A beginning that none of them shows speaks against the thumbnail.
            None if views.len() > 1 && !looks.is_empty() => return (Vec::new(), 0),
            None => (None, views),
        };
        let pieces = self.find_pieces(head, end.as_ref(), strays);
        let mut runs = self.chain_pieces(pieces);
        // An end by itself has been looked at, and the photograph has only one.
        runs.retain(|run| !run.ends_image || (end.is_none() && run.pieces.len() > 1));
        let mut parts = Vec::new();
        if let Some(end) = end {
            let last = runs.last();
            if let Some((first, off)) =
                last.and_then(|run| self.place_chain_before(run, &end, head.gap.mcu_index))
                && let Some(run) = runs.pop()
            {
                parts = self.place_chain(run, first, off);
            }
            parts.push(end);
        }
        // All in front of one that is torn off was counted from there.
        while parts.len() > 1 {
            let composed = self.compose_with(head, &parts);
            let torn =
                composed.map_or(Some(0), |composed| self.first_discontinuous_part(&composed));
            let Some(torn) = torn else { break };
            parts.drain(..torn.saturating_sub(head.parts.len()).max(1));
        }
        let counted = parts.len();
        let shown = self.place_between(head, &views, &parts, runs);
        parts.splice(..0, shown);
        (parts, counted)
    }

    /// Reads the beginning of the photograph again.
    ///
    /// Up to where the second row shows whose data it is nothing but a fault does.
    /// So of a beginning that ends before that nothing counts but the header.
    fn read_known(&mut self, extents: &[ByteRange]) -> Option<KnownParts> {
        let (header, first) = (
            self.photograph.header(),
            self.photograph.data_start_in_file(),
        );
        let start = extents.first()?.start;
        let mut extents = extents.to_vec();
        let mut bytes = self.read(&extents)?;
        self.cost.add_path_decode(bytes.len() as u64);
        let mut units = DecodedMcus::decode(&bytes, header, first, start.get(), self.scratch)?;
        let across = self.photograph.mcus_per_row();
        if units.len() < MIN_ROWS * across {
            bytes.truncate(usize::try_from(first.byte_offset()).ok()?);
            extents = vec![ByteRange::new(start, first.byte_offset())];
            units = DecodedMcus::empty(first);
        }
        let last = extents.last()?.end_saturating().get();
        let front = GapStart {
            mcu_index: units.len(),
            offset: last.checked_sub(bytes.len() as u64 - units.end_position().byte_offset())?,
            data_end: last,
            bytes_per_mcu: units.bytes_per_mcu_at_end(across),
        };
        Some(KnownParts {
            extents,
            bytes,
            mcus: units,
            first_gap: front,
            parts: Vec::new(),
            gap: front,
            first_piece_len: 0,
        })
    }

    /// The bytes in `extents`, when a photograph can be as large.
    fn read(&mut self, extents: &[ByteRange]) -> Option<Vec<u8>> {
        let mut stream = ExtentReader::new(self.src, extents);
        let length = usize::try_from(stream.len()).ok()?;
        if length > raster::MAX_DECODE_BYTES {
            return None;
        }
        let mut bytes = Vec::with_capacity(length);
        stream.read_to_end(&mut bytes).ok()?;
        (bytes.len() == length).then_some(bytes)
    }

    /// The endings behind the `front` that can be the photograph's by what the index says
    /// of them, the likeliest first.
    fn likely_image_ends<'e>(
        &self,
        front: &GapStart,
        endings: &ImageEnds<'e>,
    ) -> Vec<ImageEnd<'e>> {
        /// Most that are read. Many of them are the ends of small images, which are
        /// read in no time.
        const MOST: usize = 8;
        /// How far from what is expected the bytes in between are at the most, as a
        /// logarithm.
        const LOOSE: f32 = 1.0;
        /// Places of an ending at which it is asked.
        const PLACES: u32 = 16;

        let missing = self.photograph.mcu_count() - front.mcu_index;
        let most = u32::try_from(missing.saturating_sub(1)).unwrap_or(u32::MAX);
        let near = endings.within(front.offset..self.max_photograph_end(front));
        let mut near: Vec<(f32, ImageEnd)> = near
            .filter_map(|ending| {
                let place = |share: u32| ending.last_mcus(most / PLACES * share);
                let places = (1..=PLACES).map(|share| (place(share), place(share - 1)));
                let excess = places.filter_map(|((at, units), (next, fewer))| {
                    let rate = to_f32(usize::try_from(next.checked_sub(at)?).ok()?)
                        / to_f32(to_usize(
                            units.checked_sub(fewer).filter(|units| *units > 0)?,
                        ));
                    let gap = at.checked_sub(front.offset)?;
                    let gone = missing.checked_sub(to_usize(units))?;
                    Some(log_excess(gap, gone, front.expected_rate(rate)).abs())
                });
                let least = excess.fold(f32::MAX, f32::min);
                (least <= LOOSE).then_some((least, *ending))
            })
            .collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        near.truncate(MOST);
        near.into_iter().map(|(_, ending)| ending).collect()
    }

    /// Where on the medium the photograph ends at the latest.
    fn max_photograph_end(&self, front: &GapStart) -> u64 {
        /// How many times more bytes the units that are missing may have than those
        /// in the last rows in front of them: below a sky may lie a meadow.
        const BUSIER: f32 = 8.0;
        /// Bytes to a unit that any photograph may have.
        const LEAST_RATE: f32 = 16.0;

        let missing = to_f32(self.photograph.mcu_count() - front.mcu_index);
        let reach = missing * front.expected_rate(0.0).max(LEAST_RATE) * BUSIER;
        front.offset.saturating_add(floor_to_usize(reach) as u64)
    }

    /// The data in front of `ending`, as far back as it can be the photograph's, and
    /// where on the medium it lies.
    fn read_before_image_end(
        &mut self,
        front: &GapStart,
        ending: &ImageEnd<'_>,
    ) -> Option<(u64, Vec<u8>)> {
        let most = self.max_end_mcus(front);
        let (at, _) = ending.last_mcus(u32::try_from(most).ok()?);
        let sector = |at: u64| at - at % SECTOR_BYTES as u64;
        let start = sector(at).max(front.data_end.next_multiple_of(SECTOR_BYTES as u64));
        let range = ByteRange::new(
            ByteOffset::new(start),
            ending.end().checked_sub(start).filter(|len| *len > 0)?,
        );
        if self.taken.overlaps(range) {
            return None;
        }
        let bytes = self.read(&[range])?;
        self.cost.add_hypothesis(range.len);
        Some((start, bytes))
    }

    /// The most units that the end of the photograph can have. One is gone at least.
    fn max_end_mcus(&self, front: &GapStart) -> usize {
        self.photograph.mcu_count() - front.mcu_index - 1
    }

    /// The part of `ending` that is the end of the photograph, when one is by any of
    /// the `views` of its thumbnail, and that view.
    fn match_image_end<'g>(
        &mut self,
        head: &KnownParts,
        views: &[Predictor<'g>],
        ending: &ImageEnd<'_>,
    ) -> Option<(PlacedPart, Predictor<'g>)> {
        let (start, bytes) = self.read_before_image_end(&head.gap, ending)?;
        // What was erased or never written has no data, and none in front of it is
        // that of this ending.
        let sectors = bytes.as_chunks().0;
        let blank = sectors.iter().rposition(is_blank::<SECTOR_BYTES>);
        let written = blank.map_or(0, |last| (last + 1) * SECTOR_BYTES);
        let mut back = self.decode_tail(&head.gap, start, &bytes, written, true)?;
        let shown = views
            .iter()
            .filter_map(|guide| Some((self.match_as_last(guide, &back.mcus.samples)?, guide)));
        let (shown, guide) =
            shown.max_by(|one, other| one.0.evidence.total_cmp(&other.0.evidence))?;
        if shown.evidence < MIN_END_EVIDENCE {
            return None;
        }
        let values = self.fit_dc_values(&mut back.mcus, shown.level_shift)?;
        let at = self.find_own_start(head, &back, values, &shown)?;
        let mut back = self.decode_tail(&head.gap, start, &bytes, at, true)?;
        let off = self.match_as_last(guide, &back.mcus.samples)?.level_shift;
        let values = self.fit_dc_values(&mut back.mcus, off)?;
        let end = self.accept_end(&head.gap, back, values, shown.evidence)?;
        Some((end, *guide))
    }

    /// The byte of `back` from which on it is the photograph's, which its last units
    /// are by what they have `shown`. Its first unit goes on from `values`.
    ///
    /// More of it lies in front of those as a rule, and in front of that what was
    /// written over the rest. That can be data of another photograph, and then it
    /// decodes as well. Files are written in clusters, so the border is the end of one.
    /// At each the pixels tell whether the picture goes on there, and the evidence
    /// tells of the units behind it whose they are. It is where both together say most.
    ///
    /// `None` when the picture goes on there all the same. Then all of it is another one.
    fn find_own_start(
        &self,
        head: &KnownParts,
        back: &DecodedTail<'_>,
        values: DcValues,
        shown: &ThumbnailMatch,
    ) -> Option<usize> {
        /// What a window may tell against the photograph besides what a plain one does.
        /// Another shot of the scene tells less than that, and so goes on to where the
        /// beginning ends. Nothing lies between the two then.
        const SLACK: f32 = 0.4;

        let first = self.photograph.mcu_count().checked_sub(back.mcus.len())?;
        let raster = self.render_alone(head, back, first, values)?;
        let borders =
            PieceBoundary::find_all(self.photograph, back, &raster, self.photograph.mcu_count())?;
        let says = |index: usize| {
            let PieceBoundary {
                mcus_behind: own,
                discontinuity: torn,
                ..
            } = borders[index];
            shown.evidence_of_last(own)
                + SLACK * to_f32(own / WINDOW_MCUS)
                + torn / PICTURE_EVIDENCE_DIVISOR
        };
        let best = (0..borders.len()).max_by(|one, other| says(*one).total_cmp(&says(*other)))?;
        // In front of the first nothing decodes, or the picture is torn there. Nothing
        // marks any other.
        if best > 0 && PieceBoundary::is_seamless(&borders, best) {
            return None;
        }
        PieceBoundary::piece_start(&borders[best..])
    }

    /// The picture that `back` shows alone when it goes on from `values` and its first
    /// unit is `first` of the photograph, with grey in front of that.
    fn render_alone(
        &self,
        head: &KnownParts,
        back: &DecodedTail<'_>,
        first: usize,
        values: DcValues,
    ) -> Option<Raster> {
        let (header, data) = (
            self.photograph.header(),
            self.photograph.data_start_in_file(),
        );
        let known = head
            .bytes
            .get(..usize::try_from(data.byte_offset()).ok()?)?;
        back.render_alone(known, header, first, values)
    }

    /// What `looks` show when they are the last units of the photograph.
    fn match_as_last(&self, guide: &Predictor<'_>, looks: &[McuSample]) -> Option<ThumbnailMatch> {
        let first = self.photograph.mcu_count().checked_sub(looks.len())?;
        guide.match_from_end(looks, first)
    }

    /// The last units of `bytes`, which lie at `start` of the medium and end with an
    /// image when they say `is_end`: those behind the byte `at`, and no more than can be
    /// the photograph's.
    fn decode_tail<'b>(
        &mut self,
        front: &GapStart,
        start: u64,
        bytes: &'b [u8],
        at: usize,
        is_end: bool,
    ) -> Option<DecodedTail<'b>> {
        let header = self.photograph.header();
        let mut entered = DecodedTail::decode(header, start, bytes, at, is_end, self.scratch)?;
        let units = &mut entered.mcus;
        units.drop_first(units.len().saturating_sub(self.max_end_mcus(front)));
        Some(entered)
    }

    /// The end of the photograph that `back` is when its first unit goes on from
    /// `values`. `None` when the bytes and the units that are gone do not go together,
    /// or not as well as they have to for one that `tells` no more.
    fn accept_end(
        &self,
        front: &GapStart,
        back: DecodedTail<'_>,
        values: DcValues,
        tells: f32,
    ) -> Option<PlacedPart> {
        let (total, across) = (self.photograph.mcu_count(), self.photograph.mcus_per_row());
        let first = total.checked_sub(back.mcus.len())?;
        let missing = first.checked_sub(front.mcu_index)?;
        // By less than a row nobody can tell how many bytes a unit takes there.
        if missing == 0 || back.mcus.len() < across {
            return None;
        }
        let begins = back.start_on_medium()?;
        let gap = begins.checked_sub(front.offset)?;
        let rate = front.expected_rate(back.mcus.bytes_per_mcu_at_start(across)?);
        let excess = log_excess(gap, missing, rate);
        let most = MAX_EXCESS - MAX_EXCESS_REDUCTION * to_f32(missing) / to_f32(total);
        let is_enough = tells >= MIN_END_EVIDENCE + EVIDENCE_PER_SQUARED_EXCESS * excess * excess;
        if !is_enough || !(front.min_excess()..=most).contains(&excess) {
            return None;
        }

        let (range, bytes, skipped_bits) = own_bytes(&back)?;
        Some(PlacedPart {
            range,
            bytes,
            end: back.end_on_medium(),
            mcus: back.mcus,
            first_mcu: first,
            skipped_bits,
            dc_values: values,
        })
    }

    /// Leaves out the first of `units` that cannot be of one picture with the last ones.
    /// Returns the DC values from which the rest goes on when its levels are raised by
    /// `off`, or by as little more or less as takes no block out of what lies between
    /// black and white.
    ///
    /// Behind a marker the levels are those of the photograph, and it is the thumbnail
    /// that is off. `None` when it is by more than one of the same picture.
    fn fit_dc_values(&self, units: &mut DecodedMcus, off: Level) -> Option<DcValues> {
        /// By how many levels a thumbnail is off at the most.
        const MOST_OFF: f32 = 12.0;

        let header = self.photograph.header();
        if header.restart_interval() > 0 {
            let is_near = off.iter().all(|off| off.abs() <= MOST_OFF);
            return is_near.then(DcValues::default);
        }
        let (unfit, room) = header.dc_shift_range(&units.dc_ranges)?;
        units.drop_first(unfit);
        let mut values = units.start_position().dc_values();
        let raised = self.dc_values_of_shift(off);
        for ((value, raised), (least, most)) in values.iter_mut().zip(raised).zip(room) {
            *value = value.wrapping_add(raised.clamp(least, most));
        }
        Some(values)
    }

    /// The DC values that raise the levels of what goes on from them by `off`.
    fn dc_values_of_shift(&self, off: Level) -> DcValues {
        let mut values = DcValues::default();
        for (component, step) in self
            .photograph
            .header()
            .level_per_dc_step()
            .into_iter()
            .enumerate()
        {
            if step > 0.0 {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "a few thousand steps at the most"
                )]
                let value = (off[component] / step).round() as i32;
                values[component] = value;
            }
        }
        values
    }

    /// Whether the photograph can end with `end`. Their pixels can say that they are not of
    /// one picture.
    fn is_consistent_end(&mut self, head: &KnownParts, end: &PlacedPart) -> bool {
        let composed = self.compose_with(head, std::slice::from_ref(end));
        composed.is_some_and(|composed| self.first_discontinuous_part(&composed).is_none())
    }

    /// Adds the `parts` to those of `head`, but for those of which the pixels say that they are
    /// not of one picture with the ones beside them. The last ones are `counted` from the end
    /// and stay.
    fn add_consistent_parts(
        &mut self,
        head: &mut KnownParts,
        mut parts: Vec<PlacedPart>,
        counted: usize,
    ) {
        while !parts.is_empty() {
            let open = parts.len().saturating_sub(counted);
            let Some(composed) = self.compose_with(head, &parts) else {
                // Without them it was an image.
                parts.drain(..if open > 0 { open } else { parts.len() });
                continue;
            };
            let torn = self.first_discontinuous_part(&composed);
            let torn = torn.and_then(|torn| torn.checked_sub(head.parts.len()));
            let Some(torn) = torn.filter(|_| open > 0) else {
                head.first_piece_len = composed.first_part_len;
                break;
            };
            let is_less = |torn: usize| parts[torn - 1].mcus.len() < parts[torn].mcus.len();
            let other = torn > 0 && (torn >= open || is_less(torn));
            parts.remove(torn - usize::from(other));
        }
        head.parts.append(&mut parts);
        head.gap = head.gap_behind_last(self.photograph.mcus_per_row());
    }

    /// The first part of the photograph in `composed` of which the pixels say that it does
    /// not go on with what is in front of it. What is below a hole touches what is above it
    /// when less than a row is gone.
    fn first_discontinuous_part(&self, composed: &Composed) -> Option<usize> {
        let (total, across) = (self.photograph.mcu_count(), self.photograph.mcus_per_row());
        let missing = &composed.missing_mcus;
        let is_near = |gone: &Range<usize>| gone.len() < across;
        if !missing.iter().any(is_near) {
            return None;
        }
        let raster = Raster::decode(&composed.bytes, self.photograph.header());
        let raster = raster.map(|raster| raster.without_mcus(missing));
        let is_torn = |part: Range<usize>| {
            let raster = raster.as_ref();
            raster.is_none_or(|raster| raster.discontinuity(part) > MAX_DISCONTINUITY)
        };
        let ends = missing.iter().skip(1).map(|gone| gone.start);
        let mut holes = missing.iter().zip(ends.chain([total]));
        holes.position(|(gone, end)| is_near(gone) && is_torn(gone.end..end))
    }

    /// Makes the file of the photograph with `parts` behind those of `head`. `None` when it is
    /// no image.
    fn compose_with(&mut self, head: &KnownParts, parts: &[PlacedPart]) -> Option<Composed> {
        let parts = head.parts.iter().chain(parts);
        let known = head.extents.iter().copied();
        let extents: Vec<ByteRange> = known.chain(parts.clone().map(|part| part.range)).collect();
        let bytes = parts.clone().map(|part| part.bytes.as_slice());
        let data: Vec<&[u8]> = [head.bytes.as_slice()].into_iter().chain(bytes).collect();
        let first = u32::try_from(head.extents.len()).ok()?;
        let rests = (first..).zip(parts);
        let rests = rests.map(|(extent, part)| Some(part.at_extent(extent)?.resume_point));
        let rests: Vec<ResumePoint> = rests.collect::<Option<_>>()?;
        let composed = compose(None, &data.concat(), &extents, &rests, self.scratch)?;
        let is_image = composed.is_image(self.scratch, &mut self.cost);
        is_image.then_some(composed)
    }
}

/// Parts that lie less than a row apart, so that the units below the hole touch those above.
impl<R: Read + Seek> LayoutSearch<'_, R> {
    /// Adds to those of `head` the parts of the photograph that go on from the last of them,
    /// one after the other.
    fn extend_across_small_gaps(&mut self, head: &mut KnownParts, strays: &[OrphanRun]) {
        let across = self.photograph.mcus_per_row();
        let before = head.parts.len();
        while let Some(next) = self.next_touching_part(head, strays) {
            head.gap = next.gap_behind(across);
            head.parts.push(next);
        }
        // All behind one that is torn off was counted from there.
        while head.parts.len() > before {
            let torn = match self.compose_with(head, &[]) {
                Some(composed) => {
                    head.first_piece_len = composed.first_part_len;
                    self.first_discontinuous_part(&composed)
                }
                None => Some(before),
            };
            let Some(torn) = torn else { break };
            head.parts.truncate(torn.max(before));
            head.gap = head.gap_behind_last(across);
        }
    }

    /// The part of the photograph behind those of `head`: the first piece in the `strays` that
    /// goes on from the last of these.
    fn next_touching_part(
        &mut self,
        head: &KnownParts,
        strays: &[OrphanRun],
    ) -> Option<PlacedPart> {
        let front = head.gap;
        if front.mcu_index >= self.photograph.mcu_count() {
            return None;
        }
        let reach = front
            .offset
            .saturating_add(self.max_small_gap_bytes(front.bytes_per_mcu?));
        let until = self.max_photograph_end(&front);
        let first =
            strays.partition_point(|stray| stray.range.end_saturating().get() <= front.data_end);
        for stray in &strays[first..] {
            if stray.range.start.get() >= reach {
                break;
            }
            for piece in self.pieces_in_run(head, stray, until) {
                let place = self.place_behind_known(head, &piece);
                let part = place.and_then(|(first, off)| self.place_piece(piece, first, off));
                if part.is_some() {
                    return part;
                }
            }
        }
        None
    }

    /// The first unit of `piece` when it goes on from the last part of `head`, and by how much
    /// its levels are raised then. An image that ends with it has to have as many units as the
    /// photograph.
    fn place_behind_known(
        &self,
        head: &KnownParts,
        piece: &UnplacedPiece,
    ) -> Option<(usize, Level)> {
        let (above, raised) = match head.parts.last() {
            Some(last) => (&last.mcus, self.level_shift_of(last)),
            None => (&head.mcus, Level::default()),
        };
        let first = |gone: usize| head.gap.mcu_index + gone;
        let gap = piece.range.start.get().checked_sub(head.gap.offset)?;
        let (gone, off) = self.measure_small_gap(above, &piece.mcus, gap, |gone| {
            let behind = first(gone) + piece.mcus.len();
            let left = self.photograph.mcu_count().checked_sub(behind);
            let is_counted = left.is_some_and(|left| (left == 0) == piece.ends_image);
            is_counted && self.matches_restart_marker(piece, first(gone))
        })?;
        Some((first(gone), add_levels(raised, off)))
    }

    /// The `pieces`, each together with those that touch it. They are in the order of the
    /// medium, which is that of the photograph.
    fn chain_pieces(&self, pieces: Vec<UnplacedPiece>) -> Vec<PieceChain> {
        let across = self.photograph.mcus_per_row();
        let mut runs: Vec<PieceChain> = Vec::with_capacity(pieces.len());
        for piece in pieces {
            let place = runs.last().and_then(|run| self.place_in_chain(run, &piece));
            match (runs.last_mut(), place) {
                (Some(run), Some((behind, raised))) => run.add(piece, behind, raised, across),
                _ => runs.push(PieceChain::of(piece, across)),
            }
        }
        runs
    }

    /// How many units of `run` lie in front of `piece` when this goes on from the last one of
    /// that, and by how much its levels are raised then.
    fn place_in_chain(&self, run: &PieceChain, piece: &UnplacedPiece) -> Option<(usize, Level)> {
        let last = run.pieces.last()?;
        let units = &last.piece.mcus;
        // Only what a restart marker says of the two counts, and that is their distance.
        let unit = |gone: usize| to_usize(units.start_position().mcu_index()) + units.len() + gone;
        let gap = piece.range.start.get().saturating_sub(run.end);
        let (gone, off) = self.measure_small_gap(units, &piece.mcus, gap, |gone| {
            let behind = run.mcu_count + gone + piece.mcus.len();
            behind < self.photograph.mcu_count() && self.matches_restart_marker(piece, unit(gone))
        })?;
        Some((run.mcu_count + gone, add_levels(last.level_shift, off)))
    }

    /// The first unit of `run` when `below` goes on from the last piece of it, behind the
    /// `known` ones, and by how much the levels of its first piece are raised then.
    fn place_chain_before(
        &self,
        run: &PieceChain,
        below: &PlacedPart,
        known: usize,
    ) -> Option<(usize, Level)> {
        let last = run.pieces.last()?;
        let first = |gone: usize| {
            let first = below.first_mcu.checked_sub(gone + run.mcu_count);
            first.filter(|first| *first > known)
        };
        let gap = below.range.start.get().checked_sub(run.end)?;
        let (gone, off) = self.measure_small_gap(&last.piece.mcus, &below.mcus, gap, |gone| {
            first(gone).is_some_and(|first| {
                self.matches_restart_marker(&last.piece, first + last.first_mcu)
            })
        })?;
        let less = add_levels(last.level_shift, off).map(|off| -off);
        Some((first(gone)?, add_levels(self.level_shift_of(below), less)))
    }

    /// The parts of the photograph that the pieces of `run` are when its first unit is `first`
    /// and the levels of its first piece are raised by `off`.
    fn place_chain(&self, run: PieceChain, first: usize, off: Level) -> Vec<PlacedPart> {
        let parts = run.pieces.into_iter().filter_map(|linked| {
            let ChainedPiece {
                piece,
                first_mcu: behind,
                level_shift: raised,
            } = linked;
            self.place_piece(piece, first + behind, add_levels(off, raised))
        });
        parts.collect()
    }

    /// How many units are gone between those `above` and those `below`, fewer than a row, and
    /// by how much the levels of the second are raised to go on from those of the first. So
    /// many bytes lie in the `gap`, and only some numbers are `open`. `None` when the lines at
    /// which the two touch do not say it.
    ///
    /// Of 1,544 holes of less than a row 1,414 were told to the unit, three by up to two
    /// units off and three by more.
    fn measure_small_gap(
        &self,
        above: &DecodedMcus,
        below: &DecodedMcus,
        gap: u64,
        is_open: impl Fn(usize) -> bool,
    ) -> Option<(usize, Level)> {
        /// How much the lines have to tell, and how much more than for any other number.
        const LEAST: f32 = 5.0;
        const LEAD: f32 = 5.0;

        let across = self.photograph.mcus_per_row();
        let rates = (
            above.bytes_per_mcu_at_end(across),
            below.bytes_per_mcu_at_start(across),
        );
        let rate = rates.0?.midpoint(rates.1?);
        let is_near = |gone: &usize| {
            (MIN_EXCESS..=MAX_EXCESS).contains(&log_excess(gap, *gone, rate)) && is_open(*gone)
        };
        // When a row or more is gone, only the bytes say so.
        let further = (across..2 * across).filter(is_near);
        let further = further.map(|gone| gap_size_likelihood(gap, gone, rates));
        let mut second = further.fold(f32::MIN, f32::max);
        let mut best: Option<(f32, usize, f32, Level)> = None;
        for gone in (1..across).filter(is_near) {
            let Some((tells, off)) =
                continuation_evidence(&above.samples, &below.samples, across, gone)
            else {
                continue;
            };
            let all = tells + gap_size_likelihood(gap, gone, rates);
            match best {
                Some((most, ..)) if most >= all => second = second.max(all),
                _ => {
                    second = best.map_or(second, |(most, ..)| second.max(most));
                    best = Some((all, gone, tells, off));
                }
            }
        }
        let (all, gone, tells, off) = best?;
        (tells >= LEAST && all >= second + LEAD).then_some((gone, off))
    }

    /// The most bytes that less than a row takes where one unit takes so many.
    fn max_small_gap_bytes(&self, rate: f32) -> u64 {
        floor_to_usize(to_f32(self.photograph.mcus_per_row()) * rate * MAX_EXCESS.exp()) as u64
    }

    /// By how much the levels of `part` are raised to be those of the photograph.
    fn level_shift_of(&self, part: &PlacedPart) -> Level {
        let steps = self.photograph.header().level_per_dc_step();
        let from = part.mcus.start_position().dc_values();
        std::array::from_fn(|component| {
            let raised = part.dc_values[component].wrapping_sub(from[component]);
            #[expect(
                clippy::cast_precision_loss,
                reason = "a few thousand steps at the most"
            )]
            let raised = raised as f32;
            raised * steps[component]
        })
    }
}

/// What lies between two holes.
impl<R: Read + Seek> LayoutSearch<'_, R> {
    /// The parts of the photograph between those of `head` and those `behind`, which are the
    /// `runs` that the thumbnail shows by the one of its `views` that shows most.
    ///
    /// Each lies behind the one in front of it, on the medium and in the picture. The
    /// thumbnail can lie a little too low or too high over all of them, and then does so over
    /// the parts of which it is known where they belong.
    fn place_between(
        &self,
        head: &KnownParts,
        views: &[Predictor<'_>],
        behind: &[PlacedPart],
        runs: Vec<PieceChain>,
    ) -> Vec<PlacedPart> {
        let end = behind.first();
        let last = end.map_or(self.photograph.mcu_count(), |end| end.first_mcu);
        let mut known = vec![(0, window_levels(&head.mcus.samples))];
        let parts = head.parts.iter().chain(behind);
        known.extend(parts.map(|part| (part.first_mcu, window_levels(&part.mcus.samples))));
        let views = views.iter().filter(|_| !runs.is_empty());
        let views = views.filter_map(|guide| {
            let mut view = guide.prediction_map()?;
            let places_in = |view: &PredictionMap| -> Vec<Placements> {
                let places = runs.iter();
                let places =
                    places.map(|run| self.find_placements(&head.gap, guide, view, last, run));
                places.map(Option::unwrap_or_default).collect()
            };
            let mut places = places_in(&view);
            let found: Vec<(&PieceChain, &Placements)> = runs.iter().zip(&places).collect();
            let aside = self.horizontal_shift(&view, &known, &found);
            if aside != 0 {
                view = view.shifted_left(aside);
                places = places_in(&view);
            }
            let tells: f32 = places.iter().map(|places| places.evidence).sum();
            (tells > 0.0).then_some((tells, view, places))
        });
        let most = views.max_by(|one, other| one.0.total_cmp(&other.0));
        let Some((_, view, places)) = most else {
            return Vec::new();
        };

        let known = known.iter().flat_map(|(first, levels)| {
            let bands = self.evidence_bands(&view, levels, *first, 1);
            bands.into_iter().flatten()
        });
        let known: Vec<RowBand> = known.collect();
        let found: Vec<(&PieceChain, &Placements)> = runs.iter().zip(&places).collect();
        let laid = self.most_likely_layout(&head.gap, end, &known, &found);
        let parts = runs.into_iter().zip(laid).filter_map(|(run, laid)| {
            let (first, lie) = laid?;
            let off = self.level_shift_by_thumbnail(&view, lie, &run, first)?;
            Some(self.place_chain(run, first, off))
        });
        parts.flatten().collect()
    }

    /// By how many units the thumbnail shows the picture too far to the right in this `view`.
    ///
    /// That is what the parts say of which it is `known` where they are, and the runs that
    /// were `found`, whose pixels say in which column they begin.
    fn horizontal_shift(
        &self,
        view: &PredictionMap,
        known: &[(usize, Vec<Level>)],
        found: &[(&PieceChain, &Placements)],
    ) -> isize {
        /// The most. That is a pixel of the thumbnail, or two.
        const ASIDE: isize = 2;

        let across = self.photograph.mcus_per_row();
        let best = found.iter().filter_map(|(run, places)| {
            let best = |one: &&Placement, other: &&Placement| {
                one.best_evidence().total_cmp(&other.best_evidence())
            };
            Some((*run, places.all.iter().max_by(best)?.first_mcu))
        });
        let best: Vec<(&PieceChain, usize)> = best.collect();
        let ways = (-ASIDE..=ASIDE).map(|aside| {
            let moved = view.shifted_left(aside);
            let shown = |levels: &[Level], first: usize| -> f32 {
                let bands = self
                    .evidence_bands(&moved, levels, first, 1)
                    .into_iter()
                    .flatten();
                bands
                    .map(|band| band.evidence_by_shift.into_iter().fold(f32::MIN, f32::max))
                    .sum()
            };
            let of_known = known.iter().map(|(first, levels)| shown(levels, *first));
            let of_found = best.iter().map(|(run, first)| {
                let near = (-ASIDE..=ASIDE).filter_map(|off| first.checked_add_signed(off));
                let ways = near.map(|first| {
                    let pieces = run.pieces.iter();
                    let shown =
                        pieces.map(|of| shown(&of.piece.window_levels, first + of.first_mcu));
                    shown.sum::<f32>() + run.column_score(first, across)
                });
                ways.fold(f32::MIN, f32::max)
            });
            (of_known.chain(of_found).sum::<f32>(), aside)
        });
        let most = ways.max_by(|one, other| {
            let less = other.1.abs().cmp(&one.1.abs());
            one.0.total_cmp(&other.0).then(less)
        });
        most.map_or(0, |(_, aside)| aside)
    }

    /// The pieces in those of the `strays` that lie between the parts of `head` and the `end`
    /// of the photograph, or the furthest place that this can have. They are in the order of
    /// the medium.
    fn find_pieces(
        &mut self,
        head: &KnownParts,
        end: Option<&PlacedPart>,
        strays: &[OrphanRun],
    ) -> Vec<UnplacedPiece> {
        let front = &head.gap;
        let until = end.map_or_else(
            || self.max_photograph_end(front),
            |end| end.range.start.get(),
        );
        let is_behind = |stray: &OrphanRun| stray.range.end_saturating().get() <= front.data_end;
        let near = strays[strays.partition_point(is_behind)..].iter();
        let near = near.take_while(|stray| stray.range.start.get() < until);
        let mut pieces = Vec::new();
        for stray in near {
            pieces.extend(self.pieces_in_run(head, stray, until));
        }
        pieces
    }

    /// The pieces in what `stray` has behind the parts of `head` and in front of the byte
    /// `until` of the medium.
    fn pieces_in_run(
        &mut self,
        head: &KnownParts,
        stray: &OrphanRun,
        until: u64,
    ) -> Vec<UnplacedPiece> {
        if to_usize(stray.mcus) < MIN_ROWS * self.photograph.mcus_per_row() {
            return Vec::new();
        }
        let Range { start, end } = stray.range.into();
        let mut pieces = pieces_backwards(
            self,
            start.max(head.gap.data_end)..end.min(until),
            stray.ends_image && end <= until,
            self.photograph.grids(),
            Self::read_range,
            |search, start, bytes, is_end| search.last_piece_in(head, start, bytes, is_end),
        );
        pieces.reverse();
        pieces
    }

    /// The bytes of the medium in `range`, to look for pieces in them.
    fn read_range(&mut self, range: Range<u64>) -> Option<Vec<u8>> {
        let length = range.end.checked_sub(range.start)?;
        self.cost.add_hypothesis(length);
        self.read(&[ByteRange::new(ByteOffset::new(range.start), length)])
    }

    /// Where the last piece in `bytes` begins, which lie at `start` of the medium and end with
    /// an image when they say `is_end`, and that piece. `None` when none of them is of a
    /// picture as wide.
    fn last_piece_in(
        &mut self,
        head: &KnownParts,
        start: u64,
        bytes: &[u8],
        is_end: bool,
    ) -> Option<(u64, Option<UnplacedPiece>)> {
        let header = self.photograph.header();
        let back = DecodedTail::decode(header, start, bytes, 0, is_end, self.scratch)?;
        let across = self.photograph.mcus_per_row();
        let too_many = back.mcus.len().saturating_sub(self.max_end_mcus(&head.gap));
        let (shown, _) = find_picture(&back.mcus.samples[too_many..], across);
        if shown.is_empty() {
            return None;
        }
        let begin_of = |unit: usize| start + back.offset_of_mcu(too_many + unit) as u64;
        if too_many + shown.end < back.mcus.len() {
            return Some((begin_of(shown.end), None));
        }
        if shown.len() < MIN_ROWS * across {
            return Some((begin_of(shown.start), None));
        }
        let first = shown.start.saturating_sub(2 * EDGE_WINDOW_MCUS);
        let piece = self.cut_out_piece(head, &back, too_many + first, is_end);
        Some(piece.unwrap_or((begin_of(first), None)))
    }

    /// The same of `back`, whose last units are the piece, none in front of the `first`.
    fn cut_out_piece(
        &mut self,
        head: &KnownParts,
        back: &DecodedTail<'_>,
        first: usize,
        is_end: bool,
    ) -> Option<(u64, Option<UnplacedPiece>)> {
        let photograph = self.photograph;
        let (header, across) = (photograph.header(), photograph.mcus_per_row());
        let mut fit = back.clone();
        fit.mcus.drop_first(first);
        let shown = fit.mcus.len();
        let values = starting_dc_values(header, &mut fit.mcus)?;
        // Whatever it is that they begin with, the rows of a picture lie as far apart.
        let first = if header.restart_interval() > 0 {
            to_usize(fit.mcus.start_position().mcu_index())
        } else {
            across.min(photograph.mcu_count() - fit.mcus.len())
        };
        let drawn = self.render_alone(head, &fit, first, values)?;
        let end = first + fit.mcus.len();
        let mut borders = PieceBoundary::find_all(photograph, &fit, &drawn, end)?;
        let is_silent = |border: &PieceBoundary| border.lacks_row_evidence(photograph, &fit.mcus);
        if let Some(last) = borders.iter().rposition(is_silent) {
            borders.drain(..last);
        }
        let (begins, mut piece) =
            PieceBoundary::decode_piece(&borders, header, &fit, is_end, self.scratch)?;
        // A picture that goes on and has more contrast than there is between black and white
        // is another photograph's, written with finer steps.
        if fit.mcus.len() < shown
            && let Some(begins) = PieceBoundary::picture_start(photograph, back, piece.mcus.len())
        {
            return Some((begins, None));
        }
        starting_dc_values(header, &mut piece.mcus)?;
        if piece.mcus.len() < MIN_ROWS * across {
            return Some((begins, None));
        }
        let (range, bytes, skipped_bits) = own_bytes(&piece)?;
        let piece = UnplacedPiece {
            range,
            bytes,
            end: piece.end_on_medium(),
            skipped_bits,
            ends_image: is_end,
            window_levels: window_levels(&piece.mcus.samples),
            column_scores: drawn.column_scores(piece.mcus.len(), end),
            bytes_per_mcu: piece.mcus.bytes_per_mcu_at_start(across)?,
            mcus: piece.mcus,
        };
        Some((begins, Some(piece)))
    }

    /// Where in the picture `run` can lie, in front of unit `last`, by what the `guide` says,
    /// of which this is the `view`. `None` when that shows it in none of these places.
    fn find_placements(
        &self,
        front: &GapStart,
        guide: &Predictor<'_>,
        view: &PredictionMap,
        last: usize,
        run: &PieceChain,
    ) -> Option<Placements> {
        /// Columns of units of which every row is looked at. Of 1,011 pieces the first one lay
        /// in the best for 95 in 100, and in the second best for nearly all others.
        const COLUMNS: usize = 4;
        /// Windows of the longest piece that the columns are judged by.
        const WINDOWS: usize = 128;
        /// Places that are asked how much the thumbnail tells there.
        const ASKED: usize = 20;
        const NOWHERE: f32 = -1.0e9;

        let (known, across) = (front.mcu_index, self.photograph.mcus_per_row());
        let gap = run.start.checked_sub(front.offset)?;
        let gap =
            to_f32(usize::try_from(gap).ok()?) / front.expected_rate(run.bytes_per_mcu.0).max(1.0);
        let from = known + 1 + floor_to_usize(gap * (-MAX_EXCESS).exp());
        let until = known + floor_to_usize(gap * (-front.min_excess()).exp()) + 2 * across;
        // Something is gone behind it, or it is the end of the photograph.
        let behind_all = last.checked_sub(run.mcu_count)?;
        let (from, until) = if run.ends_image {
            (from.max(behind_all), until.min(behind_all + 1))
        } else {
            (from, until.min(behind_all))
        };

        let ChainedPiece {
            piece,
            first_mcu: behind,
            ..
        } = run.longest()?;
        let every = piece.window_levels.len().div_ceil(WINDOWS).max(1);
        let few: Vec<Level> = piece.window_levels.iter().copied().step_by(every).collect();
        let mut shown = vec![NOWHERE; across];
        for first in from..until {
            let best = &mut shown[first % across];
            let fit = view.fit(&few, every * WINDOW_MCUS, first + behind);
            *best = best.max(fit.map_or(NOWHERE, |(fits, _)| fits * to_f32(every)));
        }
        // The first place in each, and what speaks for it.
        let columns = (from..until).take(across);
        let columns = columns.map(|first| {
            (
                shown[first % across] + run.column_score(first, across),
                first,
            )
        });
        let is_place = |first: &usize| self.matches_restart_marker(piece, *first + behind);
        let places_in = |first: usize| (first..until).step_by(across);
        let columns = columns.filter(|(_, first)| places_in(*first).any(|first| is_place(&first)));
        let mut columns: Vec<(f32, usize)> = columns.collect();
        columns.sort_by(|one, other| other.0.total_cmp(&one.0));
        columns.truncate(COLUMNS);

        let mut all: Vec<Placement> = Vec::new();
        for (_, first) in columns {
            let rows = places_in(first).len();
            let pieces = run.pieces.iter();
            let bands = pieces.map(|of| {
                self.evidence_bands(view, &of.piece.window_levels, first + of.first_mcu, rows)
            });
            let bands: Vec<Vec<Vec<RowBand>>> = bands.collect();
            let places = places_in(first).enumerate();
            let places = places.filter(|(_, first)| is_place(first));
            all.extend(places.filter_map(|(row, first)| {
                let bands = bands.iter().map(|bands| bands.get(row).cloned());
                let bands: Vec<Vec<RowBand>> = bands.collect::<Option<_>>()?;
                Some(Placement {
                    first_mcu: first,
                    column_score: run.column_score(first, across),
                    bands: bands.concat(),
                })
            }));
        }
        all.sort_by(|one, other| {
            other
                .unshifted_evidence()
                .total_cmp(&one.unshifted_evidence())
        });
        let mut tells = all.iter().take(ASKED).filter_map(|place| {
            let shown = run.pieces.iter().map(|of| {
                let looks = &of.piece.mcus.samples;
                let shown = guide.match_from_end(looks, place.first_mcu + of.first_mcu)?;
                Some(shown.evidence)
            });
            shown.sum::<Option<f32>>()
        });
        // The end of a photograph has one place in it. This has the best of many, and so has to
        // tell more by as much as says which.
        let needed = MIN_END_EVIDENCE + to_f32(all.len()).ln();
        let tells = tells.find(|tells| *tells >= needed)?;

        // A thumbnail can show a picture badly and yet show nothing else as well.
        let best = all
            .iter()
            .map(Placement::best_evidence)
            .fold(NOWHERE, f32::max);
        for place in &mut all {
            place.column_score -= best;
        }
        all.retain(|place| place.best_evidence() > -UNPLACED_PENALTY * PICTURE_EVIDENCE_DIVISOR);
        Some(Placements {
            evidence: tells,
            all,
        })
    }

    /// Whether `piece` can begin with unit `first` by what its data says of that. Nothing
    /// does but a restart marker, whose eight numbers go round.
    fn matches_restart_marker(&self, piece: &UnplacedPiece, first: usize) -> bool {
        let round = 8 * usize::from(self.photograph.header().restart_interval());
        round == 0 || first % round == to_usize(piece.mcus.start_position().mcu_index()) % round
    }

    /// How well `view` shows some data whose windows have these `levels`, a few rows at a time,
    /// for each of so many `rows` that its first unit can lie in: that of unit `first`, and
    /// those below.
    fn evidence_bands(
        &self,
        view: &PredictionMap,
        levels: &[Level],
        first: usize,
        rows: usize,
    ) -> Vec<Vec<RowBand>> {
        /// Rows of units in a band: so few that the thumbnail lies the same over all of them, and
        /// enough to say how.
        const HEIGHT: usize = 8;

        let across = self.photograph.mcus_per_row();
        let in_a_band = (HEIGHT * across / WINDOW_MCUS).max(1);
        let many = (levels.len() / in_a_band).max(1);
        let mut places: Vec<Vec<RowBand>> = Vec::new();
        places.resize_with(rows, Vec::new);
        for band in 0..many {
            let (from, until) = (band * in_a_band, (band + 1) * in_a_band);
            let is_last = band + 1 == many;
            let levels = &levels[from..if is_last { levels.len() } else { until }];
            let first = first + from * WINDOW_MCUS;
            let told: Vec<Option<f32>> = (0..rows + 2 * MAX_ROW_SHIFT)
                .map(|row| {
                    let first = (first + row * across).checked_sub(MAX_ROW_SHIFT * across)?;
                    Some(view.fit(levels, WINDOW_MCUS, first)?.0)
                })
                .collect();
            let inside = told.iter().position(Option::is_some);
            let inside = inside.zip(told.iter().rposition(Option::is_some));
            let Some((from, until)) = inside else {
                return Vec::new();
            };
            let middle = first + levels.len() * WINDOW_MCUS / 2;
            for (row, place) in places.iter_mut().enumerate() {
                // Where that leads out of the picture it is as well as in the last row that
                // does not.
                let at = |off: usize| told[(row + off).clamp(from, until)].unwrap_or_default();
                place.push(RowBand {
                    vertical_position: self.vertical_position(middle + row * across),
                    evidence_by_shift: std::array::from_fn(at),
                });
            }
        }
        places
    }

    /// Where in the picture `unit` lies: nought at the top, and one at the bottom.
    fn vertical_position(&self, unit: usize) -> f32 {
        to_f32(unit) / to_f32(self.photograph.mcu_count())
    }

    /// The first unit of each of the runs that were `found`, and how the thumbnail lies over
    /// the picture when it is that, which the parts that are `known` say too. `None` for one
    /// that has no place, behind those in front of it and in front of the `end`, that is
    /// likelier than all others together.
    ///
    /// Of 709 places in the picture 94 in 100 were the right one to the unit, and most others
    /// lay a row away. Of 17 that were less likely than that four were right.
    fn most_likely_layout(
        &self,
        front: &GapStart,
        end: Option<&PlacedPart>,
        known: &[RowBand],
        found: &[(&PieceChain, &Placements)],
    ) -> Vec<Option<(usize, ThumbnailAlignment)>> {
        let (total, across) = (self.photograph.mcu_count(), self.photograph.mcus_per_row());
        let mut ways: Vec<(f32, ThumbnailAlignment, Vec<Option<usize>>)> = Vec::new();
        for lie in ThumbnailAlignment::all() {
            let mut told =
                lie.log_prior(total / across) + lie.evidence(known) / PICTURE_EVIDENCE_DIVISOR;
            let mut front = (front.mcu_index, front.offset, front.bytes_per_mcu);
            let mut firsts = Vec::new();
            // What lies behind the last one that has a place and has none itself.
            let mut skipped = (0, 0);
            for (run, places) in found {
                let (behind, at, rate) = front;
                let rates = (rate, Some(run.bytes_per_mcu.0));
                let gap = run.start.saturating_sub(at);
                let open = places.all.iter().filter(|place| place.first_mcu > behind);
                let told_of = open.map(|place| {
                    let shown = lie.evidence(&place.bands) + place.column_score;
                    let by_bytes =
                        gap_size_likelihood_around(gap, place.first_mcu - behind, rates, skipped);
                    (shown / PICTURE_EVIDENCE_DIVISOR + by_bytes, place.first_mcu)
                });
                let first = told_of
                    .max_by(|one, other| one.0.total_cmp(&other.0))
                    .filter(|(told, _)| *told > -UNPLACED_PENALTY);
                told += first.map_or(-UNPLACED_PENALTY, |(told, _)| told);
                if let Some((_, first)) = first {
                    front = (first + run.mcu_count, run.end, run.bytes_per_mcu.1);
                    skipped = (0, 0);
                } else {
                    skipped.0 += run.end - run.start;
                    skipped.1 += run.mcu_count;
                }
                firsts.push(first.map(|(_, first)| first));
            }
            if let Some(end) = end {
                let (behind, at, rate) = front;
                let gap = end.range.start.get().saturating_sub(at);
                let rates = (rate, end.mcus.bytes_per_mcu_at_start(across));
                told += gap_size_likelihood_around(gap, end.first_mcu - behind, rates, skipped);
            }
            ways.push((told, lie, firsts));
        }
        // The best ways for two rows can say nearly the same. So it is what all of them say
        // together, each as likely as it is.
        ways.sort_by(|one, other| other.0.total_cmp(&one.0));
        let most = ways.first().map_or(0.0, |(told, ..)| *told);
        let likely: Vec<f32> = ways.iter().map(|(told, ..)| (told - most).exp()).collect();
        let half = likely.iter().sum::<f32>() / 2.0;
        let places = (0..found.len()).map(|run| {
            let mut places: BTreeMap<usize, (f32, ThumbnailAlignment)> = BTreeMap::new();
            for (likely, (_, lie, firsts)) in likely.iter().zip(&ways) {
                if let Some(first) = firsts[run] {
                    places.entry(first).or_insert((0.0, *lie)).0 += likely;
                }
            }
            let place = places.into_iter().find(|(_, (likely, _))| *likely > half);
            place.map(|(first, (_, lie))| (first, lie))
        });
        places.collect()
    }

    /// By how much the levels of the first piece of `run` are raised when that begins with unit
    /// `first`, for the longest to be as bright as the `view` of the thumbnail shows it that
    /// lies so.
    fn level_shift_by_thumbnail(
        &self,
        view: &PredictionMap,
        lie: ThumbnailAlignment,
        run: &PieceChain,
        first: usize,
    ) -> Option<Level> {
        let across = self.photograph.mcus_per_row();
        let longest = run.longest()?;
        let (piece, first) = (&longest.piece, first + longest.first_mcu);
        let row = lie.row_shift_at(self.vertical_position(first + piece.mcus.len() / 2))
            + to_f32(MAX_ROW_SHIFT);
        let shown_at =
            (first + floor_to_usize(row.round()) * across).checked_sub(MAX_ROW_SHIFT * across);
        let (_, off) = shown_at
            .and_then(|at| view.fit(&piece.window_levels, WINDOW_MCUS, at))
            .or_else(|| view.fit(&piece.window_levels, WINDOW_MCUS, first))?;
        Some(add_levels(off, longest.level_shift.map(|raised| -raised)))
    }

    /// The part of the photograph that `piece` is when its first unit is `first` and its levels
    /// are raised by `off`.
    fn place_piece(&self, piece: UnplacedPiece, first: usize, off: Level) -> Option<PlacedPart> {
        let UnplacedPiece {
            range,
            bytes,
            mcus: mut units,
            end,
            skipped_bits,
            ..
        } = piece;
        let held = units.len();
        let values = self.fit_dc_values(&mut units, off)?;
        (units.len() == held).then_some(PlacedPart {
            range,
            bytes,
            mcus: units,
            end,
            first_mcu: first,
            skipped_bits,
            dc_values: values,
        })
    }
}

impl PieceChain {
    /// One of a single `piece`, in a picture with so many units `across`.
    fn of(piece: UnplacedPiece, across: usize) -> Self {
        Self {
            mcu_count: piece.mcus.len(),
            start: piece.range.start.get(),
            end: piece.end,
            ends_image: piece.ends_image,
            bytes_per_mcu: (piece.bytes_per_mcu, piece.mcus.bytes_per_mcu_at_end(across)),
            pieces: vec![ChainedPiece {
                piece,
                first_mcu: 0,
                level_shift: Level::default(),
            }],
        }
    }

    /// Adds `piece` at its end, with so many units in front of it.
    fn add(&mut self, piece: UnplacedPiece, behind: usize, raised: Level, across: usize) {
        self.ends_image = piece.ends_image;
        self.mcu_count = behind + piece.mcus.len();
        self.end = piece.end;
        self.bytes_per_mcu.1 = piece.mcus.bytes_per_mcu_at_end(across);
        self.pieces.push(ChainedPiece {
            piece,
            first_mcu: behind,
            level_shift: raised,
        });
    }

    fn longest(&self) -> Option<&ChainedPiece> {
        (self.pieces.iter()).max_by_key(|linked| linked.piece.mcus.len())
    }

    /// How much the pixels of its pieces speak for `first` to be its first unit.
    fn column_score(&self, first: usize, across: usize) -> f32 {
        let pieces = self.pieces.iter();
        let seams = pieces.map(|of| of.piece.column_scores[(first + of.first_mcu) % across]);
        seams.sum()
    }
}

impl KnownParts {
    /// Where the last of its parts ends, in a picture with so many units `across`.
    fn gap_behind_last(&self, across: usize) -> GapStart {
        self.parts
            .last()
            .map_or(self.first_gap, |last| last.gap_behind(across))
    }
}

impl PlacedPart {
    /// It as the part of a photograph that begins with the extent of that number.
    fn at_extent(&self, extent: u32) -> Option<Part> {
        Some(Part {
            range: self.range,
            resume_point: ResumePoint {
                extent,
                mcu_index: u32::try_from(self.first_mcu).ok()?,
                skipped_bits: self.skipped_bits,
                dc_values: self.dc_values,
            },
            mcus: u32::try_from(self.mcus.len()).ok()?,
        })
    }

    /// Where it ends, in a picture with so many units `across`.
    fn gap_behind(&self, across: usize) -> GapStart {
        GapStart {
            mcu_index: self.first_mcu + self.mcus.len(),
            offset: self.end,
            data_end: self.range.end_saturating().get(),
            bytes_per_mcu: self.mcus.bytes_per_mcu_at_end(across),
        }
    }
}

impl Placement {
    /// What everything together says for it when the thumbnail lies as its picture does.
    fn unshifted_evidence(&self) -> f32 {
        self.column_score
            + self
                .bands
                .iter()
                .map(|band| band.evidence_by_shift[MAX_ROW_SHIFT])
                .sum::<f32>()
    }

    /// The most that it says for it when that lies a little too low or too high.
    fn best_evidence(&self) -> f32 {
        let by_row = |row: usize| -> f32 {
            self.bands
                .iter()
                .map(|band| band.evidence_by_shift[row])
                .sum()
        };
        self.column_score + (0..ROW_SHIFTS).map(by_row).fold(f32::MIN, f32::max)
    }
}

impl ThumbnailAlignment {
    /// All that are asked about: in steps of a quarter of a row, as far as there is a row
    /// beside it.
    fn all() -> impl Iterator<Item = Self> {
        /// A band says it to a tenth of a row.
        const STEPS: usize = 4;

        let most = MAX_ROW_SHIFT - 1;
        let steps =
            move || (0..=2 * most * STEPS).map(move |at| to_f32(at) / to_f32(STEPS) - to_f32(most));
        steps().flat_map(move |top| steps().map(move |bottom| Self { top, bottom }))
    }

    /// How usual it is for a picture that has so many `rows`, as a logarithm.
    ///
    /// In the middle a thumbnail is off by a part of one of its pixels, whichever of those of
    /// the picture it was made from. From there up and down it is off by nothing as a rule,
    /// and by a hundredth of the height when it shows a little more than the picture does.
    fn log_prior(self, rows: usize) -> f32 {
        /// Rows of pixels in a thumbnail. The rule for the files of cameras demands 160 by 120.
        const PIXELS: f32 = 120.0;
        const MIDDLE: f32 = 0.3;
        const BENT: f32 = 0.3;

        let pixel = to_f32(rows) / PIXELS;
        let middle = self.row_shift_at(0.5) / (MIDDLE * pixel);
        let bent = (self.bottom - self.top) / (BENT * pixel);
        -0.5 * middle * middle - (1.0 + bent * bent).ln()
    }

    /// The row at the place `down` in the picture.
    fn row_shift_at(self, down: f32) -> f32 {
        self.top + (self.bottom - self.top) * down
    }

    /// How well the thumbnail shows all of `bands` when it lies so. Between whole rows that
    /// is on the parabola through the three that are nearest.
    fn evidence(self, bands: &[RowBand]) -> f32 {
        let of = |band: &RowBand| {
            let row = self.row_shift_at(band.vertical_position) + to_f32(MAX_ROW_SHIFT);
            let middle = floor_to_usize(row.round()).clamp(1, ROW_SHIFTS - 2);
            let (off, here) = (row - to_f32(middle), band.evidence_by_shift[middle]);
            let (above, below) = (
                band.evidence_by_shift[middle - 1] - here,
                band.evidence_by_shift[middle + 1] - here,
            );
            here + 0.5 * off * (below - above) + 0.5 * off * off * (above + below)
        };
        bands.iter().map(of).sum()
    }
}

/// Two levels added up.
fn add_levels(one: Level, other: Level) -> Level {
    std::array::from_fn(|component| one[component] + other[component])
}

/// The bytes from the first unit of `back` on: where they lie on the medium, themselves, and
/// how many bits of the first are another unit's.
fn own_bytes(back: &DecodedTail<'_>) -> Option<(ByteRange, Vec<u8>, u8)> {
    let (at, skipped_bits) = back.first_byte()?;
    let bytes = back.bytes.get(at..)?.to_vec();
    let start = ByteOffset::new(back.start + at as u64);
    Some((
        ByteRange::new(start, bytes.len() as u64),
        bytes,
        skipped_bits,
    ))
}

/// How likely it is that so many `bytes` are gone with `units` when what lies on both sides of
/// these has so many bytes to a unit: the logarithm of a Student's t with four degrees of
/// freedom.
fn gap_size_likelihood(bytes: u64, units: usize, rates: RatesAroundGap) -> f32 {
    let (rate, usual) = expected_rate(rates);
    let off = log_excess(bytes, units, rate) / usual;
    -2.5 * (1.0 + off * off / 4.0).ln()
}

/// The same when so many of the bytes and of the units are `skipped`: data that has no place
/// and may be the photograph's for all that. Then only the others are to be guessed.
fn gap_size_likelihood_around(
    bytes: u64,
    units: usize,
    rates: RatesAroundGap,
    skipped: (u64, usize),
) -> f32 {
    let (taken, held) = skipped;
    let all = gap_size_likelihood(bytes, units, rates);
    if held == 0 {
        return all;
    }
    let others = units.checked_sub(held).filter(|others| *others > 0);
    let around = others.map_or(0.0, |others| {
        // Fewer units are as many times surer.
        let surer = to_f32(units) / to_f32(others);
        gap_size_likelihood(bytes.saturating_sub(taken), others, rates).exp() * surer
    });
    (all.exp().midpoint(around)).ln()
}

/// Bytes to a unit in the last rows in front of a hole, and in the first ones behind it.
type RatesAroundGap = (Option<f32>, Option<f32>);

/// Bytes to a unit in the hole, and by how much they are usually off from that, as a logarithm.
fn expected_rate(rates: RatesAroundGap) -> (f32, f32) {
    /// By how much they are when both sides have as many, and by what share of the logarithm of
    /// how many times more one of them has. Of 2,007 holes half were off by less than 0.016
    /// where the two differed by less than a twentieth, and by less than 0.175 where one had
    /// half as many again.
    const MIN_DEVIATION: f32 = 0.02;
    const DEVIATION_PER_LOG_RATIO: f32 = 0.25;

    match rates {
        (Some(above), Some(below)) => (
            above.midpoint(below),
            MIN_DEVIATION + DEVIATION_PER_LOG_RATIO * (above / below).ln().abs(),
        ),
        (rate, None) | (None, rate) => {
            (rate.unwrap_or(1.0), MIN_DEVIATION + DEVIATION_PER_LOG_RATIO)
        }
    }
}

/// The logarithm of how many times more bytes are gone than so many `units` have at
/// `rate` bytes to a unit.
fn log_excess(bytes: u64, units: usize, rate: f32) -> f32 {
    let bytes = to_f32(usize::try_from(bytes).unwrap_or(usize::MAX));
    (bytes.max(1.0) / (to_f32(units.max(1)) * rate).max(1.0)).ln()
}
