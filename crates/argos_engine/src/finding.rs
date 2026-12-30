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

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::iter;
use std::mem;
use std::ops::Range;
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Prints each type under the name that a manifest records.
macro_rules! display_as_serialized {
    ($($type:ty),+) => {
        $(impl std::fmt::Display for $type {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                serde::Serialize::serialize(self, f)
            }
        })+
    };
}
pub(crate) use display_as_serialized;

/// Implements `Debug` without showing the fields that hold content or identify a person. A new
/// field does not compile until it is among those shown or those hidden.
macro_rules! debug_redacting {
    ($type:ident { $($shown:ident),+ } hides { $($hidden:ident),+ }) => {
        impl std::fmt::Debug for $type {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                #[expect(clippy::unneeded_field_pattern, reason = "a new field has to be listed")]
                let Self { $($shown,)+ $($hidden: _),+ } = self;
                f.debug_struct(stringify!($type))
                    $(.field(stringify!($shown), $shown))+
                    $(.field(stringify!($hidden), &"<redacted>"))+
                    .finish()
            }
        }
    };
}
pub(crate) use debug_redacting;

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

impl From<Range<u64>> for ByteRange {
    fn from(range: Range<u64>) -> Self {
        let len = range.end.saturating_sub(range.start);
        Self::new(ByteOffset::new(range.start), len)
    }
}

/// How many bytes `extents` have together.
pub(crate) fn total_len(extents: &[ByteRange]) -> u64 {
    extents
        .iter()
        .fold(0, |sum, extent| sum.saturating_add(extent.len))
}

/// Adds the `len` bytes at `at` to `runs`, and to the last of them when they
/// begin where that ends.
pub(crate) fn push_coalescing(runs: &mut Vec<ByteRange>, at: u64, len: u64) {
    match runs.last_mut() {
        Some(last) if last.end_saturating().get() == at => last.len += len,
        _ => runs.push(ByteRange::new(ByteOffset::new(at), len)),
    }
}

