//! What this program does to a medium: scan it, copy it, graft it.
//!
//! The terminal and `argos serve` run these same jobs, so a window cannot
//! recover anything the command line does not (`A-CLI-FIRST`). Nothing here
//! prints: under `serve` stdout is the protocol, and one stray byte on it ends
//! the conversation.
//!
//! A job has two steps. *Opening* it refuses all that can be refused before
//! the medium is read, above all an output that would land on the disk being
//! read: `argos scan /dev/sda --out /mnt/sda2` would destroy the deleted data
//! still to be found (`A-READ-ONLY`). *Running* it takes hours, and whoever
//! runs it can stop it.
//!
//! Reading a raw device takes administrator rights, so whatever a job creates
//! is the administrator's. It is given to the account that asked, and a
//! destination that does not allow that is said out loud.

use std::cell::OnceCell;
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use argos_device::acquire::{self, Progress, Report};
use argos_device::disks::{self, MountPoint, NodeKind, Overlap};
use argos_device::{DeviceClass, Source};
use argos_engine::carve::graft::{self, Grafted, Reference};
use argos_engine::carve::reassemble::Broken;
use argos_engine::finding::{ByteRange, LostFile, Stage};
use argos_engine::fs::Origin;
use argos_engine::store::{self, Folder, Owner, ReportError, Store};
use argos_engine::{
    Medium, ProgressSink, RunState, ScanConfig, ScanError, ScanEvent, ScanReport, ScanSession, Unit,
};

use crate::lock;

/// A scan, or one more search of what an earlier scan left in pieces.
#[derive(Debug)]
pub struct Request {
    /// Disk or image file to read.
    pub source: PathBuf,
    /// Directory receiving the recovered files, the manifest and `scan.log`.
    pub out: PathBuf,
    /// What the scan covers and how hard it looks.
    pub config: ScanConfig,
    /// A photograph from the same batch as what is missing, whose header is
    /// lent to fragments that have none once the scan is done.
    pub reference: Option<PathBuf>,
    /// What an earlier scan recorded, to search again without sweeping the
    /// medium: finding that is what a scan spends its hours on.
    pub resume_from: Option<Earlier>,
}

/// What a scan leaves for a later search to go on from.
#[derive(Debug)]
pub struct Earlier {
    /// Where images break off.
    pub broken: Vec<Broken>,
    /// The files that did not come back, which an image that is put together
    /// later can be.
    pub lost_files: Vec<LostFile>,
}

