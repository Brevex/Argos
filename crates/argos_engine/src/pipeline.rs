//! The staged scan: one sequential reader, a pool of workers, bounded queues.
//!
//! 1. **Sweep.** One thread reads the medium from end to end, once, and workers
//!    look for image signatures and file system structures in what it read.
//! 2. **File systems.** Targeted reads over the volumes the sweep located,
//!    current and residual.
//! 3. **Validation.** Every signature hit goes through its format's state
//!    machine, in parallel, each worker with a view of the medium of its own.
//!    The lengths of the images then show volumes that nothing else does, and
//!    the files of these come back as well.
//! 4. **Reassembly.** What broke in validation is searched for its missing
//!    pieces, wherever on the medium they are.
//! 5. **Report.** Findings are merged, hashed and handed to the sink one by one,
//!    in an order that is theirs, so that two runs write the same manifest.
//!
//! One thread reads because a disk that has to seek between several is slower
//! than any processor here.

use std::cmp::{self, Reverse};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{iter, panic, thread};

use crossbeam_channel::{Receiver, Sender};

use crate::ScanError;
use crate::carve::{
    self, BLOCK_BYTES, BlockMap, BrokenImage, Candidate, Detector, MAX_SIGNATURE_BYTES, Scratch,
    Verdict, jpeg,
};
use crate::finding::{
    ArtifactSink, ByteOffset, ByteRange, Confidence, Finding, Format, ResumePoint, Spans, Stage,
    read_up_to,
};
use crate::fs::{self, FsStructures, Volume, WINDOW_OVERLAP_BYTES};
use crate::manifest::{Ceiling, Manifest};
use crate::session::{
    Control, Medium, ProgressSink, ScanConfig, ScanEvent, ScanReport, Stages, Unit,
};

mod filesystem;
mod inventory;
mod output;
mod photographs;
mod reassembly;

use inventory::Inventory;

/// Bytes of a sector, and the smallest allocation unit of any file system.
const SECTOR: u64 = 512;

/// One scan under way: what it was asked for, what it reads, and what it has
/// found. Each stage is a method on it, in the file named for it.
struct Scan<'a, V> {
    config: &'a ScanConfig,
    control: &'a Control,
    progress: &'a dyn ProgressSink,
    /// Independent views of the medium, never none.
    views: Vec<V>,
    medium_len: u64,
    /// The bytes this scan covers.
    range: ByteRange,
    /// What the blocks of the medium look like, when this run swept it.
    block_map: Option<BlockMap>,
    /// Bytes that the files of the volumes of today have, or an image that came
    /// back in the run that this one goes on from.
    in_use: Spans,
    /// The pictures that are known to have been there.
    inventory: Inventory,
    /// Images that are whole as they lie and yet break somewhere, by where they
    /// begin ([`photographs::torn`]).
    discontinuous: HashMap<ByteOffset, ByteRange>,
    /// Where photographs begin whose header reads the data of others.
    donors: Vec<ByteOffset>,
    report: ScanReport,
    findings: Vec<Finding>,
}

impl<V> Scan<'_, V> {
    /// What the sweep could not read.
    fn unreadable(&self) -> Spans {
        self.report.unreadable.iter().copied().collect()
    }
}

/// Runs every configured stage over `medium`.
///
/// Given the manifest of an `earlier` run, only the search for missing pieces is
/// made, from what that one found out. A scan of a large medium spends hours on
/// the stages before it.
pub(crate) fn run<V, S>(
    config: &ScanConfig,
    control: &Control,
    medium: Medium<V>,
    earlier: Option<Manifest>,
    sink: &mut S,
    progress: &dyn ProgressSink,
) -> Result<ScanReport, ScanError>
where
    V: Read + Seek + Send,
    S: ArtifactSink,
{
    let mut run = Scan {
        config,
        control,
        progress,
        range: config.range_within(medium.len),
        medium_len: medium.len,
        views: medium.views,
        block_map: None,
        in_use: Spans::default(),
        inventory: Inventory::default(),
        discontinuous: HashMap::new(),
        donors: Vec::new(),
        report: ScanReport::default(),
        findings: Vec::new(),
    };
    if let Some(earlier) = earlier {
        run.resume_from_manifest(earlier);
    } else {
        let swept = run.sweep();
        let stages = config.stages;
        let orphans = stages.filesystem.then(|| run.recover_filesystems(&swept));
        if stages.carving {
            run.validate(&swept.candidates);
        }
        if let Some(orphans) = orphans {
            run.place_orphans(&swept, orphans);
        }
        run.block_map = Some(swept.block_map);
    }
    run.reassemble();
    run.write(sink)?;
    Ok(run.report)
}

/// Hands `items` out to one thread per worker, until none is left or `stop`
/// says so.
///
/// What a thread learns stays in its worker. The threads share a position in the
/// queue and nothing else (`M-THROUGHPUT`).
fn for_each_parallel<T: Sync, W: Send>(
    items: &[T],
    workers: &mut [W],
    stop: impl Fn() -> bool + Sync,
    work: impl Fn(&mut W, usize, &T) + Sync,
) {
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        let (next, stop, work) = (&next, &stop, &work);
        for worker in workers {
            scope.spawn(move || {
                while !stop() {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(index) else { break };
                    work(worker, index, item);
                }
            });
        }
    });
}

/// What `work` says of each of `items`, in their order whichever thread it was.
/// `None` is one that was not reached before the stage had to stop.
fn map_parallel<T: Sync, W: Send, A: Send>(
    items: &[T],
    workers: &mut [W],
    counter: &StageProgress<'_>,
    work: impl Fn(&mut W, &T) -> A + Sync,
) -> Vec<Option<A>> {
    let workers = workers.iter_mut();
    let mut workers: Vec<_> = workers.map(|worker| (worker, Vec::new())).collect();
    for_each_parallel(
        items,
        &mut workers,
        || counter.must_stop(),
        |(worker, given), index, item| given.push((index, work(worker, item))),
    );
    let mut answers: Vec<Option<A>> = iter::repeat_with(|| None).take(items.len()).collect();
    for (index, answer) in workers.into_iter().flat_map(|(_, given)| given) {
        answers[index] = Some(answer);
    }
    answers
}

/// What begins at `start` of `src`, looked at up to `limit` or up to what does not
/// read in front of that, and which of the two it was.
///
/// A decoder reads ahead, so a read can fail for an image that ends before the
/// damage, which is `known` to begin there. A sector that has stopped reading
/// since lies behind where the failed read began.
fn validate_within_readable<R: Read + Seek>(
    format: Format,
    src: &mut R,
    start: ByteOffset,
    mut limit: u64,
    known: u64,
    scratch: &mut Scratch,
) -> (Verdict, u64) {
    loop {
        match carve::validate(format, src, start, limit, scratch) {
            Ok(verdict) => return (verdict, limit),
            Err(error) if limit <= known => limit = error.offset().get(),
            Err(_) => limit = known,
        }
    }
}