/// Puts `runs` in the order of the medium, and makes one of those that touch.
pub(crate) fn sort_and_coalesce(runs: &mut Vec<ByteRange>) {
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
pub struct Spans {
    end_by_start: BTreeMap<u64, u64>,
}

impl Spans {
    /// Most runs a set keeps, in about 100 MB: a crafted medium could ask for
    /// any number (`A-BOUNDED-ALLOC`). What a real volume has in use is in as
    /// many runs as it has holes, which are far fewer.
    const MAX_RUNS: usize = 1 << 22;

    /// Adds `run`, and says whether there was room and it held none of it.
    pub fn insert(&mut self, run: impl Into<Range<u64>>) -> bool {
        let Range { mut start, mut end } = run.into();
        if start >= end || self.end_by_start.len() >= Self::MAX_RUNS {
            return false;
        }
        let is_new = !self.overlaps(start..end);
        while let Some((&before, &until)) = self.end_by_start.range(..=end).next_back()
            && until >= start
        {
            self.end_by_start.remove(&before);
            start = start.min(before);
            end = end.max(until);
        }
        self.end_by_start.insert(start, end);
        is_new
    }

    /// Adds what `bitmap` marks, from position `first` on and the lowest bit of a byte first.
    pub(crate) fn insert_bitmap(&mut self, first: u64, positions_per_bit: u64, bitmap: &[u8]) {
        let bits = bitmap
            .iter()
            .flat_map(|byte| (0..8).map(move |bit| byte >> bit & 1 == 1));
        let mut run = first..first;
        for (index, is_marked) in (0_u64..).zip(bits) {
            if is_marked {
                let start = first.saturating_add(index.saturating_mul(positions_per_bit));
                if run.end != start {
                    self.insert(mem::replace(&mut run, start..start));
                }
                run.end = start.saturating_add(positions_per_bit);
            }
        }
        self.insert(run);
    }

    /// Adds what is in `other`.
    pub(crate) fn unite(&mut self, other: Self) {
        if self.end_by_start.is_empty() {
            *self = other;
        } else {
            for (start, end) in other.end_by_start {
                self.insert(start..end);
            }
        }
    }

    /// `extents` up to the first byte that is in the set.
    pub(crate) fn uncovered_prefix(&self, extents: &[ByteRange]) -> Vec<ByteRange> {
        let mut prefix = Vec::with_capacity(extents.len());
        for &extent in extents {
            let Range { start, end } = extent.into();
            let until = self.next_covered(start).min(end);
            if until > start {
                prefix.push(ByteRange::from(start..until));
            }
            if until < end {
                break;
            }
        }
        prefix
    }

    /// The runs of the set, in order.
    pub(crate) fn runs(&self) -> impl Iterator<Item = Range<u64>> {
        self.end_by_start.iter().map(|(&start, &end)| start..end)
    }

    /// The parts of `run` that are not in the set, in order.
    pub(crate) fn gaps_in(&self, run: impl Into<Range<u64>>) -> impl Iterator<Item = Range<u64>> {
        let Range { start: mut at, end } = run.into();
        iter::from_fn(move || {
            let from = self.next_uncovered(at);
            at = self.next_covered(from).min(end);
            (from < end).then_some(from..at)
        })
    }

    /// The first position from `from` on that is in the set.
    #[must_use]
    pub fn next_covered(&self, from: u64) -> u64 {
        if self.contains(from) {
            return from;
        }
        let mut behind = self.end_by_start.range(from..);
        behind.next().map_or(u64::MAX, |(&start, _)| start)
    }

    /// The first position from `from` on that is not in the set.
    #[must_use]
    pub fn next_uncovered(&self, from: u64) -> u64 {
        let mut up_to = self.end_by_start.range(..=from);
        up_to.next_back().map_or(from, |(_, &end)| end.max(from))
    }

    /// Whether `at` is in the set.
    #[must_use]
    pub fn contains(&self, at: u64) -> bool {
        self.next_uncovered(at) != at
    }

    /// Whether any position of `run` is in the set.
    #[must_use]
    pub fn overlaps(&self, run: impl Into<Range<u64>>) -> bool {
        let run = run.into();
        self.next_covered(run.start) < run.end
    }
}

impl Extend<ByteRange> for Spans {
    fn extend<I: IntoIterator<Item = ByteRange>>(&mut self, iter: I) {
        for run in iter {
            self.insert(run);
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
#[derive(Debug, thiserror::Error)]
#[error("cannot read the medium at byte {offset}: {source}")]
pub struct MediumError {
    offset: ByteOffset,
    source: io::Error,
}

impl MediumError {
    pub(crate) fn new(offset: ByteOffset, source: io::Error) -> Self {
        Self { offset, source }
    }

    /// Where the read that failed began.
    #[must_use]
    pub fn offset(&self) -> ByteOffset {
        self.offset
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
        match extension.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" | "jpe" | "jfif" => Some(Self::Jpeg),
            "png" => Some(Self::Png),
            _ => None,
        }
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

display_as_serialized!(Format, Stage, Confidence);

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
pub(crate) fn days_since_epoch(year: u16, month: u16, day: u16) -> Option<u64> {
    const DAYS_IN_400_YEARS: u64 = 146_097;
    const DAYS_FROM_MARCH_OF_YEAR_0_TO_1970: u64 = 719_468;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (year, month, day) = (u64::from(year), u64::from(month), u64::from(day));
    let year = year.checked_sub(u64::from(month <= 2))?;
    let (era, year_of_era) = (year / 400, year % 400);
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    (era * DAYS_IN_400_YEARS + day_of_era).checked_sub(DAYS_FROM_MARCH_OF_YEAR_0_TO_1970)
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

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({self})")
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

debug_redacting!(Capture { pixels } hides { make, model, taken, modified });

impl Capture {
    /// Whether anything at all was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// One RGBA pixel over a white background, as file managers show it.
pub(crate) fn composite_over_white(pixel: [u8; 4]) -> [u8; 3] {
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

debug_redacting!(PixelImage { width, height } hides { pixels });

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
    pub(crate) fn without_rows(&self, missing: &[[u32; 2]]) -> Self {
        let row_bytes = self.width as usize * Self::BYTES_PER_PIXEL;
        let is_missing = |row| {
            missing
                .iter()
                .any(|&[first, end]| (first..end).contains(&row))
        };
        let (mut height, mut pixels) = (0, Vec::with_capacity(self.pixels.len()));
        for (row, bytes) in (0..self.height).zip(self.pixels.chunks_exact(row_bytes)) {
            if !is_missing(row) {
                height += 1;
                pixels.extend_from_slice(bytes);
            }
        }
        Self::new(self.width, height, pixels)
    }
}

/// How a photograph goes on behind some of it that is gone.
///
/// The data there says of each block how much brighter it is than the one before,
/// and that one is gone. So this says what no byte of the medium does, and with it
/// anyone can make the file again from the extents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumePoint {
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
#[derive(Clone, PartialEq, Eq)]
pub struct DonatedHeader {
    /// All that stands in front of the data.
    pub bytes: Box<[u8]>,
    /// Where on the medium the image begins that it comes from, or what is left of the
    /// header of its own. `None` for one that comes from no image there.
    pub donor: Option<ByteOffset>,
}

debug_redacting!(DonatedHeader { donor } hides { bytes });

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
    pub possible_continuations: Option<[ByteOffset; 2]>,
    /// The parts of a photograph behind what is gone of it. The file is then not
    /// what the extents hold one behind the other, but what
    /// [`compose`](crate::carve::compose::compose) makes of them.
    pub resume_points: Box<[ResumePoint]>,
    /// The header that the data is read with when its own is gone. Then all of the
    /// extents are of [`Finding::resume_points`].
    pub donated_header: Option<DonatedHeader>,
}

debug_redacting!(Finding {
    format, stage, confidence, extents, declared_size, timestamps, source_object, parent,
    possible_continuations, resume_points, donated_header
} hides { name, folder });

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
            possible_continuations: None,
            resume_points: Box::default(),
            donated_header: None,
        }
    }

    /// Total length in bytes: the sum of the extent lengths.
    #[must_use]
    pub fn length(&self) -> u64 {
        total_len(&self.extents)
    }

    /// Whether the evidence is that all of the picture is there.
    pub(crate) fn is_whole(&self) -> bool {
        self.confidence > Confidence::PartialOrThumbnail
    }

    /// How long the file was that had these bytes. `None` when nothing tells.
    ///
    /// What is gone in the middle of a photograph lies between its parts, in a
    /// file that lay in one piece.
    pub(crate) fn file_length(&self) -> Option<u64> {
        if !self.is_whole() && self.confidence != Confidence::Rebuilt {
            return None;
        }
        if self.declared_size.is_some() {
            return self.declared_size;
        }
        let gap_before = |point: &ResumePoint| {
            let extent = usize::try_from(point.extent).ok()?;
            let before = self.extents.get(extent.checked_sub(1)?)?;
            let behind = self.extents.get(extent)?;
            let end = before.end_saturating().get();
            behind.start.get().checked_sub(end)
        };
        let gaps: Option<u64> = self.resume_points.iter().map(gap_before).sum();
        Some(self.length().saturating_add(gaps?))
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

debug_redacting!(LostFile { size, timestamps, source_object } hides { name, folder });

/// Whether a picture of `pixels` is large enough. One of unknown size is not known to be small.
pub(crate) fn meets_min_long_side(pixels: Option<(u32, u32)>, min_long_side: u32) -> bool {
    pixels.is_none_or(|(width, height)| width.max(height) >= min_long_side)
}

/// A finding whose bytes were read back, on its way to an [`ArtifactSink`].
#[derive(Clone, Copy, Debug)]
pub struct Artifact<'a> {
    /// What was recovered, from where, and on what evidence.
    pub finding: &'a Finding,
    /// How many bytes it has: those of its extents, or for a photograph with
    /// [`Finding::resume_points`] those of the file that was made of them.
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

#[cfg(test)]
mod tests {
    use super::{
        ByteOffset, ByteRange, Spans, days_since_epoch, push_coalescing, sort_and_coalesce,
    };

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
                        days_since_epoch(year, month, day),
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
            assert_eq!(
                days_since_epoch(year, month, day),
                None,
                "{year}-{month}-{day}"
            );
        }
    }

    #[test]
    fn a_set_of_spans_is_what_was_added_whatever_the_order() {
        // One run that others touch, overlap, lie in and join.
        let runs = [(10, 20), (30, 40), (20, 25), (35, 50), (12, 15), (25, 30)];
        let is_new = [true, true, true, false, false, true];
        let mut spans = Spans::default();
        for (index, (start, end)) in runs.into_iter().enumerate() {
            assert_eq!(spans.insert(start..end), is_new[index], "{start}..{end}");
        }
        assert!(!spans.insert(60..60), "nothing to add");
        spans.insert(70..80);

        let held = |at: &u64| (10..50).contains(at) || (70..80).contains(at);
        for at in 0..90 {
            assert_eq!(spans.contains(at), held(&at), "{at}");
            let next = (at..90).find(held).unwrap_or(u64::MAX);
            assert_eq!(spans.next_covered(at), next, "the next from {at} on");
            let gap = (at..=90).find(|at| !held(at));
            assert_eq!(
                Some(spans.next_uncovered(at)),
                gap,
                "the next hole from {at} on"
            );
            for end in at + 1..90 {
                assert_eq!(
                    spans.overlaps(at..end),
                    (at..end).any(|at| held(&at)),
                    "{at}..{end}"
                );
            }
        }
        assert_eq!(spans.end_by_start.len(), 2, "runs that touch are one");

        for (start, end) in [(0, 90), (15, 45), (45, 75), (5, 10), (50, 70), (7, 7)] {
            let parts: Vec<u64> = spans.gaps_in(start..end).flatten().collect();
            let free: Vec<u64> = (start..end).filter(|at| !held(at)).collect();
            assert_eq!(parts, free, "{start}..{end}");
        }
    }

    #[test]
    fn two_sets_of_spans_make_the_one_with_both() {
        let set = |runs: &[(u64, u64)]| {
            let mut spans = Spans::default();
            for &(start, end) in runs {
                spans.insert(start..end);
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
        sort_and_coalesce(&mut runs);
        assert_eq!(runs, [run(0, 20), run(40, 10)]);

        push_coalescing(&mut runs, 50, 5);
        push_coalescing(&mut runs, 60, 5);
        assert_eq!(runs, [run(0, 20), run(40, 15), run(60, 5)]);
    }

    #[test]
    fn a_file_ends_before_the_first_byte_that_is_in_a_set() {
        let file = |extents: &[(u64, u64)]| -> Vec<ByteRange> {
            let extents = extents.iter();
            let extents = extents.map(|&(start, len)| ByteRange::new(ByteOffset::new(start), len));
            extents.collect()
        };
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
            assert_eq!(
                set.uncovered_prefix(&file(&extents)),
                file(&before),
                "{extents:?}"
            );
        }
    }
}
