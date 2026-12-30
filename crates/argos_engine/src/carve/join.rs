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
//! asked what else goes on there ([`find_break`]).

use std::io::{Read, Seek};
use std::ops::ControlFlow;

use super::entropy::{DecoderPosition, JpegHeader, ScanSource, ScanStop};
use super::evidence::{
    MAX_EVIDENCE_DROP, McuSample, Predictor, RowsAbove, Thumbnail, ThumbnailOverlay, WINDOW_MCUS,
};
use super::raster::Raster;
use super::runs::{DecodableRuns, ExpectedMcus, Proposal};
use super::{
    BLOCK_BYTES, BrokenImage, ClusterGrid, ClusterGrids, Cost, ExtentReader, MAX_FRAGMENTS,
    SECTOR_BYTES, Scratch, Verdict, jpeg, raster, to_f32, to_usize,
};
use crate::finding::{ByteOffset, ByteRange, Format, MediumError, Spans};

/// Most units a photograph has that is put together: 67 million pixels of the
/// smallest units there are. Their levels are in memory at once
/// (`A-BOUNDED-ALLOC`).
pub(super) const MAX_MCUS: usize = 1 << 20;

/// Units that a place is judged by, and those by which the best few are
/// weighed. A sky tells little, and what comes behind it more.
const TRIAL_MCUS: usize = 512;
const LONG_TRIAL_MCUS: usize = 4096;

/// Places tried behind each end: at the least, one more for each so many there
/// are, and at the most. On a hard disk each is a movement of its head.
///
/// Among 35,000 places sixteen find what forty-eight do, but for one photograph
/// in nine hundred. The right one stands behind more others the more there are.
const MIN_TRIED_PLACES: usize = 16;
const CLUSTERS_PER_EXTRA_PLACE: usize = 1 << 15;
const MAX_TRIED_PLACES: usize = 64;

/// Places of those that are weighed.
const MAX_LONG_TRIALS: usize = 4;

/// What a place has to tell more than going on where the data does, to be
/// weighed and to be taken.
///
/// Of a million places in photographs of other scenes ten tell the latter by
/// chance, and a large disk holds more than that. A photograph is not to be
/// followed into each of them.
const MIN_PLAUSIBLE_EVIDENCE: f32 = 6.0;
const MIN_JOIN_EVIDENCE: f32 = 15.0;

/// What a join has to tell to stand, with a thumbnail and by the row above
/// alone.
///
/// Of about 4,900 ends whose rest was gone, none found more than 21.4 among the
/// 343,000 places of 1,700 photographs of other scenes with a thumbnail, nor 15
/// without. Of 100 right joins 99 tell more than 47 with one, and more than 36
/// without.
const MIN_SURE_EVIDENCE: f32 = 30.0;
pub(super) const MIN_SURE_ROW_EVIDENCE: f32 = 15.0;

/// The most that the pixels count for a last piece within one block, of which the
/// picture tells little.
///
/// Little speaks for a wrong one as well. Of 51,000 such ends of other
/// photographs, each with exactly the units that were missing, none had more than
/// 13.4 for it with this and 10.6 without. So [`MIN_SURE_ROW_EVIDENCE`] is enough, with a
/// thumbnail too.
const MAX_PIXEL_EVIDENCE: f32 = 10.0;

/// What a join has to tell more than the best other place behind the same
/// pieces, unless that has the same data.
///
/// The evidence is a logarithm, so this is 22,000 to one. Another photograph of
/// the same scene can come nearer than that, and then neither is taken.
const MIN_RIVAL_MARGIN: f32 = 10.0;

/// What the pixels have to say against a join to refuse it, and what for one that
/// stands without the count of units ([`Raster::discontinuity`](super::raster)).
///
/// In 97 photographs, each of another camera, a cluster ends at 38,900 places.
/// None of these says more than 5 against itself, and 99 in 100 say 30 for
/// themselves. Of the joins between two shots that lie 0.2% to 2% of the picture
/// apart 94 in 100 are refused, and one says 30 for itself.
pub(super) const MAX_DISCONTINUITY: f32 = 10.0;
const MAX_SEAMLESS_DISCONTINUITY: f32 = -30.0;

/// Whether another picture begins where the pixels say so much against going on, and
/// the row above tells so much for it ([`Photograph::row_evidence`]).
///
/// A program that made a photograph smaller and wrote it anew leaves its own lines in
/// it, and a wall or a page has some too. In 1,774 whole pictures the pixels say more
/// than [`MAX_DISCONTINUITY`] at 201 of 347,000 ends of clusters. Weighed like this they do at three,
/// all of them in a page of text. Where the data of another photograph begins the row
/// above tells nothing. Between shots that lie up to 2% of the picture apart the pixels
/// say it at 682 of 792 joins, and the row above outweighs 19 of these.
pub(super) fn is_discontinuous(speaks: f32, goes_on: impl FnOnce() -> f32) -> bool {
    /// How many times what the row above tells the pixels have to say.
    const OUTWEIGHED: f32 = 6.0;

    speaks > MAX_DISCONTINUITY && goes_on() < MIN_PLAUSIBLE_EVIDENCE.max(speaks / OUTWEIGHED)
}

/// How far below nothing what follows a fall of the evidence may stay, with how
/// far it fell, to pass for the photograph's own, and by how much it has to rise again
/// behind the lowest it gets to.
///
/// Of 4,976 falls where the data of another photograph began 21 would pass by the first
/// alone, and four do by both. Plain data says little against any picture, and nothing
/// for it.
const MIN_EVIDENCE_AFTER_DROP: f32 = -10.0;
const MIN_RISE_AFTER_DROP: f32 = 4.0;

/// The most that such a fall counts for in a photograph that has all its units.
/// One whole photograph in a hundred has one.
const MAX_COMPLETE_DROP_PENALTY: f32 = 5.0;

/// Falls of the evidence that nothing explained before a photograph is given up.
/// One with more has a thumbnail of another picture.
const MAX_UNEXPLAINED_DROPS: usize = 24;

/// How often one photograph is asked where it goes on. The bound keeps a
/// crafted medium from driving the search.
const MAX_SEARCH_STEPS: usize = 400;

/// A JPEG whose pieces are looked for.
#[derive(Clone, Debug)]
pub struct Photograph {
    header: JpegHeader,
    start: u64,
    /// Where its data begins.
    data_start: DecoderPosition,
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
        if to_usize(header.mcu_count()) > MAX_MCUS {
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
            data_start: data,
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
    pub(super) fn mcus_per_row(&self) -> usize {
        to_usize(self.header.mcus_per_row())
    }

    pub(super) fn mcu_count(&self) -> usize {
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
    pub(super) fn data_start_in_file(&self) -> DecoderPosition {
        self.data_start
            .rebased(self.data_start.byte_offset().saturating_sub(self.start))
    }

    /// Where its first piece begins to say what it shows.
    fn header_cut(&self) -> CutPoint {
        CutPoint {
            offset: self.data_start.byte_offset(),
            boundary: self.data_start,
        }
    }

    /// Its bytes up to `end`, when nothing else lies between them.
    fn range_up_to(&self, end: u64) -> ByteRange {
        ByteRange::new(ByteOffset::new(self.start), end.saturating_sub(self.start))
    }

    /// What foretells it, when `known` is known of it and it is asked about from
    /// unit `from` on.
    fn predictor<'a>(&self, known: &'a DecodedPrefix, from: usize) -> Predictor<'a> {
        Predictor::new(&self.header, known.overlay.as_ref(), &known.samples, from)
    }

