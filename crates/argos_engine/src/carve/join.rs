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
use std::ops::{ControlFlow, Range};
use std::{iter, mem};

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
    data_start: DecoderPosition,
    thumbnail: Option<Thumbnail>,
    grids: ClusterGrids,
}

impl Photograph {
    /// Reads the JPEG at `start` up to its data, with its thumbnail. Its pieces begin and end on
    /// `grids`.
    ///
    /// `None` when no decoder here knows its coding, or when it is larger than any that a camera
    /// takes.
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
        let Some((header, data_start)) = JpegHeader::read(src, start, limit, scratch)? else {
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
                    .map_err(|cause| MediumError::new(range.start, cause))?;
                Thumbnail::decode(&bytes)
            }
            None => None,
        };
        Ok(Some(Self {
            header,
            start: start.get(),
            data_start,
            thumbnail,
            grids: grids.into(),
        }))
    }

    #[must_use]
    pub fn header(&self) -> &JpegHeader {
        &self.header
    }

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

    pub(super) fn data_start_in_file(&self) -> DecoderPosition {
        let header_len = self.data_start.byte_offset().saturating_sub(self.start);
        self.data_start.rebased(header_len)
    }

    /// Its pieces when it goes on at `joins`, and the last one ends at `end`.
    fn piece_ranges(&self, joins: &[Join], end: u64) -> impl Iterator<Item = ByteRange> {
        let starts = iter::once(self.start).chain(joins.iter().map(|join| join.offset));
        let ends = joins.iter().map(|join| join.cut.offset).chain([end]);
        (starts.zip(ends)).map(|(start, end)| ByteRange::from(start..end))
    }

    /// What the row above tells for data that shows `samples` to go on behind MCU `first` by
    /// itself, whatever photograph it is of.
    ///
    /// It is the most that it gets to, for a piece ends where a cluster does. What speaks against
    /// the photograph behind MCUs of its own is something in the picture. It tells
    /// [`MIN_SURE_ROW_EVIDENCE`] of 998 in 1,000 clusters within a photograph, and of 5 in a million
    /// that begin with anything else.
    pub(super) fn row_evidence(&self, samples: &[McuSample], first: usize) -> f32 {
        let predictor = Predictor::new(&self.header, None, samples, first);
        let end = samples.len().min(first + self.mcus_per_row());
        highest(&predictor.evidence_curve(&samples[..end], first, RowsAbove::BeforeData))
    }

    /// Whether another picture begins at MCU `first` of `samples` by what `overlay` and the row
    /// above foretell, where the pixels say nothing.
    ///
    /// A sky that is all grain foretells no line of itself, so the pixels are silent there. The rows
    /// of the other picture foretell each other, and soon make up for less than
    /// [`MAX_EVIDENCE_DROP`]. So it is one where the evidence drops by `MIN_DROP`, and what does not
    /// come from these rows never makes up for that.
    ///
    /// It is so at none of 82,000 ends of clusters where a photograph goes on, at four of 8,800 in
    /// pictures with bars, and at 998 of 1,000 where another one begins.
    fn other_picture_begins_at(
        &self,
        overlay: &ThumbnailOverlay,
        samples: &[McuSample],
        first: usize,
    ) -> bool {
        const MIN_DROP: f32 = 8.0;
        const DROP_ROWS: usize = 2;
        const MIN_RECOVERY: f32 = 10.0;
        const RECOVERY_ROWS: usize = 8;

        if first < self.mcus_per_row() {
            return false;
        }
        let predictor = Predictor::new(&self.header, Some(overlay), samples, first);
        let curve = |row_count: usize, rows: RowsAbove| {
            let end = samples.len().min(first + row_count * self.mcus_per_row());
            predictor.evidence_curve(&samples[..end], first, rows)
        };
        let mut highest_so_far = 0.0_f32;
        let has_dropped = curve(DROP_ROWS, RowsAbove::All).into_iter().any(|sum| {
            highest_so_far = highest_so_far.max(sum);
            highest_so_far - sum >= MIN_DROP
        });
        has_dropped && highest(&curve(RECOVERY_ROWS, RowsAbove::BeforeData)) < MIN_RECOVERY
    }
}

/// The first piece of a photograph, as far as its evidence goes.
#[derive(Clone, Copy, Debug)]
pub struct FirstPiece {
    /// The bytes of the piece, from the first of the header on.
    pub range: ByteRange,
    /// How many of them the header has. They are the photograph's whatever else they are, as its
    /// thumbnail is.
    pub header_len: u64,
    /// MCUs of the image in the others.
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
    /// Its pieces in the order of the file, up to the end of the image when it is whole.
    pub extents: Vec<ByteRange>,
    /// MCUs of the image in them, to within a cluster.
    pub mcus: u32,
    /// Whether that is all of it.
    pub is_whole: bool,
    /// What its weakest join tells. Less than nothing when it is whole as it lies and its pixels
    /// say that something else begins in it.
    pub certainty: f32,
    /// Two places where it may go on, when it ends because they tell as much. Once one of them is
    /// another's it is no longer in doubt.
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
    let mut prefix = decoder.read_last_piece(Vec::new());
    if let Some((cut, _)) = decoder.locate_discontinuity(&prefix, &[], RowEvidence::Counts) {
        prefix.truncate_at(cut);
    }
    if let Some(cut) = decoder.find_other_picture(&prefix) {
        prefix.truncate_at(cut);
    }
    let end = decoder.own_end(&prefix);
    let piece = FirstPiece {
        range: ByteRange::from(photograph.start..end.offset),
        header_len: photograph.data_start_in_file().byte_offset(),
        mcus: end.boundary.mcu_index(),
        matches_thumbnail: prefix.overlay.is_some(),
    };
    (piece, decoder.cost)
}

/// Where a `photograph` that is whole as it lies, up to `end`, breaks all the same.
///
/// The halves of two photographs can lie one behind the other, and have the right number of MCUs
/// together. Who opens the file sees two pictures. It breaks where its pixels say most that another
/// shot begins, or where its levels leave what a picture has. `None` when neither says so.
pub fn find_break<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    end: u64,
    scratch: &mut Scratch,
) -> Option<BrokenImage> {
    let nothing_taken = Spans::default();
    let mut decoder = PieceDecoder::new(src, photograph, &nothing_taken, end, scratch);
    let prefix = decoder.decode_last_piece(Vec::new());
    let cut = match decoder.locate_discontinuity(&prefix, &[], RowEvidence::Ignored) {
        Some((cut, _)) => cut,
        None if matches!(prefix.end, PieceEnd::Complete(_)) => return None,
        None => *prefix.cuts.last()?,
    };
    let header = &photograph.header;
    Some(BrokenImage {
        start: ByteOffset::new(photograph.start),
        break_at: ByteOffset::new(cut.offset),
        decoded_end: ByteOffset::new(cut.boundary.byte_offset()),
        format: Format::Jpeg,
        declared_size: Some(header.dimensions()),
        decoded_mcus: cut.boundary.mcu_index(),
        required_mcus: header.mcu_count(),
    })
}

/// Puts `photograph` together from what lies in `area`.
///
/// `None` when `must_stop` said so before that was done.
pub fn assemble<R: Read + Seek>(
    src: &mut R,
    photograph: &Photograph,
    area: SearchArea<'_>,
    scratch: &mut Scratch,
    must_stop: &dyn Fn() -> bool,
) -> (Option<Assembly>, Cost) {
    let mut decoder = PieceDecoder::new(src, photograph, area.taken, area.medium_len, scratch);
    let mut search = JoinSearch {
        prefix: decoder.read_last_piece(Vec::new()),
        decoder,
        area,
        must_stop,
        inner_cuts: Vec::new(),
        unexplained_drops: Vec::new(),
        rejected: Vec::new(),
        earlier_ends: None,
        discontinuous: None,
    };
    let assembly = (search.run().ok()).map(|assembly| search.decoder.confirm(assembly));
    (assembly, search.decoder.cost)
}

