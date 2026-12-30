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

use super::compose::{Composed, Entered, Units, compose};
use super::entropy::{DcValues, Level};
use super::evidence::{
    McuSample, PredictionMap, Predictor, Thumbnail, ThumbnailMatch, ThumbnailOverlay, WINDOW_MCUS,
    window_levels,
};
use super::join::{MAX_DISCONTINUITY, Photograph};
use super::piece::{Border, WINDOW, from_the_end, goes_on, shown_in, values_of};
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
const LEAST_TOLD: f32 = 42.0;
const TOLD_BY_EXCESS: f32 = 400.0;

/// The logarithm of how many times more bytes may lie between the two parts than
/// the units take that are missing, and of how many times fewer.
///
/// The first is by [`LESS_EXCESS`] less for a photograph of which all is missing,
/// and by a share of that for any other. The end of the next file lies behind all
/// of that one as well. So what is between has at least twice the bytes when all
/// is missing, and many times as many when little is.
const MOST_EXCESS: f32 = 0.55;
const LESS_EXCESS: f32 = 0.25;
const LEAST_EXCESS: f32 = -0.5;

/// How much fewer they may be when nothing of the beginning says how many bytes a
/// unit takes there. Above a meadow lies a sky.
const UNKNOWN_ABOVE: f32 = 0.4;

/// Rows of units by which a thumbnail is asked how it lies over its picture, up and down.
///
/// Those of cameras lie up to three rows too low or too high at one end, and in a hundred
/// one by more than six.
const ROWS_OFF: usize = 7;
const ROWS: usize = 2 * ROWS_OFF + 1;

/// By how much less than the bytes the thumbnail and the pixels count for a place in the
/// picture. Units that lie beside each other tell nearly the same.
const ALIKE: f32 = 10.0;

/// How much may speak against a piece in the best of its places before it has none.
///
/// Of 784 pieces that got their place nothing spoke by more than 9 against that but for one,
/// and by 20 at the least against seven of another shot of the scene.
const NO_PLACE: f32 = 11.0;

/// Rows of units that a beginning has at the least, and what lies between two holes. Fewer
/// say too little of whose they are.
const LEAST_ROWS: usize = 2;

/// A photograph of which some is gone, put together around that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rebuilt {
    /// Bytes of its beginning that the file has, in the order of the photograph.
    pub beginning: u64,
    /// Bytes of the medium between that and the first of the `parts`.
    pub gap: u64,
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
    pub rest: ResumePoint,
    /// Units that it has.
    pub units: u32,
}

/// Looks for what is left of `photograph` behind its beginning, which lies in `head`.
///
/// `endings` are where images end in the leftovers of the medium that have its coding, and
/// `strays` what lies in these. `taken` are bytes that somebody has.
pub fn around<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    head: &[ByteRange],
    endings: &ImageEnds<'_>,
    strays: &[OrphanRun],
    taken: &Spans,
    scratch: &mut Scratch,
) -> (Option<Rebuilt>, Cost) {
    let mut search = Search {
        src,
        scratch,
        photograph,
        taken,
        cost: Cost::default(),
    };
    let rebuilt = search.run(head, endings, strays);
    (rebuilt, search.cost)
}

/// The search for the parts of one photograph.
struct Search<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    photograph: &'a Photograph,
    taken: &'a Spans,
    cost: Cost,
}

/// The beginning of the photograph, with the parts that go on from it.
struct Head {
    extents: Vec<ByteRange>,
    bytes: Vec<u8>,
    units: Units,
    /// Where these end.
    own: Front,
    /// Those that have their place, in the order of the photograph.
    parts: Vec<Candidate>,
    /// Where the last of all these ends.
    front: Front,
    /// Bytes of the beginning that the file of the photograph has with them.
    beginning: u64,
}

/// Where what is known of the photograph ends, in front of a hole.
#[derive(Clone, Copy)]
struct Front {
    /// How many units of the photograph lie in front of there.
    units: usize,
    /// Where on the medium the last whole one ends, and where the data does.
    end: u64,
    behind: u64,
    /// Bytes to a unit in the last rows. `None` when there are no units.
    rate: Option<f32>,
}

impl Front {
    /// Bytes to a unit in what lies between it and data that has so many at its
    /// beginning.
    fn rate_up_to(&self, rate: f32) -> f32 {
        self.rate.map_or(rate, |own| own.midpoint(rate))
    }

    /// The least that [`excess`] is of the bytes between it and any other part.
    fn least_excess(&self) -> f32 {
        match self.rate {
            Some(_) => LEAST_EXCESS,
            None => LEAST_EXCESS - UNKNOWN_ABOVE,
        }
    }
}

/// Data that may be a part of the photograph, with its place in that.
struct Candidate {
    range: ByteRange,
    bytes: Vec<u8>,
    units: Units,
    /// Where on the medium the last whole one of these ends.
    end: u64,
    first: usize,
    skipped_bits: u8,
    values: DcValues,
}

/// A piece of a picture as wide as the photograph's, with something else on both sides.
struct Piece {
    range: ByteRange,
    bytes: Vec<u8>,
    units: Units,
    /// Where on the medium the last whole one of these ends.
    end: u64,
    skipped_bits: u8,
    /// Whether an image ends with it.
    is_end: bool,
    /// The levels of its windows.
    levels: Vec<Level>,
    /// How much the pixels speak for each column of units to be that of its first one.
    columns: Vec<f32>,
    /// Bytes to a unit in its first rows.
    rate: f32,
}

/// Pieces that touch, with less than a row gone between each and the next. So they have one
/// place in the picture together.
struct Run {
    pieces: Vec<Linked>,
    /// Units from the first to the last, with those that are gone in between.
    units: usize,
    /// Where on the medium the first one begins, and where the last whole one ends.
    start: u64,
    end: u64,
    /// Bytes to a unit in its first rows and in its last ones.
    rates: (f32, Option<f32>),
    /// Whether an image ends with it.
    is_end: bool,
}

/// A piece of a run.
struct Linked {
    piece: Piece,
    /// Units of the run in front of it.
    behind: usize,
    /// By how much its levels are raised when those of the first piece are not.
    raised: Level,
}

/// Where in the picture a run can lie by one view of the thumbnail.
#[derive(Default)]
struct Places {
    /// How much that tells of the run in the best of them. Nought when there are none.
    tells: f32,
    all: Vec<Place>,
}

/// A place in the picture that a run can have.
struct Place {
    first: usize,
    /// How much the pixels speak for it, less what everything together says for the best one.
    seam: f32,
    bands: Vec<Band>,
}

/// Some rows of units, and how well a thumbnail shows them by how it lies.
#[derive(Clone, Copy)]
struct Band {
    /// Where in the picture their middle is: nought at the top, and one at the bottom.
    down: f32,
    /// How well when it lies so many rows lower than the picture, from `-ROWS_OFF` to
    /// `ROWS_OFF`.
    told: [f32; ROWS],
}

/// How a thumbnail lies over its picture: how many rows too low at the top, and how many
/// at the bottom.
#[derive(Clone, Copy, Debug)]
struct Lie {
    top: f32,
    bottom: f32,
}

