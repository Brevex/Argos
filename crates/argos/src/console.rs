//! What a person at a terminal sees and types: the only place that prints.
//!
//! Results go to stdout. What a job shows while it runs goes to stderr, so a
//! result can be sent to a file without it. The jobs, the engine and every
//! library stay silent and hand back values (`M-LOG-NOT-PRINT`).

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "what the terminal shows is written here and nowhere else"
)]

use std::fmt::Display;
use std::io::{self, IsTerminal};
use std::mem;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use argos_device::acquire::{Progress, Report};
use argos_device::disks::{self, NodeKind};
use argos_device::{SectorRange, TrimState};
use argos_engine::carve::graft::Grafted;
use argos_engine::finding::ByteRange;
use argos_engine::fs::{FsKind, Origin, Volume};
use argos_engine::manifest::{Balance, Ceiling, Coverage, Manifest, TriageStatus};
use argos_engine::store::PREVIEW_DIR;
use argos_engine::triage::TriageLabel;
use argos_engine::{ProgressSink, RunState, ScanEvent, ScanReport, Unit};

use crate::jobs::{Finished, Grafts, Scan};
use crate::lock;
use crate::results::{self, Exported};

/// Artifacts and volumes listed before `--all` is needed.
///
/// A scan of a used disk records hundreds of thousands, and nobody reads a list
/// that long. The head of it, strongest evidence first, answers "did my
/// photographs come back"; the manifest answers the rest.
const LISTED_BY_DEFAULT: usize = 40;

/// Prints one line of an account, under a label.
fn line(label: &str, text: impl Display) {
    println!("{label:<10}{text}");
}

/// Prints how many of something there were, if there were any.
fn count(label: &str, number: u64, text: &str) {
    if number > 0 {
        line(label, format_args!("{number} {text}"));
    }
}

/// Prints what to know about a medium before trusting what comes from it.
pub fn warnings(warnings: &[String]) {
    for warning in warnings {
        line("warning", warning);
    }
}

/// Prints what a scan is about to read, and with how much.
pub fn opened(scan: &Scan) {
    line("source", &scan.description);
    line("workers", scan.workers);
    warnings(&scan.warnings);
}

/// Prints what a new search has to go back to.
pub fn resuming(points: usize) {
    line("resuming", format_args!("{points} fragmentation points"));
}

/// Prints what a scan came to, and where the record of it is.
pub fn finished(finished: &Finished) {
    match &finished.outcome {
        Ok(report) => summary(report),
        Err(_) => line("state", "failed"),
    }
    if let Some(graft) = &finished.graft {
        line("warning", graft);
    }
    line("manifest", finished.manifest.display());
}

/// Prints the frame the grafted strips are drawn in.
pub fn reference((width, height): (u16, u16)) {
    line("reference", format_args!("{width}x{height}"));
}

/// Prints one picture made from a fragment that had no header.
pub fn graft(name: &str, grafted: &Grafted) {
    let ((width, height), at) = (grafted.dimensions, grafted.at);
    println!("  {name}  {width}x{height} entered at medium offset {at}");
}

/// Prints what a graft sweep came to, and what that is not.
pub fn grafted(grafts: Grafts) {
    let Grafts {
        entered,
        written,
        stopped,
    } = grafts;
    println!("entered {entered} orphaned runs, {written} decoded to a picture");
    if stopped {
        println!("the sweep was stopped before the end of its range");
    }
    println!(
        "these are pixels in a header this tool supplied, not files the medium held: the frame \
         size is the reference's and each strip's position inside it is unknown"
    );
}

/// Prints what an export copied, and what it did not.
pub fn exported(exported: &Exported) {
    line("exported", format_args!("{} artifacts", exported.copied));
    count("previews", exported.previews as u64, "copied");
    count(
        "omitted",
        exported.omitted as u64,
        "chosen artifacts were recorded by the scan and not written, so there was no file to copy",
    );
    for name in &exported.missing {
        line(
            "missing",
            format_args!("{name} is recorded in the manifest but not in the session directory"),
        );
    }
    for name in &exported.tampered {
        line(
            "refused",
            format_args!(
                "{name} no longer reproduces the digest the scan recorded and was not exported"
            ),
        );
    }
}