/// Whether another picture begins where the pixels say so much against going on, and the row above
/// tells so much for it ([`Photograph::row_evidence`]).
///
/// A program that made a photograph smaller and wrote it anew leaves its own lines in it, and a wall
/// or a page has some too. In 1,774 whole pictures the pixels say more than [`MAX_DISCONTINUITY`] at
/// 201 of 347,000 ends of clusters. Weighed like this they do at three, all of them in a page of
/// text. Where the data of another photograph begins the row above tells nothing. Between shots that
/// lie up to 2% of the picture apart the pixels say it at 682 of 792 joins, and the row above
/// outweighs 19 of these.
pub(super) fn is_discontinuous(discontinuity: f32, row_evidence: impl FnOnce() -> f32) -> bool {
    /// How many times what the row above tells the pixels have to say.
    const OUTWEIGHED: f32 = 6.0;

    discontinuity > MAX_DISCONTINUITY
        && row_evidence() < MIN_PLAUSIBLE_EVIDENCE.max(discontinuity / OUTWEIGHED)
}

/// The search for the pieces of one photograph, as it stands.
struct JoinSearch<'a, R> {
    decoder: PieceDecoder<'a, R>,
    area: SearchArea<'a>,
    must_stop: &'a dyn Fn() -> bool,
    prefix: DecodedPrefix<'a>,
    /// The ends of clusters within the pieces before the last one.
    inner_cuts: Vec<CutPoint>,
    /// Where the evidence dropped and nothing behind made up for it.
    unexplained_drops: Vec<Position>,
    /// Places that led to something else, each behind the piece of that number.
    rejected: Vec<(usize, u64)>,
    /// The MCUs where the last piece may have ended before, once nothing goes on behind it.
    earlier_ends: Option<Vec<usize>>,
    /// The photograph as it had all its MCUs, when its pixels said that something else begins in it.
    discontinuous: Option<Assembly>,
}

