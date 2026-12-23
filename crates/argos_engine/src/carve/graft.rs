//! Pictures from pieces of a JPEG that lost its header.
//!
//! The Huffman tables, the sampling factors and the size of the frame are in
//! the header, and without them nothing of the rest can be decoded. The
//! published method estimates them from a large collection (Uzun & Sencar,
//! *Carving Orphaned JPEG File Fragments*, IEEE TIFS 10(8), 2015). When a
//! photograph from the same batch survives they are known: one camera at one
//! setting writes one header, and [`Reference`] lends it.
//!
//! What comes out is pixels in a frame this tool supplied. The size is that of
//! the reference, the place of each strip in it is unknown, and those bytes in
//! that order never lay on the medium. So this is no stage of a scan, whose
//! artifacts are files the medium held, and what it finds is
//! [`Confidence::Grafted`] (`A-CONFIDENCE-HONEST`).

use std::fmt;
use std::io::{Cursor, Read, Seek, SeekFrom};

use memchr::memmem;

use super::blocks::{self, BlockClass};
use super::{Bytes, entropy, jpeg};
use crate::finding::{ByteOffset, ByteRange, Confidence, MediumError};

/// Largest header a reference may have, in bytes. Its tables come to a few
/// kilobytes, and EXIF with a thumbnail rarely passes 64 KiB
/// (`A-BOUNDED-ALLOC`).
const MAX_HEADER_BYTES: usize = 1 << 20;

/// Why a candidate cannot serve as a reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The bytes do not begin with `SOI`.
    NotJpeg,
    /// The markers ran out before a scan began.
    NoScan,
    /// The frame is progressive, arithmetic-coded, lossless or hierarchical.
    /// Each scan of a progressive frame has parameters of its own, so the
    /// header of one does not decode the data of another.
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

/// A candidate that stops being readable ends there.
impl From<MediumError> for ReferenceError {
    fn from(error: MediumError) -> Self {
        Self {
            fault: Fault::Truncated,
            at: error.offset(),
        }
    }
}

/// The header a batch of images shares, taken verbatim from one of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    /// `SOI` to the end of the `SOS` segment, byte for byte as the camera wrote
    /// it.
    prefix: Box<[u8]>,
    /// Frame dimensions the reference declares, width then height.
    dimensions: (u16, u16),
}

impl Reference {
    /// Reads the header of `candidate`, which must be a whole sequential JPEG.
    ///
    /// # Errors
    ///
    /// Fails when it is not one, when a segment runs past its end, or when the
    /// header is larger than `MAX_HEADER_BYTES`.
    pub fn read(candidate: &[u8]) -> Result<Self, ReferenceError> {
        let fail = |fault, at: u64| ReferenceError {
            fault,
            at: ByteOffset::new(at),
        };
        let (mut stream, mut seg) = (Vec::new(), Vec::new());
        let mut src = Cursor::new(candidate);
        let mut bytes = Bytes::new(&mut src, 0, candidate.len() as u64, &mut stream);
        if !jpeg::starts_image(&mut bytes)? {
            return Err(fail(Fault::NotJpeg, 0));
        }

        let mut dimensions = None;
        while bytes.pos() < MAX_HEADER_BYTES as u64 {
            let Some(marker) = jpeg::marker(&mut bytes)? else {
                return Err(fail(Fault::NoScan, bytes.pos()));
            };
            let at = bytes.pos() - 2;
            // These stand alone, and none of them can come before a scan.
            if (jpeg::RST0..=jpeg::EOI).contains(&marker) {
                return Err(fail(Fault::NoScan, at));
            }
            if !jpeg::read_segment(&mut bytes, &mut seg)? {
                return Err(fail(Fault::Truncated, at));
            }
            match marker {
                jpeg::SOF0 | jpeg::SOF1 => {
                    let [_, h0, h1, w0, w1, ..] = seg[..] else {
                        return Err(fail(Fault::Truncated, at));
                    };
                    dimensions = Some((u16::from_be_bytes([w0, w1]), u16::from_be_bytes([h0, h1])));
                }
                _ if jpeg::is_frame(marker) => return Err(fail(Fault::NotSequential, at)),
                jpeg::SOS => {
                    let dimensions = dimensions.ok_or(fail(Fault::NotSequential, at))?;
                    let prefix = usize::try_from(bytes.pos())
                        .ok()
                        .and_then(|end| candidate.get(..end))
                        .filter(|prefix| prefix.len() <= MAX_HEADER_BYTES)
                        .ok_or(fail(Fault::HeaderTooLarge, bytes.pos()))?;
                    return Ok(Self {
                        prefix: prefix.into(),
                        dimensions,
                    });
                }
                _ => {}
            }
        }
        Err(fail(Fault::HeaderTooLarge, bytes.pos()))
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

    /// Builds a decodable JPEG from this header and the entropy-coded bytes of
    /// a fragment: pixels, and not a file the medium held.
    #[must_use]
    pub fn graft(&self, entropy: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.prefix.len() + entropy.len() + 2);
        out.extend_from_slice(&self.prefix);
        out.extend_from_slice(entropy);
        out.extend_from_slice(&[0xFF, jpeg::EOI]);
        out
    }
}

