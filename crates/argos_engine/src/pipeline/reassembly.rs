//! Rebuilding images whose bytes are not contiguous.
//!
//! This decides which images are searched for, spends the time of the stage, and
//! says what is left of those that stay incomplete. The search is two. A
//! photograph is put together by what its picture shows ([`reassemble_photographs`]), and a
//! PNG by the checksums of its chunks ([`PieceSearch`]).
//!
//! The latter tries thousands of places for each image, and reads a few dozen
//! bytes at each. On a spinning disk the seeks would cost a thousand times more
//! than the rest. So the medium is read in regions, in order, and the places are
//! tried in memory.
//!
//! Putting together the photographs that the medium holds in pieces.
//!
//! [`join`] does that for one of them. It has to know what lies on the medium,
//! and what all the others take of it. So the work goes in steps:
//!
//! 1. The first piece of each photograph is followed to its end. That says which
//!    bytes are the photograph's own, and how surely.
//! 2. The data of JPEGs that nobody has is read once for each coding, in the
//!    order of the medium, and what it says is kept in memory ([`DecodableRuns`]).
//! 3. Each photograph is put together as if there were no other. Where two of them
//!    come to the same bytes, the one with the surer joins has them, and the other
//!    is put together again without.
//! 4. Of one that is not whole then, the middle can be gone. Its end is looked for
//!    behind that ([`rebuild`]).
//! 5. What is sure of those that are not whole is reported.
//! 6. What nobody has then are pieces of photographs whose header is gone, or that
//!    have no place in their own. Each is shown as a picture of its own ([`graft`]),
//!    with the header of another photograph of its coding, or with what most cameras
//!    write. A photograph of whose header only the front is gone comes back with the rest
//!    of that.
//!
//! An image that is whole as it lies can be the halves of two photographs all the
//! same. One whose pixels say so ([`find_break`]) is looked at as the others are. It
//! stays what it is when nothing else goes on there and nobody has a surer claim
//! to its bytes.
//!
//! What a thread finds does not depend on what the others are at. So the result
//! is the same with any number of them.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::num::NonZero;
use std::ops::Range;
use std::sync::Mutex;
use std::time::Duration;
use std::{iter, mem, thread};

use crossbeam_channel::RecvTimeoutError;

use super::inventory::Inventory;
use super::{
    CACHE_BLOCK_BYTES, CachedView, MAX_CACHED_BLOCKS, ReassemblyInput, RunningStage, SECTOR, Scan,
    StageBound, map_parallel, read_exact_at,
};
use crate::carve::entropy::{JpegHeader, ScanSource};
use crate::carve::graft::{self, HeaderDonor, OrphanData};
use crate::carve::join::{self, Assembly, FirstPiece, Photograph, SearchArea};
use crate::carve::png::{MAX_GAP_BYTES, PieceSearch, SearchLimits};
use crate::carve::rebuild::{self, Leftovers, Rebuilt};
use crate::carve::runs::{DecodableRuns, ImageEnds, OrphanRun};
use crate::carve::{
    BLOCK_BYTES, BlockMap, BrokenImage, ClusterGrid, ClusterGrids, Cost, MAX_IMAGE_BYTES, Scratch,
};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Finding, Format, ResumePoint, Spans, Stage,
    meets_min_long_side, truncate_extents,
};
use crate::fs::Volume;
use crate::manifest::{Ceiling, Manifest};
use crate::session::Unit;

/// Bytes of the medium held in memory while its headers are searched.
///
/// Four times [`MAX_GAP_BYTES`]: a region holds the whole reach of
/// every header in it, on both sides, and the next one begins half a region
/// later, so nothing is read more than twice. It is among the largest
/// allocations of the engine (`A-BOUNDED-ALLOC`).
const REGION_BYTES: u64 = 4 * MAX_GAP_BYTES;

/// Bytes read per request while filling a region: large enough to stay
/// sequential, small enough that an unreadable sector costs a piece and not the
/// region.
const REGION_READ_BYTES: usize = 4 * 1024 * 1024;

/// How often the thread that watches the clock looks at it: well within the
/// time a stage may stay quiet, and seldom enough to cost nothing
/// (`M-LOG-OVERHEAD`).
const TICK_INTERVAL: Duration = Duration::from_millis(250);

/// Most runs of leftover data that a manifest lists, in about 20 MB of it
/// (`A-BOUNDED-ALLOC`). The estimate for a disk of 1 TB in use for ten years is
/// half as many.
const MAX_LEFTOVERS: usize = 1 << 18;

/// Most photographs whose headers are read for the data of others, the largest ones, and
/// how large one of them is at the least. Each is a place for a hard disk to go to, and all
/// cameras together have a few dozen headers.
const MAX_DONORS: usize = 1 << 12;
const MIN_DONOR_BYTES: u64 = 64 * 1024;

impl<V: Read + Seek + Send> Scan<'_, V> {
    /// Takes up what the run found out that wrote the manifest `earlier`. What came
    /// back then has its bytes.
    pub(super) fn resume_from_manifest(&mut self, earlier: Manifest) -> ReassemblyInput {
        let images = earlier.artifacts.iter();
        let images = images.map(|image| (image.confidence, &*image.extents));
        self.in_use = claimed_bytes(images, &earlier.fragmentation);
        let images = earlier.artifacts.iter();
        let donors =
            donor_starts(images.map(|image| (image.format, image.confidence, &*image.extents)));
        let begun: HashSet<ByteOffset> = (earlier.fragmentation.iter())
            .map(|broken| broken.start)
            .collect();
        let whole = earlier.artifacts.iter();
        let whole = whole.filter(|image| image.confidence == Confidence::ContiguousCarve);
        let whole = whole.filter_map(|image| image.extents.first().copied());
        let torn = whole.filter(|image| begun.contains(&image.start));
        let discontinuous = torn.map(|image| (image.start, image)).collect();
        let report = &mut self.report;
        let mut broken = earlier.fragmentation;
        let all = broken.len();
        broken.retain(|broken| !self.in_use.contains(broken.start.get()));
        report.coverage.reassembly_skipped_known = (all - broken.len()) as u64;
        report.fragmentation = broken;
        report.unreadable = earlier.unreadable;
        report.volumes = earlier.volumes;
        report.leftovers = earlier.leftovers;
        if report
            .leftovers
            .as_ref()
            .is_some_and(|left| left.len() >= MAX_LEFTOVERS)
        {
            report.coverage.ceilings.insert(Ceiling::ReassemblyMemory);
        }
        self.inventory = Inventory::of(&earlier.lost_files);
        ReassemblyInput {
            discontinuous,
            donors,
        }
    }

    /// Searches for the missing pieces of every image that broke, and reports
    /// what there is of those it could not complete.
    pub(super) fn reassemble(&mut self, mut input: ReassemblyInput) {
        let mut broken = mem::take(&mut self.report.fragmentation);
        let taken = self.known_bytes(&broken);
        let open = broken.iter().copied();
        let open: Vec<_> = open
            .filter(|broken| !taken.contains(broken.start.get()))
            .collect();
        self.report.coverage.reassembly_skipped_known += (broken.len() - open.len()) as u64;
        self.report.fragmentation.clone_from(&open);
        if let Some(surface) = &self.block_map {
            self.report.leftovers = Some(locate_leftovers(surface, &taken));
        }
        let images = self.findings.iter();
        let images = images.map(|image| (image.format, image.confidence, &*image.extents));
        input.donors.extend(donor_starts(images));
        input.donors.sort_unstable();
        let has_strays = (self.report.leftovers.as_ref()).is_some_and(|left| !left.is_empty());
        if self.config.stages.reassembly && (!open.is_empty() || has_strays) {
            let found = self.search_for_pieces(open, taken, &input);
            broken.retain(|broken| !found.examined.contains(&broken.start));
            // Of one that was whole as it lay the search says what it is.
            self.findings.retain(|finding| {
                let start = finding.start();
                finding.confidence != Confidence::ContiguousCarve
                    || !found.examined.contains(&start)
                    || found.contiguous.contains(&start)
            });
            let coverage = &mut self.report.coverage;
            coverage.reassembly_attempted += found.attempted;
            coverage.reassembly_cost.merge(found.cost);
            coverage.reassembled += found.whole.len() as u64;
            for shown in found.partial.iter().chain(&found.grafts) {
                match shown.confidence {
                    Confidence::Rebuilt => coverage.rebuilt += 1,
                    Confidence::Grafted => coverage.grafted += 1,
                    _ => coverage.partial_prefixes += 1,
                }
            }
            // What there is of the others can still be a piece of something.
            let as_they_lie = found.contiguous.iter();
            let as_they_lie = as_they_lie.filter_map(|start| input.discontinuous.get(start));
            let whole = found.whole.iter().flat_map(|image| &image.extents);
            let whole: Spans = whole.chain(as_they_lie).copied().collect();
            if let Some(left) = &mut self.report.leftovers {
                let runs = left.iter().flat_map(|&run| whole.gaps_in(run));
                *left = runs.map(range_of).collect();
            }
            self.findings.extend(found.whole);
            self.findings.extend(found.partial);
            self.findings.extend(found.grafts);
        }
        // One that is whole as it lies is reported as that.
        broken.retain(|broken| !input.discontinuous.contains_key(&broken.start));
        self.report_decoded_prefixes(&broken);
        if let Some(left) = &mut self.report.leftovers {
            keep_longest(left);
        }
    }

    /// Reports what decodes of images whose rest is not to be had.
    pub(super) fn report_decoded_prefixes(&mut self, broken: &[BrokenImage]) {
        let floor = self.config.min_long_side;
        let shown = broken
            .iter()
            .filter(|broken| broken.meets_min_long_side(floor));
        let before = self.findings.len();
        self.findings.extend(shown.filter_map(decoded_prefix));
        self.report.coverage.partial_prefixes += (self.findings.len() - before) as u64;
    }

    /// Recovers images the medium holds in pieces, of which `broken` are the
    /// beginnings. The bytes in `taken` are not theirs.
    ///
    /// One budget of time covers the whole stage, or a medium with thousands of
    /// broken images would turn a scan into days of work. The report says when
    /// it ran out.
    fn search_for_pieces(
        &mut self,
        mut broken: Vec<BrokenImage>,
        mut taken: Spans,
        input: &ReassemblyInput,
    ) -> ReassemblyOutcome {
        // A frame says how large it is in its header. On a used disk the thumbnail
        // caches outnumber the photographs a hundred to one, and would use up the
        // time.
        let all = broken.len();
        broken.retain(|broken| broken.meets_min_long_side(self.config.min_long_side));
        self.report.coverage.reassembly_skipped_small = (all - broken.len()) as u64;

        let is_photograph = |broken: &BrokenImage| broken.format == Format::Jpeg;
        let (photographs, others): (Vec<_>, Vec<_>) = broken.into_iter().partition(is_photograph);
        let end = self.range.end_saturating().get();
        let regions = plan_regions(&others, end);
        let known = self.report.leftovers.as_deref();
        // Only an earlier version does not say where to look. Its own search went
        // as far as this.
        let around = match known {
            Some(_) => Vec::new(),
            None => plan_regions(&photographs, end),
        };

        // The steps are not equal, so no display may take them for a share of
        // the time. With a budget, the time itself is what is counted.
        // One more is what is shown of what nobody has.
        let steps = photographs.len() * 3 + 1 + around.len() + regions.len() + others.len();
        let bound = match self.config.reassembly_budget {
            Some(budget) => StageBound::Deadline { budget },
            None => StageBound::Work {
                total: steps as u64,
                unit: Unit::Steps,
            },
        };
        let stage = self.monitor.start(Stage::Reassembly, bound);
        let damage = self.unreadable();

        // A thread that only watches the clock, because one item may take
        // minutes. It ends when the channel closes, on every way out of the
        // search.
        let views = &mut self.medium.views;
        let (searching, ended) = crossbeam_channel::bounded::<()>(0);
        let outcome = thread::scope(|scope| {
            scope.spawn(|| {
                while ended.recv_timeout(TICK_INTERVAL) == Err(RecvTimeoutError::Timeout) {
                    stage.tick();
                }
            });
            let mut setting = ReassemblyContext {
                stage: &stage,
                volumes: &self.report.volumes,
                leftovers: known.unwrap_or_default(),
                unreadable: &damage,
                discontinuous: &input.discontinuous,
                donors: &input.donors,
                reference: self.config.reference.as_ref(),
                scan_end: end,
            };
            let near = locate_leftovers_in_regions(&around, &mut views[0], &taken, setting);
            if known.is_none() {
                setting.leftovers = &near;
            }
            let mut outcome = reassemble_photographs(&photographs, views, &mut taken, setting);
            reassemble_pngs(&others, &regions, views, &mut taken, setting, &mut outcome);
            drop(searching);
            outcome
        });
        let ceilings = &mut self.report.coverage.ceilings;
        if stage.is_out_of_time() {
            ceilings.insert(Ceiling::ReassemblyBudget);
        }
        if outcome.is_index_full {
            ceilings.insert(Ceiling::ReassemblyMemory);
        }
        stage.finish(outcome.whole.len() as u64);
        outcome
    }

    /// The bytes of which it is known what they are, before any of the `broken`
    /// images is searched for: those of what came back, those that files have
    /// today, and all that lies outside of the scan or does not read. Two
    /// artifacts over the same bytes would be two reports of one file
    /// (`A-PROVENANCE`).
    fn known_bytes(&self, broken: &[BrokenImage]) -> Spans {
        let mut taken = self.in_use.clone();
        taken.insert(0..self.range.start.get());
        taken.insert(self.range.end_saturating().get()..u64::MAX);
        taken.extend(self.report.unreadable.iter().copied());
        let images = self.findings.iter();
        let images = images.map(|image| (image.confidence, &*image.extents));
        taken.unite(claimed_bytes(images, broken));
        taken
    }
}