    /// What the row above tells for data that shows `looks` to go on behind unit
    /// `from` by itself, whatever photograph it is of.
    ///
    /// It is the most that it gets to, for a piece ends where a cluster does. What
    /// speaks against the photograph behind units of its own is something in the
    /// picture. It tells [`MIN_SURE_ROW_EVIDENCE`] of 998 in 1,000 clusters within a photograph,
    /// and of 5 in a million that begin with anything else.
    pub(super) fn row_evidence(&self, looks: &[McuSample], from: usize) -> f32 {
        let guide = Predictor::new(&self.header, None, looks, from);
        let end = looks.len().min(from + self.mcus_per_row());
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
    fn other_picture_begins_at(
        &self,
        sketch: &ThumbnailOverlay,
        looks: &[McuSample],
        from: usize,
    ) -> bool {
        const FALLS: f32 = 8.0;
        const MAKES_UP: f32 = 10.0;
        /// Rows in which it falls, and in which it is made up for.
        const FALLS_IN: usize = 2;
        const MADE_UP_IN: usize = 8;

        if from < self.mcus_per_row() {
            return false;
        }
        let guide = Predictor::new(&self.header, Some(sketch), looks, from);
        let curve = |rows_behind: usize, rows: RowsAbove| {
            let end = looks.len().min(from + rows_behind * self.mcus_per_row());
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
struct CutPoint {
    /// The end of a cluster.
    offset: u64,
    /// The last place between two units in front of that.
    boundary: DecoderPosition,
}

impl CutPoint {
    fn mcu_index(&self) -> usize {
        to_usize(self.boundary.mcu_index())
    }
}

/// How a run of the decoder ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PieceEnd {
    /// Behind the last unit, with the end of the image at this byte.
    Complete(u64),
    /// At the end of an image that came too soon.
    Short,
    /// Where the data was no longer of this coding, or none was left.
    Broke,
    /// After as many units as were asked for.
    LimitReached,
    /// Where the pixels say that something else begins.
    Discontinuity,
}

/// The first piece of a photograph, as far as its evidence goes.
#[derive(Clone, Copy, Debug)]
pub struct FirstPiece {
    /// The bytes of the piece, from the first of the header on.
    pub range: ByteRange,
    /// How many of them the header has. They are the photograph's whatever else
    /// they are, as its thumbnail is.
    pub header_len: u64,
    /// Units of the image in the others.
    pub mcus: u32,
    /// Whether the thumbnail in the header shows that image.
    pub matches_thumbnail: bool,
}

/// What a photograph is put together from.
#[derive(Clone, Copy, Debug)]
pub struct SearchArea<'a> {
    /// What lies on the medium of data with its coding.
    pub runs: &'a DecodableRuns,
    /// Bytes of which it is known what they are. No piece holds any of them.
    pub taken: &'a Spans,
    /// Where the medium ends.
    pub medium_len: u64,
}

/// A photograph as far as it was put together.
#[derive(Clone, Debug, PartialEq)]
pub struct Assembly {
    /// Its pieces in the order of the file, up to the end of the image when it
    /// is whole.
    pub extents: Vec<ByteRange>,
    /// Units of the image in them, to within a cluster.
    pub mcus: u32,
    /// Whether that is all of it.
    pub is_whole: bool,
    /// What its weakest join tells. Less than nothing when it is whole as it lies
    /// and its pixels are torn.
    pub certainty: f32,
    /// Two places where it may go on, when it ends because they tell as much. Once
    /// one of them is another's it is no longer in doubt.
    pub possible_continuations: Option<[ByteOffset; 2]>,
}

/// Follows the first piece of `photograph`, and says how far it goes.
pub fn follow_first_piece<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    taken: &Spans,
    medium_len: u64,
    scratch: &mut Scratch,
) -> (FirstPiece, Cost) {
    let mut decoder = PieceDecoder::new(src, photograph, taken, medium_len, scratch);
    let mut known = decoder.first_piece();
    if let Some((until, units)) = decodable_end(known.end, &known.cuts, known.samples.len()) {
        let pieces = [photograph.range_up_to(until)];
        let looks = &known.samples[..units];
        if let Some((torn, _)) = decoder.locate_discontinuity(&known.cuts, looks, &pieces, false) {
            known.truncate_at(known.cuts[torn]);
        }
    }
    let until = known.cuts.last().map_or(0, |mark| mark.offset);
    if let Some(mark) = decoder.find_other_picture(&known, &[photograph.range_up_to(until)]) {
        known.truncate_at(mark);
    }
    let last = known.cuts[..decoder.own_cut_count(&known)].last();
    let end = last.map_or(photograph.data_start.byte_offset(), |mark| mark.offset);
    let beginning = FirstPiece {
        range: photograph.range_up_to(end),
        header_len: photograph
            .data_start
            .byte_offset()
            .saturating_sub(photograph.start),
        mcus: last.map_or(0, |mark| mark.boundary.mcu_index()),
        matches_thumbnail: known.overlay.is_some(),
    };
    (beginning, decoder.cost)
}

/// Where a `photograph` that is whole as it lies, up to `end`, breaks all the same.
///
/// The halves of two photographs can lie one behind the other, and have the right
/// number of units together. Who opens the file sees two pictures. It breaks where
/// its pixels say most that another shot begins, or where its levels leave what a
/// picture has. `None` when neither says so.
pub fn find_break<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    end: u64,
    scratch: &mut Scratch,
) -> Option<BrokenImage> {
    let nobody = Spans::default();
    let mut decoder = PieceDecoder::new(src, photograph, &nobody, end, scratch);
    let mut looks = Vec::new();
    let track = decoder.decode(
        &photograph.header_cut(),
        photograph.data_start.byte_offset(),
        usize::MAX,
        &mut looks,
    );
    let (until, units) = decodable_end(track.end, &track.cuts, looks.len())?;
    let pieces = [photograph.range_up_to(until)];
    let index = match decoder.locate_discontinuity(&track.cuts, &looks[..units], &pieces, true) {
        Some((index, _)) => index,
        None if matches!(track.end, PieceEnd::Complete(_)) => return None,
        None => track.cuts.len() - 1,
    };
    let CutPoint {
        offset: at,
        boundary: place,
    } = track.cuts[index];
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
    ground: SearchArea<'_>,
    scratch: &mut Scratch,
    stop: &dyn Fn() -> bool,
) -> (Option<Assembly>, Cost) {
    let mut search = JoinSearch {
        decoder: PieceDecoder::new(src, photograph, ground.taken, ground.medium_len, scratch),
        area: ground,
        must_stop: stop,
        joins: Vec::new(),
        inner_cuts: Vec::new(),
        unexplained_drops: Vec::new(),
        rejected: Vec::new(),
    };
    let path = search.run().ok().map(|path| search.decoder.confirm(path));
    (path, search.decoder.cost)
}

/// What is known of a photograph, up to where its last piece decodes.
#[derive(Clone, Debug)]
struct DecodedPrefix {
    /// Of every unit from the first on.
    samples: Vec<McuSample>,
    /// The view of the thumbnail that foretells them.
    overlay: Option<ThumbnailOverlay>,
    /// The places where the last piece may end, and how it does.
    cuts: Vec<CutPoint>,
    end: PieceEnd,
    /// The unit up to which the evidence goes, and whether it falls there. It
    /// goes to the last one that decoded otherwise.
    evidence_end: usize,
    has_dropped: bool,
}

