//! Puts a JPEG together whose pieces lie apart, at any distance and in any
//! order.
//!
//! The decoder follows the first piece until it fails, or until the picture is
//! no longer the photograph's. Somewhere before that the piece ends,
//! where a cluster of the file system does. For each of the likely ends an index
//! of what lies on the medium ([`DecodableRuns`]) proposes places to go on. Those are
//! decoded, and the best is taken when it tells enough more than going on where
//! the data does. Then the same is asked of the piece that begins there, until
//! the last unit is followed by the end of the image.
//!
//! A decoder that fails says that a piece has ended, and never that another one
//! belongs behind it. That is for the picture to say, at each join by itself.
//! Another shot of the same scene shows the same, so the pixels on both sides of
//! a join are asked as well (`Raster`).
//!
//! The data of another photograph can follow that of a piece without any fault,
//! and once there is a row of it, its rows foretell each other as well as those of
//! this one do. So each piece is asked by its pixels too where something else
//! begins in it.
//!
//! The count of units is asked last. An image that ends with another number of
//! them than its header states went wrong somewhere: where its pixels say so, or
//! at the join for which least speaks. That one is taken back, with all behind
//! it. What never gets to the last unit is kept as far as every join is sure.
//!
//! The right number comes out by chance as well, once in so many units. So the
//! pixels of an image that has it are asked too, and where they are torn it is
//! asked what else goes on there ([`torn`]).

use std::io::{Read, Seek};
use std::ops::ControlFlow;

use super::entropy::{DecoderPosition, JpegHeader, ScanSource, ScanStop};
use super::evidence::{
    MAX_EVIDENCE_DROP, McuSample, Predictor, RowsAbove, Thumbnail, ThumbnailOverlay, WINDOW_MCUS,
};
use super::raster::Raster;
use super::runs::{DecodableRuns, Proposal};
use super::{
    BLOCK_BYTES, BrokenImage, ClusterGrid, ClusterGrids, Cost, ExtentReader, MAX_FRAGMENTS,
    SECTOR_BYTES, Scratch, Verdict, jpeg, raster, to_f32, to_usize,
};
use crate::finding::{ByteOffset, ByteRange, Format, MediumError, Spans};

/// Most units a photograph has that is put together: 67 million pixels of the
/// smallest units there are. Their levels are in memory at once
/// (`A-BOUNDED-ALLOC`).
pub(super) const MAX_UNITS: usize = 1 << 20;

/// Units that a place is judged by, and those by which the best few are
/// weighed. A sky tells little, and what comes behind it more.
const TRIAL_UNITS: usize = 512;
const WEIGHED_UNITS: usize = 4096;

/// Places tried behind each end: at the least, one more for each so many there
/// are, and at the most. On a hard disk each is a movement of its head.
///
/// Among 35,000 places sixteen find what forty-eight do, but for one photograph
/// in nine hundred. The right one stands behind more others the more there are.
const TRIED_PLACES: usize = 16;
const ONE_MORE_IN: usize = 1 << 15;
const MOST_TRIED_PLACES: usize = 64;

/// Places of those that are weighed.
const WEIGHED_PLACES: usize = 4;

/// What a place has to tell more than going on where the data does, to be
/// weighed and to be taken.
///
/// Of a million places in photographs of other scenes ten tell the latter by
/// chance, and a large disk holds more than that. A photograph is not to be
/// followed into each of them.
const WORTH_WEIGHING: f32 = 6.0;
const WORTH_TAKING: f32 = 15.0;

/// What a join has to tell to stand, with a thumbnail and by the row above
/// alone.
///
/// Of about 4,900 ends whose rest was gone, none found more than 21.4 among the
/// 343,000 places of 1,700 photographs of other scenes with a thumbnail, nor 15
/// without. Of 100 right joins 99 tell more than 47 with one, and more than 36
/// without.
const SURE: f32 = 30.0;
pub(super) const SURE_BY_ROWS: f32 = 15.0;

/// The most that the pixels count for a last piece within one block, of which the
/// picture tells little.
///
/// Little speaks for a wrong one as well. Of 51,000 such ends of other
/// photographs, each with exactly the units that were missing, none had more than
/// 13.4 for it with this and 10.6 without. So [`SURE_BY_ROWS`] is enough, with a
/// thumbnail too.
const MOST_BY_PIXELS: f32 = 10.0;

/// What a join has to tell more than the best other place behind the same
/// pieces, unless that has the same data.
///
/// The evidence is a logarithm, so this is 22,000 to one. Another photograph of
/// the same scene can come nearer than that, and then neither is taken.
const CLEAR: f32 = 10.0;

/// What the pixels have to say against a join to refuse it, and what for one that
/// stands without the count of units ([`Raster::discontinuity`](super::raster)).
///
/// In 97 photographs, each of another camera, a cluster ends at 38,900 places.
/// None of these says more than 5 against itself, and 99 in 100 say 30 for
/// themselves. Of the joins between two shots that lie 0.2% to 2% of the picture
/// apart 94 in 100 are refused, and one says 30 for itself.
pub(super) const TORN: f32 = 10.0;
const SEAMLESS: f32 = -30.0;

/// Whether another picture begins where the pixels say so much against going on, and
/// the row above tells so much for it ([`Photograph::goes_on`]).
///
/// A program that made a photograph smaller and wrote it anew leaves its own lines in
/// it, and a wall or a page has some too. In 1,774 whole pictures the pixels say more
/// than [`TORN`] at 201 of 347,000 ends of clusters. Weighed like this they do at three,
/// all of them in a page of text. Where the data of another photograph begins the row
/// above tells nothing. Between shots that lie up to 2% of the picture apart the pixels
/// say it at 682 of 792 joins, and the row above outweighs 19 of these.
pub(super) fn is_torn(speaks: f32, goes_on: impl FnOnce() -> f32) -> bool {
    /// How many times what the row above tells the pixels have to say.
    const OUTWEIGHED: f32 = 6.0;

    speaks > TORN && goes_on() < WORTH_WEIGHING.max(speaks / OUTWEIGHED)
}

/// How far below nothing what follows a fall of the evidence may stay, with how
/// far it fell, to pass for the photograph's own, and by how much it has to rise again
/// behind the lowest it gets to.
///
/// Of 4,976 falls where the data of another photograph began 21 would pass by the first
/// alone, and four do by both. Plain data says little against any picture, and nothing
/// for it.
const UNEXPLAINED: f32 = -10.0;
const RISES_AGAIN: f32 = 4.0;

/// The most that such a fall counts for in a photograph that has all its units.
/// One whole photograph in a hundred has one.
const UNUSUAL: f32 = 5.0;

/// Falls of the evidence that nothing explained before a photograph is given up.
/// One with more has a thumbnail of another picture.
const MAX_UNEXPLAINED: usize = 24;

/// How often one photograph is asked where it goes on. The bound keeps a
/// crafted medium from driving the search.
const MAX_TURNS: usize = 400;

/// A JPEG whose pieces are looked for.
#[derive(Clone, Debug)]
pub struct Photograph {
    header: JpegHeader,
    start: u64,
    /// Where its data begins.
    data: DecoderPosition,
    thumbnail: Option<Thumbnail>,
    grids: ClusterGrids,
}

impl Photograph {
    /// Reads the JPEG at `start` up to its data, with its thumbnail. Its pieces
    /// begin and end on `grids`.
    ///
    /// `None` when no decoder here knows its coding, or when it is larger than
    /// any that a camera takes.
    ///
    /// # Errors
    ///
    /// Fails when `src` cannot be read.
    pub fn read<R: Read + Seek>(
        src: &mut R,
        start: ByteOffset,
        limit: u64,
        grids: impl Into<ClusterGrids>,
        scratch: &mut Scratch,
    ) -> Result<Option<Self>, MediumError> {
        let Some((header, data)) = JpegHeader::read(src, start, limit, scratch)? else {
            return Ok(None);
        };
        if to_usize(header.mcu_count()) > MAX_UNITS {
            return Ok(None);
        }
        let thumbnail = match jpeg::thumbnail(src, start, limit, scratch)? {
            Some(range) => {
                let mut bytes = Vec::new();
                ExtentReader::new(src, &[range])
                    .read_to_end(&mut bytes)
                    .map_err(|source| MediumError::new(range.start, source))?;
                Thumbnail::decode(&bytes)
            }
            None => None,
        };
        Ok(Some(Self {
            header,
            start: start.get(),
            data,
            thumbnail,
            grids: grids.into(),
        }))
    }

