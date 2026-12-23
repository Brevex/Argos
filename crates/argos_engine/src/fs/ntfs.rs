//! NTFS: deleted files from the `$MFT`, from orphaned records, from directory
//! index slack and from the change journal.
//!
//! The `$MFT` of a volume that still describes itself yields every record
//! marked deleted. A record outlives the volume it belonged to, so the surface
//! of a re-formatted disk yields **orphaned** ones as well. A directory index
//! keeps the names of entries it removed, and the change journal keeps when
//! each file was deleted; neither says where any content lay.
//!
//! A compressed file comes back up to where the compression begins. A list of
//! attributes that outgrew its own record is not read, so of a file in some
//! thousands of pieces only the first ones are known.
//!
//! Layout as documented by ntfs-3g/libntfs and by Microsoft's description of
//! file records, update sequences, run lists, `INDX` buffers and
//! `USN_RECORD_V2`.

use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Seek};
use std::iter;
use std::mem;
use std::ops::Range;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer, Serialize};

use super::{
    DeletedFile, Files, FsKind, Pieces, SECTOR, Volume, array, each_once, read_at, read_pieces,
    u16_le, u32_le, u64_le, utf16le_name,
};
use crate::finding::{ByteOffset, ByteRange, Confidence, Spans, Timestamps, unix_seconds};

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

/// Bytes of an attribute before what depends on its form.
const ATTRIBUTE_HEADER_BYTES: usize = 16;

/// Bytes of an `$ATTRIBUTE_LIST` entry before its name.
const ATTRIBUTE_LIST_ENTRY_BYTES: usize = 26;

/// Name of the stream that is a file's content.
const CONTENT: &str = "";

/// Number of the record of the `$MFT` itself.
const TABLE_RECORD: u64 = 0;

/// The file whose stream [`JOURNAL_STREAM`] is the change journal.
const JOURNAL_FILE: &str = "$UsnJrnl";
const JOURNAL_STREAM: &str = "$J";

/// Reason a journal entry gives for a file's removal. Source: `winioctl.h`.
const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;

/// Bytes of a `USN_RECORD_V2` before its name, and of a page of the journal,
/// which no entry crosses.
const USN_RECORD_BYTES: usize = 60;
const USN_PAGE_BYTES: usize = 4096;

/// What the entries of indexes and of the change journal are a multiple of.
const ENTRY_ALIGNMENT: usize = 8;

/// Where the number a record states for itself lies. The records of the first
/// versions of NTFS, and those Linux makes, have their update sequence there.
const RECORD_NUMBER_AT: usize = 44;

/// Largest cluster and largest file record that Windows makes.
const MAX_CLUSTER_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RECORD_BYTES: u64 = 4096;

/// Longest name of a file, in UTF-16 units.
const MAX_NAME_CHARS: usize = 255;

/// Most of a change journal that is read, from its end.
///
/// Windows keeps tens of megabytes and trims the front. The newest entries,
/// which are the ones that date a deletion still worth recovering, come last.
const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;

/// Hundreds of nanoseconds from 1601-01-01, where NTFS counts from, to
/// 1970-01-01.
const UNIX_EPOCH_TICKS: i128 = 11_644_473_600 * 10_000_000;

/// An NTFS volume, as its boot sector and the first record of its `$MFT`
/// describe it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ntfs {
    /// Where the volume begins on the medium.
    start: ByteOffset,
    /// Bytes of the sectors it counts, which the copy of its boot sector is
    /// not one of.
    bytes: u64,
    cluster_bytes: u64,
    record_bytes: usize,
    /// First cluster of the `$MFT` and of `$MFTMirr`, which has a copy of its
    /// first records.
    tables: [u64; 2],
    /// Where the `$MFT` lies.
    mft: Vec<ByteRange>,
}

impl Ntfs {
    /// Interprets `sector` as the boot sector of a volume at `start`. The
    /// medium says where its `$MFT` lies: see [`Ntfs::locate`].
    #[must_use]
    pub fn from_boot_sector(sector: &[u8], start: ByteOffset) -> Option<Self> {
        if sector.get(3..11)? != OEM_NTFS || u16_le(sector, 510)? != 0xAA55 {
            return None;
        }
        let sector_bytes = u64::from(u16_le(sector, 11)?);
        let cluster_bytes = sector_bytes.checked_mul(match *sector.get(13)? {
            count @ 0..=128 => count.into(),
            power => two_to_minus(power)?,
        })?;
        let record_bytes = match *sector.get(64)? {
            count @ 0..=128 => cluster_bytes.checked_mul(count.into())?,
            power => two_to_minus(power)?,
        };
        for (bytes, most) in [
            (sector_bytes, 4096),
            (cluster_bytes, MAX_CLUSTER_BYTES),
            (record_bytes, MAX_RECORD_BYTES),
        ] {
            if !(SECTOR as u64..=most).contains(&bytes) || !bytes.is_power_of_two() {
                return None;
            }
        }
        Some(Self {
            start,
            bytes: u64_le(sector, 40)?.checked_mul(sector_bytes)?,
            cluster_bytes,
            record_bytes: usize::try_from(record_bytes).ok()?,
            tables: [u64_le(sector, 48)?, u64_le(sector, 56)?],
            mft: Vec::new(),
        })
    }