impl DecodedPrefix {
    /// Ends the last piece at `torn`, one of its marks, where the pixels say that
    /// something else begins.
    fn truncate_at(&mut self, torn: CutPoint) {
        let kept = self.cuts.partition_point(|mark| mark.offset <= torn.offset);
        self.cuts.truncate(kept);
        self.samples.truncate(torn.mcu_index());
        self.end = PieceEnd::Discontinuity;
        // Where the evidence fell before that, it still did.
        if !self.has_dropped || self.evidence_end > torn.mcu_index() {
            (self.evidence_end, self.has_dropped) = (torn.mcu_index(), false);
        }
    }

    /// The likeliest ends of a piece whose evidence goes up to unit `kept`, the
    /// first first. Another piece can only go on where one of its `own` clusters ends.
    ///
    /// When the evidence `fell` there, the piece ends near by. Otherwise the
    /// decoder failed, which it does soon behind the end, but not always in the
    /// same cluster.
    fn likely_ends(
        &self,
        kept: usize,
        fell: bool,
        own: ClusterGrid,
    ) -> impl Iterator<Item = &CutPoint> {
        /// Most ends that are looked at.
        const MOST: usize = 4;

        let marks: Vec<&CutPoint> = self
            .cuts
            .iter()
            .filter(|mark| own.contains(mark.offset))
            .collect();
        let near = marks.partition_point(|mark| mark.mcu_index() < kept);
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
        marks.filter(|mark| mark.mcu_index() > 0).take(MOST)
    }
}

/// What a photograph tells of a place where it may go on.
#[derive(Clone, Copy, Debug, Default)]
struct CandidateScore {
    /// What the picture does.
    picture: f32,
    /// What the number of units does, when the image ends there with the last
    /// one of the photograph. One end in so many does by chance.
    count: f32,
    /// Units up to where the picture tells most.
    mcus: usize,
    /// Bytes from the place on that were read for it.
    bytes: u64,
}

impl CandidateScore {
    fn total(self) -> f32 {
        self.picture + self.count
    }
}

/// Decodes a photograph along the medium.
struct PieceDecoder<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    photograph: &'a Photograph,
    taken: &'a Spans,
    medium_len: u64,
    /// Where each of its pieces begins, in the order of the file.
    piece_starts: Vec<u64>,
    cost: Cost,
}

/// What the decoder met along a piece.
struct DecodedPiece {
    /// The places where the piece may end.
    cuts: Vec<CutPoint>,
    end: PieceEnd,
    /// Bytes that it read.
    bytes: u64,
}

