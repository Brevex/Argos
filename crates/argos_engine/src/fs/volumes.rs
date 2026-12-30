//! Where the volumes are: partition tables, and what earlier formats left.
//!
//! [`partitions`] lists where the medium says that it holds something now. A
//! quick format overwrites a small region and nothing else, so the anchors of
//! the filesystem before it survive elsewhere. [`scan_window`] looks for them at
//! every sector and judges each by **internal consistency**, never by position.
//! The reader of its filesystem then says which volume an anchor belongs to, if
//! any.
//!
//! Partition tables from the UEFI specification, chapter 5, which describes the
//! older MBR as well. Logical partitions as Linux reads them
//! (`block/partitions/msdos.c`), since no standard describes those.

use std::io::{Read, Seek};

use super::btrfs::TreeBlock;
use super::ext4::Ext4;
use super::fat::{self, Fat};
use super::ntfs::{self, IndexEntry, Ntfs};
use super::{FsKind, SECTOR, apfs, append, btrfs, is_picture, read_at, u32_le, u64_le};
use crate::finding::{ByteOffset, ByteRange, push_coalescing, sort_and_coalesce};

/// Most entries a GPT may state, and the largest each may be. The specification
/// has 128 entries of 128 bytes and lets both grow (`A-BOUNDED-ALLOC`).
const MAX_GPT_ENTRIES: usize = 1024;
const MAX_GPT_ENTRY_BYTES: usize = 512;

/// Most logical partitions followed, which is where Linux stops as well. Each
/// leads to the next, and a crafted one could lead back.
const MAX_LOGICAL: usize = 100;

/// The places of a medium of `len` bytes that can hold a volume of today.
///
/// These are the partitions of its GPT when its MBR says there is one, else
/// those that the MBR lists and the logical ones in an extended partition. A
/// medium that lists none is one place itself, as a card and the image of a
/// partition are. The boot sector of a volume ends like an MBR, and has code
/// where that has its table.
///
/// When the GPT header after the MBR fails its checks, the copy in the last
/// sector is read instead.
pub fn partitions<R: Read + Seek>(src: &mut R, len: u64) -> Vec<ByteRange> {
    /// Type of the one entry that covers a disk with a GPT.
    const PROTECTIVE: u8 = 0xEE;

    let start = ByteOffset::new(0);
    let mut mbr = Vec::new();
    let has_table = read_at(src, 0, SECTOR, &mut mbr) && anchor_at(&mbr, start).is_none();
    let entries = if has_table {
        mbr_entries(&mbr)
    } else {
        Vec::new()
    };
    let mut partitions: Vec<ByteRange> = if entries.iter().any(|entry| entry.kind == PROTECTIVE) {
        let headers = [SECTOR as u64, len.saturating_sub(SECTOR as u64)];
        let table = headers.into_iter().find_map(|at| read_gpt(src, at, len));
        table.unwrap_or_default()
    } else {
        let extended = entries.iter().find(|entry| entry.is_extended());
        let logical = extended.map(|entry| logical_partitions(src, entry.first));
        let primary = entries.iter().filter_map(|entry| entry.partition(0));
        primary.chain(logical.unwrap_or_default()).collect()
    };
    if partitions.is_empty() {
        partitions.push(ByteRange::new(start, len));
    }
    partitions
}

/// The anchors that lie where a volume that begins at `start` has its first one.
///
/// They say what is there today, also to a sweep of another part of the medium.
pub fn first_anchors<R: Read + Seek>(src: &mut R, start: ByteOffset) -> Vec<Anchor> {
    let offsets = [FsKind::Ntfs, FsKind::Ext4, FsKind::Btrfs].map(FsKind::anchor_offset);
    let mut raw = Vec::new();
    let anchors = offsets.into_iter().filter_map(|offset| {
        let at = start.checked_add(offset)?;
        raw.clear();
        append(src, at.get(), WINDOW_OVERLAP_BYTES as u64, &mut raw);
        anchor_at(&raw, at)
    });
    anchors.collect()
}

