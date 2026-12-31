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
use argos_engine::fs::{Origin, Volume};
use argos_engine::store::{
    self, ArtifactRecord, Coverage, Folder, Manifest, Owner, PREVIEW_DIR, Store, StoreError,
};
use argos_engine::triage::{self, Evidence, Standing};
use argos_engine::{
    Medium, ProgressSink, ScanConfig, ScanError, ScanEvent, ScanReport, ScanSession, Unit,
};
use sha2::{Digest as _, Sha256};

use crate::{Filter, lock_ignoring_poison};

const MIN_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const MAP_SAVE_INTERVAL: Duration = Duration::from_secs(30);
const LOG_PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
pub const DEFAULT_RETRIES: u32 = 3;
const MAP_HEADINGS: [&str; 2] = ["# Mapfile.", "# Rescue Logfile."];
const DIGEST_COMMENT: &str = "# SHA-256 of the image: ";
const MAX_MAP_BYTES: u64 = 64 * 1024 * 1024;
const DIGEST_CHUNK_BYTES: usize = 1024 * 1024;
const COPY_CHUNK_BYTES: usize = 64 * 1024;
const MIN_HASH_PREFIX_LEN: usize = 8;

#[derive(Debug)]
pub struct ScanRequest {
    pub source: PathBuf,
    pub map: Option<PathBuf>,
    pub out: PathBuf,
    pub config: ScanConfig,
    pub resume_from: Option<Manifest>,
}

pub fn reassembly_budget(seconds: u64) -> Option<Duration> {
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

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

pub struct Scan {
    pub session: ScanSession,
    pub description: String,
    pub workers: NonZeroUsize,
    pub warnings: Vec<String>,
    medium: Medium<Source>,
    store: Store,
    log: ScanLog,
    resume_from: Option<Manifest>,
}

#[derive(Debug)]
pub struct FinishedScan {
    pub outcome: Result<ScanReport, ScanError>,
    pub manifest_path: PathBuf,
}

impl Scan {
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
        let log = ScanLog::create(&mut folder)?;
        if let Some(refusal) = folder.refusal() {
            warnings.insert(0, ownership_warning(&out, refusal));
        }
        log.write_field("source", format_args!("{description}, {workers} workers"));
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
        let manifest_path = write_manifest(store, outcome.as_ref().ok(), &description, progress)?;
        match &outcome {
            Ok(report) => log.record_summary(report),
            Err(error) => log.write_line(format_args!("scan failed: {error}")),
        }
        Ok(FinishedScan {
            outcome,
            manifest_path,
        })
    }
}

fn write_manifest(
    store: Store,
    report: Option<&ScanReport>,
    description: &str,
    progress: &dyn ProgressSink,
) -> anyhow::Result<PathBuf> {
    let findings = store.records().len() as u64;
    progress.emit(ScanEvent::StageStarted {
        stage: Stage::Manifest,
        unit: Unit::Steps,
        total: 1,
    });
    let written = store
        .finish(env!("CARGO_PKG_VERSION"), description, report)
        .context("cannot write manifest")?;
    progress.emit(ScanEvent::StageProgress {
        stage: Stage::Manifest,
        unit: Unit::Steps,
        done: 1,
        total: 1,
    });
    progress.emit(ScanEvent::StageFinished {
        stage: Stage::Manifest,
        findings,
    });
    Ok(written)
}

struct ScanLog {
    file: File,
    started_at: Instant,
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

    fn write_line(&self, text: impl Display) {
        let elapsed = self.started_at.elapsed().as_secs_f64();
        let _ = (&self.file).write_all(format!("[{elapsed:9.3}s] {text}\n").as_bytes());
    }