impl<'a, R: Read + Seek> PieceDecoder<'a, R> {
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
            piece_starts: vec![photograph.start],
            cost: Cost::default(),
        }
    }

    /// Decodes on behind `mark`, at `at`, for `most` units, and adds them to
    /// `looks`.
    ///
    /// It ends in front of the next bytes that somebody has, or the photograph
    /// itself. A place that cannot be read ends it too, as data does that does
    /// not decode.
    fn decode(
        &mut self,
        mark: &CutPoint,
        at: u64,
        most: usize,
        looks: &mut Vec<McuSample>,
    ) -> DecodedPiece {
        self.decode_with(&self.photograph.header, mark, at, most, looks)
    }

    /// The same for data that is read with `header`.
    fn decode_with(
        &mut self,
        header: &JpegHeader,
        mark: &CutPoint,
        at: u64,
        most: usize,
        looks: &mut Vec<McuSample>,
    ) -> DecodedPiece {
        /// How far in front of the end of a cluster the data can fail and still
        /// have been the photograph's: a code that goes across it is met whole.
        const AHEAD: u64 = 8;

        let photograph = self.photograph;
        let own = self
            .piece_starts
            .iter()
            .copied()
            .filter(|start| *start > at);
        let until = own
            .chain([self.taken.next_covered(at), self.medium_len])
            .min();
        let until = until.unwrap_or(at);
        // What is left of the piece before, whose last unit goes across.
        let tail = mark.offset.saturating_sub(mark.boundary.byte_offset());
        let extents = [
            ByteRange::new(ByteOffset::new(mark.boundary.byte_offset()), tail),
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
                marks.extend(last.map(|place| CutPoint {
                    offset: next,
                    boundary: place,
                }));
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
        let outcome = source.follow(mark.boundary, sector_at, |unit| {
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
            return DecodedPiece {
                cuts: marks,
                end: PieceEnd::Broke,
                bytes: 0,
            };
        };
        let stopped = on_medium(outcome.end.get()).unwrap_or(at);
        let end = match outcome.stop {
            ScanStop::Complete => PieceEnd::Complete(stopped),
            ScanStop::StoppedByCaller => PieceEnd::LimitReached,
            ScanStop::Short => PieceEnd::Short,
            ScanStop::Broke | ScanStop::Long | ScanStop::Unsupported => PieceEnd::Broke,
        };
        if matches!(end, PieceEnd::Short | PieceEnd::Broke) {
            let ahead = stopped.saturating_add(AHEAD).min(until);
            mark_before(ahead.saturating_add(1), last);
        }
        DecodedPiece {
            cuts: marks,
            end,
            bytes: outcome.end.get(),
        }
    }

    /// The end of the first cluster of a piece that `track` went along.
    fn first_cluster_end<'t>(&self, track: &'t DecodedPiece) -> Option<&'t CutPoint> {
        let own = self.photograph.grids.own();
        track.cuts.iter().find(|mark| own.contains(mark.offset))
    }

    /// Decodes the first piece, and says how far it goes.
    fn first_piece(&mut self) -> DecodedPrefix {
        let mark = self.photograph.header_cut();
        self.read_piece(&mark, mark.offset, Vec::new())
    }

    /// Decodes the piece at `at` behind `mark` to its end, and says how far it
    /// goes. `looks` are those of the units before it.
    fn read_piece(&mut self, mark: &CutPoint, at: u64, mut looks: Vec<McuSample>) -> DecodedPrefix {
        let from = mark.mcu_index();
        let mut track = self.decode(mark, at, usize::MAX, &mut looks);
        track.cuts.retain(|mark| mark.mcu_index() > from);
        self.cost.add_path_decode(track.bytes);
        let by_rows = DecodedPrefix {
            samples: looks,
            overlay: None,
            cuts: track.cuts,
            end: track.end,
            evidence_end: from,
            has_dropped: false,
        };
        let known = self.measure_evidence(by_rows, from);
        let Some(thumbnail) = &self.photograph.thumbnail else {
            return known;
        };
        // The thumbnail is held to what the rows say is one picture.
        let header = &self.photograph.header;
        let Some(sketch) =
            ThumbnailOverlay::best_match(thumbnail, header, &known.samples, known.evidence_end)
        else {
            return known;
        };
        let sketch = Some(sketch);
        self.measure_evidence(
            DecodedPrefix {
                overlay: sketch,
                ..known
            },
            from,
        )
    }

    /// The same with how far the evidence goes from unit `from` on.
    fn measure_evidence(&self, mut known: DecodedPrefix, from: usize) -> DecodedPrefix {
        let (mut highest, mut kept, mut fell) = (0.0, from, false);
        let guide = self.photograph.predictor(&known, from);
        for (sum, unit) in guide.walk_evidence(&known.samples, from, RowsAbove::All) {
            let has_dropped = highest - sum > MAX_EVIDENCE_DROP;
            fell = has_dropped && !self.is_drop_within_own_cluster(&known, kept, unit);
            if fell {
                break;
            }
            if sum >= highest || has_dropped {
                (highest, kept) = (sum, unit);
            }
        }
        (known.evidence_end, known.has_dropped) = (kept, fell);
        known
    }

    /// Whether the evidence fell between the units `kept` and `at` within one
    /// cluster that is the photograph's. A piece ends where a cluster does, so
    /// that is something in the picture.
    ///
    /// The first cluster of a piece is the photograph's by what led there, which
    /// is the header or a join. Of any other its beginning has to say so.
    fn is_drop_within_own_cluster(&self, known: &DecodedPrefix, kept: usize, at: usize) -> bool {
        let next = known.cuts.partition_point(|mark| mark.mcu_index() <= kept);
        let is_one = known
            .cuts
            .get(next)
            .is_some_and(|next| at <= next.mcu_index());
        is_one && self.cluster_continues_picture(known, next, kept)
    }

    /// Whether the units up to `kept` say that the cluster which ends at the mark
    /// of index `next` begins as the photograph's.
    fn cluster_continues_picture(&self, known: &DecodedPrefix, next: usize, kept: usize) -> bool {
        let first = next
            .checked_sub(1)
            .map(|first| known.cuts[first].mcu_index());
        first.is_none_or(|first| {
            if is_flat_across(&known.samples[..kept], first) {
                return true;
            }
            let guide = self.photograph.predictor(known, first);
            highest(&guide.evidence_curve(&known.samples[..kept], first, RowsAbove::BeforeData))
                >= MIN_PLAUSIBLE_EVIDENCE
        })
    }

    /// How surely the last piece is another photograph's from its first unit on,
    /// when nothing in it says so but how it ends: an image does so too soon or too
    /// late, or the levels leave what a picture has. `None` when it is not.
    ///
    /// Something else can also have taken the place of its last cluster alone. So
    /// the row above says whether the units behind that cluster are of the image
    /// before it. Of 4,500 that are, 7 told less than nothing, and of 3,200 that
    /// are not none told [`MIN_PLAUSIBLE_EVIDENCE`].
    fn foreign_piece_evidence(&mut self, known: &DecodedPrefix) -> Option<f32> {
        let mark = known.cuts.last()?;
        let from = mark.mcu_index();
        let (mut looks, mut end) = (known.samples.clone(), known.end);
        if end == PieceEnd::Broke {
            looks.truncate(from);
            let header = self.photograph.header.without_limits();
            let track = self.decode_with(&header, mark, mark.offset, TRIAL_MCUS, &mut looks);
            self.cost.add_probe_bytes(track.bytes);
            if looks.len() <= known.samples.len() {
                return None;
            }
            looks.truncate(
                self.first_cluster_end(&track)
                    .map_or(looks.len(), CutPoint::mcu_index),
            );
            end = track.end;
        }
        let guide = Predictor::new(&self.photograph.header, None, &looks, from);
        match guide
            .evidence_curve(&looks, from, RowsAbove::BeforeData)
            .last()
        {
            Some(tells) => (*tells >= 0.0).then_some(*tells),
            // Other data rarely ends as an image does.
            None => (end == PieceEnd::Short).then_some(0.0),
        }
    }

    /// How many clusters of the piece are the photograph's. The evidence is taken
    /// of several units at once, so it falls a few before a cluster ends that is.
    ///
    /// Clusters of two volumes can end within one block, and a decoder gets over the bytes
    /// in between whatever they are: over 512 of noise in 2 of 100 cases, and of text in
    /// 58. So these have to show that they are the photograph's.
    fn own_cut_count(&self, known: &DecodedPrefix) -> usize {
        let (marks, kept) = (&known.cuts, known.evidence_end);
        let within = marks.partition_point(|mark| mark.mcu_index() <= kept);
        let has_next = within < marks.len() && self.cluster_continues_picture(known, within, kept);
        let mut owned = within + usize::from(has_next);
        let last = marks[..owned].last().map_or(0, |mark| mark.offset);
        while owned > 1
            && last - marks[owned - 2].offset < BLOCK_BYTES as u64
            && !self.cluster_continues_picture(known, owned - 1, kept)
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
    fn score(
        &mut self,
        guide: &Predictor<'_>,
        mark: &CutPoint,
        at: u64,
        most: usize,
        looks: &mut Vec<McuSample>,
    ) -> CandidateScore {
        /// Windows in front of the last unit that show whatever comes there.
        const LAST_WINDOWS: usize = 16;

        let (from, total) = (mark.mcu_index(), self.photograph.mcu_count());
        looks.truncate(from);
        let track = self.decode(mark, at, most, looks);
        self.cost.add_hypothesis(track.bytes);
        let has_all = looks.len() >= total;
        looks.truncate(from + LONG_TRIAL_MCUS);
        let first = match (self.first_cluster_end(&track), track.end) {
            (Some(next), _) => next.mcu_index() - from,
            (None, PieceEnd::Complete(_) | PieceEnd::LimitReached) => looks.len() - from,
            // No piece ends before its first cluster does.
            (None, PieceEnd::Short | PieceEnd::Broke | PieceEnd::Discontinuity) => {
                return CandidateScore::default();
            }
        };
        let curve = guide.evidence_curve(looks, from, RowsAbove::BeforeData);
        let (by_picture, units) = highest_before_drop(&curve, first);
        let mut told = CandidateScore {
            picture: by_picture,
            count: 0.0,
            mcus: units,
            bytes: track
                .bytes
                .saturating_sub(mark.offset - mark.boundary.byte_offset()),
        };
        if !has_all {
            return told;
        }
        if matches!(track.end, PieceEnd::Complete(_)) {
            told.count = count_evidence(total);
            return told;
        }
        // What tells the photograph up to its last unit and does not end there
        // is another one. The evidence fell before that where a piece ended.
        let last = curve.last();
        if last.is_some_and(|last| told.picture - last < MAX_EVIDENCE_DROP) {
            told.picture = 0.0;
            return told;
        }
        let before_last = &curve[..curve.len().saturating_sub(LAST_WINDOWS)];
        (told.picture, told.mcus) = highest_before_drop(before_last, first);
        told
    }

    /// Whether two joins behind `known` lead to the same data, as those to two
    /// copies of one photograph do.
    fn lead_to_same_data(&mut self, known: &DecodedPrefix, one: &Join, other: &Join) -> bool {
        /// Units behind both joins that are compared.
        const COMPARED_UNITS: usize = 256;

        let units = [one.cut.mcu_index(), other.cut.mcu_index()];
        let (first, last) = (units[0].min(units[1]), units[0].max(units[1]));
        let [one, other] = [one, other].map(|join| {
            let unit = join.cut.mcu_index();
            let mut looks = known.samples[first..unit].to_vec();
            let track = self.decode(
                &join.cut,
                join.offset,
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
    fn decode_raster(&mut self, pieces: &[ByteRange]) -> Option<Raster> {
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
    fn locate_discontinuity(
        &mut self,
        marks: &[CutPoint],
        looks: &[McuSample],
        pieces: &[ByteRange],
        is_off: bool,
    ) -> Option<(usize, f32)> {
        let raster = self.decode_raster(pieces)?;
        let mut torn = marks
            .iter()
            .enumerate()
            .map(|(index, mark)| (index, raster.discontinuity(mark.mcu_index()..looks.len())))
            .filter(|(index, speaks)| {
                let goes_on = || {
                    self.photograph
                        .row_evidence(looks, marks[*index].mcu_index())
                };
                is_discontinuous(*speaks, || if is_off { 0.0 } else { goes_on() })
            });
        let first = torn.next()?;
        let row_end = marks[first.0].mcu_index() + self.photograph.mcus_per_row();
        let near = torn.take_while(|(index, _)| marks[*index].mcu_index() < row_end);
        near.chain([first]).max_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// The first mark in the last of the `pieces` of `known` where neither the pixels nor
    /// the row above say that the photograph goes on, and the thumbnail says that it does
    /// not.
    fn find_other_picture(
        &mut self,
        known: &DecodedPrefix,
        pieces: &[ByteRange],
    ) -> Option<CutPoint> {
        let (sketch, units) = (known.overlay.as_ref()?, known.cuts.last()?.mcu_index());
        let (photograph, looks) = (self.photograph, &known.samples[..units]);
        let is_left =
            |mark: &&CutPoint| photograph.other_picture_begins_at(sketch, looks, mark.mcu_index());
        let left: Vec<CutPoint> = known.cuts.iter().filter(is_left).copied().collect();
        if left.is_empty() {
            return None;
        }
        let raster = self.decode_raster(pieces);
        let says = |mark: &CutPoint| {
            let torn = |raster: &Raster| raster.discontinuity(mark.mcu_index()..units);
            raster.as_ref().map_or(0.0, torn)
        };
        left.into_iter()
            .find(|mark| says(mark) > MAX_SEAMLESS_DISCONTINUITY)
    }

    /// The same path, which is whole only when the bytes are an image to who
    /// reads them from the first on.
    fn confirm(&mut self, mut path: Assembly) -> Assembly {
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
    cut: CutPoint,
    /// How far that goes by what it shows itself, when the join does not stand.
    own_end: CutPoint,
    /// Where the next one begins.
    offset: u64,
    /// The unit up to which that tells the photograph, as far as it was looked
    /// at, and the bytes from there on that were read for it.
    checked_until: usize,
    checked_bytes: u64,
    /// What that tells more than going on where the data does.
    evidence_gain: f32,
    /// How much more the picture would have to tell for the join to stand by
    /// that.
    missing_evidence: f32,
    /// A place that does not tell clearly less, and has other data.
    rival: Option<u64>,
    /// Whether the photograph has as many units by way of that place, so that
    /// their number does not tell the two apart.
    is_rival_complete: bool,
    /// What the pixels say against it.
    discontinuity: f32,
}

/// A place in a photograph as far as it is put together.
#[derive(Clone, Copy, Debug)]
struct Position {
    /// Which piece it lies in.
    piece: usize,
    mcu_index: usize,
    /// The end of the last cluster before it.
    offset: u64,
}

/// Whoever waits for the search has told it to stop.
struct Cancelled;

/// The search for the pieces of one photograph, as it stands.
struct JoinSearch<'a, R> {
    decoder: PieceDecoder<'a, R>,
    area: SearchArea<'a>,
    must_stop: &'a dyn Fn() -> bool,
    /// How each piece but the last goes on.
    joins: Vec<Join>,
    /// The ends of clusters within those pieces.
    inner_cuts: Vec<CutPoint>,
    /// Where the evidence fell and nothing behind made up for it.
    unexplained_drops: Vec<Position>,
    /// Places that led to something else, each behind the piece of that number.
    rejected: Vec<(usize, u64)>,
}

impl<R: Read + Seek> JoinSearch<'_, R> {
    fn run(&mut self) -> Result<Assembly, Cancelled> {
        let mut known = self.decoder.first_piece();
        self.end_incomplete_at_discontinuity(&mut known);
        // The photograph as it had all its units and pixels that were torn.
        let mut torn: Option<Assembly> = None;
        // The units where the last piece may have ended before, once nothing goes
        // on behind it.
        let mut earlier: Option<Vec<usize>> = None;
        for _ in 0..MAX_SEARCH_STEPS {
            self.check_cancelled()?;
            if let PieceEnd::Complete(end) = known.end {
                self.check_rivals();
                let path = self.assembly(&known, Some(end));
                let speaks = torn
                    .is_none()
                    .then(|| self.end_at_discontinuity(&mut known, true))
                    .flatten();
                let Some(speaks) = speaks else {
                    return Ok(path);
                };
                torn = Some(Assembly {
                    certainty: path.certainty.min(-speaks),
                    ..path
                });
            }
            // Where the evidence may have fallen and the piece have ended.
            let place = match &mut earlier {
                None => Some((known.evidence_end, known.has_dropped)),
                Some(units) => units.pop().map(|unit| (unit, true)),
            };
            let Some((kept, fell)) = place else {
                if !self.undo_wrong_join(&mut known) {
                    break;
                }
                earlier = None;
                continue;
            };
            if self.decoder.piece_starts.len() >= MAX_FRAGMENTS {
                break;
            }
            if let Some(join) = self.best_join(&known, kept, fell)? {
                known = self.follow(&known, join);
                earlier = None;
            } else if !known.has_dropped {
                earlier.get_or_insert_with(|| self.deepest_drops(&known));
            } else if self.unexplained_drops.len() < MAX_UNEXPLAINED_DROPS {
                known = self.skip_drop(known);
            } else {
                break;
            }
        }
        // It is that all the same when nothing else goes on there. But a part of it
        // ends where the pixels say so.
        if let Some(path) = torn.filter(|path| path.is_whole) {
            return Ok(path);
        }
        let until = known.cuts.last().map_or(0, |mark| mark.offset);
        let pieces: Vec<_> = self.piece_ranges(until).collect();
        if let Some(mark) = self.decoder.find_other_picture(&known, &pieces) {
            self.end_at(&mut known, mark);
        }
        Ok(self.assembly(&known, None))
    }

    /// Fails when the search has been told to stop.
    fn check_cancelled(&self) -> Result<(), Cancelled> {
        if (self.must_stop)() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    /// Whether the evidence fell in the last piece, and nothing made up for it.
    fn has_unexplained_drop(&self) -> bool {
        let last = self.unexplained_drops.last();
        last.is_some_and(|fall| fall.piece == self.joins.len())
    }

    /// The unit that the last piece begins with.
    fn first_mcu(&self) -> usize {
        self.joins.last().map_or(0, |join| join.cut.mcu_index())
    }

    /// How far the last piece goes by what it shows itself. That is where it
    /// begins when it shows nothing.
    fn own_end(&self, known: &DecodedPrefix) -> CutPoint {
        let last = known.cuts[..self.decoder.own_cut_count(known)].last();
        last.copied().unwrap_or_else(|| {
            let photograph = self.decoder.photograph;
            let begins = |join: &Join| CutPoint {
                offset: join.offset,
                ..join.cut
            };
            let join = self.joins.last();
            join.map_or_else(|| photograph.header_cut(), begins)
        })
    }

    /// The best place to go on, when the evidence of the last piece goes up to
    /// unit `kept`. `None` when none is worth more than what follows there.
    fn best_join(
        &mut self,
        known: &DecodedPrefix,
        kept: usize,
        fell: bool,
    ) -> Result<Option<Join>, Cancelled> {
        let mut joins: Vec<Join> = Vec::new();
        let own = self.decoder.photograph.grids.own();
        for mark in known.likely_ends(kept, fell, own) {
            self.find_joins_behind(mark, known, fell, &mut joins)?;
        }
        joins.sort_by(|a, b| b.evidence_gain.total_cmp(&a.evidence_gain));
        let mut best: Option<Join> = None;
        for join in joins {
            let Some(best) = &mut best else {
                if join.evidence_gain < MIN_JOIN_EVIDENCE {
                    break;
                }
                let torn = self.discontinuity_at(&join);
                best = (torn <= MAX_DISCONTINUITY).then_some(Join {
                    discontinuity: torn,
                    ..join
                });
                continue;
            };
            if best.evidence_gain - join.evidence_gain >= MIN_RIVAL_MARGIN {
                break;
            }
            let is_rival = join.offset != best.offset
                && !self.decoder.lead_to_same_data(known, best, &join)
                && self.discontinuity_at(&join) <= MAX_DISCONTINUITY;
            if is_rival {
                best.missing_evidence = best
                    .missing_evidence
                    .max(MIN_RIVAL_MARGIN - (best.evidence_gain - join.evidence_gain));
                best.rival = Some(join.offset);
                break;
            }
        }
        Ok(best)
    }

    /// What the pixels say against `join`, which is nothing when no decoder has
    /// them.
    fn discontinuity_at(&mut self, join: &Join) -> f32 {
        let next = ByteRange::new(ByteOffset::new(join.offset), join.checked_bytes);
        let pieces: Vec<_> = self.piece_ranges(join.cut.offset).chain([next]).collect();
        let raster = self.decoder.decode_raster(&pieces);
        raster.map_or(0.0, |raster| {
            raster.discontinuity(join.cut.mcu_index()..join.checked_until)
        })
    }

    /// The pieces so far, the last of which ends at `end`.
    fn piece_ranges(&self, end: u64) -> impl Iterator<Item = ByteRange> {
        let ends = self.joins.iter().map(|join| join.cut.offset).chain([end]);
        let pieces = self.decoder.piece_starts.iter().zip(ends);
        pieces
            .map(|(&start, end)| ByteRange::new(ByteOffset::new(start), end.saturating_sub(start)))
    }

    /// Adds to `joins` the places that tell enough more behind `mark` than going
    /// on there does.
    fn find_joins_behind(
        &mut self,
        mark: &CutPoint,
        known: &DecodedPrefix,
        fell: bool,
        joins: &mut Vec<Join>,
    ) -> Result<(), Cancelled> {
        /// What the data itself can tell more than the index of it does.
        const FINER: f32 = 16.0;
        /// Share of what the units far behind a join tell that counts for it,
        /// and most of it that does. Those near say where the photograph goes
        /// on, and those far behind say that it does.
        const FAR_SHARE: f32 = 0.25;
        const MOST_FAR: f32 = 30.0;

        let photograph = self.decoder.photograph;
        let is_last = known.cuts.last().map(CutPoint::mcu_index) == Some(mark.mcu_index());
        // No piece ends there. Nothing is known of what follows the last one.
        if !is_last
            && photograph.row_evidence(&known.samples, mark.mcu_index()) >= MIN_SURE_ROW_EVIDENCE
        {
            return Ok(());
        }
        let guide = photograph.predictor(known, mark.mcu_index());
        let before = &known.samples[..mark.mcu_index()];
        let places = self.propose(mark, before, &guide);

        let mut looks = before.to_vec();
        let mut trial = |at, most| self.decoder.score(&guide, mark, at, most, &mut looks);
        let near = if is_last && known.end == PieceEnd::Discontinuity {
            0.0
        } else {
            trial(mark.offset, TRIAL_MCUS).total()
        };
        let going_on = if fell {
            near.max(trial(mark.offset, LONG_TRIAL_MCUS).total())
        } else {
            near
        };
        let mut good: Vec<(Proposal, CandidateScore)> = Vec::new();
        let mut most = 0.0_f32;
        for place in places {
            if good.len() >= MAX_LONG_TRIALS && place.evidence + FINER < most {
                break;
            }
            if (self.must_stop)() {
                return Err(Cancelled);
            }
            let units = if place.ends_image {
                usize::MAX
            } else {
                TRIAL_MCUS
            };
            let mut told = trial(place.offset, units);
            told.picture -= place.distance_penalty;
            if told.total() < near + MIN_PLAUSIBLE_EVIDENCE {
                continue;
            }
            most = most.max(told.total());
            good.push((place, told));
        }
        good.sort_by(|a, b| b.1.total().total_cmp(&a.1.total()));
        for (place, mut told) in good.into_iter().take(MAX_LONG_TRIALS) {
            let decoder = &mut self.decoder;
            let mut far = decoder.score(&guide, mark, place.offset, LONG_TRIAL_MCUS, &mut looks);
            far.picture = (far.picture - place.distance_penalty).max(told.picture);
            told.count = told.count.max(far.count);
            let mut join = Join {
                cut: *mark,
                own_end: *mark,
                offset: place.offset,
                checked_until: mark.mcu_index() + far.mcus,
                checked_bytes: far.bytes,
                evidence_gain: 0.0,
                missing_evidence: 0.0,
                rival: None,
                is_rival_complete: false,
                discontinuity: 0.0,
            };
            let mut sure = required_evidence(known);
            if told.count > 0.0 && far.bytes <= BLOCK_BYTES as u64 {
                let by_pixels = (-self.discontinuity_at(&join)).clamp(0.0, MAX_PIXEL_EVIDENCE);
                far.picture += by_pixels;
                told.picture += by_pixels;
                sure = MIN_SURE_ROW_EVIDENCE;
            }
            if far.picture + told.count - going_on < MIN_JOIN_EVIDENCE {
                continue;
            }
            told.picture += (FAR_SHARE * (far.picture - told.picture)).min(MOST_FAR);
            told.picture -= near;
            join.evidence_gain = told.total();
            join.missing_evidence = (sure - told.picture).max(0.0);
            joins.push(join);
        }
        Ok(())
    }

    /// The best places to go on behind `mark` by what the index says, when
    /// `before` is known of the units in front of it.
    fn propose(
        &self,
        mark: &CutPoint,
        before: &[McuSample],
        guide: &Predictor<'_>,
    ) -> Vec<Proposal> {
        let photograph = self.decoder.photograph;
        // Going on where the data does is no join.
        let own: Spans = self.piece_ranges(mark.offset.saturating_add(1)).collect();
        let piece = self.joins.len();
        let expected = ExpectedMcus::new(&photograph.header, guide, before);
        let grid = photograph.grids.own();
        let mut places = (self.area.runs).propose(&expected, mark.offset, grid, |at| {
            self.area.taken.contains(at) || own.contains(at) || self.rejected.contains(&(piece, at))
        });
        let more = self.area.runs.cluster_count(grid) / CLUSTERS_PER_EXTRA_PLACE;
        places.truncate((MIN_TRIED_PLACES + more).min(MAX_TRIED_PLACES));
        places
    }

    /// What is known when the photograph goes on at `join`.
    fn follow(&mut self, known: &DecodedPrefix, mut join: Join) -> DecodedPrefix {
        let unit = join.cut.mcu_index();
        let own_end = self.own_end(known);
        if own_end.mcu_index() < unit {
            join.own_end = own_end;
        }
        self.unexplained_drops.retain(|fall| fall.mcu_index <= unit);
        let within = known.cuts.iter().take_while(|mark| mark.mcu_index() < unit);
        self.inner_cuts.extend(within);
        self.joins.push(join);
        self.decoder.piece_starts.push(join.offset);
        let mut known = self.reread_last_piece(known);
        self.end_incomplete_at_discontinuity(&mut known);
        known
    }

    /// The same when the photograph goes only up to the piece of that number.
    fn go_back_to(&mut self, piece: usize, known: &DecodedPrefix) -> DecodedPrefix {
        self.joins.truncate(piece);
        self.decoder.piece_starts.truncate(piece + 1);
        let unit = self.first_mcu();
        self.inner_cuts.retain(|mark| mark.mcu_index() < unit);
        self.unexplained_drops.retain(|fall| fall.piece < piece);
        self.rejected.retain(|(before, _)| *before <= piece);
        self.reread_last_piece(known)
    }

    /// The last piece once more, when `known` holds the units before it.
    fn reread_last_piece(&mut self, known: &DecodedPrefix) -> DecodedPrefix {
        let Some(join) = self.joins.last() else {
            return self.decoder.first_piece();
        };
        let looks = known.samples[..join.cut.mcu_index()].to_vec();
        self.decoder.read_piece(&join.cut, join.offset, looks)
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
    fn undo_wrong_join(&mut self, known: &mut DecodedPrefix) -> bool {
        if known.has_dropped
            || self.has_unexplained_drop()
            || !matches!(known.end, PieceEnd::Short | PieceEnd::Broke)
        {
            return false;
        }
        let Some(off) = self.decoder.foreign_piece_evidence(known) else {
            return false;
        };
        if self.end_at_discontinuity(known, true).is_some() {
            return true;
        }
        let joins = self.joins.iter().enumerate();
        let joins = joins.filter(|(_, join)| {
            off >= MIN_PLAUSIBLE_EVIDENCE || join.discontinuity > MAX_SEAMLESS_DISCONTINUITY
        });
        let Some((index, join)) =
            joins.min_by(|a, b| a.1.evidence_gain.total_cmp(&b.1.evidence_gain))
        else {
            return false;
        };
        let at = join.offset;
        *known = self.go_back_to(index, known);
        self.rejected.push((index, at));
        self.end_incomplete_at_discontinuity(known);
        true
    }

    /// Ends the last piece where its pixels say that something else begins and the
    /// row above does not speak against that, unless the photograph has all its
    /// units with it.
    ///
    /// The evidence can go on there. The rows of another photograph foretell each
    /// other as well as those of this one, once there is one of them.
    fn end_incomplete_at_discontinuity(&mut self, known: &mut DecodedPrefix) {
        if !matches!(known.end, PieceEnd::Complete(_)) {
            self.end_at_discontinuity(known, false);
        }
    }

    /// Ends the photograph at the first place within a piece where its pixels say
    /// that something else begins, and returns how much they do. `None` when they
    /// do so nowhere. The row above may outweigh them, unless it is known that the
    /// photograph `is_off` somewhere.
    fn end_at_discontinuity(&mut self, known: &mut DecodedPrefix, is_off: bool) -> Option<f32> {
        let (end, units) = decodable_end(known.end, &known.cuts, known.samples.len())?;
        let pieces: Vec<_> = self.piece_ranges(end).collect();
        let marks = [&*self.inner_cuts, &known.cuts].concat();
        let looks = &known.samples[..units];
        let (index, speaks) = self
            .decoder
            .locate_discontinuity(&marks, looks, &pieces, is_off)?;
        let torn = marks[index];
        let before = |join: &Join| join.cut.mcu_index() <= torn.mcu_index();
        let piece = self.joins.partition_point(before);
        if piece < self.joins.len() {
            *known = self.go_back_to(piece, known);
        }
        self.end_at(known, torn);
        Some(speaks)
    }

    /// Ends the last piece at `mark`. What the evidence did behind that no longer counts.
    fn end_at(&mut self, known: &mut DecodedPrefix, mark: CutPoint) {
        known.truncate_at(mark);
        self.unexplained_drops
            .retain(|fall| fall.mcu_index <= mark.mcu_index());
    }

    /// The units where the evidence of the last piece fell most and rose again,
    /// the deepest fall last.
    fn deepest_drops(&self, known: &DecodedPrefix) -> Vec<usize> {
        /// Falls that are asked about, and how deep one is at the least.
        const DEEPEST: usize = 4;
        const SHALLOWEST: f32 = 5.0;
        /// Rows after which what follows a fall is looked at by itself.
        const ROWS: usize = 2;

        let (from, across) = (self.first_mcu(), self.decoder.photograph.mcus_per_row());
        let (mut top, mut at, mut depth) = (0.0_f32, from, 0.0_f32);
        let mut falls: Vec<(f32, usize)> = Vec::new();
        let guide = self.decoder.photograph.predictor(known, from);
        for (sum, unit) in guide.walk_evidence(&known.samples, from, RowsAbove::All) {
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
    fn skip_drop(&mut self, mut known: DecodedPrefix) -> DecodedPrefix {
        let photograph = self.decoder.photograph;
        let (fell_at, units) = (known.evidence_end, known.samples.len());
        let looks = &known.samples[..units.min(fell_at + LONG_TRIAL_MCUS)];
        let guide = photograph.predictor(&known, fell_at);
        let tells = guide.evidence_curve(looks, fell_at, RowsAbove::BeforeData);
        let fallen = guide.evidence_curve(looks, fell_at, RowsAbove::All);
        let fallen = fallen.into_iter().fold(0.0, f32::min);
        let is_made_up_for = highest(&tells) + fallen >= MIN_EVIDENCE_AFTER_DROP
            && highest_rise(&tells) >= MIN_RISE_AFTER_DROP;
        let next = fell_at + photograph.mcus_per_row().next_multiple_of(WINDOW_MCUS);
        if next >= units || !is_made_up_for {
            self.unexplained_drops.push(Position {
                piece: self.joins.len(),
                mcu_index: fell_at,
                offset: self.own_end(&known).offset,
            });
        }
        if next < units {
            return self.decoder.measure_evidence(known, next);
        }
        (known.evidence_end, known.has_dropped) = (units, false);
        known
    }

    /// Finds out which joins of a photograph that has all its units have a rival
    /// that leads on to as many: to the end of the image from the last one, and
    /// from any other to where the next piece begins.
    fn check_rivals(&mut self) {
        let total = self.decoder.photograph.mcu_count();
        for index in 0..self.joins.len() {
            let Join {
                cut: mark,
                offset: at,
                rival,
                ..
            } = self.joins[index];
            let Some(rival) = rival else { continue };
            let next = self.joins.get(index + 1).map(|join| join.cut);
            let units = next.map_or(total, |next| next.mcu_index()) - mark.mcu_index();
            // One more goes across the end of the piece.
            let units = units + usize::from(next.is_some());
            let track = self.decoder.decode(&mark, rival, units, &mut Vec::new());
            let cost = &mut self.decoder.cost;
            cost.add_path_decode(track.bytes);
            self.joins[index].is_rival_complete = match next {
                None => matches!(track.end, PieceEnd::Complete(_)),
                Some(next) => track.cuts.iter().any(|mark| {
                    mark.mcu_index() == next.mcu_index()
                        && mark.offset.checked_sub(rival) == next.offset.checked_sub(at)
                }),
            };
        }
    }

    /// The photograph as far as every join is sure, and as far as every fall of
    /// the evidence is made up for. It is whole when it ends at `end` then.
    fn assembly(&self, known: &DecodedPrefix, end: Option<u64>) -> Assembly {
        let photograph = self.decoder.photograph;
        let last = self.joins.len();
        let ends = |piece: usize, mark: CutPoint| Position {
            piece,
            mcu_index: mark.mcu_index(),
            offset: mark.offset,
        };
        let of_join = |(piece, join): (usize, &Join)| ends(piece, join.own_end);
        let joins = self.joins.iter().enumerate();
        let furthest = end.map_or_else(
            || ends(last, self.own_end(known)),
            |at| Position {
                piece: last,
                mcu_index: photograph.mcu_count(),
                offset: at,
            },
        );

        // The right number of units speaks for all pieces together, so it makes up
        // for what the picture lacks at one place or another. But not where another
        // place has the right number as well.
        let twin = joins
            .clone()
            .find(|(_, join)| join.is_rival_complete)
            .map(of_join);
        let weak = joins.map(|(piece, join)| (of_join((piece, join)), join.missing_evidence));
        let falls = self.unexplained_drops.iter();
        let falls = falls.map(|fall| {
            (
                *fall,
                self.missing_evidence_behind(known, fall, end.is_some()),
            )
        });
        let weak: Vec<(Position, f32)> = weak
            .chain(falls)
            .filter(|(_, lacks)| *lacks > 0.0)
            .collect();
        let lacking: f32 = weak.iter().map(|(_, lacks)| lacks).sum();
        let is_counted = end.is_some() && lacking <= count_evidence(photograph.mcu_count());
        // Without that number the picture may tell as much of another shot of the
        // scene, unless the pixels go on there.
        let joins = self.joins.iter().enumerate();
        let bare = joins
            .filter(|(_, join)| end.is_none() && join.discontinuity > MAX_SEAMLESS_DISCONTINUITY);
        let doubtful = weak
            .into_iter()
            .map(|(spot, _)| spot)
            .filter(|_| !is_counted)
            .chain(twin)
            .chain(bare.map(of_join));
        let doubtful = doubtful.min_by_key(|spot| spot.mcu_index);
        let reached = doubtful
            .filter(|spot| spot.mcu_index <= furthest.mcu_index)
            .unwrap_or(furthest);
        let next = self
            .joins
            .get(reached.piece)
            .filter(|join| join.own_end.mcu_index() == reached.mcu_index);
        let undecided = next.and_then(|join| join.rival.map(|rival| [join.offset, rival]));

        let certain = &self.joins[..reached.piece];
        let ends = certain
            .iter()
            .map(|join| join.cut.offset)
            .chain([reached.offset]);
        let pieces = self.decoder.piece_starts.iter().zip(ends);
        let extents = pieces
            .filter(|(start, end)| *start < end)
            .map(|(&start, end)| ByteRange::new(ByteOffset::new(start), end - start));
        let worths = certain.iter().map(|join| join.evidence_gain);
        Assembly {
            extents: extents.collect(),
            mcus: u32::try_from(reached.mcu_index).unwrap_or(u32::MAX),
            is_whole: end.is_some() && doubtful.is_none(),
            certainty: worths.fold(f32::MAX, f32::min),
            possible_continuations: undecided.map(|places| places.map(ByteOffset::new)),
        }
    }

    /// How much more the units behind `fall` would have to tell the photograph
    /// to be as sure as a join has to be.
    ///
    /// Nothing in the last piece of one that `is_whole`: with all its units and
    /// its end, that is the photograph's up to there.
    fn missing_evidence_behind(
        &self,
        known: &DecodedPrefix,
        fall: &Position,
        is_whole: bool,
    ) -> f32 {
        let next = self.joins.get(fall.piece).map(|join| join.cut.mcu_index());
        if is_whole && next.is_none() {
            return 0.0;
        }
        let until = next
            .unwrap_or(known.evidence_end)
            .clamp(fall.mcu_index, known.samples.len());
        // The tones of the thumbnail are those it had up to the fall. Fitted to
        // what follows they would come near to other data as well.
        let guide = self.decoder.photograph.predictor(known, fall.mcu_index);
        let curve = guide.evidence_curve(
            &known.samples[..until],
            fall.mcu_index,
            RowsAbove::BeforeData,
        );
        let lacks = (required_evidence(known) - highest(&curve)).max(0.0);
        if is_whole {
            lacks.min(MAX_COMPLETE_DROP_PENALTY)
        } else {
            lacks
        }
    }
}

/// How far the pixels of a photograph are asked whose last piece has these `marks`
/// and ended at `end`, with so many `units` in all: up to which byte, and up to
/// which unit. `None` when that has no cluster.
fn decodable_end(end: PieceEnd, marks: &[CutPoint], units: usize) -> Option<(u64, usize)> {
    let last = marks.last()?;
    Some(match end {
        PieceEnd::Complete(end) => (end, units),
        _ => (last.offset, last.mcu_index()),
    })
}

/// Whether nothing at all changes in `looks` around unit `first`, which goes across the
/// end of a cluster.
///
/// Where a piece ends the data of something else goes on in the middle of a unit, and
/// the decoder makes something of both. So that is no such place, though a picture that
/// rests on one level tells nothing of whose it is.
fn is_flat_across(looks: &[McuSample], first: usize) -> bool {
    /// Units behind it that have to be like it.
    const UNITS: usize = 16;

    let around = first
        .checked_sub(1)
        .and_then(|last| looks.get(last..=last + UNITS));
    around.is_some_and(|units| units.iter().all(|unit| *unit == units[0]))
}

/// What a join has to tell to stand, in a photograph of which `known` is known.
fn required_evidence(known: &DecodedPrefix) -> f32 {
    if known.overlay.is_some() {
        MIN_SURE_EVIDENCE
    } else {
        MIN_SURE_ROW_EVIDENCE
    }
}

/// What it tells that an image ends with the last of `total` units.
fn count_evidence(total: usize) -> f32 {
    to_f32(total).ln()
}

/// The most that the evidence gets to, or nothing when it only falls.
fn highest(curve: &[f32]) -> f32 {
    curve.iter().copied().fold(0.0, f32::max)
}

/// By how much the evidence rises behind the lowest that it gets to.
fn highest_rise(curve: &[f32]) -> f32 {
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
fn highest_before_drop(curve: &[f32], first: usize) -> (f32, usize) {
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
        Assembly, ByteOffset, ByteRange, ClusterGrid, MAX_EVIDENCE_DROP, Photograph, PieceDecoder,
        Scratch, Spans, WINDOW_MCUS, highest_before_drop,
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
        let mut decoder = PieceDecoder::new(src, &photograph, &taken, len, scratch);
        let mut is_whole = |pieces: &[(u64, u64)]| {
            let pieces = pieces.iter();
            let path = Assembly {
                extents: pieces
                    .map(|&(from, to)| ByteRange::new(ByteOffset::new(from), to - from))
                    .collect(),
                mcus: photograph.header.mcu_count(),
                is_whole: true,
                certainty: 40.0,
                possible_continuations: None,
            };
            decoder.confirm(path).is_whole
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
        assert!(highest_before_drop(&falls, first).0 <= 0.0);
        let goes_on = [9.0, 25.0, 12.0, 20.0, 31.0, 18.0];
        let (most, units) = highest_before_drop(&goes_on, first);
        assert!((most - 31.0).abs() < 1e-6 && units == 5 * WINDOW_MCUS);
        // Behind that it counts up to where the piece would have ended.
        let ends = [5.0, 9.0, 16.0, 22.0, 22.0 - MAX_EVIDENCE_DROP - 1.0, 80.0];
        assert!((highest_before_drop(&ends, first).0 - 22.0).abs() < 1e-6);
        // A cluster that is not there to its end says what there is of it.
        assert!((highest_before_drop(&[3.0, 8.0], first).0 - 8.0).abs() < 1e-6);
        assert!(highest_before_drop(&[], first).0 <= 0.0);
    }
}
