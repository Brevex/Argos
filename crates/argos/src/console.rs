#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "what the terminal shows is written here and nowhere else"
)]

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::io::{self, IsTerminal};
use std::mem;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use argos_device::TrimState;
use argos_device::disks;
use argos_engine::finding::{ByteRange, LostFile, unix_seconds};
use argos_engine::fs::{FsKind, Volume};
use argos_engine::store::{
    ArtifactRecord, Balance, Ceiling, Coverage, Manifest, PREVIEW_DIR, TriageRun, TriageStatus,
};
use argos_engine::triage::TriageLabel;
use argos_engine::{ProgressSink, RunState, ScanEvent, ScanReport, Unit};

use crate::jobs::{
    Acquisition, AcquisitionProgress, ExportReport, FinishedAcquisition, FinishedScan, Scan,
    count_residual, long_side, standing_of,
};
use crate::{Filter, lock_ignoring_poison};

const MAX_LISTED_BY_DEFAULT: usize = 40;
const MIN_REDRAW_INTERVAL: Duration = Duration::from_millis(100);

type Counter = (&'static str, fn(&Coverage) -> u64, &'static str);

const SCAN_SHORTFALLS: [Counter; 8] = [
    (
        "dropped",
        |coverage| coverage.unrecoverable,
        "findings whose bytes could not be read back",
    ),
    (
        "cut",
        |coverage| coverage.dropped_unreadable,
        "findings run into a damaged region, and what lay in it is missing from them",
    ),
    (
        "omitted",
        |coverage| coverage.omitted_assets,
        "artifacts were under the size floor and not written; each is in the manifest with its \
         dimensions and extents",
    ),
    (
        "partial",
        |coverage| coverage.partial_prefixes,
        "images were reported as the part of themselves that decodes",
    ),
    (
        "rebuilt",
        |coverage| coverage.rebuilt,
        "photographs were put together without a part that is gone; what it showed is grey",
    ),
    (
        "grafted",
        |coverage| coverage.grafted,
        "pieces of photographs whose header is gone are shown with that of another; their \
         brightness, their contrast and their place in the picture are not known for sure",
    ),
    (
        "skipped",
        |coverage| coverage.reassembly_skipped_small,
        "fragmented candidates declare a picture under the size floor and were not searched; a \
         run with a lower floor searches them",
    ),
    (
        "skipped",
        |coverage| coverage.reassembly_skipped_known,
        "fragmented candidates were not searched, because they lie in files of today or in \
         images that came back",
    ),
];

const SESSION_COUNTERS: [Counter; 14] = [
    (
        "",
        |coverage| coverage.journal_deletions,
        "deletions were read from change journals, naming and dating what was removed",
    ),
    (
        "",
        |coverage| coverage.unattributed_residue,
        "orphaned metadata regions could not be tied to a volume, so their extents were never \
         resolved",
    ),
    (
        "",
        |coverage| coverage.attributed_residue,
        "orphaned metadata regions were tied to a confirmed volume and resolved against its \
         geometry",
    ),
    (
        "",
        |coverage| coverage.residue_census.non_resident,
        "orphaned records carry a run list — the map of a file's fragments, in the units of the \
         volume it was in",
    ),
    (
        "",
        |coverage| coverage.residue_census.in_use,
        "orphaned records are not marked as deleted: a format took their volume with the files in \
         it",
    ),
    (
        "",
        |coverage| coverage.metadata_unconfirmed,
        "files with the name of an image are no longer where metadata says they were, and nothing \
         was reported for them",
    ),
    (
        "",
        |coverage| coverage.omitted_assets,
        "artifacts were under the size floor and not written; each is below with its dimensions",
    ),
    (
        "",
        |coverage| coverage.partial_prefixes,
        "images were reported as the part of themselves that decodes",
    ),
    (
        "",
        |coverage| coverage.rebuilt,
        "photographs were put together without a part that is gone; what it showed is grey",
    ),
    (
        "",
        |coverage| coverage.grafted,
        "pieces of photographs whose header is gone are shown with that of another",
    ),
    (
        "",
        |coverage| coverage.reassembly_skipped_small,
        "fragmented candidates declare a picture under the size floor and were not searched",
    ),
    (
        "",
        |coverage| coverage.dropped_unreadable,
        "findings run into a damaged region, and what lay in it is missing from them",
    ),
    (
        "",
        |coverage| coverage.unrecoverable,
        "findings claimed bytes that could not be read back",
    ),
    (
        "",
        |coverage| coverage.duplicates,
        "artifacts were collapsed by content hash",
    ),
];

type CeilingMessage = (Ceiling, &'static str, &'static str);

