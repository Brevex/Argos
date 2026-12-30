//! What this program does to a medium: scan it, and copy it.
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
//!
//! The image of a medium as a file, and the map beside it that says what was read.
//!
//! A copy writes both, and the map is written so that GNU `ddrescue` can go on from it as well
//! as this program. Whoever reads an image finds its map without being told of it: what the
//! copy did not read is then damage, as it was on the medium, and not the zeros that hold its
//! place.
//!
//! A copy of a disk runs as the administrator, in a folder that any program of the person who
//! asked can write to. So a map is a new file each time, which takes the place of the one
//! before, and an image that is there is only written to when it belongs to whom its map does.
//!
//! Reading a finished session back: which of its pictures come first, which did
//! not come back, and copying the chosen ones out.
//!
//! An export is where recovered evidence leaves the tool, so it verifies
//! instead of trusting: each picture is hashed again while it is copied, and
//! one that no longer reproduces the digest the scan recorded is named and not
//! exported (`A-PROVENANCE`). The names in a manifest are checked too. A
//! manifest is a file anybody can edit, and one naming `../x` must not make an
//! export write outside its destination.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{self, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use argos_device::acquire::{CopyMap, CopyPasses, CopyProgress, CopyStep, RegionState};
use argos_device::disks::{self, MountPoint, NodeKind, Overlap};
use argos_device::{DeviceClass, Lba, SectorRange, Source};
use argos_engine::carve::graft::HeaderDonor;
use argos_engine::finding::{Digest, Stage};
use argos_engine::fs::Origin;
use argos_engine::store::{
    self, ArtifactRecord, Folder, Manifest, Owner, PREVIEW_DIR, Store, StoreError,
};
use argos_engine::{
    Medium, ProgressSink, ScanConfig, ScanError, ScanEvent, ScanReport, ScanSession, Unit,
};
use sha2::{Digest as _, Sha256};

use crate::lock_ignoring_poison;
use crate::results::Filter;

/// A scan, or one more search of what an earlier scan left in pieces.
#[derive(Debug)]
pub struct ScanRequest {
    /// Disk or image file to read.
    pub source: PathBuf,
    /// The map of the copy that made the image, when it does not lie beside it.
    pub map: Option<PathBuf>,
    /// Directory receiving the recovered files, the manifest and `scan.log`.
    pub out: PathBuf,
    /// What the scan covers and how hard it looks.
    pub config: ScanConfig,
    /// What an earlier scan recorded, to search again without sweeping the
    /// medium: finding that is what a scan spends its hours on.
    pub resume_from: Option<Manifest>,
}

