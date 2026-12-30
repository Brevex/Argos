use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::mem;
use std::num::NonZero;
use std::ops::Range;
use std::sync::Mutex;

use super::inventory::Inventory;
use super::{
    CACHE_BLOCK_BYTES, CachedView, MAX_CACHED_BLOCKS, ReassemblyInput, RunningStage, SECTOR, Scan,
    StageBound, map_parallel, read_exact_at,
};
use crate::carve::entropy::{JpegHeader, ScanSource};
use crate::carve::graft::{self, Graft, HeaderDonor, OrphanData};
use crate::carve::join::{self, Assembly, FirstPiece, Photograph, SearchArea};
use crate::carve::png::{Attempt, MAX_GAP_BYTES, PieceSearch, Reassembly, SearchLimits};
use crate::carve::rebuild::{self, Leftovers, Rebuilt};
use crate::carve::runs::{DecodableRuns, ImageEnds, OrphanRun};
use crate::carve::{
    BLOCK_BYTES, BlockMap, BrokenImage, ClusterGrid, ClusterGrids, Cost, MAX_IMAGE_BYTES, Scratch,
};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Finding, Format, ResumePoint, Spans, Stage,
    meets_min_long_side, total_len, truncate_extents,
};
use crate::fs::Volume;
use crate::manifest::{Ceiling, Manifest};

const REGION_BYTES: u64 = 4 * MAX_GAP_BYTES;
const REGION_READ_BYTES: usize = 4 * 1024 * 1024;
const MAX_LEFTOVERS: usize = 1 << 18;
const MAX_DONORS: usize = 1 << 12;
const MIN_DONOR_BYTES: u64 = 64 * 1024;
const MAX_CODINGS_PER_PASS: usize = 32;
const MAX_INDEX_BYTES: usize = 1024 * 1024 * 1024;
const MAX_WINDOW_BYTES: u64 = 8 * 1024 * 1024;
const MAX_READ_THROUGH_BYTES: u64 = 1024 * 1024;
const MAX_RUN_OVERREACH_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ROUNDS: usize = 4;
const MIN_SHOWN_FRACTION: f64 = 0.05;
const _: () = assert!((MAX_CACHED_BLOCKS * CACHE_BLOCK_BYTES) as u64 > MAX_WINDOW_BYTES);

type RecoveredImage<'a> = (Format, Confidence, &'a [ByteRange]);

#[derive(Clone, Copy)]
struct ReassemblyContext<'a> {
    stage: &'a RunningStage<'a>,
    volumes: &'a [Volume],
    leftovers: &'a [ByteRange],
    unreadable: &'a Spans,
    input: &'a ReassemblyInput,
    reference: Option<&'a HeaderDonor>,
    scan_end: u64,
}

#[derive(Default)]
struct ReassemblyOutcome {
    taken: Spans,
    whole: Vec<Finding>,
    partial: Vec<Finding>,
    grafts: Vec<Finding>,
    examined: HashSet<ByteOffset>,
    contiguous: HashSet<ByteOffset>,
    attempted: u64,
    cost: Cost,
    is_index_full: bool,
}

