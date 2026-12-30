//! Recovery of deleted images from the bytes of a medium.
//!
//! This crate decides how a medium is scanned and in what order the evidence is
//! trusted. Where the bytes come from, where the results go and how progress is
//! shown are the caller's: `impl Read + Seek` views of the medium, an
//! [`ArtifactSink`] and a [`ProgressSink`].
//!
//! ```no_run
//! # use std::io::Cursor;
//! # fn demo(views: Vec<Cursor<Vec<u8>>>, len: u64) -> Result<(), Box<dyn std::error::Error>> {
//! use argos_engine::{Discard, Medium, ScanConfig, ScanSession};
//!
//! let session = ScanSession::new(ScanConfig::default());
//! let medium = Medium::new(views, len)?;
//! let mut sink = argos_engine::fixture::Collector::new();
//! let report = session.start(medium, &mut sink, &Discard)?;
//! println!("{} artifacts", report.artifacts);
//! # Ok(())
//! # }
//! ```
//!
//! It never raises the confidence of a finding, invents bytes for a region the
//! medium refused, or reports a signature that did not validate. Those regions
//! and candidates are counted in the [`ScanReport`].
//!
//! Inside, [`fs`] reads filesystems, [`carve`] recognises images by their own
//! bytes and [`triage`] describes what was recovered. Each speaks [`finding`]
//! and nothing else of this crate, and the pipeline joins them. A test at the
//! end of this file reads their imports and fails when that stops being true.
//!
//! The driving port: a scan you can configure, start, watch, pause and stop.

#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

use std::error::Error;
use std::io::{Read, Seek};
use std::num::NonZeroUsize;
use std::ops::{Bound, RangeBounds};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use std::{fmt, thread};

use crate::carve::BrokenImage;
use crate::carve::graft::HeaderDonor;
use crate::finding::{ArtifactSink, ByteOffset, ByteRange, LostFile, Stage};
use crate::fs::Volume;
use crate::pipeline::Monitor;
use crate::store::{Coverage, Manifest, TriageRun};
use crate::triage::Annotation;

pub mod carve;
pub mod finding;
pub mod fs;
pub mod store;
pub mod triage;

mod pipeline;

#[cfg(feature = "test-util")]
pub mod fixture;

/// Bytes read per chunk by default: large enough for the sequential reads
/// spinning disks are fast at, and small enough to stop between and for several
/// workers to have one each within [`MAX_INFLIGHT_BYTES`].
const DEFAULT_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Smallest chunk a scan may use. It has to exceed the overlap by far, or the
/// sweep reads more than it advances.
pub const MIN_CHUNK_BYTES: usize = 64 * 1024;

/// Largest chunk a scan may use. Above it, a chunk queued per worker costs more
/// memory than it saves in system calls.
pub const MAX_CHUNK_BYTES: usize = 256 * 1024 * 1024;

/// Workers used when the machine's parallelism cannot be determined.
const FALLBACK_WORKERS: NonZeroUsize = NonZeroUsize::new(4).expect("4 is not zero");

/// Chunks queued per worker, so that its next one is ready.
const QUEUE_DEPTH_PER_WORKER: usize = 2;

/// Most bytes held in queued chunks at once.
///
/// The reader writes a buffer and a worker reads it a moment later, so all of
/// them should fit in the last-level cache. Measured on a 2 GiB image with 32
/// MiB of it, 16 MiB sustain 11.9 GB/s with any number of workers, and 64 MiB
/// fall to 5.8 GB/s (`M-THROUGHPUT`).
const MAX_INFLIGHT_BYTES: usize = 16 * 1024 * 1024;

/// Chunks in flight whatever that limit says, so that the reader and a worker
/// run at the same time.
const MIN_QUEUE_DEPTH: usize = 2;

/// How long reassembly may search by default.
///
/// Each image has a limit of its own, and this one is for the stage, which
/// would have no end on a medium with thousands of broken images. It is a
/// duration and not a number of decodes, because a decode costs what the image
/// before it is long: a number that takes seconds with small ones takes hours
/// with large ones. The report says when it ran out.
pub const DEFAULT_REASSEMBLY_BUDGET: Duration = Duration::from_hours(2);