/// The bytes of `images`, given by their tiers and extents, but for what there is
/// of those that are `broken`: that says nothing of one but where it begins. One
/// that is whole as it lies is among them when its pixels are torn.
fn claimed_bytes<'a>(
    images: impl Iterator<Item = (Confidence, &'a [ByteRange])>,
    broken: &[BrokenImage],
) -> Spans {
    let begun: HashSet<ByteOffset> = broken.iter().map(|broken| broken.start).collect();
    let known = images.filter(|(confidence, extents)| {
        let first = extents.first();
        let is_begun = first.is_some_and(|first| begun.contains(&first.start));
        let is_open = matches!(
            confidence,
            Confidence::PartialOrThumbnail | Confidence::Rebuilt | Confidence::ContiguousCarve
        );
        !(is_begun && is_open) && *confidence != Confidence::Grafted
    });
    known
        .flat_map(|(_, extents)| extents.iter().copied())
        .collect()
}

/// Where the photographs of `images` begin whose header reads the data of others: the
/// largest of those that came back whole. They are given by their formats, tiers and
/// extents.
fn donor_starts<'a>(
    images: impl Iterator<Item = (Format, Confidence, &'a [ByteRange])>,
) -> Vec<ByteOffset> {
    let whole = images.filter_map(|(format, confidence, extents)| {
        let first = extents
            .first()
            .filter(|first| first.len >= MIN_DONOR_BYTES)?;
        let is_whole = confidence >= Confidence::Reassembled;
        let length: u64 = extents.iter().map(|extent| extent.len).sum();
        (format == Format::Jpeg && is_whole).then_some((Reverse(length), first.start))
    });
    let mut whole: Vec<(Reverse<u64>, ByteOffset)> = whole.collect();
    whole.sort_unstable();
    whole.truncate(MAX_DONORS);
    whole.into_iter().map(|(_, start)| start).collect()
}

/// Leaves the longest [`MAX_LEFTOVERS`] of `runs`, in the order of the medium.
fn keep_longest(runs: &mut Vec<ByteRange>) {
    if runs.len() > MAX_LEFTOVERS {
        runs.sort_unstable_by_key(|run| (Reverse(run.len), run.start));
        runs.truncate(MAX_LEFTOVERS);
        runs.sort_unstable();
    }
}

/// Where the data of JPEGs lies in `regions` that is not `taken`. Each of them is
/// a step for the counter.
fn locate_leftovers_in_regions<V: Read + Seek>(
    regions: &[RegionPlan],
    view: &mut V,
    taken: &Spans,
    setting: ReassemblyContext<'_>,
) -> Vec<ByteRange> {
    let (mut surface, mut buffer) = (BlockMap::default(), Vec::new());
    for plan in regions {
        if setting.stage.must_stop() {
            break;
        }
        let region = LoadedRegion::load(view, plan.range, setting.unreadable, buffer);
        surface.add_window(&region.bytes, plan.range.start);
        setting.stage.step();
        buffer = region.bytes;
    }
    surface.normalize();
    locate_leftovers(&surface, taken)
}

/// Puts the PNG images together of which `broken` are the beginnings, `regions`
/// after each other. Each of both is a step for the counter. The bytes in `taken`
/// are not theirs, and those of each image are added.
fn reassemble_pngs<V: Read + Seek + Send>(
    broken: &[BrokenImage],
    regions: &[RegionPlan],
    views: &mut [V],
    taken: &mut Spans,
    setting: ReassemblyContext<'_>,
    outcome: &mut ReassemblyOutcome,
) {
    let counter = setting.stage;
    let mut workers: Vec<_> = iter::repeat_with(Scratch::new).take(views.len()).collect();
    // Allocated once at the size of the largest region: while a buffer grows, the
    // old and the new one both exist (`M-INITIAL-CAPACITY`).
    let widest = regions.iter().map(|plan| plan.range.len).max().unwrap_or(0);
    let mut buffer = Vec::with_capacity(usize::try_from(widest).unwrap_or(0));
    for plan in regions {
        if counter.must_stop() {
            break;
        }
        let region = LoadedRegion::load(&mut views[0], plan.range, setting.unreadable, buffer);
        counter.step();
        let end = region.range().end_saturating().get();
        let search = |broken: BrokenImage, taken: &Spans, scratch: &mut Scratch| {
            let limits = SearchLimits {
                search_start: region.start,
                grid: allocation_grid(setting.volumes, broken.start),
                ..SearchLimits::default()
            };
            let search = PieceSearch {
                src: &mut region.view(),
                medium_len: end,
                taken,
                limits,
                must_stop: || counter.must_stop(),
                scratch,
            };
            // A first piece that runs out of the region is not all there to
            // decode.
            search.run(broken).unwrap_or_default()
        };
        let broken = &broken[plan.images.clone()];
        let found = map_parallel(broken, &mut workers, counter, |scratch, broken| {
            let attempt = search(*broken, taken, scratch);
            counter.step();
            attempt
        });
        // Every thread started from the same bytes that are taken. A result holds
        // if it still does after those before it, and is looked for again
        // otherwise. So any number of threads gives what one would.
        for (broken, attempt) in broken.iter().zip(found) {
            // An image that the search never reached is not one it failed on.
            let Some(mut attempt) = attempt else { continue };
            outcome.attempted += 1;
            outcome.cost.merge(attempt.cost);
            let mut extents = attempt.reassembly.iter().flat_map(|found| &found.extents);
            if extents.any(|&extent| taken.overlaps(extent)) {
                attempt = search(*broken, taken, &mut workers[0]);
                outcome.cost.merge(attempt.cost);
            }
            if let Some(found) = attempt.reassembly {
                taken.extend(found.extents.iter().copied());
                outcome.whole.push(Finding::new(
                    broken.format,
                    Stage::Reassembly,
                    Confidence::Reassembled,
                    found.extents,
                ));
            }
        }
        buffer = region.bytes;
    }
}

