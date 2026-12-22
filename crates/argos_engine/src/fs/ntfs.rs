//! NTFS: deleted files from the `$MFT`, from orphaned records, from directory
//! index slack and from the change journal.
//!
//! The `$MFT` of a volume that still describes itself yields every record
//! marked deleted. A record outlives the volume it belonged to, so the surface
//! of a re-formatted disk yields **orphaned** ones as well. A directory index
//! keeps the names of entries it removed, and the change journal keeps when
//! each file was deleted; neither says where any content lay.
//!
//! Layout as documented by ntfs-3g/libntfs and by Microsoft's description of
//! file records, update sequences, run lists, `INDX` buffers and
//! `USN_RECORD_V2`.

use std::fmt;
use std::io::{Read, Seek};
use std::mem;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer, Serialize};

use super::{DeletedFile, Pieces, array, each_once, read_at, u16_le, u32_le, u64_le, utf16le_name};
use crate::finding::{ByteOffset, ByteRange, Confidence, MediumError, Timestamps, unix_seconds};

/// OEM id at byte 3 of a boot sector.
const OEM_NTFS: &[u8; 8] = b"NTFS    ";

/// Signature of a file record.
const FILE_MAGIC: &[u8; 4] = b"FILE";

/// Signature of a directory index buffer.
const INDX_MAGIC: &[u8; 4] = b"INDX";

/// Attribute types, and the mark that ends a record's list of them.
const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_END: u32 = 0xFFFF_FFFF;

/// Reason a journal entry gives for a file's removal. Source: `winioctl.h`.
const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;

/// The file whose `$DATA` stream [`JOURNAL_STREAM`] is the change journal.
const JOURNAL_FILE: &str = "$UsnJrnl";
const JOURNAL_STREAM: &str = "$J";

/// Bytes of a boot sector, the primary or its copy.
const SECTOR_BYTES: usize = 512;

/// Bytes of a file record where no boot sector states another size.
pub(super) const DEFAULT_RECORD_SIZE: u32 = 1024;

/// Bytes of an `$ATTRIBUTE_LIST` entry before its name.
const ATTRIBUTE_LIST_ENTRY_BYTES: usize = 26;

/// Bytes of a `USN_RECORD_V2` before its name.
const USN_RECORD_BYTES: usize = 60;

/// Caps on what a crafted record can make a walk do (`A-BOUNDED-ALLOC`):
/// attributes in a record, runs in a run list, characters in a name, and
/// records one file's run list may continue in. A real file needs a handful of
/// the last, and only when it is among the most fragmented on its volume.
const MAX_ATTRS: usize = 64;
const MAX_RUNS: usize = 4096;
const MAX_NAME_CHARS: usize = 255;
const MAX_EXTENSION_RECORDS: usize = 256;

/// Most of a change journal that is read, from its end.
///
/// Windows keeps tens of megabytes and trims the front. The newest entries,
/// which are the ones that date a deletion still worth recovering, come last.
const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;

/// Hundreds of nanoseconds from 1601-01-01, where NTFS counts from, to
/// 1970-01-01.
const UNIX_EPOCH_TICKS: i128 = 11_644_473_600 * 10_000_000;

/// An NTFS volume, as its boot sector describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ntfs {
    /// Where the volume begins on the medium.
    pub volume_offset: ByteOffset,
    /// Bytes per cluster.
    pub cluster_bytes: u64,
    /// Where the `$MFT` begins on the medium.
    pub mft_offset: ByteOffset,
    /// Bytes per file record.
    pub record_size: u32,
    /// Volume length in bytes.
    pub volume_bytes: u64,
}

impl Ntfs {
    /// Reads the boot sector at `volume_offset`; `None` when it is not one.
    ///
    /// # Errors
    ///
    /// Fails only when the medium cannot be read.
    pub fn open<R: Read + Seek>(
        src: &mut R,
        volume_offset: ByteOffset,
    ) -> Result<Option<Self>, MediumError> {
        let mut sector = Vec::new();
        if !read_at(src, volume_offset.get(), SECTOR_BYTES, &mut sector)? {
            return Ok(None);
        }
        Ok(Self::from_boot_sector(&sector, volume_offset))
    }

    /// Interprets `sector` as the boot sector of a volume at `volume_offset`.
    #[must_use]
    pub fn from_boot_sector(sector: &[u8], volume_offset: ByteOffset) -> Option<Self> {
        if sector.get(3..11)? != OEM_NTFS || u16_le(sector, 510)? != 0xAA55 {
            return None;
        }
        let sector_bytes = u64::from(u16_le(sector, 11)?);
        let cluster_sectors = u64::from(*sector.get(13)?);
        if !(256..=4096).contains(&sector_bytes)
            || !sector_bytes.is_power_of_two()
            || !cluster_sectors.is_power_of_two()
        {
            return None;
        }
        let cluster_bytes = sector_bytes.checked_mul(cluster_sectors)?;
        // A record's size is in clusters, or 2^n bytes when written as -n.
        let clusters_or_power = (*sector.get(64)?).cast_signed();
        let record_size = if clusters_or_power < 0 {
            1_u32.checked_shl(u32::from(clusters_or_power.unsigned_abs()))?
        } else {
            let clusters = u64::from(clusters_or_power.unsigned_abs());
            u32::try_from(clusters.checked_mul(cluster_bytes)?).ok()?
        };
        if !(256..=65_536).contains(&record_size) {
            return None;
        }
        let mft_from_start = u64_le(sector, 48)?.checked_mul(cluster_bytes)?;
        Some(Self {
            volume_offset,
            cluster_bytes,
            mft_offset: volume_offset.checked_add(mft_from_start)?,
            record_size,
            volume_bytes: u64_le(sector, 40)?.checked_mul(sector_bytes)?,
        })
    }