    fn write_field(&self, label: &str, text: impl Display) {
        self.write_line(format_args!("{label:<15}{text}"));
    }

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
            ScanEvent::RegionUnreadable { .. } | ScanEvent::ArtifactStored { .. } => {}
        }
    }

    fn record_summary(&self, report: &ScanReport) {
        let coverage = &report.coverage;
        self.write_field("state", report.state);
        self.write_field("swept", format_args!("{} bytes", coverage.bytes_swept));
        self.write_field(
            "findings",
            format_args!(
                "{} artifacts, {} rejected, {} duplicates, {} unrecoverable",
                report.artifacts,
                report.rejected_candidates,
                coverage.duplicates,
                coverage.unrecoverable
            ),
        );
        self.record_reassembly(coverage);
        self.write_field(
            "unreadable",
            format_args!(
                "{} regions, {} findings run into one",
                report.unreadable.len(),
                coverage.dropped_unreadable
            ),
        );
        self.write_field(
            "not written",
            format_args!(
                "{} under the size floor, {} partial prefixes reported, {} photographs rebuilt \
                 around a gap, {} pieces shown with the header of another, {} fragmented \
                 candidates skipped as too small and {} because it is known whose they are",
                coverage.omitted_assets,
                coverage.partial_prefixes,
                coverage.rebuilt,
                coverage.grafted,
                coverage.reassembly_skipped_small,
                coverage.reassembly_skipped_known
            ),
        );
        self.record_file_systems(&report.volumes, coverage);
        for name in &coverage.ceilings {
            self.write_field(
                "ceiling",
                format_args!("{name} reached; the run looked at less than it set out to"),
            );
        }
        self.write_line("scan ended");
    }

    fn record_reassembly(&self, coverage: &Coverage) {
        const MIB: u64 = 1024 * 1024;
        let cost = coverage.reassembly_cost;
        self.write_field(
            "reassembly",
            format_args!(
                "{} recovered of {} attempted",
                coverage.reassembled, coverage.reassembly_attempted
            ),
        );
        self.write_field(
            "search cost",
            format_args!(
                "{} hypotheses over {} MiB, {} path decodes over {} MiB, {} exact over {} MiB",
                cost.hypotheses,
                cost.probe_bytes / MIB,
                cost.path_decodes,
                cost.path_bytes / MIB,
                cost.exact_decodes,
                cost.exact_bytes / MIB,
            ),
        );
    }

    fn record_file_systems(&self, volumes: &[Volume], coverage: &Coverage) {
        let census = coverage.residue_census;
        self.write_field(
            "volumes",
            format_args!(
                "{} located, {} left by earlier formats",
                volumes.len(),
                count_residual(volumes)
            ),
        );
        self.write_field(
            "residue",
            format_args!(
                "{} orphaned metadata regions could not be tied to a volume, {} were",
                coverage.unattributed_residue, coverage.attributed_residue
            ),
        );
        self.write_field(
            "records",
            format_args!(
                "{} read, {} intact, {} in use, {} resident, {} with a run list, {} named an image",
                census.seen,
                census.valid,
                census.in_use,
                census.resident,
                census.non_resident,
                census.image_named
            ),
        );
        self.write_field(
            "runs",
            format_args!(
                "per run list, bucketed 1/2/3/4/5-8/9-16/17-64/65+: {:?}",
                census.runs
            ),
        );
        self.write_field(
            "unconfirmed",
            format_args!(
                "{} files with the name of an image are not where metadata says they were",
                coverage.metadata_unconfirmed
            ),
        );
    }
}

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

pub struct Acquisition {
    pub sectors: u64,
    pub already_copied: u64,
    pub warnings: Vec<String>,
    sector_bytes: u64,
    passes: CopyPasses,
    image: DiskImage,
    map_writer: MapWriter,
    digest: Option<Digest>,
    save_interval: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcquisitionProgress {
    pub phase: &'static str,
    pub done: u64,
    pub total: u64,
}

impl From<CopyProgress> for AcquisitionProgress {
    fn from(progress: CopyProgress) -> Self {
        let (phase, done, total) = match progress {
            CopyProgress::Swept { done, total } => ("sweep", done, total),
            CopyProgress::Refined { done, total } => ("refine", done, total),
            CopyProgress::Retried { done, total } => ("retry", done, total),
        };
        Self { phase, done, total }
    }
}

pub struct FinishedAcquisition {
    pub map: CopyMap,
    pub map_path: PathBuf,
    pub digest: Option<Digest>,
    sector_bytes: u64,
}

impl FinishedAcquisition {
    pub fn sectors(&self) -> u64 {
        self.map.size() / self.sector_bytes
    }

    pub fn recovered(&self) -> u64 {
        self.map.bytes_in(RegionState::Read) / self.sector_bytes
    }

    pub fn not_attempted(&self) -> u64 {
        self.map.unresolved_bytes() / self.sector_bytes
    }

