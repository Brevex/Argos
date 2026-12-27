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

use std::io::{Read, Seek};
use std::iter;

use super::blocks::is_blank;
use super::compose::{Composed, Entered, Units, compose};
use super::entropy::{DcValues, Level};
use super::evidence::{Guide, Look, Shown, Sketch, WINDOW_UNITS, count, median, real};
use super::join::{self, Photograph, TORN};
use super::raster::Raster;
use super::reassemble::{Assembled, Cost};
use super::strands::{Ending, Endings};
use super::{SECTOR_BYTES, Scratch, decode};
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

/// The end of a cluster at which data may begin to be a photograph's.
pub(super) struct Border {
    /// Which byte of the data it is.
    pub(super) at: usize,
    /// Units behind it.
    own: usize,
    /// How much the pixels speak against going on there.
    torn: f32,
}

impl Border {
    /// Those in `back`, from the last one on at which something else ends.
    ///
    /// The last unit of `back` is the one in front of unit `total` of a picture as wide as
    /// `photograph`, and `raster` shows it there.
    pub(super) fn all(
        photograph: &Photograph,
        back: &Entered<'_>,
        raster: &Raster,
        total: usize,
    ) -> Option<Vec<Self>> {
        let (units, grids) = (&back.units, photograph.grids());
        let entered = back.begins_at()?;
        let first = grids.floor(entered);
        let ends = iter::successors(Some(first), |end| Some(grids.next(*end)));
        let ends = ends.map_while(|end| usize::try_from(end.saturating_sub(back.start)).ok());
        let ends = ends.map(|at| (at, units.behind(at.saturating_sub(back.from))));
        let ends = ends.take_while(|(_, own)| *own > 0);
        let borders = ends.map(|(at, own)| Self {
            at,
            own,
            torn: raster.torn(total - own..total),
        });
        let mut borders: Vec<Self> = borders.collect();
        // What was entered anywhere but at the beginning of a cluster begins with other
        // data as a rule, which decodes for some sectors by chance. In an image with
        // markers it is entered at the first of them.
        let is_at_one = entered - first < ENTERED || photograph.header().restart_interval() > 0;
        if !is_at_one && borders.len() > 1 && !Self::goes_on(&borders, 1) {
            borders.drain(..1);
        }
        // Where the picture is torn something else ends.
        let is_torn = |border: &Self| {
            let goes_on = || photograph.goes_on(&units.looks, units.len() - border.own);
            join::is_torn(border.torn, goes_on)
        };
        if let Some(last) = borders.iter().rposition(is_torn) {
            borders.drain(..last);
        }
        Some(borders)
    }

    /// The byte from which on data is a photograph's when the first of `borders` is the
    /// one where that begins.
    ///
    /// Clusters of two volumes can end a sector apart, and nothing tells those two ends
    /// from each other. So it is the last one near there.
    pub(super) fn begin(borders: &[Self]) -> Option<usize> {
        let first = borders.first()?.at;
        let near = borders.iter().map(|border| border.at);
        near.take_while(|at| ((at - first) as u64) < ENTERED).last()
    }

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

    /// The data in front of `ending`, as far back as it can be the photograph's, and
    /// where on the medium it lies.
    fn back(
        &mut self,
        head: &Head,
        endings: &Endings<'_>,
        ending: &Ending,
    ) -> Option<(u64, Vec<u8>)> {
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
        Some((start, bytes))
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
        let (start, bytes) = self.back(head, endings, ending)?;
        // What was erased or never written has no data, and none in front of it is
        // that of this ending.
        let sectors = bytes.as_chunks().0;
        let blank = sectors.iter().rposition(is_blank::<SECTOR_BYTES>);
        let written = blank.map_or(0, |last| (last + 1) * SECTOR_BYTES);
        let mut back = self.entered(head, start, &bytes, written)?;
        let shown = views
            .iter()
            .filter_map(|guide| Some((self.shown(guide, &back.units.looks)?, guide)));
        let (shown, guide) = shown.max_by(|one, other| one.0.tells.total_cmp(&other.0.tells))?;
        if shown.tells < LEAST_TOLD {
            return None;
        }
        let values = self.fitted(&mut back.units, shown.off)?;
        let at = self.border(head, &back, values, &shown)?;
        let mut back = self.entered(head, start, &bytes, at)?;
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
    fn border(
        &self,
        head: &Head,
        back: &Entered<'_>,
        values: DcValues,
        shown: &Shown,
    ) -> Option<usize> {
        /// What a window may tell against the photograph besides what a plain one does.
        /// Another shot of the scene tells less than that, and so goes on to where the
        /// beginning ends. Nothing lies between the two then.
        const SLACK: f32 = 0.4;
        /// By how much less the pixels count than the evidence. Along a line of them all
        /// windows tell nearly the same.
        const ALIKE: f32 = 10.0;

        let raster = self.alone(head, back, values)?;
        let borders = Border::all(self.photograph, back, &raster, self.photograph.total())?;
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
        Border::begin(&borders[best..])
    }

    /// The picture that `back` shows alone when its first unit goes on from `values`:
    /// the last units of the photograph with grey in front of them.
    fn alone(&self, head: &Head, back: &Entered<'_>, values: DcValues) -> Option<Raster> {
        let (header, data) = (self.photograph.header(), self.photograph.data_place());
        let first = self.photograph.total().checked_sub(back.units.len())?;
        let known = head.bytes.get(..usize::try_from(data.at()).ok()?)?;
        back.alone(known, header, first, values)
    }

    /// What `looks` show when they are the last units of the photograph.
    fn shown(&self, guide: &Guide<'_>, looks: &[Look]) -> Option<Shown> {
        let first = self.photograph.total().checked_sub(looks.len())?;
        guide.shown_from_the_end(looks, first)
    }

    /// The last units of `bytes`, which lie at `start` of the medium and end with an
    /// image: those behind the byte `at`, and no more than can be the photograph's.
    fn entered<'b>(
        &mut self,
        head: &Head,
        start: u64,
        bytes: &'b [u8],
        at: usize,
    ) -> Option<Entered<'b>> {
        let header = self.photograph.header();
        let mut entered = Entered::up_to_the_end(header, start, bytes, at, true, self.scratch)?;
        let units = &mut entered.units;
        units.cut(units.len().saturating_sub(self.most(head)));
        Some(entered)
    }

    /// The end of the photograph that `back` is when its first unit goes on from
    /// `values`. `None` when the bytes and the units that are gone do not go together,
    /// or not as well as they have to for one that `tells` no more.
    fn weighed(
        &self,
        head: &Head,
        back: &Entered<'_>,
        values: DcValues,
        tells: f32,
    ) -> Option<Candidate> {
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

    /// Makes the file of the photograph with `candidate`. `None` when it is no image.
    fn composed(&mut self, head: &Head, candidate: &Candidate) -> Option<Composed> {
        let known = head.extents.iter().copied();
        let extents: Vec<ByteRange> = known.chain([candidate.range]).collect();
        let mut data = head.bytes.clone();
        data.extend_from_slice(&candidate.bytes);
        let composed = compose(None, &data, &extents, &[candidate.rest], self.scratch)?;
        let is_image = composed.is_image(self.scratch, &mut self.cost);
        is_image.then_some(composed)
    }
}

/// The logarithm of how many times more bytes are gone than so many `units` have at
/// `rate` bytes to a unit.
fn excess(bytes: u64, units: usize, rate: f32) -> f32 {
    let bytes = real(usize::try_from(bytes).unwrap_or(usize::MAX));
    (bytes.max(1.0) / (real(units.max(1)) * rate).max(1.0)).ln()
}