/// Smallest long side, in pixels, an artifact is written for by default.
///
/// A disk holds far more icons, avatars and thumbnail caches than photographs,
/// and they are small. Of 154,023 images a 1 TB disk gave after ten years of
/// use, a sample of 1,499 had 87% at 300 pixels or less and 1.2% above 1,024.
/// The floor lies above those caches and below the 640x480 of the oldest
/// cameras. What it leaves out is recorded with its extents and digest.
pub const DEFAULT_MIN_LONG_SIDE: u32 = 300;

/// Which recovery stages a scan runs, all of them by default. Metadata is the
/// strongest evidence, and carving finds what has none left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stages {
    /// Partition tables, residue sweep and filesystem metadata recovery.
    pub filesystem: bool,
    /// Full-surface signature carving, each image taken to its end.
    pub carving: bool,
    /// Reassembly of images stored in pieces. Needs `carving`, which finds
    /// where they break off.
    pub reassembly: bool,
}

impl Default for Stages {
    fn default() -> Self {
        Self {
            filesystem: true,
            carving: true,
            reassembly: true,
        }
    }
}

/// What a scan covers and how much of the machine it may use, validated by
/// [`ScanConfigBuilder::build`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanConfig {
    pub(crate) workers: NonZeroUsize,
    pub(crate) chunk_bytes: usize,
    start: u64,
    end: Option<u64>,
    pub(crate) stages: Stages,
    pub(crate) previews: bool,
    pub(crate) triage: bool,
    pub(crate) min_long_side: u32,
    pub(crate) reassembly_budget: Option<Duration>,
    pub(crate) reference: Option<HeaderDonor>,
}

impl Default for ScanConfig {
    /// The whole medium, every stage, one worker per core, and neither previews
    /// nor labels.
    fn default() -> Self {
        Self {
            workers: thread::available_parallelism().unwrap_or(FALLBACK_WORKERS),
            chunk_bytes: DEFAULT_CHUNK_BYTES,
            start: 0,
            end: None,
            stages: Stages::default(),
            previews: false,
            triage: false,
            min_long_side: DEFAULT_MIN_LONG_SIDE,
            reassembly_budget: Some(DEFAULT_REASSEMBLY_BUDGET),
            reference: None,
        }
    }
}

impl ScanConfig {
    /// A builder over the defaults.
    #[must_use]
    pub fn builder() -> ScanConfigBuilder {
        ScanConfigBuilder {
            config: Self::default(),
        }
    }

    /// Number of worker threads the sweep and validation stages use.
    #[must_use]
    pub fn workers(&self) -> NonZeroUsize {
        self.workers
    }

    /// Chunks that may be in flight between the reader and the workers.
    pub(crate) fn queue_depth(&self) -> usize {
        self.workers
            .get()
            .saturating_mul(QUEUE_DEPTH_PER_WORKER)
            .min(MAX_INFLIGHT_BYTES / self.chunk_bytes.max(1))
            .max(MIN_QUEUE_DEPTH)
    }

    /// The bytes this scan covers of a medium of `medium_len`.
    #[must_use]
    pub fn range_within(&self, medium_len: u64) -> ByteRange {
        let start = self.start.min(medium_len);
        let end = self.end.unwrap_or(medium_len).min(medium_len).max(start);
        ByteRange::new(ByteOffset::new(start), end - start)
    }
}

/// Chainable builder for [`ScanConfig`].
#[derive(Clone, Debug)]
pub struct ScanConfigBuilder {
    config: ScanConfig,
}

impl ScanConfigBuilder {
    /// Sets the number of worker threads. Defaults to what the machine can run
    /// at once.
    #[must_use]
    pub fn workers(mut self, workers: NonZeroUsize) -> Self {
        self.config.workers = workers;
        self
    }

    /// Sets the bytes read per chunk.
    #[must_use]
    pub fn chunk_bytes(mut self, chunk_bytes: usize) -> Self {
        self.config.chunk_bytes = chunk_bytes;
        self
    }

