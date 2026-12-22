//! Rebuilding an image whose bytes are not contiguous.
//!
//! This plans the search, spends its budget, and turns a hypothesis the decoder
//! accepted into a finding. The search itself is in [`reassemble`].
//!
//! A search tries thousands of hypotheses per candidate, and each reads a few
//! dozen bytes somewhere else. On a spinning disk the seeks would cost a
//! thousand times more than the decoding. So the medium is read in regions, in
//! order, and the hypotheses read memory.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom};
use std::iter;
use std::ops::Range;
use std::thread;
use std::time::Duration;

use crossbeam_channel::RecvTimeoutError;

use super::{Counter, Run, read_exact_at, share_out};
use crate::carve::reassemble::{self, Broken, Limits, Reassembly};
use crate::carve::{Scratch, blocks};
use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Format, Stage};
use crate::fs::Volume;
use crate::manifest::{Ceiling, Coverage};
use crate::session::{Control, ScanEvent, Unit};

/// Bytes of the medium held in memory while its headers are searched.
///
/// Four times [`reassemble::MAX_GAP_BYTES`]: a region holds the whole reach of
/// every header in it, on both sides, and the next one begins half a region
/// later, so nothing is read more than twice. It is the largest allocation of
/// the engine (`A-BOUNDED-ALLOC`).
const REGION_BYTES: u64 = 4 * reassemble::MAX_GAP_BYTES;

/// Bytes read per request while filling a region: large enough to stay
/// sequential, small enough that an unreadable sector costs a piece and not the
/// region.
const READ_BYTES: usize = 4 * 1024 * 1024;

/// How often the thread that watches the clock looks at it: well within the
/// time a stage may stay quiet, and seldom enough to cost nothing
/// (`M-LOG-OVERHEAD`).
const TICK_INTERVAL: Duration = Duration::from_millis(250);

/// Smallest share of a frame that has to decode for its beginning to be worth a
/// file.
///
/// Less than this is a few rows at the top and grey below. The candidate is in
/// the manifest either way.
const MIN_PARTIAL_PROGRESS: f64 = 0.05;

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Searches for the missing pieces of every image that broke, and reports
    /// what decodes of those it could not complete.
    pub(super) fn reassemble(&mut self) {
        let mut whole_again = HashSet::new();
        if self.config.stages.reassembly && !self.report.fragmentation.is_empty() {
            let found = self.search();
            whole_again.extend(found.iter().map(Finding::start));
            self.progress.emit(ScanEvent::StageFinished {
                stage: Stage::Reassembly,
                findings: found.len() as u64,
            });
            self.findings.extend(found);
        }
        let before = self.findings.len();
        self.findings.extend(
            self.report
                .fragmentation
                .iter()
                .filter(|broken| !whole_again.contains(&broken.header))
                .filter(|broken| broken.clears(self.config.min_long_side))
                .filter_map(partial_prefix),
        );
        self.report.coverage.partial_prefixes = (self.findings.len() - before) as u64;
    }

    /// Recovers images the medium holds in pieces, region by region.
    ///
    /// One budget of time covers the whole stage, or a medium with thousands of
    /// broken images would turn a scan into days of work. The report says when
    /// it ran out.
    fn search(&mut self) -> Vec<Finding> {
        let medium_len = self.range.end_saturating().get();
        let (broken, plans) = plan_search(
            &self.report.fragmentation,
            self.config.min_long_side,
            medium_len,
        );
        let coverage = &mut self.report.coverage;
        coverage.reassembly_skipped_small = (self.report.fragmentation.len() - broken.len()) as u64;

        // A header is counted for each of its two searches, and a region for
        // being read. The steps are not equal and the expensive ones come
        // first, so no display may take them for a share of the time. With a
        // budget, the time itself is what is counted.
        let (control, progress) = (self.control, self.progress);
        let counter = if let Some(budget) = self.config.reassembly_budget {
            Counter::until(control, progress, Stage::Reassembly, budget)
        } else {
            let steps = broken.len() * 2 + plans.len();
            Counter::start(
                control,
                progress,
                Stage::Reassembly,
                steps as u64,
                Unit::Steps,
            )
        };
        let mut search = Search {
            control,
            counter: &counter,
            workers: self.views.len(),
            volumes: &self.report.volumes,
            spoken_for: self
                .findings
                .iter()
                .flat_map(|finding| finding.extents.iter().copied())
                .collect(),
            coverage,
            found: Vec::new(),
        };
        // Allocated once at the size of the largest region: while a buffer
        // grows, the old and the new one both exist (`M-INITIAL-CAPACITY`).
        let widest = plans.iter().map(|plan| plan.range.len).max().unwrap_or(0);
        let mut buffer = Vec::with_capacity(usize::try_from(widest).unwrap_or(0));

        // A thread that only watches the clock, because one item may take
        // minutes. It ends when the channel closes, on every way out of the
        // search.
        let (searching, ended) = crossbeam_channel::bounded::<()>(0);
        thread::scope(|scope| {
            scope.spawn(|| {
                while ended.recv_timeout(TICK_INTERVAL) == Err(RecvTimeoutError::Timeout) {
                    counter.tick();
                }
            });
            for plan in plans {
                if search.must_stop() {
                    break;
                }
                let region = Region::load(&mut self.views[0], plan.range, buffer);
                counter.step();
                search.region(&region, &broken[plan.headers]);
                buffer = region.bytes;
            }
            drop(searching);
        });
        if counter.is_out_of_time() {
            search.coverage.ceilings.insert(Ceiling::ReassemblyBudget);
        }
        search.found
    }
}

