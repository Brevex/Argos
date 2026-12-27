//! Puts a photograph together around what is gone of it.
//!
//! Of a photograph whose middle was written over, the beginning says what it is
//! and the end is still its data. The header states how many units it has. So the
//! units of the end are counted from the last one back, and each has its place in
//! the picture, whatever became of those in between ([`tail`]).
//!
//! An end belongs to a beginning when two things say so that know nothing of each
//! other: the bytes that lie between the two are as many as the missing units
//! take, and the thumbnail shows what the end does.
//!
//! The data of the end says how much brighter each block is than the one before
//! it, and that one is gone. The thumbnail says how bright they are on the whole.
//! [`compose`] writes the file: every bit of the data as the medium has it, and
//! plain grey for what is gone.

use std::io::{Cursor, Read, Seek};
use std::iter;
use std::ops::Range;

use super::blocks::is_blank;
use super::entropy::{self, DcValues, Header, Level, Place, ScanStop, Spread};
use super::evidence::{Guide, Look, Shown, Sketch, WINDOW_UNITS, count, median, real};
use super::join::{self, MAX_UNITS, Photograph, TORN};
use super::raster::Raster;
use super::reassemble::{Assembled, Cost};
use super::strands::{Ending, Endings};
use super::{SECTOR_BYTES, Scratch, Verdict, decode, jpeg};
use crate::finding::{ByteOffset, ByteRange, Rest, Spans};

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

/// Bytes in which a decoder that is let in at the beginning of some data finds where a
/// unit begins. In 226 of 228 ends it took no more than two sectors.
const ENTERED: u64 = 3 * SECTOR_BYTES as u64;

/// The end of a photograph whose middle is gone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tail {
    /// Its bytes, from the first on that the file has.
    pub range: ByteRange,
    /// How the photograph goes on with it. It begins with the extent behind those of
    /// the beginning.
    pub rest: Rest,
    /// Bytes of the photograph between its beginning and this.
    pub gap: u64,
    /// Bytes of the beginning that the file has, in the order of the photograph.
    pub beginning: u64,
}

/// A photograph with grey where some of it is gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Composed {
    /// The file.
    pub bytes: Vec<u8>,
    /// The rows of pixels of which some or all is gone: the first of them, and the
    /// one behind the last.
    pub missing_rows: Vec<[u32; 2]>,
    /// Bytes of the first part that are in it.
    beginning: u64,
    /// Units of the picture that are gone.
    missing: Vec<Range<usize>>,
}

/// Makes the file of a photograph whose `extents` hold `data`, and which goes on
/// with `rests` behind what is gone.
///
/// The header and the data are what the medium has, bit by bit. What is gone has
/// the shortest code there is for grey, in the coding of the photograph.
///
/// `None` when the parts do not decode as units of one image, or when its coding
/// cannot say grey.
#[must_use]
pub fn compose(
    data: &[u8],
    extents: &[ByteRange],
    rests: &[Rest],
    scratch: &mut Scratch,
) -> Option<Composed> {
    let end = data.len() as u64;
    let header = Header::read(&mut Cursor::new(data), ByteOffset::new(0), end, scratch);
    let (header, first) = header.ok()??;
    let interval = u32::from(header.restart_interval());
    if count(header.units()) > MAX_UNITS {
        return None;
    }
    let mut file = BitWriter::behind(data.get(..usize::try_from(first.at()).ok()?)?);
    let mut missing: Vec<Range<u32>> = Vec::new();
    let mut last = first;
    let mut beginning = 0;
    for part in 0..=rests.len() {
        let rest = part.checked_sub(1).map(|rest| rests[rest]);
        let extent = rest.map_or(Some(0), |rest| usize::try_from(rest.extent).ok())?;
        let next = match rests.get(part) {
            Some(next) => usize::try_from(next.extent).ok()?,
            None => extents.len(),
        };
        let length = |extents: &[ByteRange]| -> Option<usize> {
            usize::try_from(extents.iter().map(|extent| extent.len).sum::<u64>()).ok()
        };
        let start = length(extents.get(..extent)?)?;
        let part = data.get(start..start.checked_add(length(extents.get(extent..next)?)?)?)?;
        let from = match rest {
            None => first,
            Some(rest) => {
                let is_behind = last.unit() < rest.unit && rest.unit < header.units();
                // Behind a marker the data begins anew, and nowhere else can it be
                // entered in an image that has them.
                let is_whole = rest.skipped_bits == 0 && rest.unit.is_multiple_of(interval.max(1));
                if !is_behind || interval > 0 && !is_whole {
                    return None;
                }
                missing.push(last.unit()..rest.unit);
                file.fill(&header, &last, rest.unit, rest.dc_values)?;
                let Rest {
                    skipped_bits: skipped,
                    unit,
                    dc_values,
                    ..
                } = rest;
                Place::within(part, skipped, unit, dc_values, &header)?
            }
        };
        let medium_at = extents.get(extent)?.start.get();
        last = Units::read(part, &header, from, medium_at, scratch)?.last();
        file.copy(part, &from, &last);
        if rest.is_none() {
            beginning = last.at();
        }
    }
    if last.unit() < header.units() {
        missing.push(last.unit()..header.units());
        file.fill(&header, &last, header.units(), DcValues::default())?;
    }
    let (across, (_, rows)) = (header.across(), header.unit_size());
    let (_, height) = header.dimensions();
    let rows_of = |units: &Range<u32>| {
        let first = units.start / across * rows;
        let behind = units.end.div_ceil(across).saturating_mul(rows);
        [first, behind.min(height)]
    };
    Some(Composed {
        bytes: file.finish(),
        missing_rows: missing.iter().map(rows_of).collect(),
        beginning,
        missing: missing
            .into_iter()
            .map(|units| count(units.start)..count(units.end))
            .collect(),
    })
}