/// Bytes read from the medium at a time.
const READ_BYTES: usize = 4 * 1024 * 1024;

/// Most consecutive blocks of image data taken for one fragment. More of them
/// are a part of the medium dense in photographs, and grafting it all draws
/// nonsense (`A-BOUNDED-ALLOC`).
const MAX_RUN_BLOCKS: usize = 512;

/// Fewest blocks worth entering: less draws no rows a person could recognise,
/// and costs a decode.
const MIN_RUN_BLOCKS: usize = 4;

/// Fewest MCUs a graft must decode before it is reported.
///
/// A piece from the middle of a scan never fills the frame it is given, so the
/// strict pixel decoder refuses it, and the entropy decoder tells how much of
/// it is picture. Sixty-four MCUs are eight rows of a frame eight MCUs wide:
/// enough to recognise, and far more than random bytes decode by accident.
const MIN_MCUS: u32 = 64;

/// Pixels recovered from a fragment that had no header of its own.
#[derive(Clone, Debug)]
pub struct Grafted {
    /// Where on the medium the data was entered.
    pub at: ByteOffset,
    /// Medium bytes the graft consumed, from `at`.
    pub len: u64,
    /// Reference header, medium bytes, `EOI`.
    pub bytes: Vec<u8>,
    /// Frame the reference declares, which is not this strip's own size.
    pub dimensions: (u32, u32),
    /// MCUs decoded before the stream stopped: how much picture there is, since
    /// the frame is the reference's.
    pub mcus: u32,
    /// Always [`Confidence::Grafted`], the lowest: only the pixels are the
    /// medium's.
    pub confidence: Confidence,
}

/// Sweeps `range` of `view`, grafting every fragment without a header onto
/// `reference`.
///
/// Returns how many it entered; `found` receives the ones that decoded to a
/// picture. What the medium refuses to read is skipped. `cancelled` is asked
/// before every read, and what was found until then stays found.
pub fn sweep<V: Read + Seek>(
    view: &mut V,
    range: ByteRange,
    reference: &Reference,
    mut found: impl FnMut(Grafted),
    cancelled: &dyn Fn() -> bool,
) -> usize {
    let mut entered = 0_usize;
    let mut buf = vec![0_u8; READ_BYTES];
    let mut at = range.start.get();
    let end = at.saturating_add(range.len);

    while at < end && !cancelled() {
        let take = READ_BYTES.min(usize::try_from(end - at).unwrap_or(READ_BYTES));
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

/// Ranges of `window` that look like JPEG data. No other class counts: entering
/// deflate or unknown data draws noise the decoder happens to accept.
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

/// Enters `run` after its first `RST7` and grafts it onto `reference`.
///
/// After a restart marker the decoder needs nothing of what came before (Uzun &
/// Sencar, 2015). It has to be the last of the eight, because a decoder leaving
/// `SOS` expects the next marker to be `RST0`.
///
/// `None` when the run holds no such marker, or when too little of it decodes.
fn graft_run(
    reference: &Reference,
    window: &[u8],
    window_at: u64,
    run: &std::ops::Range<usize>,
) -> Option<Grafted> {
    let bytes = window.get(run.clone())?;
    let entry = memmem::find(bytes, &[0xFF, jpeg::RST7])? + 2;
    let entropy = bytes.get(entry..)?;

    let grafted = reference.graft(entropy);
    let mut scratch = super::Scratch::new();
    let outcome = entropy::scan(
        &mut Cursor::new(&grafted),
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
