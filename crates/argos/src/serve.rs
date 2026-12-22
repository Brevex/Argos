//! `argos serve`: the engine as a process that a window talks to.
//!
//! A client writes one JSON-RPC request to a line on stdin, and reads replies
//! and notifications, one to a line, from stdout. **So every byte on stdout is
//! a message.** [`send`] is the only thing that writes there, and nothing else
//! in this process may print.
//!
//! The calls are the terminal's commands under another name. Both run the same
//! [`jobs`], so a window can do nothing the command line cannot
//! (`A-CLI-FIRST`). One job runs at a time, in a thread of its own, which
//! leaves this one free to hear that it should pause or stop.

use std::io::{self, BufRead, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{panic, process};

use anyhow::Context;
use argos_device::acquire::Progress;
use argos_device::disks::{self, NodeKind};
use argos_engine::manifest::Manifest;
use argos_engine::{ProgressSink, ScanConfig, ScanEvent, ScanSession, Stages};
use argos_ipc::{
    Call, Done, ErrorCode, Notification, Reply, Request, Response, SCHEMA_VERSION, dto,
};
use serde::{Deserialize, Serialize};

use crate::jobs::{self, Acquisition, Scan};
use crate::{lock, results};

/// Answers requests until the client goes away, then stops the job running and
/// waits for it.
///
/// Never fails. A broken line, an unknown method and a job that cannot start
/// are each an error *reply*, because the connection outlives any one call.
pub fn run() {
    // A job that died looks to a client like one that is thinking. The end of
    // the process does not: the pipe closes.
    let report = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        report(info);
        process::exit(101);
    }));

    let mut engine = Engine::default();
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if !line.trim().is_empty() {
            engine.answer(&line);
        }
    }
    // A scan that is stopped still writes its manifest. Without one, nobody
    // could attribute the files it left to a sector (`A-PROVENANCE`).
    if let Some(job) = engine.job {
        job.control.cancel();
        let _ = job.worker.join();
    }
}

/// Writes one message as one line.
///
/// Holding stdout keeps two threads from mixing theirs. A failure is dropped:
/// it means the client is gone, which the loop reading its calls is about to
/// learn, and there is nobody left to tell.
fn send(message: &impl Serialize) {
    if let Ok(line) = argos_ipc::line(message) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
    }
}

/// Why a call failed, and the words for it.
type Refusal = (ErrorCode, String);

/// One connection.
#[derive(Default)]
struct Engine {
    /// Whether both sides agreed on the format. Nothing is done before that.
    ready: bool,
    job: Option<Job>,
}

/// The job running, or the last one that did.
struct Job {
    control: Control,
    /// Raised before the client is told that the job ended, so that it can ask
    /// for the next one as soon as it hears.
    over: Arc<AtomicBool>,
    worker: JoinHandle<()>,
}

/// What pauses and stops a job.
enum Control {
    Scan(ScanSession),
    /// Raised to stop the copy.
    Copy(Arc<AtomicBool>),
}

impl Control {
    fn cancel(&self) {
        match self {
            Self::Scan(session) => session.cancel(),
            Self::Copy(stop) => stop.store(true, Ordering::Release),
        }
    }
}

/// Just enough of a request to refuse it when the rest makes no sense.
#[derive(Deserialize)]
struct Envelope {
    id: Option<u64>,
}

impl Engine {
    /// Answers one line.
    ///
    /// The id is read first and alone. A client waits for the id it sent, so a
    /// request this version does not know has to be refused under it.
    fn answer(&mut self, line: &str) {
        let id = serde_json::from_str::<Envelope>(line)
            .ok()
            .and_then(|envelope| envelope.id);
        let outcome = match serde_json::from_str::<Request>(line) {
            Ok(request) => self.call(request.call),
            Err(error) if id.is_some() => Err((ErrorCode::InvalidRequest, error.to_string())),
            Err(error) => Err((ErrorCode::Parse, error.to_string())),
        };
        send(&match outcome {
            Ok(reply) => Response::ok(id, reply),
            Err((code, message)) => Response::failed(id, code, message),
        });
    }

