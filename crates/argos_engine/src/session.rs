//! The driving port: a scan you can configure, start, watch, pause and stop.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::error::Error;
use std::io::{Read, Seek};
use std::num::NonZeroUsize;
use std::ops::{Bound, RangeBounds};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use std::{fmt, thread};

use crate::carve::reassemble::Broken;
use crate::finding::{ArtifactSink, ByteOffset, ByteRange, Stage};
use crate::fs::Volume;
use crate::fs::ntfs::LostFile;
use crate::manifest::{Coverage, TriageRun};
use crate::triage::Annotation;
use crate::{ScanError, pipeline};

/// Bytes read per chunk by default.
///
/// 8 MiB keeps the reader in large sequential requests — the throughput driver
/// on rotational media — while bounding both the memory a queued chunk costs
/// and the cancellation latency, which is one chunk.
const DEFAULT_CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// Smallest chunk a scan may use. A chunk must exceed the overlap by a wide
/// margin, or the sweep re-reads more than it advances.
pub const MIN_CHUNK_BYTES: usize = 64 * 1024;

/// Largest chunk a scan may use. Above this, one queued chunk per worker
/// costs more memory than it saves in syscalls.
pub const MAX_CHUNK_BYTES: usize = 256 * 1024 * 1024;

/// Workers used when the machine's parallelism cannot be determined.
const FALLBACK_WORKERS: NonZeroUsize = NonZeroUsize::new(4).expect("4 is not zero");

/// Queued chunks per worker, so a worker always has its next chunk ready
/// without the reader running arbitrarily far ahead.
const QUEUE_DEPTH_PER_WORKER: usize = 2;

/// Ceiling on the bytes held in queued chunk buffers at once.
///
/// Queue depth follows the worker count, but only up to here. The reader
/// writes each buffer and a worker reads it moments later, so the set of
/// buffers in rotation wants to stay inside last-level cache; past that every
/// worker's first touch of a chunk is a DRAM round trip. Measured on a 2 GiB
/// image with a 32 MiB L3: 16 MiB in flight sustains ~11.9 GB/s at any worker
/// count, while 64 MiB drops to ~5.8 GB/s and holds 3x the resident memory
/// (`M-HOTPATH`, `M-THROUGHPUT`).
const MAX_INFLIGHT_BYTES: usize = 16 * 1024 * 1024;

/// Chunks that must be in flight regardless of the ceiling, so the reader and
/// a worker can always run at the same time.
const MIN_QUEUE_DEPTH: usize = 2;

/// How long reassembly may search before it stops looking.
///
/// The per-candidate ceiling bounds one search; this bounds the stage, which
/// runs by default and would otherwise have no end on a medium carrying
/// thousands of fragmentation points.
///
/// It is wall-clock rather than a decode count because a decode's cost is not
/// a constant: measured over planted photographs, a hypothesis the entropy
/// decoder rejects costs 58 us against a 6 KB first fragment and 78 us against
/// a 315 KB one. A count that bounded the small case to seconds bounded the
/// large one to hours, and the stage cannot tell which it is in until it is
/// there. A duration bounds both, and the report says when it ran out so a
/// user knows there was more to try (`M-DOCUMENTED-MAGIC`).
pub const DEFAULT_REASSEMBLY_BUDGET: Duration = Duration::from_secs(2 * 60 * 60);

/// Smallest long side, in pixels, an artifact is written to disk for.
///
/// A disk holds far more derived images than photographs, and they are small:
/// icons, sprites, avatars and — dominating everything else — the thumbnail
/// caches that desktops and phones keep. Measured over a 1 TB disk of ten
/// years' use, out of 154,023 images written by a run with no floor, a sample
/// of 1,499 found 57% at exactly 258x258, 87% at 300 pixels or less, and 1.2%
/// above 1024. The dimensions cluster because a cache writes one size.
///
/// The floor sits above the caches measured there and below 640x480, the
/// smallest resolution a camera of that era produced, so no photograph on that
/// medium falls under it. Nothing is discarded: what is not written is still
/// recorded with its extents and digest (`M-DOCUMENTED-MAGIC`).
pub const DEFAULT_MIN_LONG_SIDE: u32 = 300;