    /// The volume the boot sector at `anchor` describes.
    ///
    /// NTFS keeps a copy of its boot sector in the volume's last sector, and
    /// nothing in the bytes says which of the two was met. Read as the start,
    /// the copy puts the whole volume a volume's length past where it is, and
    /// every extent resolved from it points at the wrong bytes. So the reading
    /// that puts a real file record where it says the `$MFT` begins is the
    /// volume, and a sector for which neither does parsed by coincidence, which
    /// a sweep of a terabyte produces in quantity (`A-CONFIDENCE-HONEST`).
    ///
    /// # Errors
    ///
    /// Fails only when the medium cannot be read.
    pub fn locate<R: Read + Seek>(
        src: &mut R,
        anchor: ByteOffset,
    ) -> Result<Option<Self>, MediumError> {
        let mut sector = Vec::new();
        if !read_at(src, anchor.get(), SECTOR_BYTES, &mut sector)? {
            return Ok(None);
        }
        let Some(primary) = Self::from_boot_sector(&sector, anchor) else {
            return Ok(None);
        };
        if primary.has_mft(src)? {
            return Ok(Some(primary));
        }
        // As the copy, the volume ends just past this sector.
        let backup = anchor
            .checked_add(SECTOR_BYTES as u64)
            .and_then(|end| end.get().checked_sub(primary.volume_bytes))
            .and_then(|start| Self::from_boot_sector(&sector, ByteOffset::new(start)));
        match backup {
            Some(volume) if volume.has_mft(src)? => Ok(Some(volume)),
            _ => Ok(None),
        }
    }

    /// Whether a file record that verifies lies where this says the `$MFT`
    /// begins. The first record of any `$MFT` is the one that describes it.
    fn has_mft<R: Read + Seek>(&self, src: &mut R) -> Result<bool, MediumError> {
        let len = self.record_size.max(DEFAULT_RECORD_SIZE) as usize;
        let mut record = Vec::new();
        let whole = read_at(src, self.mft_offset.get(), len, &mut record)?;
        Ok(whole && is_plausible_record(&record))
    }

    /// Where the `$MFT` lies, as its first record says. Empty when that record
    /// does not read.
    fn mft_extents<R: Read + Seek>(&self, src: &mut R) -> Result<Vec<ByteRange>, MediumError> {
        let at = self.mft_offset.get();
        let mut buf = Vec::new();
        if !read_at(src, at, self.record_size as usize, &mut buf)? {
            return Ok(Vec::new());
        }
        let extents = Record::parse(&mut buf, at).and_then(|mft| mft.extents(self));
        Ok(extents.unwrap_or_default())
    }

    /// Where record `number` lies, through the extents of the `$MFT`.
    fn record_offset(&self, mft: &[ByteRange], number: u64) -> Option<u64> {
        let record_size = u64::from(self.record_size);
        let mut skip = number.checked_mul(record_size)?;
        for extent in mft {
            if skip < extent.len {
                let at = extent.start.checked_add(skip)?;
                let fits = at.checked_add(record_size)? <= extent.end_saturating();
                return fits.then_some(at.get());
            }
            skip -= extent.len;
        }
        None
    }

    /// Every file the `$MFT` marks deleted.
    ///
    /// # Errors
    ///
    /// Fails only when the medium cannot be read; a corrupt record is skipped.
    pub fn recover_deleted<R: Read + Seek>(
        &self,
        src: &mut R,
    ) -> Result<Vec<DeletedFile>, MediumError> {
        let mft = self.mft_extents(src)?;
        let table = each_once(mft.clone());
        // A record extends one file, so no more of them are read as extensions
        // than the table holds, however many files claim the same ones.
        let mut extensions_left =
            table.iter().map(|extent| extent.len).sum::<u64>() / u64::from(self.record_size);

        let mut records = Records::over(table, self.record_size);
        let mut extension = Vec::new();
        let mut found = Vec::new();
        while let Some(at) = records.advance(src)? {
            let Some(mut record) = Record::parse(&mut records.buf, at) else {
                continue;
            };
            if !record.deleted {
                continue;
            }
            // Without the rest of its run list, a file comes back cut short,
            // and the files that have one are the most fragmented.
            for number in mem::take(&mut record.extensions) {
                let Some(offset) = self.record_offset(&mft, number) else {
                    continue;
                };
                if extensions_left == 0 {
                    break;
                }
                extensions_left -= 1;
                if read_at(src, offset, self.record_size as usize, &mut extension)? {
                    record.absorb(&mut extension, offset);
                }
            }
            found.push(record.into_deleted_file(self));
        }
        Ok(found)
    }

