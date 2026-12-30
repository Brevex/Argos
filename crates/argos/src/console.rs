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

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::io::{self, IsTerminal};
use std::mem;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use argos_device::TrimState;
use argos_device::disks::{self, NodeKind};
use argos_engine::finding::{ByteRange, LostFile, unix_seconds};
use argos_engine::fs::{FsKind, Volume};
use argos_engine::store::{
    ArtifactRecord, Balance, Ceiling, Coverage, Manifest, PREVIEW_DIR, TriageStatus,
};
use argos_engine::triage::TriageLabel;
use argos_engine::{ProgressSink, RunState, ScanEvent, ScanReport, Unit};

use crate::jobs::{
    Acquisition, AcquisitionProgress, ExportReport, FinishedAcquisition, FinishedScan, Scan,
    count_residual, long_side, standing_of,
};
use crate::{Filter, lock_ignoring_poison};

/// Artifacts, volumes and folders listed before `--all` is needed.
///
/// A scan of a used disk records hundreds of thousands, and nobody reads a list
/// that long. The head of it, strongest evidence first, answers "did my
/// photographs come back"; the manifest answers the rest.
const MAX_LISTED_BY_DEFAULT: usize = 40;

/// Prints one line of an account, under a label.
fn print_field(label: &str, text: impl Display) {
    println!("{label:<10}{text}");
}

/// Prints how many of something there were, if there were any.
fn print_count(label: &str, number: u64, text: &str) {
    if number > 0 {
        print_field(label, format_args!("{number} {text}"));
    }
}

/// Prints what to know about a medium before trusting what comes from it.
fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        print_field("warning", warning);
    }
}

/// Prints what a scan is about to read, and with how much.
pub fn print_scan_start(scan: &Scan) {
    print_field("source", &scan.description);
    print_field("workers", scan.workers);
    print_warnings(&scan.warnings);
}

/// Prints what a new search has to go back to: so many `broken` images, and so many
/// runs of data that are `left`.
pub fn print_resumption(broken: usize, left: usize) {
    print_field(
        "resuming",
        format_args!("{broken} images that break off, {left} runs of data that nobody has"),
    );
}

/// Prints what a scan came to, and where the record of it is.
pub fn print_scan_result(finished: &FinishedScan) {
    match &finished.outcome {
        Ok(report) => print_summary(report),
        Err(_) => print_field("state", "failed"),
    }
    print_field("manifest", finished.manifest_path.display());
}

/// Prints what an export copied, and what it did not.
pub fn print_export(exported: &ExportReport) {
    print_field("exported", format_args!("{} artifacts", exported.copied));
    print_count("previews", exported.previews as u64, "copied");
    print_count(
        "omitted",
        exported.omitted as u64,
        "chosen artifacts were recorded by the scan and not written, so there was no file to copy",
    );
    for name in &exported.missing {
        print_field(
            "missing",
            format_args!("{name} is recorded in the manifest but not in the session directory"),
        );
    }
    for name in &exported.tampered {
        print_field(
            "refused",
            format_args!(
                "{name} no longer reproduces the digest the scan recorded and was not exported"
            ),
        );
    }
}

/// Prints what a copy is about to read, and what it goes on from.
pub fn copying(copy: &Acquisition) {
    print_field("sectors", copy.sectors);
    print_count(
        "resuming",
        copy.already_copied,
        "sectors were read by an earlier copy into the same image",
    );
    print_warnings(&copy.warnings);
}

/// Prints what a copy holds, and exactly what it does not.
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
    // The map has every one of these. This is where the image holds zeroes that
    // were never on the medium (`A-CONFIDENCE-HONEST`).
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

