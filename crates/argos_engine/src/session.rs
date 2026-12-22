//! The driving port: a scan you can start, watch, pause and stop.

use std::fmt;
use std::io::{Read, Seek};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::annotate::TriageOutcome;
use crate::carve::reassemble::{Broken, Cost};
use crate::config::{ConfigError, ScanConfig};
use crate::finding::{ArtifactSink, ByteRange, Digest, Stage};
use crate::fs::{Volume, ntfs};
use crate::triage::{AcceptAll, CacheRun, Classifier, ModelIdentity, Standing};
use crate::{ScanError, pipeline};

/// One or more independent read-only views of the same medium.
///
/// The pipeline reads sequentially through one view and validates candidates
/// through the others in parallel, so a scan wants about one view per worker.
/// Opening them is the caller's job — that is where the medium is known.
#[derive(Debug)]
pub struct Medium<V> {
    views: Vec<V>,
    len: u64,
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
            return Err(ConfigError::no_views());
        }
        Ok(Self { views, len })
    }

    /// Length of the medium in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the medium holds no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of independent views available.
    #[must_use]
    pub fn views(&self) -> usize {
        self.views.len()
    }

    pub(crate) fn into_parts(self) -> (Vec<V>, u64) {
        (self.views, self.len)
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

struct Inner {
    config: ScanConfig,
    control: Control,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inner")
            .field("config", &self.config)
            .field("state", &self.control.state())
            .finish()
    }
}

impl ScanSession {
    /// A session that will run `config` when started.
    #[must_use]
    pub fn new(config: ScanConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                control: Control::new(),
            }),
        }
    }

    /// The configuration this session runs.
    #[must_use]
    pub fn config(&self) -> &ScanConfig {
        &self.inner.config
    }

    /// The run's current lifecycle state.
    #[must_use]
    pub fn state(&self) -> RunState {
        self.inner.control.state()
    }

    /// Suspends the run at the next chunk boundary. A run that already ended
    /// stays ended.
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

    /// Runs the scan to completion, to cancellation, or to a sink failure,
    /// without triage: every artifact is reported unscored, exactly as the
    /// null classifier would leave it.
    ///
    /// Blocks the calling thread. Corruption never stops the scan: unreadable
    /// regions, invalid candidates and unparseable filesystems are recorded in
    /// the returned [`ScanReport`].
    ///
    /// # Errors
    ///
    /// Fails only when `sink` refuses an artifact.
    pub fn start<V, S, P>(
        &self,
        medium: Medium<V>,
        sink: &mut S,
        progress: &P,
    ) -> Result<ScanReport, ScanError>
    where
        V: Read + Seek + Send,
        S: ArtifactSink,
        P: ProgressSink + ?Sized,
    {
        self.run(medium, sink, progress, None::<&mut AcceptAll>)
    }

    /// Runs the scan with a classifier annotating the persisted artifacts.
    ///
    /// The classifier is consulted strictly after every artifact is stored,
    /// hashed and recorded; its output is carried in
    /// [`ScanReport::triage`] and cannot change
    /// what was recovered (A-TRIAGE-NOT-VERDICT).
    ///
    /// # Errors
    ///
    /// Fails only when `sink` refuses an artifact — never because of the
    /// classifier, whose failures leave artifacts unscored.
    pub fn start_with_classifier<V, S, P, C>(
        &self,
        medium: Medium<V>,
        sink: &mut S,
        progress: &P,
        classifier: &mut C,
    ) -> Result<ScanReport, ScanError>
    where
        V: Read + Seek + Send,
        S: ArtifactSink,
        P: ProgressSink + ?Sized,
        C: Classifier + Send,
    {
        self.run(medium, sink, progress, Some(classifier))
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
    /// Fails only when `sink` refuses an artifact.
    pub fn reassemble<V, S, P>(
        &self,
        medium: Medium<V>,
        broken: &[Broken],
        sink: &mut S,
        progress: &P,
    ) -> Result<ScanReport, ScanError>
    where
        V: Read + Seek + Send,
        S: ArtifactSink,
        P: ProgressSink + ?Sized,
    {
        self.inner.control.begin();
        progress.emit(ScanEvent::StateChanged {
            state: RunState::Running,
        });
        let outcome = pipeline::resume(
            &self.inner.config,
            &self.inner.control,
            medium,
            broken,
            sink,
            progress,
            None::<&mut AcceptAll>,
        );
        let state = if self.inner.control.is_cancelled() {
            RunState::Cancelled
        } else {
            RunState::Finished
        };
        self.inner.control.finish(state);
        progress.emit(ScanEvent::StateChanged { state });
        outcome.map(|mut report| {
            report.state = state;
            report
        })
    }

    fn run<V, S, P, C>(
        &self,
        medium: Medium<V>,
        sink: &mut S,
        progress: &P,
        classifier: Option<&mut C>,
    ) -> Result<ScanReport, ScanError>
    where
        V: Read + Seek + Send,
        S: ArtifactSink,
        P: ProgressSink + ?Sized,
        C: Classifier + Send,
    {
        self.inner.control.begin();
        progress.emit(ScanEvent::StateChanged {
            state: RunState::Running,
        });
        let outcome = pipeline::run(
            &self.inner.config,
            &self.inner.control,
            medium,
            sink,
            progress,
            classifier,
        );
        let state = if self.inner.control.is_cancelled() {
            RunState::Cancelled
        } else {
            RunState::Finished
        };
        self.inner.control.finish(state);
        progress.emit(ScanEvent::StateChanged { state });
        outcome.map(|mut report| {
            report.state = state;
            report
        })
    }
}