    /// Smallest long side, in pixels, an artifact is written for. Defaults to
    /// [`DEFAULT_MIN_LONG_SIDE`]; zero writes everything.
    ///
    /// What is smaller is recorded with its extents, digest and dimensions, and
    /// a scan with a lower floor writes it. An export cannot, because it copies
    /// files of the session. The thumbnail of a photograph that did not come back whole
    /// is written all the same when the photograph is that large, because it can be all that
    /// shows it.
    #[must_use]
    pub fn min_long_side(mut self, min_long_side: u32) -> Self {
        self.config.min_long_side = min_long_side;
        self
    }

    /// How long reassembly may search; `None` searches every candidate however
    /// long it takes. It stops between candidates, and the report says that it
    /// did (`A-CONFIDENCE-HONEST`).
    #[must_use]
    pub fn reassembly_budget(mut self, budget: Option<Duration>) -> Self {
        self.config.reassembly_budget = budget;
        self
    }

    /// The header of a photograph from the camera whose photographs are missing. It
    /// reads the data of those whose own header is gone, as those of the photographs that
    /// come back do.
    #[must_use]
    pub fn reference(mut self, donor: HeaderDonor) -> Self {
        self.config.reference = Some(donor);
        self
    }

    /// Whether to make a preview of every artifact that decodes. Off by
    /// default: nobody should find files they did not ask for.
    #[must_use]
    pub fn previews(mut self, previews: bool) -> Self {
        self.config.previews = previews;
        self
    }

    /// Whether to label every stored artifact that decodes, and to tell which
    /// are copies of another. Off by default. Nothing about what is recovered
    /// or written depends on it (`A-TRIAGE-NOT-VERDICT`).
    #[must_use]
    pub fn triage(mut self, triage: bool) -> Self {
        self.config.triage = triage;
        self
    }

    /// Restricts the scan to a byte range of the medium. Defaults to all of it.
    #[must_use]
    pub fn range(mut self, range: impl RangeBounds<ByteOffset>) -> Self {
        self.config.start = match range.start_bound() {
            Bound::Included(at) => at.get(),
            Bound::Excluded(at) => at.get().saturating_add(1),
            Bound::Unbounded => 0,
        };
        self.config.end = match range.end_bound() {
            Bound::Included(at) => Some(at.get().saturating_add(1)),
            Bound::Excluded(at) => Some(at.get()),
            Bound::Unbounded => None,
        };
        self
    }

    /// Sets which recovery stages run.
    #[must_use]
    pub fn stages(mut self, stages: Stages) -> Self {
        self.config.stages = stages;
        self
    }

    /// Validates the settings.
    ///
    /// # Errors
    ///
    /// Fails when the chunk size is outside
    /// `MIN_CHUNK_BYTES..=MAX_CHUNK_BYTES`, when the range is empty, when no
    /// stage is enabled, or when reassembly is without the carving it starts
    /// from.
    pub fn build(self) -> Result<ScanConfig, ConfigError> {
        let ScanConfig {
            chunk_bytes,
            start,
            end,
            stages,
            ..
        } = self.config;
        if !(MIN_CHUNK_BYTES..=MAX_CHUNK_BYTES).contains(&chunk_bytes) {
            Err(ConfigError::ChunkSize { chunk_bytes })
        } else if let Some(end) = end.filter(|end| *end <= start) {
            Err(ConfigError::EmptyRange { start, end })
        } else if !stages.filesystem && !stages.carving {
            Err(ConfigError::NoStages)
        } else if stages.reassembly && !stages.carving {
            Err(ConfigError::ReassemblyNeedsCarving)
        } else {
            Ok(self.config)
        }
    }
}

/// A scan could not be configured as asked.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("chunk size {chunk_bytes} bytes is outside {MIN_CHUNK_BYTES}..={MAX_CHUNK_BYTES}")]
    ChunkSize { chunk_bytes: usize },
    #[error("scan range {start}..{end} covers no bytes")]
    EmptyRange { start: u64, end: u64 },
    #[error("a scan with neither filesystem recovery nor carving finds nothing")]
    NoStages,
    #[error("a scan needs at least one read-only view of the medium")]
    NoViews,
    #[error(
        "reassembly works on the candidates carving could not complete, so it cannot run with \
         carving disabled"
    )]
    ReassemblyNeedsCarving,
}