    /// What its data is read with.
    #[must_use]
    pub fn header(&self) -> &JpegHeader {
        &self.header
    }

    /// Units in a row of it, and in all of it.
    pub(super) fn across(&self) -> usize {
        to_usize(self.header.mcus_per_row())
    }

    pub(super) fn total(&self) -> usize {
        to_usize(self.header.mcu_count())
    }

    pub(super) fn thumbnail(&self) -> Option<&Thumbnail> {
        self.thumbnail.as_ref()
    }

    /// Where its pieces begin and end.
    pub(super) fn grids(&self) -> &ClusterGrids {
        &self.grids
    }

    /// Where its data begins, counted from its first byte.
    pub(super) fn data_place(&self) -> DecoderPosition {
        self.data
            .rebased(self.data.byte_offset().saturating_sub(self.start))
    }

    /// Where its first piece begins to say what it shows.
    fn behind_header(&self) -> Mark {
        Mark {
            at: self.data.byte_offset(),
            place: self.data,
        }
    }

    /// Its bytes up to `end`, when nothing else lies between them.
    fn up_to(&self, end: u64) -> ByteRange {
        ByteRange::new(ByteOffset::new(self.start), end.saturating_sub(self.start))
    }

    /// What foretells it, when `known` is known of it and it is asked about from
    /// unit `from` on.
    fn guide<'a>(&self, known: &'a Known, from: usize) -> Predictor<'a> {
        Predictor::new(&self.header, known.sketch.as_ref(), &known.looks, from)
    }

    /// What the row above tells for data that shows `looks` to go on behind unit
    /// `from` by itself, whatever photograph it is of.
    ///
    /// It is the most that it gets to, for a piece ends where a cluster does. What
    /// speaks against the photograph behind units of its own is something in the
    /// picture. It tells [`SURE_BY_ROWS`] of 998 in 1,000 clusters within a photograph,
    /// and of 5 in a million that begin with anything else.
    pub(super) fn goes_on(&self, looks: &[McuSample], from: usize) -> f32 {
        let guide = Predictor::new(&self.header, None, looks, from);
        let end = looks.len().min(from + self.across());
        highest(&guide.evidence_curve(&looks[..end], from, RowsAbove::BeforeData))
    }

    /// Whether another picture begins at unit `from` of `looks` by what `sketch` and the
    /// row above foretell, where the pixels say nothing.
    ///
    /// A sky that is all grain foretells no line of itself, so the pixels are silent there.
    /// The rows of the other picture foretell each other, and soon make up for less than
    /// [`MAX_EVIDENCE_DROP`]. So it is one where the evidence falls by `FALLS`, and what does not come from
    /// these rows never makes up for that.
    ///
    /// It is so at none of 82,000 ends of clusters where a photograph goes on, at four of
    /// 8,800 in pictures with bars, and at 998 of 1,000 where another one begins.
    fn is_left_at(&self, sketch: &ThumbnailOverlay, looks: &[McuSample], from: usize) -> bool {
        const FALLS: f32 = 8.0;
        const MAKES_UP: f32 = 10.0;
        /// Rows in which it falls, and in which it is made up for.
        const FALLS_IN: usize = 2;
        const MADE_UP_IN: usize = 8;

        if from < self.across() {
            return false;
        }
        let guide = Predictor::new(&self.header, Some(sketch), looks, from);
        let curve = |rows_behind: usize, rows: RowsAbove| {
            let end = looks.len().min(from + rows_behind * self.across());
            guide.evidence_curve(&looks[..end], from, rows)
        };
        let mut most = 0.0_f32;
        let falls = curve(FALLS_IN, RowsAbove::All).into_iter().any(|sum| {
            most = most.max(sum);
            most - sum >= FALLS
        });
        falls && highest(&curve(MADE_UP_IN, RowsAbove::BeforeData)) < MAKES_UP
    }
}

/// A place where a piece may end, and how to go on from there.
#[derive(Clone, Copy, Debug)]
struct Mark {
    /// The end of a cluster.
    at: u64,
    /// The last place between two units in front of that.
    place: DecoderPosition,
}

impl Mark {
    fn unit(&self) -> usize {
        to_usize(self.place.mcu_index())
    }
}

/// How a run of the decoder ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// Behind the last unit, with the end of the image at this byte.
    Whole(u64),
    /// At the end of an image that came too soon.
    Short,
    /// Where the data was no longer of this coding, or none was left.
    Broke,
    /// After as many units as were asked for.
    Open,
    /// Where the pixels say that something else begins.
    Torn,
}

/// The first piece of a photograph, as far as its evidence goes.
#[derive(Clone, Copy, Debug)]
pub struct Beginning {
    /// The bytes of the piece, from the first of the header on.
    pub range: ByteRange,
    /// How many of them the header has. They are the photograph's whatever else
    /// they are, as its thumbnail is.
    pub header_len: u64,
    /// Units of the image in the others.
    pub units: u32,
    /// Whether the thumbnail in the header shows that image.
    pub is_shown: bool,
}

/// What a photograph is put together from.
#[derive(Clone, Copy, Debug)]
pub struct Ground<'a> {
    /// What lies on the medium of data with its coding.
    pub strands: &'a DecodableRuns,
    /// Bytes of which it is known what they are. No piece holds any of them.
    pub taken: &'a Spans,
    /// Where the medium ends.
    pub medium_len: u64,
}

/// A photograph as far as it was put together.
#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    /// Its pieces in the order of the file, up to the end of the image when it
    /// is whole.
    pub extents: Vec<ByteRange>,
    /// Units of the image in them, to within a cluster.
    pub units: u32,
    /// Whether that is all of it.
    pub is_whole: bool,
    /// What its weakest join tells. Less than nothing when it is whole as it lies
    /// and its pixels are torn.
    pub weakest: f32,
    /// Two places where it may go on, when it ends because they tell as much. Once
    /// one of them is another's it is no longer in doubt.
    pub undecided: Option<[ByteOffset; 2]>,
}

/// Follows the first piece of `photograph`, and says how far it goes.
pub fn begin<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    taken: &Spans,
    medium_len: u64,
    scratch: &mut Scratch,
) -> (Beginning, Cost) {
    let mut decoder = Decoder::new(src, photograph, taken, medium_len, scratch);
    let mut known = decoder.first_piece();
    if let Some((until, units)) = asked_up_to(known.end, &known.marks, known.looks.len()) {
        let pieces = [photograph.up_to(until)];
        let looks = &known.looks[..units];
        if let Some((torn, _)) = decoder.tear(&known.marks, looks, &pieces, false) {
            known.ends_at(known.marks[torn]);
        }
    }
    let until = known.marks.last().map_or(0, |mark| mark.at);
    if let Some(mark) = decoder.left_at(&known, &[photograph.up_to(until)]) {
        known.ends_at(mark);
    }
    let last = known.marks[..decoder.owned(&known)].last();
    let end = last.map_or(photograph.data.byte_offset(), |mark| mark.at);
    let beginning = Beginning {
        range: photograph.up_to(end),
        header_len: photograph
            .data
            .byte_offset()
            .saturating_sub(photograph.start),
        units: last.map_or(0, |mark| mark.place.mcu_index()),
        is_shown: known.sketch.is_some(),
    };
    (beginning, decoder.cost)
}

/// Where a `photograph` that is whole as it lies, up to `end`, breaks all the same.
///
/// The halves of two photographs can lie one behind the other, and have the right
/// number of units together. Who opens the file sees two pictures. It breaks where
/// its pixels say most that another shot begins, or where its levels leave what a
/// picture has. `None` when neither says so.
pub fn torn<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    end: u64,
    scratch: &mut Scratch,
) -> Option<BrokenImage> {
    let nobody = Spans::default();
    let mut decoder = Decoder::new(src, photograph, &nobody, end, scratch);
    let mut looks = Vec::new();
    let track = decoder.track(
        &photograph.behind_header(),
        photograph.data.byte_offset(),
        usize::MAX,
        &mut looks,
    );
    let (until, units) = asked_up_to(track.end, &track.marks, looks.len())?;
    let pieces = [photograph.up_to(until)];
    let index = match decoder.tear(&track.marks, &looks[..units], &pieces, true) {
        Some((index, _)) => index,
        None if matches!(track.end, End::Whole(_)) => return None,
        None => track.marks.len() - 1,
    };
    let Mark { at, place } = track.marks[index];
    let header = &photograph.header;
    Some(BrokenImage {
        start: ByteOffset::new(photograph.start),
        break_at: ByteOffset::new(at),
        decoded_end: ByteOffset::new(place.byte_offset()),
        format: Format::Jpeg,
        declared_size: Some(header.dimensions()),
        decoded_mcus: place.mcu_index(),
        required_mcus: header.mcu_count(),
    })
}

