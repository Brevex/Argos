//! Pixels from entropy-coded fragments no header reaches.
//!
//! A fragment of a JPEG whose header is gone is undecodable in principle: the
//! Huffman tables, the sampling factors and the frame geometry live in the
//! header and nothing in the fragment states them. The published attack
//! estimates them from a corpus wide enough to cover the camera in question
//! (Uzun & Sencar, *Carving Orphaned JPEG File Fragments*, IEEE TIFS 10(8),
//! 2015). When a file from the same batch survives they are not estimated but
//! known: one camera at one setting writes one header, so a sibling's header
//! *is* the lost file's header, and [`Reference`] lends it.
//!
//! This is deliberately **not** a stage of the scan. What it produces is pixels
//! in a container this tool built: the frame size is the reference's, each
//! strip's position inside it is unknown, and those bytes in that order never
//! lay on the medium. A scan's artifacts are files the medium held; these are
//! not, and they carry [`Confidence::Grafted`] to say so
//! (`A-CONFIDENCE-HONEST`).

use std::fmt;
use std::io::{Read, Seek, SeekFrom};

use super::blocks::{self, BlockClass};
use super::entropy;
use super::reassemble::restart_points;
use crate::finding::{ByteOffset, Confidence};

/// Start of image.
const MARKER_SOI: u8 = 0xD8;
/// End of image.
const MARKER_EOI: u8 = 0xD9;
/// Start of scan: the last segment before the entropy-coded data.
const MARKER_SOS: u8 = 0xDA;
/// Baseline sequential frame.
const MARKER_SOF0: u8 = 0xC0;
/// Extended sequential frame, Huffman-coded.
const MARKER_SOF1: u8 = 0xC1;

/// Markers that stand alone: no length field follows them.
///
/// `RST0..RST7`, `SOI`, `EOI` and `TEM`. Source: ITU-T T.81 Table B.1.
const STANDALONE: std::ops::RangeInclusive<u8> = 0xD0..=0xD9;

/// Largest reference header accepted, in bytes.
///
/// A JPEG header is tables and a frame declaration: four quantization tables,
/// eight Huffman tables and a scan header come to a few kilobytes, and EXIF
/// with an embedded thumbnail rarely passes 64 KiB. The bound is what stops a
/// crafted file from being read into memory in full before it is rejected
/// (`A-BOUNDED-ALLOC`), and is independent of any length the file states.
const MAX_HEADER_BYTES: usize = 1 << 20;

/// Why a candidate cannot serve as a reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The bytes do not begin with `SOI`.
    NotJpeg,
    /// The markers ran out before a scan began.
    NoScan,
    /// The frame is progressive, arithmetic-coded, lossless or hierarchical.
    ///
    /// Each scan of a progressive frame carries its own parameters, so a prefix
    /// of one does not decode the data of another. Offering one would produce
    /// confident nonsense.
    NotSequential,
    /// A segment's length field runs past the end of the candidate.
    Truncated,
    /// The header alone exceeds `MAX_HEADER_BYTES`.
    HeaderTooLarge,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotJpeg => "does not start with a JPEG signature",
            Self::NoScan => "has no scan, so it carries no tables to lend",
            Self::NotSequential => "is not a baseline or extended sequential frame",
            Self::Truncated => "declares a segment longer than the file",
            Self::HeaderTooLarge => "has a header larger than this tool will hold",
        })
    }
}

/// A candidate rejected as a reference, and where the reading stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReferenceError {
    /// What was wrong.
    pub fault: Fault,
    /// Offset within the candidate at which it was decided.
    pub at: ByteOffset,
}

impl fmt::Display for ReferenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the reference {} (at byte {})",
            self.fault,
            self.at.get()
        )
    }
}

impl std::error::Error for ReferenceError {}