/// Looks for the end of `photograph`, of which `head` holds the beginning and
/// whose middle is gone.
///
/// `endings` are where images end in the leftovers of the medium that have its
/// coding, and `taken` are bytes that somebody has.
pub fn tail<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    head: &[ByteRange],
    endings: &Endings<'_>,
    taken: &Spans,
    scratch: &mut Scratch,
) -> (Option<Tail>, Cost) {
    let mut search = Search {
        src,
        scratch,
        photograph,
        taken,
        cost: Cost::default(),
    };
    let tail = search.run(head, endings);
    (tail, search.cost)
}

/// Units that were decoded one after the other from bytes in memory.
struct Units {
    looks: Vec<Look>,
    spreads: Vec<Spread>,
    /// The place in front of the first, and the one behind each.
    places: Vec<Place>,
    stop: ScanStop,
    /// The first byte that was not read.
    end: u64,
}

impl Units {
    /// None yet, in front of the place `from`.
    fn none(from: Place) -> Self {
        Self {
            looks: Vec::new(),
            spreads: Vec::new(),
            places: vec![from],
            stop: ScanStop::Broke,
            end: from.at(),
        }
    }

    /// Decodes `bytes`, which lie at `medium_at` of the medium, from the place
    /// `from` on.
    fn read(
        bytes: &[u8],
        header: &Header,
        from: Place,
        medium_at: u64,
        scratch: &mut Scratch,
    ) -> Option<Self> {
        let into = from.at();
        let bytes = bytes.get(usize::try_from(into).ok()?..)?;
        let sector_at = medium_at.wrapping_add(into).wrapping_neg() % SECTOR_BYTES as u64;
        let level = header.levels();
        let mut units = Self::none(from);
        let outcome = entropy::follow(
            &mut Cursor::new(bytes),
            header,
            from.moved(0),
            sector_at,
            bytes.len() as u64,
            scratch,
            |unit| {
                let behind = unit.behind.moved(into + unit.behind.at());
                units.places.push(behind);
                units.spreads.push(unit.spread);
                units.looks.push(Look {
                    level: level(&unit.sums),
                    edges: unit.edges,
                });
                units.looks.len() < MAX_UNITS || unit.behind.unit() == header.units()
            },
        );
        let outcome = outcome.ok()?;
        (units.stop, units.end) = (outcome.stop, into + outcome.end.get());
        Some(units)
    }

    fn len(&self) -> usize {
        self.looks.len()
    }

    /// The place in front of the first one.
    fn first(&self) -> Place {
        self.places[0]
    }

    /// The place behind the last one.
    fn last(&self) -> Place {
        self.places[self.len()]
    }

    /// Leaves the first `count` of them out.
    fn cut(&mut self, count: usize) {
        self.looks.drain(..count);
        self.spreads.drain(..count);
        self.places.drain(..count);
    }