/// Puts `photograph` together from what lies on `ground`.
///
/// `None` when `stop` said so before that was done.
pub fn assemble<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    ground: Ground<'_>,
    scratch: &mut Scratch,
    stop: &dyn Fn() -> bool,
) -> (Option<Path>, Cost) {
    let mut search = Search {
        decoder: Decoder::new(src, photograph, ground.taken, ground.medium_len, scratch),
        ground,
        stop,
        joins: Vec::new(),
        within: Vec::new(),
        falls: Vec::new(),
        refused: Vec::new(),
    };
    let path = search.run().ok().map(|path| search.decoder.confirmed(path));
    (path, search.decoder.cost)
}

/// What is known of a photograph, up to where its last piece decodes.
#[derive(Clone, Debug)]
struct Known {
    /// Of every unit from the first on.
    looks: Vec<McuSample>,
    /// The view of the thumbnail that foretells them.
    sketch: Option<ThumbnailOverlay>,
    /// The places where the last piece may end, and how it does.
    marks: Vec<Mark>,
    end: End,
    /// The unit up to which the evidence goes, and whether it falls there. It
    /// goes to the last one that decoded otherwise.
    kept: usize,
    fell: bool,
}

impl Known {
    /// Ends the last piece at `torn`, one of its marks, where the pixels say that
    /// something else begins.
    fn ends_at(&mut self, torn: Mark) {
        let kept = self.marks.partition_point(|mark| mark.at <= torn.at);
        self.marks.truncate(kept);
        self.looks.truncate(torn.unit());
        self.end = End::Torn;
        // Where the evidence fell before that, it still did.
        if !self.fell || self.kept > torn.unit() {
            (self.kept, self.fell) = (torn.unit(), false);
        }
    }

    /// The likeliest ends of a piece whose evidence goes up to unit `kept`, the
    /// first first. Another piece can only go on where one of its `own` clusters ends.
    ///
    /// When the evidence `fell` there, the piece ends near by. Otherwise the
    /// decoder failed, which it does soon behind the end, but not always in the
    /// same cluster.
    fn ends(&self, kept: usize, fell: bool, own: ClusterGrid) -> impl Iterator<Item = &Mark> {
        /// Most ends that are looked at.
        const MOST: usize = 4;

        let marks: Vec<&Mark> = self
            .marks
            .iter()
            .filter(|mark| own.contains(mark.at))
            .collect();
        let near = marks.partition_point(|mark| mark.unit() < kept);
        let last = marks.len().checked_sub(1);
        let before =
            |index: Option<usize>, by: usize| index.and_then(|index| index.checked_sub(by));
        let order = if fell {
            [
                Some(near),
                before(Some(near), 1),
                Some(near + 1),
                None,
                None,
            ]
        } else {
            let near = Some(near).filter(|near| Some(*near) < last);
            let ahead = before(near.or(last), 1);
            [last, near, before(last, 1), ahead, before(last, 2)]
        };
        let is_new = move |place: &usize| {
            let mut earlier = order[..*place].iter();
            !earlier.any(|index| *index == order[*place])
        };
        let marks = (0..order.len())
            .filter(is_new)
            .filter_map(move |place| marks.get(order[place]?).copied());
        marks.filter(|mark| mark.unit() > 0).take(MOST)
    }
}

/// What a photograph tells of a place where it may go on.
#[derive(Clone, Copy, Debug, Default)]
struct Trial {
    /// What the picture does.
    by_picture: f32,
    /// What the number of units does, when the image ends there with the last
    /// one of the photograph. One end in so many does by chance.
    by_count: f32,
    /// Units up to where the picture tells most.
    units: usize,
    /// Bytes from the place on that were read for it.
    bytes: u64,
}

impl Trial {
    fn all(self) -> f32 {
        self.by_picture + self.by_count
    }
}

/// Decodes a photograph along the medium.
struct Decoder<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    photograph: &'a Photograph,
    taken: &'a Spans,
    medium_len: u64,
    /// Where each of its pieces begins, in the order of the file.
    starts: Vec<u64>,
    cost: Cost,
}

/// What the decoder met along a piece.
struct Track {
    /// The places where the piece may end.
    marks: Vec<Mark>,
    end: End,
    /// Bytes that it read.
    bytes: u64,
}

impl<'a, R: Read + Seek> Decoder<'a, R> {
    fn new(
        src: &'a mut R,
        photograph: &'a Photograph,
        taken: &'a Spans,
        medium_len: u64,
        scratch: &'a mut Scratch,
    ) -> Self {
        Self {
            src,
            scratch,
            photograph,
            taken,
            medium_len,
            starts: vec![photograph.start],
            cost: Cost::default(),
        }
    }

    /// Decodes on behind `mark`, at `at`, for `most` units, and adds them to
    /// `looks`.
    ///
    /// It ends in front of the next bytes that somebody has, or the photograph
    /// itself. A place that cannot be read ends it too, as data does that does
    /// not decode.
    fn track(&mut self, mark: &Mark, at: u64, most: usize, looks: &mut Vec<McuSample>) -> Track {
        self.track_by(&self.photograph.header, mark, at, most, looks)
    }

