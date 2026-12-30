#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

use std::error::Error;
use std::io::{Read, Seek};
use std::num::NonZeroUsize;
use std::ops::{Bound, RangeBounds};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::carve::BrokenImage;
use crate::carve::graft::HeaderDonor;
use crate::finding::{ArtifactSink, ByteOffset, ByteRange, LostFile, Stage, display_as_serialized};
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

pub const MIN_CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_CHUNK_BYTES: usize = 256 * 1024 * 1024;
pub const DEFAULT_REASSEMBLY_BUDGET: Duration = Duration::from_hours(2);
pub const DEFAULT_MIN_LONG_SIDE: u32 = 300;

const DEFAULT_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const FALLBACK_WORKERS: NonZeroUsize = NonZeroUsize::new(4).expect("4 is not zero");
const QUEUE_DEPTH_PER_WORKER: usize = 2;
const MIN_QUEUE_DEPTH: usize = 2;
const MAX_INFLIGHT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stages {
    pub filesystem: bool,
    pub carving: bool,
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
    #[must_use]
    pub fn builder() -> ScanConfigBuilder {
        ScanConfigBuilder {
            config: Self::default(),
        }
    }

    #[must_use]
    pub fn workers(&self) -> NonZeroUsize {
        self.workers
    }

    pub(crate) fn queue_depth(&self) -> usize {
        self.workers
            .get()
            .saturating_mul(QUEUE_DEPTH_PER_WORKER)
            .min(MAX_INFLIGHT_BYTES / self.chunk_bytes)
            .max(MIN_QUEUE_DEPTH)
    }

    #[must_use]
    pub fn range_within(&self, medium_len: u64) -> ByteRange {
        let start = self.start.min(medium_len);
        let end = self.end.unwrap_or(medium_len).min(medium_len).max(start);
        ByteRange::new(ByteOffset::new(start), end - start)
    }
}

#[derive(Clone, Debug)]
pub struct ScanConfigBuilder {
    config: ScanConfig,
}

impl ScanConfigBuilder {
    #[must_use]
    pub fn workers(mut self, workers: NonZeroUsize) -> Self {
        self.config.workers = workers;
        self
    }

    #[must_use]
    pub fn chunk_bytes(mut self, chunk_bytes: usize) -> Self {
        self.config.chunk_bytes = chunk_bytes;
        self
    }

    #[must_use]
    pub fn min_long_side(mut self, min_long_side: u32) -> Self {
        self.config.min_long_side = min_long_side;
        self
    }

    #[must_use]
    pub fn reassembly_budget(mut self, budget: Option<Duration>) -> Self {
        self.config.reassembly_budget = budget;
        self
    }

    #[must_use]
    pub fn reference(mut self, donor: HeaderDonor) -> Self {
        self.config.reference = Some(donor);
        self
    }

    #[must_use]
    pub fn previews(mut self, previews: bool) -> Self {
        self.config.previews = previews;
        self
    }

    #[must_use]
    pub fn triage(mut self, triage: bool) -> Self {
        self.config.triage = triage;
        self
    }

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

    #[must_use]
    pub fn stages(mut self, stages: Stages) -> Self {
        self.config.stages = stages;
        self
    }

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

#[derive(Debug)]
pub struct Medium<V> {
    pub(crate) views: Vec<V>,
    pub(crate) len: u64,
}

impl<V: Read + Seek + Send> Medium<V> {
    pub fn new(views: Vec<V>, len: u64) -> Result<Self, ConfigError> {
        if views.is_empty() {
            return Err(ConfigError::NoViews);
        }
        Ok(Self { views, len })
    }
}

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
    #[must_use]
    pub fn new(config: ScanConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                control: Control::default(),
            }),
        }
    }

    #[must_use]
    pub fn state(&self) -> RunState {
        self.inner.control.state()
    }

    pub fn pause(&self) {
        self.inner.control.pause();
    }

    pub fn resume(&self) {
        self.inner.control.resume();
    }

    pub fn cancel(&self) {
        self.inner.control.cancel();
    }

    pub fn start<V: Read + Seek + Send, S: ArtifactSink>(
        &self,
        medium: Medium<V>,
        sink: &mut S,
        progress: &dyn ProgressSink,
    ) -> Result<ScanReport, ScanError> {
        self.run(medium, None, sink, progress)
    }

    pub fn reassemble<V: Read + Seek + Send, S: ArtifactSink>(
        &self,
        medium: Medium<V>,
        earlier: Manifest,
        sink: &mut S,
        progress: &dyn ProgressSink,
    ) -> Result<ScanReport, ScanError> {
        self.run(medium, Some(earlier), sink, progress)
    }

    fn run<V: Read + Seek + Send, S: ArtifactSink>(
        &self,
        medium: Medium<V>,
        earlier: Option<Manifest>,
        sink: &mut S,
        progress: &dyn ProgressSink,
    ) -> Result<ScanReport, ScanError> {
        let Inner { config, control } = &*self.inner;
        control.start();
        progress.emit(ScanEvent::StateChanged {
            state: RunState::Running,
        });
        let outcome = pipeline::run(config, Monitor { control, progress }, medium, earlier, sink);
        let state = control.finish();
        let report = outcome?;
        progress.emit(ScanEvent::StateChanged { state });
        Ok(ScanReport { state, ..report })
    }
}

#[derive(Debug, Default)]
pub(crate) struct Control {
    state: AtomicU8,
    stops: AtomicU64,
    pause_clock: Mutex<PauseClock>,
    gate: Mutex<()>,
    resumed: Condvar,
}