    /// How many of them end behind the byte `at`.
    fn behind(&self, at: usize) -> usize {
        let is_before = |end: &Place| end.bit() <= at as u64 * 8;
        self.len() - self.places[1..].partition_point(is_before)
    }

    /// Bytes to a unit over those in `units`, as many as there are.
    fn rate(&self, units: Range<usize>) -> Option<f32> {
        let units = units.start..units.end.min(self.len());
        let bits = self.places.get(units.end)?.bit() - self.places.get(units.start)?.bit();
        let bytes = real(usize::try_from(bits / 8).ok()?);
        (!units.is_empty()).then(|| bytes / real(units.len()))
    }
}

/// The search for the end of one photograph.
struct Search<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    photograph: &'a Photograph,
    taken: &'a Spans,
    cost: Cost,
}

/// The beginning of the photograph.
struct Head {
    extents: Vec<ByteRange>,
    bytes: Vec<u8>,
    units: Units,
    /// Where on the medium its last whole unit ends.
    end: u64,
    /// Bytes to a unit in its last rows. `None` when it has no units.
    rate: Option<f32>,
}

impl Head {
    /// Bytes to a unit in what lies between it and data that has so many at its
    /// beginning.
    fn rate_up_to(&self, rate: f32) -> f32 {
        self.rate.map_or(rate, |own| own.midpoint(rate))
    }
}

/// Data that ends with an image, and the units that it has.
struct Back {
    /// Where on the medium the bytes lie.
    start: u64,
    bytes: Vec<u8>,
    /// Which byte of these the places of the units are counted from.
    from: usize,
    units: Units,
}

impl Back {
    /// Which byte the first of the units begins in, and how many bits of it lie in front
    /// of them.
    fn begins(&self) -> Option<(usize, u8)> {
        let place = self.units.first();
        let at = self.from + usize::try_from(place.at()).ok()?;
        if place.left() == 0 {
            return Some((at, 0));
        }
        let (at, _) = last_data_byte(&self.bytes, at)?;
        Some((at, u8::try_from(8 - place.left()).ok()?))
    }

    /// The same as a place of the medium.
    fn begins_at(&self) -> Option<u64> {
        Some(self.start + self.begins()?.0 as u64)
    }
}

/// The end of a cluster at which data may begin to be the photograph's.
struct Border {
    /// Which byte of the data it is.
    at: usize,
    /// Units behind it.
    own: usize,
    /// How much the pixels speak against going on there.
    torn: f32,
}

impl Border {
    /// Whether the picture goes on at the one of `borders` at `index`.
    ///
    /// The pixels say less than nothing at any end of a cluster within a picture, and
    /// more so where it has more texture. So they are held against what they say at the
    /// next few.
    fn goes_on(borders: &[Self], index: usize) -> bool {
        /// The share of it that they say where the picture goes on, at the least. They
        /// do so at 97 of 100 ends of clusters within a photograph, and did at one of
        /// 198 borders with data of another photograph in front of them. That one lay in
        /// a plain picture.
        const SHARE: f32 = 0.3;
        const NEXT: usize = 4;

        let next = borders.iter().skip(index + 1).take(NEXT);
        let mut next: Vec<f32> = next.map(|border| border.torn).collect();
        let usual = median(&mut next).min(0.0);
        (borders.get(index)).is_some_and(|border| border.torn < SHARE * usual)
    }
}

/// An end that may be the photograph's.
struct Candidate {
    range: ByteRange,
    bytes: Vec<u8>,
    rest: Rest,
    gap: u64,
}