/// An entry of an MBR, or of a table like it. It counts in sectors.
struct MbrEntry {
    kind: u8,
    first: u64,
    count: u64,
}

impl MbrEntry {
    /// Whether it is no partition, but the space of the logical ones: as DOS
    /// wrote it, as Windows does, and as Linux did.
    const fn is_extended(&self) -> bool {
        matches!(self.kind, 0x05 | 0x0F | 0x85)
    }

    /// The partition, unless this is the extended one. `table` is the sector
    /// that the entry counts from.
    fn partition(&self, table: u64) -> Option<ByteRange> {
        sectors(table + self.first, self.count).filter(|_| !self.is_extended())
    }
}

/// The entries in use of the table that `sector` ends with, if it has one.
fn mbr_entries(sector: &[u8]) -> Vec<MbrEntry> {
    if !sector.ends_with(&[0x55, 0xAA]) {
        return Vec::new();
    }
    let (entries, _) = sector.get(446..510).unwrap_or_default().as_chunks::<16>();
    let entries = entries.iter().filter_map(|entry| {
        Some(MbrEntry {
            kind: entry[4],
            first: u32_le(entry, 8)?.into(),
            count: u32_le(entry, 12)?.into(),
        })
    });
    entries.filter(|entry| entry.kind != 0).collect()
}

/// The logical partitions in the extended one that begins at sector `first`.
///
/// Each has a table before it, which says how far behind that it begins, and
/// where in the extended partition the next table is.
fn logical_partitions<R: Read + Seek>(src: &mut R, first: u64) -> Vec<ByteRange> {
    let mut partitions = Vec::new();
    let mut table = Vec::new();
    let mut next = Some(first);
    for _ in 0..MAX_LOGICAL {
        let Some(at) = next else { break };
        if !read_at(src, at * SECTOR as u64, SECTOR, &mut table) {
            break;
        }
        let entries = mbr_entries(&table);
        partitions.extend(entries.iter().filter_map(|entry| entry.partition(at)));
        let link = entries.iter().find(|entry| entry.is_extended());
        next = link.map(|link| first + link.first);
    }
    partitions
}

/// The partitions of the GPT whose header lies at `at`. `None` when a checksum
/// or a bound of the header, or the checksum of its entries, does not hold.
fn read_gpt<R: Read + Seek>(src: &mut R, at: u64, len: u64) -> Option<Vec<ByteRange>> {
    let mut raw = Vec::new();
    if !read_at(src, at, SECTOR, &mut raw) {
        return None;
    }
    let array = EntryArray::parse(&raw)?;
    let fits = array.start.saturating_add(array.len as u64) <= len;
    if !fits
        || !read_at(src, array.start, array.len, &mut raw)
        || crc32fast::hash(&raw) != array.crc
    {
        return None;
    }
    let entries = raw.chunks_exact(array.entry_bytes);
    Some(entries.filter_map(gpt_partition).collect())
}

/// Where a GPT header says its entries lie.
struct EntryArray {
    start: u64,
    len: usize,
    entry_bytes: usize,
    crc: u32,
}

impl EntryArray {
    fn parse(header: &[u8]) -> Option<Self> {
        let size = u32_le(header, 12)? as usize;
        if !header.starts_with(b"EFI PART") || !(92..=SECTOR).contains(&size) {
            return None;
        }
        // The header is summed with its own checksum as zero.
        let mut crc = crc32fast::Hasher::new();
        crc.update(header.get(..16)?);
        crc.update(&[0; 4]);
        crc.update(header.get(20..size)?);
        if crc.finalize() != u32_le(header, 16)? {
            return None;
        }
        let entries = u32_le(header, 80)? as usize;
        let entry_bytes = u32_le(header, 84)? as usize;
        if entries > MAX_GPT_ENTRIES
            || !(128..=MAX_GPT_ENTRY_BYTES).contains(&entry_bytes)
            || !entry_bytes.is_power_of_two()
        {
            return None;
        }
        Some(Self {
            start: u64_le(header, 72)?.checked_mul(SECTOR as u64)?,
            len: entries * entry_bytes,
            entry_bytes,
            crc: u32_le(header, 88)?,
        })
    }
}

