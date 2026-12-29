//! What a recovered image is, where it lies on the medium, and how it is told.
//!
//! The vocabulary of the engine: positions in bytes, formats, evidence tiers,
//! digests, and the three records made of them. A [`Finding`] is a claim about
//! bytes on the medium, by whichever stage found it. An [`Artifact`] is that
//! claim once the bytes were read back and hashed, on its way to an
//! [`ArtifactSink`]. A [`LostFile`] is one that was there, and of which nobody
//! knows the bytes.
//!
//! This module uses nothing else of the engine, so that the readers of
//! filesystems, the carvers and the triage share it without knowing one
//! another. What its types serialize to is what a manifest holds: a name or an
//! order of fields changed here changes files people already have.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::iter;
use std::mem;
use std::ops::Range;
use std::sync::Arc;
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

    /// First byte past the end of the range, at most [`u64::MAX`].
    ///
    /// Only a corrupt length can overflow. Saturating keeps the order total
    /// without making the range smaller, which would understate the damage.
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

impl From<ByteRange> for Range<u64> {
    fn from(range: ByteRange) -> Self {
        range.start.get()..range.end_saturating().get()
    }
}

/// Adds the `len` bytes at `at` to `runs`, and to the last of them when they
/// begin where that ends.
pub(crate) fn push_joined(runs: &mut Vec<ByteRange>, at: u64, len: u64) {
    match runs.last_mut() {
        Some(last) if last.end_saturating().get() == at => last.len += len,
        _ => runs.push(ByteRange::new(ByteOffset::new(at), len)),
    }
}

/// Puts `runs` in the order of the medium, and makes one of those that touch.
pub(crate) fn join_runs(runs: &mut Vec<ByteRange>) {
    runs.sort_unstable();
    runs.dedup_by(|next, last| {
        let touch = next.start <= last.end_saturating();
        if touch {
            let end = last.end_saturating().max(next.end_saturating());
            last.len = end.get() - last.start.get();
        }
        touch
    });
}

/// A set of positions, as runs that neither overlap nor touch.
///
/// They count bytes of a medium or clusters of a volume. A question takes
/// logarithmic time, because some are asked about every block of a medium.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spans(
    /// Where each run begins, and where it ends.
    BTreeMap<u64, u64>,
);

impl Spans {
    /// Most runs a set keeps, in about 100 MB: a crafted medium could ask for
    /// any number (`A-BOUNDED-ALLOC`). What a real volume has in use is in as
    /// many runs as it has holes, which are far fewer.
    const MAX_RUNS: usize = 1 << 22;

    /// Adds `run`, and says whether there was room and it held none of it.
    pub fn add(&mut self, run: impl Into<Range<u64>>) -> bool {
        let Range { mut start, mut end } = run.into();
        if start >= end || self.0.len() >= Self::MAX_RUNS {
            return false;
        }
        let is_new = !self.overlaps(start..end);
        while let Some((&before, &until)) = self.0.range(..=end).next_back()
            && until >= start
        {
            self.0.remove(&before);
            start = start.min(before);
            end = end.max(until);
        }
        self.0.insert(start, end);
        is_new
    }

    /// Adds what `bitmap` marks. Each of its bits stands for `unit` positions,
    /// from `first` on and the lowest of a byte first.
    pub(crate) fn add_marked(&mut self, first: u64, unit: u64, bitmap: &[u8]) {
        let bits = bitmap
            .iter()
            .flat_map(|byte| (0..8).map(move |bit| byte >> bit & 1 == 1));
        let mut run = first..first;
        for (index, is_marked) in (0_u64..).zip(bits) {
            if is_marked {
                let start = first.saturating_add(index.saturating_mul(unit));
                if run.end != start {
                    self.add(mem::replace(&mut run, start..start));
                }
                run.end = start.saturating_add(unit);
            }
        }
        self.add(run);
    }

    /// Adds what is in `other`.
    pub(crate) fn unite(&mut self, other: Self) {
        if self.0.is_empty() {
            *self = other;
        } else {
            for (start, end) in other.0 {
                self.add(start..end);
            }
        }
    }

    /// `extents` up to the first byte that is in the set.
    pub(crate) fn before(&self, extents: &[ByteRange]) -> Vec<ByteRange> {
        let mut free = Vec::with_capacity(extents.len());
        for &extent in extents {
            let Range { start, end } = extent.into();
            let until = self.first_in(start).min(end);
            if until > start {
                free.push(ByteRange::new(extent.start, until - start));
            }
            if until < end {
                break;
            }
        }
        free
    }

    /// The runs of the set, in order.
    pub(crate) fn runs(&self) -> impl Iterator<Item = Range<u64>> {
        self.0.iter().map(|(&start, &end)| start..end)
    }

    /// The parts of `run` that are not in the set, in order.
    pub(crate) fn outside(&self, run: impl Into<Range<u64>>) -> impl Iterator<Item = Range<u64>> {
        let Range { start: mut at, end } = run.into();
        iter::from_fn(move || {
            let from = self.first_out(at);
            at = self.first_in(from).min(end);
            (from < end).then_some(from..at)
        })
    }