impl<V: Read + Seek + Send> Scan<'_, V> {
    pub(super) fn resume_from_manifest(&mut self, earlier: Manifest) -> ReassemblyInput {
        let images = || {
            let images = earlier.artifacts.iter();
            images.map(|image| (image.format, image.confidence, &*image.extents))
        };
        let begun = starts_of(&earlier.fragmentation);
        let input = ReassemblyInput {
            discontinuous: images()
                .filter(|(_, confidence, _)| *confidence == Confidence::ContiguousCarve)
                .filter_map(|(.., extents)| extents.first())
                .filter(|image| begun.contains(&image.start))
                .map(|&image| (image.start, image))
                .collect(),
            donors: donor_starts(images()),
        };
        self.in_use = claimed_bytes(images(), &earlier.fragmentation);
        self.inventory = Inventory::of(&earlier.lost_files);

        let report = &mut self.report;
        let mut broken = earlier.fragmentation;
        let all = broken.len();
        broken.retain(|broken| !self.in_use.contains(broken.start.get()));
        report.coverage.reassembly_skipped_known = (all - broken.len()) as u64;
        report.fragmentation = broken;
        report.unreadable = earlier.unreadable;
        report.volumes = earlier.volumes;
        report.leftovers = earlier.leftovers;
        let leftovers = report.leftovers.as_ref();
        if leftovers.is_some_and(|left| left.len() >= MAX_LEFTOVERS) {
            report.coverage.ceilings.insert(Ceiling::ReassemblyMemory);
        }
        input
    }

    pub(super) fn reassemble(&mut self, mut input: ReassemblyInput) {
        let mut broken = mem::take(&mut self.report.fragmentation);
        let taken = self.known_bytes(&broken);
        let open: Vec<BrokenImage> = broken
            .iter()
            .copied()
            .filter(|broken| !taken.contains(broken.start.get()))
            .collect();
        self.report.coverage.reassembly_skipped_known += (broken.len() - open.len()) as u64;
        self.report.fragmentation.clone_from(&open);
        if let Some(block_map) = &self.block_map {
            self.report.leftovers = Some(locate_leftovers(block_map, &taken));
        }
        input.donors.extend(donor_starts(self.recovered_images()));
        input.donors.sort_unstable();

        let leftovers = self.report.leftovers.as_ref();
        let has_leftovers = leftovers.is_some_and(|left| !left.is_empty());
        if self.config.stages.reassembly && (!open.is_empty() || has_leftovers) {
            let outcome = self.search_for_pieces(open, taken, &input);
            broken.retain(|broken| !outcome.examined.contains(&broken.start));
            self.add_outcome(outcome, &input.discontinuous);
        }
        broken.retain(|broken| !input.discontinuous.contains_key(&broken.start));
        self.report_decoded_prefixes(&broken);
        if let Some(leftovers) = &mut self.report.leftovers {
            keep_longest(leftovers);
        }
    }

    pub(super) fn report_decoded_prefixes(&mut self, broken: &[BrokenImage]) {
        let min_long_side = self.config.min_long_side;
        let before = self.findings.len();
        self.findings.extend(
            broken
                .iter()
                .filter(|broken| broken.meets_min_long_side(min_long_side))
                .filter_map(decoded_prefix),
        );
        self.report.coverage.partial_prefixes += (self.findings.len() - before) as u64;
    }

    fn recovered_images(&self) -> impl Iterator<Item = RecoveredImage<'_>> {
        let images = self.findings.iter();
        images.map(|image| (image.format, image.confidence, &*image.extents))
    }

    fn known_bytes(&self, broken: &[BrokenImage]) -> Spans {
        let mut known = self.in_use.clone();
        known.insert(0..self.range.start.get());
        known.insert(self.range.end_saturating().get()..u64::MAX);
        known.extend(self.report.unreadable.iter().copied());
        known.unite(claimed_bytes(self.recovered_images(), broken));
        known
    }

    fn search_for_pieces(
        &mut self,
        mut broken: Vec<BrokenImage>,
        taken: Spans,
        input: &ReassemblyInput,
    ) -> ReassemblyOutcome {
        let all = broken.len();
        broken.retain(|broken| broken.meets_min_long_side(self.config.min_long_side));
        self.report.coverage.reassembly_skipped_small = (all - broken.len()) as u64;

        let (photographs, pngs): (Vec<_>, Vec<_>) =
            (broken.into_iter()).partition(|broken| broken.format == Format::Jpeg);
        let scan_end = self.range.end_saturating().get();
        let regions = plan_regions(&pngs, scan_end);
        let around = match self.report.leftovers {
            Some(_) => Vec::new(),
            None => plan_regions(&photographs, scan_end),
        };
        let steps = photographs.len() * 3 + 1 + around.len() + regions.len() + pngs.len();
        let bound = StageBound::steps(steps, self.config.reassembly_budget);
        let stage = &self.monitor.start(Stage::Reassembly, bound);
        let unreadable = &self.unreadable();
        let views = &mut self.medium.views;
        let outcome = stage.tick_while(|| {
            let leftovers = match self.report.leftovers.as_deref() {
                Some(known) => Cow::Borrowed(known),
                None => {
                    locate_leftovers_in(&around, &mut views[0], &taken, unreadable, stage).into()
                }
            };
            let context = ReassemblyContext {
                stage,
                volumes: &self.report.volumes,
                leftovers: &leftovers,
                unreadable,
                input,
                reference: self.config.reference.as_ref(),
                scan_end,
            };
            let mut outcome = ReassemblyOutcome {
                taken,
                ..ReassemblyOutcome::default()
            };
            PhotographSearch::new(views, context, &mut outcome).run(&photographs);
            reassemble_pngs(&pngs, &regions, views, context, &mut outcome);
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

    fn add_outcome(
        &mut self,
        outcome: ReassemblyOutcome,
        discontinuous: &HashMap<ByteOffset, ByteRange>,
    ) {
        self.findings.retain(|finding| {
            let start = finding.start();
            finding.confidence != Confidence::ContiguousCarve
                || !outcome.examined.contains(&start)
                || outcome.contiguous.contains(&start)
        });
        let coverage = &mut self.report.coverage;
        coverage.reassembly_attempted += outcome.attempted;
        coverage.reassembly_cost.merge(outcome.cost);
        coverage.reassembled += outcome.whole.len() as u64;
        for shown in outcome.partial.iter().chain(&outcome.grafts) {
            match shown.confidence {
                Confidence::Rebuilt => coverage.rebuilt += 1,
                Confidence::Grafted => coverage.grafted += 1,
                _ => coverage.partial_prefixes += 1,
            }
        }
        if let Some(leftovers) = &mut self.report.leftovers {
            let contiguous = outcome.contiguous.iter();
            let contiguous = contiguous.filter_map(|start| discontinuous.get(start));
            let whole = outcome.whole.iter().flat_map(|image| &image.extents);
            let whole: Spans = whole.chain(contiguous).copied().collect();
            let runs = leftovers.iter().flat_map(|&run| whole.gaps_in(run));
            *leftovers = runs.map(ByteRange::from).collect();
        }
        self.findings.extend(outcome.whole);
        self.findings.extend(outcome.partial);
        self.findings.extend(outcome.grafts);
    }
}

fn starts_of(broken: &[BrokenImage]) -> HashSet<ByteOffset> {
    broken.iter().map(|broken| broken.start).collect()
}

fn claimed_bytes<'a>(
    images: impl Iterator<Item = RecoveredImage<'a>>,
    broken: &[BrokenImage],
) -> Spans {
    let begun = starts_of(broken);
    images
        .filter(|(_, confidence, extents)| {
            let first = extents.first();
            let is_begun = first.is_some_and(|first| begun.contains(&first.start));
            let is_open = matches!(
                confidence,
                Confidence::PartialOrThumbnail | Confidence::Rebuilt | Confidence::ContiguousCarve
            );
            !(is_begun && is_open) && *confidence != Confidence::Grafted
        })
        .flat_map(|(.., extents)| extents.iter().copied())
        .collect()
}

fn donor_starts<'a>(images: impl Iterator<Item = RecoveredImage<'a>>) -> Vec<ByteOffset> {
    let mut donors: Vec<(Reverse<u64>, ByteOffset)> = images
        .filter_map(|(format, confidence, extents)| {
            let first = extents.first()?;
            let is_whole = format == Format::Jpeg && confidence >= Confidence::Reassembled;
            (is_whole && first.len >= MIN_DONOR_BYTES)
                .then(|| (Reverse(total_len(extents)), first.start))
        })
        .collect();
    donors.sort_unstable();
    donors.truncate(MAX_DONORS);
    donors.into_iter().map(|(_, start)| start).collect()
}

fn decoded_prefix(broken: &BrokenImage) -> Option<Finding> {
    if broken.format != Format::Jpeg || broken.decoded_fraction() < MIN_SHOWN_FRACTION {
        return None;
    }
    let decoded = ByteRange::from(broken.start.get()..broken.decoded_end.get());
    (decoded.len > 0).then(|| {
        let confidence = Confidence::PartialOrThumbnail;
        Finding::new(Format::Jpeg, Stage::Carve, confidence, [decoded])
    })
}

fn keep_longest(runs: &mut Vec<ByteRange>) {
    if runs.len() > MAX_LEFTOVERS {
        runs.sort_unstable_by_key(|run| (Reverse(run.len), run.start));
        runs.truncate(MAX_LEFTOVERS);
        runs.sort_unstable();
    }
}