const REASSEMBLY_CEILINGS: [CeilingMessage; 2] = [
    (
        Ceiling::ReassemblyBudget,
        "budget",
        "reassembly ran out of its time; candidates were left untried and the medium may hold more",
    ),
    (
        Ceiling::ReassemblyMemory,
        "capped",
        "the medium holds more leftover data of photographs than one search keeps; pieces in the \
         rest of it were not looked for",
    ),
];

const SURFACE_CEILINGS: [CeilingMessage; 2] = [
    (
        Ceiling::Detection,
        "capped",
        "the surface held more signatures of images than one scan keeps; results are incomplete",
    ),
    (
        Ceiling::Metadata,
        "capped",
        "the surface held more records of file systems than one scan keeps; results are incomplete",
    ),
];

pub fn print_scan_start(scan: &Scan) {
    print_field("source", &scan.description);
    print_field("workers", scan.workers);
    print_warnings(&scan.warnings);
}

pub fn print_resumption(broken: usize, leftovers: usize) {
    print_field(
        "resuming",
        format_args!("{broken} images that break off, {leftovers} runs of data that nobody has"),
    );
}

pub fn print_scan_result(finished: &FinishedScan) {
    match &finished.outcome {
        Ok(report) => print_report(report),
        Err(_) => print_field("state", "failed"),
    }
    print_field("manifest", finished.manifest_path.display());
}

pub fn print_copy_start(acquisition: &Acquisition) {
    print_field("sectors", acquisition.sectors);
    print_count(
        "resuming",
        acquisition.already_copied,
        "sectors were read by an earlier copy into the same image",
    );
    print_warnings(&acquisition.warnings);
}

pub fn print_copy_result(copy: &FinishedAcquisition) {
    let (sectors, recovered) = (copy.sectors(), copy.recovered());
    print_field("acquired", format_args!("{recovered} of {sectors} sectors"));
    if recovered == sectors {
        print_field("image", "every sector was read");
    }
    print_count(
        "stopped",
        copy.not_attempted(),
        "sectors were never tried; the image ends before them or holds zeroes in their place, \
         and the same command goes on with them",
    );
    let unreadable = copy.unreadable().count();
    print_count(
        "damage",
        unreadable as u64,
        "unreadable runs are zero-filled placeholders in the image, never read data",
    );
    for range in copy.unreadable().take(MAX_LISTED_BY_DEFAULT) {
        print_field("", range);
    }
    print_count(
        "",
        unreadable.saturating_sub(MAX_LISTED_BY_DEFAULT) as u64,
        "more are in the map",
    );
    if let Some(digest) = copy.digest {
        print_field("sha256", digest);
    }
    print_field("map", copy.map_path.display());
}

pub fn print_session(manifest: &Manifest, filter: &Filter, all: bool) {
    print_field("source", &manifest.source);
    print_field("state", &manifest.scan_state);
    let records = strongest_first(manifest, filter);
    if *filter == Filter::default() {
        print_run(manifest);
    } else {
        print_field(
            "chosen",
            format_args!(
                "{} of the {} artifacts recorded",
                records.len(),
                manifest.artifacts.len()
            ),
        );
    }
    print_cameras(&group_by_camera(&records), all);
    print_artifacts(&records, all);
}

pub fn print_lost_files(manifest: &Manifest, all: bool) {
    print_field("source", &manifest.source);
    print_field("state", &manifest.scan_state);
    let folders = group_by_folder(&manifest.lost_files);
    if folders.is_empty() {
        print_field(
            "lost",
            "no file system that this run read names a picture that did not come back",
        );
    } else {
        let bytes = folders
            .iter()
            .map(|folder| folder.bytes)
            .fold(0, u64::saturating_add);
        print_field(
            "lost",
            format_args!(
                "{} pictures and films did not come back under their names: {} in {} folders",
                manifest.lost_files.len(),
                format_size(bytes),
                folders.len()
            ),
        );
        print_field(
            "",
            "what one of them held can be among the artifacts that have no name",
        );
    }
    let coverage = manifest.coverage.as_ref();
    if coverage.is_some_and(|coverage| coverage.ceilings.contains(&Ceiling::Metadata)) {
        print_ceiling(Ceiling::Metadata);
    }

    let (listed, rest) = split_listed(&folders, all);
    for folder in listed {
        print_lost_folder(folder);
        if all {
            folder.files.iter().for_each(|file| print_lost_file(file));
        }
    }
    if !rest.is_empty() {
        let files: usize = rest.iter().map(|folder| folder.files.len()).sum();
        println!("  … and {files} more in {} other folders", rest.len());
    }
    if !all && !folders.is_empty() {
        println!("  `--all` lists every folder and every file");
    }
}