/// What decoded of an image that could not be completed, when it is worth a
/// file.
///
/// A photograph whose end was overwritten still has its beginning on the
/// medium. When 58% of a 3072x2304 frame decodes, that is the top thirteen
/// hundred rows, enough to recognise it by.
///
/// The bytes are the medium's own, from the header to the last whole unit.
/// Nothing is appended, and what the decoder read before it noticed the break
/// is left out, since it belongs to whatever follows (`A-PROVENANCE`).
///
/// Only a JPEG is reported this way. Its decoder accounts for the frame unit by
/// unit, so it is known how much of the picture is there. The chunks of a PNG
/// are proven as well, but nothing says how many rows they hold
/// (`A-CONFIDENCE-HONEST`).
fn decoded_prefix(broken: &BrokenImage) -> Option<Finding> {
    if broken.format != Format::Jpeg || broken.decoded_fraction() < MIN_SHOWN_FRACTION {
        return None;
    }
    let length = broken
        .decoded_end
        .get()
        .checked_sub(broken.start.get())
        .filter(|length| *length > 0)?;
    Some(Finding::new(
        broken.format,
        Stage::Carve,
        Confidence::PartialOrThumbnail,
        [ByteRange::new(broken.start, length)],
    ))
}

/// The grid of the image that begins at `header`: the allocation units of the
/// volume it lies in.
///
/// A fragment begins on one of them and nowhere else. On 32 KiB clusters that
/// is an eighth of the hypotheses a 4 KiB grid needs for the same reach.
///
/// Volumes of several formats can lie over one another. A file begins where a
/// unit does, so of theirs only the grids that hold the header count, and the
/// finest of those holds every place of the others. When none does, the volume of
/// the file is not known, and the smallest cluster in ordinary use is taken,
/// counted from the header.
///
/// An image inside another file begins at any byte and tells nothing. Then it
/// is the grid of the one volume there, or that of the medium.
pub(super) fn allocation_grid(volumes: &[Volume], header: ByteOffset) -> ClusterGrid {
    let at = header.get();
    let mut grids: Vec<ClusterGrid> = volume_grids_at(volumes, header).collect();
    grids.sort_unstable();
    grids.dedup();
    match (
        grids.iter().find(|grid| grid.contains(at)),
        grids.as_slice(),
    ) {
        (Some(grid), _) => *grid,
        _ if at.is_multiple_of(SECTOR) => ClusterGrid::of_blocks(at),
        (None, [grid]) => *grid,
        _ => ClusterGrid::default(),
    }
}

/// The same with the grids of all volumes that it lies in. Any of them can have
/// written over the image since.
pub(super) fn grids_of_image(volumes: &[Volume], header: ByteOffset) -> ClusterGrids {
    ClusterGrids::new(
        allocation_grid(volumes, header),
        volume_grids_at(volumes, header),
    )
}

/// The grids of all volumes that `at` lies in, for data of which it is not known where
/// its file begins.
pub(super) fn grids_of_orphan(volumes: &[Volume], at: ByteOffset) -> ClusterGrids {
    ClusterGrids::new(ClusterGrid::default(), volume_grids_at(volumes, at))
}

/// The grids of the `volumes` that the byte `at` lies in.
fn volume_grids_at(volumes: &[Volume], at: ByteOffset) -> impl Iterator<Item = ClusterGrid> {
    let within = volumes
        .iter()
        .filter(move |volume| volume.range.contains(ByteRange::new(at, 1)));
    within.filter_map(|volume| {
        let unit = NonZero::new(volume.allocation_bytes)?;
        let start = volume.range.start.get();
        let first = start.saturating_add(volume.allocation_offset);
        (unit.get() >= SECTOR).then(|| ClusterGrid::new(unit, first))
    })
}

/// Which headers search which stretch of the medium.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RegionPlan {
    /// The stretch to hold in memory.
    range: ByteRange,
    /// Indices into the medium-ordered broken slice this region serves.
    images: Range<usize>,
}

/// Groups fragmentation points into regions, in medium order.
///
/// A region takes a header only if it holds the header's whole reach, so where
/// a region ends never shortens a search. A header whose reach is wider than a
/// region is taken alone and searched as far as the region goes.
fn plan_regions(broken: &[BrokenImage], medium_len: u64) -> Vec<RegionPlan> {
    let reach = MAX_GAP_BYTES;
    // From the header to where the search ends. The hypotheses begin at the
    // header, so a region that ended before the break point would hold none
    // that decodes.
    let needs = |candidate: &BrokenImage| {
        candidate
            .break_at
            .get()
            .max(candidate.start.get())
            .saturating_add(reach)
            .min(medium_len)
    };

    let mut plans: Vec<RegionPlan> = Vec::new();
    let mut at = 0_usize;
    while at < broken.len() {
        let start = broken[at].start.get().saturating_sub(reach);
        let limit = start.saturating_add(REGION_BYTES).min(medium_len);

        // The furthest reach is not always the last header's: one that broke
        // early can follow one that broke late.
        let mut end = at;
        let mut wanted = 0_u64;
        while end < broken.len() {
            let next = needs(&broken[end]);
            if next > limit {
                break;
            }
            wanted = wanted.max(next);
            end += 1;
        }
        // At least one, or this would never end.
        let end = end.max(at + 1);
        let wanted = wanted.max(needs(&broken[end - 1]));

        let region_end = wanted.min(limit);
        if region_end > start {
            plans.push(RegionPlan {
                range: ByteRange::new(ByteOffset::new(start), region_end - start),
                images: at..end,
            });
        }
        at = end;
    }
    plans
}

/// A stretch of the medium in memory.
struct LoadedRegion {
    start: u64,
    /// Handed on to the next region once this one is searched (`M-MEM-REUSE`).
    bytes: Vec<u8>,
}

impl LoadedRegion {
    /// Reads `range` around the `damage` the sweep recorded, reusing `bytes`.
    ///
    /// What was not read, or could not be, stays zero and gives no candidate
    /// blocks.
    fn load<V: Read + Seek>(
        view: &mut V,
        range: ByteRange,
        damage: &Spans,
        mut bytes: Vec<u8>,
    ) -> Self {
        let start = range.start.get();
        bytes.clear();
        bytes.resize(usize::try_from(range.len).unwrap_or(usize::MAX), 0);
        let bounded =
            |len: u64, most: usize| usize::try_from(len).map_or(most, |len| len.min(most));
        let (mut at, mut rest) = (start, bytes.as_mut_slice());
        while !rest.is_empty() {
            let reads = bounded(
                damage.next_covered(at) - at,
                REGION_READ_BYTES.min(rest.len()),
            );
            let (piece, behind) = rest.split_at_mut(reads);
            if read_exact_at(view, at, piece).is_err() {
                piece.fill(0);
            }
            at = at.saturating_add(reads as u64);
            let damaged = bounded(damage.next_uncovered(at) - at, behind.len());
            rest = &mut behind[damaged..];
            at = at.saturating_add(damaged as u64);
        }
        Self { start, bytes }
    }

    /// The region as a seekable source in medium coordinates.
    fn view(&self) -> RegionView<'_> {
        RegionView {
            start: self.start,
            bytes: &self.bytes,
            pos: self.start,
        }
    }

    /// The searchable range, which bounds every hypothesis over this region.
    fn range(&self) -> ByteRange {
        ByteRange::new(ByteOffset::new(self.start), self.bytes.len() as u64)
    }
}

/// A region addressed as the medium is. An offset outside it reads as the end
/// of the input, so a hypothesis that reaches out of it fails.
struct RegionView<'a> {
    start: u64,
    bytes: &'a [u8],
    pos: u64,
}

impl Read for RegionView<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(from) = self.pos.checked_sub(self.start) else {
            return Ok(0);
        };
        let from = usize::try_from(from).unwrap_or(usize::MAX);
        let Some(available) = self.bytes.len().checked_sub(from) else {
            return Ok(0);
        };
        let take = available.min(buf.len());
        if take == 0 {
            return Ok(0);
        }
        buf[..take].copy_from_slice(&self.bytes[from..from + take]);
        self.pos = self.pos.saturating_add(take as u64);
        Ok(take)
    }
}

impl Seek for RegionView<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let end = self.start.saturating_add(self.bytes.len() as u64);
        let target = match pos {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(delta) => end.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
        };
        let Some(target) = target else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before the start of the medium",
            ));
        };
        self.pos = target;
        Ok(target)
    }
}

/// Codings that the medium is read for at once. Nearly all cameras share a
/// handful, so photographs need it read one time. Programs that make tables of
/// their own for each image have as many as they made images.
const MAX_CODINGS_PER_PASS: usize = 32;

/// Most bytes of memory for what the data of a medium says (`A-BOUNDED-ALLOC`).
/// It takes a thirteenth of that data, so this is enough for 13 GB.
const MAX_INDEX_BYTES: usize = 1024 * 1024 * 1024;

/// Bytes of the medium that one thread reads for the index in one go, and most
/// bytes of memory for what they say. Only a crafted medium says as much as it
/// has bytes.
const MAX_WINDOW_BYTES: u64 = 8 * 1024 * 1024;

/// Bytes between two pieces of data that are read for nothing, because a hard
/// disk takes as long to go past them.
const MAX_READ_THROUGH_BYTES: u64 = 1024 * 1024;

const _: () = assert!((MAX_CACHED_BLOCKS * CACHE_BLOCK_BYTES) as u64 > MAX_WINDOW_BYTES);

/// How far a strand is followed out of the stretch that it begins in: further
/// than any piece of a photograph goes.
const MAX_RUN_OVERREACH_BYTES: u64 = 16 * 1024 * 1024;

/// How often photographs are put together that another one had an influence on.
const MAX_ROUNDS: usize = 4;

/// Smallest share of a photograph that is worth a file.
///
/// Less than this is a few rows at the top and grey below. The candidate is in
/// the manifest either way.
pub(super) const MIN_SHOWN_FRACTION: f64 = 0.05;