/// The partition in one GPT entry. A type of all zeros marks an unused one.
fn gpt_partition(entry: &[u8]) -> Option<ByteRange> {
    if entry.get(..16)? == [0; 16] {
        return None;
    }
    let (first, last) = (u64_le(entry, 32)?, u64_le(entry, 40)?);
    sectors(first, last.checked_sub(first)?.checked_add(1)?)
}

/// The bytes of `count` sectors from `first` on, unless there are none or no
/// offset reaches them.
fn sectors(first: u64, count: u64) -> Option<ByteRange> {
    let start = first.checked_mul(SECTOR as u64)?;
    let len = count.checked_mul(SECTOR as u64)?;
    (len > 0).then(|| ByteRange::new(ByteOffset::new(start), len))
}

/// How much consecutive windows given to [`scan_window`] must share.
///
/// Nothing that is looked for is larger: a superblock, an index buffer and a
/// block of an APFS tree have 4 KiB. So what straddles the end of a window is
/// whole in the next.
pub const WINDOW_OVERLAP_BYTES: usize = 4096;

/// Most that each list of a [`Sweep`] keeps, in the order it has them.
///
/// A disk has a handful of anchors and tables, and a crafted one has one in
/// every sector (`A-BOUNDED-ALLOC`). The others are for a disk of terabytes:
/// the indexes of each Windows on it name a hundred thousand pictures and
/// folders, and each table that another format wrote over is in tens of
/// thousands of pieces. Full lists take some 130 MiB in every worker.
const MAX_ANCHORS: usize = 4096;
const MAX_RECORDS: usize = 1 << 18;
const MAX_TABLES: usize = 4096;
const MAX_ENTRIES: usize = 1 << 19;
const MAX_FOLDERS: usize = 1 << 18;
const MAX_OBJECTS: usize = 1 << 20;
const MAX_BLOCKS: usize = 1 << 19;

/// What reads as the boot sector or a superblock of a volume, or as a copy of
/// one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Anchor {
    /// Where it lies on the medium.
    pub at: ByteOffset,
    /// Which filesystem writes it.
    pub kind: FsKind,
}

/// What a sweep of the surface found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sweep {
    /// Anchors of volumes, current and residual.
    pub anchors: Vec<Anchor>,
    /// Regions of NTFS file records, for [`ntfs::orphans`].
    pub ntfs_records: Vec<ByteRange>,
    /// Those of them that are the first of an `$MFT` or a copy of it, for
    /// [`Ntfs::from_tables`].
    pub ntfs_tables: Vec<ByteOffset>,
    /// What the directory indexes of NTFS name that is a picture or a folder,
    /// also where a directory no longer lists it.
    pub ntfs_entries: Vec<IndexEntry>,
    /// Sectors of FAT and exFAT folders, for [`Fat::recover_deleted`].
    pub fat_folders: Vec<ByteRange>,
    /// Blocks of APFS trees and of what else a container keeps about itself but
    /// for its superblocks, of today and former ones, for
    /// [`apfs::Apfs::recover_deleted`].
    pub apfs_objects: Vec<ByteRange>,
    /// Blocks of btrfs trees, of today and former ones, for the readers in
    /// [`btrfs::Btrfs`].
    pub btrfs_blocks: Vec<TreeBlock>,
}

impl Sweep {
    /// Adds what other windows held. [`Sweep::normalize`] follows the last one.
    pub fn merge(&mut self, other: Self) {
        self.anchors.extend(other.anchors);
        self.ntfs_records.extend(other.ntfs_records);
        self.ntfs_tables.extend(other.ntfs_tables);
        self.ntfs_entries.extend(other.ntfs_entries);
        self.fat_folders.extend(other.fat_folders);
        self.apfs_objects.extend(other.apfs_objects);
        self.btrfs_blocks.extend(other.btrfs_blocks);
    }