/// How long reassembly may search, from the seconds a person chose. Zero is no
/// limit: the search ends when it runs out of candidates.
pub fn budget(seconds: u64) -> Option<Duration> {
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

/// A scan with everything it needs in hand.
pub struct Scan {
    /// What pauses and stops the scan from another thread while it runs.
    pub session: ScanSession,
    /// One line naming the medium, as the manifest records it.
    pub description: String,
    /// Threads the scan will use.
    pub workers: NonZeroUsize,
    /// What to know about the medium before trusting the result.
    pub warnings: Vec<String>,
    medium: Medium<Source>,
    store: Store,
    log: ScanLog,
    graft: Option<Graft>,
    resume_from: Option<Earlier>,
}

/// What became of a scan.
#[derive(Debug)]
pub struct Finished {
    /// What it found, or what ended it.
    pub outcome: Result<ScanReport, ScanError>,
    /// The manifest, which describes what reached the output directory either
    /// way.
    pub manifest: PathBuf,
    /// What became of the sweep for headerless fragments, when one ran.
    pub graft: Option<String>,
}

impl Scan {
    /// Opens the medium and prepares the output directory.
    ///
    /// # Errors
    ///
    /// Fails when the output could land on the medium or on the results of an
    /// earlier run, when the medium or the reference cannot be used, or when
    /// the output directory cannot be written.
    pub fn open(request: Request) -> anyhow::Result<Self> {
        let Request {
            source,
            out,
            config,
            reference,
            resume_from,
        } = request;
        refuse_writing_onto_source(&source, &out)?;
        refuse_writing_onto_results(&out)?;
        let workers = config.workers();
        let first = Source::open(&source)?;
        let description = describe(&source, &first);
        let mut warnings = warnings(&source, &first);
        let len = first.geometry().capacity_bytes();
        let mut views = vec![first];
        while views.len() < workers.get() {
            views.push(Source::open(&source)?);
        }
        let medium = Medium::new(views, len).context("cannot read the source")?;
        // Now, so that a photograph that cannot lend its header is refused
        // before the scan and not after it.
        let graft = reference
            .map(|reference| Graft::open(&source, &out.join("grafted"), &reference, &config))
            .transpose()?;

        let mut folder = Folder::create(&out, owner())?;
        // The first file in it, which shows whether the person can have them.
        let log = ScanLog::create(&mut folder)?;
        if let Some(refusal) = folder.refusal() {
            warnings.insert(0, stays_with_the_administrator(&out, refusal));
        }
        log.line(format_args!(
            "source         {description}, {workers} workers"
        ));
        Ok(Self {
            session: ScanSession::new(config),
            description,
            workers,
            warnings,
            medium,
            store: Store::new(folder),
            log,
            graft,
            resume_from,
        })
    }

    /// Runs the scan and writes its manifest, whatever became of it: files
    /// nothing describes are bytes nobody can attribute to a sector
    /// (`A-PROVENANCE`).
    ///
    /// `on_graft` hears of each picture made from a fragment with no header,
    /// when the scan was asked for them.
    ///
    /// # Errors
    ///
    /// Fails when the manifest cannot be written. What ended a scan that
    /// failed on the way is in [`Finished`], beside the manifest it left.
    pub fn run(
        self,
        progress: &dyn ProgressSink,
        on_graft: impl FnMut(&str, &Grafted),
    ) -> anyhow::Result<Finished> {
        let Self {
            session,
            description,
            medium,
            mut store,
            log,
            graft,
            resume_from,
            ..
        } = self;
        let progress = &Tee {
            inner: progress,
            log: &log,
        };
        let outcome = match &resume_from {
            Some(Earlier { broken, lost_files }) => {
                session.reassemble(medium, broken, lost_files, &mut store, progress)
            }
            None => session.start(medium, &mut store, progress),
        };
        let manifest = write_manifest(store, outcome.as_ref().ok(), &description, progress)?;
        match &outcome {
            Ok(report) => log.summary(report),
            Err(error) => log.line(format_args!("scan failed: {error}")),
        }

        // A person who stopped the scan asked for the end of the run, not for
        // another read of the whole medium.
        let whole = matches!(&outcome, Ok(report) if report.state == RunState::Finished);
        let graft = graft.filter(|_| whole).map(|graft| {
            let stopped = || session.state() == RunState::Cancelled;
            // The scan's own results are written by now, and a fault in this
            // extra pass does not cost them.
            match graft.run(on_graft, &stopped) {
                Ok(Grafts {
                    entered,
                    written,
                    stopped,
                }) => format!(
                    "grafted {written} of {entered} headerless fragments into grafted/{}: pixels \
                     in a header this tool supplied, not files the medium held",
                    if stopped {
                        " before the sweep was stopped"
                    } else {
                        ""
                    }
                ),
                Err(error) => format!("the graft sweep failed: {error:#}"),
            }
        });
        Ok(Finished {
            outcome,
            manifest,
            graft,
        })
    }
}

/// Writes the manifest, as a stage of its own.
///
/// On a whole disk this takes the last minute of a run that has already said
/// it stored everything, and one that goes quiet there looks like one that has
/// stopped. It is a single step because nothing inside it can be counted.
fn write_manifest(
    store: Store,
    report: Option<&ScanReport>,
    description: &str,
    progress: &dyn ProgressSink,
) -> anyhow::Result<PathBuf> {
    let (stage, unit, total) = (Stage::Manifest, Unit::Steps, 1);
    let findings = store.records().len() as u64;
    progress.emit(ScanEvent::StageStarted { stage, unit, total });
    let written = store
        .finish(env!("CARGO_PKG_VERSION"), description, report)
        .context("cannot write manifest")?;
    progress.emit(ScanEvent::StageProgress {
        stage,
        unit,
        done: total,
        total,
    });
    progress.emit(ScanEvent::StageFinished { stage, findings });
    Ok(written)
}

/// A sweep for fragments no header reaches.
///
/// What it writes is pixels in a header this tool supplied, not files the
/// medium held. They go to a directory of their own and into no manifest,
/// because a listing where the two look alike leads to a wrong conclusion
/// (`A-CONFIDENCE-HONEST`).
pub struct Graft {
    /// The header every picture is drawn with.
    pub reference: Reference,
    /// What to know about the medium before trusting the result.
    pub warnings: Vec<String>,
    view: Source,
    range: ByteRange,
    out: Folder,
}

/// What a graft sweep came to.
#[derive(Clone, Copy, Debug)]
pub struct Grafts {
    /// Fragments a restart marker let it enter.
    pub entered: usize,
    /// The ones that decoded to a picture.
    pub written: usize,
    /// Whether it was stopped before the end of its range.
    pub stopped: bool,
}

impl Graft {
    /// Opens `source` to lend the header of the photograph at `reference` to
    /// the fragments in the range `config` covers, and creates `out`.
    ///
    /// # Errors
    ///
    /// Fails when the photograph has no header to lend, when the output could
    /// land on the medium, or when either cannot be opened.
    pub fn open(
        source: &Path,
        out: &Path,
        reference: &Path,
        config: &ScanConfig,
    ) -> anyhow::Result<Self> {
        let photograph = fs::read(reference)
            .with_context(|| format!("cannot read the reference {}", reference.display()))?;
        let reference = Reference::read(&photograph).with_context(|| {
            format!(
                "{} cannot lend its header: a reference must be a whole baseline or extended \
                 sequential JPEG, one of the photographs this medium already gave back, from the \
                 same camera as what is missing",
                reference.display()
            )
        })?;
        refuse_writing_onto_source(source, out)?;
        let view = Source::open(source)?;
        let mut warnings = warnings(source, &view);
        let out = Folder::create(out, owner())?;
        if let Some(refusal) = out.refusal() {
            warnings.push(stays_with_the_administrator(out.path(), refusal));
        }
        Ok(Self {
            reference,
            warnings,
            range: config.range_within(view.geometry().capacity_bytes()),
            view,
            out,
        })
    }

    /// Runs the sweep. `on_graft` hears of each picture and the name of its
    /// file; `cancelled` is asked before every read.
    ///
    /// # Errors
    ///
    /// Fails when a picture cannot be written.
    pub fn run(
        mut self,
        mut on_graft: impl FnMut(&str, &Grafted),
        cancelled: &dyn Fn() -> bool,
    ) -> anyhow::Result<Grafts> {
        let mut written = 0;
        // Set by the first picture that cannot be written, which ends the
        // sweep: the ones after it would go to the same place.
        let failure = OnceCell::new();
        let entered = graft::sweep(
            &mut self.view,
            self.range,
            &self.reference,
            |grafted| {
                if failure.get().is_some() {
                    return;
                }
                let name = format!("grafted-{:016x}.jpg", grafted.at.get());
                let picture = self.out.write(&name, |file| file.write_all(&grafted.bytes));
                if let Err(error) = picture {
                    let _ = failure.set(error);
                    return;
                }
                written += 1;
                on_graft(&name, &grafted);
            },
            &|| failure.get().is_some() || cancelled(),
        );
        if let Some(error) = failure.into_inner() {
            return Err(error.into());
        }
        Ok(Grafts {
            entered,
            written,
            stopped: cancelled(),
        })
    }
}

/// A copy of a medium into a new raw image.
///
/// An image can be copied as well. One made from a failing disk by another
/// tool can have holes of its own, and a second pass maps them the same way.
pub struct Acquisition {
    /// Sectors the medium holds.
    pub sectors: u64,
    /// What to know about the medium before trusting the copy.
    pub warnings: Vec<String>,
    source: Source,
    image: File,
    to: PathBuf,
}

impl Acquisition {
    /// Opens `source` and creates the image at `to`.
    ///
    /// # Errors
    ///
    /// Fails when the image could land on the medium, when `to` exists or is
    /// not a place for an ordinary file, or when the medium cannot be opened.
    pub fn open(source: &Path, to: &Path) -> anyhow::Result<Self> {
        refuse_writing_onto_source(source, to)?;
        // That compares disks, so it does not stop `--to` naming another one,
        // which would be destroyed just as completely.
        if fs::metadata(to).is_ok_and(|found| !found.is_file()) {
            bail!(
                "refusing to acquire into {}: an image is written to an ordinary file, and \
                 writing to a device would overwrite it",
                to.display()
            );
        }
        // Before the image is created, or a medium that does not open would
        // leave an empty one in the way of the next try.
        let medium = Source::open(source)?;
        let mut warnings = warnings(source, &medium);
        // Never over an earlier image, which may be the only copy of a medium
        // that no longer reads.
        let image = File::options()
            .write(true)
            .create_new(true)
            .open(to)
            .with_context(|| {
                format!(
                    "cannot create the image {} (it must not already exist)",
                    to.display()
                )
            })?;
        if let Some(Err(refusal)) = owner().map(|owner| owner.give(&image)) {
            warnings.push(stays_with_the_administrator(to, &refusal));
        }
        Ok(Self {
            sectors: medium.geometry().sector_count(),
            warnings,
            source: medium,
            image,
            to: to.to_path_buf(),
        })
    }

    /// Copies the medium. `progress` hears how each pass advances, and
    /// `cancelled` is asked before every read: what was copied before a stop
    /// stays copied, and the report says how much was never reached.
    ///
    /// # Errors
    ///
    /// Fails when the image cannot be written.
    pub fn run(
        mut self,
        mut progress: impl FnMut(Progress),
        cancelled: &dyn Fn() -> bool,
    ) -> anyhow::Result<Report> {
        acquire::run(
            &mut self.source,
            &mut BufWriter::new(self.image),
            &mut progress,
            cancelled,
        )
        .with_context(|| format!("cannot write the image {}", self.to.display()))
    }
}

/// One line naming a medium, for the manifest and whoever asked for the job.
fn describe(path: &Path, medium: &Source) -> String {
    let kind = if medium.class() == DeviceClass::ImageFile {
        "image file"
    } else {
        "block device"
    };
    let tail = match medium.trailing_bytes() {
        0 => String::new(),
        bytes => format!(", {bytes} trailing bytes not addressable"),
    };
    format!(
        "{} ({kind}, {} bytes){tail}",
        path.display(),
        medium.geometry().capacity_bytes()
    )
}

/// What to know about a medium before trusting what is read from it: what may
/// be gone already, what can change meanwhile, and what is not on it.
fn warnings(path: &Path, medium: &Source) -> Vec<String> {
    let mut warnings = Vec::new();
    if !medium.expects_deleted_content() {
        warnings.push(
            "this medium reports solid-state storage with TRIM: what was deleted is often already \
             gone before anything can read it"
                .to_owned(),
        );
    }
    if medium.class() == DeviceClass::ImageFile {
        return warnings;
    }
    if disks::is_shadow_copy(path) {
        warnings.push(
            "this is a shadow copy: Windows keeps it on the volume it was taken from and drops it \
             when that volume needs the room, so write the output to another disk"
                .to_owned(),
        );
    }
    // A name under `/dev/disk` is a link to the node.
    let node = disks::resolve(path).unwrap_or_else(|_unresolvable| path.to_path_buf());
    if disks::node_kind(&node) == Some(NodeKind::Partition) {
        warnings.push(
            "this path is one partition, not the whole disk: the partition table, the space \
             between partitions and any residue of earlier filesystems lie outside it and will \
             not be read"
                .to_owned(),
        );
    }
    warnings.extend(mount_warning(&disks::mounts(&node)));
    warnings
}

/// What it means for a medium to be mounted in all of `mounts`.
fn mount_warning(mounts: &[MountPoint]) -> Option<String> {
    let names: Vec<String> = mounts.iter().map(ToString::to_string).collect();
    let names = names.join(", ");
    if mounts.is_empty() {
        None
    } else if mounts.iter().all(|mount| mount.read_only) {
        Some(format!("this medium is mounted read-only ({names})"))
    } else {
        Some(format!(
            "this medium is mounted writable ({names}): the system can change it while it is \
             read, so the first bytes read and the last can belong to different moments. \
             Unmount it if the evidence matters"
        ))
    }
}

/// Refuses an output location that could write onto the source.
///
/// The output may not contain the source. When the source is a disk, it may
/// not be on the same one either, nor on one the system cannot name: that one
/// might be the disk being read.
fn refuse_writing_onto_source(source: &Path, out: &Path) -> anyhow::Result<()> {
    let is_device = disks::is_device(source);
    let resolved_out = disks::resolve(out)
        .with_context(|| format!("cannot resolve output path {}", out.display()))?;
    match fs::canonicalize(source) {
        Ok(resolved) if resolved.starts_with(&resolved_out) => bail!(
            "refusing to write output under {}: it would contain the source {}",
            out.display(),
            source.display()
        ),
        Ok(_) => {}
        // Windows names its disks outside the file tree, where nothing can
        // resolve them and no directory can contain them.
        Err(_) if is_device => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("cannot resolve source path {}", source.display()));
        }
    }
    // An image is just a file, and the check above covers it.
    if !is_device {
        return Ok(());
    }
    match disks::overlap(source, out) {
        Overlap::Apart => Ok(()),
        Overlap::Shared(disk) => bail!(
            "refusing to write output to {}: it is on {}, the same physical disk as the source {} \
             — writing there would destroy the deleted data being recovered. Choose a folder on \
             another disk",
            out.display(),
            disk.display(),
            source.display()
        ),
        // Windows does not say which volume a shadow copy was taken from, and
        // it keeps the copy intact through writes to that volume. The job warns
        // about the room those take instead.
        Overlap::Unknown if disks::is_shadow_copy(source) => Ok(()),
        Overlap::Unknown => bail!(
            "refusing to write output to {}: the system does not say which disk it is on, and \
             writing to the one {} is on would destroy the deleted data being recovered. Choose a \
             folder on another disk",
            out.display(),
            source.display()
        ),
    }
}