    /// The deleted files that the orphaned records in `range` describe, resolved
    /// against this volume, which must be the one they belonged to.
    ///
    /// `census` accumulates what the pass saw, reported or not.
    ///
    /// # Errors
    ///
    /// Fails only when the medium cannot be read; a corrupt record is skipped.
    pub fn orphan_scan<R: Read + Seek>(
        &self,
        src: &mut R,
        range: ByteRange,
        census: &mut Census,
    ) -> Result<Vec<DeletedFile>, MediumError> {
        orphans(src, range, census, |record| record.into_deleted_file(self))
    }

    /// The deletions this volume's change journal recorded; none when it has no
    /// journal.
    ///
    /// Nothing else on an NTFS volume says *when* a file was deleted: a file
    /// record keeps when the file was made and last written. An event names a
    /// file and dates its removal, and is no evidence that its bytes survived
    /// (`A-CONFIDENCE-HONEST`).
    ///
    /// # Errors
    ///
    /// Fails only when the medium cannot be read; a corrupt entry is skipped.
    pub fn change_journal<R: Read + Seek>(
        &self,
        src: &mut R,
    ) -> Result<Vec<JournalDeletion>, MediumError> {
        let mft = self.mft_extents(src)?;
        let Some(journal) = self.find_journal(src, mft)? else {
            return Ok(Vec::new());
        };
        let events = usn_deletions(&read_journal_tail(src, &journal)?);
        // An event numbers a record, and a recovery is identified by where its
        // record lay. An event whose number resolves nowhere names nothing.
        let placed = events.into_iter().filter_map(|event| {
            let from_mft = event.mft_record.checked_mul(u64::from(self.record_size))?;
            let source_object = self.mft_offset.checked_add(from_mft)?.get();
            Some(JournalDeletion {
                event,
                source_object,
            })
        });
        Ok(placed.collect())
    }

    /// Where the change journal lies, from the record of the file that holds it.
    fn find_journal<R: Read + Seek>(
        &self,
        src: &mut R,
        mft: Vec<ByteRange>,
    ) -> Result<Option<Vec<ByteRange>>, MediumError> {
        let mut records = Records::over(each_once(mft), self.record_size);
        while let Some(at) = records.advance(src)? {
            let Some(raw) = RawRecord::open(&mut records.buf) else {
                continue;
            };
            let holds_it = Record::read(&raw, at)
                .is_some_and(|record| record.name.as_deref() == Some(JOURNAL_FILE));
            if holds_it
                && let Some(stream) = raw.named_stream(JOURNAL_STREAM)
                && let Some(extents) = stream.extents(self)
                && !extents.is_empty()
            {
                // Its front is a hole, because Windows trims the oldest events.
                return Ok(Some(extents.into_iter().map(|(_, piece)| piece).collect()));
            }
        }
        Ok(None)
    }
}

/// Reads at most [`MAX_JOURNAL_BYTES`] from the end of the journal.
fn read_journal_tail<R: Read + Seek>(
    src: &mut R,
    extents: &[ByteRange],
) -> Result<Vec<u8>, MediumError> {
    let total = extents
        .iter()
        .fold(0_u64, |sum, extent| sum.saturating_add(extent.len));
    let mut skip = total.saturating_sub(MAX_JOURNAL_BYTES);
    let mut tail = Vec::new();
    let mut piece = Vec::new();
    for extent in extents {
        let from = skip.min(extent.len);
        skip -= from;
        let len = usize::try_from(extent.len - from).unwrap_or(usize::MAX);
        let at = extent.start.get().saturating_add(from);
        if len > 0 && read_at(src, at, len, &mut piece)? {
            tail.extend_from_slice(&piece);
        }
    }
    Ok(tail)
}

/// Reads what every orphaned file record in `range` says about its file, with
/// no volume to resolve it against.
///
/// A re-format leaves records on the surface long after the boot sector that
/// gave their volume its geometry is gone. A record's identity does not depend
/// on that geometry, so what comes back names files and dates them, and locates
/// nothing.
///
/// `census` accumulates what the pass saw, reported or not.
///
/// # Errors
///
/// Fails only when the medium cannot be read; a corrupt record is skipped.
pub fn orphan_records<R: Read + Seek>(
    src: &mut R,
    range: ByteRange,
    census: &mut Census,
) -> Result<Vec<LostFile>, MediumError> {
    orphans(src, range, census, Record::into_lost_file)
}

/// Counts every file record in `range` and returns what `keep` makes of the
/// deleted ones.
///
/// A record still marked in use is not a deleted file, whatever became of its
/// volume, so it is counted and never reported.
fn orphans<R: Read + Seek, T>(
    src: &mut R,
    range: ByteRange,
    census: &mut Census,
    keep: impl Fn(Record) -> T,
) -> Result<Vec<T>, MediumError> {
    let mut records = Records::over(vec![range], DEFAULT_RECORD_SIZE);
    let mut found = Vec::new();
    while let Some(at) = records.advance(src)? {
        if !records.buf.starts_with(FILE_MAGIC) {
            continue;
        }
        census.seen += 1;
        if let Some(record) = Record::parse(&mut records.buf, at) {
            census.observe(&record);
            if record.deleted {
                found.push(keep(record));
            }
        }
    }
    Ok(found)
}