impl<R: Read + Seek> Search<'_, R> {
    fn run(&mut self, extents: &[ByteRange], endings: &Endings<'_>) -> Option<Tail> {
        let head = self.head(extents)?;
        let header = self.photograph.header();
        let thumbnail = self.photograph.thumbnail()?;
        let looks = &head.units.looks;
        // When the beginning does not say how the thumbnail lies, the end has to.
        let sketches = match Sketch::choose(thumbnail, header, looks, looks.len()) {
            Some(sketch) => vec![sketch],
            None => Sketch::of(thumbnail, header).collect(),
        };
        let views = sketches.iter();
        let views = views.map(|sketch| Guide::new(header, Some(sketch), looks, looks.len()));
        let views: Vec<Guide<'_>> = views.collect();

        let near = self.near(&head, endings);
        near.iter().find_map(|ending| {
            let candidate = self.candidate(&head, &views, endings, ending)?;
            self.placed(&head, &candidate)
        })
    }

    /// Reads the beginning of the photograph again.
    ///
    /// Up to where the second row shows whose data it is nothing but a fault does.
    /// So of a beginning that ends before that nothing counts but the header.
    fn head(&mut self, extents: &[ByteRange]) -> Option<Head> {
        const LEAST_ROWS: usize = 2;

        let (header, first) = (self.photograph.header(), self.photograph.data_place());
        let start = extents.first()?.start;
        let mut extents = extents.to_vec();
        let mut bytes = self.read(&extents)?;
        self.cost.path_decodes = self.cost.path_decodes.saturating_add(1);
        self.cost.path_bytes = self.cost.path_bytes.saturating_add(bytes.len() as u64);
        let mut units = Units::read(&bytes, header, first, start.get(), self.scratch)?;
        let across = self.photograph.across();
        if units.len() < LEAST_ROWS * across {
            bytes.truncate(usize::try_from(first.at()).ok()?);
            extents = vec![ByteRange::new(start, first.at())];
            units = Units::none(first);
        }
        let last = extents.last()?.end_saturating().get();
        let end = last.checked_sub(bytes.len() as u64 - units.last().at())?;
        let known = units.len();
        Some(Head {
            extents,
            end,
            rate: units.rate(known.saturating_sub(4 * across)..known),
            bytes,
            units,
        })
    }

    /// The bytes in `extents`, when a photograph can be as large.
    fn read(&mut self, extents: &[ByteRange]) -> Option<Vec<u8>> {
        let mut stream = Assembled::new(self.src, extents);
        let length = usize::try_from(stream.len()).ok()?;
        if length > decode::MAX_DECODE_BYTES {
            return None;
        }
        let mut bytes = Vec::with_capacity(length);
        stream.read_to_end(&mut bytes).ok()?;
        (bytes.len() == length).then_some(bytes)
    }

    /// The endings behind `head` that can be the photograph's by what the index says
    /// of them, the likeliest first.
    fn near(&self, head: &Head, endings: &Endings<'_>) -> Vec<Ending> {
        /// Most that are read. Many of them are the ends of small images, which are
        /// read in no time.
        const MOST: usize = 8;
        /// How many times more bytes the units that are missing may have than those
        /// in the last rows of the beginning: below a sky may lie a meadow.
        const BUSIER: f32 = 8.0;
        /// Bytes to a unit that any photograph may have.
        const LEAST_RATE: f32 = 16.0;
        /// How far from what is expected the bytes in between are at the most, as a
        /// logarithm.
        const LOOSE: f32 = 1.0;
        /// Places of an ending at which it is asked.
        const PLACES: u32 = 16;

        let missing = self.photograph.total() - head.units.len();
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a distance, of which no such digit counts"
        )]
        let reach = (real(missing) * head.rate_up_to(0.0).max(LEAST_RATE) * BUSIER) as u64;
        let most = u32::try_from(missing.saturating_sub(1)).unwrap_or(u32::MAX);
        let near = endings.within(head.end..head.end.saturating_add(reach));
        let mut near: Vec<(f32, Ending)> = near
            .filter_map(|ending| {
                let place = |share: u32| endings.last_units(ending, most / PLACES * share);
                let places = (1..=PLACES).map(|share| (place(share), place(share - 1)));
                let excess = places.filter_map(|((at, units), (next, fewer))| {
                    let rate = real(usize::try_from(next.checked_sub(at)?).ok()?)
                        / real(count(units.checked_sub(fewer).filter(|units| *units > 0)?));
                    let gap = at.checked_sub(head.end)?;
                    let gone = missing.checked_sub(count(units))?;
                    Some(excess(gap, gone, head.rate_up_to(rate)).abs())
                });
                let least = excess.fold(f32::MAX, f32::min);
                (least <= LOOSE).then_some((least, *ending))
            })
            .collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        near.truncate(MOST);
        near.into_iter().map(|(_, ending)| ending).collect()
    }

    /// The data in front of `ending`, as far back as it decodes and can be the
    /// photograph's.
    fn back(&mut self, head: &Head, endings: &Endings<'_>, ending: &Ending) -> Option<Back> {
        let most = self.most(head);
        let (at, _) = endings.last_units(ending, u32::try_from(most).ok()?);
        let sector = |at: u64| at - at % SECTOR_BYTES as u64;
        let behind = head.extents.last()?.end_saturating().get();
        let start = sector(at).max(behind.next_multiple_of(SECTOR_BYTES as u64));
        let range = ByteRange::new(
            ByteOffset::new(start),
            ending.end().checked_sub(start).filter(|len| *len > 0)?,
        );
        if self.taken.overlaps(range) {
            return None;
        }
        let bytes = self.read(&[range])?;
        self.cost.hypotheses = self.cost.hypotheses.saturating_add(1);
        self.cost.probe_bytes = self.cost.probe_bytes.saturating_add(range.len);

        // What was erased or never written has no data, and none in front of it is
        // that of this ending.
        let sectors = bytes.as_chunks().0;
        let blank = sectors.iter().rposition(is_blank::<SECTOR_BYTES>);
        let written = blank.map_or(0, |last| (last + 1) * SECTOR_BYTES);
        self.units_from(start, bytes, written, most)
    }

    /// The most units that the end of the photograph can have. One is gone at least.
    fn most(&self, head: &Head) -> usize {
        self.photograph.total() - head.units.len() - 1
    }

    /// The part of `ending` that is the end of the photograph, when one is by any of
    /// the `views` of its thumbnail.
    fn candidate(
        &mut self,
        head: &Head,
        views: &[Guide<'_>],
        endings: &Endings<'_>,
        ending: &Ending,
    ) -> Option<Candidate> {
        let mut back = self.back(head, endings, ending)?;
        let shown = views
            .iter()
            .filter_map(|guide| Some((self.shown(guide, &back.units.looks)?, guide)));
        let (shown, guide) = shown.max_by(|one, other| one.0.tells.total_cmp(&other.0.tells))?;
        if shown.tells < LEAST_TOLD {
            return None;
        }
        let values = self.fitted(&mut back.units, shown.off)?;
        let at = self.border(head, &back, values, &shown)?;
        let mut back = self.units_from(back.start, back.bytes, at, self.most(head))?;
        let off = self.shown(guide, &back.units.looks)?.off;
        let values = self.fitted(&mut back.units, off)?;
        self.weighed(head, &back, values, shown.tells)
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
    fn border(&self, head: &Head, back: &Back, values: DcValues, shown: &Shown) -> Option<usize> {
        /// What a window may tell against the photograph besides what a plain one does.
        /// Another shot of the scene tells less than that, and so goes on to where the
        /// beginning ends. Nothing lies between the two then.
        const SLACK: f32 = 0.4;
        /// By how much less the pixels count than the evidence. Along a line of them all
        /// windows tell nearly the same.
        const ALIKE: f32 = 10.0;

        let (units, total) = (&back.units, self.photograph.total());
        let raster = self.alone(head, back, values)?;
        let grids = self.photograph.grids();
        let entered = back.begins_at()?;
        let first = grids.floor(entered);
        let ends = iter::successors(Some(first), |end| Some(grids.next(*end)));
        let ends = ends.map_while(|end| usize::try_from(end.saturating_sub(back.start)).ok());
        let ends = ends.map(|at| (at, units.behind(at.saturating_sub(back.from))));
        let ends = ends.take_while(|(_, own)| *own > 0);
        let borders = ends.map(|(at, own)| Border {
            at,
            own,
            torn: raster.torn(total - own..total),
        });
        let mut borders: Vec<Border> = borders.collect();
        // What was entered anywhere but at the beginning of a cluster begins with other
        // data as a rule, which decodes for some sectors by chance. In an image with
        // markers it is entered at the first of them.
        let is_at_one =
            entered - first < ENTERED || self.photograph.header().restart_interval() > 0;
        if !is_at_one && borders.len() > 1 && !Border::goes_on(&borders, 1) {
            borders.drain(..1);
        }
        // Where the picture is torn something else ends.
        let is_torn = |border: &Border| {
            let goes_on = || (self.photograph).goes_on(&units.looks, units.len() - border.own);
            join::is_torn(border.torn, goes_on)
        };
        if let Some(last) = borders.iter().rposition(is_torn) {
            borders.drain(..last);
        }

        let says = |index: usize| {
            let Border { own, torn, .. } = borders[index];
            shown.last(own) + SLACK * real(own / WINDOW_UNITS) + torn / ALIKE
        };
        let best = (0..borders.len()).max_by(|one, other| says(*one).total_cmp(&says(*other)))?;
        // In front of the first nothing decodes, or the picture is torn there. Nothing
        // marks any other.
        if best > 0 && Border::goes_on(&borders, best) {
            return None;
        }
        // Clusters of two volumes can end a sector apart, and nothing tells those two ends
        // from each other.
        let at = borders[best].at;
        let near = borders[best..].iter().map(|border| border.at);
        near.take_while(|end| ((end - at) as u64) < ENTERED).last()
    }

    /// The picture that `back` shows alone when its first unit goes on from `values`:
    /// the last units of the photograph with grey in front of them.
    fn alone(&self, head: &Head, back: &Back, values: DcValues) -> Option<Raster> {
        let (header, data) = (self.photograph.header(), self.photograph.data_place());
        let first = self.photograph.total().checked_sub(back.units.len())?;
        let (at, skipped) = back.begins()?;
        let (bytes, last) = (back.bytes.get(at..)?, back.units.last());
        let unit = u32::try_from(first).ok()?;
        let place = Place::within(bytes, skipped, unit, values, header)?;

        let known = head.bytes.get(..usize::try_from(data.at()).ok()?)?;
        let mut file = BitWriter::behind(known);
        file.fill(header, &data, unit, values)?;
        let last_at = (back.from as u64 + last.at()).checked_sub(at as u64)?;
        file.copy(bytes, &place, &last.moved(last_at));
        let raster = Raster::decode(&file.finish(), header)?;
        Some(raster.without(std::slice::from_ref(&(0..first))))
    }

    /// What `looks` show when they are the last units of the photograph.
    fn shown(&self, guide: &Guide<'_>, looks: &[Look]) -> Option<Shown> {
        let first = self.photograph.total().checked_sub(looks.len())?;
        guide.shown_from_the_end(looks, first)
    }

    /// Decodes `bytes`, which lie at `start` of the medium, to the end of the image,
    /// from the first place behind the byte `at` on from which that can be done.
    /// Leaves out all but the last `most` units.
    fn units_from(&mut self, start: u64, bytes: Vec<u8>, at: usize, most: usize) -> Option<Back> {
        /// Places that are tried. Decoders that were let in at different bits can
        /// agree on a wrong place, and come to a fault soon.
        const MOST: usize = 64;

        let header = self.photograph.header();
        let any = header.of_any_image();
        let interval = u32::from(header.restart_interval());
        let into = usize::try_from(start % SECTOR_BYTES as u64).ok()?;
        let mut at = at;
        for _ in 0..MOST {
            let (from, place) = if interval > 0 {
                let marker =
                    |pair: &[u8]| pair[0] == 0xFF && (jpeg::RST0..=jpeg::RST7).contains(&pair[1]);
                let from = at + bytes.get(at..)?.windows(2).position(marker)?;
                let unit = (u32::from(bytes[from + 1] - jpeg::RST0) + 1) * interval;
                let place = Place::within(&bytes[from..], 0, unit, DcValues::default(), header);
                (from, place)
            } else {
                let from = (into + at).next_multiple_of(SECTOR_BYTES) - into;
                (from, entropy::enter(bytes.get(from..)?, &any, self.scratch))
            };
            at = from + 1;
            let Some(place) = place else { continue };
            let medium_at = start + from as u64;
            let mut units = Units::read(&bytes[from..], &any, place, medium_at, self.scratch)?;
            let end = from.checked_add(usize::try_from(units.end).ok()?)?;
            if units.stop == ScanStop::Short && end == bytes.len() {
                units.cut(units.len().saturating_sub(most));
                return Some(Back {
                    start,
                    bytes,
                    from,
                    units,
                });
            }
            // What is not the image's lies in front of the fault, or it was entered
            // at a wrong place.
            at = at.max(end.saturating_sub(SECTOR_BYTES - 1));
        }
        None
    }

    /// The end of the photograph that `back` is when its first unit goes on from
    /// `values`. `None` when the bytes and the units that are gone do not go together,
    /// or not as well as they have to for one that `tells` no more.
    fn weighed(&self, head: &Head, back: &Back, values: DcValues, tells: f32) -> Option<Candidate> {
        let (total, across) = (self.photograph.total(), self.photograph.across());
        let first = total.checked_sub(back.units.len())?;
        let missing = first.checked_sub(head.units.len())?;
        // By less than a row nobody can tell how many bytes a unit takes there.
        if missing == 0 || back.units.len() < across {
            return None;
        }
        let begins = back.begins_at()?;
        let gap = begins.checked_sub(head.end)?;
        let rate = head.rate_up_to(back.units.rate(0..4 * across)?);
        let excess = excess(gap, missing, rate);
        let most = MOST_EXCESS - LESS_EXCESS * real(missing) / real(total);
        let least = match head.rate {
            Some(_) => LEAST_EXCESS,
            None => LEAST_EXCESS - UNKNOWN_ABOVE,
        };
        let is_enough = tells >= LEAST_TOLD + TOLD_BY_EXCESS * excess * excess;
        if !is_enough || !(least..=most).contains(&excess) {
            return None;
        }

        let (at, skipped) = back.begins()?;
        let bytes = back.bytes[at..].to_vec();
        Some(Candidate {
            range: ByteRange::new(ByteOffset::new(begins), bytes.len() as u64),
            bytes,
            rest: Rest {
                extent: u32::try_from(head.extents.len()).ok()?,
                unit: u32::try_from(first).ok()?,
                skipped_bits: skipped,
                dc_values: values,
            },
            gap,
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
        let (unfit, room) = header.room(&units.spreads)?;
        units.cut(unfit);
        let mut values = units.first().values();
        let raised = self.values(off);
        for ((value, raised), (least, most)) in values.iter_mut().zip(raised).zip(room) {
            *value = value.wrapping_add(raised.clamp(least, most));
        }
        Some(values)
    }

    /// The DC values that raise the levels of what goes on from them by `off`.
    fn values(&self, off: Level) -> DcValues {
        let mut values = DcValues::default();
        for (component, step) in self.photograph.header().steps().into_iter().enumerate() {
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

    /// The photograph with `candidate`, unless their pixels say that they are not of
    /// one picture.
    fn placed(&mut self, head: &Head, candidate: &Candidate) -> Option<Tail> {
        let composed = self.composed(head, candidate)?;
        let [gone] = composed.missing.as_slice() else {
            return None;
        };
        // When less than a row is gone, what is below it touches what is above.
        if gone.len() < self.photograph.across() {
            let raster = Raster::decode(&composed.bytes, self.photograph.header())?;
            let raster = raster.without(&composed.missing);
            if raster.torn(gone.end..self.photograph.total()) > TORN {
                return None;
            }
        }
        Some(Tail {
            range: candidate.range,
            rest: candidate.rest,
            gap: candidate.gap,
            beginning: composed.beginning,
        })
    }

    /// Makes the file of the photograph with `candidate`. `None` when it is no image
    /// to who reads it from the first byte on.
    fn composed(&mut self, head: &Head, candidate: &Candidate) -> Option<Composed> {
        let known = head.extents.iter().copied();
        let extents: Vec<ByteRange> = known.chain([candidate.range]).collect();
        let mut data = head.bytes.clone();
        data.extend_from_slice(&candidate.bytes);
        let composed = compose(&data, &extents, &[candidate.rest], self.scratch)?;
        self.cost.exact_decodes = self.cost.exact_decodes.saturating_add(1);
        self.cost.exact_bytes = self
            .cost
            .exact_bytes
            .saturating_add(composed.bytes.len() as u64);
        let length = composed.bytes.len() as u64;
        let verdict = jpeg::validate(
            &mut Cursor::new(&composed.bytes),
            ByteOffset::new(0),
            length,
            self.scratch,
        );
        let is_whole = matches!(verdict, Ok(Verdict::Whole(whole)) if whole == length);
        is_whole.then_some(composed)
    }
}

/// The logarithm of how many times more bytes are gone than so many `units` have at
/// `rate` bytes to a unit.
fn excess(bytes: u64, units: usize, rate: f32) -> f32 {
    let bytes = real(usize::try_from(bytes).unwrap_or(usize::MAX));
    (bytes.max(1.0) / (real(units.max(1)) * rate).max(1.0)).ln()
}

/// Writes entropy-coded data bit by bit. Source: T.81 §F.1.2.3, for the byte that
/// follows each `0xFF`.
struct BitWriter {
    out: Vec<u8>,
    /// Bits that do not fill a byte yet, the last ones of it.
    held: u32,
    bits: u32,
}

impl BitWriter {
    /// Goes on behind the bytes of a header.
    fn behind(header: &[u8]) -> Self {
        Self {
            out: header.to_vec(),
            held: 0,
            bits: 0,
        }
    }

    /// Writes the last `bits` of `value`, 16 at the most.
    fn push(&mut self, value: u32, bits: u32) {
        debug_assert!(bits <= 16, "{bits} bits do not fit beside those held");
        self.held = (self.held << bits) | (value & ((1 << bits) - 1));
        self.bits += bits;
        while self.bits >= 8 {
            self.bits -= 8;
            #[expect(clippy::cast_possible_truncation, reason = "one byte of them is taken")]
            let byte = (self.held >> self.bits) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00);
            }
        }
        self.held &= (1 << self.bits) - 1;
    }

    /// Fills the last byte with ones, as T.81 §F.1.2.3 has it.
    fn align(&mut self) {
        if self.bits > 0 {
            let left = 8 - self.bits;
            self.push(u32::MAX, left);
        }
    }

    fn marker(&mut self, code: u8) {
        self.align();
        self.out.extend([0xFF, code]);
    }

    /// Copies the data of `bytes` between two places of it.
    fn copy(&mut self, bytes: &[u8], from: &Place, to: &Place) {
        let place = |place: &Place| usize::try_from(place.at()).unwrap_or(usize::MAX);
        let (mut at, end) = (place(from), place(to));
        if from.left() > 0 {
            let byte = last_data_byte(bytes, at).map_or(0, |(_, byte)| u32::from(byte));
            if at == end {
                // Both lie in one byte.
                let bits = from.left() - to.left();
                self.push(byte >> to.left(), bits);
                return;
            }
            self.push(byte, from.left());
        }
        // The last byte that is not all of it.
        let part = last_data_byte(bytes, end).filter(|_| to.left() > 0 && end > at);
        let whole = part.map_or(end, |(at, _)| at);
        if self.bits == 0 {
            self.out.extend(bytes.get(at..whole).unwrap_or_default());
        } else {
            while let Some(byte) = bytes.get(at..whole).and_then(<[u8]>::first) {
                self.push(u32::from(*byte), 8);
                at += 1 + usize::from(*byte == 0xFF);
            }
        }
        if let Some((_, byte)) = part {
            self.push(u32::from(byte) >> to.left(), 8 - to.left());
        }
    }

    /// Writes plain grey from the place `from` up to `unit`, the last of it so that the
    /// data there can go on from `values`.
    fn fill(&mut self, header: &Header, from: &Place, unit: u32, values: DcValues) -> Option<()> {
        /// Units that it can take to get from grey to `values`. With the tables of
        /// nearly all images it is one.
        const MOST: u32 = 16;

        let mut grey = DcValues::default();
        let lead = (1..=MOST).find(|_| {
            header.write_plain(&mut grey, &values, |_, _| {});
            grey == values
        })?;
        let interval = u32::from(header.restart_interval());
        let mut last = from.values();
        for at in from.unit()..unit {
            if interval > 0 && at > 0 && at.is_multiple_of(interval) {
                let number = u8::try_from((at / interval - 1) % 8).unwrap_or(0);
                self.marker(jpeg::RST0 + number);
                last = DcValues::default();
            }
            let goal = if unit - at <= lead {
                values
            } else {
                DcValues::default()
            };
            header.write_plain(&mut last, &goal, |value, bits| self.push(value, bits))?;
        }
        if interval > 0 {
            // The marker is the first of what follows.
            self.align();
            return Some(());
        }
        (last == values).then_some(())
    }

    fn finish(mut self) -> Vec<u8> {
        self.marker(jpeg::EOI);
        self.out
    }
}

/// The byte of data that ends in front of `at`, and where it begins: one byte before,
/// or two when it is an `0xFF`.
fn last_data_byte(bytes: &[u8], at: usize) -> Option<(usize, u8)> {
    let before = bytes.get(..at)?;
    match before {
        [.., 0xFF, 0x00] => Some((at - 2, 0xFF)),
        [.., byte] => Some((at - 1, *byte)),
        [] => None,
    }
}