/// The search under way: what may stop it, what it must not touch, and what it
/// has found.
struct Search<'a> {
    control: &'a Control,
    counter: &'a Counter<'a>,
    /// Threads that share the headers of a region.
    workers: usize,
    /// Volumes the sweep located. A fragment begins on one of their allocation
    /// units. A run that did not sweep has none, and takes the finest grid.
    volumes: &'a [Volume],
    /// Extents of other recoveries, file system metadata included. Two
    /// artifacts over the same bytes would be two reports of one file
    /// (`A-PROVENANCE`).
    spoken_for: Vec<ByteRange>,
    coverage: &'a mut Coverage,
    found: Vec<Finding>,
}

impl Search<'_> {
    fn must_stop(&self) -> bool {
        !self.control.wait_while_paused(self.counter.progress) || self.counter.is_out_of_time()
    }

    /// Searches one region for the images its headers were split from.
    ///
    /// First for two fragments with a gap between them, the most common case
    /// and the cheaper question. Then along the graph of the blocks, for what
    /// is still incomplete.
    fn region(&mut self, region: &Region, headers: &[Broken]) {
        let range = region.range();
        let (block_bytes, block_origin) = allocation_grid(self.volumes, range);
        let limits = Limits {
            search_floor: range.start.get(),
            block_bytes,
            block_origin,
            ..Limits::default()
        };
        let searchable = range.end_saturating().get();
        // Only what lies in this region, because every candidate compares
        // itself with all of it.
        let mut claimed: Vec<ByteRange> = self
            .spoken_for
            .iter()
            .copied()
            .filter(|extent| extent.overlaps(range))
            .collect();

        // Here no header depends on another, so any thread may take any of
        // them.
        let gaps = self.each(headers, region, |view, scratch, broken| {
            reassemble::bifragment(view, *broken, searchable, limits, scratch)
        });
        let mut unresolved = Vec::new();
        for (&broken, outcome) in headers.iter().zip(gaps) {
            // A header the search never reached is not a header it failed on.
            let Some(outcome) = outcome else { continue };
            self.coverage.reassembly_attempted += 1;
            // Already counted as attempted.
            let Ok(attempt) = outcome else { continue };
            self.coverage.reassembly_cost.merge(attempt.cost);
            match attempt.reassembly {
                Some(reassembly) => self.recovered(broken, reassembly, &mut claimed),
                None => unresolved.push(broken),
            }
        }

        // Here a header does depend on what others claimed. Every thread starts
        // from the same claims, and a result is taken only if it still holds
        // after those before it. If not, its walk is run again, so any number
        // of threads gives what one would. That is rare: five recoveries in 399
        // attempts on measured media.
        let walk = |view: &mut RegionView<'_>, scratch: &mut _, broken, claimed: &[_]| {
            reassemble::parallel_unique_path(
                view,
                broken,
                &region.blocks,
                claimed,
                searchable,
                limits,
                scratch,
            )
        };
        let walks = self.each(&unresolved, region, |view, scratch, broken| {
            walk(view, scratch, *broken, &claimed)
        });
        for (broken, outcome) in unresolved.into_iter().zip(walks) {
            let Some(Ok(mut attempt)) = outcome else {
                continue;
            };
            self.coverage.reassembly_cost.merge(attempt.cost);
            let is_stale = attempt.reassembly.iter().any(|reassembly| {
                reassembly
                    .extents
                    .iter()
                    .any(|extent| claimed.iter().any(|claim| extent.overlaps(*claim)))
            });
            if is_stale {
                // Charged again, because it cost the stage twice.
                let again = walk(&mut region.view(), &mut Scratch::new(), broken, &claimed);
                let Ok(again) = again else { continue };
                self.coverage.reassembly_cost.merge(again.cost);
                attempt = again;
            }
            if let Some(reassembly) = attempt.reassembly {
                self.recovered(broken, reassembly, &mut claimed);
            }
        }
    }

    /// Searches `items` across the stage's threads, one result per item, in
    /// their order.
    ///
    /// `None` is an item the search never reached, because it was cancelled or
    /// its budget ran out.
    fn each<R: Send>(
        &self,
        items: &[Broken],
        region: &Region,
        search: impl Fn(&mut RegionView<'_>, &mut Scratch, &Broken) -> R + Sync,
    ) -> Vec<Option<R>> {
        let workers = iter::repeat_with(|| (Scratch::new(), Vec::new()))
            .take(self.workers.min(items.len()))
            .collect();
        let workers = share_out(
            items,
            workers,
            || self.must_stop(),
            |(scratch, results), index, item| {
                results.push((index, search(&mut region.view(), scratch, item)));
                self.counter.step();
            },
        );
        let mut out: Vec<_> = iter::repeat_with(|| None).take(items.len()).collect();
        for (index, result) in workers.into_iter().flat_map(|(_, results)| results) {
            out[index] = Some(result);
        }
        out
    }

    /// Takes in a confirmed reassembly, whose bytes nothing after it may claim.
    ///
    /// Its tier is below that of a contiguous carve: the decoder settled that
    /// the bytes are the image, but which bytes belong together was worked out,
    /// and the list of extents is what lets somebody else check it
    /// (`A-PROVENANCE`).
    fn recovered(&mut self, broken: Broken, reassembly: Reassembly, claimed: &mut Vec<ByteRange>) {
        self.coverage.reassembled += 1;
        claimed.extend_from_slice(&reassembly.extents);
        self.spoken_for.extend_from_slice(&reassembly.extents);
        self.found.push(Finding::new(
            broken.format,
            Stage::Reassembly,
            Confidence::Reassembled,
            reassembly.extents,
        ));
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
/// Only a JPEG has such a beginning. Its decoder accounts for the frame unit by
/// unit, so every byte before [`Broken::decoded_end`] is proven to be this
/// image. A PNG is verified chunk by chunk, and one that lost its end has
/// proven nothing after its `IHDR`, which describes a picture and holds none
/// (`A-CONFIDENCE-HONEST`).
fn partial_prefix(broken: &Broken) -> Option<Finding> {
    if broken.format != Format::Jpeg || broken.progress() < MIN_PARTIAL_PROGRESS {
        return None;
    }
    let length = broken
        .decoded_end
        .get()
        .checked_sub(broken.header.get())
        .filter(|length| *length > 0)?;
    Some(Finding::new(
        broken.format,
        Stage::Carve,
        Confidence::PartialOrThumbnail,
        [ByteRange::new(broken.header, length)],
    ))
}

/// The grid that the fragments of a region fall on: the size of a unit, and
/// where the units are counted from.
///
/// A file system allocates clusters counted from its own start, so a fragment
/// begins on one of them and nowhere else. On 32 KiB clusters that is an eighth
/// of the hypotheses a 4 KiB grid needs for the same reach.
///
/// The smallest cluster of any file system is taken when no volume contains the
/// region or two disagree. Too fine a grid costs time, and a wrong coarser one
/// would miss the fragment.
fn allocation_grid(volumes: &[Volume], region: ByteRange) -> (u64, u64) {
    let default = (reassemble::BLOCK_BYTES, 0);
    let mut found: Option<(u64, u64)> = None;
    for volume in volumes {
        let (start, end) = (
            volume.range.start.get(),
            volume.range.end_saturating().get(),
        );
        if volume.allocation_bytes < reassemble::BLOCK_BYTES
            || !volume
                .allocation_bytes
                .is_multiple_of(reassemble::BLOCK_BYTES)
            || region.start.get() < start
            || region.end_saturating().get() > end
        {
            continue;
        }
        let grid = (volume.allocation_bytes, start);
        match found {
            Some(earlier) if earlier != grid => return default,
            _ => found = Some(grid),
        }
    }
    found.unwrap_or(default)
}

/// Which candidates the search takes, and in what order it takes their regions.
///
/// A frame says how large it is in its header. Those smaller than a photograph
/// are left out: on a used disk the thumbnail caches outnumber the photographs
/// a hundred to one, and would use up the budget.
///
/// The regions whose candidates decoded furthest come first, counted in units
/// and not as a share of the frame. Thousands of units are a photograph whose
/// first fragment survived, and three are a signature that met plausible bytes.
/// A share would put a small cache entry nearly through ahead of a photograph a
/// tenth through. A format that counts no units comes last.
fn plan_search(broken: &[Broken], min_long_side: u32, medium_len: u64) -> (Vec<Broken>, Vec<Plan>) {
    let taken: Vec<Broken> = broken
        .iter()
        .copied()
        .filter(|candidate| candidate.clears(min_long_side))
        .collect();
    let mut plans = plan_regions(&taken, medium_len);
    // Ties keep medium order, so two runs over one medium agree.
    plans.sort_by_cached_key(|plan| {
        let decoded = taken[plan.headers.clone()]
            .iter()
            .map(|candidate| candidate.decoded);
        (Reverse(decoded.max()), plan.range.start)
    });
    (taken, plans)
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
fn plan_regions(broken: &[Broken], medium_len: u64) -> Vec<Plan> {
    let reach = reassemble::MAX_GAP_BYTES;
    // From the header to where the search ends. The hypotheses begin at the
    // header, so a region that ended before the break point would hold none
    // that decodes.
    let needs = |candidate: &Broken| {
        candidate
            .break_at
            .get()
            .max(candidate.header.get())
            .saturating_add(reach)
            .min(medium_len)
    };

    let mut plans: Vec<Plan> = Vec::new();
    let mut at = 0_usize;
    while at < broken.len() {
        let start = broken[at].header.get().saturating_sub(reach);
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

/// A stretch of the medium in memory, and which of its blocks could hold image
/// data.
struct Region {
    start: u64,
    /// Handed on to the next region once this one is searched (`M-MEM-REUSE`).
    bytes: Vec<u8>,
    /// Where each of those blocks starts, in medium order.
    blocks: Vec<ByteOffset>,
}

impl Region {
    /// Reads `range` and classifies it, reusing `bytes`.
    ///
    /// What the medium refuses stays zero and gives no candidate blocks. The
    /// sweep has recorded it as unreadable.
    fn load<V: Read + Seek>(view: &mut V, range: ByteRange, mut bytes: Vec<u8>) -> Self {
        let start = range.start.get();
        bytes.clear();
        bytes.resize(usize::try_from(range.len).unwrap_or(usize::MAX), 0);
        for (index, piece) in bytes.chunks_mut(READ_BYTES).enumerate() {
            let at = start.saturating_add((index * READ_BYTES) as u64);
            if read_exact_at(view, at, piece).is_err() {
                piece.fill(0);
            }
        }
        let blocks = bytes
            .as_chunks::<{ blocks::BLOCK_BYTES }>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, block)| blocks::classify(*block).class.can_hold_image_data())
            .map(|(index, _)| {
                let at = (index * blocks::BLOCK_BYTES) as u64;
                ByteOffset::new(start.saturating_add(at))
            })
            .collect();
        Self {
            start,
            bytes,
            blocks,
        }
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
    use super::{REGION_BYTES, plan_regions, plan_search};
    use crate::carve::reassemble::{Broken, MAX_GAP_BYTES};
    use crate::finding::{ByteOffset, Format};

    fn broken(header: u64, declared: (u32, u32), decoded: u32, required: u32) -> Broken {
        Broken {
            header: ByteOffset::new(header),
            break_at: ByteOffset::new(header + 4096),
            format: Format::Jpeg,
            declared: Some(declared),
            decoded,
            required,
            restarts: 0,
            decoded_end: ByteOffset::new(header + 2048),
        }
    }

    /// Both frames are above the floor of 300 pixels. 594 of 625 units are most
    /// of a small derived image, and 2,300 of 23,232 a tenth of a photograph.
    #[test]
    fn a_photograph_a_tenth_decoded_is_searched_before_a_small_frame_nearly_through() {
        let cache = broken(1 << 30, (400, 400), 594, 625);
        let photo = broken(8 << 30, (2816, 2112), 2_300, 23_232);
        assert!(
            cache.progress() > photo.progress(),
            "the premise: a share orders these the other way round"
        );

        let (taken, plans) = plan_search(&[cache, photo], 300, 16 << 30);

        assert_eq!(taken.len(), 2, "both frames clear the floor");
        assert_eq!(
            taken[plans[0].headers.clone()][0].header,
            photo.header,
            "the region holding the photograph is searched first"
        );
    }

    #[test]
    fn a_candidate_that_counts_no_units_sorts_behind_one_that_does() {
        let uncounted = Broken {
            format: Format::Png,
            declared: None,
            decoded: 0,
            required: 0,
            ..broken(1 << 30, (0, 0), 0, 0)
        };
        let counted = broken(8 << 30, (2816, 2112), 12, 23_232);

        let (taken, plans) = plan_search(&[uncounted, counted], 300, 16 << 30);

        assert_eq!(
            taken[plans[0].headers.clone()][0].header,
            counted.header,
            "twelve MCUs is still evidence; no count at all is not"
        );
    }

    fn broken_at(offset: u64) -> Broken {
        Broken {
            header: ByteOffset::new(offset),
            break_at: ByteOffset::new(offset + 4096),
            format: Format::Jpeg,
            declared: Some((1600, 1200)),
            decoded: 100,
            required: 300,
            restarts: 0,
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
                let at = header.header.get();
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
            .map(|index| Broken {
                header: ByteOffset::new(base + index * 2 * 1024 * 1024),
                break_at: ByteOffset::new(
                    base + index * 2 * 1024 * 1024
                        + if index % 7 == 0 { 90 } else { 3 } * 1024 * 1024,
                ),
                format: Format::Jpeg,
                declared: Some((1600, 1200)),
                decoded: 100,
                required: 300,
                restarts: 0,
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