/// Whether `raw` begins with a file record whose update sequence verifies.
///
/// This is how a record is told from the word `FILE` in some file's content.
/// The sweep asks it at every signature on the medium, so it copies nothing.
#[must_use]
pub fn is_plausible_record(raw: &[u8]) -> bool {
    raw.starts_with(FILE_MAGIC)
        && raw
            .get(..DEFAULT_RECORD_SIZE as usize)
            .is_some_and(|record| verify_fixups(record).is_some())
}

/// Whether `raw` begins with a directory index buffer.
pub(super) fn is_index(raw: &[u8]) -> bool {
    raw.starts_with(INDX_MAGIC)
}

/// What a pass over orphaned file records found, counted.
///
/// It says how many records there were to come back from, without which a run
/// that recovers little cannot be told from a medium that kept little
/// (`A-CONFIDENCE-HONEST`). Counts only: nothing here identifies a file
/// (`A-NO-CONTENT-IN-LOGS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Census {
    /// Record-sized positions carrying the record signature.
    pub seen: u64,
    /// Of those, records that verified and parsed.
    pub valid: u64,
    /// Valid records still marked in use, which are not reported.
    pub in_use: u64,
    /// Deleted records holding their content themselves, which needs no volume
    /// geometry to reach.
    pub resident: u64,
    /// Deleted records whose run list maps at least one run: what a candidate
    /// geometry can be tested against.
    pub non_resident: u64,
    /// Deleted records naming a file with an image extension.
    pub image_named: u64,
    /// Runs per run list over [`Census::non_resident`], as 1, 2, 3, 4, 5–8,
    /// 9–16, 17–64, 65 or more.
    #[serde(deserialize_with = "read_buckets")]
    pub runs: [u64; RUN_BUCKETS],
    /// Distinct creation instants among the records no volume claimed.
    pub distinct_instants: u64,
    /// Most of those records created within one minute: a batch of files
    /// written in one action shows up here.
    pub largest_minute: u64,
}

/// Buckets of [`Census::runs`].
const RUN_BUCKETS: usize = 8;

/// Seconds the creation instants of one batch may span, for
/// [`Census::largest_minute`]: more than a copy of a folder of photographs takes
/// to create its records, and less than the pause between two such copies.
const BATCH_WINDOW_SECS: i64 = 60;

/// File-name extensions counted as images. Wider than what this tool carves,
/// because the census measures what the medium still names.
const IMAGE_EXTENSIONS: [&str; 13] = [
    "jpg", "jpeg", "png", "gif", "bmp", "tif", "tiff", "webp", "heic", "cr2", "nef", "arw", "dng",
];

/// The buckets of a histogram, from a list that may be shorter: the export of
/// a session older than the census holds an empty one.
fn read_buckets<'de, D: Deserializer<'de>>(from: D) -> Result<[u64; RUN_BUCKETS], D::Error> {
    let mut buckets = [0; RUN_BUCKETS];
    for (bucket, count) in buckets.iter_mut().zip(Vec::<u64>::deserialize(from)?) {
        *bucket = count;
    }
    Ok(buckets)
}

impl Census {
    /// Counts the creation instants of `lost`, the records no volume claimed.
    ///
    /// Both figures are about those records as one set, so they are taken once,
    /// when every region has been read.
    pub fn count_instants(&mut self, lost: &[LostFile]) {
        let mut instants: Vec<i64> = lost
            .iter()
            .filter_map(|file| file.timestamps.created)
            .map(unix_seconds)
            .collect();
        instants.sort_unstable();
        let mut widest = 0;
        let mut low = 0;
        for (high, &at) in instants.iter().enumerate() {
            while at.saturating_sub(instants[low]) >= BATCH_WINDOW_SECS {
                low += 1;
            }
            widest = widest.max(high - low + 1);
        }
        instants.dedup();
        self.distinct_instants = instants.len() as u64;
        self.largest_minute = widest as u64;
    }

    /// Counts one record that parsed.
    fn observe(&mut self, record: &Record) {
        self.valid += 1;
        if !record.deleted {
            self.in_use += 1;
            return;
        }
        match &record.content {
            Content::Resident(_) => self.resident += 1,
            Content::Runs(stream) if stream.runs.iter().any(|run| run.lcn.is_some()) => {
                self.non_resident += 1;
                let bucket = match stream.runs.len() {
                    0..=4 => stream.runs.len() - 1,
                    5..=8 => 4,
                    9..=16 => 5,
                    17..=64 => 6,
                    _ => 7,
                };
                self.runs[bucket] += 1;
            }
            Content::None | Content::Runs(_) => {}
        }
        let extension = record
            .name
            .as_deref()
            .and_then(|name| name.rsplit_once('.'));
        if let Some((_, extension)) = extension
            && IMAGE_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        {
            self.image_named += 1;
        }
    }
}

/// A deleted file an orphaned record still describes, whose content could not be
/// placed because nothing says where its volume began.
///
/// Evidence that the file existed, and never a claim about any bytes
/// (`A-CONFIDENCE-HONEST`). The run list is kept whole because it is what makes
/// a candidate geometry testable: a cluster size is right when the runs resolve
/// to the file the record names.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostFile {
    /// File name, when one survived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Content length in bytes the record claims.
    pub size: u64,
    /// Where the record itself lay on the medium.
    pub record_at: u64,
    /// Timestamps the record carries.
    #[serde(flatten)]
    pub timestamps: Timestamps,
    /// The number the record states for itself. Consecutive ones give the stride
    /// between records, and with it where the first record would have been.
    #[serde(default)]
    pub record_number: u64,
    /// First cluster the run list maps, when it maps one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_cluster: Option<u64>,
    /// Clusters the run list accounts for, sparse runs included.
    pub clusters: u64,
    /// The run list, in file order. Empty when the record held the content
    /// itself or no run list survived.
    #[serde(default, skip_serializing_if = "<[Run]>::is_empty")]
    pub runs: Box<[Run]>,
}