pub fn print_export(report: &ExportReport) {
    print_field("exported", format_args!("{} artifacts", report.copied));
    print_count("previews", report.previews as u64, "copied");
    print_count(
        "omitted",
        report.omitted as u64,
        "chosen artifacts were recorded by the scan and not written, so there was no file to copy",
    );
    for name in &report.missing {
        print_field(
            "missing",
            format_args!("{name} is recorded in the manifest but not in the session directory"),
        );
    }
    for name in &report.tampered {
        print_field(
            "refused",
            format_args!(
                "{name} no longer reproduces the digest the scan recorded and was not exported"
            ),
        );
    }
}

pub fn print_devices() {
    let devices = disks::list();
    if devices.is_empty() {
        println!(
            "no media found. Argos can still scan a raw image file, or a device path given \
             directly — enumeration needs no privileges, so an empty list means this platform \
             does not publish one rather than that access was refused"
        );
    }
    for device in &devices {
        print!("{:<24} {:<9}", device.path.display(), device.kind);
        match device.capacity_bytes {
            Some(bytes) => print!(" {bytes:>16} bytes"),
            None => print!(" {:>16}      ", "size unknown"),
        }
        print!("  {}", device.class);
        if device.trim != TrimState::Unknown {
            print!(", trim {}", device.trim);
        }
        if let Some(model) = &device.model {
            print!("  {model}");
        }
        println!();
        for mount in &device.mounts {
            println!("    mounted  {mount}");
        }
    }

    let shadows = disks::shadow_copies();
    if !shadows.is_empty() {
        println!(
            "\n{} shadow copies. A file deleted before one of these was taken is present in it \
             whole, which is stronger evidence than anything carving can reconstruct:",
            shadows.len()
        );
        for shadow in &shadows {
            println!("  {}", shadow.path.display());
        }
    }
}

pub fn on_command(act: impl Fn(&str) + Send + 'static) {
    thread::spawn(move || {
        for line in io::stdin().lines() {
            let Ok(line) = line else { return };
            act(line.trim());
        }
    });
}

pub struct Status {
    is_terminal: bool,
    line: Mutex<StatusLine>,
}

struct StatusLine {
    stage_started_at: Instant,
    paused_at: Option<Instant>,
    drawn_at: Option<Instant>,
    width: usize,
    stored_artifacts: Option<u64>,
}

impl Status {
    pub fn new() -> Self {
        Self {
            is_terminal: io::stderr().is_terminal(),
            line: Mutex::new(StatusLine {
                stage_started_at: Instant::now(),
                paused_at: None,
                drawn_at: None,
                width: 0,
                stored_artifacts: None,
            }),
        }
    }

    pub fn finish(&self) {
        let mut line = lock_ignoring_poison(&self.line);
        if mem::take(&mut line.width) > 0 {
            eprintln!();
        }
    }

    pub fn show_copy_progress(&self, progress: AcquisitionProgress) {
        let AcquisitionProgress { phase, done, total } = progress;
        let mut line = lock_ignoring_poison(&self.line);
        if done == total {
            line.write_above(format_args!("{phase} done, {total} sectors"));
        } else {
            self.draw(&mut line, |_| {
                let percentage = format_percentage(done, total);
                format!("{phase}{percentage}   {done} of {total} sectors")
            });
        }
    }

    fn draw(&self, line: &mut StatusLine, text: impl FnOnce(&StatusLine) -> String) {
        let was_just_drawn = line
            .drawn_at
            .is_some_and(|at| at.elapsed() < MIN_REDRAW_INTERVAL);
        if !self.is_terminal || was_just_drawn {
            return;
        }
        let text = text(line);
        eprint!("\r  {text:<width$}", width = line.width);
        line.width = text.chars().count();
        line.drawn_at = Some(Instant::now());
    }
}

impl StatusLine {
    fn write_above(&mut self, text: impl Display) {
        let width = mem::take(&mut self.width);
        let start = if width > 0 { "\r" } else { "" };
        eprintln!("{start}  {:<width$}", text.to_string());
    }
}

impl ProgressSink for Status {
    fn emit(&self, event: ScanEvent) {
        let mut line = lock_ignoring_poison(&self.line);
        match event {
            ScanEvent::StageStarted { stage, .. } => {
                line.stage_started_at = Instant::now();
                line.drawn_at = None;
                line.stored_artifacts = None;
                if self.is_terminal {
                    self.draw(&mut line, |_| format!("{stage} started"));
                } else {
                    line.write_above(format_args!("{stage} started"));
                }
            }
            ScanEvent::StageProgress {
                stage,
                unit,
                done,
                total,
            } => self.draw(&mut line, |line| {
                let percentage = if unit.supports_percentage() {
                    format_percentage(done, total)
                } else {
                    String::new()
                };
                let progress = format_progress(unit, done, total, line.stage_started_at);
                let stored = line
                    .stored_artifacts
                    .map_or_else(String::new, |stored| format!(", {stored} artifacts stored"));
                format!("{stage}{percentage}   {progress}{stored}")
            }),
            ScanEvent::ArtifactStored { artifacts, .. } => line.stored_artifacts = Some(artifacts),
            ScanEvent::StageFinished { stage, findings } => {
                line.write_above(format_args!("{stage} done, {findings} findings"));
            }
            ScanEvent::StateChanged { state } => match state {
                RunState::Paused => {
                    line.paused_at = Some(Instant::now());
                    line.write_above(state);
                }
                RunState::Running => {
                    if let Some(at) = line.paused_at.take() {
                        line.stage_started_at += at.elapsed();
                    }
                }
                RunState::Cancelled => line.write_above(state),
                RunState::Finished => {}
            },
            ScanEvent::RegionUnreadable { range } => {
                line.write_above(format_args!("unreadable {range}"));
            }
        }
    }
}