/// The header a batch of images shares, taken verbatim from one of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    /// `SOI` through the end of the `SOS` segment, copied byte for byte.
    ///
    /// Never re-encoded: re-encoding is a chance to write a table that differs
    /// from the one the camera wrote, and that it does not is the whole value
    /// of a reference.
    prefix: Box<[u8]>,
    /// Frame dimensions the reference declares, width then height.
    dimensions: (u16, u16),
}

impl Reference {
    /// Reads the header of `candidate`, which must be a whole sequential JPEG.
    ///
    /// # Errors
    ///
    /// [`ReferenceError`] when the candidate is not a JPEG, is progressive or
    /// arithmetic-coded, declares a segment past its own end, or carries a
    /// header beyond `MAX_HEADER_BYTES`. Every one of these is a statement
    /// about the file the examiner chose, not about the medium.
    pub fn read(candidate: &[u8]) -> Result<Self, ReferenceError> {
        let fail = |fault, at: usize| ReferenceError {
            fault,
            at: ByteOffset::new(at as u64),
        };
        if candidate.first() != Some(&0xFF) || candidate.get(1) != Some(&MARKER_SOI) {
            return Err(fail(Fault::NotJpeg, 0));
        }

        let mut at = 2_usize;
        let mut dimensions = None;
        loop {
            if at >= MAX_HEADER_BYTES {
                return Err(fail(Fault::HeaderTooLarge, at));
            }
            // Fill bytes are legal between segments; skip them one at a time.
            let Some(&byte) = candidate.get(at) else {
                return Err(fail(Fault::NoScan, at));
            };
            if byte != 0xFF {
                return Err(fail(Fault::NoScan, at));
            }
            let Some(&marker) = candidate.get(at + 1) else {
                return Err(fail(Fault::NoScan, at + 1));
            };
            if marker == 0xFF {
                at += 1;
                continue;
            }
            if STANDALONE.contains(&marker) || marker == MARKER_EOI {
                return Err(fail(Fault::NoScan, at));
            }

            let Some(length) = segment_length(candidate, at + 2) else {
                return Err(fail(Fault::Truncated, at + 2));
            };
            let end = at
                .checked_add(2)
                .and_then(|start| start.checked_add(length))
                .ok_or_else(|| fail(Fault::Truncated, at))?;
            if end > candidate.len() {
                return Err(fail(Fault::Truncated, at));
            }

            match marker {
                MARKER_SOF0 | MARKER_SOF1 => {
                    // SOF payload: precision, height, width, component count.
                    let height =
                        be16(candidate, at + 5).ok_or_else(|| fail(Fault::Truncated, at))?;
                    let width =
                        be16(candidate, at + 7).ok_or_else(|| fail(Fault::Truncated, at))?;
                    dimensions = Some((width, height));
                }
                // Any other frame marker is a coding this tool cannot lend a
                // header for. T.81 Table B.1: 0xC0..=0xCF less DHT and DAC.
                0xC2 | 0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                    return Err(fail(Fault::NotSequential, at));
                }
                MARKER_SOS => {
                    let Some(dimensions) = dimensions else {
                        return Err(fail(Fault::NotSequential, at));
                    };
                    if end > MAX_HEADER_BYTES {
                        return Err(fail(Fault::HeaderTooLarge, end));
                    }
                    return Ok(Self {
                        prefix: candidate[..end].into(),
                        dimensions,
                    });
                }
                _ => {}
            }
            at = end;
        }
    }

    /// Frame dimensions the reference declares, width then height.
    #[must_use]
    pub const fn dimensions(&self) -> (u16, u16) {
        self.dimensions
    }

    /// The header bytes a graft prepends.
    #[must_use]
    pub fn prefix(&self) -> &[u8] {
        &self.prefix
    }

    /// Builds a decodable JPEG from this header and an orphan's entropy bytes.
    ///
    /// The result is **pixels, not a file**. The frame declares the reference's
    /// dimensions, the strip's position inside that frame is unknown, and these
    /// bytes in this order never existed on the medium. A caller reports one at
    /// the weakest tier, naming the reference it was grafted onto, and never as
    /// a recovered file (`A-CONFIDENCE-HONEST`).
    #[must_use]
    pub fn graft(&self, entropy: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.prefix.len() + entropy.len() + 2);
        out.extend_from_slice(&self.prefix);
        out.extend_from_slice(entropy);
        out.extend_from_slice(&[0xFF, MARKER_EOI]);
        out
    }
}