/// Independent read-only views of one medium.
///
/// One reads it from end to end while the others validate what was found, so a
/// scan wants about one per worker. The caller opens them, because it knows
/// what the medium is.
#[derive(Debug)]
pub struct Medium<V> {
    /// Never empty.
    pub(crate) views: Vec<V>,
    pub(crate) len: u64,
}

impl<V: Read + Seek + Send> Medium<V> {
    /// A medium of `len` bytes read through `views`, which must all show the
    /// same bytes at the same offsets.
    ///
    /// # Errors
    ///
    /// Fails when `views` is empty.
    pub fn new(views: Vec<V>, len: u64) -> Result<Self, ConfigError> {
        if views.is_empty() {
            return Err(ConfigError::NoViews);
        }
        Ok(Self { views, len })
    }
}

/// A run, shared by whoever drives it and whoever controls it.
///
/// A clone is cheap and refers to the same run (`M-SERVICES-CLONE`). The thread
/// that calls [`ScanSession::start`] works until the scan ends, and any other
/// can [`pause`](ScanSession::pause), [`resume`](ScanSession::resume) or
/// [`cancel`](ScanSession::cancel) it. How it goes is told to the
/// [`ProgressSink`].
#[derive(Clone, Debug)]
pub struct ScanSession {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    config: ScanConfig,
    control: Control,
}

impl ScanSession {
    /// A session that will run `config` when started.
    #[must_use]
    pub fn new(config: ScanConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                control: Control::default(),
            }),
        }
    }

    /// The run's current lifecycle state.
    #[must_use]
    pub fn state(&self) -> RunState {
        self.inner.control.state()
    }

    /// Suspends the run between two units of work: a chunk, a volume, a
    /// candidate. [`RunState::Paused`] is announced once it takes effect.
    pub fn pause(&self) {
        self.inner.control.pause();
    }

    /// Resumes a paused run.
    pub fn resume(&self) {
        self.inner.control.resume();
    }

    /// Stops the run between two units of work, for good, keeping what it
    /// recovered so far.
    pub fn cancel(&self) {
        self.inner.control.cancel();
    }

    /// Runs the scan until it ends, is cancelled, or cannot store what it
    /// finds.
    ///
    /// Damage never stops it. What cannot be read, validated or parsed is
    /// counted in the [`ScanReport`].
    ///
    /// # Errors
    ///
    /// Fails when `sink` refuses an artifact, or when the medium answers two
    /// reads of one artifact with different bytes.
    pub fn start<V, S>(
        &self,
        medium: Medium<V>,
        sink: &mut S,
        progress: &dyn ProgressSink,
    ) -> Result<ScanReport, ScanError>
    where
        V: Read + Seek + Send,
        S: ArtifactSink,
    {
        self.run(medium, None, sink, progress)
    }

    /// Runs the search alone, over the broken images that the run of the manifest
    /// `earlier` found. What came back then is not looked for again.
    ///
    /// A scan spends its hours finding those, and searching from them takes
    /// minutes, so the budget, the floor and the limits can be tried again. The
    /// medium is still read: every extent reported is fetched and hashed, so
    /// the wrong disk gives nothing.
    ///
    /// # Errors
    ///
    /// Fails on the same terms as [`ScanSession::start`].
    pub fn reassemble<V, S>(
        &self,
        medium: Medium<V>,
        earlier: Manifest,
        sink: &mut S,
        progress: &dyn ProgressSink,
    ) -> Result<ScanReport, ScanError>
    where
        V: Read + Seek + Send,
        S: ArtifactSink,
    {
        self.run(medium, Some(earlier), sink, progress)
    }

    fn run<V, S>(
        &self,
        medium: Medium<V>,
        earlier: Option<Manifest>,
        sink: &mut S,
        progress: &dyn ProgressSink,
    ) -> Result<ScanReport, ScanError>
    where
        V: Read + Seek + Send,
        S: ArtifactSink,
    {
        let Inner { config, control } = &*self.inner;
        control.start();
        progress.emit(ScanEvent::StateChanged {
            state: RunState::Running,
        });
        let outcome = pipeline::run(config, Monitor { control, progress }, medium, earlier, sink);
        let state = control.finish();
        // A run that failed neither finished nor was cancelled. The error says
        // so.
        let report = outcome?;
        progress.emit(ScanEvent::StateChanged { state });
        Ok(ScanReport { state, ..report })
    }
}