impl<R: Read + Seek> JoinSearch<'_, R> {
    fn run(&mut self) -> Result<Assembly, Cancelled> {
        self.end_incomplete_at_discontinuity();
        for _ in 0..MAX_SEARCH_STEPS {
            if (self.must_stop)() {
                return Err(Cancelled);
            }
            if let Some(assembly) = self.complete_assembly() {
                return Ok(assembly);
            }
            if !self.advance()? {
                break;
            }
        }
        // It is that all the same when nothing else goes on there. But a part of it ends where the
        // pixels say so.
        if let Some(assembly) = self.discontinuous.take_if(|assembly| assembly.is_whole) {
            return Ok(assembly);
        }
        if let Some(cut) = self.decoder.find_other_picture(&self.prefix) {
            self.end_at(cut);
        }
        Ok(self.assembly(None))
    }

    /// The photograph when it has all its MCUs, unless its pixels say for the first time that
    /// something else begins in it. Then it ends there.
    fn complete_assembly(&mut self) -> Option<Assembly> {
        let PieceEnd::Complete(end) = self.prefix.end else {
            return None;
        };
        self.check_rivals();
        let assembly = self.assembly(Some(end));
        if self.discontinuous.is_some() {
            return Some(assembly);
        }
        let Some(discontinuity) = self.end_at_discontinuity(RowEvidence::Ignored) else {
            return Some(assembly);
        };
        self.discontinuous = Some(Assembly {
            certainty: assembly.certainty.min(-discontinuity),
            ..assembly
        });
        None
    }

    /// Takes the best join behind the last piece. Without one it looks at where that may have ended
    /// before, or behind a drop of the evidence, or goes back. `false` when nothing of that is left.
    fn advance(&mut self) -> Result<bool, Cancelled> {
        let evidence_end = match &mut self.earlier_ends {
            None => Some(self.prefix.evidence_end),
            Some(ends) => ends.pop().map(|mcu_index| EvidenceEnd {
                mcu_index,
                is_drop: true,
            }),
        };
        let Some(evidence_end) = evidence_end else {
            return Ok(self.undo_wrong_join());
        };
        if self.decoder.joins.len() + 1 >= MAX_FRAGMENTS {
            return Ok(false);
        }
        if let Some(join) = self.best_join(evidence_end)? {
            self.follow(join);
        } else if !self.prefix.evidence_end.is_drop {
            let (prefix, first) = (&self.prefix, self.first_mcu());
            (self.earlier_ends).get_or_insert_with(|| prefix.deepest_drops(first));
        } else if self.unexplained_drops.len() < MAX_UNEXPLAINED_DROPS {
            self.skip_drop();
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// The best place to go on, when the evidence of the last piece goes up to `evidence_end`.
    /// `None` when none is worth more than what follows there.
    fn best_join(&mut self, evidence_end: EvidenceEnd) -> Result<Option<Join>, Cancelled> {
        let mut joins = Vec::new();
        for cut in self.prefix.likely_ends(evidence_end) {
            joins.extend(self.find_joins_behind(cut, evidence_end.is_drop)?);
        }
        joins.sort_by(|a, b| b.evidence_gain.total_cmp(&a.evidence_gain));

        let mut joins = joins.into_iter();
        let mut worth_taking =
            (joins.by_ref()).take_while(|join| join.evidence_gain >= MIN_JOIN_EVIDENCE);
        let best = worth_taking.find_map(|join| {
            let discontinuity = self.decoder.discontinuity_at(&join);
            (discontinuity <= MAX_DISCONTINUITY).then_some(Join {
                discontinuity,
                ..join
            })
        });
        let Some(mut best) = best else {
            return Ok(None);
        };
        let rival = joins
            .take_while(|join| best.evidence_gain - join.evidence_gain < MIN_RIVAL_MARGIN)
            .find(|join| {
                join.offset != best.offset
                    && !(self.decoder).lead_to_same_data(&self.prefix, &best, join)
                    && self.decoder.discontinuity_at(join) <= MAX_DISCONTINUITY
            });
        if let Some(rival) = rival {
            let missing_margin = MIN_RIVAL_MARGIN - (best.evidence_gain - rival.evidence_gain);
            best.missing_evidence = best.missing_evidence.max(missing_margin);
            best.rival = Some(rival.offset);
        }
        Ok(Some(best))
    }

    /// The places that tell enough more behind `cut` than going on there does.
    fn find_joins_behind(&mut self, cut: CutPoint, is_drop: bool) -> Result<Vec<Join>, Cancelled> {
        let (prefix, first) = (&self.prefix, cut.mcu_index());
        // No piece ends there. Nothing is known of what follows the last one.
        if !prefix.is_last_cut(cut)
            && prefix.photograph.row_evidence(&prefix.samples, first) >= MIN_SURE_ROW_EVIDENCE
        {
            return Ok(Vec::new());
        }
        let predictor = prefix.predictor(first);
        let proposals = self.propose(cut, &predictor);
        let mut trials = CutTrials {
            decoder: &mut self.decoder,
            prefix,
            cut,
            predictor,
            samples: prefix.samples[..first].to_vec(),
        };
        let contiguous = trials.contiguous_evidence(is_drop);
        let plausible = trials.short_trials(proposals, contiguous.short, self.must_stop)?;
        let joins = (plausible.iter())
            .filter_map(|(proposal, score)| trials.long_trial(proposal, *score, contiguous));
        Ok(joins.collect())
    }

    /// The best places to go on behind `cut` by what the index says.
    fn propose(&self, cut: CutPoint, predictor: &Predictor<'_>) -> Vec<Proposal> {
        let (photograph, joins) = (self.decoder.photograph, &self.decoder.joins);
        // Going on where the data does is no join.
        let own: Spans = (photograph.piece_ranges(joins, cut.offset.saturating_add(1))).collect();
        let is_excluded = |offset| {
            self.area.taken.contains(offset)
                || own.contains(offset)
                || self.rejected.contains(&(joins.len(), offset))
        };
        let (runs, grid) = (self.area.runs, photograph.grids.own());
        let samples = &self.prefix.samples[..cut.mcu_index()];
        let expected = ExpectedMcus::new(&photograph.header, predictor, samples);
        let mut proposals = runs.propose(&expected, cut.offset, grid, is_excluded);
        let extra = runs.cluster_count(grid) / CLUSTERS_PER_EXTRA_PLACE;
        proposals.truncate((MIN_TRIED_PLACES + extra).min(MAX_TRIED_PLACES));
        proposals
    }

    /// The photograph goes on at `join`.
    fn follow(&mut self, mut join: Join) {
        let first = join.cut.mcu_index();
        let own_end = self.decoder.own_end(&self.prefix);
        if own_end.mcu_index() < first {
            join.own_end = own_end;
        }
        (self.unexplained_drops).retain(|drop| drop.mcu_index <= first);
        let cuts = self.prefix.cuts.iter();
        self.inner_cuts
            .extend(cuts.take_while(|cut| cut.mcu_index() < first));
        self.decoder.joins.push(join);
        self.read_last_piece();
        self.end_incomplete_at_discontinuity();
    }

    /// Takes the evidence up again a row behind where it dropped. Unless what follows makes up for
    /// that, the drop is noted. Less than a row never does: the decoder fails there because the
    /// piece has ended.
    fn skip_drop(&mut self) {
        let dropped_at = self.prefix.evidence_end.mcu_index;
        let row = (self.decoder.photograph.mcus_per_row()).next_multiple_of(WINDOW_MCUS);
        let (next, mcus) = (dropped_at + row, self.prefix.samples.len());
        if next >= mcus || !self.prefix.makes_up_for_drop(dropped_at) {
            self.unexplained_drops.push(Position {
                piece: self.decoder.joins.len(),
                mcu_index: dropped_at,
                offset: self.decoder.own_end(&self.prefix).offset,
            });
        }
        self.prefix.evidence_end = self.prefix.find_evidence_end(next.min(mcus));
    }

    /// Goes back to where the photograph went wrong, when nothing goes on behind its last piece.
    /// `false` when it did not.
    ///
    /// Without a drop that piece shows the photograph up to its end. When it ends an image too soon,
    /// has all MCUs and no end behind them, or goes on as no picture can, it is another part of the
    /// photograph or another shot of the same scene. That began where the pixels say so, or else at
    /// the join for which least speaks. One across which they go on is wrong only when that end is
    /// surely the piece's own.
    fn undo_wrong_join(&mut self) -> bool {
        let piece = self.decoder.joins.len();
        if self.prefix.evidence_end.is_drop
            || (self.unexplained_drops.last()).is_some_and(|drop| drop.piece == piece)
            || !matches!(self.prefix.end, PieceEnd::Short | PieceEnd::Broke)
        {
            return false;
        }
        let Some(foreign_evidence) = self.decoder.foreign_piece_evidence(&self.prefix) else {
            return false;
        };
        if self.end_at_discontinuity(RowEvidence::Ignored).is_some() {
            return true;
        }
        let weakest = (self.decoder.joins.iter().enumerate())
            .filter(|(_, join)| {
                foreign_evidence >= MIN_PLAUSIBLE_EVIDENCE
                    || join.discontinuity > MAX_SEAMLESS_DISCONTINUITY
            })
            .min_by(|a, b| a.1.evidence_gain.total_cmp(&b.1.evidence_gain));
        let Some((index, &Join { offset, .. })) = weakest else {
            return false;
        };
        self.go_back_to(index);
        self.rejected.push((index, offset));
        self.end_incomplete_at_discontinuity();
        true
    }

    /// The photograph goes only up to the piece of that number.
    fn go_back_to(&mut self, piece: usize) {
        self.decoder.joins.truncate(piece);
        let first = self.first_mcu();
        self.inner_cuts.retain(|cut| cut.mcu_index() < first);
        self.unexplained_drops.retain(|drop| drop.piece < piece);
        self.rejected.retain(|(before, _)| *before <= piece);
        self.read_last_piece();
    }

    fn read_last_piece(&mut self) {
        let mut samples = mem::take(&mut self.prefix.samples);
        samples.truncate(self.first_mcu());
        self.prefix = self.decoder.read_last_piece(samples);
        self.earlier_ends = None;
    }

    /// Ends the last piece where its pixels say that something else begins and the row above does
    /// not speak against that, unless the photograph has all its MCUs with it.
    ///
    /// The evidence can go on there. The rows of another photograph foretell each other as well as
    /// those of this one, once there is one of them.
    fn end_incomplete_at_discontinuity(&mut self) {
        if !matches!(self.prefix.end, PieceEnd::Complete(_)) {
            self.end_at_discontinuity(RowEvidence::Counts);
        }
    }

    /// Ends the photograph at the first place within a piece where its pixels say that something
    /// else begins, and returns how much they do. `None` when they do so nowhere.
    fn end_at_discontinuity(&mut self, rows: RowEvidence) -> Option<f32> {
        let found = (self.decoder).locate_discontinuity(&self.prefix, &self.inner_cuts, rows);
        let (cut, discontinuity) = found?;
        let joins = &self.decoder.joins;
        let piece = joins.partition_point(|join| join.cut.mcu_index() <= cut.mcu_index());
        if piece < joins.len() {
            self.go_back_to(piece);
        }
        self.end_at(cut);
        Some(discontinuity)
    }

    /// Ends the last piece at `cut`. What the evidence did behind that no longer counts.
    fn end_at(&mut self, cut: CutPoint) {
        self.prefix.truncate_at(cut);
        (self.unexplained_drops).retain(|drop| drop.mcu_index <= cut.mcu_index());
        self.earlier_ends = None;
    }

    /// The MCU that the last piece begins with.
    fn first_mcu(&self) -> usize {
        self.decoder.last_piece_start().cut.mcu_index()
    }

    /// Finds out which joins of a photograph that has all its MCUs have a rival that leads on to as
    /// many: to the end of the image from the last one, and from any other to where the next piece
    /// begins.
    fn check_rivals(&mut self) {
        for index in 0..self.decoder.joins.len() {
            let join = self.decoder.joins[index];
            let Some(offset) = join.rival else { continue };
            let next = self.decoder.joins.get(index + 1).map(|next| next.cut);
            // One more goes across the end of the piece.
            let end = next.map_or(self.decoder.photograph.mcu_count(), |next| {
                next.mcu_index() + 1
            });
            let start = Continuation {
                cut: join.cut,
                offset,
            };
            let max_mcus = end - join.cut.mcu_index();
            let piece = self.decoder.decode(start, max_mcus, &mut Vec::new());
            self.decoder.cost.add_path_decode(piece.bytes_read);
            self.decoder.joins[index].is_rival_complete = match next {
                None => matches!(piece.end, PieceEnd::Complete(_)),
                Some(next) => piece.cuts.iter().any(|cut| {
                    cut.mcu_index() == next.mcu_index()
                        && cut.offset.checked_sub(offset) == next.offset.checked_sub(join.offset)
                }),
            };
        }
    }

    /// The photograph as far as every join is sure, and as far as every drop of the evidence is
    /// made up for. It is whole when it ends at `end` then.
    fn assembly(&self, end: Option<u64>) -> Assembly {
        let (photograph, joins) = (self.decoder.photograph, &self.decoder.joins);
        let furthest = end.map_or_else(
            || Position::at(joins.len(), self.decoder.own_end(&self.prefix)),
            |offset| Position {
                piece: joins.len(),
                mcu_index: photograph.mcu_count(),
                offset,
            },
        );
        let doubtful = self.first_doubtful_position(end.is_some());
        let reached = doubtful
            .filter(|position| position.mcu_index <= furthest.mcu_index)
            .unwrap_or(furthest);
        let sure_joins = &joins[..reached.piece];
        let next =
            (joins.get(reached.piece)).filter(|join| join.own_end.mcu_index() == reached.mcu_index);
        Assembly {
            extents: (photograph.piece_ranges(sure_joins, reached.offset))
                .filter(|piece| piece.len > 0)
                .collect(),
            mcus: u32::try_from(reached.mcu_index).unwrap_or(u32::MAX),
            is_whole: end.is_some() && doubtful.is_none(),
            certainty: (sure_joins.iter())
                .map(|join| join.evidence_gain)
                .fold(f32::MAX, f32::min),
            possible_continuations: next
                .and_then(|join| Some([join.offset, join.rival?].map(ByteOffset::new))),
        }
    }

    /// The first place behind which the photograph may be put together wrong.
    ///
    /// The right number of MCUs speaks for all pieces together, so it makes up for what the picture
    /// lacks at one place or another. But not where another place has the right number as well.
    /// Without that number the picture may tell as much of another shot of the scene, unless the
    /// pixels go on there.
    fn first_doubtful_position(&self, is_complete: bool) -> Option<Position> {
        let joins = self.decoder.joins.iter().enumerate();
        let joins = joins.map(|(piece, join)| (Position::at(piece, join.own_end), join));
        let weak_joins = (joins.clone()).map(|(position, join)| (position, join.missing_evidence));
        let drops = (self.unexplained_drops.iter())
            .map(|drop| (*drop, self.missing_evidence_behind(drop, is_complete)));
        let weak: Vec<(Position, f32)> = weak_joins
            .chain(drops)
            .filter(|(_, missing)| *missing > 0.0)
            .collect();
        let missing: f32 = weak.iter().map(|(_, missing)| missing).sum();
        let count_makes_up =
            is_complete && missing <= count_evidence(self.decoder.photograph.mcu_count());

        let weak = weak.into_iter().filter(|_| !count_makes_up);
        let ambiguous = (joins.clone()).find(|(_, join)| join.is_rival_complete);
        let bare = joins
            .filter(|(_, join)| !is_complete && join.discontinuity > MAX_SEAMLESS_DISCONTINUITY);
        (weak.map(|(position, _)| position))
            .chain(
                ambiguous
                    .into_iter()
                    .chain(bare)
                    .map(|(position, _)| position),
            )
            .min_by_key(|position| position.mcu_index)
    }

    /// How much more the MCUs behind `drop` would have to tell the photograph to be as sure as a
    /// join has to be.
    ///
    /// Nothing in the last piece of one that `is_complete`: with all its MCUs and its end, that is
    /// the photograph's up to there.
    fn missing_evidence_behind(&self, drop: &Position, is_complete: bool) -> f32 {
        let (prefix, first) = (&self.prefix, drop.mcu_index);
        let next = self.decoder.joins.get(drop.piece);
        if is_complete && next.is_none() {
            return 0.0;
        }
        let end = next.map_or(prefix.evidence_end.mcu_index, |join| join.cut.mcu_index());
        let samples = &prefix.samples[..end.clamp(first, prefix.samples.len())];
        // The tones of the thumbnail are those it had up to the drop. Fitted to what follows they
        // would come near to other data as well.
        let predictor = prefix.predictor(first);
        let curve = predictor.evidence_curve(samples, first, RowsAbove::BeforeData);
        let missing = (prefix.required_evidence() - highest(&curve)).max(0.0);
        if is_complete {
            missing.min(MAX_COMPLETE_DROP_PENALTY)
        } else {
            missing
        }
    }
}

/// Whoever waits for the search has told it to stop.
struct Cancelled;

/// A place in a photograph as far as it is put together.
#[derive(Clone, Copy, Debug)]
struct Position {
    /// Which piece it lies in.
    piece: usize,
    mcu_index: usize,
    /// The end of the last cluster before it.
    offset: u64,
}

impl Position {
    fn at(piece: usize, cut: CutPoint) -> Self {
        Self {
            piece,
            mcu_index: cut.mcu_index(),
            offset: cut.offset,
        }
    }
}

/// The trials of what may follow `cut`.
struct CutTrials<'t, 'a, R> {
    decoder: &'t mut PieceDecoder<'a, R>,
    prefix: &'t DecodedPrefix<'a>,
    cut: CutPoint,
    predictor: Predictor<'t>,
    /// Those of the MCUs in front of the cut, and behind them what the last trial decoded.
    samples: Vec<McuSample>,
}

impl<R: Read + Seek> CutTrials<'_, '_, R> {
    fn contiguous_evidence(&mut self, is_drop: bool) -> ContiguousEvidence {
        let is_discontinuity =
            self.prefix.is_last_cut(self.cut) && self.prefix.end == PieceEnd::Discontinuity;
        let short = if is_discontinuity {
            0.0
        } else {
            self.score(self.cut.offset, TRIAL_MCUS).total()
        };
        let long = if is_drop {
            short.max(self.score(self.cut.offset, LONG_TRIAL_MCUS).total())
        } else {
            short
        };
        ContiguousEvidence { short, long }
    }

    /// The `proposals` that tell enough more than going on where the data does to be tried at
    /// length, the best first.
    fn short_trials(
        &mut self,
        proposals: Vec<Proposal>,
        contiguous: f32,
        must_stop: &dyn Fn() -> bool,
    ) -> Result<Vec<(Proposal, CandidateScore)>, Cancelled> {
        /// What the data itself can tell more than the index of it does.
        const MAX_GAIN_OVER_INDEX: f32 = 16.0;

        let mut plausible: Vec<(Proposal, CandidateScore)> = Vec::new();
        let mut best = 0.0_f32;
        for proposal in proposals {
            if plausible.len() >= MAX_LONG_TRIALS && proposal.evidence + MAX_GAIN_OVER_INDEX < best
            {
                break;
            }
            if must_stop() {
                return Err(Cancelled);
            }
            let max_mcus = if proposal.ends_image {
                usize::MAX
            } else {
                TRIAL_MCUS
            };
            let mut score = self.score(proposal.offset, max_mcus);
            score.picture -= proposal.distance_penalty;
            if score.total() < contiguous + MIN_PLAUSIBLE_EVIDENCE {
                continue;
            }
            best = best.max(score.total());
            plausible.push((proposal, score));
        }
        plausible.sort_by(|a, b| b.1.total().total_cmp(&a.1.total()));
        plausible.truncate(MAX_LONG_TRIALS);
        Ok(plausible)
    }

    /// The join with `proposal`, whose short trial has this `score`, when a long one tells enough
    /// more than going on where the data does.
    fn long_trial(
        &mut self,
        proposal: &Proposal,
        score: CandidateScore,
        contiguous: ContiguousEvidence,
    ) -> Option<Join> {
        /// Share of what the MCUs far behind a join tell that counts for it, and most of it that
        /// does. Those near say where the photograph goes on, and those far behind say that it does.
        const FAR_SHARE: f32 = 0.25;
        const MAX_FAR_EVIDENCE: f32 = 30.0;

        let long = self.score(proposal.offset, LONG_TRIAL_MCUS);
        let count = score.count.max(long.count);
        let mut near = score.picture;
        let mut far = (long.picture - proposal.distance_penalty).max(near);
        let mut required = self.prefix.required_evidence();
        let join = Join {
            cut: self.cut,
            own_end: self.cut,
            offset: proposal.offset,
            checked_until: self.cut.mcu_index() + long.mcus,
            checked_bytes: long.bytes,
            evidence_gain: 0.0,
            missing_evidence: 0.0,
            rival: None,
            is_rival_complete: false,
            discontinuity: 0.0,
        };
        if count > 0.0 && long.bytes <= BLOCK_BYTES as u64 {
            let by_pixels = -self.decoder.discontinuity_at(&join);
            let by_pixels = by_pixels.clamp(0.0, MAX_PIXEL_EVIDENCE);
            (near, far) = (near + by_pixels, far + by_pixels);
            required = MIN_SURE_ROW_EVIDENCE;
        }
        if far + count - contiguous.long < MIN_JOIN_EVIDENCE {
            return None;
        }
        near += (FAR_SHARE * (far - near)).min(MAX_FAR_EVIDENCE);
        near -= contiguous.short;
        Some(Join {
            evidence_gain: near + count,
            missing_evidence: (required - near).max(0.0),
            ..join
        })
    }

    /// What the photograph tells of the data at `offset` when it goes on there: the most that the
    /// evidence of its first `max_mcus` gets to.
    fn score(&mut self, offset: u64, max_mcus: usize) -> CandidateScore {
        /// Windows in front of the last MCU that show whatever comes there.
        const LAST_WINDOWS: usize = 16;

        let (samples, first) = (&mut self.samples, self.cut.mcu_index());
        let photograph = self.decoder.photograph;
        let start = Continuation {
            cut: self.cut,
            offset,
        };
        samples.truncate(first);
        let piece = self.decoder.decode(start, max_mcus, samples);
        self.decoder.cost.add_hypothesis(piece.bytes_read);
        let has_all_mcus = samples.len() >= photograph.mcu_count();
        samples.truncate(first + LONG_TRIAL_MCUS);
        let first_cluster = match (piece.first_cluster_end(photograph.grids.own()), piece.end) {
            (Some(end), _) => end.mcu_index() - first,
            (None, PieceEnd::Complete(_) | PieceEnd::LimitReached) => samples.len() - first,
            // No piece ends before its first cluster does.
            (None, PieceEnd::Short | PieceEnd::Broke | PieceEnd::Discontinuity) => {
                return CandidateScore::default();
            }
        };
        let curve = (self.predictor).evidence_curve(samples, first, RowsAbove::BeforeData);
        let (mut picture, mut mcus) = highest_before_drop(&curve, first_cluster);
        let mut count = 0.0;
        if has_all_mcus {
            if matches!(piece.end, PieceEnd::Complete(_)) {
                count = count_evidence(photograph.mcu_count());
            } else if (curve.last()).is_some_and(|last| picture - last < MAX_EVIDENCE_DROP) {
                // What tells the photograph up to its last MCU and does not end there is another
                // one. The evidence dropped before that where a piece ended.
                picture = 0.0;
            } else {
                let before_last = &curve[..curve.len().saturating_sub(LAST_WINDOWS)];
                (picture, mcus) = highest_before_drop(before_last, first_cluster);
            }
        }
        CandidateScore {
            picture,
            count,
            mcus,
            bytes: (piece.bytes_read).saturating_sub(start.split_mcu_bytes()),
        }
    }
}

/// What a photograph tells of a place where it may go on.
#[derive(Clone, Copy, Debug, Default)]
struct CandidateScore {
    /// What the picture does.
    picture: f32,
    /// What the number of MCUs does, when the image ends there with the last one of the photograph.
    /// One end in so many does by chance.
    count: f32,
    /// MCUs up to where the picture tells most.
    mcus: usize,
    /// Bytes from the place on that were read for it.
    bytes: u64,
}

impl CandidateScore {
    fn total(self) -> f32 {
        self.picture + self.count
    }
}

/// What going on where the data does tells, and what it does in a long trial when the evidence
/// dropped there.
#[derive(Clone, Copy, Debug)]
struct ContiguousEvidence {
    short: f32,
    long: f32,
}

/// Decodes a photograph along the medium, as far as it is put together.
struct PieceDecoder<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    photograph: &'a Photograph,
    taken: &'a Spans,
    medium_len: u64,
    /// How each piece but the last goes on.
    joins: Vec<Join>,
    cost: Cost,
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
            joins: Vec::new(),
            cost: Cost::default(),
        }
    }

    fn last_piece_start(&self) -> Continuation {
        if let Some(join) = self.joins.last() {
            return join.continuation();
        }
        let boundary = self.photograph.data_start;
        let offset = boundary.byte_offset();
        let cut = CutPoint { offset, boundary };
        Continuation { cut, offset }
    }

    /// How far the last piece of `prefix` goes by what it shows itself. That is where it begins when
    /// it shows nothing.
    fn own_end(&self, prefix: &DecodedPrefix<'_>) -> CutPoint {
        prefix.last_own_cut().unwrap_or_else(|| {
            let start = self.last_piece_start();
            CutPoint {
                offset: start.offset,
                ..start.cut
            }
        })
    }

    /// Decodes the last piece to its end, and says how far it goes. `samples` are those of the MCUs
    /// before it.
    fn read_last_piece(&mut self, samples: Vec<McuSample>) -> DecodedPrefix<'a> {
        let first = samples.len();
        let mut prefix = self.decode_last_piece(samples);
        prefix.evidence_end = prefix.find_evidence_end(first);
        // The thumbnail is held to what the rows say is one picture.
        prefix.overlay = self.photograph.thumbnail.as_ref().and_then(|thumbnail| {
            let (header, one_picture) = (&self.photograph.header, prefix.evidence_end.mcu_index);
            ThumbnailOverlay::best_match(thumbnail, header, &prefix.samples, one_picture)
        });
        if prefix.overlay.is_some() {
            prefix.evidence_end = prefix.find_evidence_end(first);
        }
        prefix
    }

    fn decode_last_piece(&mut self, mut samples: Vec<McuSample>) -> DecodedPrefix<'a> {
        let evidence_end = EvidenceEnd {
            mcu_index: samples.len(),
            is_drop: false,
        };
        let piece = self.decode(self.last_piece_start(), usize::MAX, &mut samples);
        self.cost.add_path_decode(piece.bytes_read);
        DecodedPrefix {
            photograph: self.photograph,
            samples,
            overlay: None,
            cuts: piece.cuts,
            end: piece.end,
            evidence_end,
        }
    }

    /// Decodes at most `max_mcus` from `start` on, and adds what they show to `samples`.
    ///
    /// It ends in front of the next bytes that somebody has, or the photograph itself. A place that
    /// cannot be read ends it too, as data does that does not decode.
    fn decode(
        &mut self,
        start: Continuation,
        max_mcus: usize,
        samples: &mut Vec<McuSample>,
    ) -> DecodedPiece {
        self.decode_with(&self.photograph.header, start, max_mcus, samples)
    }

    /// The same for data that is read with `header`.
    fn decode_with(
        &mut self,
        header: &JpegHeader,
        start: Continuation,
        max_mcus: usize,
        samples: &mut Vec<McuSample>,
    ) -> DecodedPiece {
        /// How far in front of the end of a cluster the data can fail and still have been the
        /// photograph's: a code that goes across it is met whole.
        const MAX_CODE_BYTES: u64 = 8;

        let space_end = self.free_space_end(start.offset);
        let extents = start.extents_until(space_end);
        let mut stream = ExtentReader::new(self.src, &extents);
        let source = ScanSource {
            limit: stream.len(),
            src: &mut stream,
            header,
            scratch: self.scratch,
        };
        let mut collector = CutCollector::new(start, &self.photograph.grids);
        let level_of = self.photograph.header.level_of_dc_sums();
        let mut left = max_mcus;
        let outcome = source.follow(start.cut.boundary, start.sector_start(), |mcu| {
            collector.pass(mcu.next);
            samples.push(McuSample {
                level: level_of(&mcu.dc_sums),
                edge_rows: mcu.edge_rows,
            });
            left -= 1;
            // Behind the last MCU the decoder still looks for the end.
            if left > 0 || mcu.next.mcu_index() == header.mcu_count() {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        });
        let Ok(outcome) = outcome else {
            return DecodedPiece {
                cuts: collector.cuts,
                end: PieceEnd::Broke,
                bytes_read: 0,
            };
        };
        let bytes_read = outcome.end.get();
        let stopped_at = start.offset_on_medium(bytes_read).unwrap_or(start.offset);
        let end = match outcome.stop {
            ScanStop::Complete => PieceEnd::Complete(stopped_at),
            ScanStop::StoppedByCaller => PieceEnd::LimitReached,
            ScanStop::Short => PieceEnd::Short,
            ScanStop::Broke | ScanStop::Long | ScanStop::Unsupported => PieceEnd::Broke,
        };
        if matches!(end, PieceEnd::Short | PieceEnd::Broke) {
            let met_until = stopped_at.saturating_add(MAX_CODE_BYTES).min(space_end);
            collector.add_cuts_before(met_until.saturating_add(1));
        }
        DecodedPiece {
            cuts: collector.cuts,
            end,
            bytes_read,
        }
    }

    /// The end of what may belong to a piece at `offset`: in front of the next bytes that somebody
    /// has, or the photograph itself.
    fn free_space_end(&self, offset: u64) -> u64 {
        let limit = self.taken.next_covered(offset).min(self.medium_len);
        let own_starts = self.joins.iter().map(|join| join.offset);
        iter::once(self.photograph.start)
            .chain(own_starts)
            .filter(|start| *start > offset)
            .fold(limit, u64::min)
    }

    /// How surely the last piece is another photograph's from its first MCU on, when nothing in it
    /// says so but how it ends: an image does so too soon or too late, or the levels leave what a
    /// picture has. `None` when it is not.
    ///
    /// Something else can also have taken the place of its last cluster alone. So the row above says
    /// whether the MCUs behind that cluster are of the image before it. Of 4,500 that are, 7 told
    /// less than nothing, and of 3,200 that are not none told [`MIN_PLAUSIBLE_EVIDENCE`].
    fn foreign_piece_evidence(&mut self, prefix: &DecodedPrefix<'_>) -> Option<f32> {
        let cut = *prefix.cuts.last()?;
        let first = cut.mcu_index();
        let (mut samples, mut end) = (prefix.samples.clone(), prefix.end);
        if end == PieceEnd::Broke {
            samples.truncate(first);
            let (header, offset) = (self.photograph.header.without_limits(), cut.offset);
            let start = Continuation { cut, offset };
            let piece = self.decode_with(&header, start, TRIAL_MCUS, &mut samples);
            self.cost.add_probe_bytes(piece.bytes_read);
            if samples.len() <= prefix.samples.len() {
                return None;
            }
            if let Some(end) = piece.first_cluster_end(self.photograph.grids.own()) {
                samples.truncate(end.mcu_index());
            }
            end = piece.end;
        }
        let predictor = Predictor::new(&self.photograph.header, None, &samples, first);
        let curve = predictor.evidence_curve(&samples, first, RowsAbove::BeforeData);
        match curve.last() {
            Some(evidence) => (*evidence >= 0.0).then_some(*evidence),
            // Other data rarely ends as an image does.
            None => (end == PieceEnd::Short).then_some(0.0),
        }
    }

    /// Whether two joins behind `prefix` lead to the same data, as those to two copies of one
    /// photograph do.
    fn lead_to_same_data(&mut self, prefix: &DecodedPrefix<'_>, one: &Join, other: &Join) -> bool {
        /// MCUs behind both joins that are compared.
        const COMPARED_MCUS: usize = 256;

        let [a, b] = [one, other].map(|join| join.cut.mcu_index());
        let (first, last) = (a.min(b), a.max(b));
        let [one, other] = [one, other].map(|join| {
            let cut_at = join.cut.mcu_index();
            let mut samples = prefix.samples[first..cut_at].to_vec();
            let max_mcus = last - cut_at + COMPARED_MCUS;
            let piece = self.decode(join.continuation(), max_mcus, &mut samples);
            self.cost.add_probe_bytes(piece.bytes_read);
            samples
        });
        let bits = |sample: &McuSample| sample.level.map(f32::to_bits);
        one.len().min(other.len()) > last - first
            && iter::zip(&one, &other).all(|(one, other)| bits(one) == bits(other))
    }

    /// The pixels of the photograph in `pieces`. `None` when these cannot be read, or nothing here
    /// decodes them.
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

    /// What the pixels say against `join`, which is nothing when no decoder has them.
    fn discontinuity_at(&mut self, join: &Join) -> f32 {
        let next = ByteRange::new(ByteOffset::new(join.offset), join.checked_bytes);
        let pieces = self.photograph.piece_ranges(&self.joins, join.cut.offset);
        let pieces: Vec<_> = pieces.chain([next]).collect();
        self.decode_raster(&pieces).map_or(0.0, |raster| {
            raster.discontinuity(join.cut.mcu_index()..join.checked_until)
        })
    }

    /// The first cut where the pixels say that something else begins, and how much they do. It is
    /// one of the `inner_cuts`, which lie in the pieces before the last one, or of `prefix`. `None`
    /// when they say so nowhere.
    ///
    /// They say some of it at each cut in the row before the right one, and most of it there.
    fn locate_discontinuity(
        &mut self,
        prefix: &DecodedPrefix<'_>,
        inner_cuts: &[CutPoint],
        rows: RowEvidence,
    ) -> Option<(CutPoint, f32)> {
        let (end, mcus) = prefix.decodable_end()?;
        let photograph = self.photograph;
        let pieces: Vec<_> = photograph.piece_ranges(&self.joins, end).collect();
        let raster = self.decode_raster(&pieces)?;
        let samples = &prefix.samples[..mcus];
        let row_evidence = |cut: &CutPoint| match rows {
            RowEvidence::Counts => photograph.row_evidence(samples, cut.mcu_index()),
            RowEvidence::Ignored => 0.0,
        };
        let mut discontinuities = (inner_cuts.iter().chain(&prefix.cuts))
            .map(|cut| (*cut, raster.discontinuity(cut.mcu_index()..mcus)))
            .filter(|(cut, discontinuity)| is_discontinuous(*discontinuity, || row_evidence(cut)));
        let first = discontinuities.next()?;
        let row_end = first.0.mcu_index() + photograph.mcus_per_row();
        discontinuities
            .take_while(|(cut, _)| cut.mcu_index() < row_end)
            .chain([first])
            .max_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// The first cut in the last piece of `prefix` where neither the pixels nor the row above say
    /// that the photograph goes on, and the thumbnail says that it does not.
    fn find_other_picture(&mut self, prefix: &DecodedPrefix<'_>) -> Option<CutPoint> {
        let (overlay, last) = (prefix.overlay.as_ref()?, prefix.cuts.last()?);
        let photograph = self.photograph;
        let samples = &prefix.samples[..last.mcu_index()];
        let mut candidates = prefix.cuts.clone();
        candidates
            .retain(|cut| photograph.other_picture_begins_at(overlay, samples, cut.mcu_index()));
        if candidates.is_empty() {
            return None;
        }
        let pieces: Vec<_> = photograph.piece_ranges(&self.joins, last.offset).collect();
        let raster = self.decode_raster(&pieces);
        candidates.into_iter().find(|cut| {
            raster.as_ref().is_none_or(|raster| {
                raster.discontinuity(cut.mcu_index()..samples.len()) > MAX_SEAMLESS_DISCONTINUITY
            })
        })
    }

    /// The same assembly, which is whole only when the bytes are an image to who reads them from the
    /// first on.
    fn confirm(&mut self, mut assembly: Assembly) -> Assembly {
        if assembly.is_whole {
            let mut stream = ExtentReader::new(self.src, &assembly.extents);
            let length = stream.len();
            self.cost.add_exact_decode(length);
            let verdict = jpeg::validate(&mut stream, ByteOffset::new(0), length, self.scratch);
            assembly.is_whole = matches!(verdict, Ok(Verdict::Whole(whole)) if whole == length);
        }
        assembly
    }
}

/// Whether the row above can outweigh what the pixels say.
#[derive(Clone, Copy)]
enum RowEvidence {
    Counts,
    /// When it is known that something else is in the photograph.
    Ignored,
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
    /// The MCU up to which that tells the photograph, as far as it was looked at, and the bytes
    /// from there on that were read for it.
    checked_until: usize,
    checked_bytes: u64,
    /// What that tells more than going on where the data does.
    evidence_gain: f32,
    /// How much more the picture would have to tell for the join to stand by that.
    missing_evidence: f32,
    /// A place that does not tell clearly less, and has other data.
    rival: Option<u64>,
    /// Whether the photograph has as many MCUs by way of that place, so that their number does not
    /// tell the two apart.
    is_rival_complete: bool,
    /// What the pixels say against it.
    discontinuity: f32,
}

impl Join {
    fn continuation(&self) -> Continuation {
        Continuation {
            cut: self.cut,
            offset: self.offset,
        }
    }
}

/// What is known of a photograph, up to where its last piece decodes.
#[derive(Clone, Debug)]
struct DecodedPrefix<'a> {
    photograph: &'a Photograph,
    /// Of every MCU from the first on.
    samples: Vec<McuSample>,
    /// The view of the thumbnail that foretells them.
    overlay: Option<ThumbnailOverlay>,
    /// Where the last piece may end, and how it does.
    cuts: Vec<CutPoint>,
    end: PieceEnd,
    evidence_end: EvidenceEnd,
}