/// What the search goes by.
#[derive(Clone, Copy)]
pub(super) struct ReassemblyContext<'a> {
    pub(super) stage: &'a RunningStage<'a>,
    /// The volumes there are and were, on whose clusters the pieces begin.
    pub(super) volumes: &'a [Volume],
    /// Where the data of JPEGs lies that nobody has ([`locate_leftovers`]).
    pub(super) leftovers: &'a [ByteRange],
    /// What does not read.
    pub(super) unreadable: &'a Spans,
    /// Those of the photographs that are whole as they lie, by where they begin.
    pub(super) discontinuous: &'a HashMap<ByteOffset, ByteRange>,
    /// Where photographs begin that came back, in the order of the medium. Their headers
    /// read the data of others, and so does the one that was `given`.
    pub(super) donors: &'a [ByteOffset],
    pub(super) reference: Option<&'a HeaderDonor>,
    /// Where the last piece ends at the latest.
    pub(super) scan_end: u64,
}

/// What came of the search.
#[derive(Default)]
pub(super) struct ReassemblyOutcome {
    /// The photographs that are whole again.
    pub(super) whole: Vec<Finding>,
    /// What is sure of others.
    pub(super) partial: Vec<Finding>,
    /// Pieces of photographs whose header is gone.
    pub(super) grafts: Vec<Finding>,
    /// Where those begin that were looked at. Of any other nothing is said.
    pub(super) examined: HashSet<ByteOffset>,
    /// Where those of them begin that are whole as they lie after all.
    pub(super) contiguous: HashSet<ByteOffset>,
    /// How many were searched for.
    pub(super) attempted: u64,
    pub(super) cost: Cost,
    /// Whether the medium says more than there was memory for.
    pub(super) is_index_full: bool,
}

/// A photograph that is put together.
struct PhotographCandidate {
    start: ByteOffset,
    /// Units that all of it has.
    mcu_count: u32,
    first_piece: FirstPiece,
    /// All of it, when it is whole as it lies.
    contiguous: Option<ByteRange>,
    /// As far as it is put together.
    assembly: Assembly,
    /// What it goes on with behind what is gone of it.
    rebuilt: Option<Rebuilt>,
    /// Whether it is whole and has its bytes.
    is_settled: bool,
}

/// Photographs whose data is read with the same tables.
#[derive(Default)]
struct CodingGroup {
    /// Those that are put together, as places in the list of all.
    photographs: Vec<usize>,
    /// The headers of photographs that have it.
    donors: Vec<HeaderDonor>,
}

/// One thread of the search.
struct Worker<'a, V> {
    view: CachedView<'a, V>,
    scratch: Scratch,
}

/// Puts the photographs together of which `broken` are the beginnings.
///
/// `taken` are the bytes of which it is known what they are. Those of the
/// photographs are added. Each photograph is three steps for the counter.
pub(super) fn reassemble_photographs<V: Read + Seek + Send>(
    broken: &[BrokenImage],
    views: &mut [V],
    taken: &mut Spans,
    setting: ReassemblyContext<'_>,
) -> ReassemblyOutcome {
    let mut outcome = ReassemblyOutcome::default();
    let views = views.iter_mut();
    let mut workers: Vec<_> = views
        .map(|view| Worker {
            view: CachedView::new(view, setting.unreadable),
            scratch: Scratch::new(),
        })
        .collect();

    let (mut wanted, codings) =
        follow_first_pieces(broken, &mut workers, taken, setting, &mut outcome);
    for codings in codings.chunks(MAX_CODINGS_PER_PASS) {
        if setting.stage.must_stop() {
            break;
        }
        reassemble_codings(
            codings,
            &mut wanted,
            &mut workers,
            taken,
            setting,
            &mut outcome,
        );
    }
    // One that nobody could search for to the end is what it was.
    setting.stage.step();
    let left = wanted.iter().enumerate();
    let left = left.filter(|(_, photograph)| {
        !photograph.is_settled
            && photograph.assembly.is_whole
            && photograph.is_unclaimed(&photograph.assembly, taken)
    });
    let whole = left.map(|(which, _)| which).collect();
    let new = claim_whole(whole, &mut wanted, &mut outcome);
    taken.unite(new);
    wanted.retain(|photograph| !photograph.is_settled);
    outcome.partial = partial_findings(wanted, taken);
    // Whoever turned out to have the bytes of one has them.
    let mut grafts = mem::take(&mut outcome.grafts);
    grafts.retain(|graft| graft.extents.iter().all(|&extent| taken.insert(extent)));
    outcome.grafts = grafts;
    outcome
}

/// Where the JPEG that is whole as `image` breaks all the same ([`join::find_break`]).
/// One smaller than `floor` on its long side is not looked at.
pub(super) fn find_break<V: Read + Seek>(
    view: &mut V,
    image: ByteRange,
    volumes: &[Volume],
    floor: u32,
    scratch: &mut Scratch,
) -> Option<BrokenImage> {
    let (grids, end) = (
        grids_of_image(volumes, image.start),
        image.end_saturating().get(),
    );
    let photograph = Photograph::read(view, image.start, end, grids, scratch).ok()??;
    if !meets_min_long_side(Some(photograph.header().dimensions()), floor) {
        return None;
    }
    join::find_break(view, &photograph, end, scratch)
}