fn locate_leftovers(block_map: &BlockMap, taken: &Spans) -> Vec<ByteRange> {
    const BLOCK: u64 = BLOCK_BYTES as u64;
    const MAX_FLAT_BYTES: u64 = 16 * BLOCK;

    let is_blank = |gap: Range<u64>| {
        let blank = &block_map.blank;
        let next = blank.partition_point(|run| run.end_saturating().get() <= gap.start);
        blank.get(next).is_some_and(|run| run.start.get() < gap.end)
    };
    let mut pieces: Vec<Range<u64>> = Vec::new();
    for free in block_map.jpeg.iter().flat_map(|&run| taken.gaps_in(run)) {
        if free.end - free.start < BLOCK {
            continue;
        }
        match pieces.last_mut() {
            Some(last)
                if free.start - last.end <= MAX_FLAT_BYTES && !is_blank(last.end..free.start) =>
            {
                last.end = free.end;
            }
            _ => pieces.push(free),
        }
    }
    let mut end = 0;
    let widened = pieces.into_iter().map(|piece| {
        let start = piece.start.saturating_sub(BLOCK).max(end);
        end = piece.end.saturating_add(BLOCK);
        start..end
    });
    widened
        .flat_map(|piece| taken.gaps_in(piece))
        .map(ByteRange::from)
        .collect()
}

fn locate_leftovers_in<V: Read + Seek>(
    regions: &[RegionPlan],
    view: &mut V,
    taken: &Spans,
    unreadable: &Spans,
    stage: &RunningStage<'_>,
) -> Vec<ByteRange> {
    let (mut block_map, mut buffer) = (BlockMap::default(), Vec::new());
    for plan in regions {
        if stage.must_stop() {
            break;
        }
        let region = LoadedRegion::load(view, plan.range, unreadable, buffer);
        block_map.add_window(&region.bytes, plan.range.start);
        stage.step();
        buffer = region.bytes;
    }
    block_map.normalize();
    locate_leftovers(&block_map, taken)
}

pub(super) fn find_break<V: Read + Seek>(
    view: &mut V,
    image: ByteRange,
    volumes: &[Volume],
    min_long_side: u32,
    scratch: &mut Scratch,
) -> Option<BrokenImage> {
    let (grids, end) = (
        grids_of_image(volumes, image.start),
        image.end_saturating().get(),
    );
    let photograph = Photograph::read(view, image.start, end, grids, scratch).ok()??;
    if !meets_min_long_side(Some(photograph.header().dimensions()), min_long_side) {
        return None;
    }
    join::find_break(view, &photograph, end, scratch)
}

struct PhotographSearch<'a, V> {
    context: ReassemblyContext<'a>,
    workers: Vec<Worker<'a, V>>,
    candidates: Vec<PhotographCandidate>,
    outcome: &'a mut ReassemblyOutcome,
}

struct Worker<'a, V> {
    view: CachedView<'a, V>,
    scratch: Scratch,
}

struct PhotographCandidate {
    start: ByteOffset,
    mcu_count: u32,
    first_piece: FirstPiece,
    contiguous: Option<ByteRange>,
    assembly: Assembly,
    rebuilt: Option<Rebuilt>,
    is_settled: bool,
}

struct FollowedPhotograph {
    candidate: PhotographCandidate,
    coding_key: Box<[u8]>,
    donor: Option<HeaderDonor>,
    cost: Cost,
}

type CodingGroups = BTreeMap<Box<[u8]>, CodingGroup>;

#[derive(Default)]
struct CodingGroup {
    photographs: Vec<usize>,
    donors: Vec<HeaderDonor>,
}

#[derive(Clone, Copy)]
struct IndexedPhotograph {
    candidate: usize,
    coding: usize,
}

impl<'a, V: Read + Seek + Send> PhotographSearch<'a, V> {
    fn new(
        views: &'a mut [V],
        context: ReassemblyContext<'a>,
        outcome: &'a mut ReassemblyOutcome,
    ) -> Self {
        let workers = views.iter_mut().map(|view| Worker {
            view: CachedView::new(view, context.unreadable),
            scratch: Scratch::new(),
        });
        Self {
            context,
            workers: workers.collect(),
            candidates: Vec::new(),
            outcome,
        }
    }

    fn run(mut self, broken: &[BrokenImage]) {
        let codings = self.group_by_coding(broken);
        for codings in codings.chunks(MAX_CODINGS_PER_PASS) {
            if self.context.stage.must_stop() {
                break;
            }
            self.reassemble_codings(codings);
        }
        self.context.stage.step();
        self.finish();
    }

    fn group_by_coding(&mut self, broken: &[BrokenImage]) -> Vec<CodingGroup> {
        let mut groups = CodingGroups::new();
        let mut by_data: BTreeMap<u64, (PhotographCandidate, Box<[u8]>)> = BTreeMap::new();
        for followed in self.follow_first_pieces(broken) {
            let FollowedPhotograph {
                candidate,
                coding_key,
                donor,
                cost,
            } = followed;
            let group = groups.entry(coding_key.clone()).or_default();
            group.donors.extend(donor);
            if candidate.first_piece.mcus > 0 {
                self.outcome.examined.insert(candidate.start);
            }
            self.outcome.cost.merge(cost);
            let data = candidate.start.get() + candidate.first_piece.header_len;
            let is_better = by_data.get(&data).is_none_or(|(outer, _)| {
                candidate.first_piece.matches_thumbnail && !outer.first_piece.matches_thumbnail
            });
            if is_better {
                by_data.insert(data, (candidate, coding_key));
            }
        }
        for (candidate, coding_key) in by_data.into_values() {
            let group = groups.entry(coding_key).or_default();
            group.photographs.push(self.candidates.len());
            self.candidates.push(candidate);
        }
        self.add_known_donors(&mut groups);
        order_by_gain(groups, &self.candidates)
    }

    fn follow_first_pieces(&mut self, broken: &[BrokenImage]) -> Vec<FollowedPhotograph> {
        let (context, taken) = (self.context, &self.outcome.taken);
        let stage = context.stage;
        let followed = map_parallel(broken, &mut self.workers, stage, |worker, broken| {
            stage.step();
            let followed = worker.follow_first_piece(broken.start, taken, context);
            if followed.is_none() {
                stage.step();
                stage.step();
            }
            followed
        });
        followed.into_iter().flatten().flatten().collect()
    }

    fn add_known_donors(&mut self, groups: &mut CodingGroups) {
        let context = self.context;
        let starts = &context.input.donors;
        let read = map_parallel(starts, &mut self.workers, context.stage, |worker, start| {
            worker.read_donor(*start, context)
        });
        let not_on_medium = (context.reference.cloned().into_iter()).chain(HeaderDonor::typical());
        let scratch = &mut Scratch::new();
        for donor in read.into_iter().flatten().flatten().chain(not_on_medium) {
            if let Some(header) = donor.header(scratch) {
                let group = groups.entry(header.coding_key()).or_default();
                group.donors.push(donor);
            }
        }
    }