    pub fn unreadable(&self) -> impl Iterator<Item = SectorRange> {
        self.map
            .runs()
            .filter(|(_, state)| *state == RegionState::Bad)
            .map(|(run, _)| {
                let start = Lba::new(run.start / self.sector_bytes);
                SectorRange::new(start, (run.end - run.start) / self.sector_bytes)
            })
    }
}

enum CopyEnd {
    Complete,
    Stopped,
    MediumLost,
}

impl Acquisition {
    pub fn open(source: &Path, to: &Path, retries: u32) -> anyhow::Result<Self> {
        refuse_writing_onto_source(source, to)?;
        let input = Input::resolve(source, None)?;
        let medium = input.open()?;
        let mut warnings = medium_warnings(&input, &medium);
        let geometry = medium.geometry();
        let sector_bytes = u64::from(geometry.sector_size().get());

        let (image, earlier) = DiskImage::open(to)?;
        let is_new = earlier.is_none();
        let digest = earlier.as_ref().and_then(|earlier| earlier.digest);
        let passes = match earlier {
            None => CopyPasses::new(medium, CopyMap::new(geometry.capacity_bytes()), retries),
            Some(earlier) => resume_copy(medium, earlier, &image, retries)
                .with_context(|| format!("refusing to go on with {}", image.path.display()))?,
        };
        if let Err(refusal) = image.transfer_ownership() {
            warnings.push(ownership_warning(&image.path, &refusal));
        }
        let map_writer = image.map_writer()?;
        if let Err(error) = map_writer.write(passes.map(), None) {
            if is_new {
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
            map_writer,
            digest,
            save_interval: MAP_SAVE_INTERVAL,
        })
    }

