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

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{iter, thread};

use crate::ScanError;
use crate::carve::blocks::Surface;
use crate::carve::{self, Scratch, Verdict};
use crate::finding::{
    ArtifactSink, ByteOffset, ByteRange, Confidence, Finding, Format, ResumePoint, Spans, Stage,
    read_up_to,
};
use crate::manifest::Manifest;
use crate::session::{Control, Medium, ProgressSink, ScanConfig, ScanEvent, ScanReport, Unit};

mod election;
mod filesystem;
mod inventory;
mod orphans;
mod output;
mod photographs;
mod reassembly;
mod sweep;

use inventory::Inventory;

/// Bytes of a sector, and the smallest allocation unit of any file system.
const SECTOR: u64 = 512;

/// One scan under way: what it was asked for, what it reads, and what it has
/// found. Each stage is a method on it, in the file named for it.
struct Run<'a, V> {
    config: &'a ScanConfig,
    control: &'a Control,
    progress: &'a dyn ProgressSink,
    /// Independent views of the medium, never none.
    views: Vec<V>,
    medium_len: u64,
    /// The bytes this scan covers.
    range: ByteRange,
    /// What the blocks of the medium look like, when this run swept it.
    surface: Option<Surface>,
    /// Bytes that the files of the volumes of today have, or an image that came
    /// back in the run that this one goes on from.
    in_use: Spans,
    /// The pictures that are known to have been there.
    inventory: Inventory,
    /// Images that are whole as they lie and yet break somewhere, by where they
    /// begin ([`photographs::torn`]).
    torn: HashMap<ByteOffset, ByteRange>,
    /// Where photographs begin whose header reads the data of others.
    lenders: Vec<ByteOffset>,
    report: ScanReport,
    findings: Vec<Finding>,
}