fn read_exact_at<V: Read + Seek>(view: &mut V, at: u64, buf: &mut [u8]) -> io::Result<()> {
    view.seek(SeekFrom::Start(at))?;
    view.read_exact(buf)
}

/// A view of the medium that keeps the blocks it read last.
///
/// An image is looked at more than once: whether it is one, whether its pixels
/// agree, and where it goes on. To read from a disk takes as long as to decode a
/// megabyte.
struct CachedView<'a, V> {
    view: &'a mut V,
    /// What is not worth another try, which can take a failing disk seconds.
    unreadable: &'a Spans,
    blocks: Vec<CachedBlock>,
    /// How often one of them was asked for.
    request_count: u64,
    position: u64,
}

struct CachedBlock {
    start: u64,
    /// Fewer than a whole block has where the medium ends and where damage
    /// begins, and none when it does not read.
    bytes: Vec<u8>,
    /// When it was asked for last.
    last_request: u64,
}

/// Bytes of a block of a [`CachedView`] view.
const CACHE_BLOCK_BYTES: usize = 64 * 1024;

/// Blocks that it keeps, 12 MB of them: all of an ordinary photograph, or those
/// of what the search for photographs reads in one go, and half as many again.
const MAX_CACHED_BLOCKS: usize = 192;

impl<'a, V: Read + Seek> CachedView<'a, V> {
    fn new(view: &'a mut V, unreadable: &'a Spans) -> Self {
        Self {
            view,
            unreadable,
            blocks: Vec::new(),
            request_count: 0,
            position: 0,
        }
    }

    /// Reads the blocks of `range`, in their order, while no other thread does so in the
    /// same `turn`. A disk is fastest that way.
    fn fetch_exclusively(&mut self, turn: &Mutex<()>, range: Range<u64>) {
        let _its_turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        self.fetch(range);
    }

    /// Reads the blocks of `range`, in their order.
    fn fetch(&mut self, range: Range<u64>) {
        let first = range.start - range.start % CACHE_BLOCK_BYTES as u64;
        for start in (first..range.end).step_by(CACHE_BLOCK_BYTES) {
            self.block(start);
        }
    }

    /// The block that begins at `start`, as far as it reads.
    fn block(&mut self, start: u64) -> &[u8] {
        let known = self.blocks.iter().position(|block| block.start == start);
        let index = known.unwrap_or_else(|| self.load_block(start));
        self.request_count += 1;
        let block = &mut self.blocks[index];
        block.last_request = self.request_count;
        &block.bytes
    }

    /// Reads the block that begins at `start`, and says which one it is now. When
    /// there are enough, it takes the place of the one that was asked for least
    /// lately.
    fn load_block(&mut self, start: u64) -> usize {
        let index = if self.blocks.len() < MAX_CACHED_BLOCKS {
            self.blocks.push(CachedBlock {
                start,
                bytes: Vec::new(),
                last_request: 0,
            });
            self.blocks.len() - 1
        } else {
            let oldest =
                (0..MAX_CACHED_BLOCKS).min_by_key(|&index| self.blocks[index].last_request);
            oldest.unwrap_or(0)
        };
        let block = &mut self.blocks[index];
        block.start = start;
        let sound = usize::try_from(self.unreadable.next_covered(start) - start);
        block
            .bytes
            .resize(CACHE_BLOCK_BYTES.min(sound.unwrap_or(CACHE_BLOCK_BYTES)), 0);
        let filled = read_up_to(self.view, start, &mut block.bytes).unwrap_or(0);
        block.bytes.truncate(filled);
        index
    }
}

impl<V: Read + Seek> Read for CachedView<'_, V> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let within = self.position % CACHE_BLOCK_BYTES as u64;
        let block = self.block(self.position - within);
        let within = usize::try_from(within).unwrap_or(usize::MAX);
        let mut rest = block.get(within..).unwrap_or_default();
        let mut read = rest.read(buf)?;
        if read == 0 {
            // The medium ends here, or what comes next lies behind damage, or in a
            // block that does not read. Some of that may.
            let sound =
                usize::try_from(self.unreadable.next_covered(self.position) - self.position);
            let sound = buf.len().min(sound.unwrap_or(usize::MAX));
            if sound == 0 && !buf.is_empty() {
                return Err(io::Error::other("these bytes did not read before"));
            }
            self.view.seek(SeekFrom::Start(self.position))?;
            read = self.view.read(&mut buf[..sound])?;
        }
        self.position = self.position.saturating_add(read as u64);
        Ok(read)
    }
}

impl<V: Read + Seek> Seek for CachedView<'_, V> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.position = match pos {
            SeekFrom::Start(at) => at,
            // Only the medium knows where it ends.
            SeekFrom::End(_) => self.view.seek(pos)?,
            SeekFrom::Current(delta) => {
                let at = self.position.checked_add_signed(delta);
                at.ok_or(io::ErrorKind::InvalidInput)?
            }
        };
        Ok(self.position)
    }
}

/// Most progress events a stage counted in items emits, so that a million
/// candidates are not a million events (`M-LOG-OVERHEAD`). A progress bar still
/// moves smoothly.
const MAX_PROGRESS_EVENTS: u64 = 200;

/// Longest a stage may work without saying so, in milliseconds.
///
/// An item of reassembly can take a hundred times as long as the next, so the
/// steps above may lie hours apart. A stage that is silent for that long looks
/// stalled.
const MAX_SILENCE_MS: u64 = 5_000;

/// What a stage's progress is measured against.
#[derive(Clone, Copy, Debug)]
enum Bound {
    /// An amount of work, advanced by [`StageProgress::step`].
    Work {
        /// Work the stage expects to cover.
        total: u64,
        /// What `total` counts.
        unit: Unit,
        /// Steps between two events, never zero.
        stride: u64,
    },
    /// A wall clock the stage ends on, however much of its queue it reached.
    Deadline {
        /// How long the stage may run.
        budget: Duration,
    },
}

/// Reports how far a stage has got. The workers of a stage share one, so the
/// count is the stage's.
struct StageProgress<'a> {
    control: &'a Control,
    progress: &'a dyn ProgressSink,
    stage: Stage,
    bound: Bound,
    done: AtomicU64,
    /// When the stage began, and how long the run had been paused by then.
    started: Instant,
    paused_before: Duration,
    /// How far into the stage, in milliseconds, the last event went out.
    last_report_ms: AtomicU64,
}

impl<'a> StageProgress<'a> {
    /// Announces the stage and prepares to count `total` of `unit`.
    fn start(
        control: &'a Control,
        progress: &'a dyn ProgressSink,
        stage: Stage,
        total: u64,
        unit: Unit,
    ) -> Self {
        let bound = Bound::Work {
            total,
            unit,
            stride: total.div_ceil(MAX_PROGRESS_EVENTS).max(1),
        };
        Self::new(control, progress, stage, bound)
    }