    pub fn run(
        mut self,
        report: impl FnMut(AcquisitionProgress),
        cancelled: &dyn Fn() -> bool,
    ) -> anyhow::Result<FinishedAcquisition> {
        let mut report = limit_rate(report);
        let read_before = self.passes.map().bytes_in(RegionState::Read);
        let ended = self.read_remaining(&mut report, cancelled);

        let map = self.passes.map().clone();
        let has_read_more = map.bytes_in(RegionState::Read) != read_before;
        let mut digest = self.digest.filter(|_| !has_read_more);
        let saved = self.save(&map, digest);
        let ended = ended.with_context(|| self.write_failure())?;
        saved.with_context(|| self.write_failure())?;

        match ended {
            CopyEnd::Complete if digest.is_none() => {
                digest = self.hash_image(&map, &mut report, cancelled)?;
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

    fn read_remaining(
        &mut self,
        report: &mut dyn FnMut(AcquisitionProgress),
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<CopyEnd> {
        let passes = &mut self.passes;
        let image = &mut self.image;
        let map_writer = &self.map_writer;
        let save_interval = self.save_interval;
        thread::scope(|scope| {
            let (map_sender, maps) = mpsc::sync_channel::<CopyMap>(0);
            let saving =
                scope.spawn(move || maps.iter().try_for_each(|map| map_writer.write(&map, None)));
            let mut last_save = Instant::now();
            let ended = loop {
                if cancelled() {
                    break CopyEnd::Stopped;
                }
                match passes.step(image)? {
                    CopyStep::Attempted(progress) => report(progress.into()),
                    CopyStep::Finished => break CopyEnd::Complete,
                    CopyStep::MediumLost => break CopyEnd::MediumLost,
                }
                if last_save.elapsed() >= save_interval {
                    last_save = Instant::now();
                    image.extend_to(0)?;
                    let sent = map_sender.try_send(passes.map().clone());
                    if matches!(sent, Err(TrySendError::Disconnected(_))) {
                        break CopyEnd::Stopped;
                    }
                }
            };
            drop(map_sender);
            let saved = saving.join().expect("to write a file does not panic");
            saved.map(|()| ended)
        })
    }

    fn save(&mut self, map: &CopyMap, digest: Option<Digest>) -> io::Result<()> {
        let is_over = map.unresolved_bytes() == 0;
        self.image.extend_to(if is_over { map.size() } else { 0 })?;
        self.map_writer.write(map, digest)
    }

    fn hash_image(
        &mut self,
        map: &CopyMap,
        report: &mut dyn FnMut(AcquisitionProgress),
        cancelled: &dyn Fn() -> bool,
    ) -> anyhow::Result<Option<Digest>> {
        let total = map.size() / self.sector_bytes;
        let digest = self
            .image
            .compute_digest(|hashed_bytes| {
                report(AcquisitionProgress {
                    phase: "checksum",
                    done: hashed_bytes / self.sector_bytes,
                    total,
                });
                !cancelled()
            })
            .with_context(|| format!("cannot read the image {} back", self.image.path.display()))?;
        self.map_writer
            .write(map, digest)
            .with_context(|| self.write_failure())?;
        Ok(digest)
    }

    fn write_failure(&self) -> String {
        format!("cannot write {} and its map", self.image.path.display())
    }
}

fn resume_copy(
    medium: Source,
    earlier: MapFile,
    image: &DiskImage,
    retries: u32,
) -> anyhow::Result<CopyPasses> {
    let geometry = medium.geometry();
    let sector_bytes = u64::from(geometry.sector_size().get());
    let map = earlier
        .map
        .resized(geometry.capacity_bytes())
        .context("it has more of its medium than this one holds")?;
    ensure!(
        map.min_image_len() <= image.file_len,
        "it ends before something that {} has as read",
        earlier.path.display()
    );
    let has_whole_sectors = map
        .runs()
        .all(|(run, _)| run.start.is_multiple_of(sector_bytes));
    ensure!(
        has_whole_sectors,
        "{} does not count in the sectors of this medium, of {sector_bytes} bytes",
        earlier.path.display()
    );
    let mut passes = CopyPasses::new(medium, map, retries);
    let is_same_medium = passes
        .matches_image(&mut &image.file)
        .context("it cannot be read")?;
    ensure!(
        is_same_medium,
        "the medium does not give what the image has of it: it is another one, or it no longer \
         reads"
    );
    Ok(passes)
}

fn limit_rate(mut report: impl FnMut(AcquisitionProgress)) -> impl FnMut(AcquisitionProgress) {
    let mut last_report: Option<Instant> = None;
    move |progress| {
        let is_due = last_report.is_none_or(|at| at.elapsed() >= MIN_PROGRESS_INTERVAL);
        if is_due || progress.done == progress.total {
            last_report = Some(Instant::now());
            report(progress);
        }
    }
}

struct Input {
    path: PathBuf,
    map: Option<MapFile>,
}

impl Input {
    fn resolve(path: &Path, map: Option<&Path>) -> anyhow::Result<Self> {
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

    fn open(&self) -> anyhow::Result<Source> {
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

struct MapFile {
    path: PathBuf,
    map: CopyMap,
    digest: Option<Digest>,
    file: File,
}

impl MapFile {
    fn find_beside(image: &Path) -> anyhow::Result<Option<Self>> {
        for path in [default_map_path(image), image.with_extension("map")] {
            if path.is_file() && begins_as_map(&path)? {
                return Self::read(&path).map(Some);
            }
        }
        Ok(None)
    }

    fn read(path: &Path) -> anyhow::Result<Self> {
        let read_failure = || format!("cannot read {}", path.display());
        let file = File::open(path).with_context(read_failure)?;
        let mut bytes = Vec::new();
        (&file)
            .take(MAX_MAP_BYTES + 1)
            .read_to_end(&mut bytes)
            .with_context(read_failure)?;
        ensure!(
            bytes.len() as u64 <= MAX_MAP_BYTES,
            "{} is too large to be the map of a copy",
            path.display()
        );
        let text = String::from_utf8_lossy(&bytes);
        let map = text
            .parse()
            .with_context(|| format!("cannot use {}", path.display()))?;
        let digest = text
            .lines()
            .find_map(|line| line.strip_prefix(DIGEST_COMMENT))
            .and_then(|hex| serde_json::from_value(hex.trim().into()).ok());
        Ok(Self {
            path: path.to_path_buf(),
            map,
            digest,
            file,
        })
    }
}

fn begins_as_map(path: &Path) -> anyhow::Result<bool> {
    let longest_heading = MAP_HEADINGS.map(str::len).into_iter().max().unwrap_or(0);
    let mut beginning = Vec::new();
    File::open(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .take(longest_heading as u64)
        .read_to_end(&mut beginning)?;
    Ok(MAP_HEADINGS
        .iter()
        .any(|heading| beginning.starts_with(heading.as_bytes())))
}

fn default_map_path(image: &Path) -> PathBuf {
    with_suffix(image, ".map")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn resolve_link(path: &Path) -> PathBuf {
    if path.is_symlink()
        && let Ok(target) = fs::canonicalize(path)
    {
        return target;
    }
    path.to_path_buf()
}

struct DiskImage {
    path: PathBuf,
    map_path: PathBuf,
    file: File,
    owner: Option<Owner>,
    position: u64,
    file_len: u64,
    content_len: u64,
    hasher: Sha256,
    hashed_len: u64,
}

impl DiskImage {
    fn open(path: &Path) -> anyhow::Result<(Self, Option<MapFile>)> {
        if fs::metadata(path).is_ok_and(|found| !found.is_file()) {
            bail!(
                "refusing to acquire into {}: an image is written to an ordinary file, and \
                 writing to a device would overwrite it",
                path.display()
            );
        }
        let path = resolve_link(path);
        let earlier = MapFile::find_beside(&path)?;
        let (file, map_path) = if let Some(earlier) = &earlier {
            (reopen_image(&path, earlier)?, earlier.path.clone())
        } else {
            let map_path = default_map_path(&path);
            (create_image(&path, &map_path)?, map_path)
        };
        let file_len = file.metadata()?.len();
        let image = Self {
            path,
            map_path,
            file,
            owner: invoking_user(),
            position: 0,
            file_len,
            content_len: file_len,
            hasher: Sha256::new(),
            hashed_len: 0,
        };
        Ok((image, earlier))
    }

    fn transfer_ownership(&self) -> io::Result<()> {
        self.owner
            .map_or(Ok(()), |owner| owner.take_ownership(&self.file))
    }

    fn map_writer(&self) -> io::Result<MapWriter> {
        Ok(MapWriter {
            image_file: self.file.try_clone()?,
            map_path: self.map_path.clone(),
            owner: self.owner,
        })
    }

    fn extend_to(&mut self, min_len: u64) -> io::Result<()> {
        self.content_len = self.content_len.max(min_len);
        if self.file_len < self.content_len {
            self.file.set_len(self.content_len)?;
            self.file_len = self.content_len;
        }
        Ok(())
    }

    fn compute_digest(
        &mut self,
        mut may_continue: impl FnMut(u64) -> bool,
    ) -> io::Result<Option<Digest>> {
        let mut buffer = vec![0; DIGEST_CHUNK_BYTES];
        self.file.seek(SeekFrom::Start(self.hashed_len))?;
        while self.hashed_len < self.file_len {
            let left = usize::try_from(self.file_len - self.hashed_len).unwrap_or(usize::MAX);
            let chunk = &mut buffer[..left.min(DIGEST_CHUNK_BYTES)];
            self.file.read_exact(chunk)?;
            self.hasher.update(&chunk);
            self.hashed_len += chunk.len() as u64;
            if !may_continue(self.hashed_len) {
                return Ok(None);
            }
        }
        Ok(Some(Digest::new(self.hasher.finalize_reset().into())))
    }
}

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

fn create_image(path: &Path, map_path: &Path) -> anyhow::Result<File> {
    ensure!(
        fs::symlink_metadata(map_path).is_err(),
        "refusing to write the map of the copy over {}, which is something else",
        map_path.display()
    );
    File::create_new(path).with_context(|| {
        format!(
            "cannot create the image {} (it must not already exist, unless a copy left it there \
             with its map {})",
            path.display(),
            map_path.display()
        )
    })
}

fn reopen_image(path: &Path, map: &MapFile) -> anyhow::Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| {
            format!(
                "{} is the map of a copy, and its image {} cannot be opened; move the map away \
                 to begin a new copy",
                map.path.display(),
                path.display()
            )
        })?;
    ensure!(
        have_same_owner(&file, &map.file)?,
        "refusing to go on with {}: it belongs to another account than its map {}",
        path.display(),
        map.path.display()
    );
    Ok(file)
}

#[cfg_attr(
    not(unix),
    expect(clippy::unnecessary_wraps, reason = "Only Unix asks who owns a file.")
)]
fn have_same_owner(one: &File, other: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(one.metadata()?.uid() == other.metadata()?.uid())
    }
    #[cfg(not(unix))]
    {
        let _ = (one, other);
        Ok(true)
    }
}

struct MapWriter {
    image_file: File,
    map_path: PathBuf,
    owner: Option<Owner>,
}

impl MapWriter {
    fn write(&self, map: &CopyMap, digest: Option<Digest>) -> io::Result<()> {
        self.image_file.sync_data()?;
        let part = with_suffix(&self.map_path, ".part");
        if let Err(error) = fs::remove_file(&part)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
        let mut file = File::create_new(&part)?;
        if let Some(owner) = self.owner {
            let _ = owner.take_ownership(&file);
        }
        let heading = MAP_HEADINGS[0];
        let version = env!("CARGO_PKG_VERSION");
        let digest =
            digest.map_or_else(String::new, |digest| format!("{DIGEST_COMMENT}{digest}\n"));
        file.write_all(format!("{heading} Created by Argos {version}\n{digest}{map}").as_bytes())?;
        file.sync_all()?;
        fs::rename(&part, &self.map_path)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExportReport {
    pub copied: usize,
    pub previews: usize,
    pub omitted: usize,
    pub missing: Vec<String>,
    pub tampered: Vec<String>,
}

pub fn export(
    session: &Path,
    to: &Path,
    hashes: &[String],
    filter: &Filter,
) -> anyhow::Result<ExportReport> {
    refuse_writing_onto_results(to)?;
    let manifest = read_manifest(session)?;
    let selected = select_artifacts(&manifest, hashes, filter)?;
    refuse_names_outside_session(session, &selected)?;

    let mut folder = Folder::create(to, invoking_user())?;
    let mut report = ExportReport::default();
    let mut exported = Vec::with_capacity(selected.len());
    for record in selected {
        if export_artifact(session, record, &mut folder, &mut report)? {
            exported.push(record.clone());
        }
    }

    Manifest {
        fragmentation: Vec::new(),
        leftovers: None,
        lost_files: Vec::new(),
        artifacts: exported,
        ..manifest
    }
    .write(&mut folder)?;
    Ok(report)
}

fn export_artifact(
    session: &Path,
    record: &ArtifactRecord,
    folder: &mut Folder,
    report: &mut ExportReport,
) -> anyhow::Result<bool> {
    let Some(name) = &record.name else {
        report.omitted += 1;
        return Ok(false);
    };
    let stored = session.join(name);
    if !stored.is_file() {
        report.missing.push(name.clone());
        return Ok(false);
    }
    let digest = folder
        .write_file(name, |copy| copy_and_hash(&stored, copy))
        .with_context(|| format!("cannot copy {}", stored.display()))?;
    if digest != record.sha256 {
        folder.remove_file(name);
        report.tampered.push(name.clone());
        return Ok(false);
    }
    if let Some(path) = &record.preview
        && let Some(name) = preview_file_name(path)
        && let Ok(mut previews) = folder.subfolder(PREVIEW_DIR)
        && previews
            .write_file(name, |copy| copy_and_hash(&session.join(path), copy))
            .is_ok()
    {
        report.previews += 1;
    }
    report.copied += 1;
    Ok(true)
}

fn refuse_names_outside_session(session: &Path, records: &[&ArtifactRecord]) -> anyhow::Result<()> {
    let outside = records.iter().find_map(|record| {
        let name = record.name.as_ref().filter(|name| !is_file_name(name));
        let preview = record.preview.as_ref();
        name.or(preview.filter(|path| preview_file_name(path).is_none()))
    });
    if let Some(outside) = outside {
        bail!(
            "the manifest in {} names {outside:?}, which is not a file inside the session: it is \
             not as the scan wrote it, and nothing was exported",
            session.display()
        );
    }
    Ok(())
}

fn select_artifacts<'a>(
    manifest: &'a Manifest,
    hashes: &[String],
    filter: &Filter,
) -> anyhow::Result<Vec<&'a ArtifactRecord>> {
    let mut selected = HashSet::new();
    for prefix in hashes {
        let prefix = prefix.to_ascii_lowercase();
        ensure!(
            prefix.len() >= MIN_HASH_PREFIX_LEN,
            "{prefix} is too short to name an artifact; use at least {MIN_HASH_PREFIX_LEN} hex \
             digits of its SHA-256"
        );
        let matches: Vec<String> = manifest
            .artifacts
            .iter()
            .map(|record| record.sha256.to_string())
            .filter(|digest| digest.starts_with(&prefix))
            .collect();
        match matches.as_slice() {
            [] => bail!("no artifact in this session has a hash starting {prefix}"),
            [_] => selected.extend(matches),
            several => bail!(
                "{prefix} names {} artifacts ({}); use more of the hash",
                several.len(),
                several.join(", ")
            ),
        }
    }
    Ok(manifest
        .artifacts
        .iter()
        .filter(|record| selected.is_empty() || selected.contains(&record.sha256.to_string()))
        .filter(|record| filter.matches(record))
        .collect())
}

fn is_file_name(name: &str) -> bool {
    Path::new(name).file_name() == Some(OsStr::new(name))
}

fn preview_file_name(path: &str) -> Option<&str> {
    let name = path.strip_prefix(PREVIEW_DIR)?.strip_prefix('/')?;
    is_file_name(name).then_some(name)
}

fn copy_and_hash(from: &Path, to: &mut File) -> io::Result<Digest> {
    let mut from = File::open(from)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; COPY_CHUNK_BYTES];
    loop {
        let read = from.read(&mut buffer)?;
        if read == 0 {
            return Ok(Digest::new(hasher.finalize().into()));
        }
        hasher.update(&buffer[..read]);
        to.write_all(&buffer[..read])?;
    }
}

pub fn read_manifest(dir: &Path) -> anyhow::Result<Manifest> {
    Manifest::read(dir)
        .with_context(|| format!("cannot read the session manifest in {}", dir.display()))
}

pub fn standing_of(record: &ArtifactRecord) -> Standing {
    record.standing.unwrap_or_else(|| {
        triage::standing(&Evidence {
            pixels: record
                .width
                .or(record.declared_width)
                .zip(record.height.or(record.declared_height)),
            camera_named: record.camera_make.is_some() || record.camera_model.is_some(),
            dated: record.taken.is_some(),
            same_size_neighbours: record.same_size_neighbours,
        })
    })
}

pub fn long_side(record: &ArtifactRecord) -> u32 {
    [
        record.width,
        record.height,
        record.declared_width,
        record.declared_height,
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(0)
}

pub fn count_residual(volumes: &[Volume]) -> usize {
    volumes
        .iter()
        .filter(|volume| volume.origin == Origin::Residual)
        .count()
}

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
        Err(_) if is_device => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("cannot resolve source path {}", source.display()));
        }
    }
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

fn refuse_writing_onto_results(out: &Path) -> anyhow::Result<()> {
    let has_results =
        store::holds_results(out).with_context(|| format!("cannot read {}", out.display()))?;
    ensure!(
        !has_results,
        "refusing to write into {}: it holds the results of an earlier run, and this one would \
         write over them. Choose a new or an empty folder",
        out.display()
    );
    Ok(())
}

fn invoking_user() -> Option<Owner> {
    let id = |name| std::env::var(name).ok()?.parse().ok();
    [
        ("ARGOS_INVOKER_UID", "ARGOS_INVOKER_GID"),
        ("SUDO_UID", "SUDO_GID"),
    ]
    .into_iter()
    .find_map(|(user, group)| Some(Owner::new(id(user)?, id(group))))
    .or_else(|| Some(Owner::new(id("PKEXEC_UID")?, None)))
}

fn ownership_warning(path: &Path, refusal: &io::Error) -> String {
    format!(
        "what is written will belong to the administrator account rather than to you, because the \
         destination does not allow changing ownership ({refusal}); copy it elsewhere or take \
         ownership of {} afterwards",
        path.display()
    )
}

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

