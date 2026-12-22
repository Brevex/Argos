//! What a recovered image is, where it sits on the medium, and how it is told.
//!
//! The vocabulary every other module of the engine speaks: positions in bytes,
//! formats, evidence tiers, digests, and the two records built from them. A
//! [`Finding`] is a claim about bytes on the medium, made by whichever stage
//! located it. An [`Artifact`] is that claim once the bytes were read back and
//! hashed, on its way to an [`ArtifactSink`]. This module imports nothing else
//! of the engine, which is what lets the readers of filesystems, the carvers and
//! the triage rules share it without knowing one another.
//!
//! What these types serialize to is what a session's manifest holds, so a name
//! or a field order changed here changes files people already have.
//!
//! All arithmetic over a value a medium could have influenced is checked and
//! returns `Option`, or saturates where that keeps an ordering total.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::time::SystemTime;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A position on a medium, counted in bytes from the start.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct ByteOffset(u64);

impl ByteOffset {
    /// Offset of byte `bytes`.
    #[must_use]
    pub const fn new(bytes: u64) -> Self {
        Self(bytes)
    }

    /// The byte position.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Offset `bytes` past `self`, or `None` on overflow.
    #[must_use]
    pub const fn checked_add(self, bytes: u64) -> Option<Self> {
        match self.0.checked_add(bytes) {
            Some(sum) => Some(Self(sum)),
            None => None,
        }
    }
}

impl fmt::Display for ByteOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A contiguous run of bytes: `start` inclusive, `len` long.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ByteRange {
    /// First byte of the run.
    #[serde(rename = "offset")]
    pub start: ByteOffset,
    /// Length of the run in bytes.
    #[serde(rename = "length")]
    pub len: u64,
}

impl ByteRange {
    /// The run of `len` bytes starting at `start`.
    #[must_use]
    pub const fn new(start: ByteOffset, len: u64) -> Self {
        Self { start, len }
    }

    /// First byte past the end of the run, or `None` on overflow.
    #[must_use]
    pub const fn end(self) -> Option<ByteOffset> {
        self.start.checked_add(self.len)
    }

    /// First byte past the end of the run, saturating at [`u64::MAX`].
    ///
    /// A range whose end overflows can only come from a corrupt on-disk
    /// length. Saturating keeps ordering and overlap tests total without
    /// silently shrinking the range, which would understate the damage.
    #[must_use]
    pub const fn end_saturating(self) -> ByteOffset {
        ByteOffset::new(self.start.get().saturating_add(self.len))
    }

    /// Whether the two runs share a byte.
    #[must_use]
    pub fn overlaps(self, other: Self) -> bool {
        self.start < other.end_saturating() && other.start < self.end_saturating()
    }

    /// Whether `other` lies inside this run.
    #[must_use]
    pub fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end_saturating() <= self.end_saturating()
    }
}

impl fmt::Display for ByteRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bytes {}..+{}", self.start, self.len)
    }
}

/// The medium could not be read.
///
/// Never what a damaged structure is: one that does not parse fails its own
/// parse, and the scan goes on past it.
#[derive(Debug)]
pub struct MediumError {
    offset: ByteOffset,
    source: io::Error,
    backtrace: Backtrace,
}

impl MediumError {
    pub(crate) fn new(offset: ByteOffset, source: io::Error) -> Self {
        Self {
            offset,
            source,
            backtrace: Backtrace::capture(),
        }
    }

    /// Where the read that failed began.
    #[must_use]
    pub fn offset(&self) -> ByteOffset {
        self.offset
    }

    /// Backtrace captured where the failure was detected.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for MediumError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { offset, source, .. } = self;
        write!(f, "cannot read the medium at byte {offset}: {source}")?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl Error for MediumError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

/// Reads from byte `at` until `buf` is full or the medium ends, and returns
/// how much of `buf` it filled.
pub(crate) fn read_up_to<R: Read + Seek>(
    src: &mut R,
    at: u64,
    buf: &mut [u8],
) -> Result<usize, MediumError> {
    let fault = |source| MediumError::new(ByteOffset::new(at), source);
    src.seek(SeekFrom::Start(at)).map_err(fault)?;
    let mut filled = 0;
    while filled < buf.len() {
        match src.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(got) => filled += got,
            Err(source) if source.kind() == io::ErrorKind::Interrupted => {}
            Err(source) => return Err(fault(source)),
        }
    }
    Ok(filled)
}

