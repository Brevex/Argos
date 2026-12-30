//! Rebuilding images whose bytes are not contiguous.
//!
//! This decides which images are searched for, spends the time of the stage, and
//! says what is left of those that stay incomplete. The search is two. A
//! photograph is put together by what its picture shows ([`photographs`]), and a
//! PNG by the checksums of its chunks ([`PieceSearch`]).
//!
//! The latter tries thousands of places for each image, and reads a few dozen
//! bytes at each. On a spinning disk the seeks would cost a thousand times more
//! than the rest. So the medium is read in regions, in order, and the places are
//! tried in memory.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom};
use std::num::NonZero;
use std::ops::Range;
use std::time::Duration;
use std::{iter, mem, thread};

use crossbeam_channel::RecvTimeoutError;

use super::inventory::Inventory;
use super::photographs::{self, MIN_PART, Outcome, Setting, range_of};
use super::{ReassemblyInput, SECTOR, Scan, StageBound, map_parallel, read_exact_at};
use crate::carve::png::{MAX_GAP_BYTES, PieceSearch, SearchLimits};
use crate::carve::{BlockMap, BrokenImage, ClusterGrid, ClusterGrids, Scratch};
use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Format, Spans, Stage};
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
const READ_BYTES: usize = 4 * 1024 * 1024;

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
const MAX_LENDERS: usize = 1 << 12;
const LENDER_BYTES: u64 = 64 * 1024;