impl DecodedPrefix<'_> {
    /// What foretells the photograph from MCU `first` on.
    fn predictor(&self, first: usize) -> Predictor<'_> {
        let overlay = self.overlay.as_ref();
        Predictor::new(&self.photograph.header, overlay, &self.samples, first)
    }

    /// What a join has to tell to stand.
    fn required_evidence(&self) -> f32 {
        if self.overlay.is_some() {
            MIN_SURE_EVIDENCE
        } else {
            MIN_SURE_ROW_EVIDENCE
        }
    }

    fn is_last_cut(&self, cut: CutPoint) -> bool {
        self.cuts.last().map(CutPoint::mcu_index) == Some(cut.mcu_index())
    }

    /// Up to which byte and which MCU its pixels are asked. `None` when the last piece has no
    /// cluster.
    fn decodable_end(&self) -> Option<(u64, usize)> {
        let last = self.cuts.last()?;
        Some(match self.end {
            PieceEnd::Complete(end) => (end, self.samples.len()),
            _ => (last.offset, last.mcu_index()),
        })
    }

    /// Ends the last piece at `cut`, where something else begins.
    fn truncate_at(&mut self, cut: CutPoint) {
        let kept = (self.cuts).partition_point(|earlier| earlier.offset <= cut.offset);
        self.cuts.truncate(kept);
        self.samples.truncate(cut.mcu_index());
        self.end = PieceEnd::Discontinuity;
        // Where the evidence dropped before that, it still did.
        if !self.evidence_end.is_drop || self.evidence_end.mcu_index > cut.mcu_index() {
            self.evidence_end = EvidenceEnd {
                mcu_index: cut.mcu_index(),
                is_drop: false,
            };
        }
    }

    /// How far the evidence goes from MCU `first` on.
    fn find_evidence_end(&self, first: usize) -> EvidenceEnd {
        let (mut highest, mut highest_at) = (0.0, first);
        let evidence = (self.predictor(first)).walk_evidence(&self.samples, first, RowsAbove::All);
        for (sum, mcu_index) in evidence {
            let has_dropped = highest - sum > MAX_EVIDENCE_DROP;
            if has_dropped && !self.is_within_own_cluster(highest_at..mcu_index) {
                return EvidenceEnd {
                    mcu_index: highest_at,
                    is_drop: true,
                };
            }
            if sum >= highest || has_dropped {
                (highest, highest_at) = (sum, mcu_index);
            }
        }
        EvidenceEnd {
            mcu_index: highest_at,
            is_drop: false,
        }
    }

    /// Whether the evidence dropped along `mcus` within one cluster that is the photograph's. A
    /// piece ends where a cluster does, so that is something in the picture.
    fn is_within_own_cluster(&self, mcus: Range<usize>) -> bool {
        let cluster = (self.cuts).partition_point(|cut| cut.mcu_index() <= mcus.start);
        let end = self.cuts.get(cluster);
        end.is_some_and(|end| mcus.end <= end.mcu_index())
            && self.cluster_continues_picture(cluster, mcus.start)
    }

    /// Whether the MCUs up to `end` say that the cluster of that index in the last piece begins as
    /// the photograph's.
    ///
    /// The first cluster of a piece is the photograph's by what led there, which is the header or a
    /// join. Of any other its beginning has to say so.
    fn cluster_continues_picture(&self, cluster: usize, end: usize) -> bool {
        let Some(before) = cluster.checked_sub(1) else {
            return true;
        };
        let (first, samples) = (self.cuts[before].mcu_index(), &self.samples[..end]);
        is_flat_across(samples, first) || {
            let predictor = self.predictor(first);
            let curve = predictor.evidence_curve(samples, first, RowsAbove::BeforeData);
            highest(&curve) >= MIN_PLAUSIBLE_EVIDENCE
        }
    }

    /// The last cut up to which the last piece is the photograph's. The evidence is taken of
    /// several MCUs at once, so it drops a few before a cluster ends that is.
    ///
    /// Clusters of two volumes can end within one block, and a decoder gets over the bytes in
    /// between whatever they are: over 512 of noise in 2 of 100 cases, and of text in 58. So these
    /// have to show that they are the photograph's.
    fn last_own_cut(&self) -> Option<CutPoint> {
        let (cuts, evidence_end) = (&self.cuts, self.evidence_end.mcu_index);
        let continues_picture =
            |cluster: usize| self.cluster_continues_picture(cluster, evidence_end);
        let within = cuts.partition_point(|cut| cut.mcu_index() <= evidence_end);
        let count = within + usize::from(within < cuts.len() && continues_picture(within));
        let last = cuts[..count].last()?;
        let own = (1..count).rev().find(|&cluster| {
            last.offset - cuts[cluster - 1].offset >= BLOCK_BYTES as u64
                || continues_picture(cluster)
        });
        Some(cuts[own.unwrap_or(0)])
    }

    /// The likeliest ends of the last piece when its evidence goes up to `evidence_end`, the first
    /// first. Another piece can only go on where one of the photograph's own clusters ends.
    ///
    /// When the evidence dropped there, the piece ends near by. Otherwise the decoder failed, which
    /// it does soon behind the end, but not always in the same cluster.
    fn likely_ends(&self, evidence_end: EvidenceEnd) -> Vec<CutPoint> {
        const MAX_ENDS: usize = 4;

        let grid = self.photograph.grids.own();
        let cuts = self.cuts.iter().filter(|cut| grid.contains(cut.offset));
        let cuts: Vec<CutPoint> = cuts.copied().collect();
        let Some(last) = cuts.len().checked_sub(1) else {
            return Vec::new();
        };
        let near = cuts.partition_point(|cut| cut.mcu_index() < evidence_end.mcu_index);
        let order = if evidence_end.is_drop {
            [Some(near), near.checked_sub(1), Some(near + 1), None, None]
        } else {
            let near = near.min(last);
            [
                Some(last),
                Some(near),
                last.checked_sub(1),
                near.checked_sub(1),
                last.checked_sub(2),
            ]
        };
        let mut ends: Vec<CutPoint> = Vec::new();
        for cut in order.into_iter().filter_map(|index| cuts.get(index?)) {
            if ends.iter().all(|end| end.offset != cut.offset) {
                ends.push(*cut);
            }
        }
        ends.truncate(MAX_ENDS);
        ends
    }

    /// The MCUs from `first` on where the evidence dropped most and rose again, the deepest drop
    /// last.
    fn deepest_drops(&self, first: usize) -> Vec<usize> {
        const MAX_DROPS: usize = 4;
        const MIN_DEPTH: f32 = 5.0;
        /// Rows after which what follows a drop is looked at by itself.
        const MAX_ROWS: usize = 2;

        let max_mcus = MAX_ROWS * self.photograph.mcus_per_row();
        let (mut highest, mut highest_at, mut depth) = (0.0_f32, first, 0.0_f32);
        let mut drops: Vec<(f32, usize)> = Vec::new();
        let evidence = (self.predictor(first)).walk_evidence(&self.samples, first, RowsAbove::All);
        for (sum, mcu_index) in evidence {
            depth = depth.max(highest - sum);
            if sum >= highest || mcu_index - highest_at > max_mcus {
                if depth > MIN_DEPTH {
                    drops.push((depth, highest_at));
                }
                (highest, highest_at, depth) = (sum, mcu_index, 0.0);
            }
        }
        drops.sort_by(|a, b| b.0.total_cmp(&a.0));
        drops.truncate(MAX_DROPS);
        drops.into_iter().rev().map(|(_, at)| at).collect()
    }

    /// Whether what follows the drop at MCU `at` makes up for it.
    fn makes_up_for_drop(&self, at: usize) -> bool {
        let end = self.samples.len().min(at + LONG_TRIAL_MCUS);
        let (samples, predictor) = (&self.samples[..end], self.predictor(at));
        let behind = predictor.evidence_curve(samples, at, RowsAbove::BeforeData);
        let with_drop = predictor.evidence_curve(samples, at, RowsAbove::All);
        let lowest = with_drop.into_iter().fold(0.0, f32::min);
        highest(&behind) + lowest >= MIN_EVIDENCE_AFTER_DROP
            && highest_rise(&behind) >= MIN_RISE_AFTER_DROP
    }
}