/// Refuses a folder that holds what an earlier run recovered.
///
/// The files of every run have the same names, so this one would write over
/// them. They may be the only copies left of what a medium held when it still
/// read, and those that were not replaced would stay there with no manifest to
/// say where they came from (`A-PROVENANCE`).
pub fn refuse_writing_onto_results(out: &Path) -> anyhow::Result<()> {
    let is_used =
        store::holds_results(out).with_context(|| format!("cannot read {}", out.display()))?;
    ensure!(
        !is_used,
        "refusing to write into {}: it holds the results of an earlier run, and this one would \
         write over them. Choose a new or an empty folder",
        out.display()
    );
    Ok(())
}

/// The account this process works for, when it was given administrator rights
/// on somebody's behalf. Without a trace of one there is nobody to give
/// anything to.
pub fn owner() -> Option<Owner> {
    let id = |name| std::env::var(name).ok()?.parse().ok();
    // The window says both, `sudo` publishes both, and `pkexec` only the user.
    for (user, group) in [
        ("ARGOS_INVOKER_UID", "ARGOS_INVOKER_GID"),
        ("SUDO_UID", "SUDO_GID"),
    ] {
        if let Some(user) = id(user) {
            return Some(Owner::new(user, id(group)));
        }
    }
    id("PKEXEC_UID").map(|user| Owner::new(user, None))
}