    /// The volume the boot sector at `anchor` describes.
    ///
    /// NTFS keeps a copy of its boot sector behind the last sector it counts,
    /// and nothing in the bytes says which of the two was met. Read as the
    /// start, the copy puts the whole volume a volume's length past where it
    /// is, and every extent resolved from it points at the wrong bytes. So the
    /// reading that puts a real file record where it says the `$MFT` or its
    /// mirror begins is the volume, and a sector for which neither does parsed
    /// by coincidence, which a sweep of a terabyte produces in quantity
    /// (`A-CONFIDENCE-HONEST`).
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let mut sector = Vec::new();
        if !read_at(src, anchor.get(), SECTOR, &mut sector) {
            return None;
        }
        let first = Self::from_boot_sector(&sector, anchor)?;
        let start = anchor.get().checked_sub(first.bytes);
        let copy = start.map(|start| Self {
            start: ByteOffset::new(start),
            ..first.clone()
        });
        iter::once(first)
            .chain(copy)
            .find_map(|volume| volume.with_table(src))
    }

    /// The bytes it covers, and the unit it allocates in.
    #[must_use]
    pub fn volume(&self) -> Volume {
        Volume::residual(FsKind::Ntfs, self.start, self.bytes, self.cluster_bytes)
    }

    /// The volume with the place of its `$MFT`; `None` when no file record is
    /// where one of its two first ones should be.
    ///
    /// The place stays empty when neither says it. What the volume is laid out
    /// like is known all the same, and orphaned records can be resolved.
    fn with_table<R: Read + Seek>(mut self, src: &mut R) -> Option<Self> {
        let first = self.cluster_at(self.tables[0])?;
        let mut is_there = false;
        for table in self.tables {
            let Some(at) = self.cluster_at(table) else {
                continue;
            };
            let Some(mut mft) = self.read_record(src, at.get(), CONTENT) else {
                continue;
            };
            is_there = true;
            // The run list of a table in many pieces goes on in records that
            // its first pieces hold.
            let parts = mem::take(&mut mft.parts);
            self.mft = mft.extents(&self);
            for part in parts {
                if !self.go_on(src, &mut mft, TABLE_RECORD, part, CONTENT) {
                    break;
                }
                self.mft = mft.extents(&self);
            }
            if self.mft.first().is_some_and(|extent| extent.start == first) {
                self.mft = each_once(src, mem::take(&mut self.mft));
                return Some(self);
            }
            self.mft.clear();
        }
        is_there.then_some(self)
    }

    /// Where `cluster` begins on the medium.
    fn cluster_at(&self, cluster: u64) -> Option<ByteOffset> {
        self.start
            .checked_add(cluster.checked_mul(self.cluster_bytes)?)
    }

    /// Where the record numbered `number` lies on the medium, which is what a
    /// file recovered from it is identified by.
    #[must_use]
    pub fn record_offset(&self, number: u64) -> Option<u64> {
        let mut skip = number.checked_mul(self.record_bytes as u64)?;
        for extent in &self.mft {
            if skip < extent.len {
                let fits = extent.len - skip >= self.record_bytes as u64;
                return fits.then(|| extent.start.get() + skip);
            }
            skip -= extent.len;
        }
        None
    }

    /// When the file that has the record numbered `number` was made.
    pub fn created<R: Read + Seek>(&self, src: &mut R, number: u64) -> Option<SystemTime> {
        let at = self.record_offset(number)?;
        self.read_record(src, at, CONTENT)?.timestamps.created
    }

    /// The record at `at`, with the stream called `stream` as its content.
    fn read_record<R: Read + Seek>(&self, src: &mut R, at: u64, stream: &str) -> Option<Record> {
        let mut raw = Vec::new();
        if !read_at(src, at, self.record_bytes, &mut raw) {
            return None;
        }
        Record::parse(&mut raw, at, stream)
    }

    /// Goes on with the content of `record`, which is numbered `own`, in the one
    /// numbered `part`, and says whether that is where it goes on.
    fn go_on<R: Read + Seek>(
        &self,
        src: &mut R,
        record: &mut Record,
        own: u64,
        part: u64,
        stream: &str,
    ) -> bool {
        let mut read = || self.read_record(src, self.record_offset(part)?, stream);
        part == own || read().is_some_and(|part| record.absorb(part, own))
    }

    /// Every file the `$MFT` marks deleted, and what the others have.
    /// Those that one of `deletions` is about, which are what
    /// [`Ntfs::change_journal`] returns, say when it was.
    pub fn recover_deleted<R: Read + Seek>(&self, src: &mut R, deletions: &[UsnDeletion]) -> Files {
        // A record has one file after another, and describes the last of them.
        let last: HashMap<u64, &UsnDeletion> = deletions
            .iter()
            .map(|deletion| (deletion.record, deletion))
            .collect();
        let record_bytes = self.record_bytes as u64;
        let mut files = Files::default();
        self.each_file(src, CONTENT, |number, record| {
            // A record can hold the content of its file itself. So of the table
            // only the records of the others are in use.
            if !record.is_deleted {
                let own = ByteRange::new(ByteOffset::new(record.position), record_bytes);
                files.in_use.extend([own]);
                if number != TABLE_RECORD
                    && let Content::Clusters(stream) = &record.content
                {
                    let held = stream.pieces(self, stream.written).into_iter();
                    files.in_use.extend(held.map(|(_, piece)| piece));
                }
            }
            if record.is_deleted && record.is_of_a_file() {
                let deletion = last.get(&number);
                let deletion = deletion.filter(|deletion| record.was_deleted_by(deletion));
                let mut file = record.into_deleted_file(self);
                if let Some(deletion) = deletion {
                    file.timestamps.deleted = deletion.timestamp;
                    file.name.get_or_insert_with(|| deletion.name.clone());
                }
                files.deleted.push(file);
            }
            true
        });
        files
    }

    /// Hands every record in the `$MFT` that is not a part of another to `take`,
    /// with its number and the stream called `stream` as its content, until
    /// `take` returns `false`.
    fn each_file<R: Read + Seek>(
        &self,
        src: &mut R,
        stream: &str,
        mut take: impl FnMut(u64, Record) -> bool,
    ) {
        // A record is a part of one file, so no more of them are read as parts
        // than the table has, however many files claim the same ones.
        let table: u64 = self.mft.iter().map(|extent| extent.len).sum();
        let mut parts_left = table / self.record_bytes as u64;
        let mut next = 0;
        each_record(src, &self.mft, Some(self.record_bytes), |src, at, raw| {
            let own = next;
            next += 1;
            let Some(mut record) = Record::parse(raw, at, stream) else {
                return true;
            };
            if record.base.is_some() {
                return true;
            }
            // Without the rest of its run list, a file comes back cut short,
            // and the files that have one are the most fragmented.
            for part in mem::take(&mut record.parts) {
                if parts_left == 0 || !self.go_on(src, &mut record, own, part, stream) {
                    break;
                }
                parts_left -= 1;
            }
            take(own, record)
        });
    }

    /// The deleted files that the orphaned records in `range` describe, resolved
    /// against this volume, which must be the one they belonged to.
    ///
    /// The records of its own `$MFT` and of the mirror are no orphans. `census`
    /// accumulates what the pass saw, reported or not.
    pub fn orphan_scan<R: Read + Seek>(
        &self,
        src: &mut R,
        range: ByteRange,
        census: &mut Census,
    ) -> Vec<DeletedFile> {
        orphans(src, self.outside_table(range), census, |record| {
            record.into_deleted_file(self)
        })
    }

    /// The parts of `range` that neither the `$MFT` nor its mirror covers.
    fn outside_table(&self, range: ByteRange) -> Vec<ByteRange> {
        // The mirror has the first four records, in whole clusters.
        let mirrored = (4 * self.record_bytes as u64).next_multiple_of(self.cluster_bytes);
        let mirror = self.cluster_at(self.tables[1]);
        let mirror = mirror.map(|at| ByteRange::new(at, mirrored));
        let table: Spans = self.mft.iter().copied().chain(mirror).collect();
        let outside = table.outside(range);
        outside
            .map(|part| ByteRange::new(ByteOffset::new(part.start), part.end - part.start))
            .collect()
    }

    /// The deletions this volume's change journal recorded, the oldest first;
    /// none when it has no journal.
    ///
    /// Nothing else on an NTFS volume says *when* a file was deleted: a file
    /// record keeps when the file was made and last written. An event names a
    /// file and dates its removal, and is no evidence that its bytes survived
    /// (`A-CONFIDENCE-HONEST`).
    pub fn change_journal<R: Read + Seek>(&self, src: &mut R) -> Vec<UsnDeletion> {
        let mut journal = Vec::new();
        self.each_file(src, JOURNAL_STREAM, |_, record| {
            let is_journal = record.name.is_some_and(|name| name.name == JOURNAL_FILE);
            if is_journal && let Content::Clusters(stream) = record.content {
                // Its front is a hole, because Windows trims the oldest events.
                let pieces = stream.pieces(self, stream.readable(self)).into_iter();
                journal = pieces.map(|(_, piece)| piece).collect();
            }
            !is_journal
        });
        let journal = each_once(src, journal);
        usn_deletions(&read_tail(src, &journal))
    }
}