/// Redacts the name, and renders the run list, which can hold thousands of
/// runs, as its length.
impl fmt::Debug for LostFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LostFile")
            .field("name", &self.name.as_ref().map(|_| "<redacted>"))
            .field("size", &self.size)
            .field("record_at", &self.record_at)
            .field("timestamps", &self.timestamps)
            .field("record_number", &self.record_number)
            .field("first_cluster", &self.first_cluster)
            .field("clusters", &self.clusters)
            .field("runs", &self.runs.len())
            .finish()
    }
}

/// The record-sized positions of some extents, read one after another.
struct Records {
    extents: std::vec::IntoIter<ByteRange>,
    /// What is left of the extent being read.
    at: u64,
    end: u64,
    record_size: u32,
    /// The record last read.
    buf: Vec<u8>,
}

impl Records {
    fn over(extents: Vec<ByteRange>, record_size: u32) -> Self {
        Self {
            extents: extents.into_iter(),
            at: 0,
            end: 0,
            record_size,
            buf: Vec::new(),
        }
    }

    /// Reads the next record into `buf` and returns where it lies; `None` after
    /// the last. An extent the medium cuts short ends there.
    fn advance<R: Read + Seek>(&mut self, src: &mut R) -> Result<Option<u64>, MediumError> {
        loop {
            let at = self.at;
            let after = at.saturating_add(u64::from(self.record_size));
            if after <= self.end && read_at(src, at, self.record_size as usize, &mut self.buf)? {
                self.at = after;
                return Ok(Some(at));
            }
            let Some(extent) = self.extents.next() else {
                return Ok(None);
            };
            self.at = extent.start.get();
            self.end = extent.end_saturating().get();
        }
    }
}

/// A file record that verified, holding again the bytes its update sequence had
/// displaced.
struct RawRecord<'a> {
    bytes: &'a [u8],
    attributes_at: usize,
    /// Bytes of the record in use; no attribute reaches past them.
    used: usize,
}

impl<'a> RawRecord<'a> {
    fn open(raw: &'a mut [u8]) -> Option<Self> {
        if !raw.starts_with(FILE_MAGIC) {
            return None;
        }
        apply_fixups(raw)?;
        let attributes_at = usize::from(u16_le(raw, 20)?);
        let used = usize::try_from(u32_le(raw, 24)?).ok()?;
        (used <= raw.len() && attributes_at < used).then_some(Self {
            bytes: raw,
            attributes_at,
            used,
        })
    }

    /// The record's attributes, in order. `None` stands for one that contradicts
    /// the record's own bounds, and voids the record.
    fn attributes(&self) -> impl Iterator<Item = Option<Attribute<'a>>> {
        let (bytes, used) = (self.bytes, self.used);
        let mut at = self.attributes_at;
        (0..MAX_ATTRS).map_while(move |_| {
            let kind = u32_le(bytes, at);
            if kind == Some(ATTR_END) {
                return None;
            }
            let attribute = kind.and_then(|kind| {
                let len = usize::try_from(u32_le(bytes, at.checked_add(4)?)?).ok()?;
                let end = at.checked_add(len).filter(|&end| end <= used)?;
                (len >= 16).then_some(Attribute {
                    kind,
                    at,
                    bytes: bytes.get(at..end)?,
                })
            });
            if let Some(attribute) = &attribute {
                at += attribute.bytes.len();
            }
            Some(attribute)
        })
    }

    /// The `$DATA` stream called `name`, when the record holds it in clusters.
    fn named_stream(&self, name: &str) -> Option<Stream> {
        for attribute in self.attributes() {
            let attribute = attribute?;
            if attribute.kind == ATTR_DATA
                && !attribute.is_resident()
                && attribute.name().as_deref() == Some(name)
            {
                return attribute.stream();
            }
        }
        None
    }
}

/// One attribute of a file record, at least 16 bytes long.
struct Attribute<'a> {
    kind: u32,
    /// Where it begins in its record.
    at: usize,
    bytes: &'a [u8],
}

impl Attribute<'_> {
    /// Whether the record holds the attribute's value itself.
    fn is_resident(&self) -> bool {
        self.bytes.get(8) == Some(&0)
    }

    /// Whether the attribute has a name, as every stream but the main one does.
    fn is_named(&self) -> bool {
        self.bytes.get(9) != Some(&0)
    }

    fn name(&self) -> Option<String> {
        let chars = usize::from(*self.bytes.get(9)?);
        let at = usize::from(u16_le(self.bytes, 10)?);
        let raw = self.bytes.get(at..at.checked_add(chars.checked_mul(2)?)?)?;
        utf16le_name(raw, MAX_NAME_CHARS)
    }

    /// Where a resident value begins in the attribute, and its length.
    fn value(&self) -> Option<(usize, usize)> {
        let len = usize::try_from(u32_le(self.bytes, 16)?).ok()?;
        let at = usize::from(u16_le(self.bytes, 20)?);
        self.bytes.get(at..at.checked_add(len)?)?;
        Some((at, len))
    }

    /// The clusters that hold a value the record does not.
    fn stream(&self) -> Option<Stream> {
        let real_size = u64_le(self.bytes, 48)?;
        let runs_at = usize::from(u16_le(self.bytes, 32)?);
        let runs = decode_runs(self.bytes.get(runs_at..)?)?;
        Some(Stream { runs, real_size })
    }
}

