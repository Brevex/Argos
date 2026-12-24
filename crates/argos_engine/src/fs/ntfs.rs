//! NTFS: files that are gone, from the `$MFT`, from orphaned records, from
//! directory index slack and from the change journal.
//!
//! The `$MFT` of a volume that still describes itself yields every record
//! marked deleted. A format marks none: it writes a new table over the first
//! records of the old one and leaves the rest. So what the table of a residual
//! volume has is all lost, marked or not, and so is what **orphaned** records
//! describe, which are in no table any more. A directory index keeps the names
//! of entries it removed, and the change journal keeps when each file was
//! deleted; neither says where any content lay.
//!
//! A compressed file comes back up to where the compression begins. A list of
//! attributes that outgrew its own record is not read, so of a file in some
//! thousands of pieces only the first ones are known.
//!
//! Layout as documented by ntfs-3g/libntfs and by Microsoft's description of
//! file records, update sequences, run lists, `INDX` buffers and
//! `USN_RECORD_V2`.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::{Read, Seek};
use std::iter;
use std::mem;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer, Serialize};

use super::{
    DeletedFile, Files, FsKind, Layout, MAX_FILES, MAX_HELD, Origin, Paths, Pieces, SECTOR, Volume,
    append, array, each_once, is_picture, keep, read_at, u16_le, u32_le, u64_le, utf16le_name,
};
use crate::finding::{ByteOffset, ByteRange, Confidence, Format, Spans, Timestamps, unix_seconds};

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

/// Numbers of the record of the `$MFT` itself, of that of the folder which all
/// others are in, of that of the file that keeps the bad clusters, and of the
/// first that is not one of the files the system keeps for itself.
const TABLE_RECORD: u64 = 0;
const ROOT_RECORD: u64 = 5;
const BAD_CLUSTERS_RECORD: u64 = 8;
const FIRST_FILE: u64 = 24;

/// Names of the first two files: the `$MFT` and the copy of its beginning.
const TABLE_FILE: &str = "$MFT";
const MIRROR_FILE: &str = "$MFTMirr";

/// The stream of [`BAD_CLUSTERS_RECORD`] that is as long as the volume. Each
/// cluster that is not bad is a hole in it.
const BAD_CLUSTERS_STREAM: &str = "$Bad";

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

/// The bit of the attributes in a name that says it is a folder's.
const ATTRIBUTE_FOLDER: u32 = 0x1000_0000;

/// Bytes of a directory index buffer. Every Windows makes them of this size,
/// whatever size its clusters have.
const INDEX_BUFFER_BYTES: usize = 4096;

/// Where such a buffer says how long its list of entries is, the second of four
/// bytes from here. The list ends that many bytes behind this place.
const INDEX_LIST_AT: usize = 24;