    /// The same for data that is read with `header`.
    fn track_by(
        &mut self,
        header: &JpegHeader,
        mark: &Mark,
        at: u64,
        most: usize,
        looks: &mut Vec<McuSample>,
    ) -> Track {
        /// How far in front of the end of a cluster the data can fail and still
        /// have been the photograph's: a code that goes across it is met whole.
        const AHEAD: u64 = 8;

        let photograph = self.photograph;
        let own = self.starts.iter().copied().filter(|start| *start > at);
        let until = own
            .chain([self.taken.next_covered(at), self.medium_len])
            .min();
        let until = until.unwrap_or(at);
        // What is left of the piece before, whose last unit goes across.
        let tail = mark.at.saturating_sub(mark.place.byte_offset());
        let extents = [
            ByteRange::new(ByteOffset::new(mark.place.byte_offset()), tail),
            ByteRange::new(ByteOffset::new(at), until.saturating_sub(at)),
        ];
        let on_medium = |place: u64| {
            let behind = place.checked_sub(tail);
            behind.map(|behind| at.saturating_add(behind))
        };
        let mut stream = ExtentReader::new(self.src, &extents);
        let limit = stream.len();
        let sector_at = tail + at.wrapping_neg() % SECTOR_BYTES as u64;

        let level = photograph.header.level_of_dc_sums();
        let mut marks = Vec::new();
        let mut next = photograph.grids.next(at);
        let mut last: Option<DecoderPosition> = None;
        // Before the first unit of this piece ends, nothing can be told of what
        // would follow it.
        let mut mark_before = |place: u64, last: Option<DecoderPosition>| {
            while next < place {
                marks.extend(last.map(|place| Mark { at: next, place }));
                next = photograph.grids.next(next);
            }
        };
        let mut left = most;
        let source = ScanSource {
            src: &mut stream,
            header,
            limit,
            scratch: self.scratch,
        };
        let outcome = source.follow(mark.place, sector_at, |unit| {
            if let Some(place) = on_medium(unit.next.byte_offset()) {
                mark_before(place, last);
                last = Some(unit.next.rebased(place));
            }
            looks.push(McuSample {
                level: level(&unit.dc_sums),
                edge_rows: unit.edge_rows,
            });
            left -= 1;
            // Behind the last unit the decoder still looks for the end.
            if left > 0 || unit.next.mcu_index() == header.mcu_count() {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        });
        let Ok(outcome) = outcome else {
            return Track {
                marks,
                end: End::Broke,
                bytes: 0,
            };
        };
        let stopped = on_medium(outcome.end.get()).unwrap_or(at);
        let end = match outcome.stop {
            ScanStop::Complete => End::Whole(stopped),
            ScanStop::StoppedByCaller => End::Open,
            ScanStop::Short => End::Short,
            ScanStop::Broke | ScanStop::Long | ScanStop::Unsupported => End::Broke,
        };
        if matches!(end, End::Short | End::Broke) {
            let ahead = stopped.saturating_add(AHEAD).min(until);
            mark_before(ahead.saturating_add(1), last);
        }
        Track {
            marks,
            end,
            bytes: outcome.end.get(),
        }
    }

    /// The end of the first cluster of a piece that `track` went along.
    fn first_own<'t>(&self, track: &'t Track) -> Option<&'t Mark> {
        let own = self.photograph.grids.own();
        track.marks.iter().find(|mark| own.contains(mark.at))
    }

    /// Decodes the first piece, and says how far it goes.
    fn first_piece(&mut self) -> Known {
        let mark = self.photograph.behind_header();
        self.piece(&mark, mark.at, Vec::new())
    }

    /// Decodes the piece at `at` behind `mark` to its end, and says how far it
    /// goes. `looks` are those of the units before it.
    fn piece(&mut self, mark: &Mark, at: u64, mut looks: Vec<McuSample>) -> Known {
        let from = mark.unit();
        let mut track = self.track(mark, at, usize::MAX, &mut looks);
        track.marks.retain(|mark| mark.unit() > from);
        self.cost.add_path_decode(track.bytes);
        let by_rows = Known {
            looks,
            sketch: None,
            marks: track.marks,
            end: track.end,
            kept: from,
            fell: false,
        };
        let known = self.judged(by_rows, from);
        let Some(thumbnail) = &self.photograph.thumbnail else {
            return known;
        };
        // The thumbnail is held to what the rows say is one picture.
        let header = &self.photograph.header;
        let Some(sketch) =
            ThumbnailOverlay::best_match(thumbnail, header, &known.looks, known.kept)
        else {
            return known;
        };
        let sketch = Some(sketch);
        self.judged(Known { sketch, ..known }, from)
    }

    /// The same with how far the evidence goes from unit `from` on.
    fn judged(&self, mut known: Known, from: usize) -> Known {
        let (mut highest, mut kept, mut fell) = (0.0, from, false);
        let guide = self.photograph.guide(&known, from);
        for (sum, unit) in guide.walk_evidence(&known.looks, from, RowsAbove::All) {
            let has_dropped = highest - sum > MAX_EVIDENCE_DROP;
            fell = has_dropped && !self.is_within(&known, kept, unit);
            if fell {
                break;
            }
            if sum >= highest || has_dropped {
                (highest, kept) = (sum, unit);
            }
        }
        (known.kept, known.fell) = (kept, fell);
        known
    }

    /// Whether the evidence fell between the units `kept` and `at` within one
    /// cluster that is the photograph's. A piece ends where a cluster does, so
    /// that is something in the picture.
    ///
    /// The first cluster of a piece is the photograph's by what led there, which
    /// is the header or a join. Of any other its beginning has to say so.
    fn is_within(&self, known: &Known, kept: usize, at: usize) -> bool {
        let next = known.marks.partition_point(|mark| mark.unit() <= kept);
        let is_one = known.marks.get(next).is_some_and(|next| at <= next.unit());
        is_one && self.begins_cluster(known, next, kept)
    }

    /// Whether the units up to `kept` say that the cluster which ends at the mark
    /// of index `next` begins as the photograph's.
    fn begins_cluster(&self, known: &Known, next: usize, kept: usize) -> bool {
        let first = next.checked_sub(1).map(|first| known.marks[first].unit());
        first.is_none_or(|first| {
            if rests_across(&known.looks[..kept], first) {
                return true;
            }
            let guide = self.photograph.guide(known, first);
            highest(&guide.evidence_curve(&known.looks[..kept], first, RowsAbove::BeforeData))
                >= WORTH_WEIGHING
        })
    }

    /// How surely the last piece is another photograph's from its first unit on,
    /// when nothing in it says so but how it ends: an image does so too soon or too
    /// late, or the levels leave what a picture has. `None` when it is not.
    ///
    /// Something else can also have taken the place of its last cluster alone. So
    /// the row above says whether the units behind that cluster are of the image
    /// before it. Of 4,500 that are, 7 told less than nothing, and of 3,200 that
    /// are not none told [`WORTH_WEIGHING`].
    fn off(&mut self, known: &Known) -> Option<f32> {
        let mark = known.marks.last()?;
        let from = mark.unit();
        let (mut looks, mut end) = (known.looks.clone(), known.end);
        if end == End::Broke {
            looks.truncate(from);
            let header = self.photograph.header.without_limits();
            let track = self.track_by(&header, mark, mark.at, TRIAL_UNITS, &mut looks);
            self.cost.add_probe_bytes(track.bytes);
            if looks.len() <= known.looks.len() {
                return None;
            }
            looks.truncate(self.first_own(&track).map_or(looks.len(), Mark::unit));
            end = track.end;
        }
        let guide = Predictor::new(&self.photograph.header, None, &looks, from);
        match guide
            .evidence_curve(&looks, from, RowsAbove::BeforeData)
            .last()
        {
            Some(tells) => (*tells >= 0.0).then_some(*tells),
            // Other data rarely ends as an image does.
            None => (end == End::Short).then_some(0.0),
        }
    }

    /// How many clusters of the piece are the photograph's. The evidence is taken
    /// of several units at once, so it falls a few before a cluster ends that is.
    ///
    /// Clusters of two volumes can end within one block, and a decoder gets over the bytes
    /// in between whatever they are: over 512 of noise in 2 of 100 cases, and of text in
    /// 58. So these have to show that they are the photograph's.
    fn owned(&self, known: &Known) -> usize {
        let (marks, kept) = (&known.marks, known.kept);
        let within = marks.partition_point(|mark| mark.unit() <= kept);
        let has_next = within < marks.len() && self.begins_cluster(known, within, kept);
        let mut owned = within + usize::from(has_next);
        let last = marks[..owned].last().map_or(0, |mark| mark.at);
        while owned > 1
            && last - marks[owned - 2].at < BLOCK_BYTES as u64
            && !self.begins_cluster(known, owned - 1, kept)
        {
            owned -= 1;
        }
        owned
    }

    /// What the photograph tells of the data at `at` when it goes on there behind
    /// `mark`: the most that the evidence of its first `most` units gets to.
    ///
    /// `looks` are those of the units up to the mark, and of others behind them
    /// that no longer count.
    fn trial(
        &mut self,
        guide: &Predictor<'_>,
        mark: &Mark,
        at: u64,
        most: usize,
        looks: &mut Vec<McuSample>,
    ) -> Trial {
        /// Windows in front of the last unit that show whatever comes there.
        const LAST_WINDOWS: usize = 16;

        let (from, total) = (mark.unit(), self.photograph.total());
        looks.truncate(from);
        let track = self.track(mark, at, most, looks);
        self.cost.add_hypothesis(track.bytes);
        let has_all = looks.len() >= total;
        looks.truncate(from + WEIGHED_UNITS);
        let first = match (self.first_own(&track), track.end) {
            (Some(next), _) => next.unit() - from,
            (None, End::Whole(_) | End::Open) => looks.len() - from,
            // No piece ends before its first cluster does.
            (None, End::Short | End::Broke | End::Torn) => return Trial::default(),
        };
        let curve = guide.evidence_curve(looks, from, RowsAbove::BeforeData);
        let (by_picture, units) = reached(&curve, first);
        let mut told = Trial {
            by_picture,
            by_count: 0.0,
            units,
            bytes: track
                .bytes
                .saturating_sub(mark.at - mark.place.byte_offset()),
        };
        if !has_all {
            return told;
        }
        if matches!(track.end, End::Whole(_)) {
            told.by_count = by_count(total);
            return told;
        }
        // What tells the photograph up to its last unit and does not end there
        // is another one. The evidence fell before that where a piece ended.
        let last = curve.last();
        if last.is_some_and(|last| told.by_picture - last < MAX_EVIDENCE_DROP) {
            told.by_picture = 0.0;
            return told;
        }
        let before_last = &curve[..curve.len().saturating_sub(LAST_WINDOWS)];
        (told.by_picture, told.units) = reached(before_last, first);
        told
    }

    /// Whether two joins behind `known` lead to the same data, as those to two
    /// copies of one photograph do.
    fn lead_to_the_same(&mut self, known: &Known, one: &Join, other: &Join) -> bool {
        /// Units behind both joins that are compared.
        const COMPARED_UNITS: usize = 256;

        let units = [one.mark.unit(), other.mark.unit()];
        let (first, last) = (units[0].min(units[1]), units[0].max(units[1]));
        let [one, other] = [one, other].map(|join| {
            let unit = join.mark.unit();
            let mut looks = known.looks[first..unit].to_vec();
            let track = self.track(
                &join.mark,
                join.at,
                last - unit + COMPARED_UNITS,
                &mut looks,
            );
            self.cost.add_probe_bytes(track.bytes);
            looks
        });
        let mut pairs = one
            .iter()
            .map(|look| look.level)
            .zip(other.iter().map(|look| look.level));
        one.len().min(other.len()) > last - first
            && pairs.all(|(one, other)| one.map(f32::to_bits) == other.map(f32::to_bits))
    }

    /// The pixels of the photograph in `pieces`. `None` when these cannot be read,
    /// or nothing here decodes them.
    fn raster(&mut self, pieces: &[ByteRange]) -> Option<Raster> {
        let mut stream = ExtentReader::new(self.src, pieces);
        let length = usize::try_from(stream.len()).ok()?;
        if length > raster::MAX_DECODE_BYTES {
            return None;
        }
        self.cost.add_exact_decode(stream.len());
        // Of an image without its end the decoder leaves out the row where it stops.
        let end = [0xFF, jpeg::EOI];
        let mut bytes = Vec::with_capacity(length + end.len());
        stream.read_to_end(&mut bytes).ok()?;
        bytes.extend(end);
        Raster::decode(&bytes, &self.photograph.header)
    }

    /// Which of the `marks` in `pieces` is the first where the pixels say that
    /// something else begins, and how much they do. `looks` are the units in all
    /// pieces. `None` when they say so nowhere.
    ///
    /// The row above may outweigh them, unless it is known that something `is_off`. They
    /// say some of it at each mark in the row before the right one, and most of it there.
    fn tear(
        &mut self,
        marks: &[Mark],
        looks: &[McuSample],
        pieces: &[ByteRange],
        is_off: bool,
    ) -> Option<(usize, f32)> {
        let raster = self.raster(pieces)?;
        let mut torn = marks
            .iter()
            .enumerate()
            .map(|(index, mark)| (index, raster.discontinuity(mark.unit()..looks.len())))
            .filter(|(index, speaks)| {
                let goes_on = || self.photograph.goes_on(looks, marks[*index].unit());
                is_torn(*speaks, || if is_off { 0.0 } else { goes_on() })
            });
        let first = torn.next()?;
        let row_end = marks[first.0].unit() + self.photograph.across();
        let near = torn.take_while(|(index, _)| marks[*index].unit() < row_end);
        near.chain([first]).max_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// The first mark in the last of the `pieces` of `known` where neither the pixels nor
    /// the row above say that the photograph goes on, and the thumbnail says that it does
    /// not.
    fn left_at(&mut self, known: &Known, pieces: &[ByteRange]) -> Option<Mark> {
        let (sketch, units) = (known.sketch.as_ref()?, known.marks.last()?.unit());
        let (photograph, looks) = (self.photograph, &known.looks[..units]);
        let is_left = |mark: &&Mark| photograph.is_left_at(sketch, looks, mark.unit());
        let left: Vec<Mark> = known.marks.iter().filter(is_left).copied().collect();
        if left.is_empty() {
            return None;
        }
        let raster = self.raster(pieces);
        let says = |mark: &Mark| {
            let torn = |raster: &Raster| raster.discontinuity(mark.unit()..units);
            raster.as_ref().map_or(0.0, torn)
        };
        left.into_iter().find(|mark| says(mark) > SEAMLESS)
    }

    /// The same path, which is whole only when the bytes are an image to who
    /// reads them from the first on.
    fn confirmed(&mut self, mut path: Path) -> Path {
        if path.is_whole {
            let mut stream = ExtentReader::new(self.src, &path.extents);
            let length = stream.len();
            self.cost.add_exact_decode(length);
            let verdict = jpeg::validate(&mut stream, ByteOffset::new(0), length, self.scratch);
            path.is_whole = matches!(verdict, Ok(Verdict::Whole(whole)) if whole == length);
        }
        path
    }
}