/// How far the evidence goes.
#[derive(Clone, Copy, Debug)]
struct EvidenceEnd {
    mcu_index: usize,
    /// Whether it drops there. Otherwise it goes to the last MCU that decoded.
    is_drop: bool,
}

/// What the decoder met along a piece.
struct DecodedPiece {
    /// Where the piece may end.
    cuts: Vec<CutPoint>,
    end: PieceEnd,
    bytes_read: u64,
}

impl DecodedPiece {
    fn first_cluster_end(&self, grid: ClusterGrid) -> Option<&CutPoint> {
        self.cuts.iter().find(|cut| grid.contains(cut.offset))
    }
}

/// How a run of the decoder ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PieceEnd {
    /// Behind the last MCU, with the end of the image at this byte.
    Complete(u64),
    /// At the end of an image that came too soon.
    Short,
    /// Where the data was no longer of this coding, or none was left.
    Broke,
    /// After as many MCUs as were asked for.
    LimitReached,
    /// Where the pixels say that something else begins.
    Discontinuity,
}

/// Collects the places where a piece may end, while a decoder goes along it.
struct CutCollector<'a> {
    start: Continuation,
    grids: &'a ClusterGrids,
    next_cluster_end: u64,
    /// Before the first MCU of the piece ends, nothing can be told of what would follow it.
    boundary: Option<DecoderPosition>,
    cuts: Vec<CutPoint>,
}

