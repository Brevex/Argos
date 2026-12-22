//! Stage E: reconstructing an image whose bytes are not contiguous.
//!
//! Planning the search, spending its budget across regions, and turning a
//! hypothesis the decoder accepted into a finding. The budget is finite, so
//! the order regions are searched in decides what a run reaches.
//!
//! **What a search reads from.** The search is thousands of hypotheses per
//! candidate, each reading a few dozen bytes from a different offset. Served
//! from the medium that is a seek per hypothesis, and on rotational media a
//! seek costs more than the decode it feeds by three orders of magnitude. So
//! the region a candidate can reach is read once, sequentially, and held;
//! every hypothesis then reads memory. Regions are built to give each header
//! its whole search reach either side, which makes consecutive regions overlap
//! by at most that reach, and the medium is therefore read at most twice over.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom};
use std::iter;
use std::ops::Range;
use std::thread;
use std::time::{Duration, Instant};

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
/// The region has to hold a header's whole reach either side of it, so it is
/// sized against [`reassemble::MAX_GAP_BYTES`]: at four times the reach, a
/// region covers headers spanning twice it, and consecutive regions advance by
/// half a region, which caps the medium being read at twice over.
///
/// This is the scan's resident memory during reassembly, and the largest
/// single allocation the engine makes (`A-BOUNDED-ALLOC`). Earlier stages have
/// finished by the time it is taken.
const REGION_BYTES: u64 = 4 * reassemble::MAX_GAP_BYTES;

/// Bytes read per request while filling a region.
///
/// Large enough to keep the reader in sequential requests, small enough that
/// one unreadable span costs a piece rather than the region.
const READ_BYTES: usize = 4 * 1024 * 1024;

/// How often the thread watching the clock looks at it.
///
/// Well under the interval a stage may stay quiet for, so an event goes out
/// close to when it is due, and long enough that the watcher costs nothing
/// (`M-LOG-OVERHEAD`).
const TICK_INTERVAL: Duration = Duration::from_millis(250);