    const SECTOR: usize = 512;

    const SECTORS: u64 = 16_384;

    fn medium() -> Vec<u8> {
        let mark = |sector| u8::try_from(sector % 251).expect("the modulus fits a byte");
        let mut bytes: Vec<u8> = (0..SECTORS)
            .flat_map(|sector| std::iter::repeat_n(mark(sector), SECTOR))
            .collect();
        let blank_from = bytes.len() - 3 * 1024 * 1024;
        bytes[blank_from..].fill(0);
        bytes
    }

    fn planted(medium: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let [source, to] = ["source.img", "copy.img"].map(|name| dir.path().join(name));
        fs::write(&source, medium).expect("write the source medium");
        (dir, source, to)
    }

    fn copy(source: &Path, to: &Path) -> (FinishedAcquisition, Vec<AcquisitionProgress>) {
        let mut progress = Vec::new();
        let copied = Acquisition::open(source, to, 1)
            .expect("open both")
            .run(|advance| progress.push(advance), &|| false)
            .expect("nothing refuses to be written");
        (copied, progress)
    }

    fn sha256(bytes: &[u8]) -> Digest {
        Digest::new(Sha256::digest(bytes).into())
    }

    fn map_of(image: &Path) -> MapFile {
        MapFile::find_beside(image)
            .expect("it reads")
            .expect("a copy leaves a map")
    }

