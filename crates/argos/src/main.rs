//! Argos on the command line: every capability the tool has, with no window
//! needed for any of them (`A-CLI-FIRST`).
//!
//! This file defines the commands and joins each to what does its work:
//! [`jobs`] reads media, [`results`] reads finished sessions, [`serve`] talks
//! to a window, and [`console`] is the only one that prints.

#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

mod console;
mod jobs;
mod results;
mod serve;

use std::num::NonZeroUsize;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, ensure};
use argos_engine::finding::ByteOffset;
use argos_engine::triage::Standing;
use argos_engine::{
    DEFAULT_MIN_LONG_SIDE, DEFAULT_REASSEMBLY_BUDGET, ScanConfig, ScanConfigBuilder, Stages,
};
use clap::{Args, Parser, Subcommand};
use mimalloc::MiMalloc;

use crate::console::Status;
use crate::jobs::{Acquisition, Earlier, Graft, Request, Scan};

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
    Scan {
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
        /// A photograph from the same batch as what is missing, whose header
        /// is lent to fragments that have none.
        ///
        /// After the scan, sweeps for entropy-coded fragments no header
        /// reaches and writes what decodes into a `grafted/` subdirectory.
        /// Those are pixels in a header this tool supplied, not files the
        /// medium held, which is why they land apart from the artifacts and in
        /// no manifest. See the `graft` command.
        #[arg(long, value_name = "IMAGE")]
        reference: Option<PathBuf>,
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
        range: Range,
    },
    /// Copy a medium into a raw image, then scan the image instead of the disk.
    ///
    /// A scan reads the whole surface, and every rerun reads it again. On a
    /// medium that is failing, each pass is one it may not survive, and the
    /// sectors lost are lost for good. A disk worth recovering from is a disk
    /// worth reading exactly once.
    ///
    /// The sweep skips over failing regions to get the healthy majority off
    /// quickly, then revisits each one sector by sector. Whatever stays
    /// unreadable is zero-filled in the image and listed at the end: those
    /// zeroes are placeholders, never presented as data that was read.
    ///
    /// `q` followed by Enter stops the copy; what was copied so far stays.
    Acquire {
        /// Block device or image file to copy (opened read-only).
        source: PathBuf,
        /// Path of the raw image to create. Must not already exist, must be an
        /// ordinary file, and must not be on the source's own disk.
        #[arg(long)]
        to: PathBuf,
    },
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
    /// then the ones carrying a capture date, then photograph-sized frames,
    /// and last the entries found among same-sized neighbours, the layout a
    /// thumbnail cache has. A scan of a used disk records hundreds of
    /// thousands of artifacts, so only the head of that list is printed unless
    /// `--all` is given; the manifest holds every one of them either way.
    ///
    /// With `--lost` it prints instead what did not come back: the pictures and
    /// films that a file system still names, by the folder they were in. The
    /// folders with the most bytes come first, because photographs are large.
    Report {
        /// Session directory a previous scan wrote.
        session: PathBuf,
        /// Print the whole list rather than the head of it, and with `--lost`
        /// every file.
        #[arg(long)]
        all: bool,
        /// Print the pictures and films that did not come back.
        #[arg(long)]
        lost: bool,
    },
    /// Search a previous scan's fragmentation points again, without reading
    /// the whole medium a second time.
    ///
    /// A scan of a large disk spends its hours sweeping the surface and driving
    /// every signature hit through a state machine. Both establish the same
    /// fragmentation points every time, and the manifest records them, so
    /// trying a longer budget, a lower size floor or a newer search costs
    /// minutes rather than another overnight run.
    ///
    /// The medium is still read: every extent this reports is fetched back and
    /// hashed exactly as a scan's is.
    Reassemble {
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
    },
    /// Recover pixels from JPEG fragments whose header is gone, by lending
    /// them the header of a photograph from the same batch.
    ///
    /// A fragment with no header decodes against nothing: the tables and the
    /// frame geometry live in the header. Point this at one of the photographs
    /// the medium already gave back (same camera, same batch) and it lends
    /// that header to fragments that have none, entering them where a restart
    /// marker resets the decoder.
    ///
    /// What comes out is pixels, not files. The frame size is the reference's,
    /// each strip's position inside it is unknown, and those bytes in that
    /// order never lay on the medium. That is why this is its own command and
    /// its own output directory: a scan's artifacts are files the medium held,
    /// and these are not.
    ///
    /// `q` followed by Enter stops the sweep; what was written so far stays.
    Graft {
        /// The medium to read.
        source: PathBuf,
        /// A whole baseline JPEG from the same batch as what is missing.
        #[arg(long)]
        reference: PathBuf,
        /// Directory to write the grafted pictures into.
        #[arg(long)]
        out: PathBuf,
        /// Byte range of the medium to sweep, as `START..END`.
        #[arg(long, value_name = "START..END", default_value = "..", value_parser = parse_range)]
        range: Range,
    },
    /// Copy artifacts out of a session directory, verifying each hash.
    ///
    /// An artifact whose stored bytes no longer reproduce the digest the scan
    /// recorded is reported and *not* copied.
    Export {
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
        /// Export only pictures at least this many pixels on their long side.
        #[arg(long, value_name = "PIXELS")]
        min_long_side: Option<u32>,
        /// Export only pictures standing at least this strongly.
        ///
        /// In increasing order: `cache-neighbour`, `unremarkable`,
        /// `photograph-sized`, `dated`, `camera-named`. `--standing dated`
        /// is the narrow "pictures that say when they were taken" set;
        /// `--standing photograph-sized` is the wide net.
        #[arg(long, value_name = "STANDING")]
        standing: Option<Standing>,
        /// Export only pictures whose recorded camera make or model contains
        /// this text, matched without regard to case.
        #[arg(long, value_name = "TEXT")]
        camera: Option<String>,
        /// Export only pictures taken at or after this date, as EXIF stores it:
        /// `YYYY:MM:DD HH:MM:SS`, or any prefix: `2009` is that whole year.
        #[arg(long, value_name = "DATE")]
        taken_from: Option<String>,
        /// Export only pictures taken at or before this date, on the same
        /// terms as `--taken-from`.
        #[arg(long, value_name = "DATE")]
        taken_until: Option<String>,
    },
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
    /// Render a small preview of every artifact that decodes, into a
    /// `previews/` subdirectory. Previews are derived files, reproducible from
    /// the artifacts, and no part of the recovery depends on them.
    #[arg(long)]
    previews: bool,
}

