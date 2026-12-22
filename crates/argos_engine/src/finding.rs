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
//! All arithmetic over a value a medium could have influenced is checked and
//! returns `Option`, or saturates where that keeps an ordering total.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::io::Read;
use std::time::SystemTime;

/// A position on a medium, counted in bytes from the start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteRange {
    /// First byte of the run.
    pub start: ByteOffset,
    /// Length of the run in bytes.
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
}

impl fmt::Display for ByteRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bytes {}..+{}", self.start, self.len)
    }
}

/// Image format of a recovered artifact.
///
/// Exhaustive on purpose: a new format needs a validator, an extension, a
/// signature and a report mapping, and every one of those sites should fail to
/// compile until it is handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

impl std::str::FromStr for Format {
    type Err = UnknownFormat;

    /// Parses the name [`Display`](fmt::Display) writes.
    ///
    /// This is how a format survives a round trip through a manifest, which is
    /// what lets a later run pick up where an earlier one left off.
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "jpeg" => Ok(Self::Jpeg),
            "png" => Ok(Self::Png),
            _ => Err(UnknownFormat),
        }
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
        };
        f.write_str(name)
    }
}

/// A name that is not one of the formats this tool handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnknownFormat;

impl fmt::Display for UnknownFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not an image format this tool recovers")
    }
}

impl std::error::Error for UnknownFormat {}

/// Pipeline stage that produced a finding.
///
/// The stages run cheapest-and-most-trusted first, so a finding's stage also
/// says how much work stood behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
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
        let name = match self {
            Self::Volumes => "volumes",
            Self::Filesystem => "filesystem",
            Self::Carve => "carve",
            Self::Reassembly => "reassembly",
            Self::Validation => "validation",
            Self::Report => "report",
            Self::Manifest => "manifest",
        };
        f.write_str(name)
    }
}

/// Evidence tier of a recovered artifact, ordered weakest to strongest.
///
/// The tier is fixed by how the artifact was obtained and is never raised by
/// post-processing; reporting a tier above the evidence would fabricate certainty.
/// The ladder is deliberately exhaustive — a new tier is a change to the recovery
/// model, not a routine addition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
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
        let name = match self {
            Self::Grafted => "grafted",
            Self::PartialOrThumbnail => "partial-or-thumbnail",
            Self::Reassembled => "reassembled",
            Self::ContiguousCarve => "contiguous-carve",
            Self::JournalResidue => "journal-residue",
            Self::FsMetadata => "fs-metadata",
        };
        f.write_str(name)
    }
}

/// Timestamps recovered from filesystem metadata.
///
/// An absent field was not stored by the filesystem or did not survive. They
/// are never inferred from anything else and never defaulted to "now"
/// (A-PROVENANCE): for an image-possession question the recorded time is often
/// the most probative field there is, and a fabricated one is worse than none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamps {
    /// Creation time, where the filesystem records one.
    pub created: Option<SystemTime>,
    /// Last content modification time.
    pub modified: Option<SystemTime>,
}

impl Timestamps {
    /// Whether no timestamp survived.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.created.is_none() && self.modified.is_none()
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

/// A decoded image, RGBA8 row-major, as handed to a [`Classifier`].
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
    pub deleted: Option<std::time::SystemTime>,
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
        let range_end = range.end_saturating().get();
        self.extents.iter().any(|extent| {
            let end = extent.end_saturating().get();
            extent.start.get() < range_end && range.start.get() < end
        })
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

/// Provenance of one recovered artifact, handed to an [`ArtifactSink`].
///
/// `Debug` redacts [`Artifact::recovered_name`]: a name read off a medium is
/// identifying content and must never reach a log or a panic message
/// (A-NO-CONTENT-IN-LOGS). It reaches the user only through a sink that was
/// asked for it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Artifact<'a> {
    /// Image format the artifact validated as.
    pub format: Format,
    /// Pipeline stage that produced it.
    pub stage: Stage,
    /// Evidence tier — the tier of the evidence, never higher
    /// (A-CONFIDENCE-HONEST).
    pub confidence: Confidence,
    /// Source extents, absolute in the medium, in file order. Concatenating
    /// them yields exactly the bytes the sink receives.
    pub extents: &'a [ByteRange],
    /// Total artifact length in bytes: the sum of the extent lengths, and
    /// exactly the number of bytes the sink will receive.
    pub length: u64,
    /// Length the source metadata claimed the file had, when it said.
    ///
    /// A value larger than [`Artifact::length`] means part of the file was not
    /// recovered — a hole in the extent list, or a run the medium could not
    /// give back. Reporting the pair is what states a truncation plainly
    /// instead of presenting a short file as whole (A-CONFIDENCE-HONEST).
    pub expected_length: Option<u64>,
    /// SHA-256 of the artifact bytes, computed at recovery time.
    ///
    /// It describes exactly the byte stream handed to the sink.
    pub sha256: Digest,
    /// Timestamps recovered from the source metadata, never invented.
    pub timestamps: Timestamps,
    /// When a change journal recorded the file being deleted, when one did.
    ///
    /// The only timestamp about the *removal* rather than about the file: a
    /// `FILE` record keeps when its file was made and last written, not when
    /// it stopped existing. A run of artifacts sharing this moment is a batch
    /// deletion — files removed in one action.
    pub deleted: Option<std::time::SystemTime>,
    /// Name recovered from filesystem metadata, when one survived.
    ///
    /// It belongs to the object named by [`Artifact::source_object`]; the two
    /// always describe the same filesystem object or are both absent.
    pub recovered_name: Option<&'a str>,
    /// Identity of the filesystem object the metadata came from — MFT record
    /// number, inode number or first cluster.
    pub source_object: Option<u64>,
    /// For an embedded thumbnail, the offset of the candidate it was found in.
    pub parent: Option<ByteOffset>,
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

impl fmt::Debug for Artifact<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Artifact")
            .field("format", &self.format)
            .field("stage", &self.stage)
            .field("confidence", &self.confidence)
            .field("extents", &self.extents)
            .field("length", &self.length)
            .field("expected_length", &self.expected_length)
            .field("sha256", &self.sha256)
            .field("timestamps", &self.timestamps)
            .field("recovered_name", &self.recovered_name.map(|_| "<redacted>"))
            .field("source_object", &self.source_object)
            .field("parent", &self.parent)
            .field("capture", &self.capture)
            .finish()
    }
}