    fn call(&mut self, call: Call) -> Result<Reply, Refusal> {
        if !self.ready && !matches!(call, Call::Handshake { .. }) {
            return Err((
                ErrorCode::NotReady,
                "handshake first: the wire format has to be agreed before anything reads a medium"
                    .to_owned(),
            ));
        }
        let running = self.job.as_ref().map(|job| &job.control);
        match call {
            Call::Handshake { schema } => return self.handshake(schema),
            Call::DevicesList => return Ok(Reply::Inventory(Box::new(inventory()))),
            Call::ScanStart(request) => return self.scan(&request),
            Call::AcquireStart { source, to } => return self.copy(source, to),
            Call::ScanPause => {
                if let Some(Control::Scan(session)) = running {
                    session.pause();
                }
            }
            Call::ScanResume => {
                if let Some(Control::Scan(session)) = running {
                    session.resume();
                }
            }
            // Of a scan or of a copy: only one of them runs, and which is not
            // for the client to keep track of.
            Call::ScanCancel => {
                if let Some(control) = running {
                    control.cancel();
                }
            }
        }
        Ok(Reply::Done(Done::new()))
    }

    /// Agrees on the wire format, or refuses to go on.
    fn handshake(&mut self, schema: u32) -> Result<Reply, Refusal> {
        if schema != SCHEMA_VERSION {
            return Err((
                ErrorCode::SchemaMismatch,
                format!("this engine speaks schema {SCHEMA_VERSION}, the client speaks {schema}"),
            ));
        }
        self.ready = true;
        Ok(Reply::Hello(dto::Hello {
            schema: SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_owned(),
        }))
    }

    /// Starts a scan, and answers once it has its medium.
    fn scan(&mut self, request: &dto::ScanRequest) -> Result<Reply, Refusal> {
        self.refuse_if_reading()?;
        let scan = requested(request).and_then(Scan::open).map_err(refused)?;
        scan.warnings
            .iter()
            .cloned()
            .map(warning)
            .for_each(|told| send(&told));

        let started = dto::ScanStarted {
            source: scan.description.clone(),
            out: request.out.clone(),
        };
        let session = PathBuf::from(&request.out);
        self.begin(Control::Scan(scan.session.clone()), move || {
            // The pictures a graft makes are counted in the sentence that ends
            // it.
            let finished = paced(|progress| scan.run(progress, |_, _| {}))?;
            let mut last: Vec<Notification> = finished.graft.map(warning).into_iter().collect();
            if let Err(error) = finished.outcome {
                last.extend(failure(&error.into()));
            }
            // Read back, so the client is told what any other reader of that
            // directory would find.
            match results::read(&session) {
                Ok(manifest) => {
                    last.push(Notification::Finished(Box::new(summary(
                        &manifest, &session,
                    ))));
                }
                Err(error) => last.extend(failure(&error)),
            }
            Ok(last)
        });
        Ok(Reply::Started(started))
    }

    /// Starts a copy of a medium into a raw image.
    fn copy(&mut self, source: String, to: String) -> Result<Reply, Refusal> {
        self.refuse_if_reading()?;
        let copy = Acquisition::open(Path::new(&source), Path::new(&to)).map_err(refused)?;
        copy.warnings
            .iter()
            .cloned()
            .map(warning)
            .for_each(|told| send(&told));

        let started = dto::AcquireStarted {
            source,
            to: to.clone(),
            sectors: copy.sectors,
        };
        let stop = Arc::new(AtomicBool::new(false));
        self.begin(Control::Copy(Arc::clone(&stop)), move || {
            let report = copy.run(|progress| send(&copied(progress)), &|| {
                stop.load(Ordering::Acquire)
            })?;
            Ok(vec![Notification::Acquired(dto::Acquired {
                image: to,
                sectors: report.sector_count(),
                recovered: report.recovered_sectors(),
                unreadable_regions: report.unreadable().len() as u64,
                not_attempted: report.not_attempted(),
                stopped_early: report.stopped_early(),
                complete: report.is_complete(),
            })])
        });
        Ok(Reply::Acquiring(started))
    }