impl Settings {
    fn config(&self) -> ScanConfigBuilder {
        let config = ScanConfig::builder()
            .min_long_side(self.min_long_side)
            .reassembly_budget(jobs::budget(self.reassembly_budget))
            .previews(self.previews);
        match self.jobs {
            Some(jobs) => config.workers(jobs),
            None => config,
        }
    }
}

/// The part of a medium a job covers.
type Range = (Bound<ByteOffset>, Bound<ByteOffset>);

/// Parses `START..END`, where either end can be left out.
///
/// Underscores separate digits, because a person copies these from a report:
/// `53_350_498_304` is where a photograph was found. Anything else is refused
/// and never read generously, or the wrong part of a medium would be scanned
/// and reported as the right one.
fn parse_range(text: &str) -> anyhow::Result<Range> {
    let (start, end) = text
        .split_once("..")
        .with_context(|| format!("{text} is not a range: write it as START..END or START.."))?;
    let offset = |part: &str| -> anyhow::Result<Option<ByteOffset>> {
        let digits = part.trim().replace('_', "");
        if digits.is_empty() {
            return Ok(None);
        }
        let hexadecimal = digits
            .strip_prefix("0x")
            .or_else(|| digits.strip_prefix("0X"));
        hexadecimal
            .map_or_else(|| digits.parse(), |digits| u64::from_str_radix(digits, 16))
            .map(|at| Some(ByteOffset::new(at)))
            .with_context(|| format!("{part} is not a byte offset"))
    };
    Ok((
        offset(start)?.map_or(Bound::Unbounded, Bound::Included),
        offset(end)?.map_or(Bound::Unbounded, Bound::Excluded),
    ))
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Scan {
            source,
            out,
            settings,
            carve_only,
            metadata_only,
            no_reassemble,
            no_triage,
            reference,
            range,
        } => {
            let stages = Stages {
                filesystem: !carve_only,
                carving: !metadata_only,
                reassembly: !metadata_only && !no_reassemble,
            };
            let config = settings
                .config()
                .stages(stages)
                .triage(!no_triage)
                .range(range)
                .build()
                .context("invalid scan settings")?;
            scan(Request {
                source,
                out,
                config,
                reference,
                resume_from: None,
            })
        }
        Command::Acquire { source, to } => acquire(&source, &to),
        Command::Serve => {
            serve::run();
            Ok(())
        }
        Command::Devices => {
            console::devices();
            Ok(())
        }
        Command::Report { session, all, lost } => {
            let manifest = results::read(&session)?;
            if lost {
                console::lost(&manifest, all);
            } else {
                console::manifest(&manifest, all);
            }
            Ok(())
        }
        Command::Reassemble {
            from,
            source,
            out,
            settings,
        } => reassemble(&from, source, out, &settings),
        Command::Graft {
            source,
            reference,
            out,
            range,
        } => graft(&source, &out, &reference, range),
        Command::Export {
            from,
            to,
            hashes,
            min_long_side,
            standing,
            camera,
            taken_from,
            taken_until,
        } => {
            let filter = results::Filter {
                hashes,
                min_long_side,
                standing,
                camera,
                taken_from,
                taken_until,
            };
            let exported = results::export(&from, &to, &filter)?;
            console::exported(&exported);
            ensure!(
                exported.tampered.is_empty(),
                "{} artifacts changed since the scan and were not exported",
                exported.tampered.len()
            );
            Ok(())
        }
    }
}