/// Said before a job runs: whoever learns it at the end of four hours learns it
/// too late to choose another destination.
fn stays_with_the_administrator(path: &Path, refusal: &io::Error) -> String {
    format!(
        "what is written will belong to the administrator account rather than to you, because the \
         destination does not allow changing ownership ({refusal}); copy it elsewhere or take \
         ownership of {} afterwards",
        path.display()
    )
}

/// Shortest time between two progress lines of the log: short enough that a
/// stalled stage shows as a gap, long enough that a day's run stays a page.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

/// A run's own account, `scan.log`, beside what it recovers.
///
/// A scan of a large medium runs for hours in stages nobody can see into, and
/// one started from a window has no terminal. The log says what the run did and
/// when: stages, counts and ceilings, never a recovered byte, a recovered name
/// or a path from the medium (`A-NO-CONTENT-IN-LOGS`). Each line goes to the
/// file as it is written, so it can be read while the run goes on and after one
/// that had to be killed.
struct ScanLog {
    file: File,
    started: Instant,
    /// When the last progress line was written, so they can be spaced.
    last_progress: Mutex<Option<Instant>>,
}

impl ScanLog {
    fn create(folder: &mut Folder) -> Result<Self, ReportError> {
        let log = Self {
            file: folder.file("scan.log")?,
            started: Instant::now(),
            last_progress: Mutex::new(None),
        };
        log.line("scan started");
        Ok(log)
    }