fn print_report(report: &ScanReport) {
    let coverage = &report.coverage;
    print_field("state", report.state);
    print_field("scanned", format_args!("{} bytes", coverage.bytes_swept));
    print_field("recovered", format_args!("{} artifacts", report.artifacts));
    print_rejected(report.rejected_candidates);
    if coverage.reassembly_attempted > 0 {
        println!(
            "reassembled {} images from {} fragmented candidates",
            coverage.reassembled, coverage.reassembly_attempted
        );
    }
    print_reached_ceilings(coverage, &REASSEMBLY_CEILINGS);
    print_count(
        "duplicate",
        coverage.duplicates,
        "artifacts collapsed by content hash",
    );
    if report.previews_written > 0 || report.previews_failed > 0 {
        print_field(
            "previews",
            format_args!("{} rendered into {PREVIEW_DIR}/", report.previews_written),
        );
    }
    print_count(
        "",
        report.previews_failed,
        "could not be written; the artifacts themselves are stored and recorded",
    );
    print_labels(report);
    print_metadata(report);
    print_unreadable(
        &report.unreadable,
        "; their contents are unknown and nothing was recovered from them",
    );
    print_reached_ceilings(coverage, &SURFACE_CEILINGS);
    print_counters(coverage, &SCAN_SHORTFALLS);
    if let Some(balance) = &coverage.balance {
        print_balance(balance);
    }
}

fn print_labels(report: &ScanReport) {
    let Some(model) = &report.triage.model_version else {
        return;
    };
    let photographs = report
        .annotations
        .iter()
        .filter_map(|annotation| annotation.score)
        .filter(|score| score.label == TriageLabel::Photograph)
        .count();
    let near_duplicates = report
        .annotations
        .iter()
        .filter(|annotation| annotation.near_duplicate_of.is_some())
        .count();
    print_field(
        "triage",
        format_args!(
            "{photographs} of {} scored artifacts look like photographs ({near_duplicates} \
             near-duplicates), model {model}",
            report.triage.scored
        ),
    );
    print_field(
        "",
        "labels order the results; every artifact above is in the manifest",
    );
    print_count(
        "",
        report.triage.unscored,
        "artifacts could not be scored and are reported unlabelled",
    );
}

fn print_metadata(report: &ScanReport) {
    let coverage = &report.coverage;
    let census = &coverage.residue_census;
    print_volume_count(&report.volumes, "found");
    print_count(
        "journal",
        coverage.journal_deletions,
        "deletions read from change journals; artifacts sharing one moment were removed in one \
         action",
    );
    print_count(
        "residue",
        coverage.unattributed_residue,
        "orphaned metadata regions could not be tied to a volume, so their extents were not \
         resolved",
    );
    if census.seen > 0 {
        print_field(
            "records",
            format_args!(
                "{} orphaned metadata records read, {} intact, {} of these not marked as deleted",
                census.seen, census.valid, census.in_use
            ),
        );
        print_field(
            "",
            format_args!(
                "{} carry their content inside the record, {} carry a run list ({} name an image \
                 file)",
                census.resident, census.non_resident, census.image_named
            ),
        );
    }
    print_count(
        "stale",
        coverage.metadata_unconfirmed,
        "files with the name of an image are no longer where metadata says they were; nothing was \
         reported for them",
    );
    print_count(
        "lost",
        report.lost_files.len() as u64,
        "pictures and films that file systems name did not come back under their names; \
         `argos report --lost` lists them by folder",
    );
}

fn print_run(manifest: &Manifest) {
    print_field("tool", &manifest.tool_version);
    let written = manifest.artifacts.iter().filter(|record| record.written);
    print_field(
        "recorded",
        format_args!(
            "{} artifacts, {} of them written to this directory",
            manifest.artifacts.len(),
            written.count()
        ),
    );
    print_rejected(manifest.rejected_candidates);
    print_unreadable(&manifest.unreadable, "");
    if let Some(triage) = &manifest.triage {
        print_triage_run(triage);
    }
    if let Some(coverage) = &manifest.coverage {
        print_field("swept", format_args!("{} bytes", coverage.bytes_swept));
        print_volumes(&manifest.volumes);
        print_coverage(coverage);
    }
    print_count(
        "lost",
        manifest.lost_files.len() as u64,
        "pictures and films that file systems name did not come back under their names; `--lost` \
         lists them by folder",
    );
}