    fn reassemble_codings(&mut self, codings: &[CodingGroup]) {
        let scratch = &mut Scratch::new();
        let codings: Vec<(JpegHeader, &CodingGroup)> = codings
            .iter()
            .filter_map(|coding| Some((coding.donors.first()?.header(scratch)?, coding)))
            .collect();
        let index = self.read_index(&codings);
        let photographs = codings.iter().enumerate().flat_map(|(coding, (_, group))| {
            let candidates = group.photographs.iter();
            candidates.map(move |&candidate| IndexedPhotograph { candidate, coding })
        });
        let mut photographs: Vec<IndexedPhotograph> = photographs.collect();
        sort_by_most_gain(&mut photographs, &self.candidates, |photograph| {
            photograph.candidate
        });
        self.assemble(photographs.clone(), &index);
        let claimed = self.recover_after_gaps(photographs, &index);
        self.graft_orphans(&codings, &index, &claimed);
    }

    fn read_index(&mut self, codings: &[(JpegHeader, &CodingGroup)]) -> Vec<DecodableRuns> {
        const WINDOWS_PER_WORKER: usize = 8;

        let (context, taken) = (self.context, &self.outcome.taken);
        let leftovers = context.leftovers.iter();
        let windows = plan_read_windows(leftovers.flat_map(|&run| taken.gaps_in(run)));
        let mut index: Vec<DecodableRuns> =
            codings.iter().map(|_| DecodableRuns::default()).collect();
        let mut held_bytes = 0;
        let turn = Mutex::new(());
        for windows in windows.chunks(WINDOWS_PER_WORKER * self.workers.len().max(1)) {
            let read = map_parallel(
                windows,
                &mut self.workers,
                context.stage,
                |worker, window| {
                    worker.view.fetch_exclusively(&turn, window.range.clone());
                    worker.read_window(window, codings, taken, context)
                },
            );
            for runs_by_coding in read.into_iter().flatten() {
                held_bytes += memory_bytes(&runs_by_coding);
                if held_bytes > MAX_INDEX_BYTES {
                    self.outcome.is_index_full = true;
                    return index;
                }
                for (all, more) in index.iter_mut().zip(runs_by_coding) {
                    all.append(more);
                }
            }
        }
        index
    }

    fn assemble(&mut self, mut open: Vec<IndexedPhotograph>, index: &[DecodableRuns]) {
        let context = self.context;
        for round in 0..MAX_ROUNDS {
            let (candidates, taken) = (&self.candidates, &self.outcome.taken);
            let assembled =
                map_parallel(&open, &mut self.workers, context.stage, |worker, open| {
                    if round == 0 {
                        context.stage.step();
                    }
                    let area = SearchArea {
                        runs: &index[open.coding],
                        taken,
                        medium_len: context.scan_end,
                    };
                    worker.assemble(candidates[open.candidate].start, area, context)
                });

            let mut whole = Vec::new();
            for (open, assembled) in open.iter().zip(assembled) {
                let Some((assembly, cost)) = assembled.flatten() else {
                    continue;
                };
                self.outcome.cost.merge(cost);
                let Some(assembly) = assembly else { continue };
                self.outcome.attempted += u64::from(round == 0);
                let candidate = &mut self.candidates[open.candidate];
                candidate.assembly = assembly;
                candidate.restore_contiguous_if_free(&self.outcome.taken);
                if candidate.assembly.is_whole {
                    whole.push(open.candidate);
                }
            }
            let claimed = self.claim_whole(whole);
            open.retain(|open| self.candidates[open.candidate].is_open_after(&claimed));
            self.outcome.taken.unite(claimed);
            if open.is_empty() || context.stage.must_stop() {
                break;
            }
        }
    }

    fn claim_whole(&mut self, mut whole: Vec<usize>) -> Spans {
        let certainty = |index: usize| self.candidates[index].assembly.certainty;
        whole.sort_by(|&one, &other| {
            let surest_first = certainty(other).total_cmp(&certainty(one));
            surest_first.then(one.cmp(&other))
        });
        let mut claimed = Spans::default();
        for index in whole {
            let candidate = &mut self.candidates[index];
            let extents = &candidate.assembly.extents;
            if extents.iter().any(|&extent| claimed.overlaps(extent)) {
                continue;
            }
            claimed.extend(extents.iter().copied());
            candidate.is_settled = true;
            let is_contiguous = extents.len() == 1;
            if is_contiguous && candidate.contiguous.is_some() {
                self.outcome.contiguous.insert(candidate.start);
                continue;
            }
            let (stage, confidence) = if is_contiguous {
                (Stage::Carve, Confidence::ContiguousCarve)
            } else {
                (Stage::Reassembly, Confidence::Reassembled)
            };
            let whole = Finding::new(Format::Jpeg, stage, confidence, extents.clone());
            self.outcome.whole.push(whole);
        }
        claimed
    }

    fn recover_after_gaps(
        &mut self,
        mut open: Vec<IndexedPhotograph>,
        index: &[DecodableRuns],
    ) -> Spans {
        let context = self.context;
        let mut claimed = self.claim_partial();
        let image_ends: Vec<ImageEnds<'_>> = index.iter().map(DecodableRuns::image_ends).collect();
        for round in 0..MAX_ROUNDS {
            let mut taken = claimed.clone();
            taken.unite(self.outcome.taken.clone());
            let orphans: Vec<Vec<OrphanRun>> =
                index.iter().map(|runs| runs.orphans(&taken)).collect();
            let candidates = &self.candidates;
            let found = map_parallel(&open, &mut self.workers, context.stage, |worker, open| {
                if round == 0 {
                    context.stage.step();
                }
                let leftovers = Leftovers {
                    image_ends: &image_ends[open.coding],
                    orphans: &orphans[open.coding],
                    taken: &taken,
                };
                worker.find_remaining_parts(&candidates[open.candidate], leftovers, context)
            });
            let mut rebuilt = Vec::new();
            for (open, found) in open.iter().zip(found) {
                if let Some((found, cost)) = found.flatten() {
                    self.outcome.cost.merge(cost);
                    rebuilt.extend(found.map(|rebuilt| (open.candidate, rebuilt)));
                }
            }
            let refused = self.claim_rebuilt(rebuilt);
            open.retain(|open| refused.contains(&open.candidate));
            if open.is_empty() || context.stage.must_stop() {
                break;
            }
        }
        claimed.unite(self.outcome.taken.clone());
        claimed
    }

