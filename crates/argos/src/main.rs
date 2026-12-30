//! Argos on the command line: every capability the tool has, with no window
//! needed for any of them (`A-CLI-FIRST`).
//!
//! This file defines the commands and joins each to what does its work:
//! [`jobs`] reads media and copies pictures out of finished sessions, [`results`]
//! puts what a session holds in order, [`serve`] talks to a window, and
//! [`console`] is the only one that prints.

#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

mod console;
mod jobs;
mod results;
mod serve;

use std::num::NonZeroUsize;
use std::ops::Bound;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, ensure};
use argos_engine::finding::ByteOffset;
use argos_engine::store::ArtifactRecord;
use argos_engine::triage::Standing;
use argos_engine::{
    DEFAULT_MIN_LONG_SIDE, DEFAULT_REASSEMBLY_BUDGET, ScanConfig, ScanConfigBuilder, Stages,
};
use clap::{Args, Parser, Subcommand};
use mimalloc::MiMalloc;

use crate::console::Status;
use crate::jobs::{Acquisition, DEFAULT_RETRIES, Scan, ScanRequest, long_side, standing_of};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Parser)]
#[command(version, about = "Forensic recovery of deleted images")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Recover images from a raw image file or a block device.
    ///
    /// While a scan runs, `p` pauses it, `r` resumes it and `q` stops it
    /// early, each followed by Enter; results found so far are still written.
    Scan(ScanArgs),
    /// Copy a medium into a raw image, then scan the image instead of the disk.
    ///
    /// A scan reads the whole surface, and every rerun reads it again. On a
    /// medium that is failing, each pass is one it may not survive, and the
    /// sectors lost are lost for good. A disk worth recovering from is a disk
    /// worth reading exactly once.
    ///
    /// What reads easily is read first, and what fails is searched afterwards,
    /// down to the single sector. `q` followed by Enter stops the copy, and a
    /// disk can drop out by itself. The same command goes on from there: a map
    /// beside the image says what was read, and what is there is compared with
    /// the medium first. It is the map that GNU `ddrescue` keeps, and either
    /// program goes on with a copy of the other.
    ///
    /// Whatever stays unreadable is zeros in the image. A scan of the image
    /// reads the map as well and takes them for damage, never for data.
    Acquire(AcquireArgs),
    /// Run the engine as a JSON-RPC server on stdin/stdout.
    ///
    /// This is how a graphical client reaches the engine: it starts this
    /// process and speaks the wire format in `argos_ipc`. Every capability here
    /// is one this program already has as a command, and stdout carries the
    /// protocol rather than any output meant for a person.
    Serve,
    /// List the media on this machine that a scan can be pointed at.
    ///
    /// Needs no privileges: it reports what the operating system will say
    /// about a disk without opening it. Whole disks are listed before
    /// partitions, because a recovery almost always wants the disk: a
    /// partition cannot see the partition table, the space between partitions,
    /// or the residue an earlier filesystem left behind.
    Devices,
    /// Print what a finished scan recovered, read back from its manifest.
    ///
    /// Artifacts are listed strongest evidence first: the ones naming a camera,
    /// camera by camera and in the order in which they were taken, then the ones
    /// carrying a capture date, then photograph-sized frames, and last the entries
    /// found among same-sized neighbours, the layout a thumbnail cache has. A scan
    /// of a used disk records hundreds of thousands of artifacts, so only the head
    /// of that list is printed unless `--all` is given; the manifest holds every one
    /// of them either way.
    ///
    /// In front of them stand the cameras, with the days on which each took its first
    /// and its last picture. `--taken-from 2008 --taken-until 2008` leaves that year
    /// alone, and `argos export` copies what the same conditions choose.
    ///
    /// With `--lost` it prints instead what did not come back: the pictures and
    /// films that a file system still names, by the folder they were in. The
    /// folders with the most bytes come first, because photographs are large.
    Report(ReportArgs),
    /// Search again for the pieces that a previous scan recorded, without
    /// reading the whole medium a second time.
    ///
    /// A scan of a large disk spends its hours sweeping the surface and driving
    /// every signature hit through a state machine. Both find the same broken
    /// images and the same leftover data every time, and the manifest records
    /// them, so trying a longer budget, a lower size floor, a reference or a
    /// newer search costs minutes rather than another overnight run.
    ///
    /// The medium is still read: every extent this reports is fetched back and
    /// hashed exactly as a scan's is.
    Reassemble(ReassembleArgs),
    /// Copy artifacts out of a session directory, verifying each hash.
    ///
    /// An artifact whose stored bytes no longer reproduce the digest the scan
    /// recorded is reported and *not* copied.
    Export(ExportArgs),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Scan(args) => args.run(),
        Command::Acquire(args) => args.run(),
        Command::Serve => {
            serve::run();
            Ok(())
        }
        Command::Devices => {
            console::devices();
            Ok(())
        }
        Command::Report(args) => args.run(),
        Command::Reassemble(args) => args.run(),
        Command::Export(args) => args.run(),
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a flag of the command line"
)]
#[derive(Args)]
struct ScanArgs {
    /// Raw image file or block device to scan (opened read-only).
    source: PathBuf,
    /// Directory receiving recovered files and the manifest. Must not hold
    /// the results of an earlier run.
    #[arg(long)]
    out: PathBuf,
    #[command(flatten)]
    settings: Settings,
    /// Skip filesystem metadata recovery and carve only.
    #[arg(long)]
    carve_only: bool,
    /// Skip carving and recover from filesystem metadata only.
    #[arg(long, conflicts_with = "carve_only")]
    metadata_only: bool,
    /// Skip fragment reassembly. Reassembly runs by default and recovers
    /// images the medium stored in pieces, at the cost of decoding every
    /// candidate that did not carve whole.
    #[arg(long)]
    no_reassemble: bool,
    /// Skip triage, which labels each image a photograph or a synthetic
    /// asset. It never changes what is recovered: without it, only the
    /// labels are missing.
    #[arg(long)]
    no_triage: bool,
    /// Scan only this byte range of the medium, as `START..END` or
    /// `START..`, decimal or hexadecimal with a `0x` prefix.
    ///
    /// A whole-disk scan is hours; a neighbourhood is minutes. Files
    /// deleted together were usually written together, so the surroundings
    /// of a photograph that *did* come back are where the rest of its batch
    /// is. A narrow range can also afford settings a whole disk cannot,
    /// like `--min-long-side 0` and `--reassembly-budget 0`.
    ///
    /// The range bounds every stage: what lies outside it is not scanned,
    /// and the report counts only what was covered.
    #[arg(long, value_name = "START..END", default_value = "..", value_parser = parse_range)]
    range: ByteBounds,
}