fn print_triage_run(triage: &TriageRun) {
    match triage.status {
        TriageStatus::Scored => {
            let model = triage.model_version.as_deref().unwrap_or("unknown");
            print_field(
                "triage",
                format_args!(
                    "{} scored, {} unscored, model {model}",
                    triage.scored, triage.unscored
                ),
            );
        }
        TriageStatus::Disabled => {
            let reason = triage.disabled_reason.as_deref();
            print_field(
                "triage",
                format_args!("disabled: {}", reason.unwrap_or("no reason given")),
            );
        }
    }
}

fn print_volumes(volumes: &[Volume]) {
    print_volume_count(volumes, "located");
    let mut kinds: Vec<(FsKind, usize)> = Vec::new();
    for volume in volumes {
        match kinds.iter_mut().find(|(kind, _)| *kind == volume.kind) {
            Some((_, count)) => *count += 1,
            None => kinds.push((volume.kind, 1)),
        }
    }
    kinds.sort_by_key(|(_, count)| Reverse(*count));
    for (kind, count) in kinds {
        print_field("", format_args!("{count} {kind}"));
    }
    for volume in volumes.iter().take(MAX_LISTED_BY_DEFAULT) {
        let formatted = volume.formatted.map_or_else(String::new, |time| {
            format!(", formatted {}", format_day(unix_seconds(time)))
        });
        print_field(
            "",
            format_args!(
                "{:<6} {:<8} at {}, {} bytes, {} per allocation unit{formatted}",
                volume.kind,
                volume.origin,
                volume.range.start,
                volume.range.len,
                volume.allocation_bytes,
            ),
        );
    }
    if volumes.len() > MAX_LISTED_BY_DEFAULT {
        print_field(
            "",
            format_args!(
                "… and {} more, all in the manifest",
                volumes.len() - MAX_LISTED_BY_DEFAULT
            ),
        );
    }
}

fn print_volume_count(volumes: &[Volume], verb: &str) {
    if !volumes.is_empty() {
        print_field(
            "volumes",
            format_args!(
                "{} {verb} ({} left by earlier formats)",
                volumes.len(),
                count_residual(volumes)
            ),
        );
    }
}

fn print_coverage(coverage: &Coverage) {
    print_counters(coverage, &SESSION_COUNTERS);
    if coverage.reassembly_attempted > 0 {
        println!(
            "reassembly {} recovered of {} fragmented candidates searched",
            coverage.reassembled, coverage.reassembly_attempted
        );
    }
    coverage.ceilings.iter().copied().for_each(print_ceiling);
    if let Some(balance) = &coverage.balance {
        print_balance(balance);
    }
}

fn print_counters(coverage: &Coverage, counters: &[Counter]) {
    for (label, number, text) in counters {
        print_count(label, number(coverage), text);
    }
}

fn print_reached_ceilings(coverage: &Coverage, messages: &[CeilingMessage]) {
    for (ceiling, label, text) in messages {
        if coverage.ceilings.contains(ceiling) {
            print_field(label, text);
        }
    }
}

fn print_ceiling(ceiling: Ceiling) {
    print_field(
        "ceiling",
        format_args!("{ceiling} reached; the run looked at less than it set out to"),
    );
}

fn print_balance(balance: &Balance) {
    let mut label = "balance";
    for (bytes, text) in [
        (balance.recovered, "of what was recovered"),
        (balance.in_use, "in use today"),
        (balance.blank, "blank"),
        (balance.unreadable, "that could not be read"),
        (balance.other, "of anything else"),
    ] {
        if bytes > 0 {
            print_field(
                mem::take(&mut label),
                format_args!("{} {text}", format_size(bytes)),
            );
        }
    }
    print_field(
        label,
        format_args!(
            "{} of JPEG data that none of these has, which is what can be left of pictures that \
             did not come back",
            format_size(balance.orphaned_jpeg)
        ),
    );
}

fn print_unreadable(unreadable: &[ByteRange], consequence: &str) {
    if !unreadable.is_empty() {
        let bytes: u64 = unreadable.iter().map(|range| range.len).sum();
        print_field(
            "damaged",
            format_args!(
                "{} regions ({bytes} bytes) could not be read{consequence}",
                unreadable.len()
            ),
        );
    }
}

fn print_rejected(candidates: u64) {
    print_field(
        "rejected",
        format_args!("{candidates} candidates that failed validation"),
    );
}