    /// Writes one line, stamped with how long the run has been going. Whole and
    /// at once, so that two threads cannot mix theirs.
    fn line(&self, text: impl Display) {
        let elapsed = self.started.elapsed().as_secs_f64();
        // A log that cannot be written is no reason to end the run it is of.
        let _ = (&self.file).write_all(format!("[{elapsed:9.3}s] {text}\n").as_bytes());
    }

    /// Records an event: every stage as it begins and ends, and how far it is
    /// every few seconds.
    fn event(&self, event: ScanEvent) {
        match event {
            ScanEvent::StageStarted { stage, unit, total } => {
                *lock(&self.last_progress) = None;
                self.line(format_args!("{stage} began, {total} {unit}"));
            }
            ScanEvent::StageProgress {
                stage,
                unit,
                done,
                total,
            } => {
                let mut last = lock(&self.last_progress);
                if last.is_none_or(|at| at.elapsed() >= PROGRESS_INTERVAL) {
                    *last = Some(Instant::now());
                    drop(last);
                    self.line(format_args!("{stage}  {done}/{total} {unit}"));
                }
            }
            ScanEvent::StageFinished { stage, findings } => {
                self.line(format_args!("{stage} ended, {findings} findings"));
            }
            ScanEvent::StateChanged { state } => self.line(format_args!("state {state}")),
            // One per region and per artifact. The summary counts them: with a
            // line each, a failing disk would write a log longer than what was
            // recovered from it.
            ScanEvent::RegionUnreadable { .. } | ScanEvent::ArtifactStored { .. } => {}
        }
    }