/// What a file record says about its file.
struct Record {
    deleted: bool,
    /// Where the record lies on the medium.
    position: u64,
    /// The number the record states for itself.
    number: u64,
    name: Option<String>,
    timestamps: Timestamps,
    size: u64,
    content: Content,
    /// Records that hold the rest of the run list, in file order.
    extensions: Vec<u64>,
}

/// Where a file's content is.
enum Content {
    /// The record does not say.
    None,
    /// In the record itself.
    Resident(ByteRange),
    /// In clusters of the volume.
    Runs(Stream),
}

/// A value held in clusters: its run list, and the bytes it really has.
struct Stream {
    runs: Vec<Run>,
    real_size: u64,
}

/// One entry of a run list, in the volume's own cluster units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    /// First cluster of the run; `None` for a sparse run, which maps no bytes of
    /// the medium but still covers bytes of the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lcn: Option<u64>,
    /// Clusters the run covers.
    pub clusters: u64,
}

impl Stream {
    /// Where the value lies on the medium, holes left out, each piece with
    /// where it begins in the value.
    fn extents(&self, volume: &Ntfs) -> Option<Vec<(u64, ByteRange)>> {
        let mut extents = Vec::with_capacity(self.runs.len());
        let mut at = 0_u64;
        for run in &self.runs {
            let len = run
                .clusters
                .checked_mul(volume.cluster_bytes)?
                .min(self.real_size - at);
            if let Some(lcn) = run.lcn {
                let from_start = lcn.checked_mul(volume.cluster_bytes)?;
                let start = volume.volume_offset.checked_add(from_start)?;
                extents.push((at, ByteRange::new(start, len)));
            }
            at += len;
        }
        Some(extents)
    }
}

impl Record {
    /// Reads the record in `raw`, which lies at `position` on the medium.
    fn parse(raw: &mut [u8], position: u64) -> Option<Self> {
        Self::read(&RawRecord::open(raw)?, position)
    }

    fn read(raw: &RawRecord<'_>, position: u64) -> Option<Self> {
        let number = u64::from(u32_le(raw.bytes, 44)?);
        let mut timestamps = Timestamps::default();
        let mut name: Option<FileName> = None;
        let (mut size, mut content) = (0, Content::None);
        let mut extensions = Vec::new();

        for attribute in raw.attributes() {
            let attribute = attribute?;
            match (attribute.kind, attribute.is_resident()) {
                (ATTR_STANDARD_INFORMATION, true) => {
                    let (at, _) = attribute.value()?;
                    timestamps = Timestamps {
                        created: filetime(u64_le(attribute.bytes, at)?),
                        modified: filetime(u64_le(attribute.bytes, at.checked_add(8)?)?),
                    };
                }
                (ATTR_FILE_NAME, true) => {
                    let (at, _) = attribute.value()?;
                    // The DOS alias names a file only when nothing better does.
                    if let Some(read) = FileName::parse(attribute.bytes.get(at..)?)
                        && name
                            .as_ref()
                            .is_none_or(|held| held.is_alias && !read.is_alias)
                    {
                        name = Some(read);
                    }
                }
                (ATTR_ATTRIBUTE_LIST, true) => {
                    let (at, len) = attribute.value()?;
                    let list = attribute.bytes.get(at..at.checked_add(len)?)?;
                    extensions = extension_records(list, number);
                }
                // The stream with no name is the file's content.
                (ATTR_DATA, true) if !attribute.is_named() => {
                    let (at, len) = attribute.value()?;
                    size = len as u64;
                    let in_record = attribute.at.checked_add(at)? as u64;
                    let start = ByteOffset::new(position).checked_add(in_record)?;
                    content = Content::Resident(ByteRange::new(start, size));
                }
                (ATTR_DATA, false) if !attribute.is_named() => {
                    let stream = attribute.stream()?;
                    size = stream.real_size;
                    content = Content::Runs(stream);
                }
                _ => {}
            }
        }

        if timestamps.is_empty()
            && let Some(name) = &name
        {
            timestamps = name.timestamps;
        }
        Some(Self {
            deleted: u16_le(raw.bytes, 22)? & 0x01 == 0,
            position,
            number,
            name: name.map(|name| name.name),
            timestamps,
            size,
            content,
            extensions,
        })
    }

    /// Appends the part of the run list that the extension record in `raw`
    /// holds. Each part is a chain of deltas of its own.
    fn absorb(&mut self, raw: &mut [u8], position: u64) {
        if let Some(extension) = Self::parse(raw, position)
            && let (Content::Runs(mine), Content::Runs(more)) =
                (&mut self.content, extension.content)
        {
            mine.runs.extend(more.runs);
        }
    }