/// What pauses and stops a run, asked by every stage between two units of work.
///
/// An atomic answers "may I go on?" on the hot path. The locks are there for a
/// paused run to sleep instead of spinning, and to say so once however many
/// threads stopped.
#[derive(Debug, Default)]
pub(crate) struct Control {
    /// A [`RunState`], as its discriminant.
    state: AtomicU8,
    /// How many stops were asked for, so that a stage can tell one meant for
    /// itself from one that ended the stage before.
    stops: AtomicU64,
    pause_clock: Mutex<PauseClock>,
    /// Held to wait on `resumed`. Apart from `pauses`, so that a listener told
    /// of a pause can end it there and then.
    gate: Mutex<()>,
    resumed: Condvar,
}

/// The pauses that took effect.
#[derive(Debug, Default)]
struct PauseClock {
    /// When the one in force did, while there is one.
    paused_since: Option<Instant>,
    /// Time spent in those that ended.
    total: Duration,
}

impl Control {
    fn state(&self) -> RunState {
        let state = self.state.load(Ordering::Acquire);
        [RunState::Paused, RunState::Cancelled, RunState::Finished]
            .into_iter()
            .find(|known| *known as u8 == state)
            .unwrap_or(RunState::Running)
    }

    /// Moves the run from one state to another, unless it is in a third.
    fn transition(&self, from: RunState, to: RunState) -> bool {
        self.state
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Puts a finished session back to running. A cancelled one stays
    /// cancelled.
    fn start(&self) {
        self.transition(RunState::Finished, RunState::Running);
    }

    /// Ends the run and says how it ended. A pause asked for too late ends with
    /// it.
    fn finish(&self) -> RunState {
        loop {
            let state = self.state();
            if state == RunState::Cancelled {
                return state;
            }
            // Not so when it was paused, resumed or cancelled just now.
            if self.transition(state, RunState::Finished) {
                return RunState::Finished;
            }
        }
    }

    fn pause(&self) {
        self.transition(RunState::Running, RunState::Paused);
    }

    fn resume(&self) {
        if self.transition(RunState::Paused, RunState::Running) {
            self.wake_paused_threads();
        }
    }

    fn cancel(&self) {
        // Before the state, so that whoever sees the cancellation sees its
        // count too.
        self.stops.fetch_add(1, Ordering::AcqRel);
        self.state
            .store(RunState::Cancelled as u8, Ordering::Release);
        self.wake_paused_threads();
    }

    /// Wakes whoever is waiting for the end of a pause. Through the gate, or a
    /// thread that has read the state and is not asleep yet would sleep for
    /// ever.
    fn wake_paused_threads(&self) {
        drop(lock_ignoring_poison(&self.gate));
        self.resumed.notify_all();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == RunState::Cancelled as u8
    }

    /// How many stops were asked for so far. A stage that must not undo the
    /// work of those before it reads this as it begins, and stops only once it
    /// has grown.
    pub(crate) fn stops_requested(&self) -> u64 {
        self.stops.load(Ordering::Acquire)
    }

    /// Time this run has spent paused, any pause in force included.
    pub(crate) fn time_paused(&self) -> Duration {
        let pauses = lock_ignoring_poison(&self.pause_clock);
        let now = pauses
            .paused_since
            .map_or(Duration::ZERO, |since| since.elapsed());
        pauses.total.saturating_add(now)
    }

    /// Adds a pause that ended to this run's past.
    #[cfg(test)]
    pub(crate) fn add_paused_time(&self, spent: Duration) {
        lock_ignoring_poison(&self.pause_clock).total += spent;
    }

    /// Waits while the run is paused and says whether it goes on: `false` when
    /// it was cancelled. The first thread to stop tells `progress`, and so does
    /// the first to wake.
    pub(crate) fn wait_while_paused(&self, progress: &dyn ProgressSink) -> bool {
        while self.state() == RunState::Paused {
            let mut pauses = lock_ignoring_poison(&self.pause_clock);
            // The pause can have ended while another thread held the lock.
            if pauses.paused_since.is_none() && self.state() == RunState::Paused {
                pauses.paused_since = Some(Instant::now());
                progress.emit(ScanEvent::StateChanged {
                    state: RunState::Paused,
                });
            }
            drop(pauses);

            let mut gate = lock_ignoring_poison(&self.gate);
            while self.state() == RunState::Paused {
                gate = self
                    .resumed
                    .wait(gate)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            drop(gate);

            let mut pauses = lock_ignoring_poison(&self.pause_clock);
            if let Some(since) = pauses.paused_since.take() {
                pauses.total = pauses.total.saturating_add(since.elapsed());
                if !self.is_cancelled() {
                    progress.emit(ScanEvent::StateChanged {
                        state: RunState::Running,
                    });
                }
            }
        }
        !self.is_cancelled()
    }
}

/// Locks `mutex` whatever happened to the thread that held it last: a run that
/// unwinds still has to stop the others.
fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lifecycle state of a scan run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RunState {
    /// Work is progressing.
    #[default]
    Running,
    /// Work is suspended and will resume where it stopped.
    Paused,
    /// Work was stopped early; results so far are still reported.
    Cancelled,
    /// The run reached the end of its work.
    Finished,
}

impl fmt::Display for RunState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Cancelled => "cancelled",
            Self::Finished => "finished",
        })
    }
}