    /// Announces a stage that ends on a deadline, and prepares to report how
    /// much of `budget` it has spent.
    fn until(
        control: &'a Control,
        progress: &'a dyn ProgressSink,
        stage: Stage,
        budget: Duration,
    ) -> Self {
        Self::new(control, progress, stage, Bound::Deadline { budget })
    }

    fn new(
        control: &'a Control,
        progress: &'a dyn ProgressSink,
        stage: Stage,
        bound: Bound,
    ) -> Self {
        let (unit, total) = match bound {
            Bound::Work { total, unit, .. } => (unit, total),
            Bound::Deadline { budget } => (Unit::Seconds, budget.as_secs()),
        };
        progress.emit(ScanEvent::StageStarted { stage, unit, total });
        Self {
            control,
            progress,
            stage,
            bound,
            done: AtomicU64::new(0),
            started: Instant::now(),
            paused_before: control.time_paused(),
            last_report_ms: AtomicU64::new(0),
        }
    }

    /// Records one item handled. Reports at every stride, at the end, and when
    /// the stage has been quiet for [`MAX_SILENCE_MS`].
    fn step(&self) {
        let done = self.done.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        if let Bound::Work { total, stride, .. } = self.bound
            && (done.is_multiple_of(stride) || done == total)
        {
            self.report(done);
        } else {
            self.report_if_silent(done);
        }
    }

    /// Reports without advancing, for whoever watches the clock: one item can
    /// take tens of minutes.
    fn tick(&self) {
        self.report_if_silent(self.done.load(Ordering::Relaxed));
    }

    /// Reports if nothing has for [`MAX_SILENCE_MS`]. Of several callers
    /// one speaks, and the others go back to work.
    fn report_if_silent(&self, done: u64) {
        let now = self.elapsed_ms();
        if now.saturating_sub(self.last_report_ms.load(Ordering::Relaxed)) < MAX_SILENCE_MS {
            return;
        }
        let last = self.last_report_ms.swap(now, Ordering::AcqRel);
        if now.saturating_sub(last) >= MAX_SILENCE_MS {
            self.report(done);
        }
    }

    /// How long the stage has worked, without the time the run was paused.
    fn elapsed(&self) -> Duration {
        let paused = self
            .control
            .time_paused()
            .saturating_sub(self.paused_before);
        self.started.elapsed().saturating_sub(paused)
    }

    /// Whether the deadline this stage ends on has passed.
    fn is_out_of_time(&self) -> bool {
        matches!(self.bound, Bound::Deadline { budget } if self.elapsed() >= budget)
    }

