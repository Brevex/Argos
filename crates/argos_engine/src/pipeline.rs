//! The staged scan: one sequential reader, a pool of workers, bounded queues.
//!
//! Stages run cheapest-and-most-trusted first and all feed one merged findings
//! set:
//!
//! 1. **Sweep** — one thread reads the medium end to end in chunks; a pool of
//!    workers matches image signatures and filesystem anchors in those chunks.
//!    The medium is read exactly once for both, because reading it is the
//!    expensive part.
//! 2. **Filesystem** — sequential, targeted reads over the volumes the sweep
//!    located: current and residual alike.
//! 3. **Validation** — every signature hit is driven through its format's
//!    state machine, in parallel, each worker on its own view of the medium.
//! 4. **Reassembly** — what broke in validation is searched for its missing
//!    pieces, region by region, from memory.
//! 5. **Report** — findings are merged, hashed in medium order and handed to
//!    the sink. Sequential, so the manifest is identical across runs.
//!
//! The reader is a single thread on purpose: rotational throughput collapses
//! under seek storms, and the medium — not the CPU — is the bottleneck of the
//! sweep.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::ScanError;
use crate::carve::reassemble::Broken;
use crate::finding::{ArtifactSink, ByteRange, Finding, Stage};
use crate::session::{Control, Medium, ProgressSink, ScanConfig, ScanEvent, ScanReport, Unit};

mod filesystem;
mod output;
mod reassembly;
mod sweep;

/// One scan under way: what it was asked for, what it reads, and what it has
/// established so far. Each stage is a method on it, in the file named for it.
struct Run<'a, V> {
    config: &'a ScanConfig,
    control: &'a Control,
    progress: &'a dyn ProgressSink,
    /// Independent views of the medium, never none.
    views: Vec<V>,
    medium_len: u64,
    /// The bytes this scan covers.
    range: ByteRange,
    report: ScanReport,
    findings: Vec<Finding>,
}

/// Runs every configured stage over `medium`.
///
/// Given `broken`, the fragmentation points an earlier run located, the stages
/// that locate them are skipped. They are what a scan of a large medium spends
/// its hours on, and they establish the same points every time.
pub(crate) fn run<V, S>(
    config: &ScanConfig,
    control: &Control,
    medium: Medium<V>,
    broken: Option<&[Broken]>,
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
        report: ScanReport::default(),
        findings: Vec::new(),
    };
    if let Some(broken) = broken {
        run.report.fragmentation = broken.to_vec();
    } else {
        let swept = run.sweep();
        if config.stages.filesystem {
            run.recover_filesystems(swept.residue);
        }
        if config.stages.carving {
            run.validate(&swept.candidates);
        }
    }
    run.reassemble();
    run.write(sink)?;
    Ok(run.report)
}

/// Hands `items` out to one thread per worker, each taking the next item as it
/// finishes the last, until none is left or `stop` says so.
///
/// What a thread learns stays in its worker, which comes back at the end: the
/// threads share a position in the queue and nothing else (`M-THROUGHPUT`).
fn share_out<T: Sync, W: Send>(
    items: &[T],
    mut workers: Vec<W>,
    stop: impl Fn() -> bool + Sync,
    work: impl Fn(&mut W, usize, &T) + Sync,
) -> Vec<W> {
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        let (next, stop, work) = (&next, &stop, &work);
        for worker in &mut workers {
            scope.spawn(move || {
                while !stop() {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(index) else { break };
                    work(worker, index, item);
                }
            });
        }
    });
    workers
}

fn read_exact_at<V: Read + Seek>(view: &mut V, at: u64, buf: &mut [u8]) -> io::Result<()> {
    view.seek(SeekFrom::Start(at))?;
    view.read_exact(buf)
}

/// Most progress events a stage counted in items will emit.
///
/// A stage handling a million candidates must not emit a million events
/// (`M-LOG-OVERHEAD`); at this cap a progress bar still moves in steps too
/// small for an eye to catch.
const PROGRESS_STEPS: u64 = 200;

/// Longest a stage may work without saying so, in milliseconds.
///
/// The stride is a fraction of the total, which says nothing about how long a
/// step takes. Reassembly's items range over two orders of magnitude — a
/// hypothesis costs what the decoder walks through before rejecting it, and a
/// region of photographs is a hundred times a region of noise — so a stride of
/// a fraction of a percent can be hours apart. A stage that goes quiet exactly
/// when it is slowest is a stage that cannot be told from a stalled one.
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

/// Reports how far a stage has got, against the amount of work it has to do or
/// against the clock it ends on.
///
/// Shared by the workers of a parallel stage, so the count is one number for
/// the stage rather than one per thread.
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

    /// Records one item handled, reporting on stride boundaries, at the end,
    /// and whenever the stage has been quiet for [`PROGRESS_INTERVAL_MS`].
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

    /// Reports without advancing, for a caller watching the clock rather than
    /// the work: nothing calls [`Counter::step`] until an item finishes, and
    /// one item can take tens of minutes.
    fn tick(&self) {
        self.report_if_quiet(self.done.load(Ordering::Relaxed));
    }

    /// Reports if nothing has for [`PROGRESS_INTERVAL_MS`].
    ///
    /// One caller wins the interval and speaks for the stage; the others go
    /// straight back to work.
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

    /// How long the stage has worked: the time since it began, less what the
    /// run spent paused.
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

    fn millis(&self) -> u64 {
        u64::try_from(self.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn report(&self, done: u64) {
        self.spoke_at.store(self.millis(), Ordering::Relaxed);
        let (unit, done, total) = match self.bound {
            Bound::Work { total, unit, .. } => (unit, done, total),
            // Capped at the budget: a stage that overran its deadline waiting
            // for an item to finish must not report more than all of it.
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;

    use super::{Counter, PROGRESS_INTERVAL_MS};
    use crate::finding::Stage;
    use crate::session::{Control, ProgressSink, ScanEvent, Unit};

    /// A sink that counts what a stage said, for the tests below about *when*
    /// it speaks rather than about what it found.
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

    /// A stage whose items take tens of minutes still has to speak on the
    /// clock: one field run spent 4,112 s on a single item, and a stage that
    /// says nothing for that long cannot be told from a stalled one.
    #[test]
    fn a_tick_speaks_for_a_stage_that_has_not_finished_an_item() {
        let (control, sink) = (Control::default(), Spoken::default());
        let mut counter =
            Counter::until(&control, &sink, Stage::Reassembly, Duration::from_secs(600));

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

    /// A budget buys searching. A run paused overnight must find all of it
    /// still there in the morning.
    #[test]
    fn time_spent_paused_is_not_taken_from_a_budget() {
        let (control, sink) = (Control::default(), Spoken::default());
        let mut counter =
            Counter::until(&control, &sink, Stage::Reassembly, Duration::from_secs(600));
        counter.started -= Duration::from_secs(8 * 60 * 60);
        assert!(counter.is_out_of_time(), "the premise: hours went by");

        control.pretend_paused_for(Duration::from_secs(8 * 60 * 60 - 60));
        assert!(!counter.is_out_of_time());
        counter.tick();
        let (_, done, _) = sink.last().expect("the tick reported");
        assert!(
            (60..120).contains(&done),
            "one minute of searching reported as {done} seconds"
        );
    }

    /// A deadline-bounded stage that overran its budget waiting for an item to
    /// finish reports all of it, never more.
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
}