    /// Where the content lies on the medium, when the record says.
    fn extents(&self, volume: &Ntfs) -> Option<Vec<ByteRange>> {
        match &self.content {
            Content::None => None,
            Content::Resident(range) => Some(vec![*range]),
            Content::Runs(stream) => {
                let mut content = Pieces::of(stream.real_size);
                for (at, piece) in stream.extents(volume)? {
                    content.push(at, piece);
                }
                Some(content.extents)
            }
        }
    }

    fn into_deleted_file(self, volume: &Ntfs) -> DeletedFile {
        DeletedFile {
            extents: self.extents(volume).unwrap_or_default(),
            name: self.name,
            timestamps: self.timestamps,
            size: self.size,
            confidence: Confidence::FsMetadata,
            source_object: Some(self.position),
        }
    }

    fn into_lost_file(self) -> LostFile {
        let runs = match self.content {
            Content::Runs(stream) => stream.runs.into_boxed_slice(),
            Content::None | Content::Resident(_) => Box::default(),
        };
        LostFile {
            name: self.name,
            size: self.size,
            record_at: self.position,
            timestamps: self.timestamps,
            record_number: self.number,
            first_cluster: runs.iter().find_map(|run| run.lcn),
            clusters: runs
                .iter()
                .fold(0, |sum: u64, run| sum.saturating_add(run.clusters)),
            runs,
        }
    }
}

/// The records besides `base` that an `$ATTRIBUTE_LIST` says hold parts of the
/// file's content, in the order of the file.
fn extension_records(list: &[u8], base: u64) -> Vec<u64> {
    let mut records = Vec::new();
    let mut rest = list;
    while records.len() < MAX_EXTENSION_RECORDS
        && let Some(len) = u16_le(rest, 4).map(usize::from)
        && len >= ATTRIBUTE_LIST_ENTRY_BYTES
        && let Some((entry, after)) = rest.split_at_checked(len)
        && let (Some(kind), Some(reference)) = (u32_le(entry, 0), u64_le(entry, 16))
    {
        let record = record_number(reference);
        let is_content = kind == ATTR_DATA && entry[6] == 0;
        if is_content && record != base && !records.contains(&record) {
            records.push(record);
        }
        rest = after;
    }
    records
}

/// The record number in a file reference, without the count of times that
/// record was reused, which fills its top 16 bits.
const fn record_number(reference: u64) -> u64 {
    reference & 0x0000_FFFF_FFFF_FFFF
}

/// The value of a `$FILE_NAME` attribute, which directory indexes copy.
struct FileName {
    name: String,
    /// Whether this is the DOS 8.3 name of a file that has a longer one.
    is_alias: bool,
    timestamps: Timestamps,
}

impl FileName {
    fn parse(value: &[u8]) -> Option<Self> {
        let bytes = usize::from(*value.get(64)?).checked_mul(2)?;
        let raw = value.get(66..)?.get(..bytes)?;
        Some(Self {
            name: utf16le_name(raw, MAX_NAME_CHARS)?,
            is_alias: *value.get(65)? == 2,
            timestamps: Timestamps {
                created: filetime(u64_le(value, 8)?),
                modified: filetime(u64_le(value, 16)?),
            },
        })
    }
}

/// Checks the update sequence of a record: every sector of it must end in the
/// same two bytes, which the writer put in place of the real ones.
///
/// Returns where the array that keeps the real ones begins, and the number of
/// sectors. Both come from 16-bit fields, so no position computed from them
/// overflows.
fn verify_fixups(record: &[u8]) -> Option<(usize, usize)> {
    let array_at = usize::from(u16_le(record, 4)?);
    let sectors = usize::from(u16_le(record, 6)?).checked_sub(1)?;
    let sequence = u16_le(record, array_at)?;
    let verifies = sectors > 0
        && (1..=sectors).all(|sector| {
            u16_le(record, sector * SECTOR_BYTES - 2) == Some(sequence)
                && u16_le(record, array_at + 2 * sector).is_some()
        });
    verifies.then_some((array_at, sectors))
}

/// Verifies a record's update sequence and puts the real bytes back.
fn apply_fixups(record: &mut [u8]) -> Option<()> {
    let (array_at, sectors) = verify_fixups(record)?;
    for sector in 1..=sectors {
        let real: [u8; 2] = array(record, array_at + 2 * sector)?;
        let end = sector * SECTOR_BYTES;
        record.get_mut(end - 2..end)?.copy_from_slice(&real);
    }
    Some(())
}

/// Decodes a run list: for each run, a byte giving the sizes of what follows,
/// the cluster count, and the signed distance from the previous run's start.
fn decode_runs(raw: &[u8]) -> Option<Vec<Run>> {
    let mut runs = Vec::new();
    let mut lcn = 0_i64;
    let mut rest = raw;
    for _ in 0..MAX_RUNS {
        let (&sizes, after) = rest.split_first()?;
        if sizes == 0 {
            return Some(runs);
        }
        let (count_bytes, delta_bytes) = (usize::from(sizes & 0x0F), usize::from(sizes >> 4));
        if !(1..=8).contains(&count_bytes) || delta_bytes > 8 {
            return None;
        }
        let (count, after) = after.split_at_checked(count_bytes)?;
        let (delta, after) = after.split_at_checked(delta_bytes)?;
        rest = after;
        // A run with no distance is a hole in the file.
        let start = if delta.is_empty() {
            None
        } else {
            lcn = lcn.checked_add(int_le(delta))?;
            Some(u64::try_from(lcn).ok()?)
        };
        runs.push(Run {
            lcn: start,
            clusters: uint_le(count),
        });
    }
    None
}