    /// The first position from `from` on that is in the set.
    #[must_use]
    pub fn first_in(&self, from: u64) -> u64 {
        if self.has(from) {
            return from;
        }
        let next = self.0.range(from..).next();
        next.map_or(u64::MAX, |(&start, _)| start)
    }

    /// The first position from `from` on that is not in the set.
    #[must_use]
    pub fn first_out(&self, from: u64) -> u64 {
        let within = self.0.range(..=from).next_back();
        within.map_or(from, |(_, &end)| end.max(from))
    }

    /// Whether `at` is in the set.
    #[must_use]
    pub fn has(&self, at: u64) -> bool {
        self.first_out(at) != at
    }

    /// Whether any position of `run` is in the set.
    #[must_use]
    pub fn overlaps(&self, run: impl Into<Range<u64>>) -> bool {
        let run = run.into();
        self.first_in(run.start) < run.end
    }
}

impl Extend<ByteRange> for Spans {
    fn extend<I: IntoIterator<Item = ByteRange>>(&mut self, iter: I) {
        for run in iter {
            self.add(run);
        }
    }
}

impl FromIterator<ByteRange> for Spans {
    fn from_iter<I: IntoIterator<Item = ByteRange>>(iter: I) -> Self {
        let mut spans = Self::default();
        spans.extend(iter);
        spans
    }
}

/// The medium could not be read. A damaged structure is no such error: it fails
/// its own parse, and the scan goes on past it.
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

/// Image format of an artifact.
///
/// Exhaustive, so that a new one does not compile until it has a validator, a
/// signature and an extension.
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

    /// The format that a file called `name` should have, by its extension.
    #[must_use]
    pub fn of_name(name: &str) -> Option<Self> {
        let (_, extension) = name.rsplit_once('.')?;
        let known = [
            ("jpg", Self::Jpeg),
            ("jpeg", Self::Jpeg),
            ("jpe", Self::Jpeg),
            ("jfif", Self::Jpeg),
            ("png", Self::Png),
        ];
        let mut known = known.into_iter();
        let is_its = |(known, _): &(&str, Self)| extension.eq_ignore_ascii_case(known);
        known.find(is_its).map(|(_, format)| format)
    }
}

/// The name a manifest records it under, as every `Display` of this vocabulary.
impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// Stage of a scan, the cheapest and most trusted first. That of a finding
/// tells how much work stood behind it.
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
    /// Writing the artifacts, and describing each from the bytes at hand: its
    /// preview, its perceptual hash and its label.
    Report,
    /// Adding what the later stages learned to the records, and writing the
    /// manifest. It recovers nothing, but on a whole disk it takes minutes, and
    /// a run that is silent for minutes looks like one that has stopped.
    Manifest,
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// Evidence tier of an artifact, the weakest first.
///
/// It follows from how the artifact was obtained, and nothing raises it later.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    /// A piece of a photograph whose header is gone, read with that of another one.
    ///
    /// What it shows is the medium's. How bright that is and how strong its contrast
    /// follow from what keeps it between black and white, and nothing says where in the
    /// photograph it belongs. So it is no file that the medium ever held.
    Grafted,
    /// A photograph without what is gone of it, which is grey.
    ///
    /// Its header and its data are the medium's own. The units of the beginning and of the
    /// end are where they belong, because they are counted. In which row a part between two
    /// gaps belongs is read off the thumbnail, and can be one or a few too high or too low.
    /// How bright the part behind a gap is on the whole follows from the thumbnail too, or
    /// from the part above it, so it is right to within a level or two. When only the front
    /// of the header is gone, all of the picture can be there.
    Rebuilt,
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

/// Times recovered from a filesystem's metadata.
///
/// One that is absent was not stored or did not survive. It is never derived
/// from anything else (`A-PROVENANCE`): an invented time is worse than none.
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
    /// When the file was deleted, which the change journal of NTFS and the
    /// freed inodes of ext4 record.
    #[serde(
        rename = "deleted_unix",
        with = "unix",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub deleted: Option<SystemTime>,
}