    fn claim_partial(&mut self) -> Spans {
        let partial = self.candidates.iter_mut();
        let mut partial: Vec<&mut PhotographCandidate> = partial
            .filter(|candidate| !candidate.assembly.is_whole)
            .collect();
        partial.sort_by(|one, other| {
            let [one, other] = [one, other].map(|candidate| candidate.assembly.certainty);
            other.total_cmp(&one)
        });
        let mut claimed = Spans::default();
        for candidate in partial {
            candidate.drop_claimed(&self.outcome.taken);
            candidate.drop_claimed(&claimed);
            claimed.extend(candidate.assembly.extents.iter().copied());
        }
        claimed
    }

    fn claim_rebuilt(&mut self, mut rebuilt: Vec<(usize, Rebuilt)>) -> HashSet<usize> {
        rebuilt.sort_by_key(|(candidate, rebuilt)| (rebuilt.gap_len, *candidate));
        let (mut claimed, mut refused) = (Spans::default(), HashSet::new());
        for (candidate, rebuilt) in rebuilt {
            if (rebuilt.parts.iter()).any(|part| claimed.overlaps(part.range)) {
                refused.insert(candidate);
            } else {
                claimed.extend(rebuilt.parts.iter().map(|part| part.range));
                self.candidates[candidate].rebuilt = Some(rebuilt);
            }
        }
        self.outcome.taken.unite(claimed);
        refused
    }

    fn graft_orphans(
        &mut self,
        codings: &[(JpegHeader, &CodingGroup)],
        index: &[DecodableRuns],
        claimed: &Spans,
    ) {
        let mut by_key: BTreeMap<Box<[u8]>, (&DecodableRuns, Vec<HeaderDonor>)> = BTreeMap::new();
        for ((header, coding), runs) in codings.iter().zip(index) {
            let same_data = by_key.entry(header.coding_key_without_layout());
            let (_, donors) = same_data.or_insert_with(|| (runs, Vec::new()));
            donors.extend(coding.donors.iter().cloned());
        }
        let orphans: Vec<(OrphanRun, &[HeaderDonor])> = by_key
            .values()
            .flat_map(|(runs, donors)| {
                let orphans = runs.orphans(claimed).into_iter();
                orphans.map(|orphan| (orphan, donors.as_slice()))
            })
            .collect();
        let context = self.context;
        let turn = Mutex::new(());
        let grafted = map_parallel(
            &orphans,
            &mut self.workers,
            context.stage,
            |worker, &(orphan, donors)| worker.graft(orphan, donors, &turn, context),
        );
        for (grafts, cost) in grafted.into_iter().flatten() {
            self.outcome.cost.merge(cost);
            let findings = grafts.into_iter().map(finding_of_graft);
            self.outcome.grafts.extend(findings);
        }
    }

    fn finish(mut self) {
        let taken = &self.outcome.taken;
        let whole = (self.candidates.iter().enumerate()).filter(|(_, candidate)| {
            !candidate.is_settled
                && candidate.assembly.is_whole
                && candidate.is_unclaimed(&candidate.assembly, taken)
        });
        let whole = whole.map(|(index, _)| index).collect();
        let claimed = self.claim_whole(whole);
        self.candidates.retain(|candidate| !candidate.is_settled);

        let ReassemblyOutcome {
            taken,
            partial,
            grafts,
            ..
        } = self.outcome;
        taken.unite(claimed);
        *partial = partial_findings(self.candidates, taken);
        grafts.retain(|graft| graft.extents.iter().all(|&extent| taken.insert(extent)));
    }
}

impl<V: Read + Seek> Worker<'_, V> {
    fn read_photograph(
        &mut self,
        start: ByteOffset,
        context: ReassemblyContext<'_>,
    ) -> Option<Photograph> {
        let Self { view, scratch } = self;
        let end = max_photograph_end(start, context.scan_end);
        let grids = grids_of_image(context.volumes, start);
        Photograph::read(view, start, end, grids, scratch).ok()?
    }

    fn read_donor(
        &mut self,
        start: ByteOffset,
        context: ReassemblyContext<'_>,
    ) -> Option<HeaderDonor> {
        let Self { view, scratch } = self;
        let end = max_photograph_end(start, context.scan_end);
        HeaderDonor::read(view, start, end, scratch).ok()?
    }

    fn follow_first_piece(
        &mut self,
        start: ByteOffset,
        taken: &Spans,
        context: ReassemblyContext<'_>,
    ) -> Option<FollowedPhotograph> {
        let photograph = self.read_photograph(start, context)?;
        let Self { view, scratch } = self;
        let (first_piece, cost) =
            join::follow_first_piece(view, &photograph, taken, context.scan_end, scratch);
        let mut candidate = PhotographCandidate {
            start,
            mcu_count: photograph.header().mcu_count(),
            first_piece,
            contiguous: context.input.discontinuous.get(&start).copied(),
            assembly: Assembly {
                extents: vec![first_piece.range],
                mcus: first_piece.mcus,
                is_whole: false,
                certainty: f32::MAX,
                possible_continuations: None,
            },
            rebuilt: None,
            is_settled: false,
        };
        candidate.restore_contiguous_if_free(taken);
        Some(FollowedPhotograph {
            candidate,
            coding_key: photograph.header().coding_key(),
            donor: self.read_donor(start, context),
            cost,
        })
    }

    fn read_window(
        &mut self,
        window: &ReadWindow,
        codings: &[(JpegHeader, &CodingGroup)],
        taken: &Spans,
        context: ReassemblyContext<'_>,
    ) -> Vec<DecodableRuns> {
        let mut runs_by_coding: Vec<DecodableRuns> = Vec::with_capacity(codings.len());
        for (header, coding) in codings {
            let room = MAX_WINDOW_BYTES.saturating_sub(memory_bytes(&runs_by_coding) as u64);
            let mut runs = DecodableRuns::default();
            for starts in &window.runs {
                if context.stage.must_stop() || runs.memory_bytes() as u64 >= room {
                    break;
                }
                let reach = starts.end.saturating_add(MAX_RUN_OVERREACH_BYTES);
                let source = ScanSource {
                    src: &mut self.view,
                    header,
                    limit: (taken.next_covered(starts.start))
                        .min(context.scan_end)
                        .min(reach),
                    scratch: &mut self.scratch,
                };
                let _ = runs.read(source, starts.clone());
            }
            if coding.photographs.is_empty() {
                runs.keep_only_ranges();
            }
            runs.shrink_to_fit();
            runs_by_coding.push(runs);
        }
        runs_by_coding
    }

    fn assemble(
        &mut self,
        start: ByteOffset,
        area: SearchArea<'_>,
        context: ReassemblyContext<'_>,
    ) -> Option<(Option<Assembly>, Cost)> {
        let photograph = self.read_photograph(start, context)?;
        let Self { view, scratch } = self;
        let must_stop = || context.stage.must_stop();
        Some(join::assemble(view, &photograph, area, scratch, &must_stop))
    }

    fn find_remaining_parts(
        &mut self,
        candidate: &PhotographCandidate,
        leftovers: Leftovers<'_>,
        context: ReassemblyContext<'_>,
    ) -> Option<(Option<Rebuilt>, Cost)> {
        if candidate.assembly.is_whole {
            return None;
        }
        let photograph = self.read_photograph(candidate.start, context)?;
        let Self { view, scratch } = self;
        let first_piece = &candidate.assembly.extents;
        Some(rebuild::find_remaining_parts(
            view,
            &photograph,
            first_piece,
            leftovers,
            scratch,
        ))
    }

    fn graft(
        &mut self,
        run: OrphanRun,
        donors: &[HeaderDonor],
        turn: &Mutex<()>,
        context: ReassemblyContext<'_>,
    ) -> (Vec<Graft>, Cost) {
        let Self { view, scratch } = self;
        let Range { start, end } = run.range.into();
        view.fetch_exclusively(turn, start.max(end.saturating_sub(MAX_WINDOW_BYTES))..end);
        let grids = &grids_of_orphan(context.volumes, run.range.start);
        let must_stop = || context.stage.must_stop();
        graft::find_pieces(view, OrphanData { run, grids }, donors, scratch, &must_stop)
    }
}