impl<R: Read + Seek> Search<'_, R> {
    fn run(
        &mut self,
        extents: &[ByteRange],
        endings: &ImageEnds<'_>,
        strays: &[OrphanRun],
    ) -> Option<Rebuilt> {
        let mut head = self.head(extents)?;
        self.go_on(&mut head, strays);
        if head.front.units < self.photograph.mcu_count()
            && let Some(thumbnail) = self.photograph.thumbnail()
        {
            let (parts, counted) = self.shown_by(thumbnail, &head, endings, strays);
            self.join(&mut head, parts, counted);
            self.go_on(&mut head, strays);
        }
        let first = u32::try_from(head.extents.len()).ok()?;
        let start = head.parts.first()?.range.start.get();
        let parts = (first..).zip(&head.parts);
        let parts = parts.map(|(extent, part)| part.numbered(extent));
        Some(Rebuilt {
            beginning: head.beginning,
            gap: start.saturating_sub(head.own.end),
            parts: parts.collect::<Option<_>>()?,
        })
    }

    /// The parts that lie behind those of `head` by what the `thumbnail` shows, and how many
    /// of the last ones have their place by the end of the photograph.
    fn shown_by(
        &mut self,
        thumbnail: &Thumbnail,
        head: &Head,
        endings: &ImageEnds<'_>,
        strays: &[OrphanRun],
    ) -> (Vec<Candidate>, usize) {
        let header = self.photograph.header();
        let looks = &head.units.looks;
        // When the beginning does not say how the thumbnail lies, the end has to.
        let sketches = match ThumbnailOverlay::best_match(thumbnail, header, looks, looks.len()) {
            Some(sketch) => vec![sketch],
            None => ThumbnailOverlay::layouts(thumbnail, header).collect(),
        };
        let views = sketches.iter();
        let views = views.map(|sketch| Predictor::new(header, Some(sketch), looks, looks.len()));
        let views: Vec<Predictor<'_>> = views.collect();

        let near = self.near(&head.front, endings);
        let end = near.iter().find_map(|ending| {
            let (end, guide) = self.candidate(head, &views, ending)?;
            self.placed(head, &end).then_some((end, guide))
        });
        let (end, views) = match end {
            Some((end, guide)) => (Some(end), vec![guide]),
            // A beginning that none of them shows speaks against the thumbnail.
            None if views.len() > 1 && !looks.is_empty() => return (Vec::new(), 0),
            None => (None, views),
        };
        let pieces = self.pieces(head, end.as_ref(), strays);
        let mut runs = self.runs(pieces);
        // An end by itself has been looked at, and the photograph has only one.
        runs.retain(|run| !run.is_end || (end.is_none() && run.pieces.len() > 1));
        let mut parts = Vec::new();
        if let Some(end) = end {
            let last = runs.last();
            if let Some((first, off)) = last.and_then(|run| self.up_to(run, &end, head.front.units))
                && let Some(run) = runs.pop()
            {
                parts = self.parts_of(run, first, off);
            }
            parts.push(end);
        }
        // All in front of one that is torn off was counted from there.
        while parts.len() > 1 {
            let composed = self.composed(head, &parts);
            let torn = composed.map_or(Some(0), |composed| self.torn(&composed));
            let Some(torn) = torn else { break };
            parts.drain(..torn.saturating_sub(head.parts.len()).max(1));
        }
        let counted = parts.len();
        let shown = self.between(head, &views, &parts, runs);
        parts.splice(..0, shown);
        (parts, counted)
    }

    /// Reads the beginning of the photograph again.
    ///
    /// Up to where the second row shows whose data it is nothing but a fault does.
    /// So of a beginning that ends before that nothing counts but the header.
    fn head(&mut self, extents: &[ByteRange]) -> Option<Head> {
        let (header, first) = (
            self.photograph.header(),
            self.photograph.data_start_in_file(),
        );
        let start = extents.first()?.start;
        let mut extents = extents.to_vec();
        let mut bytes = self.read(&extents)?;
        self.cost.add_path_decode(bytes.len() as u64);
        let mut units = Units::read(&bytes, header, first, start.get(), self.scratch)?;
        let across = self.photograph.mcus_per_row();
        if units.len() < LEAST_ROWS * across {
            bytes.truncate(usize::try_from(first.byte_offset()).ok()?);
            extents = vec![ByteRange::new(start, first.byte_offset())];
            units = Units::none(first);
        }
        let last = extents.last()?.end_saturating().get();
        let front = Front {
            units: units.len(),
            end: last.checked_sub(bytes.len() as u64 - units.last().byte_offset())?,
            behind: last,
            rate: units.last_rate(across),
        };
        Some(Head {
            extents,
            bytes,
            units,
            own: front,
            parts: Vec::new(),
            front,
            beginning: 0,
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
    fn near<'e>(&self, front: &Front, endings: &ImageEnds<'e>) -> Vec<ImageEnd<'e>> {
        /// Most that are read. Many of them are the ends of small images, which are
        /// read in no time.
        const MOST: usize = 8;
        /// How far from what is expected the bytes in between are at the most, as a
        /// logarithm.
        const LOOSE: f32 = 1.0;
        /// Places of an ending at which it is asked.
        const PLACES: u32 = 16;

        let missing = self.photograph.mcu_count() - front.units;
        let most = u32::try_from(missing.saturating_sub(1)).unwrap_or(u32::MAX);
        let near = endings.within(front.end..self.furthest(front));
        let mut near: Vec<(f32, ImageEnd)> = near
            .filter_map(|ending| {
                let place = |share: u32| ending.last_mcus(most / PLACES * share);
                let places = (1..=PLACES).map(|share| (place(share), place(share - 1)));
                let excess = places.filter_map(|((at, units), (next, fewer))| {
                    let rate = to_f32(usize::try_from(next.checked_sub(at)?).ok()?)
                        / to_f32(to_usize(
                            units.checked_sub(fewer).filter(|units| *units > 0)?,
                        ));
                    let gap = at.checked_sub(front.end)?;
                    let gone = missing.checked_sub(to_usize(units))?;
                    Some(excess(gap, gone, front.rate_up_to(rate)).abs())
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
    fn furthest(&self, front: &Front) -> u64 {
        /// How many times more bytes the units that are missing may have than those
        /// in the last rows in front of them: below a sky may lie a meadow.
        const BUSIER: f32 = 8.0;
        /// Bytes to a unit that any photograph may have.
        const LEAST_RATE: f32 = 16.0;

        let missing = to_f32(self.photograph.mcu_count() - front.units);
        let reach = missing * front.rate_up_to(0.0).max(LEAST_RATE) * BUSIER;
        front.end.saturating_add(floor_to_usize(reach) as u64)
    }

    /// The data in front of `ending`, as far back as it can be the photograph's, and
    /// where on the medium it lies.
    fn back(&mut self, front: &Front, ending: &ImageEnd<'_>) -> Option<(u64, Vec<u8>)> {
        let most = self.most(front);
        let (at, _) = ending.last_mcus(u32::try_from(most).ok()?);
        let sector = |at: u64| at - at % SECTOR_BYTES as u64;
        let start = sector(at).max(front.behind.next_multiple_of(SECTOR_BYTES as u64));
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
    fn most(&self, front: &Front) -> usize {
        self.photograph.mcu_count() - front.units - 1
    }

    /// The part of `ending` that is the end of the photograph, when one is by any of
    /// the `views` of its thumbnail, and that view.
    fn candidate<'g>(
        &mut self,
        head: &Head,
        views: &[Predictor<'g>],
        ending: &ImageEnd<'_>,
    ) -> Option<(Candidate, Predictor<'g>)> {
        let (start, bytes) = self.back(&head.front, ending)?;
        // What was erased or never written has no data, and none in front of it is
        // that of this ending.
        let sectors = bytes.as_chunks().0;
        let blank = sectors.iter().rposition(is_blank::<SECTOR_BYTES>);
        let written = blank.map_or(0, |last| (last + 1) * SECTOR_BYTES);
        let mut back = self.entered(&head.front, start, &bytes, written, true)?;
        let shown = views
            .iter()
            .filter_map(|guide| Some((self.shown(guide, &back.units.looks)?, guide)));
        let (shown, guide) =
            shown.max_by(|one, other| one.0.evidence.total_cmp(&other.0.evidence))?;
        if shown.evidence < LEAST_TOLD {
            return None;
        }
        let values = self.fitted(&mut back.units, shown.level_shift)?;
        let at = self.border(head, &back, values, &shown)?;
        let mut back = self.entered(&head.front, start, &bytes, at, true)?;
        let off = self.shown(guide, &back.units.looks)?.level_shift;
        let values = self.fitted(&mut back.units, off)?;
        let end = self.weighed(&head.front, back, values, shown.evidence)?;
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
    fn border(
        &self,
        head: &Head,
        back: &Entered<'_>,
        values: DcValues,
        shown: &ThumbnailMatch,
    ) -> Option<usize> {
        /// What a window may tell against the photograph besides what a plain one does.
        /// Another shot of the scene tells less than that, and so goes on to where the
        /// beginning ends. Nothing lies between the two then.
        const SLACK: f32 = 0.4;

        let first = self.photograph.mcu_count().checked_sub(back.units.len())?;
        let raster = self.alone(head, back, first, values)?;
        let borders = Border::all(self.photograph, back, &raster, self.photograph.mcu_count())?;
        let says = |index: usize| {
            let Border { own, torn, .. } = borders[index];
            shown.evidence_of_last(own) + SLACK * to_f32(own / WINDOW_MCUS) + torn / ALIKE
        };
        let best = (0..borders.len()).max_by(|one, other| says(*one).total_cmp(&says(*other)))?;
        // In front of the first nothing decodes, or the picture is torn there. Nothing
        // marks any other.
        if best > 0 && Border::goes_on(&borders, best) {
            return None;
        }
        Border::begin(&borders[best..])
    }

    /// The picture that `back` shows alone when it goes on from `values` and its first
    /// unit is `first` of the photograph, with grey in front of that.
    fn alone(
        &self,
        head: &Head,
        back: &Entered<'_>,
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
        back.alone(known, header, first, values)
    }

    /// What `looks` show when they are the last units of the photograph.
    fn shown(&self, guide: &Predictor<'_>, looks: &[McuSample]) -> Option<ThumbnailMatch> {
        let first = self.photograph.mcu_count().checked_sub(looks.len())?;
        guide.match_from_end(looks, first)
    }

    /// The last units of `bytes`, which lie at `start` of the medium and end with an
    /// image when they say `is_end`: those behind the byte `at`, and no more than can be
    /// the photograph's.
    fn entered<'b>(
        &mut self,
        front: &Front,
        start: u64,
        bytes: &'b [u8],
        at: usize,
        is_end: bool,
    ) -> Option<Entered<'b>> {
        let header = self.photograph.header();
        let mut entered = Entered::up_to_the_end(header, start, bytes, at, is_end, self.scratch)?;
        let units = &mut entered.units;
        units.cut(units.len().saturating_sub(self.most(front)));
        Some(entered)
    }

    /// The end of the photograph that `back` is when its first unit goes on from
    /// `values`. `None` when the bytes and the units that are gone do not go together,
    /// or not as well as they have to for one that `tells` no more.
    fn weighed(
        &self,
        front: &Front,
        back: Entered<'_>,
        values: DcValues,
        tells: f32,
    ) -> Option<Candidate> {
        let (total, across) = (self.photograph.mcu_count(), self.photograph.mcus_per_row());
        let first = total.checked_sub(back.units.len())?;
        let missing = first.checked_sub(front.units)?;
        // By less than a row nobody can tell how many bytes a unit takes there.
        if missing == 0 || back.units.len() < across {
            return None;
        }
        let begins = back.begins_at()?;
        let gap = begins.checked_sub(front.end)?;
        let rate = front.rate_up_to(back.units.first_rate(across)?);
        let excess = excess(gap, missing, rate);
        let most = MOST_EXCESS - LESS_EXCESS * to_f32(missing) / to_f32(total);
        let is_enough = tells >= LEAST_TOLD + TOLD_BY_EXCESS * excess * excess;
        if !is_enough || !(front.least_excess()..=most).contains(&excess) {
            return None;
        }

        let (range, bytes, skipped_bits) = data_of(&back)?;
        Some(Candidate {
            range,
            bytes,
            end: back.ends_at(),
            units: back.units,
            first,
            skipped_bits,
            values,
        })
    }

    /// Leaves out the first of `units` that cannot be of one picture with the last ones.
    /// Returns the DC values from which the rest goes on when its levels are raised by
    /// `off`, or by as little more or less as takes no block out of what lies between
    /// black and white.
    ///
    /// Behind a marker the levels are those of the photograph, and it is the thumbnail
    /// that is off. `None` when it is by more than one of the same picture.
    fn fitted(&self, units: &mut Units, off: Level) -> Option<DcValues> {
        /// By how many levels a thumbnail is off at the most.
        const MOST_OFF: f32 = 12.0;

        let header = self.photograph.header();
        if header.restart_interval() > 0 {
            let is_near = off.iter().all(|off| off.abs() <= MOST_OFF);
            return is_near.then(DcValues::default);
        }
        let (unfit, room) = header.dc_shift_range(&units.spreads)?;
        units.cut(unfit);
        let mut values = units.first().dc_values();
        let raised = self.values(off);
        for ((value, raised), (least, most)) in values.iter_mut().zip(raised).zip(room) {
            *value = value.wrapping_add(raised.clamp(least, most));
        }
        Some(values)
    }

    /// The DC values that raise the levels of what goes on from them by `off`.
    fn values(&self, off: Level) -> DcValues {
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
    fn placed(&mut self, head: &Head, end: &Candidate) -> bool {
        let composed = self.composed(head, std::slice::from_ref(end));
        composed.is_some_and(|composed| self.torn(&composed).is_none())
    }

    /// Adds the `parts` to those of `head`, but for those of which the pixels say that they are
    /// not of one picture with the ones beside them. The last ones are `counted` from the end
    /// and stay.
    fn join(&mut self, head: &mut Head, mut parts: Vec<Candidate>, counted: usize) {
        while !parts.is_empty() {
            let open = parts.len().saturating_sub(counted);
            let Some(composed) = self.composed(head, &parts) else {
                // Without them it was an image.
                parts.drain(..if open > 0 { open } else { parts.len() });
                continue;
            };
            let torn = self.torn(&composed);
            let torn = torn.and_then(|torn| torn.checked_sub(head.parts.len()));
            let Some(torn) = torn.filter(|_| open > 0) else {
                head.beginning = composed.beginning;
                break;
            };
            let is_less = |torn: usize| parts[torn - 1].units.len() < parts[torn].units.len();
            let other = torn > 0 && (torn >= open || is_less(torn));
            parts.remove(torn - usize::from(other));
        }
        head.parts.append(&mut parts);
        head.front = head.last(self.photograph.mcus_per_row());
    }

    /// The first part of the photograph in `composed` of which the pixels say that it does
    /// not go on with what is in front of it. What is below a hole touches what is above it
    /// when less than a row is gone.
    fn torn(&self, composed: &Composed) -> Option<usize> {
        let (total, across) = (self.photograph.mcu_count(), self.photograph.mcus_per_row());
        let missing = &composed.missing;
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
    fn composed(&mut self, head: &Head, parts: &[Candidate]) -> Option<Composed> {
        let parts = head.parts.iter().chain(parts);
        let known = head.extents.iter().copied();
        let extents: Vec<ByteRange> = known.chain(parts.clone().map(|part| part.range)).collect();
        let bytes = parts.clone().map(|part| part.bytes.as_slice());
        let data: Vec<&[u8]> = [head.bytes.as_slice()].into_iter().chain(bytes).collect();
        let first = u32::try_from(head.extents.len()).ok()?;
        let rests = (first..).zip(parts);
        let rests = rests.map(|(extent, part)| Some(part.numbered(extent)?.rest));
        let rests: Vec<ResumePoint> = rests.collect::<Option<_>>()?;
        let composed = compose(None, &data.concat(), &extents, &rests, self.scratch)?;
        let is_image = composed.is_image(self.scratch, &mut self.cost);
        is_image.then_some(composed)
    }
}

/// Parts that lie less than a row apart, so that the units below the hole touch those above.
impl<R: Read + Seek> Search<'_, R> {
    /// Adds to those of `head` the parts of the photograph that go on from the last of them,
    /// one after the other.
    fn go_on(&mut self, head: &mut Head, strays: &[OrphanRun]) {
        let across = self.photograph.mcus_per_row();
        let before = head.parts.len();
        while let Some(next) = self.next(head, strays) {
            head.front = next.front(across);
            head.parts.push(next);
        }
        // All behind one that is torn off was counted from there.
        while head.parts.len() > before {
            let torn = match self.composed(head, &[]) {
                Some(composed) => {
                    head.beginning = composed.beginning;
                    self.torn(&composed)
                }
                None => Some(before),
            };
            let Some(torn) = torn else { break };
            head.parts.truncate(torn.max(before));
            head.front = head.last(across);
        }
    }

    /// The part of the photograph behind those of `head`: the first piece in the `strays` that
    /// goes on from the last of these.
    fn next(&mut self, head: &Head, strays: &[OrphanRun]) -> Option<Candidate> {
        let front = head.front;
        if front.units >= self.photograph.mcu_count() {
            return None;
        }
        let reach = front.end.saturating_add(self.reach(front.rate?));
        let until = self.furthest(&front);
        let first =
            strays.partition_point(|stray| stray.range.end_saturating().get() <= front.behind);
        for stray in &strays[first..] {
            if stray.range.start.get() >= reach {
                break;
            }
            for piece in self.pieces_of(head, stray, until) {
                let place = self.behind(head, &piece);
                let part = place.and_then(|(first, off)| self.part_at(piece, first, off));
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
    fn behind(&self, head: &Head, piece: &Piece) -> Option<(usize, Level)> {
        let (above, raised) = match head.parts.last() {
            Some(last) => (&last.units, self.raised(last)),
            None => (&head.units, Level::default()),
        };
        let first = |gone: usize| head.front.units + gone;
        let gap = piece.range.start.get().checked_sub(head.front.end)?;
        let (gone, off) = self.gone(above, &piece.units, gap, |gone| {
            let behind = first(gone) + piece.units.len();
            let left = self.photograph.mcu_count().checked_sub(behind);
            let is_counted = left.is_some_and(|left| (left == 0) == piece.is_end);
            is_counted && self.is_place_of(piece, first(gone))
        })?;
        Some((first(gone), sum(raised, off)))
    }

    /// The `pieces`, each together with those that touch it. They are in the order of the
    /// medium, which is that of the photograph.
    fn runs(&self, pieces: Vec<Piece>) -> Vec<Run> {
        let across = self.photograph.mcus_per_row();
        let mut runs: Vec<Run> = Vec::with_capacity(pieces.len());
        for piece in pieces {
            let place = runs.last().and_then(|run| self.in_run(run, &piece));
            match (runs.last_mut(), place) {
                (Some(run), Some((behind, raised))) => run.add(piece, behind, raised, across),
                _ => runs.push(Run::of(piece, across)),
            }
        }
        runs
    }

    /// How many units of `run` lie in front of `piece` when this goes on from the last one of
    /// that, and by how much its levels are raised then.
    fn in_run(&self, run: &Run, piece: &Piece) -> Option<(usize, Level)> {
        let last = run.pieces.last()?;
        let units = &last.piece.units;
        // Only what a restart marker says of the two counts, and that is their distance.
        let unit = |gone: usize| to_usize(units.first().mcu_index()) + units.len() + gone;
        let gap = piece.range.start.get().saturating_sub(run.end);
        let (gone, off) = self.gone(units, &piece.units, gap, |gone| {
            let behind = run.units + gone + piece.units.len();
            behind < self.photograph.mcu_count() && self.is_place_of(piece, unit(gone))
        })?;
        Some((run.units + gone, sum(last.raised, off)))
    }

    /// The first unit of `run` when `below` goes on from the last piece of it, behind the
    /// `known` ones, and by how much the levels of its first piece are raised then.
    fn up_to(&self, run: &Run, below: &Candidate, known: usize) -> Option<(usize, Level)> {
        let last = run.pieces.last()?;
        let first = |gone: usize| {
            let first = below.first.checked_sub(gone + run.units);
            first.filter(|first| *first > known)
        };
        let gap = below.range.start.get().checked_sub(run.end)?;
        let (gone, off) = self.gone(&last.piece.units, &below.units, gap, |gone| {
            first(gone).is_some_and(|first| self.is_place_of(&last.piece, first + last.behind))
        })?;
        let less = sum(last.raised, off).map(|off| -off);
        Some((first(gone)?, sum(self.raised(below), less)))
    }

    /// The parts of the photograph that the pieces of `run` are when its first unit is `first`
    /// and the levels of its first piece are raised by `off`.
    fn parts_of(&self, run: Run, first: usize, off: Level) -> Vec<Candidate> {
        let parts = run.pieces.into_iter().filter_map(|linked| {
            let Linked {
                piece,
                behind,
                raised,
            } = linked;
            self.part_at(piece, first + behind, sum(off, raised))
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
    fn gone(
        &self,
        above: &Units,
        below: &Units,
        gap: u64,
        is_open: impl Fn(usize) -> bool,
    ) -> Option<(usize, Level)> {
        /// How much the lines have to tell, and how much more than for any other number.
        const LEAST: f32 = 5.0;
        const LEAD: f32 = 5.0;

        let across = self.photograph.mcus_per_row();
        let rates = (above.last_rate(across), below.first_rate(across));
        let rate = rates.0?.midpoint(rates.1?);
        let is_near = |gone: &usize| {
            (LEAST_EXCESS..=MOST_EXCESS).contains(&excess(gap, *gone, rate)) && is_open(*gone)
        };
        // When a row or more is gone, only the bytes say so.
        let further = (across..2 * across).filter(is_near);
        let further = further.map(|gone| by_bytes(gap, gone, rates));
        let mut second = further.fold(f32::MIN, f32::max);
        let mut best: Option<(f32, usize, f32, Level)> = None;
        for gone in (1..across).filter(is_near) {
            let Some((tells, off)) = goes_on(&above.looks, &below.looks, across, gone) else {
                continue;
            };
            let all = tells + by_bytes(gap, gone, rates);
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
    fn reach(&self, rate: f32) -> u64 {
        floor_to_usize(to_f32(self.photograph.mcus_per_row()) * rate * MOST_EXCESS.exp()) as u64
    }

    /// By how much the levels of `part` are raised to be those of the photograph.
    fn raised(&self, part: &Candidate) -> Level {
        let steps = self.photograph.header().level_per_dc_step();
        let from = part.units.first().dc_values();
        std::array::from_fn(|component| {
            let raised = part.values[component].wrapping_sub(from[component]);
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
impl<R: Read + Seek> Search<'_, R> {
    /// The parts of the photograph between those of `head` and those `behind`, which are the
    /// `runs` that the thumbnail shows by the one of its `views` that shows most.
    ///
    /// Each lies behind the one in front of it, on the medium and in the picture. The
    /// thumbnail can lie a little too low or too high over all of them, and then does so over
    /// the parts of which it is known where they belong.
    fn between(
        &self,
        head: &Head,
        views: &[Predictor<'_>],
        behind: &[Candidate],
        runs: Vec<Run>,
    ) -> Vec<Candidate> {
        let end = behind.first();
        let last = end.map_or(self.photograph.mcu_count(), |end| end.first);
        let mut known = vec![(0, window_levels(&head.units.looks))];
        let parts = head.parts.iter().chain(behind);
        known.extend(parts.map(|part| (part.first, window_levels(&part.units.looks))));
        let views = views.iter().filter(|_| !runs.is_empty());
        let views = views.filter_map(|guide| {
            let mut view = guide.prediction_map()?;
            let places_in = |view: &PredictionMap| -> Vec<Places> {
                let places = runs.iter();
                let places = places.map(|run| self.places(&head.front, guide, view, last, run));
                places.map(Option::unwrap_or_default).collect()
            };
            let mut places = places_in(&view);
            let found: Vec<(&Run, &Places)> = runs.iter().zip(&places).collect();
            let aside = self.beside(&view, &known, &found);
            if aside != 0 {
                view = view.shifted_left(aside);
                places = places_in(&view);
            }
            let tells: f32 = places.iter().map(|places| places.tells).sum();
            (tells > 0.0).then_some((tells, view, places))
        });
        let most = views.max_by(|one, other| one.0.total_cmp(&other.0));
        let Some((_, view, places)) = most else {
            return Vec::new();
        };

        let known = known.iter().flat_map(|(first, levels)| {
            let bands = self.bands(&view, levels, *first, 1);
            bands.into_iter().flatten()
        });
        let known: Vec<Band> = known.collect();
        let found: Vec<(&Run, &Places)> = runs.iter().zip(&places).collect();
        let laid = self.laid(&head.front, end, &known, &found);
        let parts = runs.into_iter().zip(laid).filter_map(|(run, laid)| {
            let (first, lie) = laid?;
            let off = self.brightness(&view, lie, &run, first)?;
            Some(self.parts_of(run, first, off))
        });
        parts.flatten().collect()
    }

    /// By how many units the thumbnail shows the picture too far to the right in this `view`.
    ///
    /// That is what the parts say of which it is `known` where they are, and the runs that
    /// were `found`, whose pixels say in which column they begin.
    fn beside(
        &self,
        view: &PredictionMap,
        known: &[(usize, Vec<Level>)],
        found: &[(&Run, &Places)],
    ) -> isize {
        /// The most. That is a pixel of the thumbnail, or two.
        const ASIDE: isize = 2;

        let across = self.photograph.mcus_per_row();
        let best = found.iter().filter_map(|(run, places)| {
            let best = |one: &&Place, other: &&Place| one.best().total_cmp(&other.best());
            Some((*run, places.all.iter().max_by(best)?.first))
        });
        let best: Vec<(&Run, usize)> = best.collect();
        let ways = (-ASIDE..=ASIDE).map(|aside| {
            let moved = view.shifted_left(aside);
            let shown = |levels: &[Level], first: usize| -> f32 {
                let bands = self.bands(&moved, levels, first, 1).into_iter().flatten();
                bands
                    .map(|band| band.told.into_iter().fold(f32::MIN, f32::max))
                    .sum()
            };
            let of_known = known.iter().map(|(first, levels)| shown(levels, *first));
            let of_found = best.iter().map(|(run, first)| {
                let near = (-ASIDE..=ASIDE).filter_map(|off| first.checked_add_signed(off));
                let ways = near.map(|first| {
                    let pieces = run.pieces.iter();
                    let shown = pieces.map(|of| shown(&of.piece.levels, first + of.behind));
                    shown.sum::<f32>() + run.seam(first, across)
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
    fn pieces(&mut self, head: &Head, end: Option<&Candidate>, strays: &[OrphanRun]) -> Vec<Piece> {
        let front = &head.front;
        let until = end.map_or_else(|| self.furthest(front), |end| end.range.start.get());
        let is_behind = |stray: &OrphanRun| stray.range.end_saturating().get() <= front.behind;
        let near = strays[strays.partition_point(is_behind)..].iter();
        let near = near.take_while(|stray| stray.range.start.get() < until);
        let mut pieces = Vec::new();
        for stray in near {
            pieces.extend(self.pieces_of(head, stray, until));
        }
        pieces
    }

    /// The pieces in what `stray` has behind the parts of `head` and in front of the byte
    /// `until` of the medium.
    fn pieces_of(&mut self, head: &Head, stray: &OrphanRun, until: u64) -> Vec<Piece> {
        if to_usize(stray.mcus) < LEAST_ROWS * self.photograph.mcus_per_row() {
            return Vec::new();
        }
        let Range { start, end } = stray.range.into();
        let mut pieces = from_the_end(
            self,
            start.max(head.front.behind)..end.min(until),
            stray.ends_image && end <= until,
            self.photograph.grids(),
            Self::read_range,
            |search, start, bytes, is_end| search.piece(head, start, bytes, is_end),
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
    fn piece(
        &mut self,
        head: &Head,
        start: u64,
        bytes: &[u8],
        is_end: bool,
    ) -> Option<(u64, Option<Piece>)> {
        let header = self.photograph.header();
        let back = Entered::up_to_the_end(header, start, bytes, 0, is_end, self.scratch)?;
        let across = self.photograph.mcus_per_row();
        let too_many = back.units.len().saturating_sub(self.most(&head.front));
        let (shown, _) = shown_in(&back.units.looks[too_many..], across);
        if shown.is_empty() {
            return None;
        }
        let begin_of = |unit: usize| start + back.begin_of(too_many + unit) as u64;
        if too_many + shown.end < back.units.len() {
            return Some((begin_of(shown.end), None));
        }
        if shown.len() < LEAST_ROWS * across {
            return Some((begin_of(shown.start), None));
        }
        let first = shown.start.saturating_sub(2 * WINDOW);
        let piece = self.cut_out(head, &back, too_many + first, is_end);
        Some(piece.unwrap_or((begin_of(first), None)))
    }

    /// The same of `back`, whose last units are the piece, none in front of the `first`.
    fn cut_out(
        &mut self,
        head: &Head,
        back: &Entered<'_>,
        first: usize,
        is_end: bool,
    ) -> Option<(u64, Option<Piece>)> {
        let photograph = self.photograph;
        let (header, across) = (photograph.header(), photograph.mcus_per_row());
        let mut fit = back.clone();
        fit.units.cut(first);
        let shown = fit.units.len();
        let values = values_of(header, &mut fit.units)?;
        // Whatever it is that they begin with, the rows of a picture lie as far apart.
        let first = if header.restart_interval() > 0 {
            to_usize(fit.units.first().mcu_index())
        } else {
            across.min(photograph.mcu_count() - fit.units.len())
        };
        let drawn = self.alone(head, &fit, first, values)?;
        let end = first + fit.units.len();
        let mut borders = Border::all(photograph, &fit, &drawn, end)?;
        let is_silent = |border: &Border| border.is_silent(photograph, &fit.units);
        if let Some(last) = borders.iter().rposition(is_silent) {
            borders.drain(..last);
        }
        let (begins, mut piece) = Border::cut(&borders, header, &fit, is_end, self.scratch)?;
        // A picture that goes on and has more contrast than there is between black and white
        // is another photograph's, written with finer steps.
        if fit.units.len() < shown
            && let Some(begins) = Border::goes_back(photograph, back, piece.units.len())
        {
            return Some((begins, None));
        }
        values_of(header, &mut piece.units)?;
        if piece.units.len() < LEAST_ROWS * across {
            return Some((begins, None));
        }
        let (range, bytes, skipped_bits) = data_of(&piece)?;
        let piece = Piece {
            range,
            bytes,
            end: piece.ends_at(),
            skipped_bits,
            is_end,
            levels: window_levels(&piece.units.looks),
            columns: drawn.column_scores(piece.units.len(), end),
            rate: piece.units.first_rate(across)?,
            units: piece.units,
        };
        Some((begins, Some(piece)))
    }

    /// Where in the picture `run` can lie, in front of unit `last`, by what the `guide` says,
    /// of which this is the `view`. `None` when that shows it in none of these places.
    fn places(
        &self,
        front: &Front,
        guide: &Predictor<'_>,
        view: &PredictionMap,
        last: usize,
        run: &Run,
    ) -> Option<Places> {
        /// Columns of units of which every row is looked at. Of 1,011 pieces the first one lay
        /// in the best for 95 in 100, and in the second best for nearly all others.
        const COLUMNS: usize = 4;
        /// Windows of the longest piece that the columns are judged by.
        const WINDOWS: usize = 128;
        /// Places that are asked how much the thumbnail tells there.
        const ASKED: usize = 20;
        const NOWHERE: f32 = -1.0e9;

        let (known, across) = (front.units, self.photograph.mcus_per_row());
        let gap = run.start.checked_sub(front.end)?;
        let gap = to_f32(usize::try_from(gap).ok()?) / front.rate_up_to(run.rates.0).max(1.0);
        let from = known + 1 + floor_to_usize(gap * (-MOST_EXCESS).exp());
        let until = known + floor_to_usize(gap * (-front.least_excess()).exp()) + 2 * across;
        // Something is gone behind it, or it is the end of the photograph.
        let behind_all = last.checked_sub(run.units)?;
        let (from, until) = if run.is_end {
            (from.max(behind_all), until.min(behind_all + 1))
        } else {
            (from, until.min(behind_all))
        };

        let Linked { piece, behind, .. } = run.longest()?;
        let every = piece.levels.len().div_ceil(WINDOWS).max(1);
        let few: Vec<Level> = piece.levels.iter().copied().step_by(every).collect();
        let mut shown = vec![NOWHERE; across];
        for first in from..until {
            let best = &mut shown[first % across];
            let fit = view.fit(&few, every * WINDOW_MCUS, first + behind);
            *best = best.max(fit.map_or(NOWHERE, |(fits, _)| fits * to_f32(every)));
        }
        // The first place in each, and what speaks for it.
        let columns = (from..until).take(across);
        let columns = columns.map(|first| (shown[first % across] + run.seam(first, across), first));
        let is_place = |first: &usize| self.is_place_of(piece, *first + behind);
        let places_in = |first: usize| (first..until).step_by(across);
        let columns = columns.filter(|(_, first)| places_in(*first).any(|first| is_place(&first)));
        let mut columns: Vec<(f32, usize)> = columns.collect();
        columns.sort_by(|one, other| other.0.total_cmp(&one.0));
        columns.truncate(COLUMNS);

        let mut all: Vec<Place> = Vec::new();
        for (_, first) in columns {
            let rows = places_in(first).len();
            let pieces = run.pieces.iter();
            let bands =
                pieces.map(|of| self.bands(view, &of.piece.levels, first + of.behind, rows));
            let bands: Vec<Vec<Vec<Band>>> = bands.collect();
            let places = places_in(first).enumerate();
            let places = places.filter(|(_, first)| is_place(first));
            all.extend(places.filter_map(|(row, first)| {
                let bands = bands.iter().map(|bands| bands.get(row).cloned());
                let bands: Vec<Vec<Band>> = bands.collect::<Option<_>>()?;
                Some(Place {
                    first,
                    seam: run.seam(first, across),
                    bands: bands.concat(),
                })
            }));
        }
        all.sort_by(|one, other| other.here().total_cmp(&one.here()));
        let mut tells = all.iter().take(ASKED).filter_map(|place| {
            let shown = run.pieces.iter().map(|of| {
                let looks = &of.piece.units.looks;
                let shown = guide.match_from_end(looks, place.first + of.behind)?;
                Some(shown.evidence)
            });
            shown.sum::<Option<f32>>()
        });
        // The end of a photograph has one place in it. This has the best of many, and so has to
        // tell more by as much as says which.
        let needed = LEAST_TOLD + to_f32(all.len()).ln();
        let tells = tells.find(|tells| *tells >= needed)?;

        // A thumbnail can show a picture badly and yet show nothing else as well.
        let best = all.iter().map(Place::best).fold(NOWHERE, f32::max);
        for place in &mut all {
            place.seam -= best;
        }
        all.retain(|place| place.best() > -NO_PLACE * ALIKE);
        Some(Places { tells, all })
    }

    /// Whether `piece` can begin with unit `first` by what its data says of that. Nothing
    /// does but a restart marker, whose eight numbers go round.
    fn is_place_of(&self, piece: &Piece, first: usize) -> bool {
        let round = 8 * usize::from(self.photograph.header().restart_interval());
        round == 0 || first % round == to_usize(piece.units.first().mcu_index()) % round
    }

    /// How well `view` shows some data whose windows have these `levels`, a few rows at a time,
    /// for each of so many `rows` that its first unit can lie in: that of unit `first`, and
    /// those below.
    fn bands(
        &self,
        view: &PredictionMap,
        levels: &[Level],
        first: usize,
        rows: usize,
    ) -> Vec<Vec<Band>> {
        /// Rows of units in a band: so few that the thumbnail lies the same over all of them, and
        /// enough to say how.
        const HEIGHT: usize = 8;

        let across = self.photograph.mcus_per_row();
        let in_a_band = (HEIGHT * across / WINDOW_MCUS).max(1);
        let many = (levels.len() / in_a_band).max(1);
        let mut places: Vec<Vec<Band>> = Vec::new();
        places.resize_with(rows, Vec::new);
        for band in 0..many {
            let (from, until) = (band * in_a_band, (band + 1) * in_a_band);
            let is_last = band + 1 == many;
            let levels = &levels[from..if is_last { levels.len() } else { until }];
            let first = first + from * WINDOW_MCUS;
            let told: Vec<Option<f32>> = (0..rows + 2 * ROWS_OFF)
                .map(|row| {
                    let first = (first + row * across).checked_sub(ROWS_OFF * across)?;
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
                place.push(Band {
                    down: self.down(middle + row * across),
                    told: std::array::from_fn(at),
                });
            }
        }
        places
    }

    /// Where in the picture `unit` lies: nought at the top, and one at the bottom.
    fn down(&self, unit: usize) -> f32 {
        to_f32(unit) / to_f32(self.photograph.mcu_count())
    }

    /// The first unit of each of the runs that were `found`, and how the thumbnail lies over
    /// the picture when it is that, which the parts that are `known` say too. `None` for one
    /// that has no place, behind those in front of it and in front of the `end`, that is
    /// likelier than all others together.
    ///
    /// Of 709 places in the picture 94 in 100 were the right one to the unit, and most others
    /// lay a row away. Of 17 that were less likely than that four were right.
    fn laid(
        &self,
        front: &Front,
        end: Option<&Candidate>,
        known: &[Band],
        found: &[(&Run, &Places)],
    ) -> Vec<Option<(usize, Lie)>> {
        let (total, across) = (self.photograph.mcu_count(), self.photograph.mcus_per_row());
        let mut ways: Vec<(f32, Lie, Vec<Option<usize>>)> = Vec::new();
        for lie in Lie::all() {
            let mut told = lie.usual(total / across) + lie.told(known) / ALIKE;
            let mut front = (front.units, front.end, front.rate);
            let mut firsts = Vec::new();
            // What lies behind the last one that has a place and has none itself.
            let mut skipped = (0, 0);
            for (run, places) in found {
                let (behind, at, rate) = front;
                let rates = (rate, Some(run.rates.0));
                let gap = run.start.saturating_sub(at);
                let open = places.all.iter().filter(|place| place.first > behind);
                let told_of = open.map(|place| {
                    let shown = lie.told(&place.bands) + place.seam;
                    let by_bytes = by_bytes_around(gap, place.first - behind, rates, skipped);
                    (shown / ALIKE + by_bytes, place.first)
                });
                let first = told_of
                    .max_by(|one, other| one.0.total_cmp(&other.0))
                    .filter(|(told, _)| *told > -NO_PLACE);
                told += first.map_or(-NO_PLACE, |(told, _)| told);
                if let Some((_, first)) = first {
                    front = (first + run.units, run.end, run.rates.1);
                    skipped = (0, 0);
                } else {
                    skipped.0 += run.end - run.start;
                    skipped.1 += run.units;
                }
                firsts.push(first.map(|(_, first)| first));
            }
            if let Some(end) = end {
                let (behind, at, rate) = front;
                let gap = end.range.start.get().saturating_sub(at);
                let rates = (rate, end.units.first_rate(across));
                told += by_bytes_around(gap, end.first - behind, rates, skipped);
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
            let mut places: BTreeMap<usize, (f32, Lie)> = BTreeMap::new();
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
    fn brightness(&self, view: &PredictionMap, lie: Lie, run: &Run, first: usize) -> Option<Level> {
        let across = self.photograph.mcus_per_row();
        let longest = run.longest()?;
        let (piece, first) = (&longest.piece, first + longest.behind);
        let row = lie.row(self.down(first + piece.units.len() / 2)) + to_f32(ROWS_OFF);
        let shown_at =
            (first + floor_to_usize(row.round()) * across).checked_sub(ROWS_OFF * across);
        let (_, off) = shown_at
            .and_then(|at| view.fit(&piece.levels, WINDOW_MCUS, at))
            .or_else(|| view.fit(&piece.levels, WINDOW_MCUS, first))?;
        Some(sum(off, longest.raised.map(|raised| -raised)))
    }

    /// The part of the photograph that `piece` is when its first unit is `first` and its levels
    /// are raised by `off`.
    fn part_at(&self, piece: Piece, first: usize, off: Level) -> Option<Candidate> {
        let Piece {
            range,
            bytes,
            mut units,
            end,
            skipped_bits,
            ..
        } = piece;
        let held = units.len();
        let values = self.fitted(&mut units, off)?;
        (units.len() == held).then_some(Candidate {
            range,
            bytes,
            units,
            end,
            first,
            skipped_bits,
            values,
        })
    }
}

impl Run {
    /// One of a single `piece`, in a picture with so many units `across`.
    fn of(piece: Piece, across: usize) -> Self {
        Self {
            units: piece.units.len(),
            start: piece.range.start.get(),
            end: piece.end,
            is_end: piece.is_end,
            rates: (piece.rate, piece.units.last_rate(across)),
            pieces: vec![Linked {
                piece,
                behind: 0,
                raised: Level::default(),
            }],
        }
    }

    /// Adds `piece` at its end, with so many units in front of it.
    fn add(&mut self, piece: Piece, behind: usize, raised: Level, across: usize) {
        self.is_end = piece.is_end;
        self.units = behind + piece.units.len();
        self.end = piece.end;
        self.rates.1 = piece.units.last_rate(across);
        self.pieces.push(Linked {
            piece,
            behind,
            raised,
        });
    }

    fn longest(&self) -> Option<&Linked> {
        (self.pieces.iter()).max_by_key(|linked| linked.piece.units.len())
    }

    /// How much the pixels of its pieces speak for `first` to be its first unit.
    fn seam(&self, first: usize, across: usize) -> f32 {
        let pieces = self.pieces.iter();
        let seams = pieces.map(|of| of.piece.columns[(first + of.behind) % across]);
        seams.sum()
    }
}

impl Head {
    /// Where the last of its parts ends, in a picture with so many units `across`.
    fn last(&self, across: usize) -> Front {
        self.parts
            .last()
            .map_or(self.own, |last| last.front(across))
    }
}

impl Candidate {
    /// It as the part of a photograph that begins with the extent of that number.
    fn numbered(&self, extent: u32) -> Option<Part> {
        Some(Part {
            range: self.range,
            rest: ResumePoint {
                extent,
                unit: u32::try_from(self.first).ok()?,
                skipped_bits: self.skipped_bits,
                dc_values: self.values,
            },
            units: u32::try_from(self.units.len()).ok()?,
        })
    }

    /// Where it ends, in a picture with so many units `across`.
    fn front(&self, across: usize) -> Front {
        Front {
            units: self.first + self.units.len(),
            end: self.end,
            behind: self.range.end_saturating().get(),
            rate: self.units.last_rate(across),
        }
    }
}

impl Place {
    /// What everything together says for it when the thumbnail lies as its picture does.
    fn here(&self) -> f32 {
        self.seam
            + self
                .bands
                .iter()
                .map(|band| band.told[ROWS_OFF])
                .sum::<f32>()
    }

    /// The most that it says for it when that lies a little too low or too high.
    fn best(&self) -> f32 {
        let by_row = |row: usize| -> f32 { self.bands.iter().map(|band| band.told[row]).sum() };
        self.seam + (0..ROWS).map(by_row).fold(f32::MIN, f32::max)
    }
}

impl Lie {
    /// All that are asked about: in steps of a quarter of a row, as far as there is a row
    /// beside it.
    fn all() -> impl Iterator<Item = Self> {
        /// A band says it to a tenth of a row.
        const STEPS: usize = 4;

        let most = ROWS_OFF - 1;
        let steps =
            move || (0..=2 * most * STEPS).map(move |at| to_f32(at) / to_f32(STEPS) - to_f32(most));
        steps().flat_map(move |top| steps().map(move |bottom| Self { top, bottom }))
    }

    /// How usual it is for a picture that has so many `rows`, as a logarithm.
    ///
    /// In the middle a thumbnail is off by a part of one of its pixels, whichever of those of
    /// the picture it was made from. From there up and down it is off by nothing as a rule,
    /// and by a hundredth of the height when it shows a little more than the picture does.
    fn usual(self, rows: usize) -> f32 {
        /// Rows of pixels in a thumbnail. The rule for the files of cameras demands 160 by 120.
        const PIXELS: f32 = 120.0;
        const MIDDLE: f32 = 0.3;
        const BENT: f32 = 0.3;

        let pixel = to_f32(rows) / PIXELS;
        let middle = self.row(0.5) / (MIDDLE * pixel);
        let bent = (self.bottom - self.top) / (BENT * pixel);
        -0.5 * middle * middle - (1.0 + bent * bent).ln()
    }

    /// The row at the place `down` in the picture.
    fn row(self, down: f32) -> f32 {
        self.top + (self.bottom - self.top) * down
    }

    /// How well the thumbnail shows all of `bands` when it lies so. Between whole rows that
    /// is on the parabola through the three that are nearest.
    fn told(self, bands: &[Band]) -> f32 {
        let of = |band: &Band| {
            let row = self.row(band.down) + to_f32(ROWS_OFF);
            let middle = floor_to_usize(row.round()).clamp(1, ROWS - 2);
            let (off, here) = (row - to_f32(middle), band.told[middle]);
            let (above, below) = (band.told[middle - 1] - here, band.told[middle + 1] - here);
            here + 0.5 * off * (below - above) + 0.5 * off * off * (above + below)
        };
        bands.iter().map(of).sum()
    }
}

/// Two levels added up.
fn sum(one: Level, other: Level) -> Level {
    std::array::from_fn(|component| one[component] + other[component])
}

/// The bytes from the first unit of `back` on: where they lie on the medium, themselves, and
/// how many bits of the first are another unit's.
fn data_of(back: &Entered<'_>) -> Option<(ByteRange, Vec<u8>, u8)> {
    let (at, skipped_bits) = back.begins()?;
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
fn by_bytes(bytes: u64, units: usize, rates: Rates) -> f32 {
    let (rate, usual) = expected(rates);
    let off = excess(bytes, units, rate) / usual;
    -2.5 * (1.0 + off * off / 4.0).ln()
}

/// The same when so many of the bytes and of the units are `skipped`: data that has no place
/// and may be the photograph's for all that. Then only the others are to be guessed.
fn by_bytes_around(bytes: u64, units: usize, rates: Rates, skipped: (u64, usize)) -> f32 {
    let (taken, held) = skipped;
    let all = by_bytes(bytes, units, rates);
    if held == 0 {
        return all;
    }
    let others = units.checked_sub(held).filter(|others| *others > 0);
    let around = others.map_or(0.0, |others| {
        // Fewer units are as many times surer.
        let surer = to_f32(units) / to_f32(others);
        by_bytes(bytes.saturating_sub(taken), others, rates).exp() * surer
    });
    (all.exp().midpoint(around)).ln()
}

/// Bytes to a unit in the last rows in front of a hole, and in the first ones behind it.
type Rates = (Option<f32>, Option<f32>);

/// Bytes to a unit in the hole, and by how much they are usually off from that, as a logarithm.
fn expected(rates: Rates) -> (f32, f32) {
    /// By how much they are when both sides have as many, and by what share of the logarithm of
    /// how many times more one of them has. Of 2,007 holes half were off by less than 0.016
    /// where the two differed by less than a twentieth, and by less than 0.175 where one had
    /// half as many again.
    const ALIKE: f32 = 0.02;
    const UNLIKE: f32 = 0.25;

    match rates {
        (Some(above), Some(below)) => (
            above.midpoint(below),
            ALIKE + UNLIKE * (above / below).ln().abs(),
        ),
        (rate, None) | (None, rate) => (rate.unwrap_or(1.0), ALIKE + UNLIKE),
    }
}

/// The logarithm of how many times more bytes are gone than so many `units` have at
/// `rate` bytes to a unit.
fn excess(bytes: u64, units: usize, rate: f32) -> f32 {
    let bytes = to_f32(usize::try_from(bytes).unwrap_or(usize::MAX));
    (bytes.max(1.0) / (to_f32(units.max(1)) * rate).max(1.0)).ln()
}