/// Big-endian `u16` at `at`, or `None` if it does not fit.
fn be16(bytes: &[u8], at: usize) -> Option<u16> {
    let pair = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes([pair[0], pair[1]]))
}

/// Payload length of the segment whose length field starts at `at`.
///
/// The field counts itself, so a segment shorter than its own field is
/// malformed and reads as no length at all.
fn segment_length(bytes: &[u8], at: usize) -> Option<usize> {
    let declared = usize::from(be16(bytes, at)?);
    (declared >= 2).then_some(declared)
}

/// Bytes read from the medium at a time.
const READ_BYTES: usize = 4 * 1024 * 1024;

/// The last of the eight restart markers, `RST7`. Source: ITU-T T.81 Table B.1.
///
/// The eight are cyclic, so this is the one a graft enters after: the marker
/// following it is `RST0`, which is what a decoder leaving `SOS` expects.
const MARKER_RST7: u8 = 0xD7;

/// Most consecutive image-bearing blocks treated as one orphan.
///
/// A longer run is not one strip of one photograph but a stretch of medium
/// dense in entropy data, and grafting all of it draws stitched-together
/// nonsense rather than a picture. Bounded independently of anything read from
/// the medium (`A-BOUNDED-ALLOC`).
const MAX_RUN_BLOCKS: usize = 512;

/// Smallest run worth entering, in blocks.
///
/// Below this there is not enough entropy data to draw rows a person could
/// recognise, and every one costs a decode.
const MIN_RUN_BLOCKS: usize = 4;

/// Fewest MCUs a graft must decode before it is reported.
///
/// A graft is a fragment from the middle of a scan, so it can never fill the
/// reference's frame and its tail is always cut mid-MCU: the strict pixel
/// decoder rejects it by design, because for a whole file "ends where its frame
/// says" is what turns *decoded* into evidence. The entropy decoder is the
/// oracle instead — the one the reassembly search already answers to — and what
/// it measures is how many MCUs genuinely decoded before the stream stopped
/// being this picture. Sixty-four is eight rows of an eight-MCU-wide frame:
/// enough picture to recognise, and far more than a run of plausible bytes
/// decodes by accident (`M-DOCUMENTED-MAGIC`).
const MIN_MCUS: u32 = 64;

/// Pixels recovered from a fragment that had no header of its own.
#[derive(Clone, Debug)]
pub struct Grafted {
    /// Where the entropy data was entered, on the medium. Real, and the only
    /// part of this artifact that locates anything.
    pub at: ByteOffset,
    /// Medium bytes the graft consumed, from `at`.
    pub len: u64,
    /// Reference header, medium bytes, `EOI`.
    pub bytes: Vec<u8>,
    /// Frame the reference declares, which is not this strip's own size.
    pub dimensions: (u32, u32),
    /// MCUs the entropy decoder accounted for before the stream stopped.
    ///
    /// How much picture this carries. The frame is the reference's, so this is
    /// the only number that describes the strip itself.
    pub mcus: u32,
    /// Always [`Confidence::Grafted`]: the floor, because the container is
    /// this tool's and only the pixels are the medium's.
    pub confidence: Confidence,
}