    /// Waits while the run is paused, and says whether the stage has to end: the
    /// run was cancelled, or its time is up.
    fn must_stop(&self) -> bool {
        !self.control.wait_while_paused(self.progress) || self.is_out_of_time()
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn report(&self, done: u64) {
        self.last_report_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
        let (unit, done, total) = match self.bound {
            Bound::Work { total, unit, .. } => (unit, done, total),
            // The last item may end after the deadline.
            Bound::Deadline { budget } => {
                let spent = self.elapsed().min(budget);
                (Unit::Seconds, spent.as_secs(), budget.as_secs())
            }
        };
        self.progress.emit(ScanEvent::StageProgress {
            stage: self.stage,
            unit,
            done,
            total,
        });
    }
}

/// Drops what cannot be reported and orders the rest. Returns how many findings lost bytes to
/// `unreadable`.
///
/// Two stages often find the same image: the filesystem names it, and carving finds its signature.
/// The strongest evidence for each set of bytes is kept, and nothing raises it. The order is total
/// over the findings' own fields, so two runs write the same manifest.
fn consolidate(findings: &mut Vec<Finding>, unreadable: &[ByteRange]) -> u64 {
    let unreadable: Spans = unreadable.iter().copied().collect();
    let mut damaged = 0;
    for finding in findings.iter_mut() {
        damaged += u64::from(cut_at_damage(finding, &unreadable));
    }
    findings.retain(|finding| finding.length() > 0);
    findings.sort_by(by_start_then_strength);
    findings.dedup_by(|weaker, stronger| {
        let is_repeated = is_same_picture(weaker, stronger);
        if is_repeated {
            inherit_metadata(stronger, weaker);
        }
        is_repeated
    });
    drop_covered(findings);
    damaged
}

/// Leaves of `finding` what lies before the first unreadable byte, with the length that the whole
/// should have, and says whether anything was lost.
fn cut_at_damage(finding: &mut Finding, unreadable: &Spans) -> bool {
    let (found, whole) = (finding.length(), finding.file_length());
    finding.extents = unreadable.uncovered_prefix(&finding.extents).into();
    if finding.length() == found {
        return false;
    }
    let left = finding.extents.len();
    let is_left =
        |point: &ResumePoint| usize::try_from(point.extent).is_ok_and(|extent| extent < left);
    let points = finding.resume_points.iter().copied();
    finding.resume_points = points.filter(is_left).collect();
    if finding.resume_points.is_empty() {
        finding.confidence = Confidence::PartialOrThumbnail;
    }
    finding.declared_size.get_or_insert(whole.unwrap_or(found));
    true
}

/// Of the findings that begin at one byte the strongest comes first, so that it is the one kept.
/// Of a picture that is not whole, the parts on both sides of a gap show more than one of them.
/// Of two parts, the file system knows where its own ends.
fn by_start_then_strength(a: &Finding, b: &Finding) -> cmp::Ordering {
    let strength = |finding: &Finding| {
        let is_rebuilt = finding.confidence == Confidence::Rebuilt;
        (finding.is_whole(), is_rebuilt, finding.confidence)
    };
    a.start()
        .cmp(&b.start())
        .then(strength(b).cmp(&strength(a)))
        .then(a.stage.cmp(&b.stage))
        .then(b.length().cmp(&a.length()))
        .then(a.format.cmp(&b.format))
        .then(a.extents.cmp(&b.extents))
}

/// Two files can share their first bytes and go on apart, where a file system copies on write.
/// Both are whole then. A thumbnail begins inside its parent and is another picture.
fn is_same_picture(weaker: &Finding, stronger: &Finding) -> bool {
    let is_whole_file = weaker.stage == Stage::Filesystem && weaker.is_whole();
    let is_own = is_whole_file || weaker.parent.is_some();
    weaker.extents == stronger.extents || weaker.start() == stronger.start() && !is_own
}

/// Gives `kept` what only `dropped` knew. A name and its folder go with the filesystem object they
/// were read from: on another one they would claim what stands nowhere on the medium.
fn inherit_metadata(kept: &mut Finding, dropped: &mut Finding) {
    // No picture is longer than its file: this one took the place of the file of the other.
    let is_of_another_file = |size| size < kept.length();
    if dropped.declared_size.is_some_and(is_of_another_file) {
        return;
    }
    let may_be_same_object =
        kept.source_object.is_none() || kept.source_object == dropped.source_object;
    if kept.name.is_none() && may_be_same_object {
        kept.name = dropped.name.take();
        kept.folder = dropped.folder.take();
        kept.source_object = dropped.source_object;
    } else if kept.source_object.is_none() && dropped.name.is_none() {
        kept.source_object = dropped.source_object;
    }
    if kept.source_object == dropped.source_object {
        if kept.timestamps.is_empty() {
            kept.timestamps = dropped.timestamps;
        }
        kept.declared_size = kept.declared_size.or(dropped.declared_size);
    }
    if kept.parent.is_none() && dropped.parent.is_some() {
        kept.parent = dropped.parent;
        // A thumbnail that carves on its own is still a thumbnail, and only metadata knows better.
        if kept.stage == Stage::Carve {
            kept.confidence = kept.confidence.min(dropped.confidence);
        }
    }
}

/// Drops the findings that lie inside another at least as strong. `findings` are in the order of
/// where they begin.
///
/// Each is compared only with those that have a run of bytes around its first one. Compared with
/// all the others, a carve that spans thousands of files would take hours on a real disk.
fn drop_covered(findings: &mut Vec<Finding>) {
    let mut runs: Vec<(ByteRange, usize)> = Vec::new();
    for (index, finding) in findings.iter().enumerate() {
        runs.extend(finding.extents.iter().map(|&extent| (extent, index)));
    }
    runs.sort_unstable();
    let mut runs = runs.into_iter().peekable();
    // Those that begin no later than the finding at hand, the one that ends last first.
    let mut begun: BTreeSet<(Reverse<ByteOffset>, usize)> = BTreeSet::new();

    let mut is_covered = Vec::with_capacity(findings.len());
    for (index, finding) in findings.iter().enumerate() {
        while let Some((run, owner)) = runs.next_if(|(run, _)| run.start <= finding.start()) {
            begun.insert((Reverse(run.end_saturating()), owner));
        }
        let first = finding.extents.first();
        let first_end = first.map_or(finding.start(), |extent| extent.end_saturating());
        let mut around = begun
            .iter()
            .take_while(|(Reverse(end), _)| *end >= first_end);
        let covers = |&(_, owner): &(_, usize)| {
            let other = &findings[owner];
            // Of two with the same bytes, the one that comes first stays.
            (Reverse(other.length()), owner) < (Reverse(finding.length()), index)
                && other.confidence >= finding.confidence
                && is_within(finding, other)
        };
        is_covered.push(finding.parent.is_none() && around.any(covers));
    }
    let mut is_covered = is_covered.into_iter();
    findings.retain(|_| is_covered.next() == Some(false));
}

/// Whether each extent of `finding` lies in one of `other`. What lies between two extents of a
/// file belongs to another.
fn is_within(finding: &Finding, other: &Finding) -> bool {
    let mut runs = other.extents.clone();
    runs.sort_unstable();
    finding.extents.iter().all(|extent| {
        let after = runs.partition_point(|run| run.start <= extent.start);
        let nearest = runs[..after].last();
        nearest.is_some_and(|run| run.contains(*extent))
    })
}

/// Bytes two consecutive chunks share, so that what lies across the boundary is
/// whole in one of them.
const CHUNK_OVERLAP_BYTES: usize = WINDOW_OVERLAP_BYTES;
const _: () = assert!(CHUNK_OVERLAP_BYTES >= MAX_SIGNATURE_BYTES);
const _: () = assert!(CHUNK_OVERLAP_BYTES >= BLOCK_BYTES);

/// Bytes of a chunk that every detector looks at before any of them goes on.
///
/// As many fit the cache of one processor, so they come out of memory once and
/// not once for each detector, which is most of what looking at them costs.
const DETECTION_WINDOW_BYTES: usize = 128 * 1024;

/// Bytes read at a time when a whole chunk fails to read, so that damage costs
/// what is around it and not a chunk.
const RETRY_BYTES: usize = 64 * 1024;

/// Most signature hits one worker keeps in a sweep.
///
/// They stay in memory until validation, and a medium filled with one repeated
/// signature must not exhaust it (`A-BOUNDED-ALLOC`). A 4 TB disk full of 3 MB
/// photographs holds fewer. The report says when the limit was reached.
const MAX_CANDIDATES_PER_WORKER: usize = 2_000_000;

/// One chunk of the medium on its way from the reader to a worker.
struct Chunk {
    start: ByteOffset,
    buf: Vec<u8>,
}

/// What one full-surface sweep found.
#[derive(Default)]
struct SweepResult {
    candidates: Vec<Candidate>,
    fs_structures: FsStructures,
    block_map: BlockMap,
    /// The limits it reached, each of which left out something of what it says.
    ceilings: BTreeSet<Ceiling>,
}

impl SweepResult {
    /// Adds what `part` of the medium, which begins at `start`, shows of what
    /// the `stages` of the run need.
    fn scan_window(&mut self, part: &[u8], start: ByteOffset, detector: &Detector, stages: Stages) {
        let (images, residue) = (&mut self.candidates, &mut self.fs_structures);
        if stages.carving
            && !detector.find_signatures(part, start, MAX_CANDIDATES_PER_WORKER, images)
        {
            self.ceilings.insert(Ceiling::Detection);
        }
        if stages.filesystem && !fs::scan_window(part, start, residue) {
            self.ceilings.insert(Ceiling::Metadata);
        }
        self.block_map.add_window(part, start);
    }
}

impl<V: Read + Seek + Send> Scan<'_, V> {
    /// Reads the medium once and detects, in parallel, what a buffer alone can
    /// show.
    fn sweep(&mut self) -> SweepResult {
        self.progress.emit(ScanEvent::StageStarted {
            stage: Stage::Carve,
            unit: Unit::Bytes,
            total: self.range.len,
        });

        let depth = self.config.queue_depth();
        let (free_tx, free_rx) = crossbeam_channel::bounded::<Vec<u8>>(depth);
        for _ in 0..depth {
            // A send into a channel with free capacity cannot fail.
            let _ = free_tx.send(Vec::new());
        }
        let (chunk_tx, chunk_rx) = crossbeam_channel::bounded::<Chunk>(depth);

        let mut swept = thread::scope(|scope| {
            let (stages, control) = (self.config.stages, self.control);
            let mut workers = Vec::with_capacity(self.config.workers.get());
            for _ in 0..self.config.workers.get() {
                let (chunks, recycle) = (chunk_rx.clone(), free_tx.clone());
                workers.push(scope.spawn(move || {
                    let detector = Detector::new();
                    let mut found = SweepResult::default();
                    while let Ok(Chunk { start, buf }) = chunks.recv() {
                        if control.is_cancelled() {
                            break;
                        }
                        for from in (0..buf.len()).step_by(DETECTION_WINDOW_BYTES) {
                            let end = buf
                                .len()
                                .min(from + DETECTION_WINDOW_BYTES + CHUNK_OVERLAP_BYTES);
                            let part = &buf[from..end];
                            let start = ByteOffset::new(start.get() + from as u64);
                            found.scan_window(part, start, &detector, stages);
                        }
                        // A closed pool means that the reader is gone.
                        if recycle.send(buf).is_err() {
                            break;
                        }
                    }
                    found
                }));
            }
            // Only the workers may hold these, or the reader waits on itself.
            drop(chunk_rx);
            drop(free_tx);

            self.read_chunks(&chunk_tx, &free_rx);
            drop(chunk_tx);

            let mut all = SweepResult::default();
            for worker in workers {
                // A worker that panicked met a bug, and a surface searched in
                // part must not pass for a whole one.
                let found = worker
                    .join()
                    .unwrap_or_else(|bug| panic::resume_unwind(bug));
                all.candidates.extend(found.candidates);
                all.fs_structures.merge(found.fs_structures);
                all.block_map.merge(found.block_map);
                all.ceilings.extend(found.ceilings);
            }
            all
        });

        swept.candidates.sort_unstable();
        swept.candidates.dedup();
        swept.fs_structures.normalize();
        swept.block_map.normalize();
        self.report.coverage.ceilings.extend(&swept.ceilings);
        self.progress.emit(ScanEvent::StageFinished {
            stage: Stage::Carve,
            findings: swept.candidates.len() as u64,
        });
        swept
    }