/// The pause/cancel flag every stage checks at chunk granularity.
///
/// A plain atomic answers "should I stop?" without contention on the hot path;
/// the mutex and condvar exist only so a *paused* run sleeps instead of
/// spinning (`M-THROUGHPUT`).
pub struct Control {
    state: AtomicU8,
    /// How many times a stop has been asked for, so a stage can tell a request
    /// aimed at itself from one an earlier stage was already stopped by.
    stops: AtomicU64,
    gate: Mutex<()>,
    resumed: Condvar,
}

/// [`RunState`] as stored in the atomic.
const RUNNING: u8 = 0;
const PAUSED: u8 = 1;
const CANCELLED: u8 = 2;
const FINISHED: u8 = 3;

impl Control {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(RUNNING),
            stops: AtomicU64::new(0),
            gate: Mutex::new(()),
            resumed: Condvar::new(),
        }
    }

    fn state(&self) -> RunState {
        match self.state.load(Ordering::Acquire) {
            PAUSED => RunState::Paused,
            CANCELLED => RunState::Cancelled,
            FINISHED => RunState::Finished,
            _ => RunState::Running,
        }
    }

    /// Puts a fresh or finished session back into the running state; a
    /// cancelled session stays cancelled.
    fn begin(&self) {
        let _ = self
            .state
            .compare_exchange(FINISHED, RUNNING, Ordering::AcqRel, Ordering::Acquire);
    }

    fn finish(&self, state: RunState) {
        if state == RunState::Finished {
            let _ =
                self.state
                    .compare_exchange(RUNNING, FINISHED, Ordering::AcqRel, Ordering::Acquire);
        }
        self.resumed.notify_all();
    }

    fn pause(&self) {
        let _ = self
            .state
            .compare_exchange(RUNNING, PAUSED, Ordering::AcqRel, Ordering::Acquire);
    }

    fn resume(&self) {
        if self
            .state
            .compare_exchange(PAUSED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.resumed.notify_all();
        }
    }

    fn cancel(&self) {
        // Counted before the state is published, so a stage that observes the
        // cancellation also observes the request that raised it.
        self.stops.fetch_add(1, Ordering::AcqRel);
        self.state.store(CANCELLED, Ordering::Release);
        self.resumed.notify_all();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == CANCELLED
    }

    /// How many stops have been asked for over this run's life.
    ///
    /// A stage that must not undo the work of the stages before it reads this
    /// when it begins and stops only once the count has grown: a cancellation
    /// raised while an earlier stage was running asked *that* stage to stop.
    pub(crate) fn stops_requested(&self) -> u64 {
        self.stops.load(Ordering::Acquire)
    }

    /// Blocks while the run is paused. Returns `false` when the run was
    /// cancelled and the caller should stop.
    pub(crate) fn wait_while_paused(&self) -> bool {
        if self.state.load(Ordering::Acquire) != PAUSED {
            return !self.is_cancelled();
        }
        let mut gate = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while self.state.load(Ordering::Acquire) == PAUSED {
            gate = self
                .resumed
                .wait(gate)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        !self.is_cancelled()
    }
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

impl RunState {
    /// Whether no further work will happen in this state.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Cancelled | Self::Finished)
    }
}