/// Smallest share of a frame that has to decode before its prefix is reported.
///
/// Below this there is not enough picture to be worth a file: a frame the
/// decoder walked a twentieth of is a few rows at the top and grey beneath. The
/// bytes are still accounted for — the candidate is in the manifest either way
/// — so this decides whether a file is written, not whether the evidence is
/// recorded (`M-DOCUMENTED-MAGIC`).
const MIN_PARTIAL_PROGRESS: f64 = 0.05;

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Searches for the missing pieces of every image that broke, and reports
    /// what decodes of the ones it could not complete.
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

    /// Recovers images the medium stored in pieces.
    ///
    /// The medium is walked in regions, each read once and held while every
    /// header inside it is searched.
    ///
    /// The stage shares one wall-clock budget. Reassembly runs by default, so a
    /// medium carrying thousands of fragmentation points must not be able to
    /// turn a scan into an overnight job; when the budget runs out the report
    /// says so rather than implying the medium held nothing more.
    fn search(&mut self) -> Vec<Finding> {
        let budget = self.config.reassembly_budget;
        let medium_len = self.range.end_saturating().get();
        let (broken, plans) = plan_search(
            &self.report.fragmentation,
            self.config.min_long_side,
            medium_len,
        );
        let coverage = &mut self.report.coverage;
        coverage.reassembly_skipped_small = (self.report.fragmentation.len() - broken.len()) as u64;

        // Each header is counted twice — once for the gap search, once for the
        // walk — plus one step per region read, because they are one stage on
        // screen. Steps are not equal here and the expensive ones come first,
        // so no display may read a fraction of them as a fraction of the time;
        // with a budget there is a quantity that is one, and it is the budget.
        let counter = if let Some(budget) = budget {
            Counter::until(self.progress, Stage::Reassembly, budget)
        } else {
            let steps = broken.len() * 2 + plans.len();
            Counter::start(self.progress, Stage::Reassembly, steps as u64, Unit::Steps)
        };
        let mut search = Search {
            control: self.control,
            counter: &counter,
            deadline: budget.and_then(|budget| Instant::now().checked_add(budget)),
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
        // Sized once, to the largest region the plans ask for. Growing it
        // region by region instead would hold the old span and the new one at
        // the same time on every step up (`M-INITIAL-CAPACITY`).
        let widest = plans.iter().map(|plan| plan.range.len).max().unwrap_or(0);
        let mut buffer = Vec::with_capacity(usize::try_from(widest).unwrap_or(0));

        // One thread does nothing but look at the clock while the search runs:
        // the stage's items are minutes long and the counter only speaks when
        // one ends. It stops when the channel closes, which every way out of
        // the search does.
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
        if search.is_out_of_time() {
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
    deadline: Option<Instant>,
    /// Threads the headers of a region are searched across. A region is memory
    /// once loaded, so the search over it wants every core the run was given
    /// rather than the one thread that read it.
    workers: usize,
    /// Volumes the sweep located, whose allocation units are the grid a
    /// fragment boundary really falls on. None on a run that did not sweep,
    /// which then steps on the finest grid rather than assuming one.
    volumes: &'a [Volume],
    /// Extents another recovery already accounts for.
    ///
    /// Two artifacts over the same bytes are two reports of one file, and the
    /// merge step cannot collapse them because their content hashes differ
    /// (A-PROVENANCE). Filesystem metadata counts here too — a run list is a
    /// stronger statement about which bytes belong together than anything this
    /// stage can derive.
    spoken_for: Vec<ByteRange>,
    coverage: &'a mut Coverage,
    found: Vec<Finding>,
}

impl Search<'_> {
    fn is_out_of_time(&self) -> bool {
        self.deadline.is_some_and(|at| Instant::now() >= at)
    }

    fn must_stop(&self) -> bool {
        self.control.is_cancelled() || self.is_out_of_time()
    }

    /// Searches one held region for the images its headers were split into.
    ///
    /// The gap search first, because two fragments with a gap is the dominant
    /// real pattern and it is the cheaper question; then the graph walk over
    /// the region's classified blocks, for whatever the gap search could not
    /// complete.
    fn region(&mut self, region: &Region, headers: &[Broken]) {
        let range = region.range();
        let (block_bytes, block_origin) = allocation_grid(self.volumes, range);
        let limits = Limits {
            search_floor: range.start.get(),
            block_bytes,
            block_origin,
            ..Limits::default()
        };
        // Every hypothesis is bounded by what was held, so none can ask for a
        // byte this region does not have.
        let searchable = range.end_saturating().get();
        // Narrowed to this region once: a hypothesis cannot reach past what was
        // held, so a claim that lies outside can never match one, and a search
        // handed all of them would rule out the whole surface once per
        // candidate.
        let mut claimed: Vec<ByteRange> = self
            .spoken_for
            .iter()
            .copied()
            .filter(|extent| extent.overlaps(range))
            .collect();

        // The gap search consults nothing the headers share, so which thread
        // takes which header cannot change an answer.
        let gaps = self.each(headers, region, |view, scratch, broken| {
            reassemble::bifragment(view, *broken, searchable, limits, scratch)
        });
        let mut unresolved = Vec::new();
        for (&broken, outcome) in headers.iter().zip(gaps) {
            // A header the search never reached is not a header it failed on.
            let Some(outcome) = outcome else { continue };
            self.coverage.reassembly_attempted += 1;
            // A candidate that cannot be read is one that cannot be
            // reassembled, and it is already counted as attempted.
            let Ok(attempt) = outcome else { continue };
            self.coverage.reassembly_cost.merge(attempt.cost);
            match attempt.reassembly {
                Some(reassembly) => self.recovered(broken, reassembly, &mut claimed),
                None => unresolved.push(broken),
            }
        }

        // The walk does consult the claimed set, so every thread is given the
        // same one — what was claimed when this phase began — and a result is
        // taken only if it still holds once the results before it are in. A
        // walk that a neighbour's recovery invalidated is run again here
        // against everything claimed by then, which is what makes the region's
        // outcome the sequential one for any number of threads. On measured
        // media it is rare enough to cost nothing: five recoveries in three
        // hundred and ninety-nine attempts.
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
                // Charged again: a search that had to be repeated cost the
                // stage twice.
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

    /// Searches `items` across the stage's threads, one result per item in the
    /// order the items were given.
    ///
    /// Each thread takes its own view of the held bytes and its own working
    /// buffers. `None` for an item the search never reached, which is how
    /// cancelling and a spent budget arrive here.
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
    /// The tier is [`Confidence::Reassembled`], below a contiguous carve: the
    /// bytes are the image — the entropy decoder settled that — but which bytes
    /// belong together is a reconstruction, and the extent list is what makes
    /// it reproducible (A-PROVENANCE).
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

/// What decoded of an image reassembly could not complete, when it is worth a
/// file.
///
/// A photograph whose remainder was overwritten is not recoverable, but its
/// beginning is *on the medium* and decodes: a 3072x2304 frame the decoder
/// walked 58% of is the top thirteen hundred rows of the picture, which is the
/// difference between recognising a photograph and having only the EXIF
/// thumbnail its header happened to carry.
///
/// The bytes reported are the medium's own, from the header to the last whole
/// unit; no `EOI` is appended and nothing is padded, so the digest stays the
/// digest of what was there (`A-PROVENANCE`). They stop short of where the
/// stream stopped being this file: between the two are the bytes the decoder
/// read on its way to finding out, which belong to whatever followed.
///
/// Only a JPEG has such a prefix. Its entropy decoder accounts for the frame
/// one MCU at a time, so every byte up to [`Broken::decoded_end`] is *proven*
/// to be this image. A PNG is verified per chunk: a file whose tail is gone has
/// a truncated `IDAT`, which cannot verify, so the confirmed prefix stops at
/// the `IHDR` — a description of a picture with none of the picture in it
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

/// The allocation grid a region's fragments fall on: unit size, and where it
/// is counted from.
///
/// A filesystem allocates in clusters counted from its own start, so those are
/// the only offsets a fragment can begin at. Stepping on them instead of on
/// every 4 KiB is exact — no real boundary is skipped, because every one of
/// them is a cluster boundary — and on a volume of 32 KiB clusters it is eight
/// times fewer hypotheses for the same reach, which the budget spends
/// elsewhere.
///
/// Falls back to the smallest cluster any filesystem here uses when no located
/// volume contains the region, or when two do and disagree: a finer grid tries
/// more than it needs to, while a wrong coarser one would step over the
/// boundary it was looking for.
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

/// Which candidates the search takes, and the order it takes their regions in.
///
/// Two decisions, both made before a byte is read.
///
/// A frame declares its size before its data, so what a candidate claims to be
/// is known for the cost of a header. Searching only photograph-sized frames is
/// what stops a used disk's thumbnail cache — which outnumbers its photographs
/// by two orders of magnitude — from spending the budget: the entries are whole
/// small files, and no reassembly of one could produce anything but the small
/// file it already is.
///
/// Then regions go in the order of how many units the candidates inside each
/// decoded — MCUs for JPEG, counted absolutely rather than as a share of the
/// frame. A frame the decoder walked thousands of MCUs into is a photograph
/// whose first fragment survived; one it walked three into is a signature that
/// happened to land on plausible bytes. A share does not separate those,
/// because it measures the frame and not the evidence: a cache entry three
/// quarters decoded has walked fewer units than a photograph a tenth decoded.
/// A format that counts no units contributes zero, so its regions sort last.
/// When the clock runs out, it runs out having spent itself on the first kind.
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
/// A header is only put in a region that holds its whole reach, so the search
/// is never quietly shortened by where a region boundary fell; the one
/// exception is a header whose reach is wider than a whole region, which is
/// taken alone and searched over as much as fits, because a region that took
/// no header would not advance.
fn plan_regions(broken: &[Broken], medium_len: u64) -> Vec<Plan> {
    let reach = reassemble::MAX_GAP_BYTES;
    // A header's region has to hold its first fragment as well as its search:
    // the splices the gap search tries run from the header to the break point,
    // so a region ending between the two would offer the decoder a prefix it
    // cannot read.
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

        // The region must satisfy the furthest-reaching header it takes, which
        // is not always the last one: the slice is ordered by header, and a
        // candidate that broke early can follow one that broke late.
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
        // At least one, or the walk stalls on a header whose reach exceeds a
        // whole region.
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

/// A stretch of the medium in memory, with the blocks in it that could hold
/// image data.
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
    /// A span the medium refuses stays zero and contributes no candidate
    /// blocks: nothing is fabricated for it, and the sweep has already recorded
    /// it as unreadable.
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

/// A held region addressed the way the medium is.
///
/// Offsets outside it read as end-of-input rather than as anything else: a
/// hypothesis that reaches past what was held fails, and failing is the only
/// honest answer about bytes this view does not have.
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

    /// The floor decides what is searched at all; the order decides what a
    /// clock reaches. Both these frames clear a 300 px floor, so only the order
    /// separates them: 594 of 625 MCUs is most of a 400x400 derived image,
    /// 2,300 of 23,232 is a tenth of a 2816x2112 photograph. The share prefers
    /// the small frame, the units prefer the photograph, and the photograph is
    /// what a clock should buy.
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

    /// A format whose parser counts no units reports zero decoded, which must
    /// order its regions last rather than tie them with everything else.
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
        // The measured shape of a real medium: 203 fragmentation points inside
        // eight megabytes. A region each would read the same bytes 203 times.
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
        // The property that makes a region boundary invisible to recall: a
        // header assigned to a region can search as far inside it as it could
        // have searched on the medium.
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
        // The gap search offers the decoder everything from the header to the
        // break point. A region that ended between the two would hand it a
        // prefix it cannot read, and the candidate would be lost rather than
        // searched.
        let medium = 1 << 40;
        let base = 2_000_000_000;
        // Break points deliberately out of step with the headers: a candidate
        // that broke far follows ones that broke near.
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
        // Regions overlap on purpose — that is what gives every header its
        // reach — so the guarantee is a bound on the overlap, not its absence.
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