/// The power of two that a boot sector states as how far below 256 it is, for
/// what one byte cannot count.
fn two_to_minus(power: u8) -> Option<u64> {
    1_u64.checked_shl(u32::from(power.wrapping_neg()))
}

/// Reads at most [`MAX_JOURNAL_BYTES`] from the end of the journal.
fn read_tail<R: Read + Seek>(src: &mut R, extents: &[ByteRange]) -> Vec<u8> {
    let total = extents
        .iter()
        .fold(0_u64, |sum, extent| sum.saturating_add(extent.len));
    let mut skip = total.saturating_sub(MAX_JOURNAL_BYTES);
    let mut tail = Vec::new();
    for extent in extents {
        let from = skip.min(extent.len);
        skip -= from;
        append(src, extent.start.get() + from, extent.len - from, &mut tail);
    }
    tail
}

/// Appends the `len` bytes at `at` to `buf`, with zeros for what does not read.
fn append<R: Read + Seek>(src: &mut R, at: u64, len: u64, buf: &mut Vec<u8>) {
    let start = buf.len();
    buf.resize(start + usize::try_from(len).unwrap_or(0), 0);
    let new = &mut buf[start..];
    read_pieces(src, &[at], len, SECTOR, |from, piece| {
        let from = usize::try_from(from).unwrap_or(usize::MAX);
        if let Some(rest) = new.get_mut(from..)
            && let Some(place) = rest.get_mut(..piece.len())
        {
            place.copy_from_slice(piece);
        }
        true
    });
}