fn print_cameras(cameras: &[Camera], all: bool) {
    if cameras.is_empty() {
        return;
    }
    let pictures: usize = cameras.iter().map(|camera| camera.picture_count).sum();
    print_field(
        "cameras",
        format_args!(
            "{} took {pictures} of the pictures written here; `--camera`, `--taken-from` and \
             `--taken-until` choose among them",
            cameras.len()
        ),
    );
    let (listed, rest) = split_listed(cameras, all);
    for camera in listed {
        let day = |taken: &str| sanitize(taken.split(' ').next().unwrap_or_default());
        println!(
            "  {:>12}  {:<24}  {}",
            camera.picture_count,
            format_day_range(camera.taken_range.map(|range| range.map(day))),
            sanitize(&camera.name)
        );
    }
    if !rest.is_empty() {
        println!("  … and {} more cameras", rest.len());
    }
}

fn print_artifacts(records: &[&ArtifactRecord], all: bool) {
    let (listed, rest) = split_listed(records, all);
    for record in listed {
        print!(
            "  {:<12} {:>12} bytes  {:<16} at {}  {}",
            record.name.as_deref().unwrap_or("(not written)"),
            record.length,
            record.confidence,
            record.source_offset,
            standing_of(record)
        );
        if let (Some(width), Some(height)) = (record.width, record.height) {
            print!("  {width}x{height}");
        }
        if let Some(taken) = &record.taken {
            print!("  taken {}", sanitize(taken));
        }
        if let Some(name) = &record.recovered_name {
            print!(
                "  was {}",
                format_path(record.recovered_folder.as_deref(), name)
            );
        }
        if let Some(file) = &record.probable_file {
            print!(
                "  probably {}",
                format_path(file.folder.as_deref(), &file.name)
            );
        }
        if let Some(deleted) = record.deleted_unix {
            print!("  deleted {}", format_day(deleted));
        }
        if let Some(label) = record.triage_label {
            print!("  {label}");
        }
        if record.preview.is_some() {
            print!("  +preview");
        }
        println!();
    }
    if !rest.is_empty() {
        println!(
            "  … and {} more, weaker evidence first onwards; `--all` lists them, and the \
             manifest records every one either way",
            rest.len()
        );
    }
}

fn print_lost_folder(folder: &LostFolder) {
    println!(
        "  {:>6} {:<5}  {:>10}  {:<24}  {}",
        folder.files.len(),
        if folder.files.len() == 1 {
            "file"
        } else {
            "files"
        },
        format_size(folder.bytes),
        format_days(folder.files.iter().filter_map(|file| last_written(file))),
        folder
            .path
            .map_or_else(|| "(folder unknown)".to_owned(), format_folder),
    );
}

fn print_lost_file(file: &LostFile) {
    let name = if file.name.is_empty() {
        "(name unknown)".to_owned()
    } else {
        sanitize(&file.name)
    };
    print!(
        "  {:>24}  {:<24}    {name}",
        format_size(file.size),
        format_days(last_written(file).into_iter()),
    );
    if let Some(deleted) = file.timestamps.deleted {
        print!("  deleted {}", format_day(unix_seconds(deleted)));
    }
    println!();
}

fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        print_field("warning", warning);
    }
}

fn print_count(label: &str, number: u64, text: &str) {
    if number > 0 {
        print_field(label, format_args!("{number} {text}"));
    }
}

fn print_field(label: &str, text: impl Display) {
    println!("{label:<10}{text}");
}

fn split_listed<T>(items: &[T], all: bool) -> (&[T], &[T]) {
    let listed = if all {
        items.len()
    } else {
        items.len().min(MAX_LISTED_BY_DEFAULT)
    };
    items.split_at(listed)
}

fn strongest_first<'a>(manifest: &'a Manifest, filter: &Filter) -> Vec<&'a ArtifactRecord> {
    let mut records: Vec<&ArtifactRecord> = manifest
        .artifacts
        .iter()
        .filter(|record| filter.matches(record))
        .collect();
    let camera_ranks: HashMap<String, usize> = group_by_camera(&records)
        .into_iter()
        .map(|camera| camera.name)
        .zip(0..)
        .collect();
    records.sort_by_cached_key(|record| {
        let camera_rank = camera_name(record).and_then(|name| camera_ranks.get(&name).copied());
        (
            Reverse(standing_of(record)),
            camera_rank.unwrap_or(usize::MAX),
            (record.taken.is_none(), record.taken.clone()),
            Reverse((long_side(record), record.length)),
            record.sha256,
        )
    });
    records
}

struct Camera<'a> {
    name: String,
    picture_count: usize,
    taken_range: Option<[&'a str; 2]>,
}