/// Which recovery stages a scan runs.
///
/// All are on by default: filesystem metadata is the strongest evidence and
/// carving is what finds files whose metadata is gone, so a scan that omits
/// either reports less than the medium holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stages {
    /// Partition tables, residue sweep and filesystem metadata recovery.
    pub filesystem: bool,
    /// Full-surface signature carving with structural validation.
    pub carving: bool,
    /// Reassembly of images the medium stored in pieces, from the candidates
    /// carving could not complete. Needs `carving`, which is where the
    /// fragmentation points come from.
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

/// What a scan covers and how much machine it may use, validated.
///
/// Built through [`ScanConfig::builder`]; every setter is infallible and all
/// validation happens in [`ScanConfigBuilder::build`] (`M-BUILD-RESULT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

impl Default for ScanConfig {
    /// The whole medium, every stage, one worker per available core, and
    /// neither previews nor labels.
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
    ///
    /// A few per worker, capped so the buffers in flight never exceed
    /// [`MAX_INFLIGHT_BYTES`].
    pub(crate) fn queue_depth(&self) -> usize {
        self.workers
            .get()
            .saturating_mul(QUEUE_DEPTH_PER_WORKER)
            .min(MAX_INFLIGHT_BYTES / self.chunk_bytes.max(1))
            .max(MIN_QUEUE_DEPTH)
    }

    /// The byte range of a medium of `medium_len` bytes this scan covers,
    /// clamped to the medium.
    #[must_use]
    pub fn range_within(&self, medium_len: u64) -> ByteRange {
        let start = self.start.min(medium_len);
        let end = self.end.unwrap_or(medium_len).min(medium_len).max(start);
        ByteRange::new(ByteOffset::new(start), end - start)
    }
}

/// Chainable builder for [`ScanConfig`].
#[derive(Clone, Copy, Debug)]
pub struct ScanConfigBuilder {
    config: ScanConfig,
}

impl ScanConfigBuilder {
    /// Sets the number of worker threads. Defaults to the machine's available
    /// parallelism — never a hardcoded count.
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
    /// Every artifact below it is still recorded with its extents, digest and
    /// dimensions, so the manifest stays a complete account of the medium and
    /// the extents locate the bytes exactly for a rerun with a lower floor.
    /// `argos export` cannot produce them: it reads the session directory,
    /// where an unwritten artifact has no file.
    #[must_use]
    pub fn min_long_side(mut self, min_long_side: u32) -> Self {
        self.config.min_long_side = min_long_side;
        self
    }

    /// How long reassembly may search; `None` searches every candidate however
    /// long it takes.
    ///
    /// When it runs out the stage stops between candidates and the report
    /// records the ceiling, so what was not tried is stated rather than
    /// presented as a medium holding nothing more (`A-CONFIDENCE-HONEST`).
    #[must_use]
    pub fn reassembly_budget(mut self, budget: Option<Duration>) -> Self {
        self.config.reassembly_budget = budget;
        self
    }

    /// Whether to render a preview of every artifact that decodes.
    ///
    /// Off by default: previews are derived files, and a forensic tool should
    /// not put bytes in an output directory that nobody asked for.
    #[must_use]
    pub fn previews(mut self, previews: bool) -> Self {
        self.config.previews = previews;
        self
    }

    /// Whether to label every stored artifact that decodes, and to tell which
    /// ones are copies of another. Off by default.
    ///
    /// Annotation only: it changes nothing about what is recovered or written
    /// (`A-TRIAGE-NOT-VERDICT`).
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