impl ScanArgs {
    fn run(self) -> anyhow::Result<()> {
        let stages = Stages {
            filesystem: !self.carve_only,
            carving: !self.metadata_only,
            reassembly: !self.metadata_only && !self.no_reassemble,
        };
        let config = self
            .settings
            .config()?
            .stages(stages)
            .triage(!self.no_triage)
            .range(self.range)
            .build()
            .context("invalid scan settings")?;
        run_scan(ScanRequest {
            source: self.source,
            map: self.settings.map,
            out: self.out,
            config,
            resume_from: None,
        })
    }
}

#[derive(Args)]
struct AcquireArgs {
    /// Block device or image file to copy (opened read-only).
    source: PathBuf,
    /// Path of the raw image to create, or of the one to go on with. Must be
    /// an ordinary file, and must not be on the source's own disk. The map
    /// is written beside it, with `.map` behind the name.
    #[arg(long)]
    to: PathBuf,
    /// How often each sector that could not be read is tried again, after
    /// everything else was read.
    #[arg(long, value_name = "TIMES", default_value_t = DEFAULT_RETRIES)]
    retries: u32,
}

impl AcquireArgs {
    fn run(self) -> anyhow::Result<()> {
        let acquisition = Acquisition::open(&self.source, &self.to, self.retries)?;
        console::copying(&acquisition);
        let stop = Arc::new(AtomicBool::new(false));
        let requested = Arc::clone(&stop);
        console::on_key(move |key| {
            if key == "q" {
                requested.store(true, Ordering::Release);
            }
        });
        let status = Status::new();
        let finished = acquisition.run(|progress| status.copying(progress), &|| {
            stop.load(Ordering::Acquire)
        });
        status.finish();
        console::acquired(&finished?);
        Ok(())
    }
}

#[derive(Args)]
struct ReportArgs {
    /// Session directory a previous scan wrote.
    session: PathBuf,
    #[command(flatten)]
    filter: Filter,
    /// Print the whole list rather than the head of it, and with `--lost`
    /// every file.
    #[arg(long)]
    all: bool,
    /// Print the pictures and films that did not come back.
    #[arg(long, conflicts_with = "Filter")]
    lost: bool,
}

impl ReportArgs {
    fn run(self) -> anyhow::Result<()> {
        let manifest = jobs::read_manifest(&self.session)?;
        if self.lost {
            console::lost(&manifest, self.all);
        } else {
            console::manifest(&manifest, &self.filter, self.all);
        }
        Ok(())
    }
}

#[derive(Args)]
struct ReassembleArgs {
    /// Session directory a previous scan wrote.
    #[arg(long)]
    from: PathBuf,
    /// The same medium that scan read.
    source: PathBuf,
    /// Directory to write the recovered images into. Must not hold the
    /// results of an earlier run.
    #[arg(long)]
    out: PathBuf,
    #[command(flatten)]
    settings: Settings,
}