    /// Refuses a second job while one runs: two readers at once double the wear
    /// on a medium that may be failing.
    fn refuse_if_reading(&self) -> Result<(), Refusal> {
        match &self.job {
            Some(job) if !job.over.load(Ordering::Acquire) => Err((
                ErrorCode::Busy,
                "this engine process is already reading a medium".to_owned(),
            )),
            _ => Ok(()),
        }
    }

    /// Runs `work` in a thread of its own, and sends what it returns as the
    /// last of what the job has to say.
    fn begin(
        &mut self,
        control: Control,
        work: impl FnOnce() -> anyhow::Result<Vec<Notification>> + Send + 'static,
    ) {
        // The last job is over, but may still be saying so.
        if let Some(job) = self.job.take() {
            let _ = job.worker.join();
        }
        let over = Arc::new(AtomicBool::new(false));
        let ending = Arc::clone(&over);
        let worker = thread::spawn(move || {
            let last = work().unwrap_or_else(|error| failure(&error));
            ending.store(true, Ordering::Release);
            last.iter().for_each(send);
        });
        self.job = Some(Job {
            control,
            over,
            worker,
        });
    }
}

/// The refusal of a job that could not begin.
#[expect(
    clippy::needless_pass_by_value,
    reason = "this is what `map_err` hands over"
)]
fn refused(error: anyhow::Error) -> Refusal {
    (ErrorCode::ScanFailed, format!("{error:#}"))
}

fn warning(text: String) -> Notification {
    Notification::Warning(dto::Warning { text })
}

/// Why a job that began could not go on, and that it ended. The reason alone
/// would leave a client waiting for the end.
fn failure(error: &anyhow::Error) -> Vec<Notification> {
    let state = "failed".to_owned();
    vec![
        warning(format!("{error:#}")),
        Notification::State(dto::State { state }),
    ]
}

/// The scan a request asks for.
///
/// Two things a terminal can ask for are not on the wire. A client could take
/// the scan of a range for the scan of the medium, and a new search starts from
/// the path of a session.
fn requested(request: &dto::ScanRequest) -> anyhow::Result<jobs::Request> {
    let mut config = ScanConfig::builder()
        .stages(Stages {
            filesystem: request.filesystem,
            carving: request.carving,
            reassembly: request.reassembly,
        })
        .triage(request.triage)
        .previews(request.previews);
    if let Some(pixels) = request.min_long_side {
        config = config.min_long_side(pixels);
    }
    if let Some(seconds) = request.reassembly_budget_seconds {
        config = config.reassembly_budget(jobs::budget(seconds));
    }
    let workers = request.jobs.and_then(|jobs| usize::try_from(jobs).ok());
    if let Some(workers) = workers.and_then(NonZeroUsize::new) {
        config = config.workers(workers);
    }
    Ok(jobs::Request {
        source: PathBuf::from(&request.source),
        out: PathBuf::from(&request.out),
        config: config.build().context("invalid scan settings")?,
        reference: request.reference.as_deref().map(PathBuf::from),
        resume_from: None,
    })
}

/// Everything this machine exposes.
fn inventory() -> dto::Inventory {
    dto::Inventory {
        devices: disks::list()
            .iter()
            .map(|device| dto::Device {
                path: device.path.display().to_string(),
                kind: match device.kind {
                    NodeKind::WholeDisk => "disk".to_owned(),
                    NodeKind::Partition => "partition".to_owned(),
                },
                capacity_bytes: device.capacity_bytes,
                class: device.class.to_string(),
                trim: device.trim.to_string(),
                model: device.model.clone(),
                mounts: device.mounts.iter().map(ToString::to_string).collect(),
                writable_mount: device.has_writable_mount(),
            })
            .collect(),
        shadow_copies: disks::shadow_copies()
            .iter()
            .map(|shadow| dto::ShadowCopy {
                path: shadow.path.display().to_string(),
                index: shadow.index,
            })
            .collect(),
    }
}