/// Most places of a volume that are tried for a table without a boot sector
/// (`A-BOUNDED-ALLOC`). A disk has had few volumes, and each is tried twice for
/// every copy of the first record of its table.
const MAX_TRIED: usize = 256;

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
    layout: Layout,
    /// Bytes of the sectors it counts, which the copy of its boot sector is
    /// not one of.
    bytes: u64,
    record_bytes: usize,
    /// First cluster of the `$MFT` and of `$MFTMirr`, which has a copy of its
    /// first records.
    tables: [u64; 2],
    /// Where the `$MFT` lies.
    mft: Vec<ByteRange>,
    /// When the volume was formatted, which is when its `$MFT` was made. That
    /// is known when the place of the table is.
    formatted: Option<SystemTime>,
    /// When the file of each record was made, once the table was read.
    made: Vec<Option<SystemTime>>,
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
        let is_one = is_unit(sector_bytes, 4096)
            && is_unit(cluster_bytes, MAX_CLUSTER_BYTES)
            && is_unit(record_bytes, MAX_RECORD_BYTES);
        if !is_one {
            return None;
        }
        Some(Self {
            layout: Layout {
                start,
                cluster_bytes,
            },
            bytes: u64_le(sector, 40)?.checked_mul(sector_bytes)?,
            record_bytes: usize::try_from(record_bytes).ok()?,
            tables: [u64_le(sector, 48)?, u64_le(sector, 56)?],
            mft: Vec::new(),
            formatted: None,
            made: Vec::new(),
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
            layout: Layout {
                start: ByteOffset::new(start),
                ..first.layout
            },
            ..first.clone()
        });
        iter::once(first)
            .chain(copy)
            .find_map(|volume| volume.with_table(src))
    }

    /// The volumes that have lost both of their boot sectors, by the first record
    /// of their tables. `places` are where the sweep found such a record, and
    /// `known` the volumes that still have a boot sector.
    ///
    /// The record says which cluster of its volume it is in and how large one
    /// is, and so where the volume begins. But the mirror has a copy of it, and
    /// the snapshots of a volume keep former blocks. So each is tried as the
    /// first of the table and as that of the mirror, and counts when records of
    /// files are where the table then has them. All that one format made have
    /// one time. Of these the reading with most of such records is the volume,
    /// and none is when one of `known` has that time.
    pub fn from_tables<R: Read + Seek>(
        src: &mut R,
        places: &[ByteOffset],
        known: &[&Self],
    ) -> Vec<Self> {
        let tables: Spans = known.iter().flat_map(|volume| volume.records()).collect();
        let mut found: Vec<(usize, Self)> = Vec::new();
        let mut left = MAX_TRIED;
        for &at in places.iter().filter(|at| !tables.has(at.get())) {
            let Some(first) = Self::from_first_records(src, at) else {
                continue;
            };
            if known.iter().any(|known| first.is_of_format(known)) {
                continue;
            }
            for table in first.tables {
                let layout = Layout::of_cluster(table, first.layout.cluster_bytes, at);
                let Some(layout) = layout.filter(|_| left > 0) else {
                    continue;
                };
                left -= 1;
                let volume = Self {
                    layout,
                    ..first.clone()
                };
                let Some(volume) = volume.with_table(src) else {
                    continue;
                };
                let records = volume.count_records(src);
                let mut others = found.iter_mut();
                match others.find(|(_, other)| volume.is_of_format(other)) {
                    Some(best) if best.0 < records => *best = (records, volume),
                    None if records > 0 => found.push((records, volume)),
                    _ => {}
                }
            }
        }
        let volumes = found.into_iter().map(|(_, volume)| volume);
        let volumes = volumes.map(|volume| Self {
            bytes: volume.measure(src),
            ..volume
        });
        volumes.collect()
    }

    /// What the first two records of an `$MFT`, or a copy of them, say of their
    /// volume when they lie at `at`. Where it begins is not among that.
    fn from_first_records<R: Read + Seek>(src: &mut R, at: ByteOffset) -> Option<Self> {
        let mut raw = Vec::new();
        append(src, at.get(), 2 * MAX_RECORD_BYTES, &mut raw);
        let record_bytes = record_len(&raw)?;
        let mut records = raw
            .chunks_mut(record_bytes)
            .map(|record| Record::parse(record, at.get(), CONTENT));
        let first = records.next()?.filter(Record::is_table)?;
        let second = records.next()?;
        let second = second.filter(|record| record.is_called(MIRROR_FILE));
        let stated = first.cluster_bytes();
        let table = first.first_cluster()?;
        let mirror = second.as_ref().and_then(Record::first_cluster);
        Some(Self {
            layout: Layout {
                start: at,
                cluster_bytes: stated.or_else(|| second.as_ref()?.cluster_bytes())?,
            },
            bytes: 0,
            record_bytes,
            tables: [table, mirror.unwrap_or(table)],
            mft: Vec::new(),
            formatted: first.timestamps.created,
            made: Vec::new(),
        })
    }

    /// The bytes it covers, and the unit it allocates in.
    #[must_use]
    pub fn volume(&self) -> Volume {
        let Layout {
            start,
            cluster_bytes,
        } = self.layout;
        Volume::residual(FsKind::Ntfs, start, self.bytes, cluster_bytes)
    }

    /// The volume with the place of its `$MFT`; `None` when no file record is
    /// where one of its two first ones should be.
    ///
    /// The place stays empty when neither says it. What the volume is laid out
    /// like is known all the same, and orphaned records can be resolved.
    fn with_table<R: Read + Seek>(mut self, src: &mut R) -> Option<Self> {
        let first = self.layout.cluster_at(self.tables[0])?;
        let mut is_there = false;
        for table in self.tables {
            let Some(at) = self.layout.cluster_at(table) else {
                continue;
            };
            let Some(mut mft) = self.read_record(src, at.get(), CONTENT) else {
                continue;
            };
            is_there = true;
            self.formatted = mft.timestamps.created;
            // The run list of a table in many pieces goes on in records that
            // its first pieces hold.
            let parts = mem::take(&mut mft.parts);
            self.mft = mft.extents(self.layout);
            for part in parts {
                if !self.go_on(src, &mut mft, TABLE_RECORD, part, CONTENT) {
                    break;
                }
                self.mft = mft.extents(self.layout);
            }
            if self.mft.first().is_some_and(|extent| extent.start == first) {
                self.mft = each_once(src, mem::take(&mut self.mft));
                return Some(self);
            }
            self.mft.clear();
            self.formatted = None;
        }
        is_there.then_some(self)
    }

    /// Whether one format made both, by the time of it. Where the table lies says
    /// nothing: whoever resizes a volume can move it, and leaves the former one.
    fn is_of_format(&self, other: &Self) -> bool {
        let made = |volume: &Self| (volume.formatted, volume.layout.cluster_bytes);
        self.formatted.is_some() && made(self) == made(other)
    }

    /// How many records of files are where the table has them, of a sample of
    /// those.
    fn count_records<R: Read + Seek>(&self, src: &mut R) -> usize {
        /// A table of which a tenth is left has some of them.
        const SAMPLE: u64 = 64;

        let table: u64 = self.mft.iter().map(|extent| extent.len).sum();
        let records = table / self.record_bytes as u64;
        let step = records.saturating_sub(FIRST_FILE).div_ceil(SAMPLE).max(1);
        let step = usize::try_from(step).unwrap_or(usize::MAX);
        let is_there = |number: &u64| {
            let at = self.record_offset(*number);
            let record = at.and_then(|at| self.read_record(src, at, CONTENT));
            record.is_some_and(|record| record.is_at(*number))
        };
        (FIRST_FILE..records).step_by(step).filter(is_there).count()
    }

    /// Bytes of the clusters it has. One of its files is as long as all of them.
    /// When its record is gone, they reach as far as the table does.
    fn measure<R: Read + Seek>(&self, src: &mut R) -> u64 {
        let at = self.record_offset(BAD_CLUSTERS_RECORD);
        let record = at.and_then(|at| self.read_record(src, at, BAD_CLUSTERS_STREAM));
        let clusters = match record.map(|record| record.content) {
            Some(Content::Clusters(stream)) => stream.covers.end,
            _ => 0,
        };
        let table = self.mft.iter().map(|extent| extent.end_saturating());
        let Layout {
            start,
            cluster_bytes,
        } = self.layout;
        let table = table.max().unwrap_or(start).get() - start.get();
        clusters.saturating_mul(cluster_bytes).max(table)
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

    /// When the file that has the record numbered `number` was made. Nothing is
    /// known of it before [`Ntfs::recover_deleted`] has read the table.
    #[must_use]
    pub fn created(&self, number: u64) -> Option<SystemTime> {
        let number = usize::try_from(number).ok()?;
        self.made.get(number).copied().flatten()
    }

    /// Where the records of its table lie, and the copies in the mirror.
    pub fn records(&self) -> impl Iterator<Item = ByteRange> {
        // The mirror has the first four, in whole clusters.
        let cluster_bytes = self.layout.cluster_bytes;
        let mirrored = (4 * self.record_bytes as u64).next_multiple_of(cluster_bytes);
        let mirror = self.layout.cluster_at(self.tables[1]);
        let mirror = mirror.map(|at| ByteRange::new(at, mirrored));
        self.mft.iter().copied().chain(mirror)
    }

    /// Leaves the table to `other` when that has it. A volume that was made
    /// smaller or larger, and one that a format replaced with one of another
    /// size, have left the copy of their boot sector where they ended. It leads
    /// to the table of the volume that is there now.
    pub fn yield_to(&mut self, other: &Self) {
        let first = |volume: &Self| volume.mft.first().map(|extent| extent.start);
        if first(self) == first(other) {
            self.mft.clear();
        }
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

    /// The files that are gone, and what the others have.
    ///
    /// The table marks those that were deleted. A residual volume lost the rest
    /// as well, but for what the system keeps for itself. A file that one of
    /// `deletions` is about, which are what [`Ntfs::change_journal`] returns,
    /// says when it was deleted. Its folder is in the table too, or one of
    /// `folders`, to which those of the table are added. These also name a file
    /// whose record lost its name.
    pub fn recover_deleted<R: Read + Seek>(
        &mut self,
        src: &mut R,
        deletions: &[UsnDeletion],
        folders: &mut Folders<'_>,
        origin: Origin,
    ) -> Files {
        // A record has one file after another, and describes the last of them.
        let of_record: HashMap<u64, &UsnDeletion> = deletions
            .iter()
            .map(|deletion| (deletion.record, deletion))
            .collect();
        let record_bytes = self.record_bytes as u64;
        let mut in_use = Spans::default();
        let (mut deleted, mut lost) = (Vec::new(), Vec::new());
        let mut own = HashMap::new();
        let mut made = Vec::new();
        self.each_file(src, CONTENT, |number, mut record| {
            if let Ok(number) = usize::try_from(number)
                && number < MAX_HELD
            {
                made.resize(number, None);
                made.push(record.timestamps.created);
            }
            // A record can hold the content of its file itself. So of the table
            // only the records of the others are in use.
            if !record.is_deleted {
                let itself = ByteRange::new(ByteOffset::new(record.position), record_bytes);
                in_use.extend([itself]);
                if number != TABLE_RECORD
                    && let Content::Clusters(stream) = &record.content
                {
                    let held = stream.pieces(self.layout, stream.written).into_iter();
                    in_use.extend(held.map(|(_, piece)| piece));
                }
            }
            if record.is_folder && record.is_deleted {
                folders.add(number, record);
                return true;
            } else if record.is_folder {
                let reference = Reference::new(number, record.sequence);
                own.extend(record.into_folder().map(|folder| (reference, folder)));
                return own.len() < MAX_HELD;
            } else if !record.is_of_a_file() {
                return true;
            }
            folders.name(number, &mut record);
            let mut within = record.within();
            if record.is_deleted {
                let deletion = of_record.get(&number);
                let deletion = deletion.filter(|deletion| record.was_deleted_by(deletion));
                let mut file = record.into_deleted_file(self.layout);
                if let Some(deletion) = deletion {
                    file.timestamps.deleted = deletion.timestamp;
                    if file.name.is_none() {
                        file.name = Some(deletion.name.clone());
                        within = Some(Within {
                            folder: deletion.folder,
                            since: file.timestamps.created,
                            until: deletion.timestamp,
                        });
                    }
                }
                deleted.push((file, within));
            } else if origin == Origin::Residual && number >= FIRST_FILE {
                lost.push((record.into_deleted_file(self.layout), within));
            }
            deleted.len() + lost.len() < MAX_FILES
        });
        self.made = made;

        let mut within_its_folder = |(file, within): (DeletedFile, Option<Within>)| DeletedFile {
            folder: within.and_then(|within| folders.path(&own, within)),
            ..file
        };
        let files = Files {
            deleted: deleted.into_iter().map(&mut within_its_folder).collect(),
            lost: lost.into_iter().map(within_its_folder).collect(),
            in_use,
        };
        folders.extend(own);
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
            // Where a later volume has written its own table, its records lie,
            // and those state other numbers.
            if record.base.is_some() || !record.is_at(own) {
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
            let is_journal = record.is_called(JOURNAL_FILE);
            if is_journal && let Content::Clusters(stream) = record.content {
                // Its front is a hole, because Windows trims the oldest events.
                let end = stream.readable(self.layout);
                let pieces = stream.pieces(self.layout, end).into_iter();
                journal = pieces.map(|(_, piece)| piece).collect();
            }
            !is_journal
        });
        let journal = each_once(src, journal);
        usn_deletions(&read_tail(src, &journal))
    }
}