/// Runs one scan, listening to the keys that pause and stop it.
///
/// `q` stops the search and lets the run write what it found; a second one,
/// while it writes, stops that too.
fn scan(request: Request) -> anyhow::Result<()> {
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
    let finished = scan.run(&status, console::graft);
    status.finish();

    let finished = finished?;
    console::finished(&finished);
    // After the account of what was written, never instead of it.
    finished
        .outcome
        .context("the scan failed; the manifest describes what reached the output directory")?;
    Ok(())
}

/// Searches again what the session in `from` left in pieces.
fn reassemble(
    from: &Path,
    source: PathBuf,
    out: PathBuf,
    settings: &Settings,
) -> anyhow::Result<()> {
    let session = results::read(from)?;
    let earlier = Earlier {
        broken: session.fragmentation,
        lost_files: session.lost_files,
    };
    ensure!(
        !earlier.broken.is_empty(),
        "{} records no fragmentation points; it was written by a scan that found none, or by a \
         version of this tool that did not record them",
        from.display()
    );
    console::resuming(earlier.broken.len());
    let stages = Stages {
        filesystem: false,
        ..Stages::default()
    };
    scan(Request {
        source,
        out,
        config: settings
            .config()
            .stages(stages)
            .build()
            .context("invalid scan settings")?,
        reference: None,
        resume_from: Some(earlier),
    })
}

/// Copies a medium into a raw image.
fn acquire(source: &Path, to: &Path) -> anyhow::Result<()> {
    let acquisition = Acquisition::open(source, to)?;
    console::warnings(&acquisition.warnings);
    let stop = stop_on_q();
    let status = Status::new();
    let report = acquisition.run(|progress| status.copying(progress), &|| {
        stop.load(Ordering::Acquire)
    });
    status.finish();
    console::acquired(&report?);
    Ok(())
}

/// Lends the header of a surviving photograph to fragments that have none.
fn graft(source: &Path, out: &Path, reference: &Path, range: Range) -> anyhow::Result<()> {
    let config = ScanConfig::builder()
        .range(range)
        .build()
        .context("invalid sweep settings")?;
    let graft = Graft::open(source, out, reference, &config)?;
    console::reference(graft.reference.dimensions());
    console::warnings(&graft.warnings);
    let stop = stop_on_q();
    let grafts = graft.run(console::graft, &|| stop.load(Ordering::Acquire))?;
    console::grafted(grafts);
    Ok(())
}

/// A flag that a `q` typed at the terminal raises.
fn stop_on_q() -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let raised = Arc::clone(&stop);
    console::on_key(move |key| {
        if key == "q" {
            raised.store(true, Ordering::Release);
        }
    });
    stop
}

/// Locks `mutex` whatever happened to the thread that held it last. What this
/// program protects with one is a line on a screen or the hour of a message,
/// and a job goes on without either.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