/// Where a photograph goes on.
#[derive(Clone, Copy, Debug)]
struct Join {
    /// Where the piece before ends.
    mark: Mark,
    /// How far that goes by what it shows itself, when the join does not stand.
    own_end: Mark,
    /// Where the next one begins.
    at: u64,
    /// The unit up to which that tells the photograph, as far as it was looked
    /// at, and the bytes from there on that were read for it.
    until: usize,
    bytes: u64,
    /// What that tells more than going on where the data does.
    worth: f32,
    /// How much more the picture would have to tell for the join to stand by
    /// that.
    lacks: f32,
    /// A place that does not tell clearly less, and has other data.
    rival: Option<u64>,
    /// Whether the photograph has as many units by way of that place, so that
    /// their number does not tell the two apart.
    has_twin: bool,
    /// What the pixels say against it.
    torn: f32,
}

/// A place in a photograph as far as it is put together.
#[derive(Clone, Copy, Debug)]
struct Spot {
    /// Which piece it lies in.
    piece: usize,
    unit: usize,
    /// The end of the last cluster before it.
    at: u64,
}

/// Whoever waits for the search has told it to stop.
struct Stopped;

/// The search for the pieces of one photograph, as it stands.
struct Search<'a, R> {
    decoder: Decoder<'a, R>,
    ground: Ground<'a>,
    stop: &'a dyn Fn() -> bool,
    /// How each piece but the last goes on.
    joins: Vec<Join>,
    /// The ends of clusters within those pieces.
    within: Vec<Mark>,
    /// Where the evidence fell and nothing behind made up for it.
    falls: Vec<Spot>,
    /// Places that led to something else, each behind the piece of that number.
    refused: Vec<(usize, u64)>,
}

