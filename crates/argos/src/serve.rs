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
use argos_device::disks;
use argos_engine::store::Manifest;
use argos_engine::{ProgressSink, ScanConfig, ScanEvent, ScanSession, Stages};
use argos_ipc::{
    AcquireProgress, AcquireStarted, Acquired, Call, Device, Done, ErrorCode, Hello, Inventory,
    Notification, Progress, Reply, Request, Response, SCHEMA_VERSION, ScanRequest, ScanStarted,
    ShadowCopy, StageBegan, StageDone, State, Stored, Summary, Unreadable, Warning,
};
use serde::{Deserialize, Serialize};

use crate::jobs::{self, Acquisition, AcquisitionProgress, DEFAULT_RETRIES, Scan};
use crate::lock_ignoring_poison;

const MIN_NOTIFICATION_INTERVAL: Duration = Duration::from_millis(100);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

pub fn run() {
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
    if let Some(job) = engine.job {
        job.control.cancel();
        let _ = job.worker.join();
    }
}

#[derive(Default)]
struct Engine {
    is_ready: bool,
    job: Option<Job>,
}

struct Job {
    control: Control,
    has_ended: Arc<AtomicBool>,
    worker: JoinHandle<()>,
}

enum Control {
    Scan(ScanSession),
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

type Refusal = (ErrorCode, String);

#[derive(Deserialize)]
struct Envelope {
    id: Option<u64>,
}

impl Engine {
    fn answer(&mut self, line: &str) {
        let id = serde_json::from_str::<Envelope>(line)
            .ok()
            .and_then(|envelope| envelope.id);
        let outcome = match serde_json::from_str::<Request>(line) {
            Ok(request) => self.dispatch(request.call),
            Err(error) if id.is_some() => Err((ErrorCode::InvalidRequest, error.to_string())),
            Err(error) => Err((ErrorCode::Parse, error.to_string())),
        };
        send(&match outcome {
            Ok(reply) => Response::ok(id, reply),
            Err((code, message)) => Response::failed(id, code, message),
        });
    }

    fn dispatch(&mut self, call: Call) -> Result<Reply, Refusal> {
        if !self.is_ready && !matches!(call, Call::Handshake { .. }) {
            return Err((
                ErrorCode::NotReady,
                "handshake first: the wire format has to be agreed before anything reads a medium"
                    .to_owned(),
            ));
        }
        let running = self.job.as_ref().map(|job| &job.control);
        match call {
            Call::Handshake { schema } => return self.handshake(schema),
            Call::DevicesList => return Ok(Reply::Inventory(Box::new(list_devices()))),
            Call::ScanStart(request) => return self.start_scan(&request),
            Call::AcquireStart { source, to } => return self.start_copy(source, to),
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
            Call::ScanCancel => {
                if let Some(control) = running {
                    control.cancel();
                }
            }
        }
        Ok(Reply::Done(Done { done: true }))
    }

    fn handshake(&mut self, schema: u32) -> Result<Reply, Refusal> {
        if schema != SCHEMA_VERSION {
            return Err((
                ErrorCode::SchemaMismatch,
                format!("this engine speaks schema {SCHEMA_VERSION}, the client speaks {schema}"),
            ));
        }
        self.is_ready = true;
        Ok(Reply::Hello(Hello {
            schema: SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_owned(),
        }))
    }

    fn start_scan(&mut self, request: &ScanRequest) -> Result<Reply, Refusal> {
        self.refuse_if_busy()?;
        let scan = to_job_request(request)
            .and_then(Scan::open)
            .map_err(|error| to_refusal(&error))?;
        send_warnings(&scan.warnings);

        let started = ScanStarted {
            source: scan.description.clone(),
            out: request.out.clone(),
        };
        let session = PathBuf::from(&request.out);
        self.start_job(Control::Scan(scan.session.clone()), move || {
            let finished = run_throttled(|progress| scan.run(progress))?;
            let mut last = match finished.outcome {
                Ok(_) => Vec::new(),
                Err(error) => failure_notifications(&error.into()),
            };
            match jobs::read_manifest(&session) {
                Ok(manifest) => {
                    let summary = summarize(&manifest, &session);
                    last.push(Notification::Finished(Box::new(summary)));
                }
                Err(error) => last.extend(failure_notifications(&error)),
            }
            Ok(last)
        });
        Ok(Reply::Started(started))
    }