/// What a stage counts its work in, so that a display does not take candidates
/// for bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Unit {
    /// Bytes of the medium.
    #[default]
    Bytes,
    /// What the stage handles one at a time: a volume, a candidate.
    Items,
    /// Passes over a header. Reassembly makes more than one for each, and they
    /// differ: one field run measured 3.68 s and 131.65 s per header in two
    /// regions of the same queue. So a fraction of them is no fraction of the
    /// time.
    Steps,
    /// Seconds, for a stage that ends on a deadline, as reassembly with a
    /// budget does.
    Seconds,
}

impl Unit {
    /// Whether `done` out of `total` can be shown as a percentage. Not for
    /// [`Unit::Steps`]: a run at its heaviest work would read as barely begun.
    #[must_use]
    pub const fn supports_percentage(self) -> bool {
        !matches!(self, Self::Steps)
    }
}

impl fmt::Display for Unit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bytes => "bytes",
            Self::Items => "items",
            Self::Steps => "steps",
            Self::Seconds => "seconds",
        })
    }
}

/// One structured progress event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanEvent {
    /// A stage began. Every stage says so, because silence cannot be told from
    /// a stall.
    StageStarted {
        /// Stage that began.
        stage: Stage,
        /// What `total` counts.
        unit: Unit,
        /// Work the stage expects to cover, zero when not known ahead.
        total: u64,
    },
    /// Cumulative progress within a stage, emitted once per chunk of work.
    StageProgress {
        /// Stage reporting progress.
        stage: Stage,
        /// What `done` and `total` count.
        unit: Unit,
        /// Work processed so far.
        done: u64,
        /// Work the stage expects to cover, zero when not known ahead.
        total: u64,
    },
    /// A stage ended, having produced `findings` results.
    StageFinished {
        /// Stage that ended.
        stage: Stage,
        /// Findings the stage contributed.
        findings: u64,
    },
    /// The run changed lifecycle state.
    StateChanged {
        /// State entered.
        state: RunState,
    },
    /// A region of the medium could not be read.
    RegionUnreadable {
        /// Byte range that failed to read.
        range: ByteRange,
    },
    /// An artifact reached the sink. The counts are of the run so far, and of
    /// what was stored, never of candidates (`A-CONFIDENCE-HONEST`).
    ArtifactStored {
        /// Artifacts handed to the sink so far.
        artifacts: u64,
        /// Sum of their lengths in bytes.
        bytes: u64,
    },
}

/// Receives [`ScanEvent`]s from a running scan. All threads of the run share
/// it, and a slow one slows them.
pub trait ProgressSink: Send + Sync {
    /// Handles one event.
    fn emit(&self, event: ScanEvent);
}

/// A [`ProgressSink`] that drops every event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Discard;