/// The figures of a finished run, counted here because the records behind them
/// are megabytes and a client shows three numbers.
///
/// What was recorded and not written is counted apart: no figure may call
/// recovered a file that is not on disk (`A-CONFIDENCE-HONEST`).
fn summary(manifest: &Manifest, session: &Path) -> dto::Summary {
    let (mut artifacts, mut bytes) = (0, 0_u64);
    for record in manifest.artifacts.iter().filter(|record| record.written) {
        artifacts += 1;
        bytes = bytes.saturating_add(record.length);
    }
    dto::Summary {
        state: manifest.scan_state.clone(),
        source: manifest.source.clone(),
        artifacts,
        bytes,
        omitted: manifest.artifacts.len() as u64 - artifacts,
        rejected_candidates: manifest.rejected_candidates,
        unreadable_regions: manifest.unreadable.len() as u64,
        unreadable_bytes: manifest
            .unreadable
            .iter()
            .fold(0_u64, |sum, range| sum.saturating_add(range.len)),
        session: session.display().to_string(),
        triage: manifest.triage.as_ref().map(|run| dto::Triage {
            status: run.status.to_string(),
            disabled_reason: run.disabled_reason.clone(),
            model_version: run.model_version.clone(),
            scored: run.scored,
            unscored: run.unscored,
            degraded: run.degraded,
        }),
    }
}

/// How far a copy is, as a client is told.
fn copied(progress: Progress) -> Notification {
    let (pass, done, total) = match progress {
        Progress::Swept { done, total } => ("sweep", done, total),
        Progress::Refined { done, total } => ("refine", done, total),
    };
    Notification::AcquireProgress(dto::AcquireProgress {
        pass: pass.to_owned(),
        done,
        total,
    })
}

/// An event of a scan, as a client is told. `None` for the regions that could
/// not be read, which reach it as a running total.
fn told(event: ScanEvent) -> Option<Notification> {
    Some(match event {
        ScanEvent::StageStarted { stage, unit, total } => {
            Notification::StageBegan(dto::StageBegan {
                stage: stage.to_string(),
                unit: unit.to_string(),
                total,
            })
        }
        ScanEvent::StageProgress {
            stage,
            unit,
            done,
            total,
        } => Notification::Progress(dto::Progress {
            stage: stage.to_string(),
            unit: unit.to_string(),
            done,
            total,
        }),
        ScanEvent::StageFinished { stage, findings } => Notification::StageDone(dto::StageDone {
            stage: stage.to_string(),
            findings,
        }),
        ScanEvent::ArtifactStored { artifacts, bytes } => {
            Notification::Stored(dto::Stored { artifacts, bytes })
        }
        ScanEvent::StateChanged { state } => Notification::State(dto::State {
            state: state.to_string(),
        }),
        ScanEvent::RegionUnreadable { .. } => return None,
    })
}

/// Shortest time between two cumulative messages: often enough to read as
/// live, seldom enough that no client falls behind.
const TICK: Duration = Duration::from_millis(100);

/// Longest a run goes without saying anything. A stage with nothing to report
/// must still be told from an engine that stopped.
const HEARTBEAT: Duration = Duration::from_secs(1);