    /// The sequential reader: during the sweep, nothing else touches the
    /// medium.
    fn read_chunks(&mut self, chunks: &Sender<Chunk>, pool: &Receiver<Vec<u8>>) {
        let (start, end) = (self.range.start.get(), self.range.end_saturating().get());
        let mut pos = start;
        // How many of the damaged ranges were told of.
        let mut told = 0;
        while pos < end {
            if !self.control.wait_while_paused(self.progress) {
                break;
            }
            let Ok(mut buf) = pool.recv() else {
                break;
            };
            let want = usize::try_from(end - pos)
                .unwrap_or(usize::MAX)
                .min(self.config.chunk_bytes);
            // Not cleared first: a buffer from the pool has this length
            // already, and clearing it would write a chunk of zeros for
            // nothing. `fill_chunk` writes every byte.
            buf.resize(want, 0);
            self.fill_chunk(pos, &mut buf);

            let chunk = Chunk {
                start: ByteOffset::new(pos),
                buf,
            };
            if chunks.send(chunk).is_err() {
                break;
            }
            let read_to = pos.saturating_add(want as u64);
            self.report.coverage.bytes_swept = read_to - start;
            self.progress.emit(ScanEvent::StageProgress {
                stage: Stage::Carve,
                unit: Unit::Bytes,
                done: read_to - start,
                total: self.range.len,
            });
            if read_to >= end {
                break;
            }
            // A chunk is larger than the overlap, or this would not advance.
            pos = read_to - CHUNK_OVERLAP_BYTES as u64;
            told = self.tell_of_damage(told, pos);
        }
        self.tell_of_damage(told, u64::MAX);
    }

    /// Fills `buf` from `at`, and records what the medium refused to give.
    ///
    /// That is filled with zeros. No artifact ever holds them, because a finding
    /// ends before the first recorded range it meets.
    fn fill_chunk(&mut self, at: u64, buf: &mut [u8]) {
        let view = &mut self.views[0];
        if read_exact_at(view, at, buf).is_ok() {
            return;
        }
        // Read again in small spans: what can be read is searched.
        let mut failed: Vec<Range<usize>> = Vec::new();
        for start in (0..buf.len()).step_by(RETRY_BYTES) {
            let end = buf.len().min(start + RETRY_BYTES);
            if read_exact_at(view, at + start as u64, &mut buf[start..end]).is_err() {
                match failed.last_mut() {
                    Some(before) if before.end == start => before.end = end,
                    _ => failed.push(start..end),
                }
            }
        }
        let failed = failed.into_iter();
        let damage: Vec<_> = failed
            .flat_map(|run| locate_unreadable_blocks(view, at, buf, run))
            .collect();
        for run in damage {
            buf[run.clone()].fill(0);
            let (start, end) = (at + run.start as u64, at + run.end as u64);
            let unreadable = &mut self.report.unreadable;
            // Of the last chunk its end was read again, and what does not read
            // can go on from there.
            let before = unreadable.pop_if(|before| before.end_saturating().get() >= start);
            let start = before.map_or(start, |before| before.start.get().min(start));
            let end = before.map_or(end, |before| before.end_saturating().get().max(end));
            unreadable.push(ByteRange::new(ByteOffset::new(start), end - start));
        }
    }

    /// Tells of the damaged ranges behind the first `told` that nothing from
    /// `next` on can make any longer, and returns how many were told of by then.
    fn tell_of_damage(&self, told: usize, next: u64) -> usize {
        let new = self.report.unreadable.iter().skip(told);
        let over = new.take_while(|range| range.end_saturating().get() < next);
        over.fold(told, |told, &range| {
            self.progress.emit(ScanEvent::RegionUnreadable { range });
            told + 1
        })
    }

    /// Drives every signature hit through its format's state machine. One that
    /// fails is counted and not reported: a magic number is no evidence.
    fn validate(&mut self, candidates: &[Candidate]) {
        // Announced even with nothing to do, so that a client sees every stage.
        let counter = StageProgress::start(
            self.control,
            self.progress,
            Stage::Validation,
            candidates.len() as u64,
            Unit::Items,
        );
        let medium_end = self.range.end_saturating().get();
        // What a file system gave back whole may lie in pieces. A decoder that
        // reads on past the first breaks off, or ends in what is not its file.
        let whole: HashSet<ByteOffset> = self
            .findings
            .iter()
            .filter(|finding| finding.confidence != Confidence::PartialOrThumbnail)
            .map(Finding::start)
            .collect();
        let damage = self.unreadable();
        let (volumes, floor) = (&*self.report.volumes, self.config.min_long_side);
        let views = self.views.iter_mut();
        let mut workers: Vec<_> = views
            .map(|view| Validator {
                view: CachedView::new(view, &damage),
                recovered: &whole,
                unreadable: &damage,
                volumes,
                min_long_side: floor,
                scratch: Scratch::new(),
                findings: Vec::new(),
                broken: Vec::new(),
                discontinuous: Vec::new(),
                cut_by_unreadable: Vec::new(),
                rejected: 0,
            })
            .collect();
        for_each_parallel(
            candidates,
            &mut workers,
            || !self.control.wait_while_paused(self.progress),
            |worker, _, candidate| {
                worker.validate(*candidate, medium_end);
                counter.step();
            },
        );

        let (mut found, mut broken, mut cut) = (Vec::new(), Vec::new(), Vec::new());
        let mut torn: Vec<ByteRange> = Vec::new();
        for worker in workers {
            found.extend(worker.findings);
            broken.extend(worker.broken);
            torn.extend(worker.discontinuous);
            cut.extend(worker.cut_by_unreadable);
            self.report.rejected_candidates += worker.rejected;
        }
        self.report.coverage.dropped_unreadable += cut.len() as u64;
        // Damage is no more than a hole in a photograph, whose end can lie behind
        // it. The chunks of a PNG are of no use without those before them.
        let (photographs, others): (Vec<BrokenImage>, Vec<BrokenImage>) = cut
            .into_iter()
            .partition(|broken| broken.format == Format::Jpeg);
        broken.extend(photographs);
        // The stage after this must not depend on which worker finished first.
        broken.sort_unstable_by_key(|entry: &BrokenImage| (entry.start, entry.break_at));
        self.report.fragmentation = broken;
        self.discontinuous = torn.into_iter().map(|image| (image.start, image)).collect();
        self.progress.emit(ScanEvent::StageFinished {
            stage: Stage::Validation,
            findings: found.len() as u64,
        });
        self.findings.extend(found);
        self.report_decoded_prefixes(&others);
    }
}

