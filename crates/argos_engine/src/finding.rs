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

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct ByteOffset(u64);

impl ByteOffset {
    #[must_use]
    pub const fn new(bytes: u64) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ByteRange {
    #[serde(rename = "offset")]
    pub start: ByteOffset,
    #[serde(rename = "length")]
    pub len: u64,
}

impl ByteRange {
    #[must_use]
    pub const fn new(start: ByteOffset, len: u64) -> Self {
        Self { start, len }
    }

    #[must_use]
    pub const fn end(self) -> Option<ByteOffset> {
        self.start.checked_add(self.len)
    }

    #[must_use]
    pub const fn end_saturating(self) -> ByteOffset {
        ByteOffset::new(self.start.get().saturating_add(self.len))
    }

    #[must_use]
    pub fn overlaps(self, other: Self) -> bool {
        self.start < other.end_saturating() && other.start < self.end_saturating()
    }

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

pub(crate) fn total_len(extents: &[ByteRange]) -> u64 {
    extents
        .iter()
        .fold(0, |sum, extent| sum.saturating_add(extent.len))
}

pub(crate) fn truncate_extents(extents: &[ByteRange], len: u64) -> Vec<ByteRange> {
    let mut remaining = len;
    let kept = extents.iter().map(|extent| {
        let len = extent.len.min(remaining);
        remaining -= len;
        ByteRange::new(extent.start, len)
    });
    kept.filter(|extent| extent.len > 0).collect()
}

pub(crate) fn push_coalescing(runs: &mut Vec<ByteRange>, at: u64, len: u64) {
    let start = ByteOffset::new(at);
    match runs.last_mut() {
        Some(last) if last.end() == Some(start) => last.len += len,
        _ => runs.push(ByteRange::new(start, len)),
    }
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spans {
    end_by_start: BTreeMap<u64, u64>,
}

impl Spans {
    const MAX_RUNS: usize = 1 << 22;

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

    pub(crate) fn unite(&mut self, other: Self) {
        if self.end_by_start.is_empty() {
            *self = other;
        } else {
            for (start, end) in other.end_by_start {
                self.insert(start..end);
            }
        }
    }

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

    pub(crate) fn runs(&self) -> impl Iterator<Item = Range<u64>> {
        self.end_by_start.iter().map(|(&start, &end)| start..end)
    }

    pub(crate) fn gaps_in(&self, run: impl Into<Range<u64>>) -> impl Iterator<Item = Range<u64>> {
        let Range { start: mut at, end } = run.into();
        iter::from_fn(move || {
            let from = self.next_uncovered(at);
            at = self.next_covered(from).min(end);
            (from < end).then_some(from..at)
        })
    }

    #[must_use]
    pub fn next_covered(&self, from: u64) -> u64 {
        if self.contains(from) {
            return from;
        }
        let mut behind = self.end_by_start.range(from..);
        behind.next().map_or(u64::MAX, |(&start, _)| start)
    }

    #[must_use]
    pub fn next_uncovered(&self, from: u64) -> u64 {
        let mut up_to = self.end_by_start.range(..=from);
        up_to.next_back().map_or(from, |(_, &end)| end.max(from))
    }

    #[must_use]
    pub fn contains(&self, at: u64) -> bool {
        self.next_uncovered(at) != at
    }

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

    #[must_use]
    pub fn offset(&self) -> ByteOffset {
        self.offset
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Jpeg,
    Png,
}

impl Format {
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Volumes,
    Filesystem,
    Carve,
    Reassembly,
    Validation,
    Report,
    Manifest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    Grafted,
    Rebuilt,
    PartialOrThumbnail,
    Reassembled,
    ContiguousCarve,
    JournalResidue,
    FsMetadata,
}

display_as_serialized!(Format, Stage, Confidence);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Timestamps {
    #[serde(
        rename = "created_unix",
        with = "unix",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub created: Option<SystemTime>,
    #[serde(
        rename = "modified_unix",
        with = "unix",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub modified: Option<SystemTime>,
    #[serde(
        rename = "deleted_unix",
        with = "unix",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub deleted: Option<SystemTime>,
}

impl Timestamps {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[must_use]
pub fn unix_seconds(at: SystemTime) -> i64 {
    match at.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
        Err(before) => {
            i64::try_from(before.duration().as_secs()).map_or(i64::MIN, |seconds| -seconds)
        }
    }
}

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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest([u8; Self::LEN]);

impl Digest {
    pub const LEN: usize = 32;

    #[must_use]
    pub const fn new(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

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

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Capture {
    pub make: Option<String>,
    pub model: Option<String>,
    pub taken: Option<String>,
    pub modified: Option<String>,
    pub pixels: Option<(u32, u32)>,
}

debug_redacting!(Capture { pixels } hides { make, model, taken, modified });

impl Capture {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

pub(crate) fn composite_over_white(pixel: [u8; 4]) -> [u8; 3] {
    let [red, green, blue, alpha] = pixel.map(u32::from);
    [red, green, blue].map(|channel| {
        let shown = (channel * alpha + 255 * (255 - alpha)) / 255;
        u8::try_from(shown).unwrap_or(u8::MAX)
    })
}

#[derive(Clone, PartialEq, Eq)]
pub struct PixelImage {
    width: u32,
    height: u32,
    pixels: Box<[u8]>,
}

debug_redacting!(PixelImage { width, height } hides { pixels });

impl PixelImage {
    pub const BYTES_PER_PIXEL: usize = 4;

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

    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    #[must_use]
    pub fn pixel_count(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        &self.pixels
    }

    pub(crate) fn pixels(&self) -> &[[u8; Self::BYTES_PER_PIXEL]] {
        self.pixels.as_chunks().0
    }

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumePoint {
    pub extent: u32,
    #[serde(rename = "unit")]
    pub mcu_index: u32,
    pub skipped_bits: u8,
    pub dc_values: [i32; 4],
}

#[derive(Clone, PartialEq, Eq)]
pub struct DonatedHeader {
    pub bytes: Box<[u8]>,
    pub donor: Option<ByteOffset>,
}

debug_redacting!(DonatedHeader { donor } hides { bytes });

#[derive(Clone, PartialEq, Eq)]
pub struct Finding {
    pub format: Format,
    pub stage: Stage,
    pub confidence: Confidence,
    pub extents: Box<[ByteRange]>,
    pub declared_size: Option<u64>,
    pub timestamps: Timestamps,
    pub name: Option<Box<str>>,
    pub folder: Option<Arc<str>>,
    pub source_object: Option<u64>,
    pub parent: Option<ByteOffset>,
    pub possible_continuations: Option<[ByteOffset; 2]>,
    pub resume_points: Box<[ResumePoint]>,
    pub donated_header: Option<DonatedHeader>,
}

debug_redacting!(Finding {
    format, stage, confidence, extents, declared_size, timestamps, source_object, parent,
    possible_continuations, resume_points, donated_header
} hides { name, folder });

impl Finding {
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

    #[must_use]
    pub fn length(&self) -> u64 {
        total_len(&self.extents)
    }

    pub(crate) fn is_whole(&self) -> bool {
        self.confidence > Confidence::PartialOrThumbnail
    }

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

    #[must_use]
    pub fn missing_bytes(&self) -> u64 {
        self.declared_size
            .unwrap_or(0)
            .saturating_sub(self.length())
    }

    #[must_use]
    pub fn start(&self) -> ByteOffset {
        self.extents
            .first()
            .map_or(ByteOffset::new(0), |extent| extent.start)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostFile {
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<Arc<str>>,
    pub size: u64,
    #[serde(flatten)]
    pub timestamps: Timestamps,
    #[serde(default, alias = "record_at", skip_serializing_if = "Option::is_none")]
    pub source_object: Option<u64>,
}

debug_redacting!(LostFile { size, timestamps, source_object } hides { name, folder });

pub(crate) fn meets_min_long_side(pixels: Option<(u32, u32)>, min_long_side: u32) -> bool {
    pixels.is_none_or(|(width, height)| width.max(height) >= min_long_side)
}

#[derive(Clone, Copy, Debug)]
pub struct Artifact<'a> {
    pub finding: &'a Finding,
    pub length: u64,
    pub sha256: Digest,
    pub pixels: Option<(u32, u32)>,
    pub missing_rows: &'a [[u32; 2]],
    pub capture: &'a Capture,
    pub probable_file: Option<&'a LostFile>,
}

pub trait ArtifactSink {
    type Error: Error + Send + Sync + 'static;

    fn accept(&mut self, artifact: &Artifact<'_>, bytes: &mut dyn Read) -> Result<(), Self::Error>;

    fn omit(&mut self, artifact: &Artifact<'_>) -> Result<(), Self::Error> {
        let _ = artifact;
        Ok(())
    }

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
    fn a_run_past_the_last_address_has_no_end_to_go_on_from() {
        let mut runs = Vec::new();
        push_coalescing(&mut runs, u64::MAX, 5);
        push_coalescing(&mut runs, u64::MAX, 5);
        assert_eq!(runs.len(), 2);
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