impl<R: Read + Seek> Search<'_, R> {
    fn run(&mut self) -> Result<Path, Stopped> {
        let mut known = self.decoder.first_piece();
        self.ends_where_torn(&mut known);
        // The photograph as it had all its units and pixels that were torn.
        let mut torn: Option<Path> = None;
        // The units where the last piece may have ended before, once nothing goes
        // on behind it.
        let mut earlier: Option<Vec<usize>> = None;
        for _ in 0..MAX_TURNS {
            self.ask()?;
            if let End::Whole(end) = known.end {
                self.find_twins();
                let path = self.path(&known, Some(end));
                let speaks = torn
                    .is_none()
                    .then(|| self.tears(&mut known, true))
                    .flatten();
                let Some(speaks) = speaks else {
                    return Ok(path);
                };
                torn = Some(Path {
                    weakest: path.weakest.min(-speaks),
                    ..path
                });
            }
            // Where the evidence may have fallen and the piece have ended.
            let place = match &mut earlier {
                None => Some((known.kept, known.fell)),
                Some(units) => units.pop().map(|unit| (unit, true)),
            };
            let Some((kept, fell)) = place else {
                if !self.goes_back(&mut known) {
                    break;
                }
                earlier = None;
                continue;
            };
            if self.decoder.starts.len() >= MAX_FRAGMENTS {
                break;
            }
            if let Some(join) = self.best_join(&known, kept, fell)? {
                known = self.gone_on(&known, join);
                earlier = None;
            } else if !known.fell {
                earlier.get_or_insert_with(|| self.falls_of(&known));
            } else if self.falls.len() < MAX_UNEXPLAINED {
                known = self.gone_past(known);
            } else {
                break;
            }
        }
        // It is that all the same when nothing else goes on there. But a part of it
        // ends where the pixels say so.
        if let Some(path) = torn.filter(|path| path.is_whole) {
            return Ok(path);
        }
        let until = known.marks.last().map_or(0, |mark| mark.at);
        let pieces: Vec<_> = self.pieces(until).collect();
        if let Some(mark) = self.decoder.left_at(&known, &pieces) {
            self.ends_at(&mut known, mark);
        }
        Ok(self.path(&known, None))
    }

    /// Fails when the search has been told to stop.
    fn ask(&self) -> Result<(), Stopped> {
        if (self.stop)() { Err(Stopped) } else { Ok(()) }
    }

    /// Whether the evidence fell in the last piece, and nothing made up for it.
    fn has_fallen(&self) -> bool {
        let last = self.falls.last();
        last.is_some_and(|fall| fall.piece == self.joins.len())
    }

    /// The unit that the last piece begins with.
    fn first_unit(&self) -> usize {
        self.joins.last().map_or(0, |join| join.mark.unit())
    }

    /// How far the last piece goes by what it shows itself. That is where it
    /// begins when it shows nothing.
    fn own_end(&self, known: &Known) -> Mark {
        let last = known.marks[..self.decoder.owned(known)].last();
        last.copied().unwrap_or_else(|| {
            let photograph = self.decoder.photograph;
            let begins = |join: &Join| Mark {
                at: join.at,
                ..join.mark
            };
            let join = self.joins.last();
            join.map_or_else(|| photograph.behind_header(), begins)
        })
    }

    /// The best place to go on, when the evidence of the last piece goes up to
    /// unit `kept`. `None` when none is worth more than what follows there.
    fn best_join(
        &mut self,
        known: &Known,
        kept: usize,
        fell: bool,
    ) -> Result<Option<Join>, Stopped> {
        let mut joins: Vec<Join> = Vec::new();
        let own = self.decoder.photograph.grids.own();
        for mark in known.ends(kept, fell, own) {
            self.look_behind(mark, known, fell, &mut joins)?;
        }
        joins.sort_by(|a, b| b.worth.total_cmp(&a.worth));
        let mut best: Option<Join> = None;
        for join in joins {
            let Some(best) = &mut best else {
                if join.worth < WORTH_TAKING {
                    break;
                }
                let torn = self.torn(&join);
                best = (torn <= TORN).then_some(Join { torn, ..join });
                continue;
            };
            if best.worth - join.worth >= CLEAR {
                break;
            }
            let is_rival = join.at != best.at
                && !self.decoder.lead_to_the_same(known, best, &join)
                && self.torn(&join) <= TORN;
            if is_rival {
                best.lacks = best.lacks.max(CLEAR - (best.worth - join.worth));
                best.rival = Some(join.at);
                break;
            }
        }
        Ok(best)
    }

    /// What the pixels say against `join`, which is nothing when no decoder has
    /// them.
    fn torn(&mut self, join: &Join) -> f32 {
        let next = ByteRange::new(ByteOffset::new(join.at), join.bytes);
        let pieces: Vec<_> = self.pieces(join.mark.at).chain([next]).collect();
        let raster = self.decoder.raster(&pieces);
        raster.map_or(0.0, |raster| {
            raster.discontinuity(join.mark.unit()..join.until)
        })
    }

    /// The pieces so far, the last of which ends at `end`.
    fn pieces(&self, end: u64) -> impl Iterator<Item = ByteRange> {
        let ends = self.joins.iter().map(|join| join.mark.at).chain([end]);
        let pieces = self.decoder.starts.iter().zip(ends);
        pieces
            .map(|(&start, end)| ByteRange::new(ByteOffset::new(start), end.saturating_sub(start)))
    }

    /// Adds to `joins` the places that tell enough more behind `mark` than going
    /// on there does.
    fn look_behind(
        &mut self,
        mark: &Mark,
        known: &Known,
        fell: bool,
        joins: &mut Vec<Join>,
    ) -> Result<(), Stopped> {
        /// What the data itself can tell more than the index of it does.
        const FINER: f32 = 16.0;
        /// Share of what the units far behind a join tell that counts for it,
        /// and most of it that does. Those near say where the photograph goes
        /// on, and those far behind say that it does.
        const FAR_SHARE: f32 = 0.25;
        const MOST_FAR: f32 = 30.0;

        let photograph = self.decoder.photograph;
        let is_last = known.marks.last().map(Mark::unit) == Some(mark.unit());
        // No piece ends there. Nothing is known of what follows the last one.
        if !is_last && photograph.goes_on(&known.looks, mark.unit()) >= SURE_BY_ROWS {
            return Ok(());
        }
        let guide = photograph.guide(known, mark.unit());
        let before = &known.looks[..mark.unit()];
        let places = self.propose(mark, before, &guide);

        let mut looks = before.to_vec();
        let mut trial = |at, most| self.decoder.trial(&guide, mark, at, most, &mut looks);
        let near = if is_last && known.end == End::Torn {
            0.0
        } else {
            trial(mark.at, TRIAL_UNITS).all()
        };
        let going_on = if fell {
            near.max(trial(mark.at, WEIGHED_UNITS).all())
        } else {
            near
        };
        let mut good: Vec<(Proposal, Trial)> = Vec::new();
        let mut most = 0.0_f32;
        for place in places {
            if good.len() >= WEIGHED_PLACES && place.evidence + FINER < most {
                break;
            }
            if (self.stop)() {
                return Err(Stopped);
            }
            let units = if place.ends_image {
                usize::MAX
            } else {
                TRIAL_UNITS
            };
            let mut told = trial(place.offset, units);
            told.by_picture -= place.distance_penalty;
            if told.all() < near + WORTH_WEIGHING {
                continue;
            }
            most = most.max(told.all());
            good.push((place, told));
        }
        good.sort_by(|a, b| b.1.all().total_cmp(&a.1.all()));
        for (place, mut told) in good.into_iter().take(WEIGHED_PLACES) {
            let decoder = &mut self.decoder;
            let mut far = decoder.trial(&guide, mark, place.offset, WEIGHED_UNITS, &mut looks);
            far.by_picture = (far.by_picture - place.distance_penalty).max(told.by_picture);
            told.by_count = told.by_count.max(far.by_count);
            let mut join = Join {
                mark: *mark,
                own_end: *mark,
                at: place.offset,
                until: mark.unit() + far.units,
                bytes: far.bytes,
                worth: 0.0,
                lacks: 0.0,
                rival: None,
                has_twin: false,
                torn: 0.0,
            };
            let mut sure = sure_of(known);
            if told.by_count > 0.0 && far.bytes <= BLOCK_BYTES as u64 {
                let by_pixels = (-self.torn(&join)).clamp(0.0, MOST_BY_PIXELS);
                far.by_picture += by_pixels;
                told.by_picture += by_pixels;
                sure = SURE_BY_ROWS;
            }
            if far.by_picture + told.by_count - going_on < WORTH_TAKING {
                continue;
            }
            told.by_picture += (FAR_SHARE * (far.by_picture - told.by_picture)).min(MOST_FAR);
            told.by_picture -= near;
            join.worth = told.all();
            join.lacks = (sure - told.by_picture).max(0.0);
            joins.push(join);
        }
        Ok(())
    }

    /// The best places to go on behind `mark` by what the index says, when
    /// `before` is known of the units in front of it.
    fn propose(&self, mark: &Mark, before: &[McuSample], guide: &Predictor<'_>) -> Vec<Proposal> {
        let photograph = self.decoder.photograph;
        // Going on where the data does is no join.
        let own: Spans = self.pieces(mark.at.saturating_add(1)).collect();
        let piece = self.joins.len();
        let mut places = self.ground.strands.propose(
            &photograph.header,
            guide,
            before,
            mark.at,
            photograph.grids.own(),
            |at| {
                self.ground.taken.contains(at)
                    || own.contains(at)
                    || self.refused.contains(&(piece, at))
            },
        );
        let more = self.ground.strands.cluster_count(photograph.grids.own()) / ONE_MORE_IN;
        places.truncate((TRIED_PLACES + more).min(MOST_TRIED_PLACES));
        places
    }

    /// What is known when the photograph goes on at `join`.
    fn gone_on(&mut self, known: &Known, mut join: Join) -> Known {
        let unit = join.mark.unit();
        let own_end = self.own_end(known);
        if own_end.unit() < unit {
            join.own_end = own_end;
        }
        self.falls.retain(|fall| fall.unit <= unit);
        let within = known.marks.iter().take_while(|mark| mark.unit() < unit);
        self.within.extend(within);
        self.joins.push(join);
        self.decoder.starts.push(join.at);
        let mut known = self.last_piece(known);
        self.ends_where_torn(&mut known);
        known
    }

    /// The same when the photograph goes only up to the piece of that number.
    fn back_to(&mut self, piece: usize, known: &Known) -> Known {
        self.joins.truncate(piece);
        self.decoder.starts.truncate(piece + 1);
        let unit = self.first_unit();
        self.within.retain(|mark| mark.unit() < unit);
        self.falls.retain(|fall| fall.piece < piece);
        self.refused.retain(|(before, _)| *before <= piece);
        self.last_piece(known)
    }

    /// The last piece once more, when `known` holds the units before it.
    fn last_piece(&mut self, known: &Known) -> Known {
        let Some(join) = self.joins.last() else {
            return self.decoder.first_piece();
        };
        let looks = known.looks[..join.mark.unit()].to_vec();
        self.decoder.piece(&join.mark, join.at, looks)
    }

    /// Goes back to where the photograph went wrong, when nothing goes on behind
    /// its last piece. `false` when it did not.
    ///
    /// Without a fall that piece shows the photograph up to its end. When it ends
    /// an image too soon, has all units and no end behind them, or goes on as no
    /// picture can, it is another part of the photograph or another shot of the
    /// same scene. That began where the pixels say so, or else at the join for
    /// which least speaks. One across which they go on is wrong only when that end
    /// is surely the piece's own.
    fn goes_back(&mut self, known: &mut Known) -> bool {
        if known.fell || self.has_fallen() || !matches!(known.end, End::Short | End::Broke) {
            return false;
        }
        let Some(off) = self.decoder.off(known) else {
            return false;
        };
        if self.tears(known, true).is_some() {
            return true;
        }
        let joins = self.joins.iter().enumerate();
        let joins = joins.filter(|(_, join)| off >= WORTH_WEIGHING || join.torn > SEAMLESS);
        let Some((index, join)) = joins.min_by(|a, b| a.1.worth.total_cmp(&b.1.worth)) else {
            return false;
        };
        let at = join.at;
        *known = self.back_to(index, known);
        self.refused.push((index, at));
        self.ends_where_torn(known);
        true
    }

    /// Ends the last piece where its pixels say that something else begins and the
    /// row above does not speak against that, unless the photograph has all its
    /// units with it.
    ///
    /// The evidence can go on there. The rows of another photograph foretell each
    /// other as well as those of this one, once there is one of them.
    fn ends_where_torn(&mut self, known: &mut Known) {
        if !matches!(known.end, End::Whole(_)) {
            self.tears(known, false);
        }
    }

    /// Ends the photograph at the first place within a piece where its pixels say
    /// that something else begins, and returns how much they do. `None` when they
    /// do so nowhere. The row above may outweigh them, unless it is known that the
    /// photograph `is_off` somewhere.
    fn tears(&mut self, known: &mut Known, is_off: bool) -> Option<f32> {
        let (end, units) = asked_up_to(known.end, &known.marks, known.looks.len())?;
        let pieces: Vec<_> = self.pieces(end).collect();
        let marks = [&*self.within, &known.marks].concat();
        let looks = &known.looks[..units];
        let (index, speaks) = self.decoder.tear(&marks, looks, &pieces, is_off)?;
        let torn = marks[index];
        let before = |join: &Join| join.mark.unit() <= torn.unit();
        let piece = self.joins.partition_point(before);
        if piece < self.joins.len() {
            *known = self.back_to(piece, known);
        }
        self.ends_at(known, torn);
        Some(speaks)
    }

    /// Ends the last piece at `mark`. What the evidence did behind that no longer counts.
    fn ends_at(&mut self, known: &mut Known, mark: Mark) {
        known.ends_at(mark);
        self.falls.retain(|fall| fall.unit <= mark.unit());
    }

    /// The units where the evidence of the last piece fell most and rose again,
    /// the deepest fall last.
    fn falls_of(&self, known: &Known) -> Vec<usize> {
        /// Falls that are asked about, and how deep one is at the least.
        const DEEPEST: usize = 4;
        const SHALLOWEST: f32 = 5.0;
        /// Rows after which what follows a fall is looked at by itself.
        const ROWS: usize = 2;

        let (from, across) = (self.first_unit(), self.decoder.photograph.across());
        let (mut top, mut at, mut depth) = (0.0_f32, from, 0.0_f32);
        let mut falls: Vec<(f32, usize)> = Vec::new();
        let guide = self.decoder.photograph.guide(known, from);
        for (sum, unit) in guide.walk_evidence(&known.looks, from, RowsAbove::All) {
            depth = depth.max(top - sum);
            if sum >= top || unit - at > ROWS * across {
                if depth > SHALLOWEST {
                    falls.push((depth, at));
                }
                (top, at, depth) = (sum, unit, 0.0);
            }
        }
        falls.sort_by(|a, b| b.0.total_cmp(&a.0));
        falls.truncate(DEEPEST);
        falls.into_iter().rev().map(|(_, unit)| unit).collect()
    }

    /// What is known when the evidence is taken up again a row behind where it
    /// fell. Unless what follows makes up for that, the fall is noted. Less than a
    /// row never does: the decoder fails there because the piece has ended.
    fn gone_past(&mut self, mut known: Known) -> Known {
        let photograph = self.decoder.photograph;
        let (fell_at, units) = (known.kept, known.looks.len());
        let looks = &known.looks[..units.min(fell_at + WEIGHED_UNITS)];
        let guide = photograph.guide(&known, fell_at);
        let tells = guide.evidence_curve(looks, fell_at, RowsAbove::BeforeData);
        let fallen = guide.evidence_curve(looks, fell_at, RowsAbove::All);
        let fallen = fallen.into_iter().fold(0.0, f32::min);
        let is_made_up_for =
            highest(&tells) + fallen >= UNEXPLAINED && rises_again(&tells) >= RISES_AGAIN;
        let next = fell_at + photograph.across().next_multiple_of(WINDOW_MCUS);
        if next >= units || !is_made_up_for {
            self.falls.push(Spot {
                piece: self.joins.len(),
                unit: fell_at,
                at: self.own_end(&known).at,
            });
        }
        if next < units {
            return self.decoder.judged(known, next);
        }
        (known.kept, known.fell) = (units, false);
        known
    }

    /// Finds out which joins of a photograph that has all its units have a rival
    /// that leads on to as many: to the end of the image from the last one, and
    /// from any other to where the next piece begins.
    fn find_twins(&mut self) {
        let total = self.decoder.photograph.total();
        for index in 0..self.joins.len() {
            let Join {
                mark, at, rival, ..
            } = self.joins[index];
            let Some(rival) = rival else { continue };
            let next = self.joins.get(index + 1).map(|join| join.mark);
            let units = next.map_or(total, |next| next.unit()) - mark.unit();
            // One more goes across the end of the piece.
            let units = units + usize::from(next.is_some());
            let track = self.decoder.track(&mark, rival, units, &mut Vec::new());
            let cost = &mut self.decoder.cost;
            cost.add_path_decode(track.bytes);
            self.joins[index].has_twin = match next {
                None => matches!(track.end, End::Whole(_)),
                Some(next) => track.marks.iter().any(|mark| {
                    mark.unit() == next.unit()
                        && mark.at.checked_sub(rival) == next.at.checked_sub(at)
                }),
            };
        }
    }

    /// The photograph as far as every join is sure, and as far as every fall of
    /// the evidence is made up for. It is whole when it ends at `end` then.
    fn path(&self, known: &Known, end: Option<u64>) -> Path {
        let photograph = self.decoder.photograph;
        let last = self.joins.len();
        let ends = |piece: usize, mark: Mark| Spot {
            piece,
            unit: mark.unit(),
            at: mark.at,
        };
        let of_join = |(piece, join): (usize, &Join)| ends(piece, join.own_end);
        let joins = self.joins.iter().enumerate();
        let furthest = end.map_or_else(
            || ends(last, self.own_end(known)),
            |at| Spot {
                piece: last,
                unit: photograph.total(),
                at,
            },
        );

        // The right number of units speaks for all pieces together, so it makes up
        // for what the picture lacks at one place or another. But not where another
        // place has the right number as well.
        let twin = joins.clone().find(|(_, join)| join.has_twin).map(of_join);
        let weak = joins.map(|(piece, join)| (of_join((piece, join)), join.lacks));
        let falls = self.falls.iter();
        let falls = falls.map(|fall| (*fall, self.lacks_behind(known, fall, end.is_some())));
        let weak: Vec<(Spot, f32)> = weak
            .chain(falls)
            .filter(|(_, lacks)| *lacks > 0.0)
            .collect();
        let lacking: f32 = weak.iter().map(|(_, lacks)| lacks).sum();
        let is_counted = end.is_some() && lacking <= by_count(photograph.total());
        // Without that number the picture may tell as much of another shot of the
        // scene, unless the pixels go on there.
        let joins = self.joins.iter().enumerate();
        let bare = joins.filter(|(_, join)| end.is_none() && join.torn > SEAMLESS);
        let doubtful = weak
            .into_iter()
            .map(|(spot, _)| spot)
            .filter(|_| !is_counted)
            .chain(twin)
            .chain(bare.map(of_join));
        let doubtful = doubtful.min_by_key(|spot| spot.unit);
        let reached = doubtful
            .filter(|spot| spot.unit <= furthest.unit)
            .unwrap_or(furthest);
        let next = self
            .joins
            .get(reached.piece)
            .filter(|join| join.own_end.unit() == reached.unit);
        let undecided = next.and_then(|join| join.rival.map(|rival| [join.at, rival]));

        let certain = &self.joins[..reached.piece];
        let ends = certain.iter().map(|join| join.mark.at).chain([reached.at]);
        let pieces = self.decoder.starts.iter().zip(ends);
        let extents = pieces
            .filter(|(start, end)| *start < end)
            .map(|(&start, end)| ByteRange::new(ByteOffset::new(start), end - start));
        let worths = certain.iter().map(|join| join.worth);
        Path {
            extents: extents.collect(),
            units: u32::try_from(reached.unit).unwrap_or(u32::MAX),
            is_whole: end.is_some() && doubtful.is_none(),
            weakest: worths.fold(f32::MAX, f32::min),
            undecided: undecided.map(|places| places.map(ByteOffset::new)),
        }
    }

    /// How much more the units behind `fall` would have to tell the photograph
    /// to be as sure as a join has to be.
    ///
    /// Nothing in the last piece of one that `is_whole`: with all its units and
    /// its end, that is the photograph's up to there.
    fn lacks_behind(&self, known: &Known, fall: &Spot, is_whole: bool) -> f32 {
        let next = self.joins.get(fall.piece).map(|join| join.mark.unit());
        if is_whole && next.is_none() {
            return 0.0;
        }
        let until = next
            .unwrap_or(known.kept)
            .clamp(fall.unit, known.looks.len());
        // The tones of the thumbnail are those it had up to the fall. Fitted to
        // what follows they would come near to other data as well.
        let guide = self.decoder.photograph.guide(known, fall.unit);
        let curve = guide.evidence_curve(&known.looks[..until], fall.unit, RowsAbove::BeforeData);
        let lacks = (sure_of(known) - highest(&curve)).max(0.0);
        if is_whole { lacks.min(UNUSUAL) } else { lacks }
    }
}