/// What does not read of the `failed` part of `buf`, which lies at `at` on the
/// medium. The rest of it is read into `buf`.
///
/// It is read a block at a time. Behind one that fails the next is tried, then the
/// one two further, then four, and from the first that reads it goes back to where
/// the damage ends. So a thousand bad blocks in a row cost no more than eleven failed
/// reads, each of which can take a disk seconds. What reads between two bad places is
/// found unless it is shorter than the first of them.
fn locate_unreadable_blocks<V: Read + Seek>(
    view: &mut V,
    at: u64,
    buf: &mut [u8],
    failed: Range<usize>,
) -> Vec<Range<usize>> {
    // Blocks as a disk counts them, which writes and loses them whole.
    let into = usize::try_from(at % BLOCK_BYTES as u64).unwrap_or(0);
    let start_of = |block: usize| {
        let start = (block * BLOCK_BYTES).saturating_sub(into);
        start.clamp(failed.start, failed.end)
    };
    let mut reads = |block: usize| {
        let part = start_of(block)..start_of(block + 1);
        read_exact_at(view, at + part.start as u64, &mut buf[part]).is_ok()
    };
    let end = (into + failed.end).div_ceil(BLOCK_BYTES);
    let mut block = (into + failed.start) / BLOCK_BYTES;
    let mut damage = Vec::new();
    while block < end {
        if reads(block) {
            block += 1;
            continue;
        }
        let (mut last, mut step) = (block, 1);
        while last + step < end && !reads(last + step) {
            last += step;
            step *= 2;
        }
        let ahead = end.min(last + step);
        let mut behind = ahead;
        while behind > last + 1 && reads(behind - 1) {
            behind -= 1;
        }
        damage.push(start_of(block)..start_of(behind));
        block = ahead + 1;
    }
    damage
}

/// One validating thread: its view of the medium, its working memory and what
/// it found.
struct Validator<'a, V> {
    view: CachedView<'a, V>,
    /// Where the images begin that are recovered already.
    recovered: &'a HashSet<ByteOffset>,
    /// What the sweep could not read.
    unreadable: &'a Spans,
    /// The volumes there are and were, on whose clusters files begin.
    volumes: &'a [Volume],
    /// Pixels on the long side of the smallest image that is searched for.
    min_long_side: u32,
    scratch: Scratch,
    /// The images that validated, and the thumbnails that did.
    findings: Vec<Finding>,
    /// The images that broke off, for reassembly to look for the rest.
    broken: Vec<BrokenImage>,
    /// The whole ones that are among them all the same.
    discontinuous: Vec<ByteRange>,
    /// The images that end at bytes that do not read. What comes next of them
    /// lies there.
    cut_by_unreadable: Vec<BrokenImage>,
    /// Candidates that produced no finding at all.
    rejected: u64,
}