/// The integer in one to eight little-endian bytes.
fn uint_le(raw: &[u8]) -> u64 {
    raw.iter()
        .rev()
        .fold(0, |value, &byte| (value << 8) | u64::from(byte))
}

/// The same, where the top bit of the last byte is the sign.
fn int_le(raw: &[u8]) -> i64 {
    let unused = 64 - 8 * raw.len().clamp(1, 8);
    (uint_le(raw) << unused).cast_signed() >> unused
}

/// A name a directory index still holds.
///
/// It identifies a file the `$MFT` may no longer describe, and says nothing of
/// where its content lay.
#[derive(Clone, PartialEq, Eq)]
pub struct NameGhost {
    /// File name.
    pub name: String,
    /// Number of the file's record.
    pub mft_record: u64,
    /// Timestamps the index keeps beside the name.
    pub timestamps: Timestamps,
}

impl fmt::Debug for NameGhost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NameGhost")
            .field("name", &"<redacted>")
            .field("mft_record", &self.mft_record)
            .field("timestamps", &self.timestamps)
            .finish()
    }
}

/// Every name in a directory index buffer, those of removed entries included.
///
/// A removed entry stays in the slack past the end the buffer states, so the
/// walk goes on to the end of the buffer itself.
#[must_use]
pub fn indx_names(raw: &[u8]) -> Vec<NameGhost> {
    /// Where the index header lies, from which entries are counted.
    const HEADER_AT: usize = 0x18;

    let mut names = Vec::new();
    if !is_index(raw) {
        return names;
    }
    let mut buf = raw.to_vec();
    if apply_fixups(&mut buf).is_none() {
        return names;
    }
    let mut rest = u32_le(&buf, HEADER_AT)
        .and_then(|from| HEADER_AT.checked_add(usize::try_from(from).ok()?))
        .and_then(|at| buf.get(at..))
        .unwrap_or_default();
    while let Some(len) = u16_le(rest, 8).map(usize::from)
        && len >= 16
        && let Some((entry, after)) = rest.split_at_checked(len)
        && let Some(reference) = u64_le(entry, 0)
    {
        if let Some(read) = FileName::parse(&entry[16..]) {
            names.push(NameGhost {
                name: read.name,
                mft_record: record_number(reference),
                timestamps: read.timestamps,
            });
        }
        rest = after;
    }
    names
}

/// A deletion the change journal recorded.
#[derive(Clone, PartialEq, Eq)]
pub struct UsnDeletion {
    /// Name of the file.
    pub name: String,
    /// Number of the file's record.
    pub mft_record: u64,
    /// When it was deleted.
    pub timestamp: Option<SystemTime>,
}

impl fmt::Debug for UsnDeletion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsnDeletion")
            .field("name", &"<redacted>")
            .field("mft_record", &self.mft_record)
            .field("timestamp", &self.timestamp)
            .finish()
    }
}

/// A deletion, tied to the volume it happened on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalDeletion {
    /// What the journal says about it.
    pub event: UsnDeletion,
    /// Where the file's record lies on the medium, which is what a recovery
    /// from that record is identified by.
    pub source_object: u64,
}

impl UsnDeletion {
    /// Reads a `USN_RECORD_V2`; `None` when it records something else.
    fn parse(record: &[u8]) -> Option<Self> {
        if u16_le(record, 4)? != 2 || u32_le(record, 40)? & USN_REASON_FILE_DELETE == 0 {
            return None;
        }
        let name_bytes = usize::from(u16_le(record, 56)?);
        let name_at = usize::from(u16_le(record, 58)?);
        let raw = record.get(name_at..)?.get(..name_bytes)?;
        Some(Self {
            name: utf16le_name(raw, MAX_NAME_CHARS)?,
            mft_record: record_number(u64_le(record, 8)?),
            timestamp: filetime(u64_le(record, 32)?),
        })
    }
}

/// The deletions among the change journal entries in `raw`.
#[must_use]
pub fn usn_deletions(raw: &[u8]) -> Vec<UsnDeletion> {
    let mut found = Vec::new();
    let mut at = 0_usize;
    while let Some(rest) = raw.get(at..).filter(|rest| rest.len() >= USN_RECORD_BYTES)
        && let Some(len) = u32_le(rest, 0).map(|len| len as usize)
    {
        if len < USN_RECORD_BYTES {
            // Entries begin on eight-byte boundaries with zeros between them.
            at = at.saturating_add(8) & !7;
            continue;
        }
        let Some(record) = rest.get(..len) else {
            break;
        };
        found.extend(UsnDeletion::parse(record));
        at += len;
    }
    found
}

/// A Windows file time: hundreds of nanoseconds since 1601. Zero means none was
/// recorded.
fn filetime(ticks: u64) -> Option<SystemTime> {
    if ticks == 0 {
        return None;
    }
    let nanos = (i128::from(ticks) - UNIX_EPOCH_TICKS) * 100;
    let away = Duration::from_nanos(u64::try_from(nanos.unsigned_abs()).ok()?);
    if nanos < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(away)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(away)
    }
}