impl std::fmt::Display for RunState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Cancelled => "cancelled",
            Self::Finished => "finished",
        };
        f.write_str(name)
    }
}

/// What a stage counts its work in.
///
/// A stage that reads the medium measures itself in bytes; one that examines
/// candidates or labels artifacts measures itself in those; one that ends on a
/// clock measures itself in seconds. Naming the unit is what lets a display say
/// `43%` for one without claiming a candidate count is a byte count — and what
/// lets it decline to say it for a unit that cannot support one.
///
/// Only [`Unit::Bytes`], [`Unit::Items`] and [`Unit::Seconds`] support a
/// percentage. [`Unit::Steps`] does not, and a display must not compute one
/// from it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Unit {
    /// Bytes of the medium.
    #[default]
    Bytes,
    /// Whatever the stage handles one at a time: a candidate to validate, a
    /// fragment set to reassemble, an artifact to label.
    Items,
    /// Units of work, where one item costs more than one of them.
    ///
    /// A stage whose item is searched in several passes cannot report items
    /// without either standing still through a pass or counting an item twice.
    /// It counts steps instead, and says so: `3706 of 16321 steps` invites no
    /// arithmetic about how many items are left, which `3706 of 16321 items`
    /// does — wrongly, when an item costs three.
    ///
    /// Steps are not equal, and where the queue is ordered by how promising an
    /// item is rather than by what it costs, they are not even ordered: the
    /// field run behind `docs/defects/09` measured 3.68 s and 131.65 s per
    /// header in two regions of the same queue, with the expensive ones first.
    /// A fraction of the steps is therefore not a fraction of the time, and
    /// [`Unit::supports_percentage`] answers `false` here for that reason.
    Steps,
    /// Seconds of wall clock, for a stage that ends on a deadline rather than
    /// on an amount of work.
    ///
    /// Reassembly is the one. Its budget is wall-clock because a decode's cost
    /// is not a constant and the stage cannot tell which case it is in until it
    /// is there, so how far it has got through its queue says nothing about how
    /// long it has left. Elapsed against that budget says exactly that, and
    /// reaches its end when the stage does.
    Seconds,
}

impl Unit {
    /// Whether `done` out of `total` of this unit is a fraction a display may
    /// show as a percentage.
    ///
    /// False for [`Unit::Steps`], whose units cost different amounts and are
    /// not handed out cheapest-first. A display that shows one anyway reports a
    /// run doing its heaviest work as barely started, which is what the run in
    /// `docs/defects/09` was cancelled for.
    #[must_use]
    pub const fn supports_percentage(self) -> bool {
        match self {
            Self::Bytes | Self::Items | Self::Seconds => true,
            Self::Steps => false,
        }
    }
}

impl std::fmt::Display for Unit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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
#[non_exhaustive]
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
    /// Emitted once per artifact, which is the granularity a recovery happens
    /// at — not per sector and not per candidate (`M-LOG-OVERHEAD`). It exists
    /// so a display can say what has actually been recovered while it is
    /// happening, rather than only once the stage ends.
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

impl<T: ProgressSink + ?Sized> ProgressSink for &T {
    fn emit(&self, event: ScanEvent) {
        (**self).emit(event);
    }
}