/// Hands every record in `extents` to `take`, with where it lies, until `take`
/// returns `false`.
///
/// A table has records of `record_bytes`. Elsewhere each says how long it is.
fn each_record<R: Read + Seek>(
    src: &mut R,
    extents: &[ByteRange],
    record_bytes: Option<usize>,
    mut take: impl FnMut(&mut R, u64, &mut [u8]) -> bool,
) {
    /// Read at once: a multiple of every size a record has.
    const PIECE_BYTES: usize = 64 * 1024;

    let mut buf = Vec::new();
    for extent in extents {
        for from in (0..extent.len).step_by(PIECE_BYTES) {
            let len = (extent.len - from).min(PIECE_BYTES as u64);
            let mut at = extent.start.get() + from;
            buf.clear();
            append(src, at, len, &mut buf);
            let mut rest = buf.as_mut_slice();
            while !rest.is_empty() {
                let len = record_bytes.or_else(|| record_len(rest)).unwrap_or(SECTOR);
                let Some((record, after)) = rest.split_at_mut_checked(len) else {
                    break;
                };
                if !take(src, at, record) {
                    return;
                }
                at += len as u64;
                rest = after;
            }
        }
    }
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
pub fn orphan_records<R: Read + Seek>(
    src: &mut R,
    range: ByteRange,
    census: &mut Census,
) -> Vec<LostFile> {
    orphans(src, vec![range], census, Record::into_lost_file)
}

/// Counts every file record in `ranges` and returns what `keep` makes of those
/// of deleted files.
///
/// A record still marked in use is not a deleted file, whatever became of its
/// volume, so it is counted and never reported.
fn orphans<R: Read + Seek, T>(
    src: &mut R,
    ranges: Vec<ByteRange>,
    census: &mut Census,
    keep: impl Fn(Record) -> T,
) -> Vec<T> {
    let ranges = each_once(src, ranges);
    let mut found = Vec::new();
    each_record(src, &ranges, None, |_, at, raw| {
        if raw.starts_with(FILE_MAGIC) {
            census.seen += 1;
            if let Some(record) = Record::parse(raw, at, CONTENT) {
                census.observe(&record);
                if record.is_deleted && record.is_of_a_file() {
                    found.push(keep(record));
                }
            }
        }
        true
    });
    found
}

/// The length of the file record that `raw` begins with, when there is one and
/// its update sequence verifies.
///
/// This is how a record is told from the word `FILE` in some file's content.
/// The sweep asks it at every signature on the medium, so it copies nothing.
#[must_use]
pub fn record_len(raw: &[u8]) -> Option<usize> {
    if !raw.starts_with(FILE_MAGIC) {
        return None;
    }
    let (_, sectors) = verify_fixups(raw)?;
    let len = sectors * SECTOR;
    (len.is_power_of_two() && len as u64 <= MAX_RECORD_BYTES).then_some(len)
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
        if !record.is_deleted {
            self.in_use += 1;
            return;
        }
        match &record.content {
            Content::Resident(_) => self.resident += 1,
            Content::Clusters(stream) if stream.runs.iter().any(|run| run.lcn.is_some()) => {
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
            Content::None | Content::Clusters(_) => {}
        }
        let name = record.name.as_ref().map(|name| name.name.as_str());
        if let Some((_, extension)) = name.and_then(|name| name.rsplit_once('.'))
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

/// What a file record says about its file.
struct Record {
    is_deleted: bool,
    is_folder: bool,
    /// Where the record lies on the medium.
    position: u64,
    /// The number the record states for itself; zero when it states none.
    number: u64,
    /// The record that this one goes on with.
    base: Option<u64>,
    name: Option<FileName>,
    timestamps: Timestamps,
    /// When the record last changed.
    changed: Option<SystemTime>,
    content: Content,
    /// The records with the parts of the content, in the order of the file,
    /// when there are several.
    parts: Vec<u64>,
}

/// Where a stream of a file is.
enum Content {
    /// The record does not say.
    None,
    /// In the record itself.
    Resident(Vec<ByteRange>),
    /// In clusters of the volume.
    Clusters(Stream),
}

/// A value held in clusters, or a part of one.
struct Stream {
    runs: Vec<Run>,
    /// The clusters of the value that the runs cover.
    covers: Range<u64>,
    /// Bytes of the value, and how many of them were ever written. What follows
    /// those reads as zeros, whatever its clusters hold.
    size: u64,
    written: u64,
    /// How many clusters are compressed as one, when they are.
    unit: Option<u64>,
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
    /// Bytes of the value that the medium holds as they are, from its start.
    fn readable(&self, volume: &Ntfs) -> u64 {
        let plain = self.plain().saturating_mul(volume.cluster_bytes);
        self.size.min(self.written).min(plain)
    }

    /// Where the value lies on the medium up to `end`, holes left out, each
    /// piece with where it begins in the value.
    fn pieces(&self, volume: &Ntfs, end: u64) -> Vec<(u64, ByteRange)> {
        let mut pieces = Vec::with_capacity(self.runs.len());
        let mut cluster = self.covers.start;
        for run in &self.runs {
            let at = cluster.saturating_mul(volume.cluster_bytes);
            let len = run.clusters.saturating_mul(volume.cluster_bytes);
            let len = len.min(end.saturating_sub(at));
            if len > 0
                && let Some(start) = run.lcn.and_then(|lcn| volume.cluster_at(lcn))
            {
                pieces.push((at, ByteRange::new(start, len)));
            }
            cluster += run.clusters;
        }
        pieces
    }

    /// The cluster of the value from which on it is not stored as it is: a unit
    /// that saves space, which is one with a hole in it, holds compressed bytes.
    fn plain(&self) -> u64 {
        let Some(unit) = self.unit else {
            return u64::MAX;
        };
        let mut cluster = self.covers.start;
        for run in &self.runs {
            if run.lcn.is_none() {
                return cluster - cluster % unit;
            }
            cluster += run.clusters;
        }
        u64::MAX
    }
}

impl Record {
    /// Reads the record in `raw`, which lies at `position` on the medium, with
    /// the stream called `stream` as its content.
    ///
    /// One whose attributes do not follow each other to their end is void.
    fn parse(raw: &mut [u8], position: u64, stream: &str) -> Option<Self> {
        if !raw.starts_with(FILE_MAGIC) {
            return None;
        }
        let sequence_at = apply_fixups(raw)?;
        let used = usize::try_from(u32_le(raw, 24)?).ok()?;
        let raw = raw.get(..used)?;
        let flags = u16_le(raw, 22)?;
        let base = u64_le(raw, 32)?;
        let number = u32_le(raw, RECORD_NUMBER_AT).filter(|_| sequence_at > RECORD_NUMBER_AT);
        let mut record = Self {
            is_deleted: flags & 0x01 == 0,
            is_folder: flags & 0x02 != 0,
            position,
            number: number.unwrap_or(0).into(),
            base: (base != 0).then(|| record_number(base)),
            name: None,
            timestamps: Timestamps::default(),
            changed: None,
            content: Content::None,
            parts: Vec::new(),
        };

        let mut at = usize::from(u16_le(raw, 20)?);
        while let kind = u32_le(raw, at)?
            && kind != ATTR_END
        {
            let len = usize::try_from(u32_le(raw, at + 4)?).ok()?;
            if len < ATTRIBUTE_HEADER_BYTES {
                return None;
            }
            let attribute = Attribute(raw.get(at..)?.get(..len)?);
            match (kind, attribute.value()) {
                (ATTR_STANDARD_INFORMATION, Some((_, value))) => {
                    record.timestamps = times(value, 0);
                    record.changed = u64_le(value, 16).and_then(filetime);
                }
                (ATTR_ATTRIBUTE_LIST, Some((_, list))) => record.parts = parts(list, stream),
                (ATTR_FILE_NAME, Some((_, value))) => {
                    // The DOS alias names a file only when nothing better does.
                    let held = record.name.as_ref();
                    if held.is_none_or(|held| held.is_alias)
                        && let Some(name) = FileName::parse(value)
                    {
                        record.name = Some(name);
                    }
                }
                (ATTR_DATA, Some((from, value))) if attribute.is_called(stream) => {
                    let held = at + from..at + from + value.len();
                    let pieces = held_in_record(position, sequence_at, held);
                    record.content = Content::Resident(pieces);
                }
                (ATTR_DATA, None) if attribute.is_called(stream) => {
                    let clusters = attribute.stream().map(Content::Clusters);
                    record.content = clusters.unwrap_or(Content::None);
                }
                _ => {}
            }
            at += len;
        }

        if record.timestamps.is_empty()
            && let Some(name) = &record.name
        {
            record.timestamps = name.timestamps;
        }
        Some(record)
    }

    /// Goes on with the content in `part`, which the list of this record, whose
    /// number is `own`, says holds more of it. `false` when it does not: the
    /// record may be another file's by now.
    fn absorb(&mut self, part: Self, own: u64) -> bool {
        let Content::Clusters(more) = part.content else {
            return false;
        };
        match &mut self.content {
            _ if part.base != Some(own) => return false,
            Content::Clusters(stream) if stream.covers.end == more.covers.start => {
                stream.runs.extend(more.runs);
                stream.covers.end = more.covers.end;
            }
            Content::None if more.covers.start == 0 => self.content = Content::Clusters(more),
            _ => return false,
        }
        true
    }

    /// Whether it describes a file. A folder is none, a record that never had a
    /// file says nothing of one, and a record that goes on with another is a
    /// part of what that describes.
    const fn is_of_a_file(&self) -> bool {
        let says_something = self.name.is_some() || !matches!(self.content, Content::None);
        says_something && !self.is_folder && self.base.is_none()
    }

    /// Whether `deletion` is that of the file it describes: nothing changed the
    /// record later, and it has no other name.
    fn was_deleted_by(&self, deletion: &UsnDeletion) -> bool {
        let name = self.name.as_ref();
        self.changed <= deletion.timestamp && name.is_none_or(|name| name.name == deletion.name)
    }

    fn size(&self) -> u64 {
        match &self.content {
            Content::None => 0,
            Content::Resident(pieces) => pieces.iter().map(|piece| piece.len).sum(),
            Content::Clusters(stream) => stream.size,
        }
    }

    /// Where the content lies on the medium, as far as the record says.
    fn extents(&self, volume: &Ntfs) -> Vec<ByteRange> {
        match &self.content {
            Content::None => Vec::new(),
            Content::Resident(pieces) => pieces.clone(),
            Content::Clusters(stream) => {
                let mut content = Pieces::of(stream.size);
                for (at, piece) in stream.pieces(volume, stream.readable(volume)) {
                    content.push(at, piece);
                }
                content.extents
            }
        }
    }

    fn into_deleted_file(self, volume: &Ntfs) -> DeletedFile {
        DeletedFile {
            extents: self.extents(volume),
            size: self.size(),
            name: self.name.map(|name| name.name),
            timestamps: self.timestamps,
            confidence: Confidence::FsMetadata,
            source_object: Some(self.position),
        }
    }

    fn into_lost_file(self) -> LostFile {
        let size = self.size();
        let runs = match self.content {
            Content::Clusters(stream) => stream.runs.into_boxed_slice(),
            Content::None | Content::Resident(_) => Box::default(),
        };
        LostFile {
            name: self.name.map(|name| name.name),
            size,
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

/// Where the bytes `held` of the record at `position` lie on the medium: the
/// last two of each of its sectors are in its update sequence, at `sequence_at`.
fn held_in_record(position: u64, sequence_at: usize, held: Range<usize>) -> Vec<ByteRange> {
    let mut content = Pieces::of(held.len() as u64);
    let mut at = held.start;
    while at < held.end {
        let (sector, within) = (at / SECTOR, at % SECTOR);
        let (from, len) = match within.checked_sub(SECTOR - 2) {
            None => (at, SECTOR - 2 - within),
            Some(second) => (sequence_at + 2 * (sector + 1) + second, 2 - second),
        };
        let from = ByteOffset::new(position.saturating_add(from as u64));
        content.push(content.len, ByteRange::new(from, len as u64));
        at += len;
    }
    content.extents
}

/// The records that an `$ATTRIBUTE_LIST` says hold the parts of the stream
/// called `stream`, in the order of the file. The one with the list can be one
/// of them.
fn parts(list: &[u8], stream: &str) -> Vec<u64> {
    let mut parts = Vec::new();
    let mut rest = list;
    while let Some(len) = u16_le(rest, 4).map(usize::from)
        && len >= ATTRIBUTE_LIST_ENTRY_BYTES
        && let Some((entry, after)) = rest.split_at_checked(len)
    {
        if u32_le(entry, 0) == Some(ATTR_DATA) && says(entry, entry[7].into(), entry[6], stream) {
            parts.extend(u64_le(entry, 16).map(record_number));
        }
        rest = after;
    }
    parts
}

/// Whether the `chars` UTF-16 units that `raw` has at `at` say `name`.
fn says(raw: &[u8], at: usize, chars: u8, name: &str) -> bool {
    let units = raw.get(at..).unwrap_or_default();
    let units = units.get(..2 * usize::from(chars)).map(<[u8]>::iter);
    units.is_some_and(|units| {
        let name = name.encode_utf16().flat_map(u16::to_le_bytes);
        name.eq(units.copied())
    })
}

/// The record number in a file reference, without the count of files that had
/// the record before, which fills its top 16 bits.
const fn record_number(reference: u64) -> u64 {
    reference & 0x0000_FFFF_FFFF_FFFF
}

/// One attribute of a file record, at least [`ATTRIBUTE_HEADER_BYTES`] long.
struct Attribute<'a>(&'a [u8]);

impl<'a> Attribute<'a> {
    /// Whether it is called `name`, which is empty for one that has none.
    fn is_called(&self, name: &str) -> bool {
        let at = u16_le(self.0, 10).map_or(0, usize::from);
        says(self.0, at, self.0[9], name)
    }

    /// Where the value begins in the attribute, and the value itself, when the
    /// record holds it.
    fn value(&self) -> Option<(usize, &'a [u8])> {
        let len = usize::try_from(u32_le(self.0, 16)?).ok()?;
        let at = usize::from(u16_le(self.0, 20)?);
        let value = self.0.get(at..)?.get(..len)?;
        (self.0[8] == 0).then_some((at, value))
    }

    /// The clusters that hold a value the record does not.
    fn stream(&self) -> Option<Stream> {
        if self.0[8] == 0 {
            return None;
        }
        let runs_at = usize::from(u16_le(self.0, 32)?);
        let runs = decode_runs(self.0.get(runs_at..)?)?;
        let first = u64_le(self.0, 16)?;
        let end = runs
            .iter()
            .try_fold(first, |end, run| end.checked_add(run.clusters))?;
        // The lower half of the flags says how it is compressed, and the unit is
        // given as a power of two.
        let unit = 1_u64.checked_shl(u16_le(self.0, 34)?.into());
        Some(Stream {
            runs,
            covers: first..end,
            size: u64_le(self.0, 48)?,
            written: u64_le(self.0, 56)?,
            unit: unit.filter(|_| self.0[12] != 0),
        })
    }
}

/// A name that a file record or a directory index has for a file.
///
/// `Debug` redacts it (`A-NO-CONTENT-IN-LOGS`).
#[derive(Clone, PartialEq, Eq)]
pub struct FileName {
    /// The name.
    pub name: String,
    /// Whether this is the DOS 8.3 name of a file that has a longer one.
    pub is_alias: bool,
    /// Times of the file, as they were when this was written.
    pub timestamps: Timestamps,
    /// When the file's record had last changed, which a new name makes it do.
    pub changed: Option<SystemTime>,
    /// Bytes of the file, as many as there were.
    pub size: u64,
    /// Number of the file's record, where an index entry gives it.
    pub record: Option<u64>,
}

impl fmt::Debug for FileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileName")
            .field("name", &"<redacted>")
            .field("is_alias", &self.is_alias)
            .field("timestamps", &self.timestamps)
            .field("changed", &self.changed)
            .field("size", &self.size)
            .field("record", &self.record)
            .finish()
    }
}

impl FileName {
    /// Bytes of an index entry before the name.
    const ENTRY_HEADER_BYTES: usize = 16;

    /// Reads the value of a `$FILE_NAME` attribute, which indexes copy.
    fn parse(value: &[u8]) -> Option<Self> {
        let [chars, namespace] = array(value, 64)?;
        if namespace > 3 {
            return None;
        }
        let name = value.get(66..)?.get(..2 * usize::from(chars))?;
        Some(Self {
            name: whole_name(name)?,
            is_alias: namespace == 2,
            timestamps: times(value, 8),
            changed: u64_le(value, 24).and_then(filetime),
            size: u64_le(value, 48)?,
            record: None,
        })
    }

    /// The name in the index entry that `raw` begins with, and the length of
    /// that entry; `None` when its lengths do not agree with the name.
    fn in_entry(raw: &[u8]) -> Option<(Self, usize)> {
        let (len, key_len): (usize, usize) = (u16_le(raw, 8)?.into(), u16_le(raw, 10)?.into());
        let key = raw.get(Self::ENTRY_HEADER_BYTES..len)?.get(..key_len)?;
        // What follows the name fills eight bytes up, and may give the place of
        // a further buffer in eight more.
        let fits = key_len == 66 + 2 * usize::from(*key.get(64)?)
            && len - key_len < Self::ENTRY_HEADER_BYTES + 16;
        let name = Self::parse(key).filter(|_| fits)?;
        let record = Some(record_number(u64_le(raw, 0)?));
        Some((Self { record, ..name }, len))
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
            u16_le(record, sector * SECTOR - 2) == Some(sequence)
                && u16_le(record, array_at + 2 * sector).is_some()
        });
    verifies.then_some((array_at, sectors))
}

/// Verifies a record's update sequence, puts the real bytes back and returns
/// where it begins.
fn apply_fixups(record: &mut [u8]) -> Option<usize> {
    let (array_at, sectors) = verify_fixups(record)?;
    for sector in 1..=sectors {
        let real: [u8; 2] = array(record, array_at + 2 * sector)?;
        let end = sector * SECTOR;
        record.get_mut(end - 2..end)?.copy_from_slice(&real);
    }
    Some(array_at)
}

/// Decodes a run list: for each run, a byte giving the sizes of what follows,
/// the cluster count, and the signed distance from the previous run's start.
fn decode_runs(raw: &[u8]) -> Option<Vec<Run>> {
    let mut runs = Vec::new();
    let mut lcn = 0_i64;
    let mut rest = raw;
    loop {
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

/// Every name in a directory index buffer, those of removed entries included.
///
/// An entry is removed by moving the ones behind it over it. So the last ones
/// stay as they were past the new end, whose mark took the header of the first
/// of them, and a name is looked for wherever one could begin.
///
/// What is left of older entries can read as a name that no file had. One is
/// only a file's when its creation time is the file's own too.
#[must_use]
pub fn indx_names(raw: &[u8]) -> Vec<FileName> {
    let mut buf = raw.to_vec();
    if !is_index(raw) || apply_fixups(&mut buf).is_none() {
        return Vec::new();
    }
    let mut names = Vec::new();
    let mut rest = buf.as_slice();
    while !rest.is_empty() {
        let mut step = ENTRY_ALIGNMENT;
        if let Some((name, len)) = FileName::in_entry(rest) {
            names.push(name);
            step = len.max(step);
        } else if let Some(name) = FileName::parse(rest)
            && name.timestamps.created.is_some()
        {
            names.push(name);
        }
        rest = rest.get(step..).unwrap_or_default();
    }
    names
}

/// A deletion the change journal recorded.
#[derive(Clone, PartialEq, Eq)]
pub struct UsnDeletion {
    /// Name of the file.
    pub name: String,
    /// Number of the file's record.
    pub record: u64,
    /// When it was deleted.
    pub timestamp: Option<SystemTime>,
}

impl fmt::Debug for UsnDeletion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsnDeletion")
            .field("name", &"<redacted>")
            .field("record", &self.record)
            .field("timestamp", &self.timestamp)
            .finish()
    }
}

impl UsnDeletion {
    /// Reads a `USN_RECORD_V2`; `None` when it records something else.
    fn parse(entry: &[u8]) -> Option<Self> {
        if u16_le(entry, 4)? != 2 || u32_le(entry, 40)? & USN_REASON_FILE_DELETE == 0 {
            return None;
        }
        let name_bytes = usize::from(u16_le(entry, 56)?);
        let name_at = usize::from(u16_le(entry, 58)?);
        let raw = entry.get(name_at..)?.get(..name_bytes)?;
        Some(Self {
            name: whole_name(raw)?,
            record: record_number(u64_le(entry, 8)?),
            timestamp: filetime(u64_le(entry, 32)?),
        })
    }
}

/// The deletions among the change journal entries in `raw`, which may begin in
/// the middle of one.
#[must_use]
pub fn usn_deletions(raw: &[u8]) -> Vec<UsnDeletion> {
    let mut found = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        let mut step = ENTRY_ALIGNMENT;
        if let Some(entry) = usn_entry(rest) {
            found.extend(UsnDeletion::parse(entry));
            step = entry.len();
        }
        rest = rest.get(step..).unwrap_or_default();
    }
    found
}

/// The change journal entry, of any version, that `raw` begins with.
fn usn_entry(raw: &[u8]) -> Option<&[u8]> {
    let len = usize::try_from(u32_le(raw, 0)?).ok()?;
    let (major, minor) = (u16_le(raw, 4)?, u16_le(raw, 6)?);
    let is_one = (USN_RECORD_BYTES..=USN_PAGE_BYTES).contains(&len)
        && len.is_multiple_of(ENTRY_ALIGNMENT)
        && (2..=4).contains(&major)
        && minor == 0;
    raw.get(..len).filter(|_| is_one)
}

/// The name in `raw`, which is as long as it says. One with a zero in it was cut
/// off, or is none.
fn whole_name(raw: &[u8]) -> Option<String> {
    let (units, _) = raw.as_chunks::<2>();
    let is_whole = !units.contains(&[0; 2]);
    utf16le_name(raw, MAX_NAME_CHARS).filter(|_| is_whole)
}

/// When a file was made and last written, as the two times at `at` say.
fn times(raw: &[u8], at: usize) -> Timestamps {
    let time = |at| u64_le(raw, at).and_then(filetime);
    Timestamps {
        created: time(at),
        modified: time(at + 8),
        deleted: None,
    }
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