/// How far the pixels of a photograph are asked whose last piece has these `marks`
/// and ended at `end`, with so many `units` in all: up to which byte, and up to
/// which unit. `None` when that has no cluster.
fn asked_up_to(end: End, marks: &[Mark], units: usize) -> Option<(u64, usize)> {
    let last = marks.last()?;
    Some(match end {
        End::Whole(end) => (end, units),
        _ => (last.at, last.unit()),
    })
}

/// Whether nothing at all changes in `looks` around unit `first`, which goes across the
/// end of a cluster.
///
/// Where a piece ends the data of something else goes on in the middle of a unit, and
/// the decoder makes something of both. So that is no such place, though a picture that
/// rests on one level tells nothing of whose it is.
fn rests_across(looks: &[McuSample], first: usize) -> bool {
    /// Units behind it that have to be like it.
    const UNITS: usize = 16;

    let around = first
        .checked_sub(1)
        .and_then(|last| looks.get(last..=last + UNITS));
    around.is_some_and(|units| units.iter().all(|unit| *unit == units[0]))
}

/// What a join has to tell to stand, in a photograph of which `known` is known.
fn sure_of(known: &Known) -> f32 {
    if known.sketch.is_some() {
        SURE
    } else {
        SURE_BY_ROWS
    }
}