/// The bounds a run reached, each meaning it looked at less than it set out to.
///
/// Every one of these is a deliberate limit on how long a stage may take, and
/// every one of them is reported rather than applied quietly: a scan that
/// stopped early and said nothing would be telling its reader the medium held
/// no more, which is a different claim entirely (A-CONFIDENCE-HONEST).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ceilings {
    /// Reassembly ran out of its decode budget, so candidates were left
    /// untried.
    pub reassembly_decodes: bool,
    /// The block search stopped at its byte ceiling before it had looked at
    /// every region around a fragmentation point. About how much was *read*,
    /// where the decode budget is about how much was tried.
    pub reassembly_search: bool,
    /// A detector hit its cap and stopped collecting, so the sweep covered the
    /// surface but did not report everything it saw. A medium that does this
    /// is patterned, deliberately or otherwise.
    pub detection: bool,
}

impl Ceilings {
    /// Each ceiling reached, named for a reader.
    pub fn reached(self) -> impl Iterator<Item = &'static str> {
        [
            (self.reassembly_decodes, "reassembly decode budget"),
            (self.reassembly_search, "reassembly search ceiling"),
            (self.detection, "detection cap"),
        ]
        .into_iter()
        .filter_map(|(hit, name)| hit.then_some(name))
    }
}