impl<'a> CutCollector<'a> {
    fn new(start: Continuation, grids: &'a ClusterGrids) -> Self {
        Self {
            start,
            grids,
            next_cluster_end: grids.next(start.offset),
            boundary: None,
            cuts: Vec::new(),
        }
    }

    /// The decoder is at `next`, between two MCUs.
    fn pass(&mut self, next: DecoderPosition) {
        if let Some(offset) = self.start.offset_on_medium(next.byte_offset()) {
            self.add_cuts_before(offset);
            self.boundary = Some(next.rebased(offset));
        }
    }

    fn add_cuts_before(&mut self, end: u64) {
        while self.next_cluster_end < end {
            let offset = self.next_cluster_end;
            let cut = |boundary| CutPoint { offset, boundary };
            self.cuts.extend(self.boundary.map(cut));
            self.next_cluster_end = self.grids.next(offset);
        }
    }
}

/// What lies in front of `cut`, and behind it the data at `offset`.
#[derive(Clone, Copy, Debug)]
struct Continuation {
    cut: CutPoint,
    offset: u64,
}

impl Continuation {
    /// Bytes in front of the cut of the MCU that goes across it.
    fn split_mcu_bytes(&self) -> u64 {
        (self.cut.offset).saturating_sub(self.cut.boundary.byte_offset())
    }