/// Image format of a recovered artifact.
///
/// Exhaustive on purpose: a new format needs a validator, an extension, a
/// signature and a report mapping, and every one of those sites should fail to
/// compile until it is handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    /// JFIF/EXIF JPEG (ITU-T T.81).
    Jpeg,
    /// PNG (ISO 15948).
    Png,
}

impl Format {
    /// Conventional file extension for the format.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }
}

/// The name a manifest records it under, as every `Display` of this vocabulary.
impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// Pipeline stage that produced a finding.
///
/// The stages run cheapest-and-most-trusted first, so a finding's stage also
/// says how much work stood behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Partition tables and the prior-filesystem residue sweep.
    Volumes,
    /// Filesystem metadata recovery over located volumes.
    Filesystem,
    /// Full-surface signature carving.
    Carve,
    /// Reassembly of images the medium stored in pieces.
    Reassembly,
    /// Structural validation, hashing and scoring of candidates.
    Validation,
    /// Writing artifacts, and describing each one once it is written:
    /// its preview, its perceptual hash and its triage label all come from the
    /// bytes this stage is already holding.
    Report,
    /// Joining what the later stages learned onto the records already written,
    /// and writing the manifest that describes them.
    ///
    /// Last, and never a finding's stage: nothing is recovered here. It is a
    /// stage because on a whole-disk recovery it is minutes of work between
    /// the final artifact and the run ending, and a stage that says nothing
    /// for minutes cannot be told from one that has stopped.
    Manifest,
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// Evidence tier of a recovered artifact, ordered weakest to strongest.
///
/// The tier is fixed by how the artifact was obtained and is never raised by
/// post-processing; reporting a tier above the evidence would fabricate certainty.
/// The ladder is deliberately exhaustive — a new tier is a change to the recovery
/// model, not a routine addition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    /// Medium bytes decoded inside a header this tool supplied.
    ///
    /// An entropy-coded fragment with no header of its own, entered at a
    /// restart marker and grafted onto the header of a surviving file from the
    /// same batch. The pixels came off the medium; the container did not, and
    /// the frame size is another file's. It is the floor of the ladder because
    /// it is the one tier whose artifact is **not a file the medium ever
    /// held** — an examiner looking at one is looking at real pixels in an
    /// arrangement this tool built.
    Grafted,
    /// A fragment or embedded thumbnail; the parent image was not recovered.
    PartialOrThumbnail,
    /// Reassembled from non-contiguous fragments by carving.
    Reassembled,
    /// Carved as one contiguous, fully validated run.
    ContiguousCarve,
    /// Extents recovered from stale filesystem journal copies.
    JournalResidue,
    /// Extents taken from live or residual filesystem metadata.
    FsMetadata,
}

impl fmt::Display for Confidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// Timestamps recovered from filesystem metadata.
///
/// An absent field was not stored by the filesystem or did not survive. They
/// are never inferred from anything else and never defaulted to "now"
/// (A-PROVENANCE): for an image-possession question the recorded time is often
/// the most probative field there is, and a fabricated one is worse than none.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Timestamps {
    /// Creation time, where the filesystem records one.
    #[serde(
        rename = "created_unix",
        with = "unix",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub created: Option<SystemTime>,
    /// Last content modification time.
    #[serde(
        rename = "modified_unix",
        with = "unix",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub modified: Option<SystemTime>,
}

impl Timestamps {
    /// Whether no timestamp survived.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.created.is_none() && self.modified.is_none()
    }
}

/// Whole seconds since the Unix epoch, negative for a time before it.
#[must_use]
pub fn unix_seconds(at: SystemTime) -> i64 {
    match at.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
        Err(before) => {
            i64::try_from(before.duration().as_secs()).map_or(i64::MIN, |seconds| -seconds)
        }
    }
}