/// Prints the media this machine exposes, and the shadow copies it holds.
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
fn print_summary(report: &ScanReport) {
    let coverage = &report.coverage;
    print_field("state", report.state);
    print_field("scanned", format_args!("{} bytes", coverage.bytes_swept));
    print_field("recovered", format_args!("{} artifacts", report.artifacts));
    print_field(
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
        print_field(
            "budget",
            "reassembly ran out of its time; candidates were left untried and the medium may hold \
             more",
        );
    }
    if coverage.ceilings.contains(&Ceiling::ReassemblyMemory) {
        print_field(
            "capped",
            "the medium holds more leftover data of photographs than one search keeps; pieces in \
             the rest of it were not looked for",
        );
    }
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
    print_triage(report);
    print_metadata(report);
    print_shortfalls(report);
    if let Some(found) = &coverage.balance {
        print_balance(found);
    }
}

/// Prints what the filesystems on the medium still knew.
fn print_metadata(report: &ScanReport) {
    let coverage = &report.coverage;
    let census = &coverage.residue_census;
    if !report.volumes.is_empty() {
        print_field(
            "volumes",
            format_args!(
                "{} found ({} left by earlier formats)",
                report.volumes.len(),
                count_residual(&report.volumes)
            ),
        );
    }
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
    // What the regions held, against what came back from them. A count with
    // nothing to compare it to cannot say whether a thin result is a thin
    // medium or a stage that failed on it (`A-CONFIDENCE-HONEST`).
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
    // Without it, a disk that was written over would pass for one that never
    // held anything.
    print_count(
        "lost",
        report.lost_files.len() as u64,
        "pictures and films that file systems name did not come back under their names; \
         `argos report --lost` lists them by folder",
    );
}