impl ProgressSink for Discard {
    fn emit(&self, _event: ScanEvent) {}
}

/// What a scan that finished or was cancelled found. The recovered bytes leave
/// through the [`ArtifactSink`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanReport {
    /// How the run ended.
    pub state: RunState,
    /// Artifacts handed to the sink.
    pub artifacts: u64,
    /// Signature hits that are no whole image.
    pub rejected_candidates: u64,
    /// Bytes the medium refused to read. No artifact overlaps them.
    pub unreadable: Vec<ByteRange>,
    /// What the run reached and what it stopped short of.
    pub coverage: Coverage,
    /// How triage ran.
    pub triage: TriageRun,
    /// Volumes located, current and residual.
    pub volumes: Vec<Volume>,
    /// Every image that breaks off and no file system could complete, in medium
    /// order: where [`ScanSession::reassemble`] can start from. The whole ones whose
    /// pixels are torn are among them ([`Manifest::fragmentation`]).
    pub fragmentation: Vec<BrokenImage>,
    /// Where the data of JPEGs lies that nothing has: [`Manifest::leftovers`].
    pub leftovers: Option<Vec<ByteRange>>,
    /// Pictures and films that a file system had and lost, and that did not come
    /// back under their names. They are no artifacts: no extent is claimed
    /// (`A-CONFIDENCE-HONEST`).
    pub lost_files: Vec<LostFile>,
    /// What was learned about each stored artifact, in the order they were
    /// stored. It can remove none of them (`A-TRIAGE-NOT-VERDICT`).
    pub annotations: Vec<Annotation>,
    /// Preview images rendered. Zero when previews were not requested.
    pub previews_written: u64,
    /// Artifacts whose preview could not be written. The artifacts themselves
    /// were stored before that was tried.
    pub previews_failed: u64,
}

impl ScanReport {
    /// Whether the run covered everything it was asked to cover.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.state == RunState::Finished
            && self.unreadable.is_empty()
            && self.coverage.ceilings.is_empty()
    }
}

/// A scan could not be completed, because the sink refused output or the medium
/// changed while it was read. Damage never gets here: it is counted in the
/// [`ScanReport`].
#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    /// The artifact sink refused an artifact.
    #[error("cannot store a recovered artifact: {0}")]
    Sink(Box<dyn Error + Send + Sync>),
    /// The medium returned different bytes for the same range within one run.
    #[error(
        "the medium returned different bytes for the range at byte {0} within one scan; \
         results from it cannot be trusted"
    )]
    UnstableMedium(ByteOffset),
}

impl ScanError {
    pub(crate) fn sink(cause: impl Error + Send + Sync + 'static) -> Self {
        Self::Sink(Box::new(cause))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;
    use std::{fs, hint, thread};

    use super::{Control, Discard, ProgressSink, RunState, ScanEvent, lock_ignoring_poison};

    /// The modules of this crate that `code` names through `crate::`.
    fn reached(code: &str) -> Vec<String> {
        let code: String = code
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(str::chars)
            .filter(|c| !c.is_whitespace())
            .collect();
        let name = |path: &str| {
            path.chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect::<String>()
        };
        let mut found = Vec::new();
        for path in code.split("crate::").skip(1) {
            let Some(group) = path.strip_prefix('{') else {
                found.push(name(path));
                continue;
            };
            // `crate::{a::X, b::{Y, Z}}`: the names at the outer level.
            let mut depth = 0_usize;
            let mut entry_starts = true;
            for (at, c) in group.char_indices() {
                match c {
                    '}' if depth == 0 => break,
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    ',' if depth == 0 => {
                        entry_starts = true;
                        continue;
                    }
                    _ => {}
                }
                if std::mem::take(&mut entry_starts) {
                    found.push(name(&group[at..]));
                }
            }
        }
        found
    }

    #[test]
    fn the_names_a_file_reaches_are_all_seen() {
        let code = "use crate::finding::Finding;\n\
                    // crate::store is only mentioned here\n\
                    use crate::{\n    carve::{Verdict, Scratch},\n    triage,\n};\n\
                    let at = crate::fs::volumes::sweep;";
        assert_eq!(reached(code), ["finding", "carve", "triage", "fs"]);
    }

    #[test]
    fn readers_carvers_and_triage_speak_only_the_shared_vocabulary() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut breaches = Vec::new();
        for module in ["finding", "fs", "carve", "triage"] {
            let root = src.join(format!("{module}.rs"));
            let mut files = vec![root.clone()];
            if let Ok(children) = fs::read_dir(src.join(module)) {
                files.extend(children.map(|entry| entry.expect("a directory entry").path()));
            }
            for file in files {
                let text = fs::read_to_string(&file)
                    .unwrap_or_else(|err| panic!("reading {} failed: {err}", file.display()));
                // A test module plants fixtures, and is in no program.
                let shipped = text.split("\nmod tests {").next().unwrap_or_default();
                let outside = if file == root {
                    "super::"
                } else {
                    "super::super::"
                };
                if shipped.contains(outside) {
                    breaches.push(format!("{} climbs out with `{outside}`", file.display()));
                }
                breaches.extend(
                    reached(shipped)
                        .into_iter()
                        .filter(|name| name != module && name != "finding")
                        .map(|name| format!("{} reaches `crate::{name}`", file.display())),
                );
            }
        }
        assert!(
            breaches.is_empty(),
            "these modules meet in the pipeline and nowhere else:\n{}",
            breaches.join("\n")
        );
    }