/// A recorded time as [`unix_seconds`] states it.
mod unix {
    use std::time::{Duration, SystemTime};

    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[expect(clippy::ref_option, reason = "the signature serde calls")]
    pub(super) fn serialize<S: Serializer>(
        at: &Option<SystemTime>,
        out: S,
    ) -> Result<S::Ok, S::Error> {
        at.map(crate::finding::unix_seconds).serialize(out)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> Result<Option<SystemTime>, D::Error> {
        let Some(seconds) = Option::<i64>::deserialize(from)? else {
            return Ok(None);
        };
        let away = Duration::from_secs(seconds.unsigned_abs());
        let at = if seconds < 0 {
            SystemTime::UNIX_EPOCH.checked_sub(away)
        } else {
            SystemTime::UNIX_EPOCH.checked_add(away)
        };
        at.map(Some)
            .ok_or_else(|| D::Error::custom("a time this system cannot represent"))
    }
}

/// A SHA-256 digest, displayed as lowercase hex.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest([u8; Self::LEN]);

impl Digest {
    /// Length of a SHA-256 digest in bytes.
    pub const LEN: usize = 32;

    /// The digest with the given bytes.
    #[must_use]
    pub const fn new(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// The raw digest bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    /// The digest `hex` spells, when it spells exactly one.
    fn from_hex(hex: &str) -> Option<Self> {
        let (pairs, rest) = hex.as_bytes().as_chunks::<2>();
        if pairs.len() != Self::LEN || !rest.is_empty() {
            return None;
        }
        let digit = |byte: u8| char::from(byte).to_digit(16);
        let mut bytes = [0_u8; Self::LEN];
        for (byte, &[high, low]) in bytes.iter_mut().zip(pairs) {
            *byte = u8::try_from(digit(high)? << 4 | digit(low)?).ok()?;
        }
        Some(Self(bytes))
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::from_hex(&String::deserialize(deserializer)?)
            .ok_or_else(|| serde::de::Error::custom("a SHA-256 digest is 64 hexadecimal digits"))
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({self})")
    }
}

/// What a recovered picture records about itself and the camera that made it.
///
/// Every field is optional because every one is absent from some real file, and
/// nothing read from a medium is trusted to be there.
///
/// This is how a person finds their own photographs among a used disk's
/// hundreds of thousands of recovered images: a byte count and an offset
/// separate nothing, while a camera model and a date separate one afternoon
/// from ten years of everything else. It survives a frame that does not —
/// the metadata sits ahead of the picture data, so a photograph whose picture
/// is half overwritten still says when it was taken.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Capture {
    /// Camera manufacturer.
    pub make: Option<String>,
    /// Camera model.
    pub model: Option<String>,
    /// When the picture was taken, as stored: `YYYY:MM:DD HH:MM:SS`. Kept
    /// verbatim rather than parsed — it carries no zone, so turning it into an
    /// instant would be inventing one.
    pub taken: Option<String>,
    /// When the file was last changed, in the same form.
    pub modified: Option<String>,
    /// Pixel dimensions the metadata records, which the picture's own header
    /// may contradict and which survive when that header does not.
    pub pixels: Option<(u32, u32)>,
}

impl Capture {
    /// Whether anything at all was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// `Debug` reports which fields were recorded, never what they say.
///
/// A camera model and the moment a picture was taken are read off the medium
/// and describe a person, so they belong in a manifest the user asked for and
/// nowhere else — not in a log, a panic message or a test failure
/// (A-NO-CONTENT-IN-LOGS).
impl fmt::Debug for Capture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held = |value: &Option<String>| {
            if value.is_some() {
                "<recorded>"
            } else {
                "<absent>"
            }
        };
        f.debug_struct("Capture")
            .field("make", &held(&self.make))
            .field("model", &held(&self.model))
            .field("taken", &held(&self.taken))
            .field("modified", &held(&self.modified))
            .field("pixels", &self.pixels)
            .finish()
    }
}

/// One RGBA pixel as it looks over a white background: a logo on a transparent
/// canvas as a file manager shows it, rather than as black.
pub(crate) fn over_white(pixel: [u8; 4]) -> [u8; 3] {
    let [red, green, blue, alpha] = pixel.map(u32::from);
    [red, green, blue].map(|channel| {
        let shown = (channel * alpha + 255 * (255 - alpha)) / 255;
        u8::try_from(shown).unwrap_or(u8::MAX)
    })
}

/// A decoded image, RGBA8 row-major.
///
/// `Debug` prints dimensions only: decoded pixels are recovered content and
/// must never reach a log or a panic message (A-NO-CONTENT-IN-LOGS).
#[derive(Clone, PartialEq, Eq)]
pub struct PixelImage {
    width: u32,
    height: u32,
    pixels: Box<[u8]>,
}