    fn start_copy(&mut self, source: String, to: String) -> Result<Reply, Refusal> {
        self.refuse_if_busy()?;
        let copy = Acquisition::open(Path::new(&source), Path::new(&to), DEFAULT_RETRIES)
            .map_err(|error| to_refusal(&error))?;
        send_warnings(&copy.warnings);

        let started = AcquireStarted {
            source,
            to: to.clone(),
            sectors: copy.sectors,
        };
        let stop = Arc::new(AtomicBool::new(false));
        self.start_job(Control::Copy(Arc::clone(&stop)), move || {
            let copied = copy.run(|progress| send(&to_copy_notification(progress)), &|| {
                stop.load(Ordering::Acquire)
            })?;
            Ok(vec![Notification::Acquired(Acquired {
                image: to,
                sectors: copied.sectors(),
                recovered: copied.recovered(),
                unreadable_regions: copied.unreadable().count() as u64,
                not_attempted: copied.not_attempted(),
                stopped_early: copied.not_attempted() > 0,
                complete: copied.recovered() == copied.sectors(),
            })])
        });
        Ok(Reply::Acquiring(started))
    }

    fn refuse_if_busy(&self) -> Result<(), Refusal> {
        match &self.job {
            Some(job) if !job.has_ended.load(Ordering::Acquire) => Err((
                ErrorCode::Busy,
                "this engine process is already reading a medium".to_owned(),
            )),
            _ => Ok(()),
        }
    }

    fn start_job(
        &mut self,
        control: Control,
        work: impl FnOnce() -> anyhow::Result<Vec<Notification>> + Send + 'static,
    ) {
        if let Some(job) = self.job.take() {
            let _ = job.worker.join();
        }
        let has_ended = Arc::new(AtomicBool::new(false));
        let ended = Arc::clone(&has_ended);
        let worker = thread::spawn(move || {
            let last = work().unwrap_or_else(|error| failure_notifications(&error));
            ended.store(true, Ordering::Release);
            last.iter().for_each(send);
        });
        self.job = Some(Job {
            control,
            has_ended,
            worker,
        });
    }
}

fn to_refusal(error: &anyhow::Error) -> Refusal {
    (ErrorCode::ScanFailed, format!("{error:#}"))
}

fn to_job_request(request: &ScanRequest) -> anyhow::Result<jobs::ScanRequest> {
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
        config = config.reassembly_budget(jobs::reassembly_budget(seconds));
    }
    if let Some(reference) = &request.reference {
        config = config.reference(jobs::read_reference(Path::new(reference))?);
    }
    let workers = request.jobs.and_then(|jobs| usize::try_from(jobs).ok());
    if let Some(workers) = workers.and_then(NonZeroUsize::new) {
        config = config.workers(workers);
    }
    Ok(jobs::ScanRequest {
        source: PathBuf::from(&request.source),
        map: None,
        out: PathBuf::from(&request.out),
        config: config.build().context("invalid scan settings")?,
        resume_from: None,
    })
}