impl Timestamps {
    /// Whether no timestamp survived.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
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

/// Days from the beginning of 1970 to one of the Gregorian calendar. `None` for
/// one before that, and for a month or a day that no calendar has.
///
/// It is `days_from_civil` of Howard Hinnant's *chrono-Compatible Low-Level Date
/// Algorithms*: a year begins in March, so that a leap day comes last.
pub(crate) fn days_to(year: u16, month: u16, day: u16) -> Option<u64> {
    /// Days in 400 years, and those from the first of March of year 0 to 1970.
    const ERA: u64 = 146_097;
    const TO_1970: u64 = 719_468;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (year, month, day) = (u64::from(year), u64::from(month), u64::from(day));
    let year = year.checked_sub(u64::from(month <= 2))?;
    let (era, year_of_era) = (year / 400, year % 400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    (era * ERA + day_of_era).checked_sub(TO_1970)
}

/// A recorded time as [`unix_seconds`] states it.
pub(crate) mod unix {
    use std::time::{Duration, SystemTime};

    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[expect(clippy::ref_option, reason = "the signature serde calls")]
    pub(crate) fn serialize<S: Serializer>(
        at: &Option<SystemTime>,
        out: S,
    ) -> Result<S::Ok, S::Error> {
        at.map(crate::finding::unix_seconds).serialize(out)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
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

/// What a picture records about itself and the camera that took it.
///
/// This is how people find their own among hundreds of thousands: a camera and
/// a date tell one afternoon from ten years of everything else. It comes before
/// the picture data, so a photograph that is half overwritten still says when
/// it was taken.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Capture {
    /// Camera manufacturer.
    pub make: Option<String>,
    /// Camera model.
    pub model: Option<String>,
    /// When it was taken, as stored: `YYYY:MM:DD HH:MM:SS`. Not parsed, because
    /// it has no time zone and an instant would be invented.
    pub taken: Option<String>,
    /// When the file was last changed, in the same form.
    pub modified: Option<String>,
    /// Pixel dimensions the metadata records. The picture's own header may say
    /// otherwise.
    pub pixels: Option<(u32, u32)>,
}

impl Capture {
    /// Whether anything at all was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Tells which fields were recorded, never what they say: a camera and a date
/// describe a person, and belong in no log and no panic message
/// (`A-NO-CONTENT-IN-LOGS`).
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

/// One RGBA pixel over a white background, as file managers show it.
pub(crate) fn over_white(pixel: [u8; 4]) -> [u8; 3] {
    let [red, green, blue, alpha] = pixel.map(u32::from);
    [red, green, blue].map(|channel| {
        let shown = (channel * alpha + 255 * (255 - alpha)) / 255;
        u8::try_from(shown).unwrap_or(u8::MAX)
    })
}

/// A decoded image, RGBA8, row by row. `Debug` prints its dimensions only
/// (`A-NO-CONTENT-IN-LOGS`).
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
    /// Panics when `pixels` is not `width * height * 4` bytes. Both come from
    /// the same decoder, so a mismatch is a bug and no property of the medium.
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

    /// The rows that are not `missing`, as an image of their own. Of each run of
    /// those the first is given, and the one behind the last.
    pub(crate) fn without(&self, missing: &[[u32; 2]]) -> Self {
        let rows = self
            .pixels
            .chunks_exact(self.width as usize * Self::BYTES_PER_PIXEL);
        let held = (0..self.height).zip(rows).filter(|(row, _)| {
            let is_in = |[first, behind]: &[u32; 2]| (*first..*behind).contains(row);
            !missing.iter().any(is_in)
        });
        let (mut height, mut pixels) = (0, Vec::with_capacity(self.pixels.len()));
        for (_, row) in held {
            height += 1;
            pixels.extend_from_slice(row);
        }
        Self::new(self.width, height, pixels)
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

/// How a photograph goes on behind some of it that is gone.
///
/// The data there says of each block how much brighter it is than the one before,
/// and that one is gone. So this says what no byte of the medium does, and with it
/// anyone can make the file again from the extents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rest {
    /// Which of the extents it begins with, counted from zero.
    pub extent: u32,
    /// The unit (MCU) of the picture that it begins with.
    pub unit: u32,
    /// How many bits of its first byte belong to what is gone.
    pub skipped_bits: u8,
    /// The DC value that the data goes on from, for each component of the scan.
    pub dc_values: [i32; 4],
}

/// A header for the data of an image that has lost its own.
///
/// It has nothing but what says how the data is read, and is made for this data: the size
/// is that of the picture, and the steps between two levels can be others than where it
/// comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lent {
    /// All that stands in front of the data.
    pub header: Box<[u8]>,
    /// Where on the medium the image begins that it comes from, or what is left of the
    /// header of its own. `None` for one that comes from no image there.
    pub by: Option<ByteOffset>,
}

/// One image located by some stage: these extents, in this order, are an image
/// of this format, with this much evidence behind it.
///
/// `Debug` hides [`Finding::name`] and [`Finding::folder`]
/// (`A-NO-CONTENT-IN-LOGS`).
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
    /// Length the metadata states, when it does. More than [`Finding::length`]
    /// means that part of the file was not recovered.
    pub declared_size: Option<u64>,
    /// Timestamps recovered from the source metadata, never invented.
    pub timestamps: Timestamps,
    /// Name from filesystem metadata, when one survived: that of
    /// [`Finding::source_object`].
    pub name: Option<Box<str>>,
    /// The folder that had the file of that name: a path from the root of its
    /// volume, or without a slash in front from the first folder that is known.
    pub folder: Option<Arc<str>>,
    /// Filesystem object the metadata came from: MFT record, inode or first
    /// cluster.
    pub source_object: Option<u64>,
    /// For an embedded thumbnail, the offset of the candidate it was found in.
    pub parent: Option<ByteOffset>,
    /// Where a photograph that is not whole may go on, when it does at one of two
    /// places and nothing says at which. Neither is among the extents.
    pub may_go_on_at: Option<[ByteOffset; 2]>,
    /// The parts of a photograph behind what is gone of it. The file is then not
    /// what the extents hold one behind the other, but what
    /// [`compose`](crate::carve::compose::compose) makes of them.
    pub rests: Box<[Rest]>,
    /// The header that the data is read with when its own is gone. Then all of the
    /// extents are of [`Finding::rests`].
    pub lent: Option<Lent>,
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
            name: None,
            folder: None,
            source_object: None,
            parent: None,
            may_go_on_at: None,
            rests: Box::default(),
            lent: None,
        }
    }