/// Whether a sector, a cluster or a record can have `bytes`, when `most` is the
/// largest.
fn is_unit(bytes: u64, most: u64) -> bool {
    (SECTOR as u64..=most).contains(&bytes) && bytes.is_power_of_two()
}

/// The number that a record with its update sequence at `sequence_at` states for
/// itself; zero when it states none.
fn stated_number(record: &[u8], sequence_at: usize) -> u64 {
    let number = u32_le(record, RECORD_NUMBER_AT).filter(|_| sequence_at > RECORD_NUMBER_AT);
    number.unwrap_or(0).into()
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

/// A file record that is in the table of no volume that is known.
///
/// It says as much of its file as any other. Only the clusters that the content
/// is in mean nothing without the volume, because they count from where that
/// began.
pub struct Orphan {
    record: Record,
    /// Where record zero would lie, were its table in one piece.
    piece: u64,
}

impl Orphan {
    /// Which piece of a table it comes from. The records of one piece were in
    /// one volume, and all of them say the same here.
    #[must_use]
    pub const fn piece(&self) -> u64 {
        self.piece
    }

    /// Whether the table of `volume` has a record of the same file. Then this is
    /// a former copy of that one: Windows moves a table to defragment it, and
    /// keeps what the blocks of a volume held for its snapshots.
    #[must_use]
    pub fn is_copy_in(&self, volume: &Ntfs) -> bool {
        let Record {
            number, timestamps, ..
        } = self.record;
        let created = timestamps.created.filter(|_| number > 0);
        created.is_some() && volume.created(number) == created
    }

    /// Whether its name is that of a picture or a film.
    #[must_use]
    pub fn is_picture(&self) -> bool {
        self.record.is_picture()
    }

    /// The format that its name says, if it is one that this tool finds.
    #[must_use]
    pub fn format(&self) -> Option<Format> {
        let name = self.record.name.as_ref()?;
        Format::of_name(&name.name)
    }

    /// Whether the content is in clusters of the volume, and not in the record
    /// itself.
    #[must_use]
    pub const fn is_in_clusters(&self) -> bool {
        matches!(self.record.content, Content::Clusters(_))
    }

    /// Bytes of the content.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.record.size()
    }

    /// How its volume was laid out if the content begins at `at`. Nothing says
    /// it when the content is not in clusters, or the record does not say how
    /// large these are. A volume has its records in it, so none began behind
    /// this one.
    #[must_use]
    pub fn layout_from(&self, at: ByteOffset) -> Option<Layout> {
        let cluster = self.record.first_cluster()?;
        let layout = Layout::of_cluster(cluster, self.record.cluster_bytes()?, at);
        layout.filter(|layout| layout.start.get() <= self.record.position)
    }

    /// Where the content lies if its volume had this `layout`: nowhere when the
    /// record says that the clusters have another size.
    #[must_use]
    pub fn extents(&self, layout: Layout) -> Vec<ByteRange> {
        let stated = self.record.cluster_bytes();
        if stated.is_some_and(|bytes| bytes != layout.cluster_bytes) {
            return Vec::new();
        }
        self.record.extents(layout)
    }

    /// The file, as one of a volume with this `layout`, in one of `folders`.
    #[must_use]
    pub fn into_deleted_file(self, layout: Layout, folders: &mut Folders<'_>) -> DeletedFile {
        let within = self.record.within();
        DeletedFile {
            folder: within.and_then(|within| folders.path(&HashMap::new(), within)),
            ..self.record.into_deleted_file(layout)
        }
    }

    /// What is left to say of the file when its volume is not known.
    #[must_use]
    pub fn into_lost_file(self) -> LostFile {
        self.record.into_lost_file()
    }
}