    fn extents_until(&self, end: u64) -> [ByteRange; 2] {
        [
            ByteRange::from(self.cut.boundary.byte_offset()..self.cut.offset),
            ByteRange::from(self.offset..end),
        ]
    }

    /// The first byte of these extents that a sector of the medium begins with.
    fn sector_start(&self) -> u64 {
        self.split_mcu_bytes() + self.offset.wrapping_neg() % SECTOR_BYTES as u64
    }

    /// Where the byte `at` of these extents lies, unless that is in front of the cut.
    fn offset_on_medium(&self, at: u64) -> Option<u64> {
        let behind_cut = at.checked_sub(self.split_mcu_bytes())?;
        Some(self.offset.saturating_add(behind_cut))
    }
}

/// Where a piece may end, and how to go on from there.
#[derive(Clone, Copy, Debug)]
struct CutPoint {
    /// The end of a cluster.
    offset: u64,
    /// The last place between two MCUs in front of that.
    boundary: DecoderPosition,
}

impl CutPoint {
    fn mcu_index(&self) -> usize {
        to_usize(self.boundary.mcu_index())
    }
}

/// Whether nothing at all changes in `samples` around MCU `first`, which goes across the end of a
/// cluster.
///
/// Where a piece ends the data of something else goes on in the middle of an MCU, and the decoder
/// makes something of both. So that is no such place, though a picture that rests on one level tells
/// nothing of whose it is.
fn is_flat_across(samples: &[McuSample], first: usize) -> bool {
    /// MCUs behind it that have to be like it.
    const MCUS: usize = 16;

    let around = first
        .checked_sub(1)
        .and_then(|last| samples.get(last..=last + MCUS));
    around.is_some_and(|around| around.iter().all(|sample| *sample == around[0]))
}