impl PixelImage {
    /// Bytes per pixel: red, green, blue, alpha.
    pub const BYTES_PER_PIXEL: usize = 4;

    /// An image of `width` by `height` pixels over `pixels`.
    ///
    /// # Panics
    ///
    /// Panics when `pixels` is not exactly `width * height * 4` bytes — the
    /// buffer and the dimensions come from the same decoder, so a mismatch is
    /// a bug in the adapter that produced them, not a property of the medium.
    #[must_use]
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|count| count.checked_mul(Self::BYTES_PER_PIXEL));
        assert_eq!(
            Some(pixels.len()),
            expected,
            "pixel buffer of {} bytes does not match {width}x{height} RGBA",
            pixels.len(),
        );
        Self {
            width,
            height,
            pixels: pixels.into_boxed_slice(),
        }
    }

    /// Width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Number of pixels.
    #[must_use]
    pub fn pixel_count(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    /// The RGBA8 pixel data, row-major, four bytes per pixel.
    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        &self.pixels
    }
}

impl fmt::Debug for PixelImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PixelImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pixels", &"<redacted>")
            .finish()
    }
}

/// One recoverable image located by some stage.
///
/// A finding is a claim about bytes on the medium: these extents, in this
/// order, are an image of this format, recovered by this stage with this much
/// evidence behind it. Nothing here is inferred — [`Finding::confidence`] is
/// the tier of the evidence that produced it and is never raised later
/// (A-CONFIDENCE-HONEST).
///
/// `Debug` redacts [`Finding::name`]: names read off a medium are identifying
/// content and must not reach a log or a panic message (A-NO-CONTENT-IN-LOGS).
#[derive(Clone, PartialEq, Eq)]
pub struct Finding {
    /// Image format.
    pub format: Format,
    /// Stage that produced the finding.
    pub stage: Stage,
    /// Evidence tier.
    pub confidence: Confidence,
    /// Content extents, absolute in the medium, in file order.
    pub extents: Box<[ByteRange]>,
    /// Length the source metadata claimed, when it said one. Larger than
    /// [`Finding::length`] means part of the file was not recovered.
    pub declared_size: Option<u64>,
    /// Timestamps recovered from the source metadata, never invented.
    pub timestamps: Timestamps,
    /// When the change journal says the file was deleted, when it said.
    ///
    /// The only timestamp on an NTFS volume that is about the *removal* rather
    /// than the file. A run of findings sharing one is a batch deletion.
    pub deleted: Option<SystemTime>,
    /// Name recovered from filesystem metadata, when one survived. It always
    /// belongs to [`Finding::source_object`].
    pub name: Option<Box<str>>,
    /// Filesystem object the metadata came from — MFT record number, inode
    /// number or first cluster.
    pub source_object: Option<u64>,
    /// For an embedded thumbnail, the offset of the candidate it was found in.
    pub parent: Option<ByteOffset>,
}

impl Finding {
    /// A finding of which nothing is known but its bytes.
    #[must_use]
    pub fn new(
        format: Format,
        stage: Stage,
        confidence: Confidence,
        extents: impl Into<Box<[ByteRange]>>,
    ) -> Self {
        Self {
            format,
            stage,
            confidence,
            extents: extents.into(),
            declared_size: None,
            timestamps: Timestamps::default(),
            deleted: None,
            name: None,
            source_object: None,
            parent: None,
        }
    }

    /// Total length in bytes: the sum of the extent lengths.
    #[must_use]
    pub fn length(&self) -> u64 {
        self.extents
            .iter()
            .fold(0_u64, |sum, extent| sum.saturating_add(extent.len))
    }

    /// Bytes the metadata expected but the extents do not cover, if any.
    ///
    /// Non-zero means the recovery is partial: a hole in the extent list, or a
    /// run that did not survive. It is stated, never quietly closed up
    /// (A-CONFIDENCE-HONEST).
    #[must_use]
    pub fn missing_bytes(&self) -> u64 {
        self.declared_size
            .unwrap_or(0)
            .saturating_sub(self.length())
    }

    /// Offset of the first byte, or zero for a finding with no extents.
    #[must_use]
    pub fn start(&self) -> ByteOffset {
        self.extents
            .first()
            .map_or(ByteOffset::new(0), |extent| extent.start)
    }

