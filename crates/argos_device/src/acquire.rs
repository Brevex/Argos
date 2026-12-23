//! Copying a medium into a raw image.
//!
//! A scan reads the whole surface, and on a medium that is failing any pass
//! may be the last. A copy takes one, and is scanned as often as needed.
//!
//! The first pass reads in large steps and skips the ones that fail, so a
//! dying medium gives up its healthy majority quickly. The second goes back to
//! the steps that failed, one sector at a time. This is what `ddrescue` does. A
//! sector that still cannot be read is zeros in the image and an entry in the
//! [`Report`]: the zeros hold its place and are never presented as data.

use std::io::{self, Seek, SeekFrom, Write};

use crate::{Lba, SectorRange, Source};

/// Sectors read at once in the first pass.
///
/// 64 KiB of 512-byte sectors: enough to keep a healthy disk near its full
/// speed, and little to read again one by one when a step fails.
const STEP_SECTORS: usize = 128;

/// Most reports of progress one pass makes.
///
/// A medium of two billion sectors must not make two billion calls. At this
/// many a bar still moves in steps too small to see.
const PROGRESS_STEPS: u64 = 200;

/// How far a copy has got.
///
/// The two passes count different things: the first the medium, the second only
/// what the first could not read. One figure for both would need a rate of
/// exchange between a healthy sector and a dying one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Progress {
    /// First pass: `done` of `total` sectors passed.
    Swept {
        /// Sectors the pass has gone over.
        done: u64,
        /// Sectors the medium holds.
        total: u64,
    },
    /// Second pass: `done` of `total` suspect sectors tried one by one.
    Refined {
        /// Suspect sectors tried.
        done: u64,
        /// Suspect sectors the first pass left behind.
        total: u64,
    },
}

/// How much of the medium is in the image, and exactly what is not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    sector_count: u64,
    unreadable: Vec<SectorRange>,
    not_attempted: u64,
}

impl Report {
    /// Total sectors of the source medium.
    #[must_use]
    pub fn sector_count(&self) -> u64 {
        self.sector_count
    }

    /// Sectors recovered into the image.
    ///
    /// Neither what the medium refused nor what a stopped run never reached.
    /// Counting either as recovered would overstate the copy
    /// (`A-CONFIDENCE-HONEST`).
    ///
    /// # Panics
    ///
    /// Panics if the two together claim more sectors than the medium has: a
    /// wrong number must never reach a report.
    #[must_use]
    pub fn recovered_sectors(&self) -> u64 {
        let refused: u64 = self.unreadable.iter().map(|range| range.sectors).sum();
        self.sector_count
            .checked_sub(refused.saturating_add(self.not_attempted))
            .unwrap_or_else(|| {
                panic!(
                    "{refused} sectors refused and {} not attempted on a medium of {}",
                    self.not_attempted, self.sector_count
                )
            })
    }

    /// Sectors the run never settled, because it was stopped first.
    ///
    /// Apart from [`Report::unreadable`], which is what the *medium* refused. A
    /// run stopped by its operator says nothing about the medium, and counting
    /// the two together would report a cancelled copy as a damaged disk.
    #[must_use]
    pub fn not_attempted(&self) -> u64 {
        self.not_attempted
    }

    /// Whether the run was stopped before it covered the medium.
    #[must_use]
    pub fn stopped_early(&self) -> bool {
        self.not_attempted > 0
    }

    /// Runs that could not be read, which are zeros in the image. In order, and
    /// with a sector that could be read between any two.
    #[must_use]
    pub fn unreadable(&self) -> &[SectorRange] {
        &self.unreadable
    }

    /// Whether every sector of the medium was recovered.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.unreadable.is_empty() && self.not_attempted == 0
    }
}

/// Copies all of `src` into `dest`, from byte zero of it.
///
/// `progress` hears how each pass advances, at most a couple of hundred times.
/// `cancelled` is asked before every read, so a stop takes effect within one.
/// What was copied before it stays copied, and the report says what was not.
///
/// `dest` must not lie on the medium behind `src`, which this cannot tell: see
/// [`overlap`](crate::disks::overlap).
///
/// # Errors
///
/// Fails when `dest` cannot be written. Damage to the source is what the
/// report is for.
pub fn run<W: Write + Seek>(
    src: &mut Source,
    dest: &mut W,
    progress: &mut dyn FnMut(Progress),
    cancelled: &dyn Fn() -> bool,
) -> io::Result<Report> {
    let sector_size = src.geometry().sector_size().get();
    let sector_bytes = sector_size as usize;
    let sector_count = src.geometry().sector_count();
    let mut buf = vec![0_u8; STEP_SECTORS * sector_bytes];

    let mut suspects = Vec::new();
    let mut swept = 0;
    let mut next = 0;
    dest.seek(SeekFrom::Start(0))?;
    while swept < sector_count && !cancelled() {
        let left = usize::try_from(sector_count - swept).unwrap_or(usize::MAX);
        let sectors = STEP_SECTORS.min(left);
        let step = &mut buf[..sectors * sector_bytes];
        if src.read_at(Lba::new(swept), step).is_err() {
            step.fill(0);
            suspects.push(SectorRange::new(Lba::new(swept), sectors as u64));
        }
        dest.write_all(step)?;
        swept += sectors as u64;
        if is_due(&mut next, swept, sector_count) {
            progress(Progress::Swept {
                done: swept,
                total: sector_count,
            });
        }
    }

    // A suspect that is not tried again is neither recovered nor refused.
    let total = suspects.iter().map(|range| range.sectors).sum();
    let mut report = Report {
        sector_count,
        unreadable: Vec::new(),
        not_attempted: sector_count - swept + total,
    };
    if swept == sector_count {
        let mut next = 0;
        let sectors = suspects.iter().flat_map(|range| {
            let start = range.start.get();
            start..start + range.sectors
        });
        let one = &mut buf[..sector_bytes];
        for (done, sector) in (1..).zip(sectors) {
            if cancelled() {
                break;
            }
            if src.read_at(Lba::new(sector), one).is_ok() {
                dest.seek(SeekFrom::Start(sector * u64::from(sector_size)))?;
                dest.write_all(one)?;
            } else {
                add(&mut report.unreadable, Lba::new(sector));
            }
            report.not_attempted -= 1;
            if is_due(&mut next, done, total) {
                progress(Progress::Refined { done, total });
            }
        }
    }

    dest.seek(SeekFrom::End(0))?;
    dest.flush()?;
    Ok(report)
}

/// Whether a pass that has done `done` of `total` sectors should say so.
///
/// `next` is where it last decided to speak again. A step rarely ends exactly
/// there, so what counts is having passed it.
fn is_due(next: &mut u64, done: u64, total: u64) -> bool {
    if done < *next && done < total {
        return false;
    }
    *next = done + total.div_ceil(PROGRESS_STEPS);
    true
}

/// Adds `sector`, which is past all of `runs`, to the last of them if it is
/// the next one.
fn add(runs: &mut Vec<SectorRange>, sector: Lba) {
    match runs.last_mut() {
        Some(last) if last.end() == Some(sector) => last.sectors += 1,
        _ => runs.push(SectorRange::new(sector, 1)),
    }
}