#[derive(Debug, Default)]
struct PauseClock {
    paused_since: Option<Instant>,
    total: Duration,
}

impl Control {
    fn state(&self) -> RunState {
        RunState::ALL[usize::from(self.state.load(Ordering::Acquire))]
    }

    fn transition(&self, from: RunState, to: RunState) -> bool {
        self.state
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn start(&self) {
        self.transition(RunState::Finished, RunState::Running);
    }

    fn finish(&self) -> RunState {
        loop {
            let state = self.state();
            if state == RunState::Cancelled {
                return state;
            }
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
        self.stops.fetch_add(1, Ordering::AcqRel);
        self.state
            .store(RunState::Cancelled as u8, Ordering::Release);
        self.wake_paused_threads();
    }

    fn wake_paused_threads(&self) {
        drop(lock_ignoring_poison(&self.gate));
        self.resumed.notify_all();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state() == RunState::Cancelled
    }

    pub(crate) fn stops_requested(&self) -> u64 {
        self.stops.load(Ordering::Acquire)
    }

    pub(crate) fn time_paused(&self) -> Duration {
        let pauses = lock_ignoring_poison(&self.pause_clock);
        let now = pauses
            .paused_since
            .map_or(Duration::ZERO, |since| since.elapsed());
        pauses.total.saturating_add(now)
    }

    #[cfg(test)]
    pub(crate) fn add_paused_time(&self, spent: Duration) {
        lock_ignoring_poison(&self.pause_clock).total += spent;
    }

    pub(crate) fn wait_while_paused(&self, progress: &dyn ProgressSink) -> bool {
        while self.state() == RunState::Paused {
            self.announce_pause(progress);
            self.sleep_while_paused();
            self.announce_resumption(progress);
        }
        !self.is_cancelled()
    }

    fn announce_pause(&self, progress: &dyn ProgressSink) {
        let mut clock = lock_ignoring_poison(&self.pause_clock);
        if clock.paused_since.is_none() && self.state() == RunState::Paused {
            clock.paused_since = Some(Instant::now());
            progress.emit(ScanEvent::StateChanged {
                state: RunState::Paused,
            });
        }
    }

    fn sleep_while_paused(&self) {
        let mut gate = lock_ignoring_poison(&self.gate);
        while self.state() == RunState::Paused {
            gate = self
                .resumed
                .wait(gate)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn announce_resumption(&self, progress: &dyn ProgressSink) {
        let mut clock = lock_ignoring_poison(&self.pause_clock);
        if let Some(since) = clock.paused_since.take() {
            clock.total = clock.total.saturating_add(since.elapsed());
            if !self.is_cancelled() {
                progress.emit(ScanEvent::StateChanged {
                    state: RunState::Running,
                });
            }
        }
    }
}

fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    #[default]
    Running,
    Paused,
    Cancelled,
    Finished,
}

impl RunState {
    const ALL: [Self; 4] = [Self::Running, Self::Paused, Self::Cancelled, Self::Finished];
}

display_as_serialized!(RunState, Unit);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Unit {
    #[default]
    Bytes,
    Items,
    Steps,
    Seconds,
}

impl Unit {
    #[must_use]
    pub const fn supports_percentage(self) -> bool {
        !matches!(self, Self::Steps)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanEvent {
    StageStarted {
        stage: Stage,
        unit: Unit,
        total: u64,
    },
    StageProgress {
        stage: Stage,
        unit: Unit,
        done: u64,
        total: u64,
    },
    StageFinished {
        stage: Stage,
        findings: u64,
    },
    StateChanged {
        state: RunState,
    },
    RegionUnreadable {
        range: ByteRange,
    },
    ArtifactStored {
        artifacts: u64,
        bytes: u64,
    },
}

pub trait ProgressSink: Send + Sync {
    fn emit(&self, event: ScanEvent);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Discard;

impl ProgressSink for Discard {
    fn emit(&self, _event: ScanEvent) {}
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanReport {
    pub state: RunState,
    pub artifacts: u64,
    pub rejected_candidates: u64,
    pub unreadable: Vec<ByteRange>,
    pub coverage: Coverage,
    pub triage: TriageRun,
    pub volumes: Vec<Volume>,
    pub fragmentation: Vec<BrokenImage>,
    pub leftovers: Option<Vec<ByteRange>>,
    pub lost_files: Vec<LostFile>,
    pub annotations: Vec<Annotation>,
    pub previews_written: u64,
    pub previews_failed: u64,
}

impl ScanReport {
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.state == RunState::Finished
            && self.unreadable.is_empty()
            && self.coverage.ceilings.is_empty()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("cannot store a recovered artifact: {0}")]
    Sink(Box<dyn Error + Send + Sync>),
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

    const ROUNDS: u32 = 20_000;

    #[test]
    fn a_pause_that_ends_as_a_thread_falls_asleep_still_wakes_it() {
        let (control, round) = (Arc::new(Control::default()), Arc::new(AtomicU32::new(0)));
        let (awake, woken) = mpsc::channel();
        let (sleeper, turn) = (Arc::clone(&control), Arc::clone(&round));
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
            for _ in 0..expected % 200 {
                hint::spin_loop();
            }
            control.resume();
            let goes_on = woken.recv_timeout(Duration::from_secs(20));
            assert_eq!(goes_on, Ok(true), "round {expected} never woke up");
        }
    }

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
                thread::sleep(Duration::from_millis(1));
                self.control.resume();
            }
        }
    }

    const THREADS: u32 = 4;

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