impl<V> Run<'_, V> {
    /// What the sweep could not read.
    fn damage(&self) -> Spans {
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
    let mut run = Run {
        config,
        control,
        progress,
        range: config.range_within(medium.len),
        medium_len: medium.len,
        views: medium.views,
        surface: None,
        in_use: Spans::default(),
        inventory: Inventory::default(),
        torn: HashMap::new(),
        lenders: Vec::new(),
        report: ScanReport::default(),
        findings: Vec::new(),
    };
    if let Some(earlier) = earlier {
        run.go_on_from(earlier);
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
        run.surface = Some(swept.surface);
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
fn share_out<T: Sync, W: Send>(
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
fn answers<T: Sync, W: Send, A: Send>(
    items: &[T],
    workers: &mut [W],
    counter: &Counter<'_>,
    work: impl Fn(&mut W, &T) -> A + Sync,
) -> Vec<Option<A>> {
    let workers = workers.iter_mut();
    let mut workers: Vec<_> = workers.map(|worker| (worker, Vec::new())).collect();
    share_out(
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
fn judge<R: Read + Seek>(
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
struct Cached<'a, V> {
    view: &'a mut V,
    /// What is not worth another try, which can take a failing disk seconds.
    damage: &'a Spans,
    blocks: Vec<Block>,
    /// How often one of them was asked for.
    asked: u64,
    at: u64,
}

struct Block {
    start: u64,
    /// Fewer than a whole block has where the medium ends and where damage
    /// begins, and none when it does not read.
    bytes: Vec<u8>,
    /// When it was asked for last.
    asked: u64,
}

/// Bytes of a block of a [`Cached`] view.
const CACHED_BYTES: usize = 64 * 1024;

/// Blocks that it keeps, 12 MB of them: all of an ordinary photograph, or those
/// of what the search for photographs reads in one go, and half as many again.
const CACHED_BLOCKS: usize = 192;

impl<'a, V: Read + Seek> Cached<'a, V> {
    fn new(view: &'a mut V, damage: &'a Spans) -> Self {
        Self {
            view,
            damage,
            blocks: Vec::new(),
            asked: 0,
            at: 0,
        }
    }

    /// Reads the blocks of `range`, in their order, while no other thread does so in the
    /// same `turn`. A disk is fastest that way.
    fn fetch_in(&mut self, turn: &Mutex<()>, range: Range<u64>) {
        let _its_turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        self.fetch(range);
    }

    /// Reads the blocks of `range`, in their order.
    fn fetch(&mut self, range: Range<u64>) {
        let first = range.start - range.start % CACHED_BYTES as u64;
        for start in (first..range.end).step_by(CACHED_BYTES) {
            self.block(start);
        }
    }

    /// The block that begins at `start`, as far as it reads.
    fn block(&mut self, start: u64) -> &[u8] {
        let known = self.blocks.iter().position(|block| block.start == start);
        let index = known.unwrap_or_else(|| self.read_block(start));
        self.asked += 1;
        let block = &mut self.blocks[index];
        block.asked = self.asked;
        &block.bytes
    }

    /// Reads the block that begins at `start`, and says which one it is now. When
    /// there are enough, it takes the place of the one that was asked for least
    /// lately.
    fn read_block(&mut self, start: u64) -> usize {
        let index = if self.blocks.len() < CACHED_BLOCKS {
            self.blocks.push(Block {
                start,
                bytes: Vec::new(),
                asked: 0,
            });
            self.blocks.len() - 1
        } else {
            let oldest = (0..CACHED_BLOCKS).min_by_key(|&index| self.blocks[index].asked);
            oldest.unwrap_or(0)
        };
        let block = &mut self.blocks[index];
        block.start = start;
        let sound = usize::try_from(self.damage.next_covered(start) - start);
        block
            .bytes
            .resize(CACHED_BYTES.min(sound.unwrap_or(CACHED_BYTES)), 0);
        let filled = read_up_to(self.view, start, &mut block.bytes).unwrap_or(0);
        block.bytes.truncate(filled);
        index
    }
}

impl<V: Read + Seek> Read for Cached<'_, V> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let within = self.at % CACHED_BYTES as u64;
        let block = self.block(self.at - within);
        let within = usize::try_from(within).unwrap_or(usize::MAX);
        let mut rest = block.get(within..).unwrap_or_default();
        let mut read = rest.read(buf)?;
        if read == 0 {
            // The medium ends here, or what comes next lies behind damage, or in a
            // block that does not read. Some of that may.
            let sound = usize::try_from(self.damage.next_covered(self.at) - self.at);
            let sound = buf.len().min(sound.unwrap_or(usize::MAX));
            if sound == 0 && !buf.is_empty() {
                return Err(io::Error::other("these bytes did not read before"));
            }
            self.view.seek(SeekFrom::Start(self.at))?;
            read = self.view.read(&mut buf[..sound])?;
        }
        self.at = self.at.saturating_add(read as u64);
        Ok(read)
    }
}

impl<V: Read + Seek> Seek for Cached<'_, V> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.at = match pos {
            SeekFrom::Start(at) => at,
            // Only the medium knows where it ends.
            SeekFrom::End(_) => self.view.seek(pos)?,
            SeekFrom::Current(delta) => {
                let at = self.at.checked_add_signed(delta);
                at.ok_or(io::ErrorKind::InvalidInput)?
            }
        };
        Ok(self.at)
    }
}

/// Most progress events a stage counted in items emits, so that a million
/// candidates are not a million events (`M-LOG-OVERHEAD`). A progress bar still
/// moves smoothly.
const PROGRESS_STEPS: u64 = 200;

/// Longest a stage may work without saying so, in milliseconds.
///
/// An item of reassembly can take a hundred times as long as the next, so the
/// steps above may lie hours apart. A stage that is silent for that long looks
/// stalled.
const PROGRESS_INTERVAL_MS: u64 = 5_000;