    #[test]
    fn an_acquisition_reports_what_it_passed_and_what_it_recovered() {
        let bytes = medium();
        let (_dir, source, to) = planted(&bytes);
        let opened = Acquisition::open(&source, &to, 1).expect("open a healthy image file");
        assert_eq!((opened.sectors, opened.already_copied), (SECTORS, 0));
        assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
        drop(opened);

        let (copied, progress) = copy(&source, &to);
        assert!(
            fs::read(&to).expect("the acquired image") == bytes,
            "an acquisition that is not bit-identical is not evidence"
        );
        let last = progress
            .last()
            .expect("the pass over the medium reports itself");
        assert_eq!(
            (last.phase, last.done, last.total),
            ("sweep", SECTORS, SECTORS)
        );
        assert!(progress.iter().all(|advance| advance.done <= advance.total));

        assert_eq!((copied.sectors(), copied.recovered()), (SECTORS, SECTORS));
        assert_eq!(
            (copied.not_attempted(), copied.unreadable().count()),
            (0, 0)
        );
        assert_eq!(copied.digest, Some(sha256(&bytes)));
        assert_eq!(map_of(&to).digest, copied.digest);
    }

    #[test]
    fn what_a_medium_refuses_is_zeros_in_its_copy_and_named_in_its_map() {
        let mut bytes = medium();
        let (_dir, source, to) = planted(&bytes);
        let map = "# Mapfile. Created by GNU ddrescue version 1.30\n0 + 1\n 0 0x100000 +\n \
                   0x100000 0x600 -\n 0x100600 0x3FFA00 +\n 0x500000 0x300000 ?";
        fs::write(source.with_extension("map"), map).expect("write the map");

        let (copied, progress) = copy(&source, &to);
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
        for phase in ["refine", "retry", "checksum"] {
            assert!(
                progress
                    .iter()
                    .any(|advance| advance.phase == phase && advance.done == advance.total),
                "{phase}"
            );
        }
    }