impl PhotographCandidate {
    fn restore_contiguous_if_free(&mut self, taken: &Spans) {
        let Some(image) = self.contiguous.filter(|_| !self.assembly.is_whole) else {
            return;
        };
        let contiguous = Assembly {
            extents: vec![image],
            mcus: self.mcu_count,
            is_whole: true,
            certainty: f32::MIN,
            possible_continuations: None,
        };
        if self.is_unclaimed(&contiguous, taken) {
            self.assembly = contiguous;
        }
    }

    fn is_unclaimed(&self, assembly: &Assembly, taken: &Spans) -> bool {
        let header_len = self.first_piece.header_len;
        unclaimed_prefix(&assembly.extents, header_len, taken) == assembly.extents
    }

    fn drop_claimed(&mut self, taken: &Spans) {
        let assembly = &mut self.assembly;
        let left = unclaimed_prefix(&assembly.extents, self.first_piece.header_len, taken);
        let (left_len, held_len) = (total_len(&left), total_len(&assembly.extents));
        if left_len == held_len {
            return;
        }
        let mcus = u128::from(assembly.mcus) * u128::from(left_len) / u128::from(held_len);
        assembly.mcus = u32::try_from(mcus).unwrap_or(assembly.mcus);
        assembly.extents = left;
        assembly.possible_continuations = None;
        self.rebuilt = None;
    }

    fn is_open_after(&self, claimed: &Spans) -> bool {
        let mut continuations = self.assembly.possible_continuations.iter().flatten();
        let has_changed = (self.assembly.extents.iter()).any(|&extent| claimed.overlaps(extent))
            || continuations.any(|place| claimed.contains(place.get()));
        !self.is_settled && has_changed
    }

    fn shown_mcus(&self) -> f64 {
        let parts = self.rebuilt.iter().flat_map(|rebuilt| &rebuilt.parts);
        let behind: f64 = parts.map(|part| f64::from(part.mcus)).sum();
        f64::from(self.assembly.mcus) + behind
    }

    fn into_partial_finding(self) -> Finding {
        let Assembly {
            mut extents,
            possible_continuations,
            ..
        } = self.assembly;
        let (stage, confidence) = match self.rebuilt {
            Some(_) => (Stage::Reassembly, Confidence::Rebuilt),
            None if extents.len() > 1 => (Stage::Reassembly, Confidence::PartialOrThumbnail),
            None => (Stage::Carve, Confidence::PartialOrThumbnail),
        };
        let mut resume_points = Vec::new();
        if let Some(rebuilt) = self.rebuilt {
            extents = truncate_extents(&extents, rebuilt.first_piece_len);
            for part in &rebuilt.parts {
                let extent = u32::try_from(extents.len()).unwrap_or(u32::MAX);
                extents.push(part.range);
                resume_points.push(ResumePoint {
                    extent,
                    ..part.resume_point
                });
            }
        }
        Finding {
            possible_continuations,
            resume_points: resume_points.into(),
            ..Finding::new(Format::Jpeg, stage, confidence, extents)
        }
    }
}

fn order_by_gain(groups: CodingGroups, candidates: &[PhotographCandidate]) -> Vec<CodingGroup> {
    let (mut codings, mut others): (Vec<_>, Vec<_>) =
        (groups.into_values()).partition(|coding| !coding.photographs.is_empty());
    for coding in &mut codings {
        sort_by_most_gain(&mut coding.photographs, candidates, |index| *index);
    }
    sort_by_most_gain(&mut codings, candidates, |coding| coding.photographs[0]);
    let is_common = |coding: &CodingGroup| {
        (coding.donors.iter()).any(|donor| donor.start_on_medium().is_none())
    };
    others.retain(|coding| coding.donors.len() > 1 || is_common(coding));
    others.sort_by_key(|coding| Reverse((is_common(coding), coding.donors.len())));
    others.truncate(MAX_CODINGS_PER_PASS);
    codings.append(&mut others);
    codings
}

fn sort_by_most_gain<T>(
    items: &mut [T],
    candidates: &[PhotographCandidate],
    index_of: impl Fn(&T) -> usize,
) {
    items.sort_unstable_by_key(|item| {
        let index = index_of(item);
        let candidate = &candidates[index];
        let mcus = candidate.first_piece.mcus;
        (candidate.contiguous.is_some(), Reverse(mcus), index)
    });
}