    /// Validates the accumulated settings.
    ///
    /// # Errors
    ///
    /// Fails when the chunk size is outside `MIN_CHUNK_BYTES..=MAX_CHUNK_BYTES`,
    /// when the range is empty, when no stage is enabled, or when reassembly
    /// is asked for without the carving it starts from.
    pub fn build(self) -> Result<ScanConfig, ConfigError> {
        let ScanConfig {
            chunk_bytes,
            start,
            end,
            stages,
            ..
        } = self.config;
        let problem = if !(MIN_CHUNK_BYTES..=MAX_CHUNK_BYTES).contains(&chunk_bytes) {
            ConfigProblem::ChunkSize { chunk_bytes }
        } else if let Some(end) = end.filter(|end| *end <= start) {
            ConfigProblem::EmptyRange { start, end }
        } else if !stages.filesystem && !stages.carving {
            ConfigProblem::NoStages
        } else if stages.reassembly && !stages.carving {
            ConfigProblem::ReassemblyNeedsCarving
        } else {
            return Ok(self.config);
        };
        Err(ConfigError::new(problem))
    }
}

/// A scan could not be configured as asked.
#[derive(Debug)]
pub struct ConfigError {
    problem: ConfigProblem,
    backtrace: Backtrace,
}

#[derive(Debug)]
enum ConfigProblem {
    ChunkSize { chunk_bytes: usize },
    EmptyRange { start: u64, end: u64 },
    NoStages,
    NoViews,
    ReassemblyNeedsCarving,
}

impl ConfigError {
    fn new(problem: ConfigProblem) -> Self {
        Self {
            problem,
            backtrace: Backtrace::capture(),
        }
    }

    /// Backtrace captured where the configuration was rejected.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.problem {
            ConfigProblem::ChunkSize { chunk_bytes } => write!(
                f,
                "chunk size {chunk_bytes} bytes is outside {MIN_CHUNK_BYTES}..={MAX_CHUNK_BYTES}"
            ),
            ConfigProblem::EmptyRange { start, end } => {
                write!(f, "scan range {start}..{end} covers no bytes")
            }
            ConfigProblem::NoStages => {
                f.write_str("a scan with neither filesystem recovery nor carving finds nothing")
            }
            ConfigProblem::NoViews => {
                f.write_str("a scan needs at least one read-only view of the medium")
            }
            ConfigProblem::ReassemblyNeedsCarving => f.write_str(
                "reassembly works on the candidates carving could not complete, so it cannot \
                 run with carving disabled",
            ),
        }?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl Error for ConfigError {}

/// One or more independent read-only views of the same medium.
///
/// The pipeline reads sequentially through one view and validates candidates
/// through the others in parallel, so a scan wants about one view per worker.
/// Opening them is the caller's job — that is where the medium is known.
#[derive(Debug)]
pub struct Medium<V> {
    /// Never empty.
    pub(crate) views: Vec<V>,
    pub(crate) len: u64,
}

impl<V: Read + Seek + Send> Medium<V> {
    /// A medium of `len` bytes read through `views`.
    ///
    /// Every view must address the same bytes at the same offsets; handing in
    /// views of different media produces extents that mean nothing.
    ///
    /// # Errors
    ///
    /// Fails when `views` is empty.
    pub fn new(views: Vec<V>, len: u64) -> Result<Self, ConfigError> {
        if views.is_empty() {
            return Err(ConfigError::new(ConfigProblem::NoViews));
        }
        Ok(Self { views, len })
    }
}