/// Prints what a copy holds, and exactly what it does not.
pub fn acquired(report: &Report) {
    let sectors = report.sector_count();
    line(
        "acquired",
        format_args!("{} of {sectors} sectors", report.recovered_sectors()),
    );
    if report.is_complete() {
        line("image", "every sector was read");
    }
    count(
        "stopped",
        report.not_attempted(),
        "sectors were never tried; the image ends before them or holds zeroes in their place",
    );
    // Named one by one, because this is where the image holds zeroes that were
    // never on the medium (`A-CONFIDENCE-HONEST`).
    let unreadable: &[SectorRange] = report.unreadable();
    count(
        "damage",
        unreadable.len() as u64,
        "unreadable runs are zero-filled placeholders in the image, never read data",
    );
    for range in unreadable {
        line("", range);
    }
}

/// Prints the media this machine exposes, and the shadow copies it holds.
pub fn devices() {
    let devices = disks::list();
    if devices.is_empty() {
        println!(
            "no media found. Argos can still scan a raw image file, or a device path given \
             directly — enumeration needs no privileges, so an empty list means this platform \
             does not publish one rather than that access was refused"
        );
    }
    for device in &devices {
        let kind = match device.kind {
            NodeKind::WholeDisk => "disk",
            NodeKind::Partition => "partition",
        };
        print!("{:<24} {kind:<9}", device.path.display());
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

/// Prints what a scan that reached its end, or was stopped, found: the
/// pictures, what the metadata said, and what was missed.
fn summary(report: &ScanReport) {
    let coverage = &report.coverage;
    line("state", report.state);
    line("scanned", format_args!("{} bytes", coverage.bytes_swept));
    line("recovered", format_args!("{} artifacts", report.artifacts));
    line(
        "rejected",
        format_args!(
            "{} candidates that failed validation",
            report.rejected_candidates
        ),
    );
    if coverage.reassembly_attempted > 0 {
        println!(
            "reassembled {} images from {} fragmented candidates",
            coverage.reassembled, coverage.reassembly_attempted
        );
    }
    if coverage.ceilings.contains(&Ceiling::ReassemblyBudget) {
        line(
            "budget",
            "reassembly ran out of its decode budget; candidates were left untried and the medium \
             may hold more",
        );
    }
    count(
        "duplicate",
        coverage.duplicates,
        "artifacts collapsed by content hash",
    );
    if report.previews_written > 0 || report.previews_failed > 0 {
        line(
            "previews",
            format_args!("{} rendered into {PREVIEW_DIR}/", report.previews_written),
        );
    }
    count(
        "",
        report.previews_failed,
        "could not be written; the artifacts themselves are stored and recorded",
    );
    labels(report);
    metadata(report);
    shortfalls(report);
    if let Some(found) = &coverage.balance {
        balance(found);
    }
}

/// Prints what the filesystems on the medium still knew.
fn metadata(report: &ScanReport) {
    let coverage = &report.coverage;
    let census = &coverage.residue_census;
    let lost = &report.lost_files;
    if !report.volumes.is_empty() {
        line(
            "volumes",
            format_args!(
                "{} found ({} left by earlier formats)",
                report.volumes.len(),
                residual(&report.volumes)
            ),
        );
    }
    count(
        "journal",
        coverage.journal_deletions,
        "deletions read from change journals; artifacts sharing one moment were removed in one \
         action",
    );
    count(
        "residue",
        coverage.unattributed_residue,
        "orphaned metadata regions could not be tied to a volume, so their extents were not \
         resolved",
    );
    // What the regions held, against what came back from them. A count with
    // nothing to compare it to cannot say whether a thin result is a thin
    // medium or a stage that failed on it (`A-CONFIDENCE-HONEST`).
    if census.seen > 0 {
        line(
            "records",
            format_args!(
                "{} orphaned metadata records read, {} intact, {} of these not marked as deleted",
                census.seen, census.valid, census.in_use
            ),
        );
        line(
            "",
            format_args!(
                "{} carry their content inside the record, {} carry a run list ({} name an image \
                 file)",
                census.resident, census.non_resident, census.image_named
            ),
        );
    }
    count(
        "stale",
        coverage.metadata_unconfirmed,
        "files with the name of an image are no longer where metadata says they were; nothing was \
         reported for them",
    );
    // Apart from the artifacts, because not one byte of these was read. That
    // the medium still remembers them is worth saying: without it, a disk that
    // was formatted again would pass for one that never held anything.
    if !lost.is_empty() {
        line(
            "lost",
            format_args!(
                "{} pictures are named and dated by metadata of a volume that was not found, so \
                 nothing says where they lay; see `lost_files` in the manifest",
                lost.len()
            ),
        );
    }
}

/// Prints what kept the scan from finding, or from writing, more.
fn shortfalls(report: &ScanReport) {
    let coverage = &report.coverage;
    damage(
        &report.unreadable,
        "; their contents are unknown and nothing was recovered from them",
    );
    for (ceiling, held) in [
        (Ceiling::Detection, "signatures of images"),
        (Ceiling::Metadata, "records of file systems"),
    ] {
        if coverage.ceilings.contains(&ceiling) {
            line(
                "capped",
                format_args!(
                    "the surface held more {held} than one scan keeps; results are incomplete"
                ),
            );
        }
    }
    for (label, number, text) in [
        (
            "dropped",
            coverage.unrecoverable,
            "findings whose bytes could not be read back",
        ),
        (
            "lost",
            coverage.dropped_unreadable,
            "findings run into a damaged region, and at most what lies before it was recovered",
        ),
        (
            "omitted",
            coverage.omitted_assets,
            "artifacts were under the size floor and not written; each is in the manifest with \
             its dimensions and extents",
        ),
        (
            "partial",
            coverage.partial_prefixes,
            "images were reported as the part of themselves that decodes",
        ),
        (
            "skipped",
            coverage.reassembly_skipped_small,
            "fragmented candidates declare a picture under the size floor and were not searched; \
             a run with a lower floor searches them",
        ),
    ] {
        count(label, number, text);
    }
}

/// Prints what triage said, when it ran.
fn labels(report: &ScanReport) {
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
    line(
        "triage",
        format_args!(
            "{photographs} of {} scored artifacts look like photographs ({near_duplicates} \
             near-duplicates), model {model}",
            report.triage.scored
        ),
    );
    line(
        "",
        "labels order the results; every artifact above is in the manifest",
    );
    count(
        "",
        report.triage.unscored,
        "artifacts could not be scored and are reported unlabelled",
    );
}

/// Prints what the bytes that were read are. The last line is there even when
/// it says zero, because it is the one that says whether to go on looking.
fn balance(balance: &Balance) {
    let mut label = "balance";
    for (bytes, text) in [
        (balance.recovered, "of what was recovered"),
        (balance.in_use, "in use today"),
        (balance.blank, "blank"),
        (balance.unreadable, "that could not be read"),
        (balance.other, "of anything else"),
    ] {
        if bytes > 0 {
            line(
                mem::take(&mut label),
                format_args!("{} {text}", size(bytes)),
            );
        }
    }
    line(
        label,
        format_args!(
            "{} of JPEG data that none of these has, which is what can be left of pictures that \
             did not come back",
            size(balance.orphaned_jpeg)
        ),
    );
}

/// `bytes` in the largest unit of which there is at least one.
fn size(bytes: u64) -> String {
    let (mut unit, mut below) = ("bytes", 1);
    for larger in ["KiB", "MiB", "GiB", "TiB"] {
        if bytes / below < 1024 {
            break;
        }
        (unit, below) = (larger, below * 1024);
    }
    if below == 1 {
        return format!("{bytes} {unit}");
    }
    let tenths = u128::from(bytes) * 10 / u128::from(below);
    format!("{}.{} {unit}", tenths / 10, tenths % 10)
}

/// Prints how much of the medium refused to be read, and what follows from it.
fn damage(unreadable: &[ByteRange], consequence: &str) {
    if !unreadable.is_empty() {
        let bytes: u64 = unreadable.iter().map(|range| range.len).sum();
        line(
            "damaged",
            format_args!(
                "{} regions ({bytes} bytes) could not be read{consequence}",
                unreadable.len()
            ),
        );
    }
}

/// How many of `volumes` a format came after.
fn residual(volumes: &[Volume]) -> usize {
    volumes
        .iter()
        .filter(|volume| volume.origin == Origin::Residual)
        .count()
}

/// Prints what a session recovered, read back from its manifest.
pub fn manifest(manifest: &Manifest, all: bool) {
    line("source", &manifest.source);
    line("state", &manifest.scan_state);
    line("tool", &manifest.tool_version);
    // Two numbers, because the manifest is an account of the medium and the
    // directory is what the person asked for (`A-CONFIDENCE-HONEST`).
    let written = manifest.artifacts.iter().filter(|record| record.written);
    line(
        "recorded",
        format_args!(
            "{} artifacts, {} of them written to this directory",
            manifest.artifacts.len(),
            written.count()
        ),
    );
    line(
        "rejected",
        format_args!(
            "{} candidates that failed validation",
            manifest.rejected_candidates
        ),
    );
    damage(&manifest.unreadable, "");
    if let Some(triage) = &manifest.triage {
        let model = triage.model_version.as_deref().unwrap_or("unknown");
        let reason = triage.disabled_reason.as_deref();
        match triage.status {
            TriageStatus::Scored => line(
                "triage",
                format_args!(
                    "{} scored, {} unscored, model {model}",
                    triage.scored, triage.unscored
                ),
            ),
            TriageStatus::Disabled => line(
                "triage",
                format_args!("disabled: {}", reason.unwrap_or("no reason given")),
            ),
        }
    }
    // Before the artifacts, which can be hundreds of thousands.
    if let Some(found) = &manifest.coverage {
        line("swept", format_args!("{} bytes", found.bytes_swept));
        volumes(&manifest.volumes);
        coverage(found);
    }

    let listed = results::ordered(manifest);
    let shown = if all {
        listed.len()
    } else {
        listed.len().min(LISTED_BY_DEFAULT)
    };
    for record in &listed[..shown] {
        print!(
            "  {:<12} {:>12} bytes  {:<16} at {}  {}",
            record.name.as_deref().unwrap_or("(not written)"),
            record.length,
            record.confidence,
            record.source_offset,
            results::standing_of(record)
        );
        if let (Some(width), Some(height)) = (record.width, record.height) {
            print!("  {width}x{height}");
        }
        if let Some(taken) = &record.taken {
            print!("  taken {taken}");
        }
        if let Some(deleted) = record.deleted_unix {
            print!("  deleted {deleted}");
        }
        if let Some(label) = record.triage_label {
            print!("  {label}");
        }
        if record.preview.is_some() {
            print!("  +preview");
        }
        println!();
    }
    if shown < listed.len() {
        println!(
            "  … and {} more, weaker evidence first onwards; `--all` lists them, and the \
             manifest records every one either way",
            listed.len() - shown
        );
    }
}

/// Prints the volumes a run located: how many of each family, then the first
/// few. A sweep of a disk formatted again can find thousands, and which
/// families were there is what a reader needs.
fn volumes(volumes: &[Volume]) {
    if volumes.is_empty() {
        return;
    }
    line(
        "volumes",
        format_args!(
            "{} located ({} left by earlier formats)",
            volumes.len(),
            residual(volumes)
        ),
    );
    let mut families: Vec<(FsKind, usize)> = Vec::new();
    for volume in volumes {
        match families.iter_mut().find(|(kind, _)| *kind == volume.kind) {
            Some((_, count)) => *count += 1,
            None => families.push((volume.kind, 1)),
        }
    }
    families.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    for (kind, count) in families {
        line("", format_args!("{count} {kind}"));
    }
    for volume in volumes.iter().take(LISTED_BY_DEFAULT) {
        line(
            "",
            format_args!(
                "{:<6} {:<8} at {}, {} bytes, {} per allocation unit",
                volume.kind,
                volume.origin,
                volume.range.start,
                volume.range.len,
                volume.allocation_bytes
            ),
        );
    }
    if volumes.len() > LISTED_BY_DEFAULT {
        line(
            "",
            format_args!(
                "… and {} more anchors, all in the manifest",
                volumes.len() - LISTED_BY_DEFAULT
            ),
        );
    }
}

/// Prints every place a recovery could have been and was not, and which of the
/// reasons it was. These tell a medium that held nothing more from a run that
/// did not look (`A-CONFIDENCE-HONEST`).
fn coverage(coverage: &Coverage) {
    let census = &coverage.residue_census;
    for (number, text) in [
        (
            coverage.journal_deletions,
            "deletions were read from change journals, naming and dating what was removed",
        ),
        (
            coverage.unattributed_residue,
            "orphaned metadata regions could not be tied to a volume, so their extents were never \
             resolved",
        ),
        (
            coverage.attributed_residue,
            "orphaned metadata regions were tied to a confirmed volume and resolved against its \
             geometry",
        ),
        (
            census.non_resident,
            "orphaned records carry a run list — the map of a file's fragments, in the units of \
             the volume it was in",
        ),
        (
            census.in_use,
            "orphaned records are not marked as deleted: a format took their volume with the files \
             in it",
        ),
        (
            coverage.metadata_unconfirmed,
            "files with the name of an image are no longer where metadata says they were, and \
             nothing was reported for them",
        ),
        (
            coverage.omitted_assets,
            "artifacts were under the size floor and not written; each is below with its \
             dimensions",
        ),
        (
            coverage.partial_prefixes,
            "images were reported as the part of themselves that decodes",
        ),
        (
            coverage.reassembly_skipped_small,
            "fragmented candidates declare a picture under the size floor and were not searched",
        ),
        (
            coverage.dropped_unreadable,
            "findings run into a damaged region, and at most what lies before it was recovered",
        ),
        (
            coverage.unrecoverable,
            "findings claimed bytes that could not be read back",
        ),
        (
            coverage.duplicates,
            "artifacts were collapsed by content hash",
        ),
    ] {
        count("", number, text);
    }
    if coverage.reassembly_attempted > 0 {
        println!(
            "reassembly {} recovered of {} fragmented candidates searched",
            coverage.reassembled, coverage.reassembly_attempted
        );
    }
    for ceiling in &coverage.ceilings {
        line(
            "ceiling",
            format_args!("{ceiling} reached; the run looked at less than it set out to"),
        );
    }
    if let Some(found) = &coverage.balance {
        balance(found);
    }
}

/// Shortest time between two drawings of the status line. Ten a second read as
/// live, and the terminal does not decide how fast a scan runs.
const REDRAW_INTERVAL: Duration = Duration::from_millis(100);

/// What a running job shows on stderr.
///
/// On a terminal, a status line drawn over itself. Sent to a file, one line for
/// each thing that began or ended.
pub struct Status {
    is_terminal: bool,
    shown: Mutex<Shown>,
}

struct Shown {
    /// When the stage running began, which its rate is counted from. Moved
    /// forward by every pause.
    began: Instant,
    paused: Option<Instant>,
    /// When the status line was last drawn.
    drawn: Option<Instant>,
    /// Characters of the status line on screen, zero when there is none.
    width: usize,
    /// Artifacts stored so far, which the stage that stores them shows.
    stored: Option<u64>,
}

impl Shown {
    /// Writes a line that stays, over the status line if there is one.
    fn say(&mut self, text: impl Display) {
        let width = mem::take(&mut self.width);
        let start = if width > 0 { "\r" } else { "" };
        eprintln!("{start}  {:<width$}", text.to_string());
    }
}

impl Status {
    pub fn new() -> Self {
        Self {
            is_terminal: io::stderr().is_terminal(),
            shown: Mutex::new(Shown {
                began: Instant::now(),
                paused: None,
                drawn: None,
                width: 0,
                stored: None,
            }),
        }
    }

    /// Leaves the status line, if there is one, so that what follows begins on
    /// a line of its own.
    pub fn finish(&self) {
        let mut shown = lock(&self.shown);
        if mem::take(&mut shown.width) > 0 {
            eprintln!();
        }
    }

    /// Shows how far a pass of a copy is.
    pub fn copying(&self, progress: Progress) {
        let (pass, done, total) = match progress {
            Progress::Swept { done, total } => ("sweep", done, total),
            Progress::Refined { done, total } => ("refine", done, total),
        };
        let mut shown = lock(&self.shown);
        if done == total {
            shown.say(format_args!("{pass} done, {total} sectors"));
        } else {
            self.draw(&mut shown, |_| {
                let percent = percent(done, total);
                format!("{pass}{percent}   {done} of {total} sectors")
            });
        }
    }

    /// Draws the status line, unless there is nobody to see it or it was drawn
    /// a moment ago.
    fn draw(&self, shown: &mut Shown, text: impl FnOnce(&Shown) -> String) {
        if !self.is_terminal || shown.drawn.is_some_and(|at| at.elapsed() < REDRAW_INTERVAL) {
            return;
        }
        let text = text(shown);
        eprint!("\r  {text:<width$}", width = shown.width);
        shown.width = text.chars().count();
        shown.drawn = Some(Instant::now());
    }
}

impl ProgressSink for Status {
    fn emit(&self, event: ScanEvent) {
        let mut shown = lock(&self.shown);
        match event {
            // Said at once, so that a stage with nothing to count is still seen
            // to be the one running.
            ScanEvent::StageStarted { stage, .. } => {
                shown.began = Instant::now();
                shown.drawn = None;
                shown.stored = None;
                if self.is_terminal {
                    self.draw(&mut shown, |_| format!("{stage} started"));
                } else {
                    shown.say(format_args!("{stage} started"));
                }
            }
            ScanEvent::StageProgress {
                stage,
                unit,
                done,
                total,
            } => self.draw(&mut shown, |shown| {
                let percent = if unit.supports_percentage() {
                    percent(done, total)
                } else {
                    String::new()
                };
                let stored = shown
                    .stored
                    .map_or_else(String::new, |stored| format!(", {stored} artifacts stored"));
                let measure = measure(unit, done, total, shown);
                format!("{stage}{percent}   {measure}{stored}")
            }),
            ScanEvent::ArtifactStored { artifacts, .. } => shown.stored = Some(artifacts),
            ScanEvent::StageFinished { stage, findings } => {
                shown.say(format_args!("{stage} done, {findings} findings"));
            }
            ScanEvent::StateChanged { state } => match state {
                RunState::Paused => {
                    shown.paused = Some(Instant::now());
                    shown.say(state);
                }
                RunState::Running => {
                    if let Some(at) = shown.paused.take() {
                        shown.began += at.elapsed();
                    }
                }
                RunState::Cancelled => shown.say(state),
                RunState::Finished => {}
            },
            ScanEvent::RegionUnreadable { range } => {
                shown.say(format_args!("unreadable {range}"));
            }
        }
    }
}

/// How far `done` of `total` is, when that can be said.
fn percent(done: u64, total: u64) -> String {
    done.saturating_mul(100)
        .checked_div(total)
        .map_or_else(String::new, |percent| format!(" {percent:>3}%"))
}

/// What a stage has done, in the terms of its unit.
fn measure(unit: Unit, done: u64, total: u64, shown: &Shown) -> String {
    match unit {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a rate needs no more than the precision of an f64"
        )]
        Unit::Bytes => {
            let seconds = shown.began.elapsed().as_secs_f64().max(f64::MIN_POSITIVE);
            format!("{:>7.1} MiB/s", done as f64 / (1024.0 * 1024.0) / seconds)
        }
        Unit::Items | Unit::Steps => format!("{done} of {total} {unit}"),
        Unit::Seconds => format!("{} of {}", clock(done), clock(total)),
    }
}