/// Prints what kept the scan from finding, or from writing, more.
fn print_shortfalls(report: &ScanReport) {
    let coverage = &report.coverage;
    print_unreadable(
        &report.unreadable,
        "; their contents are unknown and nothing was recovered from them",
    );
    for (ceiling, held) in [
        (Ceiling::Detection, "signatures of images"),
        (Ceiling::Metadata, "records of file systems"),
    ] {
        if coverage.ceilings.contains(&ceiling) {
            print_field(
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
            "cut",
            coverage.dropped_unreadable,
            "findings run into a damaged region, and what lay in it is missing from them",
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
            "rebuilt",
            coverage.rebuilt,
            "photographs were put together without a part that is gone; what it showed is grey",
        ),
        (
            "grafted",
            coverage.grafted,
            "pieces of photographs whose header is gone are shown with that of another; their \
             brightness, their contrast and their place in the picture are not known for sure",
        ),
        (
            "skipped",
            coverage.reassembly_skipped_small,
            "fragmented candidates declare a picture under the size floor and were not searched; \
             a run with a lower floor searches them",
        ),
        (
            "skipped",
            coverage.reassembly_skipped_known,
            "fragmented candidates were not searched, because they lie in files of today or in \
             images that came back",
        ),
    ] {
        print_count(label, number, text);
    }
}

/// Prints what triage said, when it ran.
fn print_triage(report: &ScanReport) {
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

/// Prints what the bytes that were read are. The last line is there even when
/// it says zero, because it is the one that says whether to go on looking.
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

/// `bytes` in the largest unit of which there is at least one.
fn format_size(bytes: u64) -> String {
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

/// Prints what a session recovered, read back from its manifest: all of it with an
/// account of the run, or what `filter` admits.
pub fn print_session(manifest: &Manifest, filter: &Filter, all: bool) {
    print_field("source", &manifest.source);
    print_field("state", &manifest.scan_state);
    let records = strongest_first(manifest, filter);
    if *filter == Filter::default() {
        print_run_account(manifest);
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
    let cameras = group_by_camera(&records);
    if !cameras.is_empty() {
        let pictures: usize = cameras.iter().map(|camera| camera.picture_count).sum();
        print_field(
            "cameras",
            format_args!(
                "{} took {pictures} of the pictures written here; `--camera`, `--taken-from` and \
                 `--taken-until` choose among them",
                cameras.len()
            ),
        );
    }
    let (shown, left) = cameras.split_at(listed_len(cameras.len(), all));
    for camera in shown {
        // The day is the first part of what EXIF stores.
        let day = |taken: &str| sanitize(taken.split(' ').next().unwrap_or_default());
        let days = camera.taken_range.as_ref().map_or_else(
            || "undated".to_owned(),
            |(first, last)| match (day(first), day(last)) {
                (first, last) if first == last => first,
                (first, last) => format!("{first} to {last}"),
            },
        );
        println!(
            "  {:>12}  {days:<24}  {}",
            camera.picture_count,
            sanitize(&camera.name)
        );
    }
    if !left.is_empty() {
        println!("  … and {} more cameras", left.len());
    }
    print_artifacts(&records, all);
}

/// Prints what a run did, and where it could have found more.
fn print_run_account(manifest: &Manifest) {
    print_field("tool", &manifest.tool_version);
    // Two numbers, because the manifest is an account of the medium and the
    // directory is what the person asked for (`A-CONFIDENCE-HONEST`).
    let written = manifest.artifacts.iter().filter(|record| record.written);
    print_field(
        "recorded",
        format_args!(
            "{} artifacts, {} of them written to this directory",
            manifest.artifacts.len(),
            written.count()
        ),
    );
    print_field(
        "rejected",
        format_args!(
            "{} candidates that failed validation",
            manifest.rejected_candidates
        ),
    );
    print_unreadable(&manifest.unreadable, "");
    if let Some(triage) = &manifest.triage {
        let model = triage.model_version.as_deref().unwrap_or("unknown");
        let reason = triage.disabled_reason.as_deref();
        match triage.status {
            TriageStatus::Scored => print_field(
                "triage",
                format_args!(
                    "{} scored, {} unscored, model {model}",
                    triage.scored, triage.unscored
                ),
            ),
            TriageStatus::Disabled => print_field(
                "triage",
                format_args!("disabled: {}", reason.unwrap_or("no reason given")),
            ),
        }
    }
    // Before the artifacts, which can be hundreds of thousands.
    if let Some(found) = &manifest.coverage {
        print_field("swept", format_args!("{} bytes", found.bytes_swept));
        print_volumes(&manifest.volumes);
        print_coverage(found);
    }
    print_count(
        "lost",
        manifest.lost_files.len() as u64,
        "pictures and films that file systems name did not come back under their names; `--lost` \
         lists them by folder",
    );
}

/// Prints `records`, `all` of them or the first ones.
fn print_artifacts(records: &[&ArtifactRecord], all: bool) {
    let (shown, left) = records.split_at(listed_len(records.len(), all));
    for record in shown {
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
    if !left.is_empty() {
        println!(
            "  … and {} more, weaker evidence first onwards; `--all` lists them, and the \
             manifest records every one either way",
            left.len()
        );
    }
}

/// Prints the pictures and films that a session names and that did not come back,
/// folder by folder.
///
/// A folder and the days that its files are from tell people which ones these
/// were, long before the name that a camera gave to each does.
pub fn print_lost_files(manifest: &Manifest, all: bool) {
    print_field("source", &manifest.source);
    print_field("state", &manifest.scan_state);
    let folders = group_by_folder(manifest);
    if folders.is_empty() {
        print_field(
            "lost",
            "no file system that this run read names a picture that did not come back",
        );
    } else {
        let bytes = folders
            .iter()
            .fold(0, |sum: u64, folder| sum.saturating_add(folder.bytes));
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
    let reached = manifest.coverage.iter().flat_map(|found| &found.ceilings);
    for &reached in reached.filter(|reached| **reached == Ceiling::Metadata) {
        print_ceiling(reached);
    }

    let (shown, left) = folders.split_at(listed_len(folders.len(), all));
    for folder in shown {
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
        for file in folder.files.iter().filter(|_| all) {
            print!(
                "  {:>24}  {:<24}    {}",
                format_size(file.size),
                format_days(last_written(file).into_iter()),
                match file.name.as_str() {
                    "" => "(name unknown)".to_owned(),
                    name => sanitize(name),
                }
            );
            if let Some(deleted) = file.timestamps.deleted {
                print!("  deleted {}", format_day(unix_seconds(deleted)));
            }
            println!();
        }
    }
    if !left.is_empty() {
        let files: usize = left.iter().map(|folder| folder.files.len()).sum();
        println!("  … and {files} more in {} other folders", left.len());
    }
    if !all && !folders.is_empty() {
        println!("  `--all` lists every folder and every file");
    }
}

/// How many of `len` things a list has, `all` of them or the first ones.
fn listed_len(len: usize, all: bool) -> usize {
    if all {
        len
    } else {
        len.min(MAX_LISTED_BY_DEFAULT)
    }
}

/// When `file` was last written, or else made: a copy keeps the first, and that
/// is when a photograph was taken.
fn last_written(file: &LostFile) -> Option<SystemTime> {
    file.timestamps.modified.or(file.timestamps.created)
}

/// The days that `times` go from and to, or the one that all are in.
fn format_days(times: impl Iterator<Item = SystemTime> + Clone) -> String {
    let Some((first, last)) = times.clone().min().zip(times.max()) else {
        return "undated".to_owned();
    };
    let [first, last] = [first, last].map(|time| format_day(unix_seconds(time)));
    if first == last {
        first
    } else {
        format!("{first} to {last}")
    }
}

/// The day that is `seconds` after 1970 began, or before it, in UTC.
///
/// The time can be anything that a medium or a manifest states, so it takes no
/// loop over years. It is `civil_from_days` of Howard Hinnant's
/// *chrono-Compatible Low-Level Date Algorithms*: a year begins in March, which
/// puts the leap day at its end, and 400 of them have the same days each time.
fn format_day(seconds: i64) -> String {
    /// Days in 400 years, and those from the first of March of year 0 to 1970.
    const ERA: i64 = 146_097;
    const TO_1970: i64 = 719_468;
    let days = seconds.div_euclid(86_400) + TO_1970;
    let (era, day) = (days.div_euclid(ERA), days.rem_euclid(ERA));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let (month, next) = if month < 10 {
        (month + 3, 0)
    } else {
        (month - 9, 1)
    };
    format!("{:04}-{month:02}-{day:02}", 400 * era + year + next)
}

/// The path of a file from what is known of its folder on.
fn format_path(folder: Option<&str>, name: &str) -> String {
    let folder = folder.map(format_folder).unwrap_or_default();
    let between = if folder.is_empty() || folder.ends_with('/') {
        ""
    } else {
        "/"
    };
    format!("{folder}{between}{}", sanitize(name))
}

/// The path of a folder, with a mark in front when it does not begin at the root.
fn format_folder(path: &str) -> String {
    let before = if path.starts_with('/') { "" } else { "…/" };
    format!("{before}{}", sanitize(path))
}

/// `text` of the medium without what would do something to the terminal, or
/// show the letters of the line in another order.
fn sanitize(text: &str) -> String {
    let is_safe = |letter: char| {
        let is_order = matches!(letter,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        !letter.is_control() && !is_order
    };
    let letters = text.chars().map(|letter| {
        if is_safe(letter) {
            letter
        } else {
            char::REPLACEMENT_CHARACTER
        }
    });
    letters.collect()
}

/// Prints the volumes a run located: how many of each family, then the first
/// few. A sweep of a disk formatted again can find thousands, and which
/// families were there is what a reader needs.
fn print_volumes(volumes: &[Volume]) {
    if volumes.is_empty() {
        return;
    }
    print_field(
        "volumes",
        format_args!(
            "{} located ({} left by earlier formats)",
            volumes.len(),
            count_residual(volumes)
        ),
    );
    let mut families: Vec<(FsKind, usize)> = Vec::new();
    for volume in volumes {
        match families.iter_mut().find(|(kind, _)| *kind == volume.kind) {
            Some((_, count)) => *count += 1,
            None => families.push((volume.kind, 1)),
        }
    }
    families.sort_by_key(|(_, count)| Reverse(*count));
    for (kind, count) in families {
        print_field("", format_args!("{count} {kind}"));
    }
    for volume in volumes.iter().take(MAX_LISTED_BY_DEFAULT) {
        let formatted = volume.formatted.map(unix_seconds).map(format_day);
        let formatted = formatted.map(|day| format!(", formatted {day}"));
        print_field(
            "",
            format_args!(
                "{:<6} {:<8} at {}, {} bytes, {} per allocation unit{}",
                volume.kind,
                volume.origin,
                volume.range.start,
                volume.range.len,
                volume.allocation_bytes,
                formatted.unwrap_or_default()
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

/// Prints every place a recovery could have been and was not, and which of the
/// reasons it was. These tell a medium that held nothing more from a run that
/// did not look (`A-CONFIDENCE-HONEST`).
fn print_coverage(coverage: &Coverage) {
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
            coverage.rebuilt,
            "photographs were put together without a part that is gone; what it showed is grey",
        ),
        (
            coverage.grafted,
            "pieces of photographs whose header is gone are shown with that of another",
        ),
        (
            coverage.reassembly_skipped_small,
            "fragmented candidates declare a picture under the size floor and were not searched",
        ),
        (
            coverage.dropped_unreadable,
            "findings run into a damaged region, and what lay in it is missing from them",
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
        print_count("", number, text);
    }
    if coverage.reassembly_attempted > 0 {
        println!(
            "reassembly {} recovered of {} fragmented candidates searched",
            coverage.reassembled, coverage.reassembly_attempted
        );
    }
    for &reached in &coverage.ceilings {
        print_ceiling(reached);
    }
    if let Some(found) = &coverage.balance {
        print_balance(found);
    }
}

/// Prints that a run reached a limit.
fn print_ceiling(reached: Ceiling) {
    print_field(
        "ceiling",
        format_args!("{reached} reached; the run looked at less than it set out to"),
    );
}

/// Shortest time between two drawings of the status line. Ten a second read as
/// live, and the terminal does not decide how fast a scan runs.
const MIN_REDRAW_INTERVAL: Duration = Duration::from_millis(100);

/// What a running job shows on stderr.
///
/// On a terminal, a status line drawn over itself. Sent to a file, one line for
/// each thing that began or ended.
pub struct Status {
    is_terminal: bool,
    line: Mutex<StatusLine>,
}

struct StatusLine {
    /// When the stage running began, which its rate is counted from. Moved
    /// forward by every pause.
    stage_started_at: Instant,
    paused_at: Option<Instant>,
    /// When the status line was last drawn.
    drawn_at: Option<Instant>,
    /// Characters of the status line on screen, zero when there is none.
    width: usize,
    /// Artifacts stored so far, which the stage that stores them shows.
    stored_artifacts: Option<u64>,
}

impl StatusLine {
    /// Writes a line that stays, over the status line if there is one.
    fn write_line(&mut self, text: impl Display) {
        let width = mem::take(&mut self.width);
        let start = if width > 0 { "\r" } else { "" };
        eprintln!("{start}  {:<width$}", text.to_string());
    }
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

    /// Leaves the status line, if there is one, so that what follows begins on
    /// a line of its own.
    pub fn finish(&self) {
        let mut shown = lock_ignoring_poison(&self.line);
        if mem::take(&mut shown.width) > 0 {
            eprintln!();
        }
    }

    /// Shows how far a part of a copy is.
    pub fn show_copy_progress(&self, advance: AcquisitionProgress) {
        let AcquisitionProgress {
            phase: part,
            done,
            total,
        } = advance;
        let mut shown = lock_ignoring_poison(&self.line);
        if done == total {
            shown.write_line(format_args!("{part} done, {total} sectors"));
        } else {
            self.draw(&mut shown, |_| {
                let percent = format_percentage(done, total);
                format!("{part}{percent}   {done} of {total} sectors")
            });
        }
    }

    /// Draws the status line, unless there is nobody to see it or it was drawn
    /// a moment ago.
    fn draw(&self, shown: &mut StatusLine, text: impl FnOnce(&StatusLine) -> String) {
        if !self.is_terminal
            || shown
                .drawn_at
                .is_some_and(|at| at.elapsed() < MIN_REDRAW_INTERVAL)
        {
            return;
        }
        let text = text(shown);
        eprint!("\r  {text:<width$}", width = shown.width);
        shown.width = text.chars().count();
        shown.drawn_at = Some(Instant::now());
    }
}

impl ProgressSink for Status {
    fn emit(&self, event: ScanEvent) {
        let mut shown = lock_ignoring_poison(&self.line);
        match event {
            // Said at once, so that a stage with nothing to count is still seen
            // to be the one running.
            ScanEvent::StageStarted { stage, .. } => {
                shown.stage_started_at = Instant::now();
                shown.drawn_at = None;
                shown.stored_artifacts = None;
                if self.is_terminal {
                    self.draw(&mut shown, |_| format!("{stage} started"));
                } else {
                    shown.write_line(format_args!("{stage} started"));
                }
            }
            ScanEvent::StageProgress {
                stage,
                unit,
                done,
                total,
            } => self.draw(&mut shown, |shown| {
                let percent = if unit.supports_percentage() {
                    format_percentage(done, total)
                } else {
                    String::new()
                };
                let stored = shown
                    .stored_artifacts
                    .map_or_else(String::new, |stored| format!(", {stored} artifacts stored"));
                let measure = format_progress(unit, done, total, shown);
                format!("{stage}{percent}   {measure}{stored}")
            }),
            ScanEvent::ArtifactStored { artifacts, .. } => shown.stored_artifacts = Some(artifacts),
            ScanEvent::StageFinished { stage, findings } => {
                shown.write_line(format_args!("{stage} done, {findings} findings"));
            }
            ScanEvent::StateChanged { state } => match state {
                RunState::Paused => {
                    shown.paused_at = Some(Instant::now());
                    shown.write_line(state);
                }
                RunState::Running => {
                    if let Some(at) = shown.paused_at.take() {
                        shown.stage_started_at += at.elapsed();
                    }
                }
                RunState::Cancelled => shown.write_line(state),
                RunState::Finished => {}
            },
            ScanEvent::RegionUnreadable { range } => {
                shown.write_line(format_args!("unreadable {range}"));
            }
        }
    }
}

/// How far `done` of `total` is, when that can be said.
fn format_percentage(done: u64, total: u64) -> String {
    done.saturating_mul(100)
        .checked_div(total)
        .map_or_else(String::new, |percent| format!(" {percent:>3}%"))
}

/// What a stage has done, in the terms of its unit.
fn format_progress(unit: Unit, done: u64, total: u64, shown: &StatusLine) -> String {
    match unit {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a rate needs no more than the precision of an f64"
        )]
        Unit::Bytes => {
            let seconds = shown
                .stage_started_at
                .elapsed()
                .as_secs_f64()
                .max(f64::MIN_POSITIVE);
            format!("{:>7.1} MiB/s", done as f64 / (1024.0 * 1024.0) / seconds)
        }
        Unit::Items | Unit::Steps => format!("{done} of {total} {unit}"),
        Unit::Seconds => format!("{} of {}", format_clock(done), format_clock(total)),
    }
}

/// `seconds` as a clock, in the two largest units that say anything: `2h00m`,
/// `52m10s`, `9s`.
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

/// Calls `act` with each line typed at the terminal from now on.
///
/// Nothing waits for the thread: it may be reading a terminal nobody types in,
/// and the program must still be able to end.
pub fn on_command(act: impl Fn(&str) + Send + 'static) {
    thread::spawn(move || {
        for line in io::stdin().lines() {
            let Ok(line) = line else { return };
            act(line.trim());
        }
    });
}

/// A folder with files that did not come back.
struct LostFolder<'a> {
    /// What the manifest calls it, unless nothing says which one it was.
    path: Option<&'a str>,
    /// The files, in the order of the manifest.
    files: Vec<&'a LostFile>,
    /// Bytes of all of them.
    bytes: u64,
}

/// The folders with files that did not come back, those with the most bytes
/// first.
fn group_by_folder(manifest: &Manifest) -> Vec<LostFolder<'_>> {
    let mut folders: BTreeMap<Option<&str>, Vec<&LostFile>> = BTreeMap::new();
    for file in &manifest.lost_files {
        folders
            .entry(file.folder.as_deref())
            .or_default()
            .push(file);
    }
    let folders = folders.into_iter().map(|(path, files)| LostFolder {
        path,
        bytes: files
            .iter()
            .fold(0, |sum: u64, file| sum.saturating_add(file.size)),
        files,
    });
    let mut folders: Vec<LostFolder<'_>> = folders.collect();
    folders.sort_by_key(|folder| Reverse(folder.bytes));
    folders
}

/// The artifacts of a session that `filter` admits, whatever hashes it has, the
/// strongest evidence first.
///
/// They go by standing. Those that name a camera then go by that, as [`group_by_camera`] has
/// them, and by when they were taken, as do those that only say when. The others go by
/// the size of the picture and by length. The hash comes last, so that no two are ever
/// equal and the same session always lists the same way.
fn strongest_first<'a>(manifest: &'a Manifest, filter: &Filter) -> Vec<&'a ArtifactRecord> {
    let records = manifest.artifacts.iter();
    let mut records: Vec<&ArtifactRecord> = records.filter(|one| filter.matches(one)).collect();
    let places = group_by_camera(&records)
        .into_iter()
        .map(|camera| camera.name);
    let places: HashMap<String, usize> = places.zip(0..).collect();
    records.sort_by_cached_key(|record| {
        let camera = camera_name(record).and_then(|name| places.get(&name).copied());
        let taken = record.taken.as_ref();
        (
            Reverse(standing_of(record)),
            camera.unwrap_or(usize::MAX),
            (taken.is_none(), taken.cloned()),
            Reverse((long_side(record), record.length)),
            record.sha256,
        )
    });
    records
}

/// A camera, and what it took of some pictures.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Camera {
    /// What it is called in them.
    name: String,
    /// How many of them it took.
    picture_count: usize,
    /// When it took the first and the last of those that say it, as EXIF stores it.
    taken_range: Option<(String, String)>,
}

/// The cameras that the written ones of `records` name, those with the most pictures
/// first. What was not written nobody can look at.
fn group_by_camera(records: &[&ArtifactRecord]) -> Vec<Camera> {
    let mut cameras: BTreeMap<String, Camera> = BTreeMap::new();
    for record in records.iter().filter(|record| record.written) {
        let Some(name) = camera_name(record) else {
            continue;
        };
        let camera = cameras.entry(name.clone()).or_insert(Camera {
            name,
            picture_count: 0,
            taken_range: None,
        });
        camera.picture_count += 1;
        if let Some(taken) = &record.taken {
            let (first, last) = camera
                .taken_range
                .get_or_insert_with(|| (taken.clone(), taken.clone()));
            if taken < first {
                first.clone_from(taken);
            }
            if taken > last {
                last.clone_from(taken);
            }
        }
    }
    let mut cameras: Vec<Camera> = cameras.into_values().collect();
    cameras.sort_by_key(|camera| Reverse(camera.picture_count));
    cameras
}

/// What the camera is called that took `record`, when that names one.
///
/// Most models have the name of the company in front, and that says it well enough:
/// `NIKON D80`, of the `NIKON CORPORATION`.
fn camera_name(record: &ArtifactRecord) -> Option<String> {
    let name = |text: &Option<String>| {
        let text = text.as_deref()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let (make, model) = (name(&record.camera_make), name(&record.camera_model));
    let Some((make, model)) = make.as_deref().zip(model.as_deref()) else {
        return make.or(model);
    };
    let first = model.split_whitespace().next().unwrap_or_default();
    let mut words = make.split_whitespace();
    if words.any(|word| word.eq_ignore_ascii_case(first)) {
        Some(model.to_owned())
    } else {
        Some(format!("{make} {model}"))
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