/// A scan run, shared between whoever drives it and whoever controls it.
///
/// Cloning is cheap and shares one run (`M-SERVICES-CLONE`): the thread that
/// calls [`ScanSession::start`] blocks until the scan ends, while any other
/// holder of a clone can [`pause`](ScanSession::pause),
/// [`resume`](ScanSession::resume) or [`cancel`](ScanSession::cancel) it.
///
/// Subscription to a running scan is the [`ProgressSink`] passed to `start`;
/// a CLI renderer, a UI event bridge and a test collector are all the same
/// thing to the engine.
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
    /// candidate. [`RunState::Paused`] is announced once it takes effect. A run
    /// that already ended stays ended.
    pub fn pause(&self) {
        self.inner.control.pause();
    }

    /// Resumes a paused run.
    pub fn resume(&self) {
        self.inner.control.resume();
    }

    /// Stops the run at the next chunk boundary, keeping everything recovered
    /// so far. Cancellation is final.
    pub fn cancel(&self) {
        self.inner.control.cancel();
    }

    /// Runs the scan to completion, to cancellation, or to a sink failure.
    ///
    /// Blocks the calling thread. Corruption never stops the scan: unreadable
    /// regions, invalid candidates and unparseable filesystems are recorded in
    /// the returned [`ScanReport`].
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

    /// Runs the search alone, over fragmentation points a previous run found.
    ///
    /// A scan of a large medium spends its hours locating these; searching from
    /// them takes minutes. This is what lets the budget, the size floor and the
    /// ceilings be tried again without reading the surface a second time.
    ///
    /// The medium is still read: every extent reported is fetched back and
    /// hashed exactly as a scan's is, so pointing this at the wrong disk
    /// recovers nothing rather than something wrong.
    ///
    /// # Errors
    ///
    /// Fails on the same terms as [`ScanSession::start`].
    pub fn reassemble<V, S>(
        &self,
        medium: Medium<V>,
        broken: &[Broken],
        sink: &mut S,
        progress: &dyn ProgressSink,
    ) -> Result<ScanReport, ScanError>
    where
        V: Read + Seek + Send,
        S: ArtifactSink,
    {
        self.run(medium, Some(broken), sink, progress)
    }

    fn run<V, S>(
        &self,
        medium: Medium<V>,
        broken: Option<&[Broken]>,
        sink: &mut S,
        progress: &dyn ProgressSink,
    ) -> Result<ScanReport, ScanError>
    where
        V: Read + Seek + Send,
        S: ArtifactSink,
    {
        let Inner { config, control } = &*self.inner;
        control.begin();
        progress.emit(ScanEvent::StateChanged {
            state: RunState::Running,
        });
        let outcome = pipeline::run(config, control, medium, broken, sink, progress);
        let state = control.end();
        // A run that failed neither finished nor was cancelled, and the error
        // is what says so.
        let report = outcome?;
        progress.emit(ScanEvent::StateChanged { state });
        Ok(ScanReport { state, ..report })
    }
}

/// What pauses and stops a run, which every stage asks between two units of
/// work.
///
/// A plain atomic answers "may I go on?" without contention on the hot path.
/// The locks exist only so that a *paused* run sleeps instead of spinning
/// (`M-THROUGHPUT`), and says so once however many threads stopped.
#[derive(Debug, Default)]
pub(crate) struct Control {
    /// A [`RunState`], as its discriminant.
    state: AtomicU8,
    /// How many times a stop has been asked for, so a stage can tell a request
    /// aimed at itself from one an earlier stage was already stopped by.
    stops: AtomicU64,
    pauses: Mutex<Pauses>,
    /// Held to wait on `resumed`, and apart from `pauses` so that a listener
    /// told of a pause may end it there and then.
    gate: Mutex<()>,
    resumed: Condvar,
}