impl ReassembleArgs {
    fn run(self) -> anyhow::Result<()> {
        let earlier = jobs::read_manifest(&self.from)?;
        let broken = earlier.fragmentation.len();
        let leftovers = earlier.leftovers.as_ref().map_or(0, Vec::len);
        ensure!(
            broken + leftovers > 0,
            "{} records nothing to search again, neither images that break off nor data of \
             others; it was written by a scan that found none, or by a version of this tool that \
             did not record them",
            self.from.display()
        );
        console::resuming(broken, leftovers);
        let stages = Stages {
            filesystem: false,
            ..Stages::default()
        };
        let config = self
            .settings
            .config()?
            .stages(stages)
            .build()
            .context("invalid scan settings")?;
        run_scan(ScanRequest {
            source: self.source,
            map: self.settings.map,
            out: self.out,
            config,
            resume_from: Some(earlier),
        })
    }
}

#[derive(Args)]
struct ExportArgs {
    /// Session directory a previous scan wrote.
    #[arg(long)]
    from: PathBuf,
    /// Directory to copy into. Created if it does not exist; must not hold
    /// the results of an earlier run or export.
    #[arg(long)]
    to: PathBuf,
    /// SHA-256 of an artifact to export, or an unambiguous prefix of it.
    /// Repeatable. Exports everything when omitted.
    #[arg(long = "sha256")]
    hashes: Vec<String>,
    #[command(flatten)]
    filter: Filter,
}

impl ExportArgs {
    fn run(self) -> anyhow::Result<()> {
        let report = jobs::export(&self.from, &self.to, &self.hashes, &self.filter)?;
        console::exported(&report);
        ensure!(
            report.tampered.is_empty(),
            "{} artifacts changed since the scan and were not exported",
            report.tampered.len()
        );
        Ok(())
    }
}

/// What a scan and a new search of one both let a person choose.
#[derive(Args)]
struct Settings {
    /// Worker threads. Defaults to the machine's available parallelism.
    #[arg(long, short)]
    jobs: Option<NonZeroUsize>,
    /// Smallest long side, in pixels, an image is written to disk for; 0 writes
    /// everything.
    ///
    /// A used disk holds far more derived images than photographs: icons,
    /// avatars and above all the thumbnail caches desktops keep. They are
    /// small. Everything below the floor is still examined, hashed and recorded
    /// in the manifest with its extents and its dimensions, so the account of
    /// the medium stays complete and a rerun with a lower floor produces the
    /// files; what changes is what lands in the output directory.
    ///
    /// The thumbnail of a photograph that did not come back whole is written all
    /// the same, when the photograph itself was large enough.
    #[arg(long, value_name = "PIXELS", default_value_t = DEFAULT_MIN_LONG_SIDE)]
    min_long_side: u32,
    /// How long fragment reassembly may search, in seconds; 0 searches every
    /// candidate however long it takes.
    ///
    /// Reassembly is the stage that recovers images the medium stored in
    /// pieces, and it is a search: each candidate costs decode attempts until
    /// it finds its remainder or exhausts the region. The budget bounds the
    /// stage, not the scan, and when it runs out the report says so rather than
    /// implying the medium held nothing more.
    #[arg(long, value_name = "SECONDS", default_value_t = DEFAULT_REASSEMBLY_BUDGET.as_secs())]
    reassembly_budget: u64,
    /// A photograph from the camera whose photographs are missing.
    ///
    /// A piece of a photograph whose header was written over is shown with the
    /// header of another one, and a scan takes those of the photographs that come
    /// back. When none of that camera does, name one that was kept elsewhere: a
    /// JPEG as the camera wrote it, not a copy that a program saved again.
    #[arg(long, value_name = "IMAGE")]
    reference: Option<PathBuf>,
    /// The map of the copy that made this image, as `argos acquire` and GNU
    /// `ddrescue` write it. What the copy did not read then counts as damage.
    ///
    /// Only for a map in another place or under another name: `hd.img.map` and
    /// `hd.map` beside `hd.img` are found without it.
    #[arg(long, value_name = "FILE")]
    map: Option<PathBuf>,
    /// Render a small preview of every artifact that decodes, into a
    /// `previews/` subdirectory. Previews are derived files, reproducible from
    /// the artifacts, and no part of the recovery depends on them.
    #[arg(long)]
    previews: bool,
}

impl Settings {
    fn config(&self) -> anyhow::Result<ScanConfigBuilder> {
        let mut config = ScanConfig::builder()
            .min_long_side(self.min_long_side)
            .reassembly_budget(jobs::reassembly_budget(self.reassembly_budget))
            .previews(self.previews);
        if let Some(jobs) = self.jobs {
            config = config.workers(jobs);
        }
        if let Some(reference) = &self.reference {
            config = config.reference(jobs::read_reference(reference)?);
        }
        Ok(config)
    }
}