    /// Total length in bytes: the sum of the extent lengths.
    #[must_use]
    pub fn length(&self) -> u64 {
        self.extents
            .iter()
            .fold(0_u64, |sum, extent| sum.saturating_add(extent.len))
    }

    /// How long the file was that had these bytes. `None` when nothing tells.
    ///
    /// What is gone in the middle of a photograph lies between its parts, in a
    /// file that lay in one piece.
    pub(crate) fn file_length(&self) -> Option<u64> {
        let is_whole = self.confidence > Confidence::PartialOrThumbnail;
        if !is_whole && self.confidence != Confidence::Rebuilt {
            return None;
        }
        if self.declared_size.is_some() {
            return self.declared_size;
        }
        let gaps = self.rests.iter().map(|rest| {
            let at = usize::try_from(rest.extent).ok()?;
            let before = self.extents.get(at.checked_sub(1)?)?;
            let behind = self.extents.get(at)?;
            let end = before.end_saturating().get();
            behind.start.get().checked_sub(end)
        });
        let gaps = gaps.sum::<Option<u64>>()?;
        Some(self.length().saturating_add(gaps))
    }

    /// Bytes the metadata expected and the extents do not cover. Not zero means
    /// that the recovery is partial (`A-CONFIDENCE-HONEST`).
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

    /// Whether it is the picture that `other`, which is no weaker, is. No two
    /// begin at one byte.
    ///
    /// Two files can share their first bytes and go on apart, where a file
    /// system copies on write. Both are whole then, and it says so of each.
    fn is_picture_of(&self, other: &Self) -> bool {
        let is_whole_file =
            self.stage == Stage::Filesystem && self.confidence > Confidence::PartialOrThumbnail;
        let is_own = is_whole_file || self.parent.is_some();
        self.extents == other.extents || self.start() == other.start() && !is_own
    }

    /// Whether every byte of it is one of `other`'s. Those that lie between two
    /// extents of a file belong to another.
    fn is_part_of(&self, other: &Self) -> bool {
        let mut runs = other.extents.clone();
        runs.sort_unstable();
        self.extents.iter().all(|extent| {
            let after = runs.partition_point(|run| run.start <= extent.start);
            let around = runs[..after].last();
            around.is_some_and(|run| run.contains(*extent))
        })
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
            .field("name", &self.name.as_ref().map(|_| "<redacted>"))
            .field("folder", &self.folder.as_ref().map(|_| "<redacted>"))
            .field("source_object", &self.source_object)
            .field("parent", &self.parent)
            .field("may_go_on_at", &self.may_go_on_at)
            .field("rests", &self.rests)
            .field("lent", &self.lent.as_ref().map(|lent| lent.by))
            .finish()
    }
}

/// A picture or a film that was on the medium and that nothing brought back under
/// its name.
///
/// It says that the file existed, and nothing about any bytes
/// (`A-CONFIDENCE-HONEST`). `Debug` hides its name and its folder
/// (`A-NO-CONTENT-IN-LOGS`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostFile {
    /// File name. The first manifests that had such files left it out of one
    /// whose record had none, which is then empty here.
    #[serde(default)]
    pub name: String,
    /// The folder it was in, as [`Finding::folder`] says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<Arc<str>>,
    /// File size in bytes.
    pub size: u64,
    /// When it was made, last written and deleted.
    #[serde(flatten)]
    pub timestamps: Timestamps,
    /// What it is known from: where its MFT record, its entry in an index or the
    /// folder that listed it lay, its inode number or its first cluster.
    #[serde(default, alias = "record_at", skip_serializing_if = "Option::is_none")]
    pub source_object: Option<u64>,
}

impl fmt::Debug for LostFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LostFile")
            .field("name", &"<redacted>")
            .field("folder", &self.folder.as_ref().map(|_| "<redacted>"))
            .field("size", &self.size)
            .field("timestamps", &self.timestamps)
            .field("source_object", &self.source_object)
            .finish()
    }
}

/// Whether a picture of `pixels` is at least `floor` on its long side. One of
/// unknown size is not known to be small and clears every floor.
pub(crate) fn clears_floor(pixels: Option<(u32, u32)>, floor: u32) -> bool {
    pixels.is_none_or(|(width, height)| width.max(height) >= floor)
}

/// A finding whose bytes were read back, on its way to an [`ArtifactSink`].
#[derive(Clone, Copy, Debug)]
pub struct Artifact<'a> {
    /// What was recovered, from where, and on what evidence.
    pub finding: &'a Finding,
    /// How many bytes it has: those of its extents, or for a photograph with
    /// [`Finding::rests`] those of the file that was made of them.
    pub length: u64,
    /// SHA-256 of the artifact's bytes, taken when they were read.
    pub sha256: Digest,
    /// Width and height, as the picture's own header declares them: what tells
    /// a photograph from the icons and cache entries a used disk is full of.
    /// Absent when there is no header, or when it declares a frame out of
    /// bounds.
    pub pixels: Option<(u32, u32)>,
    /// The rows of pixels that are grey, all or part of them, because what they
    /// showed is gone: the first of them, and the one behind the last.
    pub missing_rows: &'a [[u32; 2]],
    /// What the picture records about itself and the camera that made it.
    pub capture: &'a Capture,
    /// The file that this probably was, when no file system names it. A
    /// deduction from its size and its dates, and no evidence of what the bytes
    /// are (`A-CONFIDENCE-HONEST`).
    pub probable_file: Option<&'a LostFile>,
}