/// How long reassembly may search, from the seconds a person chose. Zero is no
/// limit: the search ends when it runs out of candidates.
pub fn reassembly_budget(seconds: u64) -> Option<Duration> {
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

/// The header of the photograph at `path`, for the data of those that lost their own.
///
/// # Errors
///
/// Fails when it does not read, or is not one that can lend its header.
pub fn read_reference(path: &Path) -> anyhow::Result<HeaderDonor> {
    let photograph =
        fs::read(path).with_context(|| format!("cannot read the reference {}", path.display()))?;
    HeaderDonor::from_reference(&photograph).with_context(|| {
        format!(
            "{} cannot lend its header: a reference must be a baseline or extended sequential \
             JPEG, as cameras write them, and from the camera whose photographs are missing",
            path.display()
        )
    })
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
    resume_from: Option<Manifest>,
}

/// What became of a scan.
#[derive(Debug)]
pub struct FinishedScan {
    /// What it found, or what ended it.
    pub outcome: Result<ScanReport, ScanError>,
    /// The manifest, which describes what reached the output directory either
    /// way.
    pub manifest_path: PathBuf,
}

impl Scan {
    /// Opens the medium and prepares the output directory.
    ///
    /// # Errors
    ///
    /// Fails when the output could land on the medium or on the results of an
    /// earlier run, when the medium cannot be used, or when the output directory
    /// cannot be written.
    pub fn open(request: ScanRequest) -> anyhow::Result<Self> {
        let ScanRequest {
            source,
            map,
            out,
            config,
            resume_from,
        } = request;
        refuse_writing_onto_source(&source, &out)?;
        refuse_writing_onto_results(&out)?;
        let workers = config.workers();
        let input = Input::resolve(&source, map.as_deref())?;
        let first = input.open()?;
        let description = describe_medium(&input, &first);
        let mut warnings = medium_warnings(&input, &first);
        let len = first.geometry().capacity_bytes();
        let mut views = vec![first];
        while views.len() < workers.get() {
            views.push(input.open()?);
        }
        let medium = Medium::new(views, len).context("cannot read the source")?;
        let mut folder = Folder::create(&out, invoking_user())?;
        // The first file in it, which shows whether the person can have them.
        let log = ScanLog::create(&mut folder)?;
        if let Some(refusal) = folder.refusal() {
            warnings.insert(0, ownership_warning(&out, refusal));
        }
        log.write_line(format_args!(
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
            resume_from,
        })
    }

    /// Runs the scan and writes its manifest, whatever became of it: files
    /// nothing describes are bytes nobody can attribute to a sector
    /// (`A-PROVENANCE`).
    ///
    /// # Errors
    ///
    /// Fails when the manifest cannot be written. What ended a scan that
    /// failed on the way is in [`FinishedScan`], beside the manifest it left.
    pub fn run(self, progress: &dyn ProgressSink) -> anyhow::Result<FinishedScan> {
        let Self {
            session,
            description,
            medium,
            mut store,
            log,
            resume_from,
            ..
        } = self;
        let progress = &LoggingSink {
            inner: progress,
            log: &log,
        };
        let outcome = match resume_from {
            Some(earlier) => session.reassemble(medium, earlier, &mut store, progress),
            None => session.start(medium, &mut store, progress),
        };
        let manifest = write_manifest(store, outcome.as_ref().ok(), &description, progress)?;
        match &outcome {
            Ok(report) => log.record_summary(report),
            Err(error) => log.write_line(format_args!("scan failed: {error}")),
        }
        Ok(FinishedScan {
            outcome,
            manifest_path: manifest,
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

/// Shortest time between two reports of how far a copy is. It can make thousands of reads a
/// second, and each report costs a client a redraw.
const MIN_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Time between two savings of the map of a copy. One that is cut off reads again what it read
/// since the last. Each waits until the image is on the disk, so they are as far apart as the
/// system lets data wait by itself.
const MAP_SAVE_INTERVAL: Duration = Duration::from_secs(30);

/// How often a sector that cannot be read is tried again when nobody says otherwise.
///
/// It is what the manual of `ddrescue` proposes for a disk. Some sectors read after all, and
/// what the tries cost comes when nothing else is left to read, so a person can end them.
pub const DEFAULT_RETRIES: u32 = 3;

/// How far a part of a copy is, in sectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcquisitionProgress {
    /// `sweep` for the first pass, over the whole medium. `refine` for those over what it left
    /// behind, `retry` for each one more over the bad sectors, and `checksum` for the digest of
    /// the image.
    pub phase: &'static str,
    pub done: u64,
    pub total: u64,
}

impl From<CopyProgress> for AcquisitionProgress {
    fn from(progress: CopyProgress) -> Self {
        let (part, done, total) = match progress {
            CopyProgress::Swept { done, total } => ("sweep", done, total),
            CopyProgress::Refined { done, total } => ("refine", done, total),
            CopyProgress::Retried { done, total } => ("retry", done, total),
        };
        Self {
            phase: part,
            done,
            total,
        }
    }
}

/// A copy of a medium into a raw image, which goes on where an earlier one ended.
///
/// An image can be copied as well. What the copy that made it did not read is missing from the
/// new one too.
pub struct Acquisition {
    /// Sectors the medium holds.
    pub sectors: u64,
    /// How many of them an earlier copy has read.
    pub already_copied: u64,
    /// What to know about the medium before trusting the copy.
    pub warnings: Vec<String>,
    sector_bytes: u64,
    passes: CopyPasses,
    image: DiskImage,
    map_writer: MapWriter,
    /// The digest of the image as it is, when that is known.
    digest: Option<Digest>,
    save_interval: Duration,
}

/// What a copy has of its medium when it ends.
pub struct FinishedAcquisition {
    /// What was read and what was not.
    pub map: CopyMap,
    /// Where that is kept, beside the image.
    pub map_path: PathBuf,
    /// The SHA-256 of the image. There is none while something is left to read, and when nobody
    /// waited for it.
    pub digest: Option<Digest>,
    sector_bytes: u64,
}

impl FinishedAcquisition {
    /// Sectors of the medium.
    pub fn sectors(&self) -> u64 {
        self.map.size() / self.sector_bytes
    }

    /// Those that were read, now or by an earlier copy.
    pub fn recovered(&self) -> u64 {
        self.map.bytes_in(RegionState::Read) / self.sector_bytes
    }

    /// Those that nobody tried by themselves. They say nothing against the medium.
    pub fn not_attempted(&self) -> u64 {
        self.map.unresolved_bytes() / self.sector_bytes
    }

    /// Those that failed by themselves, in runs.
    pub fn unreadable(&self) -> impl Iterator<Item = SectorRange> {
        let bad = self
            .map
            .runs()
            .filter(|(_, state)| *state == RegionState::Bad);
        bad.map(|(run, _)| {
            let start = Lba::new(run.start / self.sector_bytes);
            SectorRange::new(start, (run.end - run.start) / self.sector_bytes)
        })
    }
}

/// Why a copy no longer reads its medium.
enum CopyEnd {
    Complete,
    Stopped,
    MediumLost,
}

impl Acquisition {
    /// Opens `source`, and the image at `to`: a new one, or one that a copy of the same medium
    /// left there. A sector that cannot be read will be tried `retries` times more.
    ///
    /// # Errors
    ///
    /// Fails when the image could land on the medium, when `to` is not a place for an ordinary
    /// file or holds anything but a copy of this medium with its map, and when either cannot be
    /// opened.
    pub fn open(source: &Path, to: &Path, retries: u32) -> anyhow::Result<Self> {
        refuse_writing_onto_source(source, to)?;
        // Before the image is created, or a medium that does not open would
        // leave an empty one in the way of the next try.
        let input = Input::resolve(source, None)?;
        let medium = input.open()?;
        let mut warnings = medium_warnings(&input, &medium);
        let geometry = medium.geometry();
        let sector_bytes = u64::from(geometry.sector_size().get());

        let (image, kept) = DiskImage::open(to, invoking_user())?;
        let is_new = kept.is_none();
        let digest = kept.as_ref().and_then(|kept| kept.digest);
        let passes = match kept {
            None => CopyPasses::new(medium, CopyMap::new(geometry.capacity_bytes()), retries),
            Some(kept) => resume_copy(medium, kept, &image, retries)
                .with_context(|| format!("refusing to go on with {}", image.path.display()))?,
        };
        if let Err(refusal) = image.transfer_ownership() {
            warnings.push(ownership_warning(&image.path, &refusal));
        }
        let keeper = image.map_writer()?;
        if let Err(error) = keeper.write(passes.map(), None) {
            if is_new {
                // It was created a moment ago, and would be in the way of the next try.
                let _ = fs::remove_file(&image.path);
            }
            return Err(error)
                .with_context(|| format!("cannot write the map {}", image.map_path.display()));
        }
        Ok(Self {
            sectors: geometry.sector_count(),
            already_copied: passes.map().bytes_in(RegionState::Read) / sector_bytes,
            warnings,
            sector_bytes,
            passes,
            image,
            map_writer: keeper,
            digest,
            save_interval: MAP_SAVE_INTERVAL,
        })
    }

    /// Copies the medium. `progress` hears how each part advances, and `cancelled` is asked
    /// before every read.
    ///
    /// What was read stays in the image, whatever ends the copy, and its map says what that is.
    ///
    /// # Errors
    ///
    /// Fails when the image or its map cannot be written, and when the medium no longer
    /// answers.
    pub fn run(
        mut self,
        mut progress: impl FnMut(AcquisitionProgress),
        cancelled: &dyn Fn() -> bool,
    ) -> anyhow::Result<FinishedAcquisition> {
        let mut told: Option<Instant> = None;
        let mut progress = |advance: AcquisitionProgress| {
            let is_due = told.is_none_or(|at| at.elapsed() >= MIN_PROGRESS_INTERVAL);
            if is_due || advance.done == advance.total {
                told = Some(Instant::now());
                progress(advance);
            }
        };
        let cannot_write = format!("cannot write {} and its map", self.image.path.display());
        let read_before = self.passes.map().bytes_in(RegionState::Read);
        let ended = self.read_remaining(&mut progress, cancelled);

        // Whatever ended it, what it has is kept.
        let map = self.passes.map().clone();
        let mut digest = self.digest;
        digest = digest.filter(|_| map.bytes_in(RegionState::Read) == read_before);
        // The image of a medium that was gone over is as long, whatever that ends with.
        let size = if map.unresolved_bytes() == 0 {
            map.size()
        } else {
            0
        };
        let kept = self.image.extend_to(size);
        let kept = kept.and_then(|()| self.map_writer.write(&map, digest));
        let ended = ended.with_context(|| cannot_write.clone())?;
        kept.with_context(|| cannot_write.clone())?;

        match ended {
            CopyEnd::Complete if digest.is_none() => {
                let total = map.size() / self.sector_bytes;
                let part = "checksum";
                let whole = self.image.compute_digest(|done| {
                    let done = done / self.sector_bytes;
                    progress(AcquisitionProgress {
                        phase: part,
                        done,
                        total,
                    });
                    !cancelled()
                });
                digest = whole.with_context(|| {
                    format!("cannot read the image {} back", self.image.path.display())
                })?;
                self.map_writer.write(&map, digest).context(cannot_write)?;
            }
            CopyEnd::Complete | CopyEnd::Stopped => {}
            CopyEnd::MediumLost if map.bytes_in(RegionState::Read) == 0 => bail!(
                "the medium gives nothing at all, wherever it is read. Check how it is connected \
                 and powered"
            ),
            CopyEnd::MediumLost => bail!(
                "the medium stopped answering. What was copied is safe in {}: connect the medium \
                 again and start the same copy, which goes on from there",
                self.image.path.display()
            ),
        }
        Ok(FinishedAcquisition {
            map,
            map_path: self.image.map_path,
            digest,
            sector_bytes: self.sector_bytes,
        })
    }

    /// Reads what is left to read into the image, and keeps the map of it now and then.
    ///
    /// # Errors
    ///
    /// Fails when the image or its map cannot be written.
    fn read_remaining(
        &mut self,
        progress: &mut dyn FnMut(AcquisitionProgress),
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<CopyEnd> {
        let (passes, image) = (&mut self.passes, &mut self.image);
        let (keeper, save_interval) = (&self.map_writer, self.save_interval);
        thread::scope(|scope| {
            // The image has to reach the disk before its map, which can take as long as to
            // fill it did, and the medium is read meanwhile. A map that is due before that is
            // done is left out.
            let (due, maps) = mpsc::sync_channel::<CopyMap>(0);
            let saving =
                scope.spawn(move || maps.iter().try_for_each(|map| keeper.write(&map, None)));
            let mut last = Instant::now();
            let ended = loop {
                if cancelled() {
                    break CopyEnd::Stopped;
                }
                match passes.step(image)? {
                    CopyStep::Attempted(at) => progress(at.into()),
                    CopyStep::Finished => break CopyEnd::Complete,
                    CopyStep::MediumLost => break CopyEnd::MediumLost,
                }
                if last.elapsed() >= save_interval {
                    last = Instant::now();
                    image.extend_to(0)?;
                    let sent = due.try_send(passes.map().clone());
                    if let Err(TrySendError::Disconnected(_)) = sent {
                        // It failed to write one, and says below why.
                        break CopyEnd::Stopped;
                    }
                }
            };
            drop(due);
            let saved = saving.join().expect("to write a file does not panic");
            saved.map(|()| ended)
        })
    }
}

/// The passes over what `kept` says that the copy in `image` did not read of `medium`.
///
/// # Errors
///
/// Fails when that is not the map of this image, or not the image of this medium.
fn resume_copy(
    medium: Source,
    kept: MapFile,
    image: &DiskImage,
    retries: u32,
) -> anyhow::Result<CopyPasses> {
    let geometry = medium.geometry();
    let sector_bytes = u64::from(geometry.sector_size().get());
    let map = kept.map.resized(geometry.capacity_bytes());
    let map = map.context("it has more of its medium than this one holds")?;
    ensure!(
        map.min_image_len() <= image.stored_len(),
        "it ends before something that {} has as read",
        kept.path.display()
    );
    let mut runs = map.runs();
    let is_whole = runs.all(|(run, _)| run.start.is_multiple_of(sector_bytes));
    ensure!(
        is_whole,
        "{} does not count in the sectors of this medium, of {sector_bytes} bytes",
        kept.path.display()
    );
    drop(runs);
    let mut passes = CopyPasses::new(medium, map, retries);
    let is_same = passes.matches_image(&mut image.file());
    ensure!(
        is_same.context("it cannot be read")?,
        "the medium does not give what the image has of it: it is another one, or it no longer \
         reads"
    );
    Ok(passes)
}

/// One line naming a medium, for the manifest and whoever asked for the job.
fn describe_medium(input: &Input, medium: &Source) -> String {
    let kind = if medium.class() == DeviceClass::ImageFile {
        "image file"
    } else {
        "block device"
    };
    let tail = match medium.trailing_bytes() {
        0 => String::new(),
        bytes => format!(", {bytes} trailing bytes not addressable"),
    };
    let map = input.map.as_ref().map_or_else(String::new, |map| {
        format!(", read by its map {}", map.path.display())
    });
    format!(
        "{} ({kind}, {} bytes){tail}{map}",
        input.path.display(),
        medium.geometry().capacity_bytes()
    )
}

/// What to know about a medium before trusting what is read from it: what may
/// be gone already, what can change meanwhile, and what is not on it.
fn medium_warnings(input: &Input, medium: &Source) -> Vec<String> {
    let mut warnings = Vec::new();
    if !medium.expects_deleted_content() {
        let storage = match medium.class() {
            DeviceClass::Hdd => "a hard disk that takes TRIM, as some with shingled tracks do",
            _ => "solid-state storage with TRIM",
        };
        warnings.push(format!(
            "this medium reports {storage}: what was deleted is often already gone before anything \
             can read it"
        ));
    }
    warnings.extend(
        input
            .map
            .as_ref()
            .and_then(|map| incomplete_image_warning(&map.map)),
    );
    if medium.class() == DeviceClass::ImageFile {
        return warnings;
    }
    let path = &input.path;
    if disks::is_shadow_copy(path) {
        warnings.push(
            "this is a shadow copy: Windows keeps it on the volume it was taken from and drops it \
             when that volume needs the room, so write the output to another disk"
                .to_owned(),
        );
    }
    // A name under `/dev/disk` is a link to the node.
    let node = disks::resolve(path).unwrap_or_else(|_unresolvable| path.clone());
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

/// What it means for the image of a medium that its `map` has not all of it as read.
fn incomplete_image_warning(map: &CopyMap) -> Option<String> {
    let missing = map.size() - map.bytes_in(RegionState::Read);
    if missing == 0 {
        return None;
    }
    let rest = if map.unresolved_bytes() > 0 {
        ". The copy is not over: `argos acquire` goes on with it"
    } else {
        ""
    };
    Some(format!(
        "{missing} bytes of this image were never read from its medium, and count as damage{rest}"
    ))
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
        Overlap::Separate => Ok(()),
        Overlap::SharedDisk(disk) => bail!(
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
pub fn invoking_user() -> Option<Owner> {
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
fn ownership_warning(path: &Path, refusal: &io::Error) -> String {
    format!(
        "what is written will belong to the administrator account rather than to you, because the \
         destination does not allow changing ownership ({refusal}); copy it elsewhere or take \
         ownership of {} afterwards",
        path.display()
    )
}

/// Shortest time between two progress lines of the log: short enough that a
/// stalled stage shows as a gap, long enough that a day's run stays a page.
const LOG_PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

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
    started_at: Instant,
    /// When the last progress line was written, so they can be spaced.
    last_progress: Mutex<Option<Instant>>,
}

impl ScanLog {
    fn create(folder: &mut Folder) -> Result<Self, StoreError> {
        let log = Self {
            file: folder.create_file("scan.log")?,
            started_at: Instant::now(),
            last_progress: Mutex::new(None),
        };
        log.write_line("scan started");
        Ok(log)
    }

    /// Writes one line, stamped with how long the run has been going. Whole and
    /// at once, so that two threads cannot mix theirs.
    fn write_line(&self, text: impl Display) {
        let elapsed = self.started_at.elapsed().as_secs_f64();
        // A log that cannot be written is no reason to end the run it is of.
        let _ = (&self.file).write_all(format!("[{elapsed:9.3}s] {text}\n").as_bytes());
    }

    /// Records an event: every stage as it begins and ends, and how far it is
    /// every few seconds.
    fn record_event(&self, event: ScanEvent) {
        match event {
            ScanEvent::StageStarted { stage, unit, total } => {
                *lock_ignoring_poison(&self.last_progress) = None;
                self.write_line(format_args!("{stage} began, {total} {unit}"));
            }
            ScanEvent::StageProgress {
                stage,
                unit,
                done,
                total,
            } => {
                let mut last = lock_ignoring_poison(&self.last_progress);
                if last.is_none_or(|at| at.elapsed() >= LOG_PROGRESS_INTERVAL) {
                    *last = Some(Instant::now());
                    drop(last);
                    self.write_line(format_args!("{stage}  {done}/{total} {unit}"));
                }
            }
            ScanEvent::StageFinished { stage, findings } => {
                self.write_line(format_args!("{stage} ended, {findings} findings"));
            }
            ScanEvent::StateChanged { state } => self.write_line(format_args!("state {state}")),
            // One per region and per artifact. The summary counts them: with a
            // line each, a failing disk would write a log longer than what was
            // recovered from it.
            ScanEvent::RegionUnreadable { .. } | ScanEvent::ArtifactStored { .. } => {}
        }
    }

    /// Records the final counts, every ceiling the run hit among them.
    fn record_summary(&self, report: &ScanReport) {
        const MIB: u64 = 1024 * 1024;
        let coverage = &report.coverage;
        let cost = coverage.reassembly_cost;
        let census = coverage.residue_census;
        let residual = report
            .volumes
            .iter()
            .filter(|volume| volume.origin == Origin::Residual)
            .count();

        self.write_line(format_args!("state          {}", report.state));
        self.write_line(format_args!(
            "swept          {} bytes",
            coverage.bytes_swept
        ));
        self.write_line(format_args!(
            "findings       {} artifacts, {} rejected, {} duplicates, {} unrecoverable",
            report.artifacts,
            report.rejected_candidates,
            coverage.duplicates,
            coverage.unrecoverable
        ));
        self.write_line(format_args!(
            "reassembly     {} recovered of {} attempted",
            coverage.reassembled, coverage.reassembly_attempted
        ));
        // What those attempts cost. A run that spent two days on them should
        // not leave a log that only says how many there were.
        self.write_line(format_args!(
            "search cost    {} hypotheses over {} MiB, {} path decodes over {} MiB, {} exact over \
             {} MiB",
            cost.hypotheses,
            cost.probe_bytes / MIB,
            cost.path_decodes,
            cost.path_bytes / MIB,
            cost.exact_decodes,
            cost.exact_bytes / MIB,
        ));
        self.write_line(format_args!(
            "unreadable     {} regions, {} findings run into one",
            report.unreadable.len(),
            coverage.dropped_unreadable
        ));
        self.write_line(format_args!(
            "not written    {} under the size floor, {} partial prefixes reported, {} photographs \
             rebuilt around a gap, {} pieces shown with the header of another, {} fragmented \
             candidates skipped as too small and {} because it is known whose they are",
            coverage.omitted_assets,
            coverage.partial_prefixes,
            coverage.rebuilt,
            coverage.grafted,
            coverage.reassembly_skipped_small,
            coverage.reassembly_skipped_known
        ));
        // Whether the metadata of an earlier format could be read at all: a
        // residual anchor is its trace, and an unattributed region is a run
        // list without the geometry it is counted in.
        self.write_line(format_args!(
            "volumes        {} located, {residual} left by earlier formats",
            report.volumes.len()
        ));
        self.write_line(format_args!(
            "residue        {} orphaned metadata regions could not be tied to a volume, {} were",
            coverage.unattributed_residue, coverage.attributed_residue
        ));
        // What those regions held, so that what came back can be read against
        // something (`A-CONFIDENCE-HONEST`).
        self.write_line(format_args!(
            "records        {} read, {} intact, {} in use, {} resident, {} with a run list, {} \
             named an image",
            census.seen,
            census.valid,
            census.in_use,
            census.resident,
            census.non_resident,
            census.image_named
        ));
        self.write_line(format_args!(
            "runs           per run list, bucketed 1/2/3/4/5-8/9-16/17-64/65+: {:?}",
            census.runs
        ));
        self.write_line(format_args!(
            "unconfirmed    {} files with the name of an image are not where metadata says they were",
            coverage.metadata_unconfirmed
        ));
        for name in &coverage.ceilings {
            self.write_line(format_args!(
                "ceiling        {name} reached; the run looked at less than it set out to"
            ));
        }
        self.write_line("scan ended");
    }
}

/// Sends a run's events to its log on their way to whoever watches it.
struct LoggingSink<'a> {
    inner: &'a dyn ProgressSink,
    log: &'a ScanLog,
}

impl ProgressSink for LoggingSink<'_> {
    fn emit(&self, event: ScanEvent) {
        self.log.record_event(event);
        self.inner.emit(event);
    }
}

/// How the file of a map begins, whoever wrote it. The second is what `ddrescue` wrote before
/// version 1.20.
const MAP_HEADINGS: [&str; 2] = ["# Mapfile.", "# Rescue Logfile."];

/// What stands in front of the digest of an image in its map. To `ddrescue` it is a comment.
const DIGEST_COMMENT: &str = "# SHA-256 of the image: ";

/// Largest map that is read. One with as many runs as a map may have is smaller.
const MAX_MAP_BYTES: u64 = 64 * 1024 * 1024;

/// Bytes read at once from an image to compute its digest.
const DIGEST_CHUNK_BYTES: usize = 1024 * 1024;

/// The map of a copy, and the file it was read from.
pub struct MapFile {
    pub path: PathBuf,
    pub map: CopyMap,
    /// The digest of the image, when the copy was over and somebody waited for it.
    pub digest: Option<Digest>,
    file: File,
}

impl MapFile {
    /// The map of `image`, if it lies beside it.
    ///
    /// A copy calls it `<image>.map`, and the manual of `ddrescue` calls the one of `hd.img`
    /// `hd.map`. A file of either name that does not begin as a map does is something else.
    pub fn find_beside(image: &Path) -> anyhow::Result<Option<Self>> {
        for path in [default_map_path(image), image.with_extension("map")] {
            if fs::metadata(&path).is_ok_and(|found| found.is_file()) {
                let mut begins = Vec::new();
                let opened = File::open(&path);
                let mut file = opened.with_context(|| format!("cannot read {}", path.display()))?;
                let longest = MAP_HEADINGS.map(str::len).into_iter().max().unwrap_or(0);
                (&mut file).take(longest as u64).read_to_end(&mut begins)?;
                let is_map = MAP_HEADINGS
                    .iter()
                    .any(|own| begins.starts_with(own.as_bytes()));
                if is_map {
                    return Self::read(&path).map(Some);
                }
            }
        }
        Ok(None)
    }

    /// The map in the file at `path`.
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let read = || {
            let file = File::open(path)?;
            let mut bytes = Vec::new();
            (&file).take(MAX_MAP_BYTES + 1).read_to_end(&mut bytes)?;
            Ok::<_, io::Error>((file, bytes))
        };
        let (file, bytes) = read().with_context(|| format!("cannot read {}", path.display()))?;
        ensure!(
            bytes.len() as u64 <= MAX_MAP_BYTES,
            "{} is too large to be the map of a copy",
            path.display()
        );
        // The comments can hold the name of a file, in any encoding.
        let text = String::from_utf8_lossy(&bytes);
        let map = text
            .parse()
            .with_context(|| format!("cannot use {}", path.display()))?;
        let digest = text
            .lines()
            .find_map(|line| line.strip_prefix(DIGEST_COMMENT));
        Ok(Self {
            path: path.to_path_buf(),
            map,
            digest: digest.and_then(|hex| serde_json::from_value(hex.trim().into()).ok()),
            file,
        })
    }
}

/// Where a copy keeps the map of `image`.
fn default_map_path(image: &Path) -> PathBuf {
    let mut name = image.as_os_str().to_owned();
    name.push(".map");
    name.into()
}

/// The file that `path` leads to when it is a link. The map of an image lies beside that file,
/// which can be on another disk than the link.
fn resolve_link(path: &Path) -> PathBuf {
    let is_link = fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink());
    let target = is_link.then(|| fs::canonicalize(path).ok()).flatten();
    target.unwrap_or_else(|| path.to_path_buf())
}

/// What a job reads: a disk, or an image with the map of the copy that made it.
pub struct Input {
    pub path: PathBuf,
    pub map: Option<MapFile>,
}

impl Input {
    /// The medium at `path`, with the map at `map` or else the one beside it.
    ///
    /// # Errors
    ///
    /// Fails when a disk is given a map, and when a map cannot be read or is none.
    pub fn resolve(path: &Path, map: Option<&Path>) -> anyhow::Result<Self> {
        let is_disk = disks::is_device(path);
        let map = match map {
            Some(map) if is_disk => bail!(
                "{} is the map of a copy, and {} is a disk, which says by itself what it does \
                 not read",
                map.display(),
                path.display()
            ),
            Some(map) => Some(MapFile::read(map)?),
            None if is_disk => None,
            None => MapFile::find_beside(&resolve_link(path))?,
        };
        Ok(Self {
            path: path.to_path_buf(),
            map,
        })
    }

    /// Opens it, once for every thread that is to read it.
    pub fn open(&self) -> anyhow::Result<Source> {
        let Some(MapFile { path, map, .. }) = &self.map else {
            return Ok(Source::open(&self.path)?);
        };
        Source::open_copy(&self.path, map).with_context(|| {
            format!(
                "{} does not go with the image; move it away if it is the map of another copy",
                path.display()
            )
        })
    }
}

/// The image that a copy writes, and the file that keeps its map.
pub struct DiskImage {
    pub path: PathBuf,
    pub map_path: PathBuf,
    file: File,
    owner: Option<Owner>,
    /// Where the next write goes.
    position: u64,
    /// Where the file ends, and where what was written does. What lies between is zeros.
    file_len: u64,
    content_len: u64,
    /// The digest of the first bytes, as far as they came one behind the other.
    hasher: Sha256,
    hashed_len: u64,
}

impl DiskImage {
    /// Creates the image at `path`, or opens the one that a copy left there with its map.
    ///
    /// # Errors
    ///
    /// Fails when an image is there without a map or a map without an image, when anything
    /// else is in the place of either, and when the image cannot be written.
    pub fn open(path: &Path, owner: Option<Owner>) -> anyhow::Result<(Self, Option<MapFile>)> {
        if fs::metadata(path).is_ok_and(|found| !found.is_file()) {
            bail!(
                "refusing to acquire into {}: an image is written to an ordinary file, and \
                 writing to a device would overwrite it",
                path.display()
            );
        }
        let path = resolve_link(path);
        let kept = MapFile::find_beside(&path)?;
        let (file, map_path) = if let Some(kept) = &kept {
            (reopen_image(&path, kept)?, kept.path.clone())
        } else {
            let map_path = default_map_path(&path);
            (create_image(&path, &map_path)?, map_path)
        };
        let len = file.metadata()?.len();
        let image = Self {
            path,
            map_path,
            file,
            owner,
            position: 0,
            file_len: len,
            content_len: len,
            hasher: Sha256::new(),
            hashed_len: 0,
        };
        Ok((image, kept))
    }

    /// Gives the image to the account that asked, if there is one.
    pub fn transfer_ownership(&self) -> io::Result<()> {
        self.owner
            .map_or(Ok(()), |owner| owner.take_ownership(&self.file))
    }

    /// The file itself, which can be read.
    pub fn file(&self) -> &File {
        &self.file
    }

    /// How many bytes it has by now.
    pub fn stored_len(&self) -> u64 {
        self.file_len
    }

    /// What keeps the map of the image from another thread, while the image is written.
    pub fn map_writer(&self) -> io::Result<MapWriter> {
        Ok(MapWriter {
            image_file: self.file.try_clone()?,
            map_path: self.map_path.clone(),
            owner: self.owner,
        })
    }

    /// Makes the file as long as what was written, which can end in zeros, and at least `size`.
    pub fn extend_to(&mut self, size: u64) -> io::Result<()> {
        self.content_len = self.content_len.max(size);
        if self.file_len < self.content_len {
            self.file.set_len(self.content_len)?;
            self.file_len = self.content_len;
        }
        Ok(())
    }

    /// The SHA-256 of the whole image, reading back what did not come in order. `advance` hears
    /// how many bytes it covers by then, and says whether to go on. `None` when it says no.
    pub fn compute_digest(
        &mut self,
        mut advance: impl FnMut(u64) -> bool,
    ) -> io::Result<Option<Digest>> {
        let mut buf = vec![0; DIGEST_CHUNK_BYTES];
        self.file.seek(SeekFrom::Start(self.hashed_len))?;
        while self.hashed_len < self.file_len {
            let left = usize::try_from(self.file_len - self.hashed_len).unwrap_or(usize::MAX);
            let part = &mut buf[..left.min(DIGEST_CHUNK_BYTES)];
            self.file.read_exact(part)?;
            self.hasher.update(&part);
            self.hashed_len += part.len() as u64;
            if !advance(self.hashed_len) {
                return Ok(None);
            }
        }
        Ok(Some(Digest::new(self.hasher.finalize_reset().into())))
    }
}

/// Zeros behind the end of the file are not written: it is made longer when it is of use, and
/// takes no more room than the medium has content.
impl Write for DiskImage {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let end = self.position + buf.len() as u64;
        if self.position < self.file_len || buf.iter().any(|byte| *byte != 0) {
            self.file.seek(SeekFrom::Start(self.position))?;
            self.file.write_all(buf)?;
            self.file_len = self.file_len.max(end);
        }
        if self.position == self.hashed_len {
            self.hasher.update(buf);
            self.hashed_len = end;
        }
        self.position = end;
        self.content_len = self.content_len.max(end);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for DiskImage {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(delta) => self.content_len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        };
        self.position = target.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

/// Writes the map of an image that is being written.
pub struct MapWriter {
    image_file: File,
    map_path: PathBuf,
    owner: Option<Owner>,
}

impl MapWriter {
    /// Keeps `map`, and the `digest` of the image if it is known.
    ///
    /// What the map has as read is on the disk before the map is, so that one that is found
    /// after a power cut says nothing that is not true of its image.
    pub fn write(&self, map: &CopyMap, digest: Option<Digest>) -> io::Result<()> {
        self.image_file.sync_data()?;
        let mut name = self.map_path.as_os_str().to_owned();
        name.push(".part");
        let part = PathBuf::from(name);
        // What has this name was left by a copy that was killed, or it is a link.
        match fs::remove_file(&part) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let mut file = File::options().write(true).create_new(true).open(&part)?;
        if let Some(owner) = self.owner {
            // A destination without owners refused it for the image too, and that was said.
            let _ = owner.take_ownership(&file);
        }
        let version = env!("CARGO_PKG_VERSION");
        let digest =
            digest.map_or_else(String::new, |digest| format!("{DIGEST_COMMENT}{digest}\n"));
        let text = format!(
            "{} Created by Argos {version}\n{digest}{map}",
            MAP_HEADINGS[0]
        );
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&part, &self.map_path)
    }
}

/// Creates the image at `path`, whose map will be at `map`.
fn create_image(path: &Path, map: &Path) -> anyhow::Result<File> {
    ensure!(
        fs::symlink_metadata(map).is_err(),
        "refusing to write the map of the copy over {}, which is something else",
        map.display()
    );
    // Never over an earlier image, which may be the only copy of a medium that no longer reads.
    let mut options = File::options();
    options.read(true).write(true).create_new(true);
    options.open(path).with_context(|| {
        format!(
            "cannot create the image {} (it must not already exist, unless a copy left it there \
             with its map {})",
            path.display(),
            map.display()
        )
    })
}

/// Opens the image that a copy left at `path` with the map `kept`.
fn reopen_image(path: &Path, kept: &MapFile) -> anyhow::Result<File> {
    let mut options = File::options();
    options.read(true).write(true);
    let file = options.open(path).with_context(|| {
        format!(
            "{} is the map of a copy, and its image {} cannot be opened; move the map away to \
             begin a new copy",
            kept.path.display(),
            path.display()
        )
    })?;
    // Any program of whoever asked can leave a link here that leads to a file of the
    // administrator, and a map that would have it written over.
    ensure!(
        have_same_owner(&file, &kept.file)?,
        "refusing to go on with {}: it belongs to another account than its map {}",
        path.display(),
        kept.path.display()
    );
    Ok(file)
}

/// Whether two files belong to the same account.
fn have_same_owner(one: &File, other: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(one.metadata()?.uid() == other.metadata()?.uid())
    }
    // Windows has no way for one account to become another that a link here could abuse.
    #[cfg(not(unix))]
    {
        let _ = (one, other);
        Ok(true)
    }
}

/// Bytes copied per step while hashing.
const COPY_CHUNK_BYTES: usize = 64 * 1024;

/// Fewest digits of a hash that name an artifact: short enough to type, and at
/// 32 bits long enough that two artifacts of one session do not share them by
/// accident. One that is shared is refused, never resolved.
const MIN_HASH_PREFIX_LEN: usize = 8;

/// What an export copied, and what it did not.
#[derive(Clone, Debug, Default)]
pub struct ExportReport {
    /// Artifacts copied and verified.
    pub copied: usize,
    /// Previews copied beside them.
    pub previews: usize,
    /// Artifacts the scan recorded and was told not to write. Their bytes are
    /// still on the medium, where the manifest says.
    pub omitted: usize,
    /// Artifacts whose file is not in the session directory.
    pub missing: Vec<String>,
    /// Artifacts whose bytes no longer reproduce the recorded digest.
    pub tampered: Vec<String>,
}

/// Copies the artifacts `filter` chooses from the session in `from` into `to`,
/// with a manifest of exactly what landed there.
///
/// # Errors
///
/// Fails when the manifest cannot be read or names a file outside the session,
/// when a hash names no artifact or several, or when the destination cannot be
/// written or holds results already, those of this session among them.
pub fn export(from: &Path, to: &Path, filter: &Filter) -> anyhow::Result<ExportReport> {
    refuse_writing_onto_results(to)?;
    let manifest = read_manifest(from)?;
    let chosen = select_artifacts(&manifest, filter)?;
    // Before the first copy, so that a refused export leaves nothing behind.
    for record in &chosen {
        let name = record.name.as_ref().filter(|name| !is_file_name(name));
        let preview = record.preview.as_ref();
        let preview = preview.filter(|path| preview_file_name(path).is_none());
        if let Some(outside) = name.or(preview) {
            bail!(
                "the manifest in {} names {outside:?}, which is not a file inside the session: it \
                 is not as the scan wrote it, and nothing was exported",
                from.display()
            );
        }
    }
    let mut folder = Folder::create(to, invoking_user())?;
    let mut exported = ExportReport::default();
    let mut kept = Vec::with_capacity(chosen.len());
    for record in chosen {
        let Some(name) = &record.name else {
            exported.omitted += 1;
            continue;
        };
        let source = from.join(name);
        if !source.is_file() {
            exported.missing.push(name.clone());
            continue;
        }
        let digest = folder
            .write_file(name, |copy| copy_and_hash(&source, copy))
            .with_context(|| format!("cannot copy {}", source.display()))?;
        if digest != record.sha256 {
            // Left there, it would be a file the manifest does not describe.
            folder.remove_file(name);
            exported.tampered.push(name.clone());
            continue;
        }
        // A preview can be made again from the artifact, which is what has to
        // arrive.
        if let Some(path) = &record.preview
            && let Some(name) = preview_file_name(path)
            && let Ok(mut previews) = folder.subfolder(PREVIEW_DIR)
            && previews
                .write_file(name, |copy| copy_and_hash(&from.join(path), copy))
                .is_ok()
        {
            exported.previews += 1;
        }
        exported.copied += 1;
        kept.push(record.clone());
    }

    // What describes the run stays true of a part of it: whoever reads the
    // export still has to know that the scan left eleven thousand artifacts
    // under its floor, and what volumes it found (`A-CONFIDENCE-HONEST`).
    // Fragmentation points and leftovers are places on the medium, and of a lost
    // file nothing is here, so all of these stay with the session.
    Manifest {
        fragmentation: Vec::new(),
        leftovers: None,
        lost_files: Vec::new(),
        artifacts: kept,
        ..manifest
    }
    .write(&mut folder)?;
    Ok(exported)
}

/// Reads the manifest of the session in `dir`.
pub fn read_manifest(dir: &Path) -> anyhow::Result<Manifest> {
    Manifest::read(dir)
        .with_context(|| format!("cannot read the session manifest in {}", dir.display()))
}

/// Whether `name` is the name of a file and not the way to one.
fn is_file_name(name: &str) -> bool {
    Path::new(name).file_name() == Some(OsStr::new(name))
}

/// What the preview at `path` is called, when it is where a scan puts one.
fn preview_file_name(path: &str) -> Option<&str> {
    let name = path.strip_prefix(PREVIEW_DIR)?.strip_prefix('/')?;
    is_file_name(name).then_some(name)
}

/// The artifacts `filter` chooses, in the order of the manifest.
fn select_artifacts<'a>(
    manifest: &'a Manifest,
    filter: &Filter,
) -> anyhow::Result<Vec<&'a ArtifactRecord>> {
    let mut named = HashSet::new();
    for hash in &filter.hashes {
        let hash = hash.to_ascii_lowercase();
        ensure!(
            hash.len() >= MIN_HASH_PREFIX_LEN,
            "{hash} is too short to name an artifact; use at least {MIN_HASH_PREFIX_LEN} hex digits of \
             its SHA-256"
        );
        let matched: Vec<String> = manifest
            .artifacts
            .iter()
            .map(|record| record.sha256.to_string())
            .filter(|digest| digest.starts_with(&hash))
            .collect();
        match matched.as_slice() {
            [] => bail!("no artifact in this session has a hash starting {hash}"),
            [_] => named.extend(matched),
            several => bail!(
                "{hash} names {} artifacts ({}); use more of the hash",
                several.len(),
                several.join(", ")
            ),
        }
    }
    Ok(manifest
        .artifacts
        .iter()
        .filter(|record| named.is_empty() || named.contains(&record.sha256.to_string()))
        .filter(|record| filter.admits(record))
        .collect())
}

/// Copies the file at `from` into `to`, and returns the SHA-256 of what was
/// copied.
fn copy_and_hash(from: &Path, to: &mut File) -> io::Result<Digest> {
    let mut from = File::open(from)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; COPY_CHUNK_BYTES];
    loop {
        let read = from.read(&mut buf)?;
        if read == 0 {
            return Ok(Digest::new(hasher.finalize().into()));
        }
        hasher.update(&buf[..read]);
        to.write_all(&buf[..read])?;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::Duration;

    use argos_device::acquire::RegionState;
    use argos_device::disks::MountPoint;
    use argos_device::{Lba, SectorRange};
    use argos_engine::finding::Digest;
    use sha2::{Digest as _, Sha256};

    use super::{
        Acquisition, AcquisitionProgress, FinishedAcquisition, Input, MapFile, mount_warning,
    };

    /// Sector size every fixture here is sized in multiples of.
    const SECTOR: usize = 512;

    /// Sectors the fixture medium holds: eight steps of a copy.
    const SECTORS: u64 = 16_384;

    /// A medium whose every sector is distinguishable from every other near it, so a copy that
    /// reorders or drops one cannot compare equal. It ends in zeros, as most disks do.
    fn medium() -> Vec<u8> {
        let mark = |sector| u8::try_from(sector % 251).expect("the modulus fits a byte");
        let mut bytes: Vec<u8> = (0..SECTORS)
            .flat_map(|sector| std::iter::repeat_n(mark(sector), SECTOR))
            .collect();
        let end = bytes.len() - 3 * 1024 * 1024;
        bytes[end..].fill(0);
        bytes
    }

    /// A folder with the image of a medium, `source.img`, and room for `copy.img`.
    fn planted(medium: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = ["source.img", "copy.img"].map(|name| dir.path().join(name));
        let [source, to] = paths;
        fs::write(&source, medium).expect("write the source medium");
        (dir, source, to)
    }

    /// Copies all of `source`, and hears how.
    fn copy(source: &Path, to: &Path) -> (FinishedAcquisition, Vec<AcquisitionProgress>) {
        let mut heard = Vec::new();
        let copy = Acquisition::open(source, to, 1).expect("open both");
        let copied = copy.run(|advance| heard.push(advance), &|| false);
        (copied.expect("nothing refuses to be written"), heard)
    }

    fn sha256(bytes: &[u8]) -> Digest {
        Digest::new(Sha256::digest(bytes).into())
    }

    /// The map that lies beside `image`.
    fn map_of(image: &Path) -> MapFile {
        let map = MapFile::find_beside(image).expect("it reads");
        map.expect("a copy leaves a map")
    }

    #[test]
    fn an_acquisition_tells_its_caller_what_it_passed_and_what_it_recovered() {
        let planted_bytes = medium();
        let (_dir, source, to) = planted(&planted_bytes);
        let copy_of = Acquisition::open(&source, &to, 1).expect("open a healthy image file");
        assert_eq!((copy_of.sectors, copy_of.already_copied), (SECTORS, 0));
        assert!(copy_of.warnings.is_empty(), "{:?}", copy_of.warnings);
        drop(copy_of);

        let (copied, heard) = copy(&source, &to);
        assert!(
            fs::read(&to).expect("the acquired image") == planted_bytes,
            "an acquisition that is not bit-identical is not evidence"
        );
        let last = heard
            .last()
            .expect("the pass over the medium reports itself");
        assert_eq!(
            (last.phase, last.done, last.total),
            ("sweep", SECTORS, SECTORS)
        );
        assert!(heard.iter().all(|advance| advance.done <= advance.total));

        assert_eq!((copied.sectors(), copied.recovered()), (SECTORS, SECTORS));
        assert_eq!(
            (copied.not_attempted(), copied.unreadable().count()),
            (0, 0)
        );
        assert_eq!(copied.digest, Some(sha256(&planted_bytes)));
        assert_eq!(map_of(&to).digest, copied.digest);
    }

    #[test]
    fn what_a_medium_refuses_is_zeros_in_its_copy_and_named_in_its_map() {
        let mut bytes = medium();
        let (_dir, source, to) = planted(&bytes);
        // The image of a medium of which another copy did not get two runs refuses them too.
        let holes = "0 + 1\n 0 0x100000 +\n 0x100000 0x600 -\n 0x100600 0x3FFA00 +\n \
                     0x500000 0x300000 ?";
        let text = format!("# Mapfile. Created by GNU ddrescue version 1.30\n{holes}");
        fs::write(source.with_extension("map"), text).expect("write the map");

        let (copied, heard) = copy(&source, &to);
        let run = |start, sectors| SectorRange::new(Lba::new(start), sectors);
        let unreadable: Vec<_> = copied.unreadable().collect();
        assert_eq!(unreadable, [run(2_048, 3), run(10_240, 6_144)]);
        assert_eq!(copied.recovered(), SECTORS - 3 - 6_144);
        assert_eq!(copied.not_attempted(), 0);

        bytes[0x10_0000..0x10_0600].fill(0);
        bytes[0x50_0000..].fill(0);
        assert!(
            fs::read(&to).expect("the copy") == bytes,
            "only what was read, and in its place"
        );
        assert_eq!(copied.digest, Some(sha256(&bytes)));
        // Everything was tried once more, and what did not come in order was read back.
        for part in ["sweep", "refine", "retry", "checksum"] {
            let ended = |advance: &&AcquisitionProgress| {
                advance.phase == part && advance.done == advance.total
            };
            assert!(
                part == "sweep" || heard.iter().any(|advance| ended(&advance)),
                "{part}"
            );
        }
    }

    #[test]
    fn a_copy_that_was_stopped_goes_on_and_one_that_is_over_stays_as_it_is() {
        let bytes = medium();
        let (_dir, source, to) = planted(&bytes);
        let mut copied = 0;
        for steps in [0, 1, 2] {
            let stopping = Acquisition::open(&source, &to, 1).expect("open both");
            assert_eq!(stopping.already_copied, copied, "after {steps} steps more");
            let asked = Cell::new(0);
            let stopped = stopping.run(|_| {}, &|| asked.replace(asked.get() + 1) == steps);
            let stopped = stopped.expect("a stop is no failure");
            copied += steps * 2_048;
            assert_eq!(stopped.recovered(), copied);
            assert_eq!(stopped.not_attempted(), SECTORS - copied);
            assert_eq!((stopped.unreadable().count(), stopped.digest), (0, None));
        }
        let (over, _) = copy(&source, &to);
        assert!(fs::read(&to).expect("the copy") == bytes, "in three parts");
        assert_eq!(over.digest, Some(sha256(&bytes)));

        let (again, heard) = copy(&source, &to);
        assert_eq!((again.digest, again.recovered()), (over.digest, SECTORS));
        assert_eq!(heard, [], "there was nothing left to do");
    }

    #[test]
    fn the_map_of_a_copy_that_goes_on_is_true_of_what_the_image_has_by_then() {
        let bytes = medium();
        let (_dir, source, to) = planted(&bytes);
        let mut copy_of = Acquisition::open(&source, &to, 0).expect("open both");
        copy_of.save_interval = Duration::ZERO;
        let seen = Cell::new(0);
        let look = || {
            // What a power cut at this moment would leave.
            let MapFile { map, digest, .. } = map_of(&to);
            assert_eq!(digest, None);
            let held = fs::read(&to).expect("the image");
            for (run, _) in map.runs().filter(|(_, state)| *state == RegionState::Read) {
                let range = usize::try_from(run.start).expect("small")
                    ..usize::try_from(run.end).expect("small");
                assert!(
                    held[range.clone()] == bytes[range],
                    "{run:?} is not in the image"
                );
            }
            seen.set(seen.get().max(map.bytes_in(RegionState::Read)));
            // Time for the other thread to write the next one.
            thread::sleep(Duration::from_millis(20));
            false
        };
        copy_of
            .run(|_| {}, &look)
            .expect("nothing refuses to be written");
        assert!(seen.get() > 0, "no map was written before the end");
    }

    #[test]
    fn nothing_is_written_over_what_is_not_a_copy_of_this_medium() {
        let bytes = medium();
        let (dir, source, to) = planted(&bytes);
        let refusal = || {
            let refused = Acquisition::open(&source, &to, 0);
            format!("{:#}", refused.err().expect("it must be refused"))
        };
        let map_path = dir.path().join("copy.img.map");

        // The earlier image may be the only copy of a medium that no longer reads.
        fs::write(&to, b"an earlier acquisition").expect("write an image");
        assert!(
            refusal().contains("must not already exist"),
            "{}",
            refusal()
        );
        // A map says that it goes on, and has more as read than there is.
        let whole = format!("# Mapfile.\n 0 + 1\n 0 {} +\n", bytes.len());
        fs::write(&map_path, &whole).expect("write a map");
        assert!(refusal().contains("ends before"), "{}", refusal());
        assert_eq!(fs::read(&to).expect("the image"), b"an earlier acquisition");

        // The image of another medium of the same size.
        let other: Vec<u8> = bytes.iter().map(|byte| byte ^ 0x5A).collect();
        fs::write(&to, &other).expect("write an image");
        assert!(refusal().contains("another one"), "{}", refusal());
        assert!(
            fs::read(&to).expect("the image") == other,
            "it was written to"
        );
        assert_eq!(fs::read_to_string(&map_path).expect("the map"), whole);

        // The map of a copy that is gone, and something that has only the name of a map.
        fs::remove_file(&to).expect("remove the image");
        assert!(refusal().contains("cannot be opened"), "{}", refusal());
        fs::write(&map_path, "a chart of the sea").expect("write a file");
        assert!(refusal().contains("something else"), "{}", refusal());
        assert!(!to.exists(), "a refused copy must leave no image behind");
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

    #[test]
    fn a_map_is_known_by_how_it_begins_and_found_under_either_name() {
        const MAP: &str = "# Mapfile. Created by GNU ddrescue version 1.30\n0 + 1\n0 512 +\n";
        let dir = tempfile::tempdir().expect("temp dir");
        let at = |name: &str| dir.path().join(name);
        let write = |name: &str, text: &str| fs::write(at(name), text).expect("write a file");
        let found = || {
            let map = MapFile::find_beside(&at("hd.img")).expect("no map is damaged");
            map.map(|map| map.path)
        };
        write("hd.img", "");
        assert_eq!(found(), None);
        write("hd.img.map", "a chart of the sea");
        write("hd.map", MAP);
        assert_eq!(found(), Some(at("hd.map")));
        write("hd.img.map", &MAP.replace("Mapfile", "Rescue Logfile"));
        assert_eq!(found(), Some(at("hd.img.map")));

        // One that begins as a map and does not go on as one is not passed over in silence, or
        // the zeros of the image would pass for data.
        write(
            "hd.img.map",
            "# Mapfile. Created by GNU ddrescue version 1.30\n0 + 1\n0 5",
        );
        assert!(MapFile::find_beside(&at("hd.img")).is_err());
        assert!(Input::resolve(&at("hd.img"), None).is_err());
        // Any file can be named, however it begins.
        write("saved", "0 + 1\n0 512 +\n");
        Input::resolve(&at("hd.img"), Some(&at("saved"))).expect("a map with another beginning");
        // To a disk a map says nothing. Its name is enough to refuse it.
        let disk = Path::new(r"\\.\PhysicalDrive0");
        assert!(Input::resolve(disk, Some(&at("saved"))).is_err());
    }
}