fn group_by_camera<'a>(records: &[&'a ArtifactRecord]) -> Vec<Camera<'a>> {
    let mut pictures: BTreeMap<String, Vec<&ArtifactRecord>> = BTreeMap::new();
    for record in records.iter().filter(|record| record.written) {
        if let Some(name) = camera_name(record) {
            pictures.entry(name).or_default().push(record);
        }
    }
    let mut cameras: Vec<Camera> = pictures
        .into_iter()
        .map(|(name, pictures)| {
            let taken = pictures.iter().filter_map(|record| record.taken.as_deref());
            Camera {
                name,
                picture_count: pictures.len(),
                taken_range: taken.clone().min().zip(taken.max()).map(Into::into),
            }
        })
        .collect();
    cameras.sort_by_key(|camera| Reverse(camera.picture_count));
    cameras
}

fn camera_name(record: &ArtifactRecord) -> Option<String> {
    let non_blank = |text: &Option<String>| {
        let text = text.as_deref()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let (make, model) = (
        non_blank(&record.camera_make),
        non_blank(&record.camera_model),
    );
    let Some((make, model)) = make.as_deref().zip(model.as_deref()) else {
        return make.or(model);
    };
    let first_word = model.split_whitespace().next().unwrap_or_default();
    let model_names_make = make
        .split_whitespace()
        .any(|word| word.eq_ignore_ascii_case(first_word));
    Some(if model_names_make {
        model.to_owned()
    } else {
        format!("{make} {model}")
    })
}

struct LostFolder<'a> {
    path: Option<&'a str>,
    files: Vec<&'a LostFile>,
    bytes: u64,
}

fn group_by_folder(lost_files: &[LostFile]) -> Vec<LostFolder<'_>> {
    let mut files: BTreeMap<Option<&str>, Vec<&LostFile>> = BTreeMap::new();
    for file in lost_files {
        files.entry(file.folder.as_deref()).or_default().push(file);
    }
    let mut folders: Vec<LostFolder> = files
        .into_iter()
        .map(|(path, files)| LostFolder {
            path,
            bytes: files
                .iter()
                .map(|file| file.size)
                .fold(0, u64::saturating_add),
            files,
        })
        .collect();
    folders.sort_by_key(|folder| Reverse(folder.bytes));
    folders
}

fn last_written(file: &LostFile) -> Option<SystemTime> {
    file.timestamps.modified.or(file.timestamps.created)
}

fn format_size(bytes: u64) -> String {
    let (mut unit, mut unit_bytes) = ("bytes", 1);
    for larger in ["KiB", "MiB", "GiB", "TiB"] {
        if bytes / unit_bytes < 1024 {
            break;
        }
        (unit, unit_bytes) = (larger, unit_bytes * 1024);
    }
    if unit_bytes == 1 {
        return format!("{bytes} {unit}");
    }
    let tenths = u128::from(bytes) * 10 / u128::from(unit_bytes);
    format!("{}.{} {unit}", tenths / 10, tenths % 10)
}

fn format_days(times: impl Iterator<Item = SystemTime> + Clone) -> String {
    let range: Option<[SystemTime; 2]> = times.clone().min().zip(times.max()).map(Into::into);
    format_day_range(range.map(|range| range.map(|time| format_day(unix_seconds(time)))))
}

fn format_day_range(days: Option<[String; 2]>) -> String {
    match days {
        None => "undated".to_owned(),
        Some([first, last]) if first == last => first,
        Some([first, last]) => format!("{first} to {last}"),
    }
}

fn format_day(seconds: i64) -> String {
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

fn civil_from_days(days_since_1970: i64) -> (i64, i64, i64) {
    const DAYS_PER_ERA: i64 = 146_097;
    const DAYS_BEFORE_1970: i64 = 719_468;
    let days = days_since_1970 + DAYS_BEFORE_1970;
    let (era, day_of_era) = (days.div_euclid(DAYS_PER_ERA), days.rem_euclid(DAYS_PER_ERA));
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let months_since_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * months_since_march + 2) / 5 + 1;
    let year = 400 * era + year_of_era;
    if months_since_march < 10 {
        (year, months_since_march + 3, day)
    } else {
        (year + 1, months_since_march - 9, day)
    }
}

fn format_path(folder: Option<&str>, name: &str) -> String {
    let folder = folder.map(format_folder).unwrap_or_default();
    let separator = if folder.is_empty() || folder.ends_with('/') {
        ""
    } else {
        "/"
    };
    format!("{folder}{separator}{}", sanitize(name))
}

fn format_folder(path: &str) -> String {
    let prefix = if path.starts_with('/') { "" } else { "…/" };
    format!("{prefix}{}", sanitize(path))
}

fn sanitize(text: &str) -> String {
    text.chars()
        .map(|letter| {
            let changes_direction = matches!(
                letter,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            );
            if letter.is_control() || changes_direction {
                char::REPLACEMENT_CHARACTER
            } else {
                letter
            }
        })
        .collect()
}