/// `seconds` as a clock, in the two largest units that say anything: `2h00m`,
/// `52m10s`, `9s`.
fn clock(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, (seconds % 3600) / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

/// Calls `act` with each line typed at the terminal from now on.
///
/// Nothing waits for the thread: it may be reading a terminal nobody types in,
/// and the program must still be able to end.
pub fn on_key(act: impl Fn(&str) + Send + 'static) {
    thread::spawn(move || {
        for line in io::stdin().lines() {
            let Ok(line) = line else { return };
            act(line.trim());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{clock, size};

    /// A budget and what is gone of it are read side by side, so both take the
    /// same form.
    #[test]
    fn a_clock_carries_the_largest_two_units_that_say_anything() {
        assert_eq!(clock(0), "0s");
        assert_eq!(clock(9), "9s");
        assert_eq!(clock(59), "59s");
        // Two digits, or 1m05s reads as 1m50s.
        assert_eq!(clock(60), "1m00s");
        assert_eq!(clock(65), "1m05s");
        assert_eq!(clock(3599), "59m59s");
        assert_eq!(clock(3600), "1h00m");
        assert_eq!(clock(3661), "1h01m");
        assert_eq!(clock(7200), "2h00m");
        assert_eq!(clock(86_399), "23h59m");
    }

    #[test]
    fn a_size_is_never_rounded_up_to_more_than_there_is() {
        assert_eq!(size(0), "0 bytes");
        assert_eq!(size(1023), "1023 bytes");
        assert_eq!(size(1024), "1.0 KiB");
        assert_eq!(size((10 << 20) - 1), "9.9 MiB");
        assert_eq!(size(1_000_204_886_016), "931.5 GiB");
        assert_eq!(size(u64::MAX), "16777215.9 TiB");
    }
}