/// What a completed — or cancelled — scan found.
///
/// Everything here is countable evidence about the run itself; recovered
/// content leaves through the [`ArtifactSink`](crate::finding::ArtifactSink).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanReport {
    /// How the run ended.
    pub state: RunState,
    /// Artifacts handed to the sink.
    pub artifacts: u64,
    /// Signature hits that failed structural validation.
    pub rejected_candidates: u64,
    /// Artifacts dropped because an identical content hash was already
    /// reported.
    pub duplicates: u64,
    /// Findings whose claimed bytes could not be read back from the medium,
    /// so they were dropped rather than reported from whatever was there.
    pub unrecoverable: u64,
    /// Findings dropped because their bytes overlap a range the medium refused.
    ///
    /// Distinct from [`ScanReport::unrecoverable`], which is about a read that
    /// failed at report time; this is about bytes the sweep already knew it
    /// never got. Counted because the signature that started each of them was
    /// real: damage that costs recoveries must not read as a medium that held
    /// nothing (A-CONFIDENCE-HONEST).
    pub dropped_unreadable: u64,
    /// Artifacts recognised, recorded and deliberately not written, because
    /// the run was asked to leave synthetic assets out of the directory. They
    /// are in the manifest with their extents: the account stays complete.
    pub omitted_assets: u64,
    /// Bytes of the medium the sweep covered.
    pub bytes_swept: u64,
    /// Ranges the medium refused to read. Their content is unknown; nothing
    /// was fabricated for them and no artifact overlaps one.
    pub unreadable: Vec<ByteRange>,
    /// Volumes located, current and residual.
    pub volumes: Vec<Volume>,
    /// Every fragmentation point carving localized, in medium order.
    ///
    /// Recorded so the search can be run again without sweeping the medium
    /// again: locating these is what the sweep and the validation stage cost,
    /// and on a terabyte that is hours, while searching from them is minutes.
    /// A later run reads them back and starts at stage E.
    pub fragmentation: Vec<Broken>,
    /// Images recovered by reassembling fragments.
    pub reassembled: u64,
    /// Broken candidates reassembly was offered.
    pub reassembly_attempted: u64,
    /// What the searches spent, by the kind of work they spent it on.
    ///
    /// The stage is where a scan of a large medium spends most of its hours,
    /// and the hypothesis count alone cannot say what those hours went on: a
    /// hypothesis is a resumed probe over one continuation's bytes, while
    /// preparing a path, re-decoding a complete assembly and rendering a frame
    /// each cost the whole image. Without this a finished run reports how long
    /// it took and nothing about what it was doing.
    pub reassembly_cost: Cost,
    /// Images reported as the part of themselves that decodes, because their
    /// remainder is not on the medium to be found.
    pub partial_prefixes: u64,
    /// Broken candidates the search left alone because the frame declares a
    /// picture below the size floor.
    ///
    /// They are not lost: what carving established about each is still
    /// reported, and a run with a lower floor searches them. Counting them
    /// separately is what keeps "the search found nothing here" distinct from
    /// "the search did not look here" (`A-CONFIDENCE-HONEST`).
    pub reassembly_skipped_small: u64,
    /// Which of the run's ceilings were reached, if any.
    pub ceilings: Ceilings,
    /// Deletion events the change journals recorded.
    ///
    /// Names and moments, never extents: an event says a file was removed,
    /// which is not evidence its bytes survived (A-CONFIDENCE-HONEST).
    pub journal_deletions: u64,
    /// Residual `FILE`-record regions that could not be attributed to an NTFS
    /// volume, so their extents could not be resolved. They are counted, not
    /// guessed at.
    pub unattributed_residue: u64,
    /// Residual `FILE`-record regions a confirmed NTFS volume did cover, whose
    /// run lists were therefore resolved against a real geometry.
    ///
    /// The denominator [`ScanReport::unattributed_residue`] never had: without
    /// it, a run that resolved every region it found and a run that found
    /// almost none report the same way.
    pub attributed_residue: u64,
    /// What the passes over orphaned `FILE` records counted, attributed
    /// regions and unattributed alike.
    pub orphan_census: ntfs::Census,
    /// Filesystem-metadata claims dropped because the first extent carried no
    /// recognisable signature.
    ///
    /// The metadata said a file was here; the bytes here are not that file.
    /// Counting them is what separates "the clusters were reused" from "the
    /// geometry these were resolved against is wrong" — two conclusions the
    /// same silence used to serve (`A-CONFIDENCE-HONEST`).
    pub metadata_unconfirmed: u64,
    /// Files an orphaned `FILE` record still names, whose content this run
    /// could not place.
    ///
    /// **Not recoveries, and never counted as artifacts**: no bytes were read
    /// for them and no extent is claimed. What they are is evidence. A record
    /// keeps a file's name, size and times long after the boot sector that
    /// would locate its content is gone, and those three survive without any
    /// geometry at all — so a run that discards them reports a medium as
    /// emptier than the medium says it is (`A-CONFIDENCE-HONEST`).
    ///
    /// Each carries its run list whole, in the volume's own units, which is
    /// what makes a candidate geometry testable afterwards: the right cluster
    /// size is the one whose runs resolve to the file the record names.
    pub lost_files: Vec<ntfs::LostFile>,
    /// One triage annotation per persisted artifact, in emit order. Empty when
    /// triage did not run. Annotations only: nothing here can remove an
    /// artifact (A-TRIAGE-NOT-VERDICT).
    pub triage: Vec<TriageOutcome>,
    /// Identity of the model that scored this scan, when one did
    /// (A-MODEL-PINNED).
    pub triage_model: Option<ModelIdentity>,
    /// Artifacts that received a score.
    pub triage_scored: u64,
    /// Artifacts triage saw but could not score — too large to decode within
    /// bounds, undecodable, or left over after a classifier failure.
    pub triage_unscored: u64,
    /// Whether the classifier failed mid-run, leaving artifacts unscored that
    /// a healthy one would have scored.
    pub triage_degraded: bool,
    /// Where each written artifact stands in a list, keyed by content hash.
    ///
    /// A sort key, not a verdict: a recovery of a used disk writes hundreds of
    /// thousands of artifacts and a few hundred photographs, and this is what
    /// lets a reader put the photographs first. Every written artifact has one
    /// and nothing is removed by it (A-TRIAGE-NOT-VERDICT).
    pub standings: Vec<(Digest, Standing)>,
    /// Artifacts found among same-sized neighbours, with how many there were.
    ///
    /// The signature of a thumbnail cache, which a used medium holds far more
    /// of than photographs. It is a count of neighbours and nothing more: no
    /// artifact is removed, reclassified or ranked by it
    /// (A-CONFIDENCE-HONEST).
    pub cache_runs: Vec<CacheRun>,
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
            && self.ceilings.reached().next().is_none()
    }
}