fn format_percentage(done: u64, total: u64) -> String {
    done.saturating_mul(100)
        .checked_div(total)
        .map_or_else(String::new, |percent| format!(" {percent:>3}%"))
}

fn format_progress(unit: Unit, done: u64, total: u64, started_at: Instant) -> String {
    match unit {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a rate needs no more than the precision of an f64"
        )]
        Unit::Bytes => {
            let seconds = started_at.elapsed().as_secs_f64().max(f64::MIN_POSITIVE);
            format!("{:>7.1} MiB/s", done as f64 / (1024.0 * 1024.0) / seconds)
        }
        Unit::Items | Unit::Steps => format!("{done} of {total} {unit}"),
        Unit::Seconds => format!("{} of {}", format_clock(done), format_clock(total)),
    }
}

fn format_clock(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, (seconds % 3600) / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::{format_clock, format_day, format_path, format_size, sanitize};

    /// A budget and what is gone of it are read side by side, so both take the
    /// same form.
    #[test]
    fn a_clock_carries_the_largest_two_units_that_say_anything() {
        assert_eq!(format_clock(0), "0s");
        assert_eq!(format_clock(9), "9s");
        assert_eq!(format_clock(59), "59s");
        // Two digits, or 1m05s reads as 1m50s.
        assert_eq!(format_clock(60), "1m00s");
        assert_eq!(format_clock(65), "1m05s");
        assert_eq!(format_clock(3599), "59m59s");
        assert_eq!(format_clock(3600), "1h00m");
        assert_eq!(format_clock(3661), "1h01m");
        assert_eq!(format_clock(7200), "2h00m");
        assert_eq!(format_clock(86_399), "23h59m");
    }

    #[test]
    fn a_size_is_never_rounded_up_to_more_than_there_is() {
        assert_eq!(format_size(0), "0 bytes");
        assert_eq!(format_size(1023), "1023 bytes");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size((10 << 20) - 1), "9.9 MiB");
        assert_eq!(format_size(1_000_204_886_016), "931.5 GiB");
        assert_eq!(format_size(u64::MAX), "16777215.9 TiB");
    }

    #[test]
    fn a_day_is_right_in_every_year_that_a_medium_can_state() {
        for (seconds, expected) in [
            (0, "1970-01-01"),
            (-1, "1969-12-31"),
            (86_399, "1970-01-01"),
            (951_782_400, "2000-02-29"),
            (951_868_800, "2000-03-01"),
            (1_230_076_800, "2008-12-24"),
            // Of the years that end a century, one in four has a leap day.
            (-2_203_977_600, "1900-02-28"),
            (-2_203_891_200, "1900-03-01"),
            (4_107_456_000, "2100-02-28"),
            (4_107_542_400, "2100-03-01"),
            // Where the times of NTFS begin.
            (-11_644_473_600, "1601-01-01"),
        ] {
            assert_eq!(format_day(seconds), expected);
        }
        // Each day of 400 years is the one behind the last.
        let mut before = (1969, 12, 31);
        for days in 0..146_097 {
            let text = format_day(days * 86_400);
            let mut parts = text.split('-').map(|part| part.parse().expect("a number"));
            let next = [(); 3].map(|()| parts.next().expect("three parts"));
            let (year, month, last) = before;
            let expected = [
                [year, month, last + 1],
                [year, month + 1, 1],
                [year + 1, 1, 1],
            ];
            let step = expected.iter().position(|day| *day == next);
            let step = step.unwrap_or_else(|| panic!("{next:?} is not behind {before:?}"));
            assert!(
                step == 0 || last >= 28,
                "{before:?} was the last of its month"
            );
            before = next.into();
        }
        assert_eq!(before, (2369, 12, 31));
        for seconds in [i64::MIN, i64::MAX] {
            assert_ne!(format_day(seconds), "");
        }
    }

    #[test]
    fn a_name_of_the_medium_does_nothing_to_the_terminal() {
        assert_eq!(sanitize("Ação à beira-mar.jpg"), "Ação à beira-mar.jpg");
        assert_eq!(sanitize("a\u{1B}[2J\n.jpg"), "a\u{FFFD}[2J\u{FFFD}.jpg");
        // Shown from the right to the left it would end in `.jpg`.
        assert_eq!(sanitize("a\u{202E}gpj.exe"), "a\u{FFFD}gpj.exe");
    }

    #[test]
    fn a_path_says_whether_it_begins_at_the_root() {
        for (folder, expected) in [
            (Some("/"), "/a.jpg"),
            (Some("/Trips/2008"), "/Trips/2008/a.jpg"),
            (Some("2008"), "…/2008/a.jpg"),
            (None, "a.jpg"),
        ] {
            assert_eq!(format_path(folder, "a.jpg"), expected);
        }
    }
}