    /// Whether every extent lies inside `other`'s span — the test for a
    /// candidate that is really a piece of something already recovered.
    #[must_use]
    pub(crate) fn is_covered_by(&self, other: &Self) -> bool {
        let Some((low, high)) = other.span() else {
            return false;
        };
        !self.extents.is_empty()
            && self
                .extents
                .iter()
                .all(|extent| extent.start.get() >= low && extent.end_saturating().get() <= high)
    }

    /// Whether any extent overlaps `range` — the test for a finding whose
    /// bytes lie in a region the medium could not read.
    #[must_use]
    pub(crate) fn intersects(&self, range: ByteRange) -> bool {
        self.extents.iter().any(|extent| extent.overlaps(range))
    }

    /// Lowest and highest byte the finding touches.
    fn span(&self) -> Option<(u64, u64)> {
        let low = self.extents.iter().map(|extent| extent.start.get()).min()?;
        let high = self
            .extents
            .iter()
            .map(|extent| extent.end_saturating().get())
            .max()?;
        Some((low, high))
    }
}

impl fmt::Debug for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Finding")
            .field("format", &self.format)
            .field("stage", &self.stage)
            .field("confidence", &self.confidence)
            .field("extents", &self.extents)
            .field("declared_size", &self.declared_size)
            .field("timestamps", &self.timestamps)
            .field("deleted", &self.deleted)
            .field("name", &self.name.as_ref().map(|_| "<redacted>"))
            .field("source_object", &self.source_object)
            .field("parent", &self.parent)
            .finish()
    }
}

/// Whether a picture of `pixels` is at least `floor` on its long side.
///
/// One whose size nothing states clears every floor. The floor keeps caches of
/// small pictures out of a search and out of the output directory, and a
/// picture of unknown size is not known to be small.
pub(crate) fn clears_floor(pixels: Option<(u32, u32)>, floor: u32) -> bool {
    pixels.is_none_or(|(width, height)| width.max(height) >= floor)
}

/// A finding whose bytes were read back, on its way to an [`ArtifactSink`].
#[derive(Clone, Copy, Debug)]
pub struct Artifact<'a> {
    /// What was recovered, from where, and on what evidence.
    pub finding: &'a Finding,
    /// SHA-256 of the artifact's bytes, taken when they were read.
    pub sha256: Digest,
    /// Width and height of the picture, as its own frame header declares them.
    ///
    /// The one property that tells a photograph from the derived images a used
    /// disk is full of — cache entries, icons, avatars — and the one a reader
    /// of the manifest cannot work out from a byte count. Absent when no frame
    /// header was found or the frame it declares is outside the bounds this
    /// tool works within, which is a statement about the header and not about
    /// the bytes.
    pub pixels: Option<(u32, u32)>,
    /// What the picture records about itself and the camera that made it.
    pub capture: &'a Capture,
}

/// Receives validated artifacts and owns the output layout.
///
/// Implementations decide where bytes land and how they are named. The engine
/// guarantees that `bytes` yields the finding's length and hashes to
/// [`Artifact::sha256`]: the digest is taken from this very stream, so a sink
/// that re-hashes what it stored will always agree, and a scan whose medium
/// changed underneath it fails rather than recording a digest that describes
/// different bytes.
pub trait ArtifactSink {
    /// What this sink fails with.
    type Error: Error + Send + Sync + 'static;