/// Sweeps `range` of `view`, grafting every orphaned run onto `reference`.
///
/// `entered` counts runs a restart marker let it try; the returned artifacts
/// are the ones that decoded to a picture. A run the medium refuses is skipped
/// and nothing is fabricated for it.
pub fn sweep<V: Read + Seek>(
    view: &mut V,
    range: std::ops::Range<u64>,
    reference: &Reference,
    mut found: impl FnMut(Grafted),
) -> usize {
    let mut entered = 0_usize;
    let mut buf = vec![0_u8; READ_BYTES];
    let mut at = range.start;

    while at < range.end {
        let take = READ_BYTES.min(usize::try_from(range.end - at).unwrap_or(READ_BYTES));
        let window = &mut buf[..take];
        if view.seek(SeekFrom::Start(at)).is_err() || view.read_exact(window).is_err() {
            at = at.saturating_add(take as u64);
            continue;
        }
        for run in orphan_runs(window) {
            entered += 1;
            if let Some(grafted) = graft_run(reference, window, at, &run) {
                found(grafted);
            }
        }
        at = at.saturating_add(take as u64);
    }
    entered
}

/// Ranges inside `window` that look like JPEG entropy data.
///
/// Only `JpegStream` counts. The other classes a block can carry — deflate,
/// undifferentiated high entropy — are not JPEG scan data, and entering one
/// draws a frame of noise the decoder happens to accept.
fn orphan_runs(window: &[u8]) -> Vec<std::ops::Range<usize>> {
    let block = blocks::BLOCK_BYTES;
    let mut runs = Vec::new();
    let mut current: Option<std::ops::Range<usize>> = None;
    let long_enough =
        |run: &std::ops::Range<usize>| (run.end - run.start) / block >= MIN_RUN_BLOCKS;

    for (index, chunk) in window.chunks_exact(block).enumerate() {
        let is_scan = blocks::classify(chunk).class == BlockClass::JpegStream;
        let start = index * block;
        let full = current
            .as_ref()
            .is_some_and(|run| (run.end - run.start) / block >= MAX_RUN_BLOCKS);
        if is_scan
            && !full
            && let Some(run) = current.as_mut()
        {
            run.end = start + block;
            continue;
        }
        if let Some(run) = current.take()
            && long_enough(&run)
        {
            runs.push(run);
        }
        if is_scan {
            current = Some(start..start + block);
        }
    }
    if let Some(run) = current
        && long_enough(&run)
    {
        runs.push(run);
    }
    runs
}

/// Enters `run` at its first restart marker and grafts it onto `reference`.
///
/// `None` when the run holds no restart marker — there is then no offset at
/// which a decoder's predictors are known, and none can be invented for it —
/// or when the graft decodes to nothing a person would call a picture.
fn graft_run(
    reference: &Reference,
    window: &[u8],
    window_at: u64,
    run: &std::ops::Range<usize>,
) -> Option<Grafted> {
    let bytes = window.get(run.clone())?;
    // Not any restart marker: the one after which the cadence lines up. A
    // decoder leaving `SOS` counts one interval and then expects `RST0`, so
    // entering after `RST5` presents it `RST6` and the stream breaks at the
    // first marker it meets. Entering after `RST7` is the only offset whose
    // next marker is the one the decoder is waiting for.
    let entry = restart_points(bytes, ByteOffset::new(0))
        .into_iter()
        .filter_map(|point| usize::try_from(point.get()).ok())
        .find(|&point| bytes.get(point.wrapping_sub(1)) == Some(&MARKER_RST7))?;
    let entropy = bytes.get(entry..)?;

    let grafted = reference.graft(entropy);
    let mut scratch = super::Scratch::new();
    let outcome = entropy::scan(
        &mut std::io::Cursor::new(&grafted),
        ByteOffset::new(0),
        grafted.len() as u64,
        &mut scratch,
    )
    .ok()?;
    if outcome.mcus_decoded < MIN_MCUS {
        return None;
    }
    Some(Grafted {
        at: ByteOffset::new(
            window_at
                .saturating_add(run.start as u64)
                .saturating_add(entry as u64),
        ),
        len: entropy.len() as u64,
        dimensions: (outcome.width, outcome.height),
        mcus: outcome.mcus_decoded,
        bytes: grafted,
        confidence: Confidence::Grafted,
    })
}