    #[test]
    fn a_copy_that_was_stopped_goes_on_and_one_that_is_over_stays_as_it_is() {
        let bytes = medium();
        let (_dir, source, to) = planted(&bytes);
        let mut copied = 0;
        for steps in [0, 1, 2] {
            let opened = Acquisition::open(&source, &to, 1).expect("open both");
            assert_eq!(opened.already_copied, copied, "after {steps} steps more");
            let asked = Cell::new(0);
            let stopped = opened
                .run(|_| {}, &|| asked.replace(asked.get() + 1) == steps)
                .expect("a stop is no failure");
            copied += steps * 2_048;
            assert_eq!(stopped.recovered(), copied);
            assert_eq!(stopped.not_attempted(), SECTORS - copied);
            assert_eq!((stopped.unreadable().count(), stopped.digest), (0, None));
        }
        let (finished, _) = copy(&source, &to);
        assert!(fs::read(&to).expect("the copy") == bytes, "in three parts");
        assert_eq!(finished.digest, Some(sha256(&bytes)));

        let (again, progress) = copy(&source, &to);
        assert_eq!(
            (again.digest, again.recovered()),
            (finished.digest, SECTORS)
        );
        assert_eq!(progress, [], "there was nothing left to do");
    }

    #[test]
    fn the_map_of_a_copy_that_goes_on_is_true_of_what_the_image_has_by_then() {
        let bytes = medium();
        let (_dir, source, to) = planted(&bytes);
        let mut acquisition = Acquisition::open(&source, &to, 0).expect("open both");
        acquisition.save_interval = Duration::ZERO;
        let most_mapped = Cell::new(0);
        let compare_map_and_image = || {
            let MapFile { map, digest, .. } = map_of(&to);
            assert_eq!(digest, None);
            let image = fs::read(&to).expect("the image");
            for (run, _) in map.runs().filter(|(_, state)| *state == RegionState::Read) {
                let range = usize::try_from(run.start).expect("small")
                    ..usize::try_from(run.end).expect("small");
                assert!(
                    image[range.clone()] == bytes[range],
                    "{run:?} is not in the image"
                );
            }
            most_mapped.set(most_mapped.get().max(map.bytes_in(RegionState::Read)));
            thread::sleep(Duration::from_millis(20));
            false
        };
        acquisition
            .run(|_| {}, &compare_map_and_image)
            .expect("nothing refuses to be written");
        assert!(most_mapped.get() > 0, "no map was written before the end");
    }