/// Receives validated artifacts and decides where their bytes land.
///
/// The digest in [`Artifact::sha256`] is taken from the bytes the sink reads,
/// so a medium that changed meanwhile ends the scan instead of leaving a digest
/// of other bytes.
pub trait ArtifactSink {
    /// What this sink fails with.
    type Error: Error + Send + Sync + 'static;

    /// Accepts one artifact, whose bytes `bytes` yields.
    ///
    /// # Errors
    ///
    /// Fails when it cannot be stored or `bytes` cannot be read. Either ends
    /// the scan.
    fn accept(&mut self, artifact: &Artifact<'_>, bytes: &mut dyn Read) -> Result<(), Self::Error>;

    /// Records an artifact below the size floor, whose bytes are not stored.
    /// The record is as complete as any other, and its extents say where the
    /// bytes are.
    ///
    /// # Errors
    ///
    /// Fails when the record cannot be kept.
    fn omit(&mut self, artifact: &Artifact<'_>) -> Result<(), Self::Error> {
        let _ = artifact;
        Ok(())
    }

    /// Accepts a preview of an artifact accepted before, named by its hash.
    ///
    /// A preview can be made again from the artifact. One that cannot be stored
    /// is counted, and the artifact stays recovered.
    ///
    /// # Errors
    ///
    /// Fails when the preview cannot be stored.
    fn preview(&mut self, sha256: Digest, jpeg: &[u8]) -> Result<(), Self::Error> {
        let _ = (sha256, jpeg);
        Ok(())
    }
}

/// Drops what cannot be reported and orders the rest.
///
/// Two stages often find the same image: the filesystem names it, and carving
/// finds its signature. The strongest evidence for each set of bytes is kept.
/// Duplicates by content come later, because telling them takes the bytes.
///
/// What goes, in this order: findings without bytes, findings the medium could
/// not read, all but the strongest of those that begin at one byte, and
/// findings inside another at least as strong. An embedded thumbnail stays,
/// because it always lies inside its parent and is another picture.
///
/// Returns how many were lost to unreadable bytes, so that a damaged medium
/// does not read like an empty one (`A-CONFIDENCE-HONEST`). The order is total
/// over the findings' own fields, so two runs write the same manifest.
pub(crate) fn consolidate(findings: &mut Vec<Finding>, unreadable: &[ByteRange]) -> u64 {
    let unreadable: Spans = unreadable.iter().copied().collect();
    let mut dropped_unreadable = 0_u64;
    findings.retain_mut(|finding| {
        let (held, whole) = (finding.length(), finding.file_length());
        finding.extents = unreadable.before(&finding.extents).into();
        if finding.length() < held {
            // What lies before the damage reads and is the beginning of the
            // picture. Nothing is padded, and the length the whole should have
            // states what is missing.
            dropped_unreadable += 1;
            let left = finding.extents.len();
            let is_there = |rest: &&Rest| usize::try_from(rest.extent).is_ok_and(|at| at < left);
            finding.rests = finding.rests.iter().filter(is_there).copied().collect();
            if finding.rests.is_empty() {
                finding.confidence = Confidence::PartialOrThumbnail;
            }
            finding.declared_size.get_or_insert(whole.unwrap_or(held));
        }
        finding.length() > 0
    });

    // Of a picture that is not whole, the parts on both sides of what is gone show
    // more than one of them does.
    let strength = |finding: &Finding| {
        let confidence = finding.confidence;
        let is_whole = confidence > Confidence::PartialOrThumbnail;
        (is_whole, confidence == Confidence::Rebuilt, confidence)
    };
    findings.sort_by(|a, b| {
        a.start()
            .cmp(&b.start())
            // Strongest evidence first, so it is the one kept. Of two parts of a
            // picture, the file system knows where its own ends.
            .then(strength(b).cmp(&strength(a)))
            .then(a.stage.cmp(&b.stage))
            .then(b.length().cmp(&a.length()))
            .then(a.format.cmp(&b.format))
            .then(a.extents.cmp(&b.extents))
    });

    // The strongest stays, with what only the others knew.
    findings.dedup_by(|dropped, kept| {
        if !dropped.is_picture_of(kept) {
            return false;
        }
        // No picture is longer than its file. This one took the place of the
        // file the other is about.
        if dropped
            .declared_size
            .is_some_and(|size| size < kept.length())
        {
            return true;
        }
        // A name goes with the object it was read from. On another it would
        // claim what stands nowhere on the medium (`A-PROVENANCE`).
        if kept.name.is_none() && kept.source_object.is_none() {
            (kept.name, kept.folder) = (dropped.name.take(), dropped.folder.take());
            kept.source_object = dropped.source_object;
        } else if kept.name.is_none() && kept.source_object == dropped.source_object {
            (kept.name, kept.folder) = (dropped.name.take(), dropped.folder.take());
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
            // A thumbnail that carves on its own is still a thumbnail. That
            // says what the bytes are, and only metadata knows better.
            if kept.stage == Stage::Carve {
                kept.confidence = kept.confidence.min(dropped.confidence);
            }
        }
        true
    });

    drop_parts(findings);
    dropped_unreadable
}

/// Drops the findings that are part of another at least as strong. `findings`
/// are in the order of where they begin.
///
/// Each is compared only with those that have a run of bytes around its first
/// one. Without that, one weak carve that spans thousands of files the file
/// system named would have each compared with all the others: hours, on a real
/// disk, in a stage that says nothing.
fn drop_parts(findings: &mut Vec<Finding>) {
    let mut runs: Vec<(ByteRange, usize)> = Vec::new();
    for (index, finding) in findings.iter().enumerate() {
        runs.extend(finding.extents.iter().map(|&extent| (extent, index)));
    }
    runs.sort_unstable();
    let mut runs = runs.into_iter().peekable();
    // Those that begin no later than the finding at hand, by where they end and
    // whose they are, the furthest first.
    let mut begun: BTreeSet<(Reverse<ByteOffset>, usize)> = BTreeSet::new();

    let mut is_part = Vec::with_capacity(findings.len());
    for (index, finding) in findings.iter().enumerate() {
        while let Some((run, owner)) = runs.next_if(|(run, _)| run.start <= finding.start()) {
            begun.insert((Reverse(run.end_saturating()), owner));
        }
        let first = finding.extents.first();
        let end = first.map_or(finding.start(), |extent| extent.end_saturating());
        let mut around = begun
            .iter()
            .take_while(|(Reverse(reach), _)| *reach >= end)
            .map(|&(_, owner)| owner);
        is_part.push(
            finding.parent.is_none()
                && around.any(|owner| {
                    let other = &findings[owner];
                    // Of two with the same bytes, the one that comes first stays.
                    let rank = |of: &Finding, index| (Reverse(of.length()), index);
                    rank(other, owner) < rank(finding, index)
                        && other.confidence >= finding.confidence
                        && finding.is_part_of(other)
                }),
        );
    }
    let mut is_part = is_part.into_iter();
    findings.retain(|_| is_part.next() == Some(false));
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::{
        ByteOffset, ByteRange, Confidence, Finding, Format, Rest, Spans, Stage, consolidate,
        days_to, join_runs, push_joined,
    };

    /// Merges findings the way a scan does.
    fn merged(mut findings: Vec<Finding>) -> Vec<Finding> {
        consolidate(&mut findings, &[]);
        findings
    }

    /// A carved picture at this tier, in `extents` of a start and a length.
    fn finding(confidence: Confidence, extents: &[(u64, u64)]) -> Finding {
        let extents = extents.iter();
        let extents: Vec<ByteRange> = extents
            .map(|&(start, len)| ByteRange::new(ByteOffset::new(start), len))
            .collect();
        Finding::new(Format::Jpeg, Stage::Carve, confidence, extents)
    }

    #[test]
    fn a_day_of_the_calendar_is_counted_from_1970() {
        let mut days = 0;
        // After four hundred years the same days come again.
        for year in 1970_u16..2370 {
            let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            let february = if is_leap { 29 } else { 28 };
            let lengths = [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
            for (month, length) in (1..).zip(lengths) {
                for day in 1..=length {
                    assert_eq!(
                        days_to(year, month, day),
                        Some(days),
                        "{year}-{month}-{day}"
                    );
                    days += 1;
                }
            }
        }
        let none = [
            (1969, 12, 31),
            (0, 1, 1),
            (2008, 0, 1),
            (2008, 13, 1),
            (2008, 1, 0),
            (2008, 1, 32),
        ];
        for (year, month, day) in none {
            assert_eq!(days_to(year, month, day), None, "{year}-{month}-{day}");
        }
    }

    #[test]
    fn a_set_of_spans_is_what_was_added_whatever_the_order() {
        // One run that others touch, overlap, lie in and join.
        let runs = [(10, 20), (30, 40), (20, 25), (35, 50), (12, 15), (25, 30)];
        let is_new = [true, true, true, false, false, true];
        let mut spans = Spans::default();
        for (index, (start, end)) in runs.into_iter().enumerate() {
            assert_eq!(spans.add(start..end), is_new[index], "{start}..{end}");
        }
        assert!(!spans.add(60..60), "nothing to add");
        spans.add(70..80);

        let held = |at: &u64| (10..50).contains(at) || (70..80).contains(at);
        for at in 0..90 {
            assert_eq!(spans.has(at), held(&at), "{at}");
            let next = (at..90).find(held).unwrap_or(u64::MAX);
            assert_eq!(spans.first_in(at), next, "the next from {at} on");
            let gap = (at..=90).find(|at| !held(at));
            assert_eq!(Some(spans.first_out(at)), gap, "the next hole from {at} on");
            for end in at + 1..90 {
                assert_eq!(
                    spans.overlaps(at..end),
                    (at..end).any(|at| held(&at)),
                    "{at}..{end}"
                );
            }
        }
        assert_eq!(spans.0.len(), 2, "runs that touch are one");

        for (start, end) in [(0, 90), (15, 45), (45, 75), (5, 10), (50, 70), (7, 7)] {
            let parts: Vec<u64> = spans.outside(start..end).flatten().collect();
            let free: Vec<u64> = (start..end).filter(|at| !held(at)).collect();
            assert_eq!(parts, free, "{start}..{end}");
        }
    }

    #[test]
    fn two_sets_of_spans_make_the_one_with_both() {
        let set = |runs: &[(u64, u64)]| {
            let mut spans = Spans::default();
            for &(start, end) in runs {
                spans.add(start..end);
            }
            spans
        };
        let (left, right) = ([(10, 20), (40, 50)], [(0, 5), (15, 40)]);
        for (first, second) in [(left, right), (right, left)] {
            let mut both = set(&first);
            both.unite(set(&second));
            assert!(both.runs().eq([0..5, 10..50]), "{both:?}");
        }
        let mut both = Spans::default();
        both.unite(set(&left));
        assert!(both.runs().eq([10..20, 40..50]), "{both:?}");
    }

    #[test]
    fn runs_that_touch_or_overlap_become_one() {
        let run = |start, len| ByteRange::new(ByteOffset::new(start), len);
        let mut runs = vec![run(40, 10), run(0, 10), run(10, 5), run(42, 3), run(12, 8)];
        join_runs(&mut runs);
        assert_eq!(runs, [run(0, 20), run(40, 10)]);

        push_joined(&mut runs, 50, 5);
        push_joined(&mut runs, 60, 5);
        assert_eq!(runs, [run(0, 20), run(40, 15), run(60, 5)]);
    }

    #[test]
    fn a_file_ends_before_the_first_byte_that_is_in_a_set() {
        let file = |extents: &[(u64, u64)]| finding(Confidence::FsMetadata, extents).extents;
        let set: Spans = [ByteRange::new(ByteOffset::new(100), 10)]
            .into_iter()
            .collect();
        // The pieces of a file are not in the order of the medium.
        for (extents, before) in [
            (
                vec![(200, 10), (95, 10), (300, 10)],
                vec![(200, 10), (95, 5)],
            ),
            (vec![(200, 10), (105, 10), (300, 10)], vec![(200, 10)]),
            (vec![(100, 1), (200, 10)], vec![]),
            (vec![(110, 10), (90, 10)], vec![(110, 10), (90, 10)]),
        ] {
            assert_eq!(set.before(&file(&extents)), *file(&before), "{extents:?}");
        }
    }

    #[test]
    fn a_picture_ends_before_the_first_damage_it_meets() {
        let damage = [ByteRange::new(ByteOffset::new(100), 10)];
        // Its pieces are not in the order of the medium.
        let mut findings = vec![
            finding(Confidence::FsMetadata, &[(200, 10), (95, 10), (300, 10)]),
            finding(Confidence::ContiguousCarve, &[(110, 10)]),
            finding(Confidence::ContiguousCarve, &[(105, 60)]),
        ];
        let whole = findings[1].clone();

        assert_eq!(consolidate(&mut findings, &damage), 2);

        let head = Finding {
            declared_size: Some(30),
            ..finding(Confidence::PartialOrThumbnail, &[(200, 10), (95, 5)])
        };
        assert_eq!(findings, [whole, head]);
    }

    /// A photograph with a gap in it, behind which it goes on with its second extent.
    fn rebuilt() -> Finding {
        let rest = Rest {
            extent: 1,
            unit: 700,
            skipped_bits: 3,
            dc_values: [1, -2, 3, 0],
        };
        Finding {
            stage: Stage::Reassembly,
            rests: [rest].into(),
            ..finding(Confidence::Rebuilt, &[(0, 100), (300, 50)])
        }
    }

    #[test]
    fn a_photograph_with_a_gap_keeps_the_part_behind_it_that_reads() {
        for (bad, extents, confidence) in [
            (320, &[(0, 100), (300, 20)][..], Confidence::Rebuilt),
            (300, &[(0, 100)], Confidence::PartialOrThumbnail),
            (40, &[(0, 40)], Confidence::PartialOrThumbnail),
        ] {
            let damage = [ByteRange::new(ByteOffset::new(bad), 10)];
            let mut findings = vec![rebuilt()];
            assert_eq!(consolidate(&mut findings, &damage), 1);
            let left = extents.len();
            let expected = Finding {
                rests: rebuilt().rests[..left - 1].into(),
                declared_size: Some(350),
                stage: Stage::Reassembly,
                ..finding(confidence, extents)
            };
            assert_eq!(findings, [expected], "{bad}");
        }
    }

    /// The file system knows the file, and the search what is left of its picture.
    #[test]
    fn a_photograph_with_a_gap_has_the_name_of_the_file_that_begins_there() {
        let named = Finding {
            stage: Stage::Filesystem,
            name: Some("IMG_4471.JPG".into()),
            folder: Some("/DCIM/100CANON".into()),
            source_object: Some(100),
            declared_size: Some(350),
            ..finding(Confidence::PartialOrThumbnail, &[(0, 200)])
        };
        let [only] = &*merged(vec![named.clone(), rebuilt()]) else {
            panic!("one photograph");
        };
        assert_eq!(
            (only.confidence, only.name.as_ref()),
            (Confidence::Rebuilt, named.name.as_ref())
        );
        assert_eq!(
            (&only.folder, only.source_object),
            (&named.folder, Some(100))
        );
        assert_eq!(only.missing_bytes(), 200, "what lies between the two parts");

        // All of it is more than what is left of it.
        let whole = finding(Confidence::Reassembled, &[(0, 100), (900, 250)]);
        assert_eq!(merged(vec![rebuilt(), whole.clone()]), [whole]);
    }

    #[test]
    fn a_name_is_never_reported_against_a_different_filesystem_object() {
        // One is named, the other is not, and they come from different objects.
        let named = Finding {
            name: Some("IMG_4471.JPG".into()),
            source_object: Some(100),
            ..finding(Confidence::FsMetadata, &[(4096, 16)])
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

    #[test]
    fn a_name_comes_with_the_folder_that_had_it() {
        let named = Finding {
            name: Some("IMG_4471.JPG".into()),
            folder: Some("/DCIM/100CANON".into()),
            source_object: Some(100),
            ..finding(Confidence::Reassembled, &[(4096, 16)])
        };
        // The one that stays was carved, or read from the same object.
        for source_object in [None, Some(100)] {
            let nameless = Finding {
                source_object,
                ..finding(Confidence::ContiguousCarve, &[(4096, 16)])
            };
            let merged = merged(vec![named.clone(), nameless]);
            let [only] = merged.as_slice() else {
                panic!("identical extents collapse to one finding");
            };
            assert_eq!(only.confidence, Confidence::ContiguousCarve);
            assert_eq!(only.name, named.name);
            assert_eq!(only.folder, named.folder);
        }
    }

    #[test]
    fn only_what_lies_in_the_pieces_of_a_file_is_part_of_it() {
        let whole = finding(Confidence::FsMetadata, &[(8192, 4096), (0, 4096)]);
        for (extents, is_part) in [
            (vec![(8192, 4096)], true),
            (vec![(100, 50)], true),
            (vec![(100, 50), (8192, 10)], true),
            // Another file had the clusters between, and one may run across.
            (vec![(4096, 4096)], false),
            (vec![(4000, 200)], false),
            (vec![(100, 50), (5000, 10)], false),
            // The same bytes, put together otherwise.
            (vec![(0, 4096), (8192, 4096)], true),
        ] {
            let other = finding(Confidence::FsMetadata, &extents);
            let kept = merged(vec![other, whole.clone()]);
            assert_eq!(kept.len(), if is_part { 1 } else { 2 }, "{extents:?}");
        }
        // Weaker evidence covers nothing.
        let carved = finding(Confidence::ContiguousCarve, &[(0, 12288)]);
        assert_eq!(merged(vec![carved, whole]).len(), 2);
    }

    #[test]
    fn two_whole_files_can_begin_at_one_byte() {
        let file = |confidence, extents: &[(u64, u64)]| Finding {
            stage: Stage::Filesystem,
            ..finding(confidence, extents)
        };
        // A copy shares what was not changed in it.
        let original = file(Confidence::FsMetadata, &[(0, 8192)]);
        let copy = file(Confidence::FsMetadata, &[(0, 4096), (20480, 4096)]);
        let part = file(Confidence::PartialOrThumbnail, &[(0, 4096), (12288, 4096)]);

        let kept = merged(vec![part, original.clone(), copy.clone()]);

        assert_eq!(kept, [copy, original]);
    }

    /// A carve that runs across `count` files the file system named. It is weaker
    /// evidence than they are, so it covers none of them and all are kept.
    fn spanning_carve_over_named_files(count: u64) -> Vec<Finding> {
        let carve = finding(Confidence::ContiguousCarve, &[(0, count * 4096 + 4096)]);
        let files =
            (0..count).map(|index| finding(Confidence::FsMetadata, &[(index * 4096 + 16, 512)]));
        [carve].into_iter().chain(files).collect()
    }

    #[test]
    fn merging_scales_with_the_findings_rather_than_their_square() {
        // As many findings either way, on one medium or on several. Both take
        // about as long, so a busy machine holds up one as much as the other.
        const ALL: u64 = 32_000;
        let time = |count: u64| {
            let media = (0..ALL / count).map(|_| spanning_carve_over_named_files(count));
            let media: Vec<_> = media.collect();
            let at = Instant::now();
            for findings in media {
                assert_eq!(merged(findings).len() as u64, count + 1);
            }
            at.elapsed().as_secs_f64()
        };
        let fastest = |count| (0..5).map(|_| time(count)).fold(f64::INFINITY, f64::min);
        let apart = fastest(1_000).max(f64::MIN_POSITIVE);
        let together = fastest(ALL);

        // Were each compared with all the others, there would be 32 times the
        // work when they are together.
        let growth = together / apart;
        assert!(
            growth < 12.0,
            "as many findings cost {growth:.0} times the work on one medium, which is the \
             shape of a quadratic search, not a linear one"
        );
    }
}