impl<V: Read + Seek + Send> Scan<'_, V> {
    /// Takes up what the run found out that wrote the manifest `earlier`. What came
    /// back then has its bytes.
    pub(super) fn resume_from_manifest(&mut self, earlier: Manifest) -> ReassemblyInput {
        let images = earlier.artifacts.iter();
        let images = images.map(|image| (image.confidence, &*image.extents));
        self.in_use = bytes_of(images, &earlier.fragmentation);
        let images = earlier.artifacts.iter();
        let donors = lenders(images.map(|image| (image.format, image.confidence, &*image.extents)));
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
        let taken = self.taken(&broken);
        let open = broken.iter().copied();
        let open: Vec<_> = open
            .filter(|broken| !taken.contains(broken.start.get()))
            .collect();
        self.report.coverage.reassembly_skipped_known += (broken.len() - open.len()) as u64;
        self.report.fragmentation.clone_from(&open);
        if let Some(surface) = &self.block_map {
            self.report.leftovers = Some(photographs::leftovers(surface, &taken));
        }
        let images = self.findings.iter();
        let images = images.map(|image| (image.format, image.confidence, &*image.extents));
        input.donors.extend(lenders(images));
        input.donors.sort_unstable();
        let has_strays = (self.report.leftovers.as_ref()).is_some_and(|left| !left.is_empty());
        if self.config.stages.reassembly && (!open.is_empty() || has_strays) {
            let found = self.search(open, taken, &input);
            broken.retain(|broken| !found.begun.contains(&broken.start));
            // Of one that was whole as it lay the search says what it is.
            self.findings.retain(|finding| {
                let start = finding.start();
                finding.confidence != Confidence::ContiguousCarve
                    || !found.begun.contains(&start)
                    || found.as_they_lie.contains(&start)
            });
            let coverage = &mut self.report.coverage;
            coverage.reassembly_attempted += found.attempted;
            coverage.reassembly_cost.merge(found.cost);
            coverage.reassembled += found.whole.len() as u64;
            for shown in found.parts.iter().chain(&found.grafts) {
                match shown.confidence {
                    Confidence::Rebuilt => coverage.rebuilt += 1,
                    Confidence::Grafted => coverage.grafted += 1,
                    _ => coverage.partial_prefixes += 1,
                }
            }
            // What there is of the others can still be a piece of something.
            let as_they_lie = found.as_they_lie.iter();
            let as_they_lie = as_they_lie.filter_map(|start| input.discontinuous.get(start));
            let whole = found.whole.iter().flat_map(|image| &image.extents);
            let whole: Spans = whole.chain(as_they_lie).copied().collect();
            if let Some(left) = &mut self.report.leftovers {
                let runs = left.iter().flat_map(|&run| whole.gaps_in(run));
                *left = runs.map(range_of).collect();
            }
            self.findings.extend(found.whole);
            self.findings.extend(found.parts);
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
    fn search(
        &mut self,
        mut broken: Vec<BrokenImage>,
        mut taken: Spans,
        input: &ReassemblyInput,
    ) -> Outcome {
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
            let mut setting = Setting {
                counter: &stage,
                volumes: &self.report.volumes,
                leftovers: known.unwrap_or_default(),
                unreadable: &damage,
                whole: &input.discontinuous,
                lenders: &input.donors,
                given: self.config.reference.as_ref(),
                end,
            };
            let near = look_around(&around, &mut views[0], &taken, setting);
            if known.is_none() {
                setting.leftovers = &near;
            }
            let mut outcome = photographs::put_together(&photographs, views, &mut taken, setting);
            follow(&others, &regions, views, &mut taken, setting, &mut outcome);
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
    fn taken(&self, broken: &[BrokenImage]) -> Spans {
        let mut taken = self.in_use.clone();
        taken.insert(0..self.range.start.get());
        taken.insert(self.range.end_saturating().get()..u64::MAX);
        taken.extend(self.report.unreadable.iter().copied());
        let images = self.findings.iter();
        let images = images.map(|image| (image.confidence, &*image.extents));
        taken.unite(bytes_of(images, broken));
        taken
    }
}

/// The bytes of `images`, given by their tiers and extents, but for what there is
/// of those that are `broken`: that says nothing of one but where it begins. One
/// that is whole as it lies is among them when its pixels are torn.
fn bytes_of<'a>(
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
fn lenders<'a>(
    images: impl Iterator<Item = (Format, Confidence, &'a [ByteRange])>,
) -> Vec<ByteOffset> {
    let whole = images.filter_map(|(format, confidence, extents)| {
        let first = extents.first().filter(|first| first.len >= LENDER_BYTES)?;
        let is_whole = confidence >= Confidence::Reassembled;
        let length: u64 = extents.iter().map(|extent| extent.len).sum();
        (format == Format::Jpeg && is_whole).then_some((Reverse(length), first.start))
    });
    let mut whole: Vec<(Reverse<u64>, ByteOffset)> = whole.collect();
    whole.sort_unstable();
    whole.truncate(MAX_LENDERS);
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
fn look_around<V: Read + Seek>(
    regions: &[Plan],
    view: &mut V,
    taken: &Spans,
    setting: Setting<'_>,
) -> Vec<ByteRange> {
    let (mut surface, mut buffer) = (BlockMap::default(), Vec::new());
    for plan in regions {
        if setting.counter.must_stop() {
            break;
        }
        let region = Region::load(view, plan.range, setting.unreadable, buffer);
        surface.add_window(&region.bytes, plan.range.start);
        setting.counter.step();
        buffer = region.bytes;
    }
    surface.normalize();
    photographs::leftovers(&surface, taken)
}

/// Puts the PNG images together of which `broken` are the beginnings, `regions`
/// after each other. Each of both is a step for the counter. The bytes in `taken`
/// are not theirs, and those of each image are added.
fn follow<V: Read + Seek + Send>(
    broken: &[BrokenImage],
    regions: &[Plan],
    views: &mut [V],
    taken: &mut Spans,
    setting: Setting<'_>,
    outcome: &mut Outcome,
) {
    let counter = setting.counter;
    let mut workers: Vec<_> = iter::repeat_with(Scratch::new).take(views.len()).collect();
    // Allocated once at the size of the largest region: while a buffer grows, the
    // old and the new one both exist (`M-INITIAL-CAPACITY`).
    let widest = regions.iter().map(|plan| plan.range.len).max().unwrap_or(0);
    let mut buffer = Vec::with_capacity(usize::try_from(widest).unwrap_or(0));
    for plan in regions {
        if counter.must_stop() {
            break;
        }
        let region = Region::load(&mut views[0], plan.range, setting.unreadable, buffer);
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
        let broken = &broken[plan.headers.clone()];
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
    if broken.format != Format::Jpeg || broken.decoded_fraction() < MIN_PART {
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
    let mut grids: Vec<ClusterGrid> = grids_at(volumes, header).collect();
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
pub(super) fn grids(volumes: &[Volume], header: ByteOffset) -> ClusterGrids {
    ClusterGrids::new(allocation_grid(volumes, header), grids_at(volumes, header))
}

/// The grids of all volumes that `at` lies in, for data of which it is not known where
/// its file begins.
pub(super) fn grids_around(volumes: &[Volume], at: ByteOffset) -> ClusterGrids {
    ClusterGrids::new(ClusterGrid::default(), grids_at(volumes, at))
}

/// The grids of the `volumes` that the byte `at` lies in.
fn grids_at(volumes: &[Volume], at: ByteOffset) -> impl Iterator<Item = ClusterGrid> {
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
struct Plan {
    /// The stretch to hold in memory.
    range: ByteRange,
    /// Indices into the medium-ordered broken slice this region serves.
    headers: Range<usize>,
}

/// Groups fragmentation points into regions, in medium order.
///
/// A region takes a header only if it holds the header's whole reach, so where
/// a region ends never shortens a search. A header whose reach is wider than a
/// region is taken alone and searched as far as the region goes.
fn plan_regions(broken: &[BrokenImage], medium_len: u64) -> Vec<Plan> {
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

    let mut plans: Vec<Plan> = Vec::new();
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
            plans.push(Plan {
                range: ByteRange::new(ByteOffset::new(start), region_end - start),
                headers: at..end,
            });
        }
        at = end;
    }
    plans
}

/// A stretch of the medium in memory.
struct Region {
    start: u64,
    /// Handed on to the next region once this one is searched (`M-MEM-REUSE`).
    bytes: Vec<u8>,
}

impl Region {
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
            let reads = bounded(damage.next_covered(at) - at, READ_BYTES.min(rest.len()));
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

#[cfg(test)]
mod tests {
    use std::num::NonZero;

    use super::{REGION_BYTES, allocation_grid, plan_regions};
    use crate::carve::png::MAX_GAP_BYTES;
    use crate::carve::{BrokenImage, ClusterGrid};
    use crate::finding::{ByteOffset, ByteRange, Format};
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
        assert_eq!(plans[0].headers, 0..203, "and it serves every header");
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
            for header in &broken[plan.headers.clone()] {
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
            for candidate in &broken[plan.headers.clone()] {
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
        let covered: Vec<usize> = plans.iter().flat_map(|plan| plan.headers.clone()).collect();
        assert_eq!(
            covered,
            (0..broken.len()).collect::<Vec<_>>(),
            "every header is searched, once"
        );
    }
}