/// What it tells that an image ends with the last of `mcu_count`.
fn count_evidence(mcu_count: usize) -> f32 {
    to_f32(mcu_count).ln()
}

/// The most that the evidence gets to, or nothing when it only falls.
fn highest(curve: &[f32]) -> f32 {
    curve.iter().copied().fold(0.0, f32::max)
}

/// By how much the evidence rises behind the lowest that it gets to.
fn highest_rise(curve: &[f32]) -> f32 {
    let (mut lowest, mut rise) = (0.0_f32, 0.0_f32);
    for sum in curve {
        if *sum < lowest {
            (lowest, rise) = (*sum, 0.0);
        }
        rise = rise.max(sum - lowest);
    }
    rise
}

/// The most that the evidence of a piece gets to before it drops so far that the piece would have
/// ended there, and after how many MCUs it does.
///
/// It counts from where the first cluster ends, which has so many MCUs. All of that is the
/// photograph's or nothing of the piece is.
fn highest_before_drop(curve: &[f32], first_cluster: usize) -> (f32, usize) {
    let windows = (first_cluster / WINDOW_MCUS).clamp(1, curve.len().max(1));
    let (mut highest, mut highest_at) = (f32::NEG_INFINITY, windows);
    for (window, sum) in curve.iter().enumerate().skip(windows - 1) {
        if highest - sum > MAX_EVIDENCE_DROP {
            break;
        }
        if *sum > highest {
            (highest, highest_at) = (*sum, window + 1);
        }
    }
    (
        highest.max(0.0),
        first_cluster.max(highest_at * WINDOW_MCUS),
    )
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