/// Redacts the name, as [`DeletedFile`] does.
impl fmt::Debug for Orphan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Orphan")
            .field("position", &self.record.position)
            .field("number", &self.record.number)
            .field("piece", &self.piece)
            .finish_non_exhaustive()
    }
}

/// Reads the file records in `range`, which lies outside of every table, and
/// hands `take` each that describes a file. Those of folders go to `folders`,
/// which name a file whose record lost its name.
///
/// Whether a record is marked deleted makes no difference. It outlives its
/// volume, and what that still had is as lost as what it had deleted. `census`
/// accumulates what the pass saw, those that describe no file included.
pub fn orphans<R: Read + Seek>(
    src: &mut R,
    range: ByteRange,
    census: &mut Census,
    folders: &mut Folders<'_>,
    mut take: impl FnMut(Orphan),
) {
    // As in a table, no more are read as parts than there can be records.
    let mut parts_left = range.len / SECTOR as u64;
    each_record(src, &[range], None, |src, at, raw| {
        if !raw.starts_with(FILE_MAGIC) {
            return true;
        }
        census.seen += 1;
        let record_bytes = raw.len();
        let Some(mut record) = Record::parse(raw, at, CONTENT) else {
            return true;
        };
        census.observe(&record);
        if record.is_folder {
            folders.add(record.number, record);
            return true;
        } else if !record.is_of_a_file() {
            return true;
        }
        let before = |number: u64| number.wrapping_mul(record_bytes as u64);
        let own = record.number;
        folders.name(own, &mut record);
        let piece = at.wrapping_sub(before(own));
        // The rest of its runs is in records that lie as far from this one as
        // their numbers are apart, unless the table went on elsewhere.
        for part in mem::take(&mut record.parts) {
            if part == own {
                continue;
            }
            let at = piece.wrapping_add(before(part));
            let mut raw = Vec::new();
            let goes_on = parts_left > 0
                && read_at(src, at, record_bytes, &mut raw)
                && Record::parse(&mut raw, at, CONTENT)
                    .is_some_and(|other| other.number == part && record.absorb(other, own));
            if !goes_on {
                break;
            }
            parts_left -= 1;
        }
        take(Orphan { record, piece });
        true
    });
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

/// Whether `record` is the first of an `$MFT`, or a copy of that.
///
/// The sweep asks it of every record on the medium. The number that nearly all
/// of them state is enough to say no.
pub(super) fn is_table(record: &[u8]) -> bool {
    let sequence_at = u16_le(record, 4).map_or(0, usize::from);
    let is_first = stated_number(record, sequence_at) == TABLE_RECORD;
    let read = || Record::parse(&mut record.to_vec(), 0, CONTENT);
    is_first && read().is_some_and(|record| record.is_table())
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
    /// Of those, the ones still marked in use: what their volume had when a
    /// format took its place.
    pub in_use: u64,
    /// Valid records holding their content themselves, which needs no volume
    /// geometry to reach.
    pub resident: u64,
    /// Valid records whose run list maps at least one run: what a candidate
    /// geometry can be tested against.
    pub non_resident: u64,
    /// Valid records naming a picture or a film.
    pub image_named: u64,
    /// Runs per run list over [`Census::non_resident`], as 1, 2, 3, 4, 5–8,
    /// 9–16, 17–64, 65 or more.
    #[serde(deserialize_with = "read_buckets")]
    pub runs: [u64; RUN_BUCKETS],
    /// Distinct creation instants among the images no volume claimed.
    pub distinct_instants: u64,
    /// Most of those created within one minute: a batch of files written in one
    /// action shows up here.
    pub largest_minute: u64,
}

/// Buckets of [`Census::runs`].
const RUN_BUCKETS: usize = 8;

/// Seconds the creation instants of one batch may span, for
/// [`Census::largest_minute`]: more than a copy of a folder of photographs takes
/// to create its records, and less than the pause between two such copies.
const BATCH_WINDOW_SECS: i64 = 60;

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
    /// Counts the creation instants of `lost`, the images no volume claimed.
    ///
    /// Both figures are about those as one set, so they are taken once, when
    /// every region has been read.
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
        self.in_use += u64::from(!record.is_deleted);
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
        self.image_named += u64::from(record.is_picture());
    }
}