/// The pauses that took effect.
#[derive(Debug, Default)]
struct Pauses {
    /// When the one in force did, while there is one.
    since: Option<Instant>,
    /// Time spent in those that ended.
    spent: Duration,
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
    fn change(&self, from: RunState, to: RunState) -> bool {
        self.state
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Puts a finished session back into the running state; a cancelled one
    /// stays cancelled.
    fn begin(&self) {
        self.change(RunState::Finished, RunState::Running);
    }

    /// Ends the run, and says how it ended. A pause asked for too late to stop
    /// anything ends with it.
    fn end(&self) -> RunState {
        let ended = self
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state != RunState::Cancelled as u8).then_some(RunState::Finished as u8)
            });
        if ended.is_ok() {
            RunState::Finished
        } else {
            RunState::Cancelled
        }
    }

    fn pause(&self) {
        self.change(RunState::Running, RunState::Paused);
    }

    fn resume(&self) {
        if self.change(RunState::Paused, RunState::Running) {
            self.wake();
        }
    }

    fn cancel(&self) {
        // Counted before the state is published, so a stage that observes the
        // cancellation also observes the request that raised it.
        self.stops.fetch_add(1, Ordering::AcqRel);
        self.state
            .store(RunState::Cancelled as u8, Ordering::Release);
        self.wake();
    }

    /// Wakes whoever is waiting for the end of a pause.
    ///
    /// Through the gate, because a thread that has read the state and is not
    /// yet asleep would miss the call and sleep for ever.
    fn wake(&self) {
        drop(lock(&self.gate));
        self.resumed.notify_all();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == RunState::Cancelled as u8
    }

    /// How many stops have been asked for over this run's life.
    ///
    /// A stage that must not undo the work of the stages before it reads this
    /// when it begins and stops only once the count has grown: a cancellation
    /// raised while an earlier stage was running asked *that* stage to stop.
    pub(crate) fn stops_requested(&self) -> u64 {
        self.stops.load(Ordering::Acquire)
    }

    /// Time this run has spent paused, any pause in force included.
    pub(crate) fn time_paused(&self) -> Duration {
        let pauses = lock(&self.pauses);
        let now = pauses.since.map_or(Duration::ZERO, |since| since.elapsed());
        pauses.spent.saturating_add(now)
    }

    /// Adds a pause that ended to this run's past.
    #[cfg(test)]
    pub(crate) fn pretend_paused_for(&self, spent: Duration) {
        lock(&self.pauses).spent += spent;
    }

    /// Blocks while the run is paused, and says whether it goes on: `false`
    /// when it was cancelled and the caller should stop.
    ///
    /// The first thread to stop tells `progress`, and the first to wake tells
    /// it again. The rest stop as each finishes what it has in hand.
    pub(crate) fn wait_while_paused(&self, progress: &dyn ProgressSink) -> bool {
        while self.state() == RunState::Paused {
            let mut pauses = lock(&self.pauses);
            if pauses.since.is_none() {
                pauses.since = Some(Instant::now());
                progress.emit(ScanEvent::StateChanged {
                    state: RunState::Paused,
                });
            }
            drop(pauses);

            let mut gate = lock(&self.gate);
            while self.state() == RunState::Paused {
                gate = self
                    .resumed
                    .wait(gate)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            drop(gate);

            let mut pauses = lock(&self.pauses);
            if let Some(since) = pauses.since.take() {
                pauses.spent = pauses.spent.saturating_add(since.elapsed());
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
/// is unwinding must still be able to stop the others.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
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

/// What a stage counts its work in.
///
/// Naming the unit is what lets a display say `43%` for one stage without
/// claiming a candidate count is a byte count, and decline to say it where
/// [`Unit::supports_percentage`] answers no.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Unit {
    /// Bytes of the medium.
    #[default]
    Bytes,
    /// Whatever the stage handles one at a time: a volume to read, a candidate
    /// to validate.
    Items,
    /// Units of work, where one item costs more than one of them.
    ///
    /// Reassembly searches each header in more than one pass, so it could not
    /// count headers without standing still through a pass or counting one
    /// twice. Steps are not equal and are not handed out cheapest-first — one
    /// field run measured 3.68 s and 131.65 s per header in two regions of the
    /// same queue — so a fraction of them is not a fraction of the time.
    Steps,
    /// Seconds of wall clock, for a stage that ends on a deadline rather than
    /// on an amount of work.
    ///
    /// Reassembly with a budget: how far it has got through its queue says
    /// nothing about how long it has left, and elapsed against that budget
    /// says exactly that.
    Seconds,
}

impl Unit {
    /// Whether `done` out of `total` of this unit is a fraction a display may
    /// show as a percentage.
    ///
    /// False for [`Unit::Steps`]: shown as one, a run doing its heaviest work
    /// reads as barely started.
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
    /// A stage began.
    ///
    /// Emitted by every stage, including one that will never report progress,
    /// because a stage that cannot say how far along it is must at least be
    /// able to say that it is the one running. Silence between two stages is
    /// indistinguishable from a stall.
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
    /// A region of the medium could not be read and is reported unrecovered,
    /// never fabricated (A-CONFIDENCE-HONEST).
    RegionUnreadable {
        /// Byte range that failed to read.
        range: ByteRange,
    },
    /// An artifact reached the sink. Counts are cumulative for the run.
    ///
    /// Both figures describe artifacts **stored**, never candidates seen: a
    /// signature hit that has not passed its format's state machine is not a
    /// recovery, and counting one as such would overstate the result
    /// (A-CONFIDENCE-HONEST).
    ArtifactStored {
        /// Artifacts handed to the sink so far.
        artifacts: u64,
        /// Sum of their lengths in bytes.
        bytes: u64,
    },
}

/// Receives [`ScanEvent`]s from a running scan.
///
/// Sinks are shared across the pipeline's threads, so `emit` takes `&self` and
/// implementations must be cheap: a slow sink stalls the scan.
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

/// What a completed — or cancelled — scan found.
///
/// Everything here is countable evidence about the run itself; recovered
/// content leaves through the [`ArtifactSink`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanReport {
    /// How the run ended.
    pub state: RunState,
    /// Artifacts handed to the sink.
    pub artifacts: u64,
    /// Signature hits that failed structural validation.
    pub rejected_candidates: u64,
    /// Ranges the medium refused to read. Their content is unknown; nothing
    /// was fabricated for them and no artifact overlaps one.
    pub unreadable: Vec<ByteRange>,
    /// What the run reached and what it stopped short of.
    pub coverage: Coverage,
    /// How triage ran.
    pub triage: TriageRun,
    /// Volumes located, current and residual.
    pub volumes: Vec<Volume>,
    /// Every fragmentation point carving localized, in medium order, which is
    /// where [`ScanSession::reassemble`] can start from.
    pub fragmentation: Vec<Broken>,
    /// Files an orphaned `FILE` record still names, whose content this run
    /// could not place.
    ///
    /// **Not recoveries, and never counted as artifacts**: no bytes were read
    /// for them and no extent is claimed. A record keeps a file's name, size
    /// and times long after the boot sector that would locate its content is
    /// gone, so a run that discarded them would report a medium as emptier
    /// than the medium says it is (`A-CONFIDENCE-HONEST`).
    pub lost_files: Vec<LostFile>,
    /// What was learned about each stored artifact, in the order they were
    /// stored. Annotations only: nothing here can remove an artifact
    /// (A-TRIAGE-NOT-VERDICT).
    pub annotations: Vec<Annotation>,
    /// Preview images rendered. Zero when previews were not requested.
    pub previews_written: u64,
    /// Artifacts whose preview could not be written. Each one is a thumbnail
    /// that is missing from the output directory and nothing more: the
    /// artifact itself was stored, hashed and recorded before this was tried.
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

#[cfg(test)]
mod tests {
    use std::hint;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::Duration;

    use super::{Control, Discard};

    /// Enough to pass many times through the few nanoseconds between a thread
    /// reading that the run is paused and that thread falling asleep.
    const ROUNDS: u32 = 20_000;

    #[test]
    #[cfg_attr(miri, ignore = "thousands of rounds of two real threads")]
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
            // A different wait each round, so the end of the pause lands at
            // every point of the other thread's way to sleep.
            for _ in 0..expected % 200 {
                hint::spin_loop();
            }
            control.resume();
            let goes_on = woken.recv_timeout(Duration::from_secs(20));
            assert_eq!(goes_on, Ok(true), "round {expected} never woke up");
        }
    }
}