    /// Accepts one artifact, reading its bytes from `bytes`.
    ///
    /// # Errors
    ///
    /// Fails when the artifact cannot be stored, or when reading `bytes`
    /// fails; either aborts the scan's report stage.
    fn accept(&mut self, artifact: &Artifact<'_>, bytes: &mut dyn Read) -> Result<(), Self::Error>;

    /// Records an artifact below the run's size floor, whose bytes are not
    /// stored.
    ///
    /// The one way an artifact can exist in the account without existing in
    /// the output directory. The record it produces carries the same extents,
    /// digest, format, confidence and dimensions as a stored one, so the
    /// manifest still describes everything the medium held and its extents
    /// locate the bytes on the medium exactly.
    ///
    /// The default records nothing, which is what a sink that stores
    /// everything wants.
    ///
    /// # Errors
    ///
    /// Fails when the record cannot be kept.
    fn omit(&mut self, artifact: &Artifact<'_>) -> Result<(), Self::Error> {
        let _ = artifact;
        Ok(())
    }

    /// Accepts a preview of an artifact already handed to
    /// [`accept`](ArtifactSink::accept), named by its content hash.
    ///
    /// A preview is derived presentation, not evidence: a small JPEG that lets
    /// a viewer show what was recovered without opening a full-resolution
    /// image, reproducible from the artifact at any time. A sink with no use
    /// for one ignores it, which is what the default does.
    ///
    /// Called at most once per artifact, only for artifacts that decoded, and
    /// only when the caller asked for previews. An artifact whose preview
    /// fails stays recovered and recorded — losing a thumbnail must never cost
    /// evidence, so the caller counts the failure instead of propagating it.
    ///
    /// # Errors
    ///
    /// Fails when the preview cannot be stored.
    fn preview(&mut self, sha256: Digest, jpeg: &[u8]) -> Result<(), Self::Error> {
        let _ = (sha256, jpeg);
        Ok(())
    }
}

/// Drops what cannot honestly be reported and orders what remains.
///
/// Two stages routinely find the same image: filesystem metadata names it and
/// carving re-derives it from its signature. Merging keeps the strongest
/// evidence for each set of bytes and never invents a stronger tier than the
/// evidence that produced it (A-CONFIDENCE-HONEST). Content-hash deduplication
/// happens later, at emit time, because it needs the bytes.
///
/// In order: findings with no bytes, findings whose bytes lie in a region the
/// medium could not read, exact-extent duplicates (strongest tier wins), and
/// findings entirely covered by another of at least equal tier. Embedded
/// thumbnails survive coverage — a thumbnail always lies inside its parent and
/// is a separate artifact.
///
/// Returns how many were dropped for touching an unreadable range. That one is
/// counted and the others are not, because it is the only drop here that is
/// about the *medium* rather than about the findings: the signature that
/// started each of them was real, and a run that lost recoveries to damage must
/// not read as one that found the medium empty (A-CONFIDENCE-HONEST).
///
/// The resulting order is a total order over the findings' own fields, so two
/// runs over the same medium produce the same manifest.
pub(crate) fn consolidate(findings: &mut Vec<Finding>, unreadable: &[ByteRange]) -> u64 {
    let mut dropped_unreadable = 0_u64;
    let mut truncated = Vec::new();
    findings.retain_mut(|finding| {
        if finding.extents.is_empty() || finding.length() == 0 {
            return false;
        }
        if !unreadable.iter().any(|range| finding.intersects(*range)) {
            return true;
        }
        // The bytes before the damage are still the medium's own, and they are
        // still the start of this image. Damage is recorded at retry-span
        // granularity, so a bad sector condemns a whole span around it and the
        // photograph that reached into it loses everything — including the
        // part that read cleanly.
        dropped_unreadable += 1;
        if let Some(head) = head_before_damage(finding, unreadable) {
            truncated.push(head);
        }
        false
    });
    findings.append(&mut truncated);

    findings.sort_by(|a, b| {
        a.start()
            .cmp(&b.start())
            // Longest first, so a container is seen before what it contains.
            .then(b.length().cmp(&a.length()))
            // Strongest evidence first, so it is the one kept.
            .then(b.confidence.cmp(&a.confidence))
            .then(a.stage.cmp(&b.stage))
            .then(a.format.cmp(&b.format))
            .then(a.extents.cmp(&b.extents))
    });

    // Exact-extent duplicates: keep the strongest, but carry over the metadata
    // the weaker one had and the stronger one lacks.
    findings.dedup_by(|dropped, kept| {
        if dropped.extents != kept.extents {
            return false;
        }
        // A name and the object it was read from move together or not at all.
        // Splicing one finding's name onto another's object would assert an
        // association that exists nowhere on the medium (A-PROVENANCE).
        if kept.name.is_none() && kept.source_object.is_none() {
            kept.name = dropped.name.take();
            kept.source_object = dropped.source_object;
        } else if kept.name.is_none() && kept.source_object == dropped.source_object {
            kept.name = dropped.name.take();
        } else if kept.source_object.is_none() && dropped.name.is_none() {
            kept.source_object = dropped.source_object;
        }
        if kept.timestamps.is_empty() && kept.source_object == dropped.source_object {
            kept.timestamps = dropped.timestamps;
        }
        if kept.declared_size.is_none() && kept.source_object == dropped.source_object {
            kept.declared_size = dropped.declared_size;
        }
        if kept.parent.is_none() && dropped.parent.is_some() {
            kept.parent = dropped.parent;
            // Being an embedded thumbnail is a fact about what these bytes
            // *are*, and it outranks how they were found: a thumbnail that
            // also carves cleanly on its own is still a thumbnail. Metadata
            // evidence is never overridden this way — only carving is.
            if kept.stage == Stage::Carve {
                kept.confidence = kept.confidence.min(dropped.confidence);
            }
        }
        true
    });

    let mut kept: Vec<Finding> = Vec::with_capacity(findings.len());
    // Indices into `kept`, ordered by the byte each one reaches, furthest
    // first.
    //
    // A container has to reach at least as far as what it contains, so a
    // search can stop at the first candidate that does not reach far enough.
    // Without that order the search is against everything kept so far, and
    // there is a shape of medium that makes that quadratic: one weakly
    // evidenced carve spanning thousands of files the filesystem also named.
    // It cannot cover any of them — its evidence is weaker — so every one of
    // them is kept, and every one of them is then compared against every one
    // before it. That is a real disk, not a contrived one, and it costs hours
    // in a stage that says nothing while it runs.
    let mut by_reach: BTreeSet<(Reverse<u64>, usize)> = BTreeSet::new();
    let mut furthest_end = 0_u64;
    for finding in findings.drain(..) {
        let end = finding
            .extents
            .iter()
            .map(|extent| extent.end_saturating().get())
            .max()
            .unwrap_or(0);
        // Reaching past everything kept so far cannot be covered by it: the
        // common case, and the cheapest possible answer.
        let covered = end <= furthest_end
            && finding.parent.is_none()
            && by_reach
                .iter()
                .take_while(|(Reverse(reach), _)| *reach >= end)
                .any(|&(_, index)| {
                    let container = &kept[index];
                    container.confidence >= finding.confidence
                        && container.extents != finding.extents
                        && finding.is_covered_by(container)
                });
        if !covered {
            furthest_end = furthest_end.max(end);
            by_reach.insert((Reverse(end), kept.len()));
            kept.push(finding);
        }
    }
    *findings = kept;
    dropped_unreadable
}

/// The part of `finding` that lies before the first damage it meets.
///
/// Damage is recorded at the granularity a failed read is retried at, so one
/// bad sector condemns a whole span around it. A photograph reaching into that
/// span still has extents that read cleanly and are, byte for byte, the start
/// of the picture.
///
/// So the head is kept and the rest is not. What comes back is the medium's
/// own bytes up to the damage, at the weakest tier and with the length the
/// metadata expected recorded beside it, exactly as a decoder-truncated
/// recovery is. Nothing is padded and no zero is ever presented as data
/// (`A-CONFIDENCE-HONEST`).
///
/// `None` when the damage starts at or before the first extent: there is no
/// head, only a finding whose bytes are unknown.
fn head_before_damage(finding: &Finding, unreadable: &[ByteRange]) -> Option<Finding> {
    let first_damage = unreadable
        .iter()
        .filter(|range| finding.intersects(**range))
        .map(|range| range.start.get())
        .min()?;

    let mut extents = Vec::new();
    for extent in &finding.extents {
        let start = extent.start.get();
        if start >= first_damage {
            break;
        }
        let len = extent.len.min(first_damage.saturating_sub(start));
        if len == 0 {
            break;
        }
        extents.push(ByteRange::new(extent.start, len));
        // A later extent may sit before the damage on the medium while a
        // earlier one already reached it; stopping here keeps the head a
        // prefix of the *file* rather than of the disk.
        if len < extent.len {
            break;
        }
    }
    if extents.is_empty() {
        return None;
    }

    Some(Finding {
        // Never above the weakest tier: what this describes is a file that
        // stops, and how it was found does not change that.
        confidence: Confidence::PartialOrThumbnail,
        extents: extents.into_boxed_slice(),
        // What the file was supposed to be, so the shortfall is stated rather
        // than the head presented as whole.
        declared_size: finding.declared_size.or_else(|| Some(finding.length())),
        ..finding.clone()
    })
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::{
        ByteOffset, ByteRange, Confidence, Finding, Format, Stage, Timestamps, consolidate,
    };

    /// Merges findings the way a scan does.
    fn merged(mut findings: Vec<Finding>) -> Vec<Finding> {
        consolidate(&mut findings, &[]);
        findings
    }

    #[test]
    fn a_name_is_never_reported_against_a_different_filesystem_object() {
        // Two findings over identical extents: one named, one not, from different
        // objects. Merging them must not attach the name to the other's object.
        let extents: Box<[ByteRange]> = Box::from([ByteRange::new(ByteOffset::new(4096), 16)]);
        let named = Finding {
            format: Format::Jpeg,
            stage: Stage::Filesystem,
            confidence: Confidence::FsMetadata,
            extents: extents.clone(),
            declared_size: Some(16),
            timestamps: Timestamps::default(),
            deleted: None,
            name: Some("IMG_4471.JPG".into()),
            source_object: Some(100),
            parent: None,
        };
        let anonymous = Finding {
            name: None,
            source_object: Some(250),
            ..named.clone()
        };

        let merged = merged(vec![anonymous, named]);

        let [only] = merged.as_slice() else {
            panic!("identical extents collapse to one finding");
        };
        assert!(
            only.name.is_none() || only.source_object == Some(100),
            "a recovered name must stay with the object it was read from, got \
             name on object {:?}",
            only.source_object
        );
    }

    // What merging costs is measured on the medium that makes it expensive. A
    // carve that swallowed a region of the surface spans thousands of files the
    // filesystem also named, and because its evidence is weaker than theirs it
    // covers none of them. Every one is kept, which is correct, and what makes
    // the naive shape of the stage quadratic. Nothing on screen moves while it
    // runs, so a test of the result alone would pass throughout.

    /// Findings in the pathological arrangement, for `count` inner files.
    fn spanning_carve_over_named_files(count: u64) -> Vec<Finding> {
        let finding = |start: u64, len: u64, confidence: Confidence| Finding {
            format: Format::Jpeg,
            stage: Stage::Carve,
            confidence,
            extents: Box::from([ByteRange::new(ByteOffset::new(start), len)]),
            declared_size: None,
            timestamps: Timestamps::default(),
            deleted: None,
            name: None,
            source_object: None,
            parent: None,
        };

        let mut findings = vec![finding(0, count * 4096 + 4096, Confidence::ContiguousCarve)];
        for index in 0..count {
            findings.push(finding(index * 4096 + 16, 512, Confidence::FsMetadata));
        }
        findings
    }

    #[test]
    fn merging_stays_affordable_when_one_weak_finding_spans_thousands() {
        let count = 16_000_u64;
        let findings = spanning_carve_over_named_files(count);

        let at = Instant::now();
        let merged = merged(findings);
        let took = at.elapsed();

        // Nothing may be lost: the span is weaker evidence than what lies inside
        // it, so it covers none of them and everything is reported.
        assert_eq!(
            merged.len() as u64,
            count + 1,
            "a container that cannot cover what it spans must not remove it"
        );

        // The ceiling is deliberately loose — this measures roughly 11 ms here, and
        // the arrangement above took 11 *seconds* before the search was ordered by
        // reach. Two seconds is far enough above the real cost to survive a slow
        // machine and far enough below the quadratic cost to fail if it returns.
        assert!(
            took.as_secs_f64() < 2.0,
            "merging {count} findings took {took:?}; the coverage search is scanning \
             everything kept so far again"
        );
    }

    #[test]
    fn merging_scales_with_the_findings_rather_than_their_square() {
        // The difference between a stage that takes a moment on a real disk and
        // one that takes an hour.
        let time = |count: u64| {
            let findings = spanning_carve_over_named_files(count);
            let at = Instant::now();
            let merged = merged(findings);
            assert_eq!(merged.len() as u64, count + 1);
            at.elapsed().as_secs_f64()
        };

        // The fastest of five, because a busy machine slows one run and the
        // comparison is about the search.
        let fastest = |count: u64| {
            [(); 5]
                .map(|()| time(count))
                .into_iter()
                .fold(f64::INFINITY, f64::min)
        };
        let small = fastest(1_000).max(f64::MIN_POSITIVE);
        let large = fastest(32_000);

        // Thirty-two times the input. Linear predicts 32x and quadratic 1024x, so
        // a ceiling between them leaves a busy machine five times the time.
        let growth = large / small;
        assert!(
            growth < 180.0,
            "32 times the findings cost {growth:.0} times the work, which is the \
             shape of a quadratic search, not a linear one"
        );
    }
}