/// A file an orphaned record still describes, whose content could not be placed
/// because nothing says where its volume began.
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
    /// How many files have had it.
    sequence: u16,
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
    /// Bytes of a cluster, as the bytes allotted to all of the value say.
    cluster_bytes: Option<u64>,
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
    fn readable(&self, layout: Layout) -> u64 {
        let plain = self.plain().saturating_mul(layout.cluster_bytes);
        self.size.min(self.written).min(plain)
    }

    /// Where the value lies on the medium up to `end`, holes left out, each
    /// piece with where it begins in the value.
    fn pieces(&self, layout: Layout, end: u64) -> Vec<(u64, ByteRange)> {
        let mut pieces = Vec::with_capacity(self.runs.len());
        let mut cluster = self.covers.start;
        for run in &self.runs {
            let at = cluster.saturating_mul(layout.cluster_bytes);
            let len = run.clusters.saturating_mul(layout.cluster_bytes);
            let len = len.min(end.saturating_sub(at));
            if len > 0
                && let Some(start) = run.lcn.and_then(|lcn| layout.cluster_at(lcn))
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
        let mut record = Self {
            is_deleted: flags & 0x01 == 0,
            is_folder: flags & 0x02 != 0,
            position,
            number: stated_number(raw, sequence_at),
            sequence: u16_le(raw, 16)?,
            base: (base != 0).then(|| Reference(base).number()),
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
        // Of a value in several records the first says how much all of it has,
        // and only its own clusters.
        if (record.base.is_some() || record.parts.len() > 1)
            && let Content::Clusters(stream) = &mut record.content
        {
            stream.cluster_bytes = None;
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

    /// Whether it is that of the `$MFT`, which is the first in it.
    fn is_table(&self) -> bool {
        self.is_at(TABLE_RECORD) && self.base.is_none() && self.is_called(TABLE_FILE)
    }

    /// Whether it can be the one numbered `number`. Many state no number.
    fn is_at(&self, number: u64) -> bool {
        [0, number].contains(&self.number)
    }

    fn is_called(&self, name: &str) -> bool {
        self.name.as_ref().is_some_and(|held| held.name == name)
    }

    /// The cluster that the content begins in.
    fn first_cluster(&self) -> Option<u64> {
        match &self.content {
            Content::Clusters(stream) => stream.runs.first()?.lcn,
            Content::None | Content::Resident(_) => None,
        }
    }

    /// Bytes of a cluster of its volume, when the record says it.
    fn cluster_bytes(&self) -> Option<u64> {
        match &self.content {
            Content::Clusters(stream) => stream.cluster_bytes,
            Content::None | Content::Resident(_) => None,
        }
    }

    /// Whether the name is that of a picture or a film.
    fn is_picture(&self) -> bool {
        let name = self.name.as_ref();
        name.is_some_and(|name| is_picture(&name.name))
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
    fn extents(&self, layout: Layout) -> Vec<ByteRange> {
        match &self.content {
            Content::None => Vec::new(),
            Content::Resident(pieces) => pieces.clone(),
            Content::Clusters(stream) => {
                let mut content = Pieces::of(stream.size);
                for (at, piece) in stream.pieces(layout, stream.readable(layout)) {
                    content.push(at, piece);
                }
                content.extents
            }
        }
    }

    /// The folder it is in, if it has a name.
    fn within(&self) -> Option<Within> {
        let name = self.name.as_ref()?;
        Some(Within {
            until: name.changed.max(self.changed),
            ..name.within()
        })
    }

    /// The folder it describes, if it has a name.
    fn into_folder(self) -> Option<Folder> {
        let within = self.within().filter(|_| self.base.is_none())?;
        let name = self.name?.name;
        Some(Folder { name, within })
    }

    fn into_deleted_file(self, layout: Layout) -> DeletedFile {
        DeletedFile {
            extents: self.extents(layout),
            size: self.size(),
            name: self.name.map(|name| name.name),
            folder: None,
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
            parts.extend(u64_le(entry, 16).map(|part| Reference(part).number()));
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

/// Which record a file or a folder has. The top 16 bits say how many have had
/// that one, so it tells one of them from the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reference(u64);

impl Reference {
    /// That of the `sequence`th file that has the record with this number.
    #[must_use]
    pub const fn new(number: u64, sequence: u16) -> Self {
        Self(number | (sequence as u64) << 48)
    }

    /// Number of the record.
    #[must_use]
    pub const fn number(self) -> u64 {
        self.0 & 0x0000_FFFF_FFFF_FFFF
    }
}

/// The folder that a file or a folder is in, and the first and the last time at
/// which it is known to have been.
#[derive(Clone, Copy)]
struct Within {
    folder: Reference,
    since: Option<SystemTime>,
    until: Option<SystemTime>,
}

/// A folder of an NTFS volume.
struct Folder {
    name: String,
    within: Within,
}

/// The folders of NTFS volumes and what is in them, as file records and directory
/// indexes describe them.
///
/// A file says which record its folder has, and so does each folder. All volumes
/// give the same references, and a later Windows gives those of an earlier one
/// again. So outside of the table that has the file, a folder counts when no
/// other with its reference was there while the file was.
#[derive(Default)]
pub struct Folders<'a> {
    /// By reference and when they were made, as they were when last known.
    known: BTreeMap<(Reference, Option<SystemTime>), (Option<SystemTime>, Folder)>,
    /// The files that indexes list, by the number of the record and when they
    /// were made.
    listed: BTreeMap<(u64, SystemTime), &'a IndexEntry>,
    /// Those whose entry has lost the number, by when they were made and last
    /// written, and their size.
    unnumbered: BTreeMap<(Option<SystemTime>, Option<SystemTime>, u64), &'a IndexEntry>,
    paths: Paths,
}

/// Prints how many there are: their names are identifying content.
impl fmt::Debug for Folders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Folders")
            .field("known", &self.known.len())
            .field("listed", &self.listed.len())
            .field("unnumbered", &self.unnumbered.len())
            .finish_non_exhaustive()
    }
}

impl<'a> Folders<'a> {
    /// Those that directory indexes name, and the files that these list.
    #[must_use]
    pub fn from_entries(entries: &'a [IndexEntry]) -> Self {
        let mut folders = Self::default();
        for entry in entries {
            let IndexEntry { record, name, .. } = entry;
            let Timestamps {
                created, modified, ..
            } = name.timestamps;
            match (record, created) {
                (Some(record), _) if name.is_folder && !name.is_alias => {
                    let folder = Folder {
                        name: name.name.clone(),
                        within: entry.within(),
                    };
                    folders.extend([(*record, folder)]);
                }
                _ if name.is_folder => {}
                (Some(record), Some(created)) => {
                    list(&mut folders.listed, (record.number(), created), entry);
                }
                (None, _) => {
                    let facts = (created, modified, name.size);
                    list(&mut folders.unnumbered, facts, entry);
                }
                (Some(_), None) => {}
            }
        }
        folders
    }

    /// Names the file of `record`, which is numbered `number`, when that has no
    /// name any more and an index has it.
    ///
    /// A record has one file after another, so the entry has to say the same
    /// creation time.
    fn name(&self, number: u64, record: &mut Record) {
        if record.name.is_none()
            && let Some(created) = record.timestamps.created
        {
            let entry = self.listed.get(&(number, created));
            record.name = entry.map(|entry| entry.name.clone());
        }
    }

    /// The entry of a file with these `times` and this `size` that has lost the
    /// number of its record.
    #[must_use]
    pub fn unnumbered(&self, times: Timestamps, size: u64) -> Option<&'a IndexEntry> {
        let facts = (times.created, times.modified, size);
        self.unnumbered.get(&facts).copied()
    }

    /// Adds the one that `record` describes, which is numbered `number`.
    ///
    /// Windows counts a file when it is deleted, and one driver of Linux not
    /// before another has the record. So a folder that was deleted can have been
    /// the last with this record or the one before that.
    fn add(&mut self, number: u64, record: Record) {
        let (is_deleted, sequence) = (record.is_deleted, record.sequence);
        let Some(folder) = record.into_folder().filter(|_| number > 0) else {
            return;
        };
        if let Some(before) = sequence.checked_sub(1).filter(|_| is_deleted) {
            let same = Folder {
                name: folder.name.clone(),
                ..folder
            };
            self.extend([(Reference::new(number, before), same)]);
        }
        self.extend([(Reference::new(number, sequence), folder)]);
    }

    /// The path of the one that had the file of an index `entry`.
    #[must_use]
    pub fn of(&mut self, entry: &IndexEntry) -> Option<Arc<str>> {
        self.path(&HashMap::new(), entry.within())
    }

    fn extend(&mut self, folders: impl IntoIterator<Item = (Reference, Folder)>) {
        for (reference, folder) in folders {
            let Within { since, until, .. } = folder.within;
            keep(&mut self.known, (reference, since), until, folder);
        }
    }

    /// The path of the folder that a file is `within`. Those in `own` are in the
    /// table that has the file.
    fn path(&mut self, own: &HashMap<Reference, Folder>, within: Within) -> Option<Arc<str>> {
        /// Most folders with one reference that are looked at. A medium has had
        /// fewer volumes (`A-BOUNDED-ALLOC`).
        const MAX_ALIKE: usize = 64;

        let elsewhere = |within: &Within| {
            let Within {
                folder,
                since,
                until,
            } = *within;
            let alike = self.known.range((folder, None)..=(folder, until));
            let there = alike
                .take(MAX_ALIKE)
                .filter(|(_, (last, _))| *last >= since);
            let mut there = there.map(|(_, (_, folder))| folder);
            let is_same = |one: &Folder, other: &Folder| {
                (&one.name, one.within.folder) == (&other.name, other.within.folder)
            };
            let first = there.next()?;
            there.all(|other| is_same(first, other)).then_some(first)
        };
        self.paths.of(&within, |within| {
            if within.folder.number() == ROOT_RECORD {
                return Some(("", *within));
            }
            let folder = own.get(&within.folder).or_else(|| elsewhere(within))?;
            Some((folder.name.as_str(), folder.within))
        })
    }
}

/// Keeps `entry` for `key`, unless what is there names the file better.
fn list<'a, K: Ord>(listed: &mut BTreeMap<K, &'a IndexEntry>, key: K, entry: &'a IndexEntry) {
    let held = listed.entry(key).or_insert(entry);
    if held.name.rank() < entry.name.rank() {
        *held = entry;
    }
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
        let allotted = u64_le(self.0, 40)?;
        let cluster_bytes = allotted.checked_div(end).filter(|bytes| {
            first == 0 && bytes * end == allotted && is_unit(*bytes, MAX_CLUSTER_BYTES)
        });
        Some(Stream {
            runs,
            covers: first..end,
            size: u64_le(self.0, 48)?,
            written: u64_le(self.0, 56)?,
            unit: unit.filter(|_| self.0[12] != 0),
            cluster_bytes,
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
    /// Whether it is that of a folder.
    pub is_folder: bool,
    /// The folder it is in.
    pub folder: Reference,
    /// Times of the file, as they were when this was written.
    pub timestamps: Timestamps,
    /// When the file's record had last changed, which a new name makes it do.
    pub changed: Option<SystemTime>,
    /// Bytes of the file, as many as there were.
    pub size: u64,
}

impl fmt::Debug for FileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileName")
            .field("name", &"<redacted>")
            .field("is_alias", &self.is_alias)
            .field("is_folder", &self.is_folder)
            .field("folder", &self.folder)
            .field("timestamps", &self.timestamps)
            .field("changed", &self.changed)
            .field("size", &self.size)
            .finish()
    }
}

impl FileName {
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
            is_folder: u32_le(value, 56)? & ATTRIBUTE_FOLDER != 0,
            folder: Reference(u64_le(value, 0)?),
            timestamps: times(value, 8),
            changed: u64_le(value, 24).and_then(filetime),
            size: u64_le(value, 48)?,
        })
    }

    /// Of several names that a file had, the greatest is the one to call it by:
    /// no alias, and of the others the last that it got.
    fn rank(&self) -> (bool, Option<SystemTime>, &str) {
        (!self.is_alias, self.changed, &self.name)
    }

    /// The folder it is in, as far as it says itself.
    const fn within(&self) -> Within {
        Within {
            folder: self.folder,
            since: self.timestamps.created,
            until: self.changed,
        }
    }
}