/// Runs `job`, sending its events at a rate a client can keep up with.
fn paced<T>(job: impl FnOnce(&dyn ProgressSink) -> T) -> T {
    let pacer = &Pacer {
        waiting: Mutex::default(),
        last_sent: Mutex::new(Instant::now()),
    };
    let outcome = thread::scope(|scope| {
        let (running, over) = mpsc::channel::<()>();
        scope.spawn(move || {
            // Until the job ends and drops the other half.
            while over.recv_timeout(TICK) == Err(RecvTimeoutError::Timeout) {
                pacer.send(|waiting, silence| waiting.take(silence >= HEARTBEAT));
            }
        });
        let outcome = job(pacer);
        drop(running);
        outcome
    });
    pacer.send(|waiting, _| waiting.take(false));
    outcome
}

/// Sends the events of a run, holding back the ones a newer one replaces.
///
/// Storing small pictures makes two events each, more than ten thousand a
/// second, and every message costs a client a parse and a redraw: a window that
/// has to keep up with that stops drawing. Nothing is lost by sending fewer.
/// Progress and counts are cumulative, so the newest says all that the ones
/// before it did. The rest, such as the end of a stage, goes out at once and
/// after whatever was waiting.
struct Pacer {
    waiting: Mutex<Waiting>,
    /// When something was last sent. Held while sending, so that what one
    /// thread took first also goes out first.
    last_sent: Mutex<Instant>,
}

impl Pacer {
    /// Sends what `take` takes, given how long the client has heard nothing.
    fn send(&self, take: impl FnOnce(&mut Waiting, Duration) -> Vec<Notification>) {
        let mut last_sent = lock(&self.last_sent);
        let messages = take(&mut lock(&self.waiting), last_sent.elapsed());
        if !messages.is_empty() {
            messages.iter().for_each(send);
            *last_sent = Instant::now();
        }
    }
}

impl ProgressSink for Pacer {
    fn emit(&self, event: ScanEvent) {
        if !lock(&self.waiting).keep(event) {
            self.send(|waiting, _| {
                let mut messages = waiting.take(false);
                messages.extend(told(event));
                messages
            });
        }
    }
}

/// What happened since the client was last told.
#[derive(Debug, Default)]
struct Waiting {
    /// The newest of each, until it is sent.
    progress: Option<ScanEvent>,
    stored: Option<ScanEvent>,
    /// Regions the medium refused and their bytes: so far, and as last sent.
    unreadable: (u64, u64),
    unreadable_sent: (u64, u64),
    /// How far the stage running is, as last sent.
    repeat: Option<ScanEvent>,
}

impl Waiting {
    /// Keeps `event` in the place of the one it replaces. `false` when it
    /// replaces none and has to be sent.
    fn keep(&mut self, event: ScanEvent) -> bool {
        match event {
            ScanEvent::StageProgress { .. } => self.progress = Some(event),
            ScanEvent::ArtifactStored { .. } => self.stored = Some(event),
            ScanEvent::RegionUnreadable { range } => {
                let (regions, bytes) = self.unreadable;
                self.unreadable = (regions.saturating_add(1), bytes.saturating_add(range.len));
            }
            ScanEvent::StageStarted { stage, unit, total } => {
                self.repeat = Some(ScanEvent::StageProgress {
                    stage,
                    unit,
                    done: 0,
                    total,
                });
                return false;
            }
            ScanEvent::StageFinished { .. } | ScanEvent::StateChanged { .. } => return false,
        }
        true
    }

    /// Takes what is waiting, in the order a client should see it. When nothing
    /// is and the client has heard nothing for long, says again how far the
    /// stage is.
    fn take(&mut self, is_quiet: bool) -> Vec<Notification> {
        self.repeat = self.progress.or(self.repeat);
        let mut messages: Vec<Notification> = [self.progress.take(), self.stored.take()]
            .into_iter()
            .flatten()
            .filter_map(told)
            .collect();
        if self.unreadable != self.unreadable_sent {
            self.unreadable_sent = self.unreadable;
            let (regions, bytes) = self.unreadable;
            messages.push(Notification::Unreadable(dto::Unreadable { regions, bytes }));
        }
        if messages.is_empty() && is_quiet {
            messages.extend(self.repeat.and_then(told));
        }
        messages
    }
}