    /// Orders every list, so that windows scanned in any order give one result,
    /// drops what two windows both saw, and joins the regions that touch.
    pub fn normalize(&mut self) {
        self.anchors.sort_unstable();
        self.anchors.dedup();
        self.ntfs_tables.sort_unstable();
        self.ntfs_tables.dedup();
        self.ntfs_entries.sort_unstable_by_key(|entry| entry.at);
        self.ntfs_entries.dedup_by_key(|entry| entry.at);
        self.btrfs_blocks.sort_unstable();
        self.btrfs_blocks.dedup();
        for regions in [
            &mut self.ntfs_records,
            &mut self.fat_folders,
            &mut self.apfs_objects,
        ] {
            sort_and_coalesce(regions);
        }
    }
}

/// Looks at every sector of `window` for what file systems write, and adds it to
/// `out`.
///
/// `start` is where the window begins on the medium. Consecutive windows must
/// share [`WINDOW_OVERLAP_BYTES`].
///
/// Returns whether `out` had room for all of it. A list that has none goes
/// without the rest of its kind, and the others go on.
pub fn scan_window(window: &[u8], start: ByteOffset, out: &mut Sweep) -> bool {
    for end in (SECTOR..=window.len()).step_by(SECTOR) {
        let sector = end - SECTOR;
        let raw = &window[sector..];
        let at = start.get().saturating_add(sector as u64);
        let place = ByteOffset::new(at);
        if let Some(anchor) = anchor_at(raw, place) {
            if anchor.kind != FsKind::Ext4 || !Ext4::is_journal_copy(raw, place) {
                out.anchors.push(anchor);
            }
        } else if let Some(len) = ntfs::record_len(raw) {
            push_coalescing(&mut out.ntfs_records, at, len as u64);
            if ntfs::is_table(&raw[..len]) {
                out.ntfs_tables.push(place);
            }
        } else if ntfs::is_index(raw) {
            let entries = ntfs::index_entries(raw, place).into_iter();
            let entries =
                entries.filter(|IndexEntry { name, .. }| name.is_folder || is_picture(&name.name));
            out.ntfs_entries.extend(entries);
        } else if let Some(block) = TreeBlock::parse(raw, place) {
            out.btrfs_blocks.push(block);
        } else if apfs::is_object(raw) {
            push_coalescing(&mut out.apfs_objects, at, apfs::BLOCK_BYTES);
        } else if fat::is_folder(raw) {
            push_coalescing(&mut out.fat_folders, at, SECTOR as u64);
        }
    }
    [
        cut(&mut out.anchors, MAX_ANCHORS),
        cut(&mut out.ntfs_records, MAX_RECORDS),
        cut(&mut out.ntfs_tables, MAX_TABLES),
        cut(&mut out.ntfs_entries, MAX_ENTRIES),
        cut(&mut out.fat_folders, MAX_FOLDERS),
        cut(&mut out.apfs_objects, MAX_OBJECTS),
        cut(&mut out.btrfs_blocks, MAX_BLOCKS),
    ]
    .iter()
    .all(|fits| *fits)
}

/// Leaves no more than `most` in `list`, and returns whether it had no more.
fn cut<T>(list: &mut Vec<T>, most: usize) -> bool {
    let fits = list.len() <= most;
    list.truncate(most);
    fits
}

/// The anchor that `raw`, which lies at `at`, begins with.
///
/// Every reader tests its signature first, because this runs at each sector of
/// the medium.
fn anchor_at(raw: &[u8], at: ByteOffset) -> Option<Anchor> {
    let kind = if Ntfs::from_boot_sector(raw, at).is_some() {
        FsKind::Ntfs
    } else if let Some(fs) = Fat::from_boot_sector(raw, at) {
        fs.kind
    } else if Ext4::from_superblock(raw, at).is_some() {
        FsKind::Ext4
    } else if apfs::is_superblock(raw) {
        FsKind::Apfs
    } else if btrfs::is_superblock(raw) {
        FsKind::Btrfs
    } else {
        return None;
    };
    Some(Anchor { at, kind })
}