/// Follows the first piece of each photograph, and groups them by the coding of
/// their data. In both orders those come first of which the most is there, and
/// those last that are whole as they lie. Behind them come the codings that others have,
/// first the common ones: that of the header that was given and those that cameras use.
fn follow_first_pieces<V: Read + Seek + Send>(
    broken: &[BrokenImage],
    workers: &mut [Worker<'_, V>],
    taken: &Spans,
    setting: ReassemblyContext<'_>,
    outcome: &mut ReassemblyOutcome,
) -> (Vec<PhotographCandidate>, Vec<CodingGroup>) {
    let begun = map_parallel(broken, workers, setting.stage, |worker, broken| {
        let header = broken.start;
        setting.stage.step();
        let Some(photograph) = worker.read_photograph(header, setting) else {
            // Nobody searches for it either.
            setting.stage.step();
            setting.stage.step();
            return None;
        };
        let Worker { view, scratch } = worker;
        let (beginning, cost) =
            join::follow_first_piece(view, &photograph, taken, setting.scan_end, scratch);
        let mut wanted = PhotographCandidate {
            start: header,
            mcu_count: photograph.header().mcu_count(),
            assembly: Assembly {
                extents: vec![beginning.range],
                mcus: beginning.mcus,
                is_whole: false,
                certainty: f32::MAX,
                possible_continuations: None,
            },
            first_piece: beginning,
            rebuilt: None,
            contiguous: setting.discontinuous.get(&header).copied(),
            is_settled: false,
        };
        wanted.restore_contiguous_if_free(taken);
        let lender = worker.read_donor(header, setting);
        Some((wanted, photograph.header().coding_key(), lender, cost))
    });

    // Some headers have another one in them, for the same data. The outer one
    // comes first, and has all that the inner one has. But when only the
    // thumbnail of the inner one shows the picture, the outer header broke off in
    // front of that and led into it by chance.
    let mut of_data: BTreeMap<u64, (PhotographCandidate, Box<[u8]>)> = BTreeMap::new();
    let mut codings: BTreeMap<Box<[u8]>, CodingGroup> = BTreeMap::new();
    for (photograph, coding, lender, cost) in begun.into_iter().flatten().flatten() {
        let known = codings.entry(coding.clone()).or_default();
        known.donors.extend(lender);
        // One that breaks off before its first cluster ends was cut short as a file,
        // and has nowhere to go on. What decodes of it is all that is said.
        if photograph.first_piece.mcus > 0 {
            outcome.examined.insert(photograph.start);
        }
        outcome.cost.merge(cost);
        let data = photograph.start.get() + photograph.first_piece.header_len;
        let is_better = of_data.get(&data).is_none_or(|(outer, _)| {
            photograph.first_piece.matches_thumbnail && !outer.first_piece.matches_thumbnail
        });
        if is_better {
            of_data.insert(data, (photograph, coding));
        }
    }
    let mut wanted = Vec::with_capacity(of_data.len());
    for (photograph, coding) in of_data.into_values() {
        let coding = codings.entry(coding).or_default();
        coding.photographs.push(wanted.len());
        wanted.push(photograph);
    }
    let lent = map_parallel(setting.donors, workers, setting.stage, |worker, &start| {
        worker.read_donor(start, setting)
    });
    let not_found = setting
        .reference
        .cloned()
        .into_iter()
        .chain(HeaderDonor::typical());
    let scratch = &mut Scratch::new();
    for lender in lent.into_iter().flatten().flatten().chain(not_found) {
        if let Some(header) = lender.header(scratch) {
            let known = codings.entry(header.coding_key()).or_default();
            known.donors.push(lender);
        }
    }
    let codings = codings.into_values();
    let (mut codings, mut others): (Vec<_>, Vec<_>) =
        codings.partition(|coding| !coding.photographs.is_empty());
    for coding in &mut codings {
        sort_by_most_gain(&mut coding.photographs, &wanted, |which| *which);
    }
    sort_by_most_gain(&mut codings, &wanted, |coding| coding.photographs[0]);
    // A program that makes tables for each image makes them for that alone.
    let is_common = |coding: &CodingGroup| {
        (coding.donors.iter()).any(|donor| donor.start_on_medium().is_none())
    };
    others.retain(|coding| coding.donors.len() > 1 || is_common(coding));
    others.sort_by_key(|coding| Reverse((is_common(coding), coding.donors.len())));
    others.truncate(MAX_CODINGS_PER_PASS);
    codings.append(&mut others);
    (wanted, codings)
}

/// Sorts `items` by how much there is of the photograph that each stands for.
/// Those with as much stay in the order of the medium. One that is whole as it
/// lies has nothing to gain in most cases, so it comes behind all others.
fn sort_by_most_gain<T>(
    items: &mut [T],
    wanted: &[PhotographCandidate],
    which: impl Fn(&T) -> usize,
) {
    items.sort_unstable_by_key(|item| {
        let which = which(item);
        let photograph = &wanted[which];
        let units = photograph.first_piece.mcus;
        (photograph.contiguous.is_some(), Reverse(units), which)
    });
}

/// Puts together the photographs of a few `codings`, for which the medium is
/// read once.
fn reassemble_codings<V: Read + Seek + Send>(
    codings: &[CodingGroup],
    wanted: &mut [PhotographCandidate],
    workers: &mut [Worker<'_, V>],
    taken: &mut Spans,
    setting: ReassemblyContext<'_>,
    outcome: &mut ReassemblyOutcome,
) {
    let counter = setting.stage;
    let scratch = &mut Scratch::new();
    let codings = codings.iter().filter_map(|coding| {
        // Any of them has the header for the data of all.
        Some((coding.donors.first()?.header(scratch)?, coding))
    });
    let codings: Vec<(JpegHeader, &CodingGroup)> = codings.collect();
    let (index, is_full) = read_index(&codings, workers, taken, setting);
    outcome.is_index_full |= is_full;

    let of_coding = codings.iter().zip(&index);
    let mut open: Vec<(usize, &DecodableRuns)> = of_coding
        .flat_map(|((_, coding), strands)| {
            coding
                .photographs
                .iter()
                .map(move |&which| (which, strands))
        })
        .collect();
    sort_by_most_gain(&mut open, wanted, |(which, _)| *which);
    for round in 0..MAX_ROUNDS {
        let found = map_parallel(&open, workers, counter, |worker, &(which, strands)| {
            if round == 0 {
                counter.step();
            }
            let photograph = worker.read_photograph(wanted[which].start, setting)?;
            let ground = SearchArea {
                runs: strands,
                taken,
                medium_len: setting.scan_end,
            };
            let Worker { view, scratch } = worker;
            let stop = || counter.must_stop();
            Some(join::assemble(view, &photograph, ground, scratch, &stop))
        });

        let mut whole = Vec::new();
        for (&(which, _), found) in open.iter().zip(found) {
            let Some((path, cost)) = found.flatten() else {
                continue;
            };
            outcome.cost.merge(cost);
            // One that was told to stop was not searched for to the end.
            let Some(path) = path else { continue };
            outcome.attempted += u64::from(round == 0);
            let photograph = &mut wanted[which];
            photograph.assembly = path;
            photograph.restore_contiguous_if_free(taken);
            if photograph.assembly.is_whole {
                whole.push(which);
            }
        }
        let new = claim_whole(whole, wanted, outcome);
        open.retain(|(which, _)| wanted[*which].is_open_after(&new));
        taken.unite(new);
        if open.is_empty() || counter.must_stop() {
            break;
        }
    }

    let of_coding = codings.iter().enumerate();
    let mut broken: Vec<(usize, usize)> = of_coding
        .flat_map(|(of, (_, coding))| coding.photographs.iter().map(move |&which| (which, of)))
        .collect();
    sort_by_most_gain(&mut broken, wanted, |(which, _)| *which);
    let known = recover_after_gaps(broken, &index, wanted, workers, taken, setting, outcome);

    // Data that reads as that of two codings is there for each of them.
    let mut alike: BTreeMap<Box<[u8]>, (&DecodableRuns, Vec<HeaderDonor>)> = BTreeMap::new();
    for ((header, coding), strands) in codings.iter().zip(&index) {
        let (_, lenders) = alike
            .entry(header.coding_key_without_layout())
            .or_insert_with(|| (strands, Vec::new()));
        lenders.extend(coding.donors.iter().cloned());
    }
    let strays: Vec<(OrphanRun, &[HeaderDonor])> = alike
        .values()
        .flat_map(|(strands, lenders)| {
            let strays = strands.orphans(&known).into_iter();
            strays.map(|stray| (stray, &**lenders))
        })
        .collect();
    graft_orphan_runs(&strays, workers, setting, outcome);
}

/// Shows the pieces of photographs in `strays`, each with one of the headers beside it.
fn graft_orphan_runs<V: Read + Seek + Send>(
    strays: &[(OrphanRun, &[HeaderDonor])],
    workers: &mut [Worker<'_, V>],
    setting: ReassemblyContext<'_>,
    outcome: &mut ReassemblyOutcome,
) {
    let counter = setting.stage;
    let turn = Mutex::new(());
    let shown = map_parallel(strays, workers, counter, |worker, &(stray, lenders)| {
        let Worker { view, scratch } = worker;
        // The last of its pieces is looked at first.
        let Range { start, end } = stray.range.into();
        view.fetch_exclusively(&turn, start.max(end.saturating_sub(MAX_WINDOW_BYTES))..end);
        let grids = grids_of_orphan(setting.volumes, stray.range.start);
        let orphan = OrphanData {
            run: stray,
            grids: &grids,
        };
        graft::find_pieces(view, orphan, lenders, scratch, &|| counter.must_stop())
    });
    for (grafts, cost) in shown.into_iter().flatten() {
        outcome.cost.merge(cost);
        outcome.grafts.extend(grafts.into_iter().map(|graft| {
            let confidence = if graft.has_own_header {
                Confidence::Rebuilt
            } else {
                Confidence::Grafted
            };
            Finding {
                resume_points: Box::new([graft.resume_point]),
                donated_header: Some(graft.donated_header),
                ..Finding::new(Format::Jpeg, Stage::Reassembly, confidence, [graft.range])
            }
        }));
    }
}

/// Looks for what is left of the `broken` photographs behind what is gone of them,
/// each in the data of its coding, of which it has the place in the `index`.
///
/// Of two that come to the same bytes those are the ones of the photograph that they lie
/// nearest to. The other looks again. Returns what is `taken` then, with what is known of
/// all.
fn recover_after_gaps<V: Read + Seek + Send>(
    mut broken: Vec<(usize, usize)>,
    index: &[DecodableRuns],
    wanted: &mut [PhotographCandidate],
    workers: &mut [Worker<'_, V>],
    taken: &mut Spans,
    setting: ReassemblyContext<'_>,
    outcome: &mut ReassemblyOutcome,
) -> Spans {
    let counter = setting.stage;
    // What is known of the others is theirs, and of what two claim the one with the
    // surer joins has it.
    let mut surest: Vec<usize> = (0..wanted.len()).collect();
    surest.retain(|which| !wanted[*which].assembly.is_whole);
    surest.sort_by(|one, other| {
        let [one, other] = [one, other].map(|which| wanted[*which].assembly.certainty);
        other.total_cmp(&one)
    });
    let mut known = Spans::default();
    for which in surest {
        let photograph = &mut wanted[which];
        photograph.drop_claimed(taken);
        photograph.drop_claimed(&known);
        known.extend(photograph.assembly.extents.iter().copied());
    }
    let endings: Vec<ImageEnds<'_>> = index.iter().map(DecodableRuns::image_ends).collect();
    for round in 0..MAX_ROUNDS {
        let mut claimed = taken.clone();
        claimed.unite(known.clone());
        let strays = index.iter().map(|strands| strands.orphans(&claimed));
        let strays: Vec<Vec<OrphanRun>> = strays.collect();
        let found = map_parallel(&broken, workers, counter, |worker, &(which, of)| {
            if round == 0 {
                counter.step();
            }
            let wanted = &wanted[which];
            if wanted.assembly.is_whole {
                return None;
            }
            let photograph = worker.read_photograph(wanted.start, setting)?;
            let Worker { view, scratch } = worker;
            let leftovers = Leftovers {
                image_ends: &endings[of],
                orphans: &strays[of],
                taken: &claimed,
            };
            let first_piece = &wanted.assembly.extents;
            Some(rebuild::find_remaining_parts(
                view,
                &photograph,
                first_piece,
                leftovers,
                scratch,
            ))
        });
        let mut all = Vec::new();
        for (&(which, _), found) in broken.iter().zip(found) {
            let Some((rebuilt, cost)) = found.flatten() else {
                continue;
            };
            outcome.cost.merge(cost);
            all.extend(rebuilt.map(|rebuilt| (which, rebuilt)));
        }
        all.sort_by_key(|(which, rebuilt)| (rebuilt.gap_len, *which));
        let (mut new, mut refused) = (Spans::default(), HashSet::new());
        for (which, rebuilt) in all {
            if rebuilt.parts.iter().any(|part| new.overlaps(part.range)) {
                refused.insert(which);
            } else {
                new.extend(rebuilt.parts.iter().map(|part| part.range));
                wanted[which].rebuilt = Some(rebuilt);
            }
        }
        taken.unite(new);
        broken.retain(|(which, _)| refused.contains(which));
        if broken.is_empty() || counter.must_stop() {
            break;
        }
    }
    known.unite(taken.clone());
    known
}

impl PhotographCandidate {
    /// Lets one that is whole as it lies be that when nothing better came of it,
    /// unless some of it is `taken` by now.
    fn restore_contiguous_if_free(&mut self, taken: &Spans) {
        let Some(image) = self.contiguous.filter(|_| !self.assembly.is_whole) else {
            return;
        };
        let path = Assembly {
            extents: vec![image],
            mcus: self.mcu_count,
            is_whole: true,
            // It would not be here if nothing spoke against it.
            certainty: f32::MIN,
            possible_continuations: None,
        };
        if self.is_unclaimed(&path, taken) {
            self.assembly = path;
        }
    }

    /// Whether nobody has any of the bytes that `path` gives it.
    fn is_unclaimed(&self, path: &Assembly, taken: &Spans) -> bool {
        unclaimed_prefix(&path.extents, self.first_piece.header_len, taken) == path.extents
    }

    /// Leaves it what nobody has of the pieces that were put together, up to the
    /// first byte that is `taken`.
    fn drop_claimed(&mut self, taken: &Spans) {
        let length = |extents: &[ByteRange]| extents.iter().map(|extent| extent.len).sum::<u64>();
        let free = unclaimed_prefix(&self.assembly.extents, self.first_piece.header_len, taken);
        let (left, held) = (length(&free), length(&self.assembly.extents));
        if left == held {
            return;
        }
        let units = u128::from(self.assembly.mcus) * u128::from(left) / u128::from(held);
        self.assembly.mcus = u32::try_from(units).unwrap_or(self.assembly.mcus);
        self.assembly.extents = free;
        // These were found behind all of it.
        self.assembly.possible_continuations = None;
        self.rebuilt = None;
    }

    /// Whether it can turn out otherwise now that `new` bytes have an owner: some of
    /// its own, or one of two places between which it could not choose.
    fn is_open_after(&self, new: &Spans) -> bool {
        let Assembly {
            extents,
            possible_continuations,
            ..
        } = &self.assembly;
        let mut places = possible_continuations.iter().flatten();
        let has_changed = extents.iter().any(|&extent| new.overlaps(extent))
            || places.any(|place| new.contains(place.get()));
        !self.is_settled && has_changed
    }
}

/// Gives the photographs that are `whole` their bytes, and returns these. The one
/// with the surest joins comes first, and one that has bytes of those before it
/// stays as it is.
fn claim_whole(
    mut whole: Vec<usize>,
    wanted: &mut [PhotographCandidate],
    outcome: &mut ReassemblyOutcome,
) -> Spans {
    whole.sort_by(|&one, &other| {
        let [a, b] = [one, other].map(|which| wanted[which].assembly.certainty);
        b.total_cmp(&a).then(one.cmp(&other))
    });
    let mut new = Spans::default();
    for which in whole {
        let photograph = &mut wanted[which];
        let extents = &photograph.assembly.extents;
        if extents.iter().any(|&extent| new.overlaps(extent)) {
            continue;
        }
        new.extend(extents.iter().copied());
        photograph.is_settled = true;
        if extents.len() == 1 && photograph.contiguous.is_some() {
            outcome.contiguous.insert(photograph.start);
            continue;
        }
        // One in a single piece did not read the first time.
        let (stage, confidence) = if extents.len() == 1 {
            (Stage::Carve, Confidence::ContiguousCarve)
        } else {
            (Stage::Reassembly, Confidence::Reassembled)
        };
        let whole = Finding::new(Format::Jpeg, stage, confidence, extents.clone());
        outcome.whole.push(whole);
    }
    new
}

/// What is sure of photographs that are not whole, up to the first byte that is
/// `taken`. Of two that come to the same bytes the one with the surer joins has
/// them.
fn partial_findings(mut wanted: Vec<PhotographCandidate>, taken: &mut Spans) -> Vec<Finding> {
    // The sort is stable, so those that are as sure stay in the order of the medium.
    wanted.sort_by(|one, other| other.assembly.certainty.total_cmp(&one.assembly.certainty));
    let mut parts = Vec::new();
    for mut photograph in wanted {
        photograph.drop_claimed(taken);
        let PhotographCandidate {
            mcu_count: total,
            assembly: path,
            rebuilt,
            ..
        } = photograph;
        let mut extents = path.extents;
        let behind = rebuilt.iter().flat_map(|rebuilt| &rebuilt.parts);
        let behind: f64 = behind.map(|part| f64::from(part.mcus)).sum();
        let there = f64::from(path.mcus) + behind;
        if there < MIN_SHOWN_FRACTION * f64::from(total) || extents.is_empty() {
            continue;
        }
        taken.extend(extents.iter().copied());
        let (stage, confidence) = match rebuilt {
            Some(_) => (Stage::Reassembly, Confidence::Rebuilt),
            None if extents.len() > 1 => (Stage::Reassembly, Confidence::PartialOrThumbnail),
            None => (Stage::Carve, Confidence::PartialOrThumbnail),
        };
        let mut rests = Vec::new();
        if let Some(Rebuilt {
            first_piece_len: beginning,
            parts,
            ..
        }) = &rebuilt
        {
            extents = truncate_extents(&extents, *beginning);
            for part in parts {
                let extent = u32::try_from(extents.len()).unwrap_or(u32::MAX);
                extents.push(part.range);
                rests.push(ResumePoint {
                    extent,
                    ..part.resume_point
                });
            }
        }
        parts.push(Finding {
            possible_continuations: path.possible_continuations,
            resume_points: rests.into(),
            ..Finding::new(Format::Jpeg, stage, confidence, extents)
        });
    }
    parts
}

/// What nobody has of the pieces of a photograph, up to the first byte that is
/// `taken`. The first `header_len` bytes are its own.
fn unclaimed_prefix(extents: &[ByteRange], header_len: u64, taken: &Spans) -> Vec<ByteRange> {
    let mut data = extents.to_vec();
    if let Some(first) = data.first_mut() {
        let start = first.start.get().saturating_add(header_len);
        let len = first.len.saturating_sub(header_len);
        *first = ByteRange::new(ByteOffset::new(start), len);
    }
    let mut free = taken.uncovered_prefix(&data);
    if let Some(first) = free.first_mut() {
        *first = ByteRange::new(extents[0].start, first.len + header_len);
    }
    free
}

/// Where a photograph that begins at `start` ends at the latest.
fn max_photograph_end(start: ByteOffset, end: u64) -> u64 {
    end.min(start.get().saturating_add(MAX_IMAGE_BYTES))
}

impl<V: Read + Seek> Worker<'_, V> {
    /// The photograph at `start`, when it reads up to its data and there is a
    /// decoder for that.
    fn read_photograph(
        &mut self,
        start: ByteOffset,
        setting: ReassemblyContext<'_>,
    ) -> Option<Photograph> {
        let Self { view, scratch } = self;
        let (limit, grids) = (
            max_photograph_end(start, setting.scan_end),
            grids_of_image(setting.volumes, start),
        );
        Photograph::read(view, start, limit, grids, scratch).ok()?
    }

    /// The header of the photograph at `start`, for the data of others.
    fn read_donor(
        &mut self,
        start: ByteOffset,
        setting: ReassemblyContext<'_>,
    ) -> Option<HeaderDonor> {
        let Self { view, scratch } = self;
        HeaderDonor::read(
            view,
            start,
            max_photograph_end(start, setting.scan_end),
            scratch,
        )
        .ok()?
    }
}

/// What the data says that is left, read as that of each of the `codings`, and
/// whether there was more than fits in memory. Of one that no photograph is put
/// together for it is only where its data lies.
fn read_index<V: Read + Seek + Send>(
    codings: &[(JpegHeader, &CodingGroup)],
    workers: &mut [Worker<'_, V>],
    taken: &Spans,
    setting: ReassemblyContext<'_>,
) -> (Vec<DecodableRuns>, bool) {
    /// Stretches that each thread reads before what they said is counted.
    const AT_ONCE: usize = 8;

    let memory = |strands: &[DecodableRuns]| {
        strands
            .iter()
            .map(DecodableRuns::memory_bytes)
            .sum::<usize>()
    };
    let counter = setting.stage;
    let left = setting.leftovers.iter();
    let stretches = plan_read_windows(left.flat_map(|&run| taken.gaps_in(run)));
    let mut index: Vec<DecodableRuns> = codings.iter().map(|_| DecodableRuns::default()).collect();
    let mut held = 0;
    let turn = Mutex::new(());
    for stretches in stretches.chunks(AT_ONCE * workers.len().max(1)) {
        let read = map_parallel(stretches, workers, counter, |worker, stretch| {
            let Worker { view, scratch } = worker;
            view.fetch_exclusively(&turn, stretch.range.clone());
            let mut said: Vec<DecodableRuns> = Vec::with_capacity(codings.len());
            for (header, coding) in codings {
                let room = MAX_WINDOW_BYTES.saturating_sub(memory(&said) as u64);
                let mut strands = DecodableRuns::default();
                for run in &stretch.runs {
                    if counter.must_stop() || strands.memory_bytes() as u64 >= room {
                        break;
                    }
                    let limit = taken.next_covered(run.start).min(setting.scan_end);
                    let limit = limit.min(run.end.saturating_add(MAX_RUN_OVERREACH_BYTES));
                    // What lies before a place that does not read is kept.
                    let source = ScanSource {
                        src: view,
                        header,
                        limit,
                        scratch,
                    };
                    let _ = strands.read(source, run.clone());
                }
                if coding.photographs.is_empty() {
                    strands.keep_only_ranges();
                }
                strands.shrink_to_fit();
                said.push(strands);
            }
            said
        });
        // In the order of the medium, so that chance has no part in what is left
        // out.
        for said in read.into_iter().flatten() {
            held += memory(&said);
            if held > MAX_INDEX_BYTES {
                return (index, true);
            }
            for (all, more) in index.iter_mut().zip(said) {
                all.append(more);
            }
        }
    }
    (index, false)
}

/// A part of the medium that is read in one go.
#[derive(Debug, PartialEq, Eq)]
struct ReadWindow {
    range: Range<u64>,
    /// The leftovers in it.
    runs: Vec<Range<u64>>,
}

/// Divides `runs`, which are in the order of the medium, into stretches.
fn plan_read_windows(runs: impl Iterator<Item = Range<u64>>) -> Vec<ReadWindow> {
    let mut stretches: Vec<ReadWindow> = Vec::new();
    for Range { mut start, end } in runs {
        while start < end {
            let last = stretches.last_mut().filter(|last| {
                let is_near = start - last.range.end <= MAX_READ_THROUGH_BYTES;
                is_near && start - last.range.start < MAX_WINDOW_BYTES
            });
            let from = last.as_ref().map_or(start, |last| last.range.start);
            let until = end.min(from.saturating_add(MAX_WINDOW_BYTES));
            let run = start..until;
            if let Some(last) = last {
                last.runs.push(run);
                last.range.end = until;
            } else {
                stretches.push(ReadWindow {
                    range: run.clone(),
                    runs: Vec::from([run]),
                });
            }
            start = until;
        }
    }
    stretches
}

/// Where the pieces of photographs can lie that nobody has: the blocks of the
/// `surface` that hold the data of a JPEG and are not `taken`, with those next to
/// them.
///
/// The clusters of a volume need not begin where the blocks do, so the first
/// block of a piece and the last one can be half another file's. A flat part of a
/// picture does not look like the data of one, and neither does its end.
pub(super) fn locate_leftovers(surface: &BlockMap, taken: &Spans) -> Vec<ByteRange> {
    const BLOCK: u64 = BLOCK_BYTES as u64;
    /// Bytes between two pieces that pass for a flat part of one.
    const FLAT: u64 = 16 * BLOCK;

    let is_blank = |gap: Range<u64>| {
        let is_before = |run: &ByteRange| run.end_saturating().get() <= gap.start;
        let next = surface.blank.partition_point(is_before);
        let next = surface.blank.get(next);
        next.is_some_and(|run| run.start.get() < gap.end)
    };
    let free = surface.jpeg.iter().flat_map(|&run| taken.gaps_in(run));
    let mut runs: Vec<Range<u64>> = Vec::new();
    // What is left of a block that somebody has a part of is seldom a piece.
    for free in free.filter(|run| run.end - run.start >= BLOCK) {
        match runs.last_mut() {
            Some(last) if free.start - last.end <= FLAT && !is_blank(last.end..free.start) => {
                last.end = free.end;
            }
            _ => runs.push(free),
        }
    }
    let mut end = 0;
    let runs = runs.into_iter().map(|run| {
        let start = run.start.saturating_sub(BLOCK).max(end);
        end = run.end.saturating_add(BLOCK);
        start..end
    });
    runs.flat_map(|run| taken.gaps_in(run))
        .map(range_of)
        .collect()
}

/// `run` as a range of the medium.
pub(super) fn range_of(run: Range<u64>) -> ByteRange {
    ByteRange::new(ByteOffset::new(run.start), run.end - run.start)
}

#[cfg(test)]
#[expect(
    clippy::single_range_in_vec_init,
    reason = "a list of runs can have one, and none of them means its numbers"
)]
mod tests {
    use std::num::NonZero;
    use std::ops::Range;

    use super::{
        Assembly, FirstPiece, MAX_READ_THROUGH_BYTES, MAX_WINDOW_BYTES, PhotographCandidate,
        REGION_BYTES, Rebuilt, ResumePoint, allocation_grid, locate_leftovers, partial_findings,
        plan_read_windows, plan_regions, range_of, sort_by_most_gain, unclaimed_prefix,
    };
    use crate::carve::png::MAX_GAP_BYTES;
    use crate::carve::rebuild::Part;
    use crate::carve::{BLOCK_BYTES, BlockMap, BrokenImage, ClusterGrid};
    use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Format, Spans, Stage};
    use crate::fs::{FsKind, Origin, Volume};

    /// A volume of 64 MiB at sector `first`, with units of `unit` bytes that
    /// begin `behind` its start.
    fn volume(first: u64, unit: u64, behind: u64) -> Volume {
        Volume {
            kind: FsKind::Fat32,
            origin: Origin::Residual,
            range: ByteRange::new(ByteOffset::new(first * 512), 64 << 20),
            allocation_bytes: unit,
            allocation_offset: behind,
            formatted: None,
        }
    }

    #[test]
    fn the_grid_is_that_of_the_volume_the_header_lies_in() {
        const KIB: u64 = 1024;
        let (old, new) = (volume(63, 32 * KIB, 0), volume(0, 4 * KIB, 0));
        let tables = volume(63, 32 * KIB, 7 * 512);
        let sector = |sector: u64| sector * 512;
        // The volumes, the header, and the unit and the origin of the grid.
        let cases: [(&[Volume], u64, u64, u64); 13] = [
            (&[], 40 * KIB, 4 * KIB, 0),
            (&[], sector(63), 4 * KIB, 3584),
            // Inside a document, which tells nothing.
            (&[], 40 * KIB + 100, 4 * KIB, 0),
            (&[old], sector(63 + 64), 32 * KIB, sector(63)),
            (&[old], sector(63 + 64) + 100, 32 * KIB, sector(63)),
            (&[tables], sector(63 + 7 + 64), 32 * KIB, sector(6)),
            // In front of the volume and behind it.
            (&[old], sector(62), 4 * KIB, 3072),
            (&[old], 65 << 20, 4 * KIB, 0),
            // One format over another: the one whose file this can be.
            (&[new, old], sector(63 + 64), 32 * KIB, sector(63)),
            (&[new, old], 40 * KIB, 4 * KIB, 0),
            // The only one there is not the one whose file this is.
            (&[new], sector(63 + 64), 4 * KIB, 3584),
            (&[volume(0, 32 * KIB, 0), new], 64 * KIB, 4 * KIB, 0),
            (&[volume(0, KIB, 0)], 3 * KIB, KIB, 0),
        ];
        for (volumes, header, unit, origin) in cases {
            let grid = allocation_grid(volumes, ByteOffset::new(header));
            let expected = NonZero::new(unit).map(|unit| ClusterGrid::new(unit, origin));
            assert_eq!(Some(grid), expected, "{header} in {volumes:?}");
        }

        let unusable = allocation_grid(&[volume(0, 0, 0)], ByteOffset::new(40 * KIB));
        assert_eq!(unusable.cluster_bytes(), 4 * KIB);
        let either = allocation_grid(&[new, old], ByteOffset::new(40 * KIB + 100));
        assert_eq!(
            either.cluster_bytes(),
            4 * KIB,
            "the finer one when both could be"
        );
    }

    fn broken_at(offset: u64) -> BrokenImage {
        BrokenImage {
            start: ByteOffset::new(offset),
            break_at: ByteOffset::new(offset + 4096),
            format: Format::Jpeg,
            declared_size: Some((1600, 1200)),
            decoded_mcus: 100,
            required_mcus: 300,
            decoded_end: ByteOffset::new(offset + 4000),
        }
    }

    #[test]
    fn clustered_headers_are_read_once_instead_of_once_each() {
        // Measured: 203 fragmentation points inside eight megabytes. A region
        // for each would read the same bytes 203 times.
        let medium = 1 << 40;
        let base = 100 * 1024 * 1024;
        let broken: Vec<_> = (0..203)
            .map(|index| broken_at(base + index * 40 * 1024))
            .collect();

        let plans = plan_regions(&broken, medium);

        assert_eq!(
            plans.len(),
            1,
            "one cluster is one sequential read: {plans:?}"
        );
        assert_eq!(plans[0].images, 0..203, "and it serves every header");
        let read: u64 = plans.iter().map(|plan| plan.range.len).sum();
        let separate = broken.len() as u64 * 2 * MAX_GAP_BYTES;
        assert!(
            read * 50 < separate,
            "merging must collapse the work, not restate it: {read} vs {separate}"
        );
    }

    #[test]
    fn every_header_gets_its_whole_reach_either_side() {
        // A header can search as far in its region as it could on the medium.
        let medium = 1 << 40;
        let broken: Vec<_> = (0..40)
            .map(|index| broken_at(1_000_000_000 + index * 7 * 1024 * 1024))
            .collect();

        for plan in plan_regions(&broken, medium) {
            let (from, to) = (plan.range.start.get(), plan.range.end_saturating().get());
            for header in &broken[plan.images.clone()] {
                let at = header.start.get();
                assert!(
                    at.saturating_sub(MAX_GAP_BYTES) >= from || from == 0,
                    "a header cannot search behind the region it was put in"
                );
                assert!(
                    at.saturating_add(MAX_GAP_BYTES).min(medium) <= to,
                    "a header cannot search ahead of the region it was put in"
                );
            }
        }
    }

    #[test]
    fn a_region_holds_the_first_fragment_of_every_header_it_takes() {
        // The hypotheses begin at the header, so the region must hold it and
        // the break point both.
        let medium = 1 << 40;
        let base = 2_000_000_000;
        // Break points out of step with the headers: one that broke far follows
        // ones that broke near.
        let broken: Vec<_> = (0..60)
            .map(|index| BrokenImage {
                start: ByteOffset::new(base + index * 2 * 1024 * 1024),
                break_at: ByteOffset::new(
                    base + index * 2 * 1024 * 1024
                        + if index % 7 == 0 { 90 } else { 3 } * 1024 * 1024,
                ),
                format: Format::Jpeg,
                declared_size: Some((1600, 1200)),
                decoded_mcus: 100,
                required_mcus: 300,
                decoded_end: ByteOffset::new(base + index * 2 * 1024 * 1024),
            })
            .collect();

        for plan in plan_regions(&broken, medium) {
            let to = plan.range.end_saturating().get();
            for candidate in &broken[plan.images.clone()] {
                assert!(
                    candidate.break_at.get() <= to,
                    "the region ends at {to}, before the break at {:?}",
                    candidate.break_at
                );
            }
        }
    }

    #[test]
    fn headers_further_apart_than_a_region_stay_separate() {
        let medium = 1 << 40;
        let far = 8 * REGION_BYTES;
        let plans = plan_regions(&[broken_at(far), broken_at(far * 4)], medium);
        assert_eq!(plans.len(), 2, "{plans:?}");
        assert!(
            plans[0].range.end_saturating().get() <= plans[1].range.start.get(),
            "regions come out in medium order: {plans:?}"
        );
    }

    #[test]
    fn the_medium_is_read_at_most_twice_over() {
        // Regions overlap, which gives every header its reach. What is
        // guaranteed is by how much.
        let medium = 1 << 40;
        let broken: Vec<_> = (0..500)
            .map(|index| broken_at(1_000_000 + index * 3 * 1024 * 1024))
            .collect();

        let plans = plan_regions(&broken, medium);
        let read: u64 = plans.iter().map(|plan| plan.range.len).sum();
        let spanned = plans
            .last()
            .map(|last| last.range.end_saturating().get())
            .unwrap_or_default()
            - plans[0].range.start.get();

        assert!(
            read <= spanned * 2,
            "reading {read} of a {spanned}-byte span is more than twice over"
        );
        for pair in plans.windows(2) {
            assert!(
                pair[0].range.start.get() < pair[1].range.start.get(),
                "regions must advance: {pair:?}"
            );
        }
    }

    #[test]
    fn a_region_never_runs_past_the_medium() {
        let medium = 32 * 1024 * 1024;
        for plan in plan_regions(&[broken_at(medium - 4096)], medium) {
            assert!(
                plan.range.end_saturating().get() <= medium,
                "a read past the end is a read that fails: {plan:?}"
            );
        }
    }

    #[test]
    fn every_header_belongs_to_exactly_one_region() {
        let medium = 1 << 40;
        let broken: Vec<_> = (0..137)
            .map(|index| broken_at(500_000 + index * 11 * 1024 * 1024))
            .collect();

        let plans = plan_regions(&broken, medium);
        let covered: Vec<usize> = plans.iter().flat_map(|plan| plan.images.clone()).collect();
        assert_eq!(
            covered,
            (0..broken.len()).collect::<Vec<_>>(),
            "every header is searched, once"
        );
    }

    const BLOCK: u64 = BLOCK_BYTES as u64;

    /// Runs of blocks, given by the first and the one behind the last.
    fn blocks(runs: &[Range<u64>]) -> Vec<ByteRange> {
        let runs = runs.iter();
        runs.map(|run| range_of(run.start * BLOCK..run.end * BLOCK))
            .collect()
    }

    #[test]
    fn a_medium_is_read_in_stretches_that_leave_nothing_out() {
        let runs = [
            0..10,
            // As near as a disk goes past, and a little further.
            10 + MAX_READ_THROUGH_BYTES..20 + MAX_READ_THROUGH_BYTES,
            21 + 2 * MAX_READ_THROUGH_BYTES..3 * MAX_WINDOW_BYTES,
        ];
        let divided = plan_read_windows(runs.iter().cloned());
        for stretch in &divided {
            let Range { start, end } = stretch.range;
            assert!(end - start <= MAX_WINDOW_BYTES, "{stretch:?}");
            assert_eq!(Some(start), stretch.runs.first().map(|run| run.start));
            assert_eq!(Some(end), stretch.runs.last().map(|run| run.end));
        }
        assert_eq!(divided[0].runs, runs[..2]);
        let read: Spans = divided
            .into_iter()
            .flat_map(|stretch| stretch.runs)
            .map(range_of)
            .collect();
        assert_eq!(read, runs.into_iter().map(range_of).collect());
        assert_eq!(plan_read_windows(std::iter::empty()), []);
    }

    /// The clusters of a file need not begin where the blocks do, and a flat part
    /// of a picture does not look like one.
    #[test]
    fn what_is_left_reaches_into_the_blocks_beside_it() {
        let surface = |jpeg: &[Range<u64>], blank: &[Range<u64>]| {
            let mut surface = BlockMap::default();
            (surface.jpeg, surface.blank) = (blocks(jpeg), blocks(blank));
            surface
        };
        let nobody = Spans::default();
        let left = |surface: &BlockMap| locate_leftovers(surface, &nobody);

        assert_eq!(left(&surface(&[10..12], &[])), blocks(&[9..13]));
        assert_eq!(
            left(&surface(&[0..2], &[])),
            blocks(&[0..3]),
            "nothing is in front"
        );
        assert_eq!(
            left(&surface(&[10..12, 28..30], &[])),
            blocks(&[9..31]),
            "a flat part"
        );
        assert_eq!(
            left(&surface(&[10..12, 29..30], &[])),
            blocks(&[9..13, 28..31])
        );
        assert_eq!(
            left(&surface(&[10..12, 28..30], &[15..16])),
            blocks(&[9..13, 27..31])
        );

        // What somebody has is not left, nor what remains of a block they have a
        // part of.
        let taken: Spans = [range_of(11 * BLOCK..12 * BLOCK + 100)]
            .into_iter()
            .collect();
        let mostly = surface(&[10..13], &[]);
        assert_eq!(locate_leftovers(&mostly, &taken), blocks(&[9..11]));
    }

    /// A photograph of 1,000 units of which the search has put these `pieces`
    /// together, with so many `units` in them.
    fn left(pieces: &[Range<u64>], units: u32, weakest: f32) -> PhotographCandidate {
        let extents = blocks(pieces);
        let header = extents[0].start;
        PhotographCandidate {
            start: header,
            mcu_count: 1000,
            first_piece: FirstPiece {
                range: extents[0],
                header_len: 100,
                mcus: units,
                matches_thumbnail: true,
            },
            assembly: Assembly {
                extents,
                mcus: units,
                is_whole: false,
                certainty: weakest,
                possible_continuations: Some([80, 90].map(|block| ByteOffset::new(block * BLOCK))),
            },
            rebuilt: None,
            contiguous: None,
            is_settled: false,
        }
    }

    /// Whoever has most of a photograph gains most by the rest of it. One that is
    /// whole as it lies has all there is in most cases.
    #[test]
    fn those_with_most_to_gain_are_searched_for_first() {
        let mut wanted = [(300, 0), (500, 10), (1000, 20), (500, 30)]
            .map(|(units, start)| left(&[start..start + 4], units, f32::MAX));
        wanted[2].contiguous = Some(wanted[2].assembly.extents[0]);
        let mut order = [0, 1, 2, 3];
        sort_by_most_gain(&mut order, &wanted, |which| *which);
        assert_eq!(order, [1, 3, 0, 2]);
    }

    /// Another photograph that became whole says something new of one that went on
    /// into its bytes, and of one that could not choose between them and others.
    #[test]
    fn a_photograph_is_looked_at_again_when_what_it_went_by_has_an_owner() {
        let mut photograph = left(&[10..14, 40..44], 500, 31.0);
        let is_open = |photograph: &PhotographCandidate, new: Range<u64>| {
            photograph.is_open_after(&blocks(&[new]).into_iter().collect())
        };
        assert!(is_open(&photograph, 43..50));
        assert!(is_open(&photograph, 80..81), "one of the two places");
        assert!(is_open(&photograph, 85..95), "the other");
        assert!(!is_open(&photograph, 14..40), "nothing that it went by");
        assert!(!is_open(&photograph, 81..90));
        photograph.is_settled = true;
        assert!(!is_open(&photograph, 43..50));
    }

    /// Two photographs that are not whole can come to the same bytes. The one
    /// whose joins are surer has them, and the other ends in front of them. So it
    /// no longer says where it may go on behind them.
    #[test]
    fn a_part_has_no_byte_of_one_that_is_surer() {
        let doubtful = left(&[10..14, 40..44], 500, 31.0);
        let sure = left(&[20..24, 40..46], 600, 90.0);
        let taken = &mut Spans::default();
        let parts = partial_findings(Vec::from([doubtful, sure]), taken);
        let of = |part: &Finding| {
            (
                part.extents.to_vec(),
                part.stage,
                part.possible_continuations.is_some(),
            )
        };
        let parts: Vec<_> = parts.iter().map(of).collect();
        assert_eq!(
            parts,
            [
                (blocks(&[20..24, 40..46]), Stage::Reassembly, true),
                (blocks(&[10..14]), Stage::Carve, false),
            ]
        );
        assert_eq!(
            *taken,
            blocks(&[10..14, 20..24, 40..46]).into_iter().collect()
        );
    }

    /// Less than a twentieth of a picture is a few rows and grey below.
    #[test]
    fn a_part_that_shows_next_to_nothing_is_none() {
        let count = |units, taken: &[Range<u64>]| {
            let taken = &mut blocks(taken).into_iter().collect();
            partial_findings(Vec::from([left(&[10..20], units, f32::MAX)]), taken).len()
        };
        assert_eq!(count(50, &[]), 1);
        assert_eq!(count(49, &[]), 0);
        // What is left of it counts, and not what the search came to.
        assert_eq!(count(100, &[15..30]), 1);
        assert_eq!(count(100, &[14..30]), 0);
    }

    /// What lies behind a hole was found by where the beginning ends. So it is reported
    /// behind that, and not at all when somebody else has some of the beginning.
    #[test]
    fn what_was_found_by_a_beginning_goes_with_it() {
        let parts = |units, taken: &[Range<u64>]| {
            let part = |run: Range<u64>, unit, units| Part {
                range: blocks(&[run])[0],
                resume_point: ResumePoint {
                    extent: 0,
                    mcu_index: unit,
                    skipped_bits: 3,
                    dc_values: [7, 0, 0, 0],
                },
                mcus: units,
            };
            let rebuilt = Rebuilt {
                first_piece_len: 6 * BLOCK,
                gap_len: 18 * BLOCK,
                parts: [part(40..44, 600, 10), part(60..70, 980, 20)].into(),
            };
            let photograph = PhotographCandidate {
                rebuilt: Some(rebuilt),
                ..left(&[10..14, 20..24], units, 31.0)
            };
            partial_findings(
                Vec::from([photograph]),
                &mut blocks(taken).into_iter().collect(),
            )
        };
        let [part] = &*parts(20, &[]) else {
            panic!("50 units of 1,000 are enough");
        };
        assert_eq!(*part.extents, blocks(&[10..14, 20..22, 40..44, 60..70]));
        assert_eq!(part.confidence, Confidence::Rebuilt);
        let rests = part.resume_points.iter();
        let rests = rests.map(|rest| (rest.extent, rest.mcu_index, rest.skipped_bits));
        assert_eq!(rests.collect::<Vec<_>>(), [(2, 600, 3), (3, 980, 3)]);
        assert_eq!(parts(19, &[]), []);

        let [part] = &*parts(500, &[22..30]) else {
            panic!("the beginning is there");
        };
        assert_eq!(*part.extents, blocks(&[10..14, 20..22]));
        assert_eq!(part.confidence, Confidence::PartialOrThumbnail);
        assert_eq!(*part.resume_points, []);
    }

    #[test]
    fn a_part_ends_where_somebody_else_has_the_next_byte() {
        let pieces = blocks(&[10..12, 20..24]);
        let taken = |run: Range<u64>| -> Spans { blocks(&[run]).into_iter().collect() };
        assert_eq!(unclaimed_prefix(&pieces, 100, &Spans::default()), pieces);
        assert_eq!(
            unclaimed_prefix(&pieces, 100, &taken(22..23)),
            blocks(&[10..12, 20..22])
        );
        // The thumbnail in the header can have been found by itself.
        let thumbnail: Spans = [range_of(10 * BLOCK + 20..10 * BLOCK + 80)]
            .into_iter()
            .collect();
        assert_eq!(unclaimed_prefix(&pieces, 100, &thumbnail), pieces);
        assert_eq!(unclaimed_prefix(&pieces, 100, &taken(10..11)), []);
    }
}