fn partial_findings(mut candidates: Vec<PhotographCandidate>, taken: &mut Spans) -> Vec<Finding> {
    candidates.sort_by(|one, other| {
        let [one, other] = [one, other].map(|candidate| candidate.assembly.certainty);
        other.total_cmp(&one)
    });
    let mut partial = Vec::new();
    for mut candidate in candidates {
        candidate.drop_claimed(taken);
        let least = MIN_SHOWN_FRACTION * f64::from(candidate.mcu_count);
        let extents = &candidate.assembly.extents;
        if extents.is_empty() || candidate.shown_mcus() < least {
            continue;
        }
        taken.extend(extents.iter().copied());
        partial.push(candidate.into_partial_finding());
    }
    partial
}

fn unclaimed_prefix(extents: &[ByteRange], header_len: u64, taken: &Spans) -> Vec<ByteRange> {
    let mut data = extents.to_vec();
    if let Some(first) = data.first_mut() {
        let start = first.start.get().saturating_add(header_len);
        let len = first.len.saturating_sub(header_len);
        *first = ByteRange::new(ByteOffset::new(start), len);
    }
    let mut unclaimed = taken.uncovered_prefix(&data);
    if let Some(first) = unclaimed.first_mut() {
        *first = ByteRange::new(extents[0].start, first.len + header_len);
    }
    unclaimed
}

fn finding_of_graft(graft: Graft) -> Finding {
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
}

fn max_photograph_end(start: ByteOffset, scan_end: u64) -> u64 {
    scan_end.min(start.get().saturating_add(MAX_IMAGE_BYTES))
}

fn memory_bytes(runs_by_coding: &[DecodableRuns]) -> usize {
    runs_by_coding.iter().map(DecodableRuns::memory_bytes).sum()
}

#[derive(Debug, PartialEq, Eq)]
struct ReadWindow {
    range: Range<u64>,
    runs: Vec<Range<u64>>,
}

fn plan_read_windows(runs: impl Iterator<Item = Range<u64>>) -> Vec<ReadWindow> {
    let mut windows: Vec<ReadWindow> = Vec::new();
    for Range { mut start, end } in runs {
        while start < end {
            let last = windows.last_mut().filter(|last| {
                let is_near = start - last.range.end <= MAX_READ_THROUGH_BYTES;
                is_near && start - last.range.start < MAX_WINDOW_BYTES
            });
            let window_start = last.as_ref().map_or(start, |last| last.range.start);
            let run = start..end.min(window_start.saturating_add(MAX_WINDOW_BYTES));
            start = run.end;
            if let Some(last) = last {
                last.range.end = run.end;
                last.runs.push(run);
            } else {
                windows.push(ReadWindow {
                    range: run.clone(),
                    runs: Vec::from([run]),
                });
            }
        }
    }
    windows
}

fn reassemble_pngs<V: Read + Seek + Send>(
    broken: &[BrokenImage],
    regions: &[RegionPlan],
    views: &mut [V],
    context: ReassemblyContext<'_>,
    outcome: &mut ReassemblyOutcome,
) {
    let stage = context.stage;
    let mut workers: Vec<Scratch> = views.iter().map(|_| Scratch::new()).collect();
    let largest = regions.iter().map(|plan| plan.range.len).max();
    let mut buffer = Vec::with_capacity(usize::try_from(largest.unwrap_or(0)).unwrap_or(0));
    for plan in regions {
        if stage.must_stop() {
            break;
        }
        let region = LoadedRegion::load(&mut views[0], plan.range, context.unreadable, buffer);
        stage.step();
        let broken = &broken[plan.images.clone()];
        let taken = &outcome.taken;
        let attempts = map_parallel(broken, &mut workers, stage, |scratch, broken| {
            let attempt = region.find_pieces(*broken, taken, context, scratch);
            stage.step();
            attempt
        });
        for (broken, attempt) in broken.iter().zip(attempts) {
            let Some(mut attempt) = attempt else { continue };
            outcome.attempted += 1;
            outcome.cost.merge(attempt.cost);
            let mut extents = attempt.reassembly.iter().flat_map(|found| &found.extents);
            if extents.any(|&extent| outcome.taken.overlaps(extent)) {
                attempt = region.find_pieces(*broken, &outcome.taken, context, &mut workers[0]);
                outcome.cost.merge(attempt.cost);
            }
            if let Some(Reassembly { extents, .. }) = attempt.reassembly {
                outcome.taken.extend(extents.iter().copied());
                let (stage, confidence) = (Stage::Reassembly, Confidence::Reassembled);
                let whole = Finding::new(broken.format, stage, confidence, extents);
                outcome.whole.push(whole);
            }
        }
        buffer = region.bytes;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RegionPlan {
    range: ByteRange,
    images: Range<usize>,
}

fn plan_regions(broken: &[BrokenImage], medium_len: u64) -> Vec<RegionPlan> {
    let reach_of = |broken: &BrokenImage| {
        let from = broken.break_at.max(broken.start).get();
        from.saturating_add(MAX_GAP_BYTES).min(medium_len)
    };
    let mut plans: Vec<RegionPlan> = Vec::new();
    let mut first = 0;
    while let Some(header) = broken.get(first) {
        let start = header.start.get().saturating_sub(MAX_GAP_BYTES);
        let limit = start.saturating_add(REGION_BYTES).min(medium_len);
        let reaches = broken[first..].iter().map(reach_of);
        let within = reaches.take_while(|reach| *reach <= limit);
        let images = first..first + within.clone().count().max(1);
        first = images.end;
        let end = within.max().unwrap_or(limit);
        if end > start {
            let range = ByteRange::from(start..end);
            plans.push(RegionPlan { range, images });
        }
    }
    plans
}

struct LoadedRegion {
    start: u64,
    bytes: Vec<u8>,
}

impl LoadedRegion {
    fn load<V: Read + Seek>(
        view: &mut V,
        range: ByteRange,
        unreadable: &Spans,
        mut bytes: Vec<u8>,
    ) -> Self {
        let start = range.start.get();
        let index_of = |at: u64| usize::try_from(at - start).unwrap_or(usize::MAX);
        bytes.clear();
        bytes.resize(usize::try_from(range.len).unwrap_or(usize::MAX), 0);
        for readable in unreadable.gaps_in(range) {
            let bytes = &mut bytes[index_of(readable.start)..index_of(readable.end)];
            let mut at = readable.start;
            for piece in bytes.chunks_mut(REGION_READ_BYTES) {
                if read_exact_at(view, at, piece).is_err() {
                    piece.fill(0);
                }
                at += piece.len() as u64;
            }
        }
        Self { start, bytes }
    }

    fn end(&self) -> u64 {
        self.start.saturating_add(self.bytes.len() as u64)
    }

    fn find_pieces(
        &self,
        broken: BrokenImage,
        taken: &Spans,
        context: ReassemblyContext<'_>,
        scratch: &mut Scratch,
    ) -> Attempt {
        let mut view = RegionView {
            region: self,
            position: self.start,
        };
        let search = PieceSearch {
            src: &mut view,
            medium_len: self.end(),
            taken,
            limits: SearchLimits {
                search_start: self.start,
                grid: allocation_grid(context.volumes, broken.start),
                ..SearchLimits::default()
            },
            must_stop: || context.stage.must_stop(),
            scratch,
        };
        search.run(broken).unwrap_or_default()
    }
}

struct RegionView<'a> {
    region: &'a LoadedRegion,
    position: u64,
}

impl Read for RegionView<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let within = self.position.checked_sub(self.region.start);
        let within = within.and_then(|within| usize::try_from(within).ok());
        let mut rest = within
            .and_then(|within| self.region.bytes.get(within..))
            .unwrap_or_default();
        let read = rest.read(buf)?;
        self.position = self.position.saturating_add(read as u64);
        Ok(read)
    }
}