    #[test]
    fn nothing_is_written_over_what_is_not_a_copy_of_this_medium() {
        let bytes = medium();
        let (dir, source, to) = planted(&bytes);
        let refusal = || {
            let error = Acquisition::open(&source, &to, 0)
                .err()
                .expect("it must be refused");
            format!("{error:#}")
        };
        let map_path = dir.path().join("copy.img.map");

        fs::write(&to, b"an earlier acquisition").expect("write an image");
        assert!(
            refusal().contains("must not already exist"),
            "{}",
            refusal()
        );
        let whole = format!("# Mapfile.\n 0 + 1\n 0 {} +\n", bytes.len());
        fs::write(&map_path, &whole).expect("write a map");
        assert!(refusal().contains("ends before"), "{}", refusal());
        assert_eq!(fs::read(&to).expect("the image"), b"an earlier acquisition");

        let other: Vec<u8> = bytes.iter().map(|byte| byte ^ 0x5A).collect();
        fs::write(&to, &other).expect("write an image");
        assert!(refusal().contains("another one"), "{}", refusal());
        assert!(
            fs::read(&to).expect("the image") == other,
            "it was written to"
        );
        assert_eq!(fs::read_to_string(&map_path).expect("the map"), whole);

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
            MapFile::find_beside(&at("hd.img"))
                .expect("no map is damaged")
                .map(|map| map.path)
        };
        write("hd.img", "");
        assert_eq!(found(), None);
        write("hd.img.map", "a chart of the sea");
        write("hd.map", MAP);
        assert_eq!(found(), Some(at("hd.map")));
        write("hd.img.map", &MAP.replace("Mapfile", "Rescue Logfile"));
        assert_eq!(found(), Some(at("hd.img.map")));

        write(
            "hd.img.map",
            "# Mapfile. Created by GNU ddrescue version 1.30\n0 + 1\n0 5",
        );
        assert!(MapFile::find_beside(&at("hd.img")).is_err());
        assert!(Input::resolve(&at("hd.img"), None).is_err());
        write("saved", "0 + 1\n0 512 +\n");
        Input::resolve(&at("hd.img"), Some(&at("saved"))).expect("a map with another beginning");
        let disk = Path::new(r"\\.\PhysicalDrive0");
        assert!(Input::resolve(disk, Some(&at("saved"))).is_err());
    }
}