    /// Records the final counts, every ceiling the run hit among them.
    fn summary(&self, report: &ScanReport) {
        const MIB: u64 = 1024 * 1024;
        let coverage = &report.coverage;
        let cost = coverage.reassembly_cost;
        let census = coverage.residue_census;
        let with_restarts = report
            .fragmentation
            .iter()
            .filter(|broken| broken.restarts > 0)
            .count();
        let residual = report
            .volumes
            .iter()
            .filter(|volume| volume.origin == Origin::Residual)
            .count();

        self.line(format_args!("state          {}", report.state));
        self.line(format_args!(
            "swept          {} bytes",
            coverage.bytes_swept
        ));
        self.line(format_args!(
            "findings       {} artifacts, {} rejected, {} duplicates, {} unrecoverable",
            report.artifacts,
            report.rejected_candidates,
            coverage.duplicates,
            coverage.unrecoverable
        ));
        self.line(format_args!(
            "reassembly     {} recovered of {} attempted",
            coverage.reassembled, coverage.reassembly_attempted
        ));
        // What those attempts cost. A run that spent two days on them should
        // not leave a log that only says how many there were.
        self.line(format_args!(
            "search cost    {} hypotheses over {} MiB, {} path decodes over {} MiB, {} exact over \
             {} MiB, {} frames of {} Mpixels",
            cost.hypotheses,
            cost.probe_bytes / MIB,
            cost.path_decodes,
            cost.path_bytes / MIB,
            cost.exact_decodes,
            cost.exact_bytes / MIB,
            cost.pixel_decodes,
            cost.pixels / 1_000_000,
        ));
        // Whether a frame carries restart markers is the encoder's choice, so
        // how far entering at them can reach is measured on every medium.
        self.line(format_args!(
            "restart points {with_restarts} of {} fragmented candidates declare them",
            report.fragmentation.len()
        ));
        self.line(format_args!(
            "unreadable     {} regions, {} findings run into one",
            report.unreadable.len(),
            coverage.dropped_unreadable
        ));
        self.line(format_args!(
            "not written    {} under the size floor, {} partial prefixes reported, {} fragmented \
             candidates skipped as too small",
            coverage.omitted_assets, coverage.partial_prefixes, coverage.reassembly_skipped_small
        ));
        // Whether the metadata of an earlier format could be read at all: a
        // residual anchor is its trace, and an unattributed region is a run
        // list without the geometry it is counted in.
        self.line(format_args!(
            "volumes        {} located, {residual} left by earlier formats",
            report.volumes.len()
        ));
        self.line(format_args!(
            "residue        {} orphaned metadata regions could not be tied to a volume, {} were",
            coverage.unattributed_residue, coverage.attributed_residue
        ));
        // What those regions held, so that what came back can be read against
        // something (`A-CONFIDENCE-HONEST`).
        self.line(format_args!(
            "records        {} read, {} intact, {} in use, {} resident, {} with a run list, {} \
             named an image",
            census.seen,
            census.valid,
            census.in_use,
            census.resident,
            census.non_resident,
            census.image_named
        ));
        self.line(format_args!(
            "runs           per run list, bucketed 1/2/3/4/5-8/9-16/17-64/65+: {:?}",
            census.runs
        ));
        self.line(format_args!(
            "unconfirmed    {} files with the name of an image are not where metadata says they were",
            coverage.metadata_unconfirmed
        ));
        for name in &coverage.ceilings {
            self.line(format_args!(
                "ceiling        {name} reached; the run looked at less than it set out to"
            ));
        }
        self.line("scan ended");
    }
}