impl Seek for RegionView<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(delta) => self.region.end().checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        };
        self.position = target.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

fn allocation_grid(volumes: &[Volume], header: ByteOffset) -> ClusterGrid {
    let at = header.get();
    let mut grids: Vec<ClusterGrid> = volume_grids_at(volumes, header).collect();
    grids.sort_unstable();
    grids.dedup();
    if let Some(finest) = grids.iter().find(|grid| grid.contains(at)) {
        return *finest;
    }
    match grids.as_slice() {
        _ if at.is_multiple_of(SECTOR) => ClusterGrid::of_blocks(at),
        [only] => *only,
        _ => ClusterGrid::default(),
    }
}

fn grids_of_image(volumes: &[Volume], header: ByteOffset) -> ClusterGrids {
    let own = allocation_grid(volumes, header);
    ClusterGrids::new(own, volume_grids_at(volumes, header))
}

fn grids_of_orphan(volumes: &[Volume], at: ByteOffset) -> ClusterGrids {
    ClusterGrids::new(ClusterGrid::default(), volume_grids_at(volumes, at))
}

fn volume_grids_at(volumes: &[Volume], at: ByteOffset) -> impl Iterator<Item = ClusterGrid> {
    volumes
        .iter()
        .filter(move |volume| volume.range.contains(ByteRange::new(at, 1)))
        .filter(|volume| volume.allocation_bytes >= SECTOR)
        .filter_map(|volume| {
            let cluster = NonZero::new(volume.allocation_bytes)?;
            let start = volume.range.start.get();
            let first = start.saturating_add(volume.allocation_offset);
            Some(ClusterGrid::new(cluster, first))
        })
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
        plan_read_windows, plan_regions, sort_by_most_gain, unclaimed_prefix,
    };
    use crate::carve::png::MAX_GAP_BYTES;
    use crate::carve::rebuild::Part;
    use crate::carve::{BLOCK_BYTES, BlockMap, BrokenImage, ClusterGrid};
    use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Format, Spans, Stage};
    use crate::fs::{FsKind, Origin, Volume};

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
        let cases: [(&[Volume], u64, u64, u64); 13] = [
            (&[], 40 * KIB, 4 * KIB, 0),
            (&[], sector(63), 4 * KIB, 3584),
            (&[], 40 * KIB + 100, 4 * KIB, 0),
            (&[old], sector(63 + 64), 32 * KIB, sector(63)),
            (&[old], sector(63 + 64) + 100, 32 * KIB, sector(63)),
            (&[tables], sector(63 + 7 + 64), 32 * KIB, sector(6)),
            (&[old], sector(62), 4 * KIB, 3072),
            (&[old], 65 << 20, 4 * KIB, 0),
            (&[new, old], sector(63 + 64), 32 * KIB, sector(63)),
            (&[new, old], 40 * KIB, 4 * KIB, 0),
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
        let medium = 1 << 40;
        let base = 2_000_000_000;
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

    fn blocks(runs: &[Range<u64>]) -> Vec<ByteRange> {
        let runs = runs.iter();
        runs.map(|run| ByteRange::from(run.start * BLOCK..run.end * BLOCK))
            .collect()
    }

    #[test]
    fn a_medium_is_read_in_stretches_that_leave_nothing_out() {
        let runs = [
            0..10,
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
            .map(ByteRange::from)
            .collect();
        assert_eq!(read, runs.into_iter().map(ByteRange::from).collect());
        assert_eq!(plan_read_windows(std::iter::empty()), []);
    }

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

        let taken: Spans = [ByteRange::from(11 * BLOCK..12 * BLOCK + 100)]
            .into_iter()
            .collect();
        let mostly = surface(&[10..13], &[]);
        assert_eq!(locate_leftovers(&mostly, &taken), blocks(&[9..11]));
    }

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

    #[test]
    fn those_with_most_to_gain_are_searched_for_first() {
        let mut wanted = [(300, 0), (500, 10), (1000, 20), (500, 30)]
            .map(|(units, start)| left(&[start..start + 4], units, f32::MAX));
        wanted[2].contiguous = Some(wanted[2].assembly.extents[0]);
        let mut order = [0, 1, 2, 3];
        sort_by_most_gain(&mut order, &wanted, |which| *which);
        assert_eq!(order, [1, 3, 0, 2]);
    }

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

    #[test]
    fn a_part_that_shows_next_to_nothing_is_none() {
        let count = |units, taken: &[Range<u64>]| {
            let taken = &mut blocks(taken).into_iter().collect();
            partial_findings(Vec::from([left(&[10..20], units, f32::MAX)]), taken).len()
        };
        assert_eq!(count(50, &[]), 1);
        assert_eq!(count(49, &[]), 0);
        assert_eq!(count(100, &[15..30]), 1);
        assert_eq!(count(100, &[14..30]), 0);
    }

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
        let thumbnail: Spans = [ByteRange::from(10 * BLOCK + 20..10 * BLOCK + 80)]
            .into_iter()
            .collect();
        assert_eq!(unclaimed_prefix(&pieces, 100, &thumbnail), pieces);
        assert_eq!(unclaimed_prefix(&pieces, 100, &taken(10..11)), []);
    }
}