fn list_devices() -> Inventory {
    Inventory {
        devices: disks::list()
            .iter()
            .map(|device| Device {
                path: device.path.display().to_string(),
                kind: device.kind.to_string(),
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
            .map(|shadow| ShadowCopy {
                path: shadow.path.display().to_string(),
                index: shadow.index,
            })
            .collect(),
    }
}

fn summarize(manifest: &Manifest, session: &Path) -> Summary {
    let written_lengths: Vec<u64> = manifest
        .artifacts
        .iter()
        .filter(|record| record.written)
        .map(|record| record.length)
        .collect();
    Summary {
        state: manifest.scan_state.clone(),
        source: manifest.source.clone(),
        artifacts: written_lengths.len() as u64,
        bytes: written_lengths.iter().copied().fold(0, u64::saturating_add),
        omitted: (manifest.artifacts.len() - written_lengths.len()) as u64,
        rejected_candidates: manifest.rejected_candidates,
        unreadable_regions: manifest.unreadable.len() as u64,
        unreadable_bytes: manifest
            .unreadable
            .iter()
            .map(|range| range.len)
            .fold(0, u64::saturating_add),
        session: session.display().to_string(),
    }
}

fn warning(text: String) -> Notification {
    Notification::Warning(Warning { text })
}

fn failure_notifications(error: &anyhow::Error) -> Vec<Notification> {
    let state = "failed".to_owned();
    vec![
        warning(format!("{error:#}")),
        Notification::State(State { state }),
    ]
}

fn to_copy_notification(progress: AcquisitionProgress) -> Notification {
    Notification::AcquireProgress(AcquireProgress {
        pass: progress.phase.to_owned(),
        done: progress.done,
        total: progress.total,
    })
}

fn to_notification(event: ScanEvent) -> Option<Notification> {
    Some(match event {
        ScanEvent::StageStarted { stage, unit, total } => Notification::StageBegan(StageBegan {
            stage: stage.to_string(),
            unit: unit.to_string(),
            total,
        }),
        ScanEvent::StageProgress {
            stage,
            unit,
            done,
            total,
        } => Notification::Progress(Progress {
            stage: stage.to_string(),
            unit: unit.to_string(),
            done,
            total,
        }),
        ScanEvent::StageFinished { stage, findings } => Notification::StageDone(StageDone {
            stage: stage.to_string(),
            findings,
        }),
        ScanEvent::ArtifactStored { artifacts, bytes } => {
            Notification::Stored(Stored { artifacts, bytes })
        }
        ScanEvent::StateChanged { state } => Notification::State(State {
            state: state.to_string(),
        }),
        ScanEvent::RegionUnreadable { .. } => return None,
    })
}

fn run_throttled<T>(job: impl FnOnce(&dyn ProgressSink) -> T) -> T {
    let throttle = &ProgressThrottle {
        pending: Mutex::default(),
        last_sent: Mutex::new(Instant::now()),
    };
    let outcome = thread::scope(|scope| {
        let (running, over) = mpsc::channel::<()>();
        scope.spawn(move || {
            while over.recv_timeout(MIN_NOTIFICATION_INTERVAL) == Err(RecvTimeoutError::Timeout) {
                throttle
                    .send_pending(|pending, silence| pending.drain(silence >= HEARTBEAT_INTERVAL));
            }
        });
        let outcome = job(throttle);
        drop(running);
        outcome
    });
    throttle.send_pending(|pending, _| pending.drain(false));
    outcome
}

struct ProgressThrottle {
    pending: Mutex<PendingEvents>,
    last_sent: Mutex<Instant>,
}

impl ProgressThrottle {
    fn send_pending(&self, take: impl FnOnce(&mut PendingEvents, Duration) -> Vec<Notification>) {
        let mut last_sent = lock_ignoring_poison(&self.last_sent);
        let messages = take(
            &mut lock_ignoring_poison(&self.pending),
            last_sent.elapsed(),
        );
        if !messages.is_empty() {
            messages.iter().for_each(send);
            *last_sent = Instant::now();
        }
    }
}

impl ProgressSink for ProgressThrottle {
    fn emit(&self, event: ScanEvent) {
        if !lock_ignoring_poison(&self.pending).try_hold(event) {
            self.send_pending(|pending, _| {
                let mut messages = pending.drain(false);
                messages.extend(to_notification(event));
                messages
            });
        }
    }
}

#[derive(Debug, Default)]
struct PendingEvents {
    progress: Option<ScanEvent>,
    stored: Option<ScanEvent>,
    unreadable: (u64, u64),
    unreadable_sent: (u64, u64),
    last_progress: Option<ScanEvent>,
}

impl PendingEvents {
    fn try_hold(&mut self, event: ScanEvent) -> bool {
        match event {
            ScanEvent::StageProgress { .. } => self.progress = Some(event),
            ScanEvent::ArtifactStored { .. } => self.stored = Some(event),
            ScanEvent::RegionUnreadable { range } => {
                let (regions, bytes) = self.unreadable;
                self.unreadable = (regions.saturating_add(1), bytes.saturating_add(range.len));
            }
            ScanEvent::StageStarted { stage, unit, total } => {
                self.last_progress = Some(ScanEvent::StageProgress {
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

    fn drain(&mut self, is_quiet: bool) -> Vec<Notification> {
        self.last_progress = self.progress.or(self.last_progress);
        let mut messages: Vec<Notification> = [self.progress.take(), self.stored.take()]
            .into_iter()
            .flatten()
            .filter_map(to_notification)
            .collect();
        if self.unreadable != self.unreadable_sent {
            self.unreadable_sent = self.unreadable;
            let (regions, bytes) = self.unreadable;
            messages.push(Notification::Unreadable(Unreadable { regions, bytes }));
        }
        if messages.is_empty() && is_quiet {
            messages.extend(self.last_progress.and_then(to_notification));
        }
        messages
    }
}

fn send_warnings(warnings: &[String]) {
    for text in warnings {
        send(&warning(text.clone()));
    }
}

fn send(message: &impl Serialize) {
    if let Ok(line) = argos_ipc::to_line(message) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
    }
}

#[cfg(test)]
mod tests {
    use argos_engine::finding::{ByteOffset, ByteRange, Stage};
    use argos_engine::{ScanEvent, Unit};
    use argos_ipc::{Notification, Unreadable};

    use super::{PendingEvents, to_notification};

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

    fn messages(events: &[ScanEvent]) -> Vec<Notification> {
        events.iter().copied().filter_map(to_notification).collect()
    }

    #[test]
    fn only_the_newest_of_a_cumulative_run_is_sent() {
        let mut pending = PendingEvents::default();
        for done in 1..=10_000 {
            assert!(pending.try_hold(progress(done)));
            assert!(pending.try_hold(stored(done)));
        }

        assert_eq!(
            pending.drain(false),
            messages(&[progress(10_000), stored(10_000)])
        );
        assert!(
            pending.drain(false).is_empty(),
            "nothing may be sent twice, or a client would count an artifact twice"
        );
    }

    #[test]
    fn unreadable_regions_arrive_as_a_running_total() {
        let mut pending = PendingEvents::default();
        let total = |regions, bytes| Notification::Unreadable(Unreadable { regions, bytes });
        for start in 0..500_u64 {
            let range = ByteRange::new(ByteOffset::new(start * 512), 512);
            assert!(pending.try_hold(ScanEvent::RegionUnreadable { range }));
        }
        assert_eq!(pending.drain(false), [total(500, 256_000)]);
        assert!(pending.drain(false).is_empty(), "nothing new was lost");

        let range = ByteRange::new(ByteOffset::new(0), 512);
        assert!(pending.try_hold(ScanEvent::RegionUnreadable { range }));
        assert_eq!(pending.drain(false), [total(501, 256_512)]);
    }

    #[test]
    fn a_quiet_wire_repeats_the_last_progress_and_a_busy_one_does_not() {
        let mut pending = PendingEvents::default();
        assert!(pending.try_hold(progress(42)));
        assert_eq!(pending.drain(false), messages(&[progress(42)]));

        assert_eq!(pending.drain(true), messages(&[progress(42)]));
        assert_eq!(pending.drain(false), []);
    }

    #[test]
    fn a_heartbeat_before_any_progress_says_nothing() {
        assert_eq!(PendingEvents::default().drain(true), []);
    }

    #[test]
    fn a_stage_that_has_reported_nothing_is_repeated_as_itself() {
        let mut pending = PendingEvents::default();
        assert!(pending.try_hold(progress(100)));
        let _ = pending.drain(false);

        let (stage, unit, total) = (Stage::Manifest, Unit::Steps, 1);
        assert!(!pending.try_hold(ScanEvent::StageStarted { stage, unit, total }));
        let begun = ScanEvent::StageProgress {
            stage,
            unit,
            done: 0,
            total,
        };
        assert_eq!(pending.drain(true), messages(&[begun]));
    }
}