/// Receives validated artifacts and owns the output layout.
///
/// Implementations decide where bytes land and how they are named. The engine
/// guarantees that `bytes` yields exactly [`Artifact::length`] bytes and that
/// they hash to [`Artifact::sha256`]: the digest is taken from this very
/// stream, so a sink that re-hashes what it stored will always agree, and a
/// scan whose medium changed underneath it fails rather than recording a
/// digest that describes different bytes.
pub trait ArtifactSink {
    /// What this sink fails with.
    type Error: Error + Send + Sync + 'static;

    /// Accepts one artifact, reading its bytes from `bytes`.
    ///
    /// # Errors
    ///
    /// Fails when the artifact cannot be stored, or when reading `bytes`
    /// fails; either aborts the scan's report stage.
    fn accept<R: Read + ?Sized>(
        &mut self,
        artifact: &Artifact<'_>,
        bytes: &mut R,
    ) -> Result<(), Self::Error>;

    /// Records an artifact that was recognised but whose bytes were not
    /// stored, and why.
    ///
    /// The one way an artifact can exist in the account without existing in
    /// the output directory. The record it produces carries the same extents,
    /// digest, format, confidence and dimensions as a stored one, so the
    /// manifest still describes everything the medium held and its extents
    /// locate the bytes on the medium exactly.
    ///
    /// `reason` is copied in as given. Nothing here decides anything: a sink
    /// records what it is told (A-TRIAGE-NOT-VERDICT).
    ///
    /// The default records nothing, which is what a sink that stores
    /// everything wants.
    ///
    /// # Errors
    ///
    /// Fails when the record cannot be kept.
    fn omit(&mut self, artifact: &Artifact<'_>, reason: &str) -> Result<(), Self::Error> {
        let _ = (artifact, reason);
        Ok(())
    }

    /// Accepts a preview of an artifact already handed to
    /// [`accept`](ArtifactSink::accept), named by its content hash.
    ///
    /// A preview is derived presentation, not evidence: it lets a viewer show
    /// what was recovered without opening a full-resolution image, and it is
    /// reproducible from the artifact at any time. A sink with no use for one
    /// ignores it, which is what the default does.
    ///
    /// Called at most once per artifact, only for artifacts that decoded, and
    /// only when the caller asked for previews. An artifact whose preview
    /// fails stays recovered and recorded — losing a thumbnail must never cost
    /// evidence, so the caller counts the failure instead of propagating it.
    ///
    /// # Errors
    ///
    /// Fails when the preview cannot be stored.
    fn preview(&mut self, sha256: &Digest, image: &PixelImage) -> Result<(), Self::Error> {
        let _ = (sha256, image);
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
        format: finding.format,
        stage: finding.stage,
        // Never above the weakest tier: what this describes is a file that
        // stops, and how it was found does not change that.
        confidence: Confidence::PartialOrThumbnail,
        extents: extents.into_boxed_slice(),
        // What the file was supposed to be, so the shortfall is stated rather
        // than the head presented as whole.
        declared_size: finding.declared_size.or_else(|| Some(finding.length())),
        timestamps: finding.timestamps,
        deleted: finding.deleted,
        name: finding.name.clone(),
        source_object: finding.source_object,
        parent: finding.parent,
    })
}