/// What it tells that an image ends with the last of `total` units.
fn by_count(total: usize) -> f32 {
    to_f32(total).ln()
}

/// The most that the evidence gets to, or nothing when it only falls.
fn highest(curve: &[f32]) -> f32 {
    curve.iter().copied().fold(0.0, f32::max)
}

/// By how much the evidence rises behind the lowest that it gets to.
fn rises_again(curve: &[f32]) -> f32 {
    let (mut lowest, mut rises) = (0.0_f32, 0.0_f32);
    for sum in curve {
        if *sum < lowest {
            (lowest, rises) = (*sum, 0.0);
        }
        rises = rises.max(sum - lowest);
    }
    rises
}

/// The most that the evidence of a piece gets to before it falls so far that the
/// piece would have ended there, and after how many units it does.
///
/// It counts from where the `first` units end. They are its first cluster, and all
/// of that is the photograph's or nothing of the piece is.
fn reached(curve: &[f32], first: usize) -> (f32, usize) {
    let windows = (first / WINDOW_MCUS).clamp(1, curve.len().max(1));
    let (mut most, mut until) = (f32::NEG_INFINITY, windows);
    for (window, sum) in curve.iter().enumerate().skip(windows - 1) {
        if most - sum > MAX_EVIDENCE_DROP {
            break;
        }
        if *sum > most {
            (most, until) = (*sum, window + 1);
        }
    }
    (most.max(0.0), first.max(until * WINDOW_MCUS))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{
        ByteOffset, ByteRange, ClusterGrid, Decoder, MAX_EVIDENCE_DROP, Path, Photograph, Scratch,
        Spans, WINDOW_MCUS, reached,
    };
    use crate::fixture::images::photo_jpeg;

    /// The search knows more of a photograph than its bytes. Who opens the file
    /// has these alone.
    #[test]
    fn what_is_no_image_to_its_reader_is_not_whole() {
        let image = photo_jpeg(320, 240, 0x101E_0001);
        let (src, len) = (&mut Cursor::new(&image), image.len() as u64);
        let (start, taken) = (ByteOffset::new(0), Spans::default());
        let photograph =
            Photograph::read(src, start, len, ClusterGrid::default(), &mut Scratch::new());
        let photograph = photograph.expect("memory").expect("a header");
        let scratch = &mut Scratch::new();
        let mut decoder = Decoder::new(src, &photograph, &taken, len, scratch);
        let mut is_whole = |pieces: &[(u64, u64)]| {
            let pieces = pieces.iter();
            let path = Path {
                extents: pieces
                    .map(|&(from, to)| ByteRange::new(ByteOffset::new(from), to - from))
                    .collect(),
                units: photograph.header.mcu_count(),
                is_whole: true,
                weakest: 40.0,
                undecided: None,
            };
            decoder.confirmed(path).is_whole
        };
        let half = len / 2;
        assert!(is_whole(&[(0, half), (half, len)]));
        assert!(!is_whole(&[(0, half), (half + 200, len)]), "a gap");
        assert!(!is_whole(&[(0, len - 1)]), "without its last byte");
        assert!(
            !is_whole(&[(0, len), (0, 1)]),
            "with one that is not its own"
        );
    }

    /// All of the first cluster of a piece is the photograph's or nothing of the
    /// piece is, so a coincidence in front of its end says nothing.
    #[test]
    fn evidence_counts_from_the_end_of_the_first_cluster() {
        let first = 4 * WINDOW_MCUS;
        let falls = [9.0, 25.0, 12.0, -20.0, -60.0, -90.0];
        assert!(reached(&falls, first).0 <= 0.0);
        let goes_on = [9.0, 25.0, 12.0, 20.0, 31.0, 18.0];
        let (most, units) = reached(&goes_on, first);
        assert!((most - 31.0).abs() < 1e-6 && units == 5 * WINDOW_MCUS);
        // Behind that it counts up to where the piece would have ended.
        let ends = [5.0, 9.0, 16.0, 22.0, 22.0 - MAX_EVIDENCE_DROP - 1.0, 80.0];
        assert!((reached(&ends, first).0 - 22.0).abs() < 1e-6);
        // A cluster that is not there to its end says what there is of it.
        assert!((reached(&[3.0, 8.0], first).0 - 8.0).abs() < 1e-6);
        assert!(reached(&[], first).0 <= 0.0);
    }
}