/// Sends a run's events to its log on their way to whoever watches it.
struct Tee<'a> {
    inner: &'a dyn ProgressSink,
    log: &'a ScanLog,
}

impl ProgressSink for Tee<'_> {
    fn emit(&self, event: ScanEvent) {
        self.log.event(event);
        self.inner.emit(event);
    }
}

#[cfg(test)]
mod tests {
    use argos_device::disks::MountPoint;

    use super::{Acquisition, Progress, mount_warning};

    /// Sector size every fixture here is sized in multiples of.
    const SECTOR: usize = 512;

    /// Sectors the fixture medium holds.
    const SECTORS: u64 = 2048;

    /// A medium whose every sector is distinguishable from every other, so a
    /// copy that reorders or drops one cannot compare equal.
    fn medium() -> Vec<u8> {
        (0..SECTORS)
            .flat_map(|sector| {
                let mark = u8::try_from(sector % 251).expect("the modulus fits a byte");
                std::iter::repeat_n(mark, SECTOR)
            })
            .collect()
    }

    #[test]
    fn an_acquisition_tells_its_caller_what_it_passed_and_what_it_recovered() {
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("source.img");
        let planted = medium();
        std::fs::write(&source, &planted).expect("write the source medium");
        let to = dir.path().join("copy.img");

        let acquisition = Acquisition::open(&source, &to).expect("open a healthy image file");
        assert_eq!(acquisition.sectors, SECTORS);
        assert!(
            acquisition.warnings.is_empty(),
            "{:?}",
            acquisition.warnings
        );
        let mut passes = Vec::new();
        let report = acquisition
            .run(|pass| passes.push(pass), &|| false)
            .expect("acquire a healthy image file");

        assert_eq!(
            std::fs::read(&to).expect("the acquired image"),
            planted,
            "an acquisition that is not bit-identical is not evidence"
        );

        assert!(
            passes
                .iter()
                .any(|pass| matches!(pass, Progress::Swept { .. })),
            "the sequential sweep must report itself: {passes:?}"
        );
        assert!(
            passes.iter().all(|pass| match pass {
                Progress::Swept { done, total } | Progress::Refined { done, total } =>
                    done <= total,
            }),
            "no pass may report more work done than it had to do: {passes:?}"
        );

        assert_eq!(report.sector_count(), SECTORS);
        assert_eq!(report.recovered_sectors(), SECTORS);
        assert!(
            report.is_complete(),
            "a healthy image file has nothing unreadable: {:?}",
            report.unreadable()
        );
    }

    #[test]
    fn acquiring_into_a_path_that_already_exists_is_refused_before_anything_is_written() {
        // The earlier image may be the only copy of a medium that no longer
        // reads. Nothing about this may depend on the caller noticing.
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("source.img");
        std::fs::write(&source, medium()).expect("write the source medium");
        let to = dir.path().join("copy.img");
        std::fs::write(&to, b"an earlier acquisition").expect("write the existing image");

        assert!(
            Acquisition::open(&source, &to).is_err(),
            "an existing destination must be refused"
        );
        assert_eq!(
            std::fs::read(&to).expect("the earlier image"),
            b"an earlier acquisition",
            "the earlier acquisition must survive untouched"
        );
    }

    #[test]
    fn a_medium_can_change_while_anything_on_it_is_mounted_writable() {
        let mount = |target: &str, read_only| MountPoint {
            source: "the volume".into(),
            target: target.into(),
            read_only,
        };
        let warning = |mounts: &[MountPoint]| mount_warning(mounts).unwrap_or_default();
        let [boot, home] = [mount("/boot", true), mount("/home", false)];

        assert_eq!(mount_warning(&[]), None);
        let both = warning(&[boot.clone(), home]);
        assert!(both.contains("mounted writable"), "{both}");
        assert!(both.contains("/boot") && both.contains("/home"), "{both}");
        let one = warning(&[boot]);
        assert!(one.contains("mounted read-only"), "{one}");
    }
}