#[cfg(test)]
mod tests {
    use argos_engine::finding::{ByteOffset, ByteRange, Stage};
    use argos_engine::{ScanEvent, Unit};
    use argos_ipc::{Notification, dto};

    use super::{Waiting, told};

    fn progress(done: u64) -> ScanEvent {
        ScanEvent::StageProgress {
            stage: Stage::Report,
            unit: Unit::Bytes,
            done,
            total: 100,
        }
    }

    fn stored(artifacts: u64) -> ScanEvent {
        ScanEvent::ArtifactStored {
            artifacts,
            bytes: artifacts * 10,
        }
    }

    /// What a client is sent for `events`.
    fn messages(events: &[ScanEvent]) -> Vec<Notification> {
        events.iter().copied().filter_map(told).collect()
    }

    #[test]
    fn only_the_newest_of_a_cumulative_run_is_sent() {
        // Ten thousand progress events between two ticks must cost one
        // message, and it must be the last one: the figures are cumulative, so
        // the newest says everything the ones before it said.
        let mut waiting = Waiting::default();
        for done in 1..=10_000 {
            assert!(waiting.keep(progress(done)));
            assert!(waiting.keep(stored(done)));
        }

        assert_eq!(
            waiting.take(false),
            messages(&[progress(10_000), stored(10_000)])
        );
        assert!(
            waiting.take(false).is_empty(),
            "nothing may be sent twice, or a client would count an artifact twice"
        );
    }

    #[test]
    fn unreadable_regions_arrive_as_a_running_total() {
        // A failing medium produces these faster than any client can draw
        // them, and what a client needs is how much was lost. The extents
        // themselves are in the manifest.
        let mut waiting = Waiting::default();
        let total = |regions, bytes| Notification::Unreadable(dto::Unreadable { regions, bytes });
        for start in 0..500_u64 {
            let range = ByteRange::new(ByteOffset::new(start * 512), 512);
            assert!(waiting.keep(ScanEvent::RegionUnreadable { range }));
        }
        assert_eq!(waiting.take(false), [total(500, 256_000)]);
        assert!(waiting.take(false).is_empty(), "nothing new was lost");

        let range = ByteRange::new(ByteOffset::new(0), 512);
        assert!(waiting.keep(ScanEvent::RegionUnreadable { range }));
        assert_eq!(waiting.take(false), [total(501, 256_512)]);
    }

    #[test]
    fn a_quiet_wire_repeats_the_last_progress_and_a_busy_one_does_not() {
        // This is what makes a silent stage impossible. A stage that cannot
        // say how far along it is still has to prove it is running, or a
        // person watching cannot tell it from a stopped engine.
        let mut waiting = Waiting::default();
        assert!(waiting.keep(progress(42)));
        assert_eq!(waiting.take(false), messages(&[progress(42)]));

        // Nothing new, and the wire has gone quiet: say it again.
        assert_eq!(waiting.take(true), messages(&[progress(42)]));
        // Nothing new, but something was sent recently: stay silent.
        assert!(waiting.take(false).is_empty());
    }

    #[test]
    fn a_heartbeat_before_any_progress_says_nothing() {
        // Repeating a figure that was never reported would invent one.
        assert!(Waiting::default().take(true).is_empty());
    }

    #[test]
    fn a_stage_that_has_reported_nothing_is_repeated_as_itself() {
        // One volume can take minutes, and the stage reports after each. What
        // is repeated meanwhile must not be the stage before it.
        let mut waiting = Waiting::default();
        assert!(waiting.keep(progress(100)));
        let _ = waiting.take(false);

        let (stage, unit, total) = (Stage::Manifest, Unit::Steps, 1);
        assert!(!waiting.keep(ScanEvent::StageStarted { stage, unit, total }));
        let begun = ScanEvent::StageProgress {
            stage,
            unit,
            done: 0,
            total,
        };
        assert_eq!(waiting.take(true), messages(&[begun]));
    }
}