/// Which pictures of a session are meant: those that meet every condition given.
#[derive(Args, Default, PartialEq, Eq)]
struct Filter {
    /// Only pictures at least this many pixels on their long side.
    #[arg(long, value_name = "PIXELS")]
    min_long_side: Option<u32>,
    /// Only pictures standing at least this strongly.
    ///
    /// In increasing order: `cache-neighbour`, `unremarkable`, `photograph-sized`,
    /// `dated`, `camera-named`. `--standing dated` is the narrow "pictures that say
    /// when they were taken" set; `--standing photograph-sized` is the wide net.
    #[arg(long, value_name = "STANDING")]
    standing: Option<Standing>,
    /// Only pictures whose recorded camera make or model contains this text,
    /// matched without regard to case.
    #[arg(long, value_name = "TEXT")]
    camera: Option<String>,
    /// Only pictures taken at or after this date, as EXIF stores it:
    /// `YYYY:MM:DD HH:MM:SS`, or any prefix: `2009` is that whole year.
    #[arg(long, value_name = "DATE")]
    taken_from: Option<String>,
    /// Only pictures taken at or before this date, on the same terms as
    /// `--taken-from`.
    #[arg(long, value_name = "DATE")]
    taken_until: Option<String>,
}

impl Filter {
    /// Whether `record` meets every condition.
    fn matches(&self, record: &ArtifactRecord) -> bool {
        let long_side = long_side(record);
        let is_large_enough = self
            .min_long_side
            .is_none_or(|floor| long_side == 0 || long_side >= floor);
        let stands_enough = self
            .standing
            .is_none_or(|floor| standing_of(record) >= floor);
        let is_from_camera = self.camera.as_ref().is_none_or(|camera| {
            let wanted = camera.to_lowercase();
            [&record.camera_make, &record.camera_model]
                .into_iter()
                .flatten()
                .any(|name| name.to_lowercase().contains(&wanted))
        });
        let taken = record.taken.as_deref();
        let is_late_enough = self
            .taken_from
            .as_deref()
            .is_none_or(|from| taken.is_some_and(|taken| taken >= from));
        let is_early_enough = self.taken_until.as_deref().is_none_or(|until| {
            taken.is_some_and(|taken| taken <= until || taken.starts_with(until))
        });
        is_large_enough && stands_enough && is_from_camera && is_late_enough && is_early_enough
    }
}

/// The part of a medium a job covers.
type ByteBounds = (Bound<ByteOffset>, Bound<ByteOffset>);

/// Parses `START..END`, where either end can be left out.
///
/// Underscores separate digits, because a person copies these from a report:
/// `53_350_498_304` is where a photograph was found. Anything else is refused
/// and never read generously, or the wrong part of a medium would be scanned
/// and reported as the right one.
fn parse_range(text: &str) -> anyhow::Result<ByteBounds> {
    let (start, end) = text
        .split_once("..")
        .with_context(|| format!("{text} is not a range: write it as START..END or START.."))?;
    Ok((
        parse_offset(start)?.map_or(Bound::Unbounded, Bound::Included),
        parse_offset(end)?.map_or(Bound::Unbounded, Bound::Excluded),
    ))
}

fn parse_offset(text: &str) -> anyhow::Result<Option<ByteOffset>> {
    let digits = text.trim().replace('_', "");
    if digits.is_empty() {
        return Ok(None);
    }
    let hexadecimal = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"));
    let offset = match hexadecimal {
        Some(digits) => u64::from_str_radix(digits, 16),
        None => digits.parse(),
    };
    let offset = offset.with_context(|| format!("{text} is not a byte offset"))?;
    Ok(Some(ByteOffset::new(offset)))
}

/// Runs one scan, listening to the keys that pause and stop it.
///
/// `q` stops the search and lets the run write what it found; a second one,
/// while it writes, stops that too.
fn run_scan(request: ScanRequest) -> anyhow::Result<()> {
    let scan = Scan::open(request)?;
    console::opened(&scan);
    let session = scan.session.clone();
    console::on_key(move |key| match key {
        "p" => session.pause(),
        "r" => session.resume(),
        "q" => session.cancel(),
        _ => {}
    });
    let status = Status::new();
    let finished = scan.run(&status);
    status.finish();

    let finished = finished?;
    console::finished(&finished);
    // After the account of what was written, never instead of it.
    finished
        .outcome
        .context("the scan failed; the manifest describes what reached the output directory")?;
    Ok(())
}

/// Locks `mutex` whatever happened to the thread that held it last. What this
/// program protects with one is a line on a screen or the hour of a message,
/// and a job goes on without either.
fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