/// An entry of a directory index, one that was removed included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    /// Where it lies on the medium.
    pub at: ByteOffset,
    /// The record of what it names, unless something was written over that.
    pub record: Option<Reference>,
    /// The name, and what the index knows of what has it.
    pub name: FileName,
    /// The last time at which its folder is known to have had it.
    pub until: Option<SystemTime>,
}

impl IndexEntry {
    /// Bytes of an entry before the name.
    const HEADER_BYTES: usize = 16;

    const fn within(&self) -> Within {
        Within {
            until: self.until,
            ..self.name.within()
        }
    }

    /// The entry that `raw` begins with, which lies at `at`, and its length;
    /// `None` when its lengths do not agree with the name.
    fn parse(raw: &[u8], at: ByteOffset) -> Option<(Self, usize)> {
        let (len, key_len): (usize, usize) = (u16_le(raw, 8)?.into(), u16_le(raw, 10)?.into());
        let key = raw.get(Self::HEADER_BYTES..len)?.get(..key_len)?;
        // What follows the name fills eight bytes up, and may give the place of
        // a further buffer in eight more.
        let fits = key_len == 66 + 2 * usize::from(*key.get(64)?)
            && len - key_len < Self::HEADER_BYTES + 16;
        let name = FileName::parse(key).filter(|_| fits)?;
        let entry = Self {
            at,
            record: Some(Reference(u64_le(raw, 0)?)),
            until: name.changed,
            name,
        };
        Some((entry, len))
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

/// Every entry of the directory index buffer that `raw` begins with and that
/// lies at `at`, those that were removed included.
///
/// An entry is removed by moving the ones behind it over it. So the last ones
/// stay as they were past the new end, whose mark took the header of the first
/// of them, and a name is looked for wherever one could begin.
///
/// What is left of older entries can read as a name that no file had. One is
/// only a file's when its creation time is the file's own too.
#[must_use]
pub fn index_entries(raw: &[u8], at: ByteOffset) -> Vec<IndexEntry> {
    let len = verify_fixups(raw).map_or(0, |(_, sectors)| sectors * SECTOR);
    let mut buf = raw.get(..len).unwrap_or_default().to_vec();
    if !is_index(raw) || len > INDEX_BUFFER_BYTES || apply_fixups(&mut buf).is_none() {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut from = 0;
    while let Some(rest) = buf.get(from..).filter(|rest| !rest.is_empty()) {
        let at = ByteOffset::new(at.get().saturating_add(from as u64));
        let mut step = ENTRY_ALIGNMENT;
        if let Some((entry, len)) = IndexEntry::parse(rest, at) {
            entries.push(entry);
            step = len.max(step);
        } else if let Some(name) = FileName::parse(rest)
            && name.timestamps.created.is_some()
        {
            entries.push(IndexEntry {
                at,
                record: None,
                until: name.changed,
                name,
            });
        }
        from += step;
    }

    // All that the list still has was there when the buffer was last written,
    // which was after the last change of any of them.
    let len = u32_le(&buf, INDEX_LIST_AT + 4).map_or(0, u64::from);
    let end = at.get().saturating_add(INDEX_LIST_AT as u64 + len);
    let listed = entries.partition_point(|entry| entry.at.get() < end);
    let last = entries[..listed].iter().map(|entry| entry.until).max();
    for entry in &mut entries[..listed] {
        entry.until = last.flatten();
    }
    entries
}

/// A deletion the change journal recorded.
#[derive(Clone, PartialEq, Eq)]
pub struct UsnDeletion {
    /// Name of the file.
    pub name: String,
    /// The folder it was in.
    pub folder: Reference,
    /// Number of the file's record.
    pub record: u64,
    /// When it was deleted.
    pub timestamp: Option<SystemTime>,
}

impl fmt::Debug for UsnDeletion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsnDeletion")
            .field("name", &"<redacted>")
            .field("folder", &self.folder)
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
            folder: Reference(u64_le(entry, 16)?),
            record: Reference(u64_le(entry, 8)?).number(),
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