impl<V: Read + Seek> Validator<'_, V> {
    /// Validates one candidate. One that breaks off is left for reassembly, and
    /// may still carry a thumbnail.
    fn validate(&mut self, candidate: Candidate, medium_end: u64) {
        let Candidate {
            offset: start,
            format,
        } = candidate;
        let mut limit = medium_end.min(start.get().saturating_add(carve::MAX_IMAGE_BYTES));
        let is_recovered = self.recovered.contains(&start);
        let before = self.findings.len();
        if !is_recovered {
            let known = self.unreadable.next_covered(start.get());
            let (view, scratch) = (&mut self.view, &mut self.scratch);
            let (verdict, readable) =
                validate_within_readable(format, view, start, limit, known, scratch);
            match verdict {
                Verdict::Whole(length) => {
                    let image = ByteRange::new(start, length);
                    if format == Format::Jpeg {
                        let (view, scratch) = (&mut self.view, &mut self.scratch);
                        let torn = photographs::find_break(
                            view,
                            image,
                            self.volumes,
                            self.min_long_side,
                            scratch,
                        );
                        self.discontinuous.extend(torn.map(|_| image));
                        self.broken.extend(torn);
                    }
                    self.findings.push(Finding::new(
                        format,
                        Stage::Carve,
                        Confidence::ContiguousCarve,
                        [image],
                    ));
                }
                Verdict::Broken(broken)
                    if readable < limit && broken.break_at.get() == readable =>
                {
                    self.cut_by_unreadable.push(broken);
                }
                Verdict::Broken(broken) => self.broken.push(broken),
                Verdict::NotAnImage => {}
            }
            limit = readable;
        }
        if format == Format::Jpeg
            && let Ok(Some(thumbnail)) =
                jpeg::thumbnail(&mut self.view, start, limit, &mut self.scratch)
        {
            self.findings.push(Finding {
                parent: Some(start),
                ..Finding::new(
                    Format::Jpeg,
                    Stage::Carve,
                    Confidence::PartialOrThumbnail,
                    [thumbnail],
                )
            });
        }
        if self.findings.len() == before && !is_recovered {
            self.rejected += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read, Seek, SeekFrom};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use super::{
        CACHE_BLOCK_BYTES, CachedView, MAX_CACHED_BLOCKS, MAX_SILENCE_MS, StageProgress,
        consolidate,
    };
    use crate::finding::{
        ByteOffset, ByteRange, Confidence, Finding, Format, ResumePoint, Spans, Stage,
    };
    use crate::fixture::Reads;
    use crate::session::{Control, ProgressSink, ScanEvent, Unit};

    /// Counts what a stage said, for tests about when it speaks.
    #[derive(Default)]
    struct Spoken {
        progress: AtomicU64,
        last: Mutex<Option<(Unit, u64, u64)>>,
    }

    impl Spoken {
        fn count(&self) -> u64 {
            self.progress.load(Ordering::Relaxed)
        }

        fn last(&self) -> Option<(Unit, u64, u64)> {
            *self.last.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl ProgressSink for Spoken {
        fn emit(&self, event: ScanEvent) {
            if let ScanEvent::StageProgress {
                unit, done, total, ..
            } = event
            {
                self.progress.fetch_add(1, Ordering::Relaxed);
                *self.last.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some((unit, done, total));
            }
        }
    }

    /// A field run spent 4,112 s on a single item.
    #[test]
    fn a_tick_speaks_for_a_stage_that_has_not_finished_an_item() {
        let (control, sink) = (Control::default(), Spoken::default());
        let mut counter =
            StageProgress::until(&control, &sink, Stage::Reassembly, Duration::from_mins(10));

        // Nothing yet: the stage has only just begun and has nothing to add.
        counter.tick();
        assert_eq!(counter.done.load(Ordering::Relaxed), 0, "no item finished");
        assert_eq!(sink.count(), 0, "a stage that just started has said enough");

        // Quiet for longer than the interval now, and still no step taken.
        counter.started -= Duration::from_millis(MAX_SILENCE_MS + 1);
        counter.tick();
        assert_eq!(
            sink.count(),
            1,
            "the clock, not the work, is what makes a deadline-bounded stage speak"
        );
        assert_eq!(
            counter.done.load(Ordering::Relaxed),
            0,
            "a tick is not a step"
        );

        let (unit, done, total) = sink.last().expect("the tick reported");
        assert_eq!(unit, Unit::Seconds, "a budget is spoken of in seconds");
        assert_eq!(total, 600, "the denominator is the budget");
        assert!(
            done >= 5,
            "elapsed is what was spent, not what was finished: {done}"
        );

        // And it does not repeat itself inside one interval.
        counter.tick();
        assert_eq!(sink.count(), 1, "one caller wins the interval");
    }

    /// A run paused overnight has all of its budget left in the morning.
    #[test]
    fn time_spent_paused_is_not_taken_from_a_budget() {
        let (control, sink) = (Control::default(), Spoken::default());
        let mut counter =
            StageProgress::until(&control, &sink, Stage::Reassembly, Duration::from_mins(10));
        counter.started -= Duration::from_hours(8);
        assert!(counter.is_out_of_time(), "the premise: hours went by");

        control.pretend_paused_for(Duration::from_mins(8 * 60 - 1));
        assert!(!counter.is_out_of_time());
        counter.tick();
        let (_, done, _) = sink.last().expect("the tick reported");
        assert!(
            (60..120).contains(&done),
            "one minute of searching reported as {done} seconds"
        );
    }

    #[test]
    fn a_stage_that_overran_its_budget_reports_it_full_and_not_past_full() {
        let (control, sink) = (Control::default(), Spoken::default());
        let mut counter =
            StageProgress::until(&control, &sink, Stage::Reassembly, Duration::from_secs(10));

        counter.started -= Duration::from_secs(90);
        counter.tick();

        let (_, done, total) = sink.last().expect("the tick reported");
        assert_eq!(
            (done, total),
            (10, 10),
            "a bar past its end reports a run that overshot as one still going"
        );
    }

    #[test]
    fn a_view_that_keeps_blocks_reads_as_the_medium_does() {
        let len = 5 * CACHE_BLOCK_BYTES + 777;
        let medium: Vec<u8> = (0..len).map(|at| at.to_le_bytes()[at % 3]).collect();
        let bad = 2 * CACHE_BLOCK_BYTES as u64 + 10;
        let mut damage = Spans::default();
        damage.insert(bad..bad + 512);
        let reads = Reads::new();
        let mut inner = reads.watching(Cursor::new(&medium));
        let mut view = CachedView::new(&mut inner, &damage);

        let mut read_at = |at: usize, len: usize| {
            let mut bytes = vec![0; len];
            view.seek(SeekFrom::Start(at as u64)).expect("a place");
            let mut filled = 0;
            while let Ok(read @ 1..) = view.read(&mut bytes[filled..]) {
                filled += read;
            }
            bytes.truncate(filled);
            bytes
        };
        for (at, len) in [
            (0, 10),
            (CACHE_BLOCK_BYTES - 5, 10),
            (4 * CACHE_BLOCK_BYTES, 3 * CACHE_BLOCK_BYTES),
        ] {
            let end = medium.len().min(at + len);
            assert_eq!(read_at(at, len), medium[at..end], "{len} from {at}");
        }
        // The medium is asked itself for what lies beside the damage.
        assert_eq!(
            read_at(2 * CACHE_BLOCK_BYTES, 10),
            medium[2 * CACHE_BLOCK_BYTES..][..10]
        );
        let before = reads.bytes();
        assert_eq!(read_at(20, 100), medium[20..120]);
        assert_eq!(reads.bytes(), before, "it is kept");
    }

    #[test]
    fn a_view_gives_up_the_block_that_was_asked_for_least_lately() {
        let medium = vec![7; (MAX_CACHED_BLOCKS + 1) * CACHE_BLOCK_BYTES];
        let (reads, damage) = (Reads::new(), Spans::default());
        let mut inner = reads.watching(Cursor::new(&medium));
        let mut view = CachedView::new(&mut inner, &damage);
        let start = |index: usize| (index * CACHE_BLOCK_BYTES) as u64;
        view.fetch(0..start(MAX_CACHED_BLOCKS));
        view.block(0);
        view.block(start(MAX_CACHED_BLOCKS));

        let before = reads.bytes();
        view.block(0);
        assert_eq!(reads.bytes(), before);
        view.block(start(1));
        assert_eq!(reads.bytes(), before + CACHE_BLOCK_BYTES as u64);
    }

    /// Merges findings the way a scan does.
    fn merged(mut findings: Vec<Finding>) -> Vec<Finding> {
        consolidate(&mut findings, &[]);
        findings
    }

    /// A carved picture at this tier, in `extents` of a start and a length.
    fn finding(confidence: Confidence, extents: &[(u64, u64)]) -> Finding {
        let extents = extents.iter();
        let extents: Vec<ByteRange> = extents
            .map(|&(start, len)| ByteRange::new(ByteOffset::new(start), len))
            .collect();
        Finding::new(Format::Jpeg, Stage::Carve, confidence, extents)
    }

    #[test]
    fn a_picture_ends_before_the_first_damage_it_meets() {
        let damage = [ByteRange::new(ByteOffset::new(100), 10)];
        // Its pieces are not in the order of the medium.
        let mut findings = vec![
            finding(Confidence::FsMetadata, &[(200, 10), (95, 10), (300, 10)]),
            finding(Confidence::ContiguousCarve, &[(110, 10)]),
            finding(Confidence::ContiguousCarve, &[(105, 60)]),
        ];
        let whole = findings[1].clone();

        assert_eq!(consolidate(&mut findings, &damage), 2);

        let head = Finding {
            declared_size: Some(30),
            ..finding(Confidence::PartialOrThumbnail, &[(200, 10), (95, 5)])
        };
        assert_eq!(findings, [whole, head]);
    }

    /// A photograph with a gap in it, behind which it goes on with its second extent.
    fn rebuilt() -> Finding {
        let rest = ResumePoint {
            extent: 1,
            mcu_index: 700,
            skipped_bits: 3,
            dc_values: [1, -2, 3, 0],
        };
        Finding {
            stage: Stage::Reassembly,
            resume_points: [rest].into(),
            ..finding(Confidence::Rebuilt, &[(0, 100), (300, 50)])
        }
    }

    #[test]
    fn a_photograph_with_a_gap_keeps_the_part_behind_it_that_reads() {
        for (bad, extents, confidence) in [
            (320, &[(0, 100), (300, 20)][..], Confidence::Rebuilt),
            (300, &[(0, 100)], Confidence::PartialOrThumbnail),
            (40, &[(0, 40)], Confidence::PartialOrThumbnail),
        ] {
            let damage = [ByteRange::new(ByteOffset::new(bad), 10)];
            let mut findings = vec![rebuilt()];
            assert_eq!(consolidate(&mut findings, &damage), 1);
            let left = extents.len();
            let expected = Finding {
                resume_points: rebuilt().resume_points[..left - 1].into(),
                declared_size: Some(350),
                stage: Stage::Reassembly,
                ..finding(confidence, extents)
            };
            assert_eq!(findings, [expected], "{bad}");
        }
    }

    /// The file system knows the file, and the search what is left of its picture.
    #[test]
    fn a_photograph_with_a_gap_has_the_name_of_the_file_that_begins_there() {
        let named = Finding {
            stage: Stage::Filesystem,
            name: Some("IMG_4471.JPG".into()),
            folder: Some("/DCIM/100CANON".into()),
            source_object: Some(100),
            declared_size: Some(350),
            ..finding(Confidence::PartialOrThumbnail, &[(0, 200)])
        };
        let [only] = &*merged(vec![named.clone(), rebuilt()]) else {
            panic!("one photograph");
        };
        assert_eq!(
            (only.confidence, only.name.as_ref()),
            (Confidence::Rebuilt, named.name.as_ref())
        );
        assert_eq!(
            (&only.folder, only.source_object),
            (&named.folder, Some(100))
        );
        assert_eq!(only.missing_bytes(), 200, "what lies between the two parts");

        // All of it is more than what is left of it.
        let whole = finding(Confidence::Reassembled, &[(0, 100), (900, 250)]);
        assert_eq!(merged(vec![rebuilt(), whole.clone()]), [whole]);
    }

    #[test]
    fn a_name_is_never_reported_against_a_different_filesystem_object() {
        // One is named, the other is not, and they come from different objects.
        let named = Finding {
            name: Some("IMG_4471.JPG".into()),
            source_object: Some(100),
            ..finding(Confidence::FsMetadata, &[(4096, 16)])
        };
        let anonymous = Finding {
            name: None,
            source_object: Some(250),
            ..named.clone()
        };

        let merged = merged(vec![anonymous, named]);

        let [only] = merged.as_slice() else {
            panic!("identical extents collapse to one finding");
        };
        assert!(
            only.name.is_none() || only.source_object == Some(100),
            "a recovered name must stay with the object it was read from, got \
             name on object {:?}",
            only.source_object
        );
    }

    #[test]
    fn a_name_comes_with_the_folder_that_had_it() {
        let named = Finding {
            name: Some("IMG_4471.JPG".into()),
            folder: Some("/DCIM/100CANON".into()),
            source_object: Some(100),
            ..finding(Confidence::Reassembled, &[(4096, 16)])
        };
        // The one that stays was carved, or read from the same object.
        for source_object in [None, Some(100)] {
            let nameless = Finding {
                source_object,
                ..finding(Confidence::ContiguousCarve, &[(4096, 16)])
            };
            let merged = merged(vec![named.clone(), nameless]);
            let [only] = merged.as_slice() else {
                panic!("identical extents collapse to one finding");
            };
            assert_eq!(only.confidence, Confidence::ContiguousCarve);
            assert_eq!(only.name, named.name);
            assert_eq!(only.folder, named.folder);
        }
    }

    #[test]
    fn only_what_lies_in_the_pieces_of_a_file_is_part_of_it() {
        let whole = finding(Confidence::FsMetadata, &[(8192, 4096), (0, 4096)]);
        for (extents, is_part) in [
            (vec![(8192, 4096)], true),
            (vec![(100, 50)], true),
            (vec![(100, 50), (8192, 10)], true),
            // Another file had the clusters between, and one may run across.
            (vec![(4096, 4096)], false),
            (vec![(4000, 200)], false),
            (vec![(100, 50), (5000, 10)], false),
            // The same bytes, put together otherwise.
            (vec![(0, 4096), (8192, 4096)], true),
        ] {
            let other = finding(Confidence::FsMetadata, &extents);
            let kept = merged(vec![other, whole.clone()]);
            assert_eq!(kept.len(), if is_part { 1 } else { 2 }, "{extents:?}");
        }
        // Weaker evidence covers nothing.
        let carved = finding(Confidence::ContiguousCarve, &[(0, 12288)]);
        assert_eq!(merged(vec![carved, whole]).len(), 2);
    }

    #[test]
    fn two_whole_files_can_begin_at_one_byte() {
        let file = |confidence, extents: &[(u64, u64)]| Finding {
            stage: Stage::Filesystem,
            ..finding(confidence, extents)
        };
        // A copy shares what was not changed in it.
        let original = file(Confidence::FsMetadata, &[(0, 8192)]);
        let copy = file(Confidence::FsMetadata, &[(0, 4096), (20480, 4096)]);
        let part = file(Confidence::PartialOrThumbnail, &[(0, 4096), (12288, 4096)]);

        let kept = merged(vec![part, original.clone(), copy.clone()]);

        assert_eq!(kept, [copy, original]);
    }

    /// A carve that runs across `count` files the file system named. It is weaker
    /// evidence than they are, so it covers none of them and all are kept.
    fn spanning_carve_over_named_files(count: u64) -> Vec<Finding> {
        let carve = finding(Confidence::ContiguousCarve, &[(0, count * 4096 + 4096)]);
        let files =
            (0..count).map(|index| finding(Confidence::FsMetadata, &[(index * 4096 + 16, 512)]));
        [carve].into_iter().chain(files).collect()
    }

    #[test]
    fn merging_scales_with_the_findings_rather_than_their_square() {
        // As many findings either way, on one medium or on several. Both take
        // about as long, so a busy machine holds up one as much as the other.
        const ALL: u64 = 32_000;
        let time = |count: u64| {
            let media = (0..ALL / count).map(|_| spanning_carve_over_named_files(count));
            let media: Vec<_> = media.collect();
            let at = Instant::now();
            for findings in media {
                assert_eq!(merged(findings).len() as u64, count + 1);
            }
            at.elapsed().as_secs_f64()
        };
        let fastest = |count| (0..5).map(|_| time(count)).fold(f64::INFINITY, f64::min);
        let apart = fastest(1_000).max(f64::MIN_POSITIVE);
        let together = fastest(ALL);

        // Were each compared with all the others, there would be 32 times the
        // work when they are together.
        let growth = together / apart;
        assert!(
            growth < 12.0,
            "as many findings cost {growth:.0} times the work on one medium, which is the \
             shape of a quadratic search, not a linear one"
        );
    }
}