/// What a stage's progress is measured against.
#[derive(Clone, Copy, Debug)]
enum Bound {
    /// An amount of work, advanced by [`Counter::step`].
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
struct Counter<'a> {
    control: &'a Control,
    progress: &'a dyn ProgressSink,
    stage: Stage,
    bound: Bound,
    done: AtomicU64,
    /// When the stage began, and how long the run had been paused by then.
    started: Instant,
    paused_before: Duration,
    /// How far into the stage, in milliseconds, the last event went out.
    spoke_at: AtomicU64,
}

impl<'a> Counter<'a> {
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
            stride: total.div_ceil(PROGRESS_STEPS).max(1),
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
            spoke_at: AtomicU64::new(0),
        }
    }

    /// Records one item handled. Reports at every stride, at the end, and when
    /// the stage has been quiet for [`PROGRESS_INTERVAL_MS`].
    fn step(&self) {
        let done = self.done.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        if let Bound::Work { total, stride, .. } = self.bound
            && (done.is_multiple_of(stride) || done == total)
        {
            self.report(done);
        } else {
            self.report_if_quiet(done);
        }
    }

    /// Reports without advancing, for whoever watches the clock: one item can
    /// take tens of minutes.
    fn tick(&self) {
        self.report_if_quiet(self.done.load(Ordering::Relaxed));
    }

    /// Reports if nothing has for [`PROGRESS_INTERVAL_MS`]. Of several callers
    /// one speaks, and the others go back to work.
    fn report_if_quiet(&self, done: u64) {
        let now = self.millis();
        if now.saturating_sub(self.spoke_at.load(Ordering::Relaxed)) < PROGRESS_INTERVAL_MS {
            return;
        }
        let last = self.spoke_at.swap(now, Ordering::AcqRel);
        if now.saturating_sub(last) >= PROGRESS_INTERVAL_MS {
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

    fn millis(&self) -> u64 {
        u64::try_from(self.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn report(&self, done: u64) {
        self.spoke_at.store(self.millis(), Ordering::Relaxed);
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

/// Drops what cannot be reported and orders the rest.
///
/// Two stages often find the same image: the filesystem names it, and carving
/// finds its signature. The strongest evidence for each set of bytes is kept.
/// Duplicates by content come later, because telling them takes the bytes.
///
/// What goes, in this order: findings without bytes, findings the medium could
/// not read, all but the strongest of those that begin at one byte, and
/// findings inside another at least as strong. An embedded thumbnail stays,
/// because it always lies inside its parent and is another picture.
///
/// Returns how many were lost to unreadable bytes, so that a damaged medium
/// does not read like an empty one (`A-CONFIDENCE-HONEST`). The order is total
/// over the findings' own fields, so two runs write the same manifest.
pub(crate) fn consolidate(findings: &mut Vec<Finding>, unreadable: &[ByteRange]) -> u64 {
    let unreadable: Spans = unreadable.iter().copied().collect();
    let mut dropped_unreadable = 0_u64;
    findings.retain_mut(|finding| {
        let (held, whole) = (finding.length(), finding.file_length());
        finding.extents = unreadable.uncovered_prefix(&finding.extents).into();
        if finding.length() < held {
            // What lies before the damage reads and is the beginning of the
            // picture. Nothing is padded, and the length the whole should have
            // states what is missing.
            dropped_unreadable += 1;
            let left = finding.extents.len();
            let is_there =
                |rest: &&ResumePoint| usize::try_from(rest.extent).is_ok_and(|at| at < left);
            finding.resume_points = finding
                .resume_points
                .iter()
                .filter(is_there)
                .copied()
                .collect();
            if finding.resume_points.is_empty() {
                finding.confidence = Confidence::PartialOrThumbnail;
            }
            finding.declared_size.get_or_insert(whole.unwrap_or(held));
        }
        finding.length() > 0
    });

    // Of a picture that is not whole, the parts on both sides of what is gone show
    // more than one of them does.
    let strength = |finding: &Finding| {
        let confidence = finding.confidence;
        let is_whole = confidence > Confidence::PartialOrThumbnail;
        (is_whole, confidence == Confidence::Rebuilt, confidence)
    };
    findings.sort_by(|a, b| {
        a.start()
            .cmp(&b.start())
            // Strongest evidence first, so it is the one kept. Of two parts of a
            // picture, the file system knows where its own ends.
            .then(strength(b).cmp(&strength(a)))
            .then(a.stage.cmp(&b.stage))
            .then(b.length().cmp(&a.length()))
            .then(a.format.cmp(&b.format))
            .then(a.extents.cmp(&b.extents))
    });

    // The strongest stays, with what only the others knew.
    findings.dedup_by(|dropped, kept| {
        if !dropped.is_picture_of(kept) {
            return false;
        }
        // No picture is longer than its file. This one took the place of the
        // file the other is about.
        if dropped
            .declared_size
            .is_some_and(|size| size < kept.length())
        {
            return true;
        }
        // A name goes with the object it was read from. On another it would
        // claim what stands nowhere on the medium (`A-PROVENANCE`).
        if kept.name.is_none() && kept.source_object.is_none() {
            (kept.name, kept.folder) = (dropped.name.take(), dropped.folder.take());
            kept.source_object = dropped.source_object;
        } else if kept.name.is_none() && kept.source_object == dropped.source_object {
            (kept.name, kept.folder) = (dropped.name.take(), dropped.folder.take());
        } else if kept.source_object.is_none() && dropped.name.is_none() {
            kept.source_object = dropped.source_object;
        }
        if kept.timestamps.is_empty() && kept.source_object == dropped.source_object {
            kept.timestamps = dropped.timestamps;
        }
        if kept.declared_size.is_none() && kept.source_object == dropped.source_object {
            kept.declared_size = dropped.declared_size;
        }
        if kept.parent.is_none() && dropped.parent.is_some() {
            kept.parent = dropped.parent;
            // A thumbnail that carves on its own is still a thumbnail. That
            // says what the bytes are, and only metadata knows better.
            if kept.stage == Stage::Carve {
                kept.confidence = kept.confidence.min(dropped.confidence);
            }
        }
        true
    });

    drop_parts(findings);
    dropped_unreadable
}

/// Drops the findings that are part of another at least as strong. `findings`
/// are in the order of where they begin.
///
/// Each is compared only with those that have a run of bytes around its first
/// one. Without that, one weak carve that spans thousands of files the file
/// system named would have each compared with all the others: hours, on a real
/// disk, in a stage that says nothing.
fn drop_parts(findings: &mut Vec<Finding>) {
    let mut runs: Vec<(ByteRange, usize)> = Vec::new();
    for (index, finding) in findings.iter().enumerate() {
        runs.extend(finding.extents.iter().map(|&extent| (extent, index)));
    }
    runs.sort_unstable();
    let mut runs = runs.into_iter().peekable();
    // Those that begin no later than the finding at hand, by where they end and
    // whose they are, the furthest first.
    let mut begun: BTreeSet<(Reverse<ByteOffset>, usize)> = BTreeSet::new();

    let mut is_part = Vec::with_capacity(findings.len());
    for (index, finding) in findings.iter().enumerate() {
        while let Some((run, owner)) = runs.next_if(|(run, _)| run.start <= finding.start()) {
            begun.insert((Reverse(run.end_saturating()), owner));
        }
        let first = finding.extents.first();
        let end = first.map_or(finding.start(), |extent| extent.end_saturating());
        let mut around = begun
            .iter()
            .take_while(|(Reverse(reach), _)| *reach >= end)
            .map(|&(_, owner)| owner);
        is_part.push(
            finding.parent.is_none()
                && around.any(|owner| {
                    let other = &findings[owner];
                    // Of two with the same bytes, the one that comes first stays.
                    let rank = |of: &Finding, index| (Reverse(of.length()), index);
                    rank(other, owner) < rank(finding, index)
                        && other.confidence >= finding.confidence
                        && finding.is_part_of(other)
                }),
        );
    }
    let mut is_part = is_part.into_iter();
    findings.retain(|_| is_part.next() == Some(false));
}

impl Finding {
    /// Whether it is the picture that `other`, which is no weaker, is. No two
    /// begin at one byte.
    ///
    /// Two files can share their first bytes and go on apart, where a file
    /// system copies on write. Both are whole then, and it says so of each.
    fn is_picture_of(&self, other: &Self) -> bool {
        let is_whole_file =
            self.stage == Stage::Filesystem && self.confidence > Confidence::PartialOrThumbnail;
        let is_own = is_whole_file || self.parent.is_some();
        self.extents == other.extents || self.start() == other.start() && !is_own
    }

    /// Whether every byte of it is one of `other`'s. Those that lie between two
    /// extents of a file belong to another.
    fn is_part_of(&self, other: &Self) -> bool {
        let mut runs = other.extents.clone();
        runs.sort_unstable();
        self.extents.iter().all(|extent| {
            let after = runs.partition_point(|run| run.start <= extent.start);
            let around = runs[..after].last();
            around.is_some_and(|run| run.contains(*extent))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read, Seek, SeekFrom};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use super::{CACHED_BLOCKS, CACHED_BYTES, Cached, Counter, PROGRESS_INTERVAL_MS, consolidate};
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
            Counter::until(&control, &sink, Stage::Reassembly, Duration::from_mins(10));

        // Nothing yet: the stage has only just begun and has nothing to add.
        counter.tick();
        assert_eq!(counter.done.load(Ordering::Relaxed), 0, "no item finished");
        assert_eq!(sink.count(), 0, "a stage that just started has said enough");

        // Quiet for longer than the interval now, and still no step taken.
        counter.started -= Duration::from_millis(PROGRESS_INTERVAL_MS + 1);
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
            Counter::until(&control, &sink, Stage::Reassembly, Duration::from_mins(10));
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
            Counter::until(&control, &sink, Stage::Reassembly, Duration::from_secs(10));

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
        let len = 5 * CACHED_BYTES + 777;
        let medium: Vec<u8> = (0..len).map(|at| at.to_le_bytes()[at % 3]).collect();
        let bad = 2 * CACHED_BYTES as u64 + 10;
        let mut damage = Spans::default();
        damage.insert(bad..bad + 512);
        let reads = Reads::new();
        let mut inner = reads.watching(Cursor::new(&medium));
        let mut view = Cached::new(&mut inner, &damage);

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
            (CACHED_BYTES - 5, 10),
            (4 * CACHED_BYTES, 3 * CACHED_BYTES),
        ] {
            let end = medium.len().min(at + len);
            assert_eq!(read_at(at, len), medium[at..end], "{len} from {at}");
        }
        // The medium is asked itself for what lies beside the damage.
        assert_eq!(
            read_at(2 * CACHED_BYTES, 10),
            medium[2 * CACHED_BYTES..][..10]
        );
        let before = reads.bytes();
        assert_eq!(read_at(20, 100), medium[20..120]);
        assert_eq!(reads.bytes(), before, "it is kept");
    }

    #[test]
    fn a_view_gives_up_the_block_that_was_asked_for_least_lately() {
        let medium = vec![7; (CACHED_BLOCKS + 1) * CACHED_BYTES];
        let (reads, damage) = (Reads::new(), Spans::default());
        let mut inner = reads.watching(Cursor::new(&medium));
        let mut view = Cached::new(&mut inner, &damage);
        let start = |index: usize| (index * CACHED_BYTES) as u64;
        view.fetch(0..start(CACHED_BLOCKS));
        view.block(0);
        view.block(start(CACHED_BLOCKS));

        let before = reads.bytes();
        view.block(0);
        assert_eq!(reads.bytes(), before);
        view.block(start(1));
        assert_eq!(reads.bytes(), before + CACHED_BYTES as u64);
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
            unit: 700,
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