    /// Enough to pass many times through the few nanoseconds between a thread
    /// reading that the run is paused and falling asleep.
    const ROUNDS: u32 = 20_000;

    #[test]
    fn a_pause_that_ends_as_a_thread_falls_asleep_still_wakes_it() {
        let (control, round) = (Arc::new(Control::default()), Arc::new(AtomicU32::new(0)));
        let (awake, woken) = mpsc::channel();
        let (sleeper, turn) = (Arc::clone(&control), Arc::clone(&round));
        // Not joined: one that never wakes would take this test with it.
        thread::spawn(move || {
            for expected in 1..=ROUNDS {
                while turn.load(Ordering::Acquire) != expected {
                    hint::spin_loop();
                }
                let goes_on = sleeper.wait_while_paused(&Discard);
                if awake.send(goes_on).is_err() {
                    return;
                }
            }
        });
        for expected in 1..=ROUNDS {
            control.pause();
            round.store(expected, Ordering::Release);
            // A different wait each round, so that the pause ends at every
            // point of the other thread's way to sleep.
            for _ in 0..expected % 200 {
                hint::spin_loop();
            }
            control.resume();
            let goes_on = woken.recv_timeout(Duration::from_secs(20));
            assert_eq!(goes_on, Ok(true), "round {expected} never woke up");
        }
    }

    /// Ends a pause when it is told of it and all threads have come to it.
    struct Impatient {
        control: Control,
        waiting: AtomicU32,
        told: Mutex<Vec<RunState>>,
    }

    impl ProgressSink for Impatient {
        fn emit(&self, event: ScanEvent) {
            let ScanEvent::StateChanged { state } = event else {
                return;
            };
            lock_ignoring_poison(&self.told).push(state);
            if state == RunState::Paused {
                while self.waiting.load(Ordering::Acquire) < THREADS {
                    hint::spin_loop();
                }
                // Until each of them has seen that the run is paused.
                thread::sleep(Duration::from_millis(1));
                self.control.resume();
            }
        }
    }

    /// Threads that stop at the same time.
    const THREADS: u32 = 4;

    /// The first of the threads that stop says so. When the others come to it, the
    /// pause that they saw can have ended.
    #[test]
    fn a_pause_is_announced_once_however_many_threads_it_stops() {
        for round in 0..100 {
            let listener = Impatient {
                control: Control::default(),
                waiting: AtomicU32::new(0),
                told: Mutex::default(),
            };
            listener.control.pause();
            thread::scope(|scope| {
                for _ in 0..THREADS {
                    scope.spawn(|| {
                        listener.waiting.fetch_add(1, Ordering::AcqRel);
                        listener.control.wait_while_paused(&listener)
                    });
                }
            });
            let told = lock_ignoring_poison(&listener.told);
            assert_eq!(
                *told,
                [RunState::Paused, RunState::Running],
                "in round {round}"
            );
        }
    }
}
