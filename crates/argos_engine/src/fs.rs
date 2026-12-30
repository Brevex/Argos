//! Partition tables, filesystem metadata and what earlier filesystems left.
//!
//! This file finds where the filesystems are, the current ones and those a
//! later format only partly overwrote. The modules named after a filesystem
//! ([`ntfs`], [`ext4`], [`fat`], [`apfs`], [`btrfs`]) recover its deleted
//! files: names, times and where the content lay.
//!
//! What none of this can do: content overwritten by later writes is gone,
//! `TRIM`med SSD blocks read as zeros, and a file whose metadata is gone too is
//! only reachable by carving.
//!
//! Every byte parsed here is untrusted. The checked reads in this file return
//! `Option`, so a field that runs off the end of a buffer fails the parse of
//! its own structure and nothing else (`A-UNTRUSTED-ONDISK`, `A-PARSER-SAFE`).
//! A sector that does not read is no different from a damaged one: what it held
//! is missing, and nothing more. The sweep of the surface lists it in the
//! manifest.
//!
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

use std::collections::HashSet;
use std::collections::btree_map::{BTreeMap, Entry};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{iter, mem};

use serde::{Deserialize, Serialize};

use self::btrfs::TreeBlock;
use self::ext4::Ext4;
use self::fat::Fat;
use self::ntfs::{IndexEntry, Ntfs};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Spans, Timestamps, debug_redacting, display_as_serialized,
    push_coalescing, read_up_to, sort_and_coalesce, unix,
};

pub mod apfs;
pub mod btrfs;
pub mod ext4;
pub mod fat;
pub mod ntfs;

/// Filesystem family a volume belongs to.
///
/// [`FsKind::Ext4`] covers ext2 and ext3 as well; [`FsKind::Apfs`] is the
/// container, not a volume inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FsKind {
    Ntfs,
    Ext4,
    Fat12,
    Fat16,
    Fat32,
    ExFat,
    Apfs,
    Btrfs,
}

impl FsKind {
    /// Bytes from the beginning of a volume to its first anchor, the one that
    /// formatting always writes.
    pub(crate) const fn header_offset(self) -> u64 {
        match self {
            Self::Ext4 => ext4::SUPERBLOCK_OFFSET,
            Self::Btrfs => btrfs::MIRROR_OFFSETS[0],
            Self::Ntfs | Self::Fat12 | Self::Fat16 | Self::Fat32 | Self::ExFat | Self::Apfs => 0,
        }
    }
}

/// Whether a volume is one of today.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// The last that was written where a partition begins.
    Current,
    /// Left behind by an earlier format, and found by reading the surface. It
    /// has lost every file it had.
    Residual,
}

display_as_serialized!(FsKind, Origin);

/// A located filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Volume {
    /// Filesystem family.
    pub kind: FsKind,
    /// Whether the volume is current or residue of an earlier format.
    pub origin: Origin,
    /// Bytes of the medium the volume covers.
    #[serde(flatten)]
    pub range: ByteRange,
    /// Bytes in the unit this filesystem allocates in: cluster or block. Zero
    /// when the volume does not state a usable one.
    ///
    /// The fragments of a file begin and end where such a unit does, so a
    /// search for them need not look elsewhere.
    pub allocation_bytes: u64,
    /// Bytes from the volume's start to its first unit. Only FAT and exFAT have
    /// any: they count clusters from behind their tables.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub allocation_offset: u64,
    /// When it was formatted, when it says so. NTFS, ext4 and btrfs do.
    #[serde(
        rename = "formatted_unix",
        with = "unix",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub formatted: Option<SystemTime>,
}

/// Whether the units of a volume are counted from its start, which a manifest
/// does not mention.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the signature serde calls"
)]
const fn is_zero(allocation_offset: &u64) -> bool {
    *allocation_offset == 0
}

impl Volume {
    /// Where its clusters lie.
    #[must_use]
    pub fn layout(&self) -> Layout {
        let start = self.range.start.get();
        Layout {
            start: ByteOffset::new(start.saturating_add(self.allocation_offset)),
            cluster_bytes: self.allocation_bytes,
        }
    }

    /// A volume that is not known to be the one of today where it lies.
    pub(crate) fn residual(
        kind: FsKind,
        start: ByteOffset,
        bytes: u64,
        allocation_bytes: u64,
    ) -> Self {
        Self {
            kind,
            origin: Origin::Residual,
            range: ByteRange::new(start, bytes),
            allocation_bytes,
            allocation_offset: 0,
            formatted: None,
        }
    }
}

/// Where the first cluster of a volume lies and how large they are. A file says
/// which clusters it has, and this says where on the medium they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Layout {
    /// Where the first cluster begins on the medium.
    pub start: ByteOffset,
    /// Bytes of a cluster.
    pub cluster_bytes: u64,
}

impl Layout {
    /// That of the volume with clusters of `cluster_bytes` in which the one that
    /// has `index` others in front of it lies at `at`.
    fn with_cluster_at(index: u64, cluster_bytes: u64, at: ByteOffset) -> Option<Self> {
        let before = index.checked_mul(cluster_bytes)?;
        Some(Self {
            start: ByteOffset::new(at.get().checked_sub(before)?),
            cluster_bytes,
        })
    }

    /// Where the cluster begins that has `index` others in front of it.
    fn offset_of(self, index: u64) -> Option<ByteOffset> {
        self.start
            .checked_add(index.checked_mul(self.cluster_bytes)?)
    }
}

/// What the metadata of a volume says about its files.
///
/// A residual volume is read as it was when a later format took its place.
#[derive(Debug, Default)]
pub struct Files {
    /// Those that were deleted.
    pub deleted: Vec<KnownFile>,
    /// Those that the volume has. A residual one lost them with that format.
    pub existing: Vec<KnownFile>,
    /// Bytes of the medium that the files have which are not deleted. Where a
    /// deleted one lay, one of these can have written since.
    pub in_use: Spans,
}

/// A file as filesystem metadata describes it, whether or not it is still there.
///
/// `Debug` redacts the name and the folder: names read off a medium are
/// identifying content (`A-NO-CONTENT-IN-LOGS`).
#[derive(Clone, PartialEq, Eq)]
pub struct KnownFile {
    /// File name, when one survived.
    pub name: Option<String>,
    /// The folder it was in, when that is known: a path from the root of its
    /// volume, or without a slash in front from the first folder that is known.
    pub folder: Option<Arc<str>>,
    /// Timestamps the metadata carries.
    pub timestamps: Timestamps,
    /// File size in bytes the metadata claims.
    pub size: u64,
    /// Content extents, absolute in the medium, in file order. Empty when nothing
    /// says where it lies.
    pub extents: Vec<ByteRange>,
    /// Evidence tier of this recovery.
    pub confidence: Confidence,
    /// The filesystem object the metadata came from: where its MFT record lay,
    /// its inode number or its first cluster (A-PROVENANCE).
    pub source_object: Option<u64>,
}

debug_redacting!(KnownFile {
    timestamps, size, extents, confidence, source_object
} hides { name, folder });

/// Most entries a GPT may state, and the largest each may be. The specification
/// has 128 entries of 128 bytes and lets both grow (`A-BOUNDED-ALLOC`).
const MAX_GPT_ENTRIES: usize = 1024;
const MAX_GPT_ENTRY_BYTES: usize = 512;

/// Most logical partitions followed, which is where Linux stops as well. Each
/// leads to the next, and a crafted one could lead back.
const MAX_LOGICAL_PARTITIONS: usize = 100;

/// The places of a medium of `medium_len` bytes that can hold a volume of today.
///
/// A medium that lists none is one place itself, as a card and the image of a
/// partition are.
pub fn partitions<R: Read + Seek>(src: &mut R, medium_len: u64) -> Vec<ByteRange> {
    let mut partitions = listed_partitions(src, medium_len);
    if partitions.is_empty() {
        partitions.push(ByteRange::from(0..medium_len));
    }
    partitions
}

/// The partitions of the GPT when the MBR says there is one, else those that
/// the MBR lists and the logical ones in an extended partition. The boot sector
/// of a volume ends like an MBR, and has code where that has its table.
///
/// When the GPT header after the MBR fails its checks, the copy in the last
/// sector is read instead.
fn listed_partitions<R: Read + Seek>(src: &mut R, medium_len: u64) -> Vec<ByteRange> {
    const GPT_PROTECTIVE: u8 = 0xEE;

    let mbr = read_exact_at(src, 0, SECTOR);
    let Some(mbr) = mbr.filter(|mbr| identify_header(mbr, ByteOffset::new(0)).is_none()) else {
        return Vec::new();
    };
    let entries = mbr_entries(&mbr);
    if entries
        .iter()
        .any(|entry| entry.partition_type == GPT_PROTECTIVE)
    {
        let headers = [SECTOR as u64, medium_len.saturating_sub(SECTOR as u64)];
        let partitions = headers
            .into_iter()
            .find_map(|at| gpt_partitions(src, at, medium_len));
        return partitions.unwrap_or_default();
    }
    let mut partitions: Vec<ByteRange> = entries
        .iter()
        .filter_map(|entry| entry.partition(0))
        .collect();
    if let Some(extended) = entries.iter().find(|entry| entry.is_extended()) {
        partitions.extend(logical_partitions(src, extended.first_sector));
    }
    partitions
}

/// The headers that lie where a volume that begins at `start` has its first one.
///
/// They say what is there today, also to a sweep of another part of the medium.
pub fn primary_headers<R: Read + Seek>(src: &mut R, start: ByteOffset) -> Vec<VolumeHeader> {
    let kinds = [FsKind::Ntfs, FsKind::Ext4, FsKind::Btrfs].into_iter();
    let headers = kinds.filter_map(|kind| {
        let at = start.checked_add(kind.header_offset())?;
        let raw = read_zero_filled(src, at.get(), WINDOW_OVERLAP_BYTES as u64);
        identify_header(&raw, at)
    });
    headers.collect()
}

/// An entry of an MBR, or of a table like it. It counts in sectors.
struct MbrEntry {
    partition_type: u8,
    first_sector: u64,
    sector_count: u64,
}

impl MbrEntry {
    /// Whether it is no partition, but the space of the logical ones: as DOS
    /// wrote it, as Windows does, and as Linux did.
    const fn is_extended(&self) -> bool {
        matches!(self.partition_type, 0x05 | 0x0F | 0x85)
    }

    /// The partition, unless this is the extended one. `table_sector` is what
    /// the entry counts from.
    fn partition(&self, table_sector: u64) -> Option<ByteRange> {
        let sectors = sector_range(table_sector + self.first_sector, self.sector_count);
        sectors.filter(|_| !self.is_extended())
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
            partition_type: entry[4],
            first_sector: u32_le(entry, 8)?.into(),
            sector_count: u32_le(entry, 12)?.into(),
        })
    });
    entries.filter(|entry| entry.partition_type != 0).collect()
}

/// The logical partitions in the extended one that begins at `extended_start`.
///
/// Each has a table before it, which says how far behind that it begins, and
/// where in the extended partition the next table is.
fn logical_partitions<R: Read + Seek>(src: &mut R, extended_start: u64) -> Vec<ByteRange> {
    let mut partitions = Vec::new();
    let mut table_sector = extended_start;
    for _ in 0..MAX_LOGICAL_PARTITIONS {
        let Some(sector) = read_exact_at(src, table_sector * SECTOR as u64, SECTOR) else {
            break;
        };
        let entries = mbr_entries(&sector);
        partitions.extend(
            entries
                .iter()
                .filter_map(|entry| entry.partition(table_sector)),
        );
        let Some(next) = entries.iter().find(|entry| entry.is_extended()) else {
            break;
        };
        table_sector = extended_start + next.first_sector;
    }
    partitions
}

/// The partitions of the GPT whose header lies at `at`. `None` when a checksum
/// or a bound of the header, or the checksum of its entries, does not hold.
fn gpt_partitions<R: Read + Seek>(src: &mut R, at: u64, medium_len: u64) -> Option<Vec<ByteRange>> {
    let array = GptEntryArray::from_header(&read_exact_at(src, at, SECTOR)?)?;
    if array.start.saturating_add(array.len as u64) > medium_len {
        return None;
    }
    let entries = read_exact_at(src, array.start, array.len)?;
    if crc32fast::hash(&entries) != array.crc {
        return None;
    }
    let entries = entries.chunks_exact(array.entry_bytes);
    Some(entries.filter_map(gpt_partition).collect())
}

/// Where a GPT header says its entries lie.
struct GptEntryArray {
    start: u64,
    len: usize,
    entry_bytes: usize,
    crc: u32,
}

impl GptEntryArray {
    fn from_header(header: &[u8]) -> Option<Self> {
        let header_bytes = u32_le(header, 12)? as usize;
        if !header.starts_with(b"EFI PART") || !(92..=SECTOR).contains(&header_bytes) {
            return None;
        }
        // The header is summed with its own checksum as zero.
        let mut crc = crc32fast::Hasher::new();
        crc.update(header.get(..16)?);
        crc.update(&[0; 4]);
        crc.update(header.get(20..header_bytes)?);
        if crc.finalize() != u32_le(header, 16)? {
            return None;
        }
        let entry_count = u32_le(header, 80)? as usize;
        let entry_bytes = u32_le(header, 84)? as usize;
        if entry_count > MAX_GPT_ENTRIES
            || !(128..=MAX_GPT_ENTRY_BYTES).contains(&entry_bytes)
            || !entry_bytes.is_power_of_two()
        {
            return None;
        }
        Some(Self {
            start: u64_le(header, 72)?.checked_mul(SECTOR as u64)?,
            len: entry_count * entry_bytes,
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
    sector_range(first, last.checked_sub(first)?.checked_add(1)?)
}

/// The bytes of `count` sectors from `first` on, unless there are none or no
/// offset reaches them.
fn sector_range(first: u64, count: u64) -> Option<ByteRange> {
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

/// Most that each list of a [`FsStructures`] keeps, in the order it has them.
///
/// A disk has a handful of anchors and tables, and a crafted one has one in
/// every sector (`A-BOUNDED-ALLOC`). The others are for a disk of terabytes:
/// the indexes of each Windows on it name a hundred thousand pictures and
/// folders, and each table that another format wrote over is in tens of
/// thousands of pieces. Full lists take some 130 MiB in every worker.
const MAX_HEADERS: usize = 4096;
const MAX_NTFS_RECORDS: usize = 1 << 18;
const MAX_NTFS_TABLES: usize = 4096;
const MAX_NTFS_INDEX_ENTRIES: usize = 1 << 19;
const MAX_FAT_FOLDERS: usize = 1 << 18;
const MAX_APFS_OBJECTS: usize = 1 << 20;
const MAX_BTRFS_BLOCKS: usize = 1 << 19;

/// What reads as the boot sector or a superblock of a volume, or as a copy of
/// one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct VolumeHeader {
    /// Where it lies on the medium.
    pub at: ByteOffset,
    /// Which filesystem writes it.
    pub kind: FsKind,
}

/// What a sweep of the surface found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FsStructures {
    /// Anchors of volumes, current and residual.
    pub headers: Vec<VolumeHeader>,
    /// Regions of NTFS file records, for [`ntfs::orphans`].
    pub ntfs_records: Vec<ByteRange>,
    /// Those of them that are the first of an `$MFT` or a copy of it, for
    /// [`Ntfs::from_tables`].
    pub ntfs_tables: Vec<ByteOffset>,
    /// What the directory indexes of NTFS name that is a picture or a folder,
    /// also where a directory no longer lists it.
    pub ntfs_index_entries: Vec<IndexEntry>,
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

impl FsStructures {
    /// Adds what other windows held. [`FsStructures::normalize`] follows the last one.
    pub fn merge(&mut self, other: Self) {
        self.headers.extend(other.headers);
        self.ntfs_records.extend(other.ntfs_records);
        self.ntfs_tables.extend(other.ntfs_tables);
        self.ntfs_index_entries.extend(other.ntfs_index_entries);
        self.fat_folders.extend(other.fat_folders);
        self.apfs_objects.extend(other.apfs_objects);
        self.btrfs_blocks.extend(other.btrfs_blocks);
    }

    /// Orders every list, so that windows scanned in any order give one result,
    /// drops what two windows both saw, and joins the regions that touch.
    pub fn normalize(&mut self) {
        self.headers.sort_unstable();
        self.headers.dedup();
        self.ntfs_tables.sort_unstable();
        self.ntfs_tables.dedup();
        self.ntfs_index_entries
            .sort_unstable_by_key(|entry| entry.at);
        self.ntfs_index_entries.dedup_by_key(|entry| entry.at);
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
/// what was `found`.
///
/// `start` is where the window begins on the medium. Consecutive windows must
/// share [`WINDOW_OVERLAP_BYTES`].
///
/// Returns whether that had room for all of it. A list that has none goes
/// without the rest of its kind, and the others go on.
pub fn scan_window(window: &[u8], start: ByteOffset, found: &mut FsStructures) -> bool {
    for end in (SECTOR..=window.len()).step_by(SECTOR) {
        let sector = end - SECTOR;
        let raw = &window[sector..];
        let place = ByteOffset::new(start.get().saturating_add(sector as u64));
        if let Some(header) = identify_header(raw, place) {
            if header.kind != FsKind::Ext4 || !Ext4::is_journal_copy(raw, place) {
                found.headers.push(header);
            }
        } else if let Some(len) = ntfs::record_len(raw) {
            push_coalescing(&mut found.ntfs_records, place.get(), len as u64);
            if ntfs::is_table(&raw[..len]) {
                found.ntfs_tables.push(place);
            }
        } else if ntfs::is_index(raw) {
            let entries = ntfs::index_entries(raw, place).into_iter();
            let entries = entries
                .filter(|IndexEntry { name, .. }| name.is_folder || is_media_name(&name.name));
            found.ntfs_index_entries.extend(entries);
        } else if let Some(block) = TreeBlock::parse(raw, place) {
            found.btrfs_blocks.push(block);
        } else if apfs::is_object(raw) {
            push_coalescing(&mut found.apfs_objects, place.get(), apfs::BLOCK_BYTES);
        } else if fat::is_folder_sector(raw) {
            push_coalescing(&mut found.fat_folders, place.get(), SECTOR as u64);
        }
    }
    let had_room = [
        truncate_to(&mut found.headers, MAX_HEADERS),
        truncate_to(&mut found.ntfs_records, MAX_NTFS_RECORDS),
        truncate_to(&mut found.ntfs_tables, MAX_NTFS_TABLES),
        truncate_to(&mut found.ntfs_index_entries, MAX_NTFS_INDEX_ENTRIES),
        truncate_to(&mut found.fat_folders, MAX_FAT_FOLDERS),
        truncate_to(&mut found.apfs_objects, MAX_APFS_OBJECTS),
        truncate_to(&mut found.btrfs_blocks, MAX_BTRFS_BLOCKS),
    ];
    !had_room.contains(&false)
}

/// Leaves no more than `limit` in `list`, and returns whether it had no more.
fn truncate_to<T>(list: &mut Vec<T>, limit: usize) -> bool {
    let had_room = list.len() <= limit;
    list.truncate(limit);
    had_room
}

/// The volume header that `raw`, which lies at `at`, begins with.
///
/// Every reader tests its signature first, because this runs at each sector of
/// the medium.
fn identify_header(raw: &[u8], at: ByteOffset) -> Option<VolumeHeader> {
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
    Some(VolumeHeader { at, kind })
}

/// How the names of pictures end, and in the last row those of films. It is more
/// than this tool brings back: that a picture was there is worth knowing even when
/// its bytes are not found.
const MEDIA_EXTENSIONS: [&str; 35] = [
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "webp", "tif", "tiff", //
    "heic", "heif", "dng", "cr2", "cr3", "crw", "nef", "nrw", "arw", "sr2", //
    "orf", "raf", "rw2", "pef", "srw", //
    "avi", "mov", "mp4", "m4v", "mpg", "mpeg", "wmv", "3gp", "3g2", "m2ts",
];

/// Whether `name` is that of a picture or a film.
pub(crate) fn is_media_name(name: &str) -> bool {
    let is_known = |extension: &str| {
        let mut known = MEDIA_EXTENSIONS.iter();
        known.any(|known| extension.eq_ignore_ascii_case(known))
    };
    name.rsplit_once('.')
        .is_some_and(|(_, extension)| is_known(extension))
}

/// The finest step a structure can begin at, and the least that a medium reads.
const SECTOR: usize = 512;

/// Largest single structure any parser here reads in one call.
///
/// Every structure Argos interprets is far smaller, the biggest being an ext4
/// block of 64 KiB. This is what stops a corrupt size field from turning one
/// read into a multi-terabyte allocation (`A-BOUNDED-ALLOC`).
const MAX_READ_BYTES: usize = 8 * 1024 * 1024;

/// What crafted trees can cost a reader that holds what they lead to
/// (`A-BOUNDED-ALLOC`). Of the trees of today: the blocks known, and as many
/// files; the blocks read to learn them, and those waiting to be. Of what is
/// deleted: each kind of fact, and the extents of one file.
///
/// Eight million blocks are 128 GiB of btrfs trees and 32 GiB of APFS ones.
const MAX_ITEMS_IN_MEMORY: usize = 1 << 23;
const MAX_NODES_VISITED: usize = 1 << 17;
const MAX_NODES_QUEUED: usize = 1 << 20;
const MAX_DELETED_ITEMS: usize = 1 << 20;
const MAX_EXTENTS_PER_FILE: usize = 4096;

/// Most files that are held of one volume (`A-BOUNDED-ALLOC`). A system that was
/// used for years has less than half of that.
const MAX_FILES_PER_VOLUME: usize = 1 << 22;

/// Most folders that one can be in, and longest path of one in bytes
/// (`A-BOUNDED-ALLOC`). Nearly every program for Windows ends at 260 characters.
const MAX_FOLDER_DEPTH: usize = 64;
const MAX_PATH_BYTES: usize = 1024;

/// The paths of folders, each held once however many files are in it.
#[derive(Default)]
struct PathInterner(HashSet<Arc<str>>);

impl PathInterner {
    /// The path of `folder`. A root is called nothing.
    ///
    /// A path that begins at a root has a slash in front, and any other begins at
    /// the first folder that is known. There is none when nothing is known of
    /// `folder` itself, and none that goes on for ever (`A-UNTRUSTED-ONDISK`).
    fn resolve<'a, K>(
        &mut self,
        folder: &K,
        name_and_parent: impl Fn(&K) -> Option<(&'a str, K)>,
    ) -> Option<Arc<str>> {
        let mut names = Vec::new();
        let mut bytes = 0;
        let mut next = name_and_parent(folder);
        while let Some((name, parent)) = next {
            names.push(name);
            bytes += name.len() + 1;
            if names.len() > MAX_FOLDER_DEPTH || bytes > MAX_PATH_BYTES {
                return None;
            }
            next = name_and_parent(&parent).filter(|_| !name.is_empty());
        }
        names.reverse();
        let path = match names.as_slice() {
            [] => return None,
            [""] => "/".to_owned(),
            names => names.join("/"),
        };
        if let Some(held) = self.0.get(path.as_str()) {
            return Some(Arc::clone(held));
        }
        let path: Arc<str> = path.into();
        self.0.insert(Arc::clone(&path));
        Some(path)
    }
}

/// The `len` bytes at `at`, when the medium has all of them and reads them.
///
/// There are none when `len` exceeds [`MAX_READ_BYTES`]: a request that large
/// comes from a corrupt size field.
fn read_exact_at<R: Read + Seek>(src: &mut R, at: u64, len: usize) -> Option<Vec<u8>> {
    if len > MAX_READ_BYTES {
        return None;
    }
    let mut bytes = vec![0; len];
    let filled = read_up_to(src, at, &mut bytes).ok()?;
    (filled == len).then_some(bytes)
}

/// The parts that read of `len` bytes, each with how far in it begins.
///
/// `copies` are the offsets where the medium holds them, once or several times.
/// What reads in none of them is left out, `unit` bytes at a time.
fn readable_chunks<R: Read + Seek>(
    src: &mut R,
    copies: Vec<u64>,
    len: u64,
    unit: usize,
) -> impl Iterator<Item = (u64, Vec<u8>)> {
    /// Large enough for a long table to be read as one.
    const CHUNK_BYTES: u64 = 64 * 1024;

    let (mut at, mut failed_until) = (0, 0);
    iter::from_fn(move || {
        while at < len {
            let is_retry = at < failed_until;
            let end = if is_retry {
                failed_until.min(at + unit as u64)
            } else {
                len.min(at.saturating_add(CHUNK_BYTES))
            };
            let step = usize::try_from(end - at).unwrap_or(usize::MAX);
            let mut places = copies.iter().filter_map(|start| start.checked_add(at));
            let chunk = places.find_map(|from| read_exact_at(src, from, step));
            if chunk.is_none() && !is_retry {
                failed_until = end;
                continue;
            }
            let start = mem::replace(&mut at, end);
            if let Some(chunk) = chunk {
                return Some((start, chunk));
            }
        }
        None
    })
}

/// The blocks of `N` bytes that read among the `len` bytes at `start`, each with
/// where it lies.
fn readable_blocks<const N: usize>(
    src: &mut (impl Read + Seek),
    start: u64,
    len: u64,
) -> impl Iterator<Item = (u64, [u8; N])> {
    readable_chunks(src, vec![start], len, N).flat_map(move |(skip, chunk)| {
        let blocks = chunk.as_chunks::<N>().0.to_vec();
        (start + skip..).step_by(N).zip(blocks)
    })
}

/// The `len` bytes at `at`, with zeros for what does not read.
fn read_zero_filled<R: Read + Seek>(src: &mut R, at: u64, len: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (skip, chunk) in readable_chunks(src, vec![at], len, SECTOR) {
        bytes.resize(usize::try_from(skip).unwrap_or(0), 0);
        bytes.extend(chunk);
    }
    bytes.resize(usize::try_from(len).unwrap_or(0), 0);
    bytes
}

/// Hands `visit` the blocks of `len` bytes at `places`, which ascend, each with
/// where it lies. What does not read is zero.
///
/// Those that lie near one another are read at once: a hard disk takes as long
/// to go to a block as to read on for a megabyte.
fn for_each_block<R: Read + Seek>(
    src: &mut R,
    places: &[ByteOffset],
    len: usize,
    mut visit: impl FnMut(ByteOffset, &[u8]),
) {
    const NEAR_BYTES: u64 = 1024 * 1024;

    let mut left = places;
    while let Some(first) = left.first() {
        let is_near = |at: &ByteOffset| at.get() - first.get() < NEAR_BYTES;
        let (near, far) = left.split_at(left.partition_point(is_near));
        let last = near.last().unwrap_or(first);
        let span = read_zero_filled(src, first.get(), last.get() - first.get() + len as u64);
        for &at in near {
            let skip = usize::try_from(at.get() - first.get()).unwrap_or(usize::MAX);
            if let Some(block) = span.get(skip..).and_then(|rest| rest.get(..len)) {
                visit(at, block);
            }
        }
        left = far;
    }
}

/// The `N` bytes of `buf` at `at`, when it holds that many.
fn array<const N: usize>(buf: &[u8], at: usize) -> Option<[u8; N]> {
    buf.get(at..)?.first_chunk().copied()
}

fn u16_le(buf: &[u8], at: usize) -> Option<u16> {
    array(buf, at).map(u16::from_le_bytes)
}

fn u32_le(buf: &[u8], at: usize) -> Option<u32> {
    array(buf, at).map(u32::from_le_bytes)
}

fn u64_le(buf: &[u8], at: usize) -> Option<u64> {
    array(buf, at).map(u64::from_le_bytes)
}

fn u32_be(buf: &[u8], at: usize) -> Option<u32> {
    array(buf, at).map(u32::from_be_bytes)
}

/// A UTF-16LE name of at most `max_chars` units, up to the first zero.
///
/// Units that are not valid decode lossily, and the cap bounds the allocation
/// whatever length the medium states (`A-BOUNDED-ALLOC`).
fn utf16le_name(raw: &[u8], max_chars: usize) -> Option<String> {
    let (units, _) = raw.as_chunks::<2>();
    let units: Vec<u16> = units
        .iter()
        .take(max_chars)
        .map(|unit| u16::from_le_bytes(*unit))
        .take_while(|&unit| unit != 0)
        .collect();
    (!units.is_empty()).then(|| String::from_utf16_lossy(&units))
}

/// A time counted from the Unix epoch, where zero means none was recorded.
fn unix_time(since_epoch: Duration) -> Option<SystemTime> {
    if since_epoch.is_zero() {
        return None;
    }
    SystemTime::UNIX_EPOCH.checked_add(since_epoch)
}

/// The content of a file, put together from its pieces.
///
/// It ends where the file does: a filesystem allots whole blocks, and the rest
/// of the last one was never part of the file. It also ends before the first
/// gap, because what follows one would move to where it never was in the file
/// (`A-CONFIDENCE-HONEST`).
#[derive(Debug)]
struct ExtentBuilder {
    /// Where the medium holds them, in the order of the file.
    extents: Vec<ByteRange>,
    /// Bytes of the file so far, which is where the next piece begins.
    len: u64,
    /// Bytes the file has.
    size: u64,
}

impl ExtentBuilder {
    const fn new(size: u64) -> Self {
        Self {
            extents: Vec::new(),
            len: 0,
            size,
        }
    }

    /// Adds `piece`, whose content begins `at` bytes into the file, when it is
    /// the next one.
    fn append_at(&mut self, at: u64, piece: ByteRange) {
        if at == self.len {
            self.append(piece);
        }
    }

    /// Adds `piece` as the next one. What follows the last piece on the medium as
    /// well becomes one with it, because the same bytes are always the same
    /// extents.
    fn append(&mut self, piece: ByteRange) {
        let len = piece.len.min(self.size - self.len);
        if len > 0 {
            self.len += len;
            push_coalescing(&mut self.extents, piece.start.get(), len);
        }
    }

    const fn is_complete(&self) -> bool {
        self.len == self.size
    }
}

/// Keeps `value` for `key`, unless what is there is as new.
///
/// A tree that is changed is written again, so former blocks say the same of a
/// file several times.
fn keep_newest<K: Ord, G: PartialOrd, V>(
    kept: &mut BTreeMap<K, (G, V)>,
    key: K,
    generation: G,
    value: V,
) {
    let is_full = kept.len() >= MAX_DELETED_ITEMS;
    match kept.entry(key) {
        Entry::Vacant(place) if !is_full => {
            place.insert((generation, value));
        }
        Entry::Occupied(mut held) if held.get().0 < generation => {
            held.insert((generation, value));
        }
        _ => {}
    }
}

/// `extents` up to the first that overlaps an earlier one or runs past the end of
/// the medium.
///
/// A filesystem allots each block of its own tables to one place in them. One
/// whose table claims the same blocks twice is damaged or crafted, and what they
/// hold is read once however often it is claimed. What would come after a gap is
/// left out with it, because a table counts what it holds from its start.
fn valid_prefix<S: Seek>(src: &mut S, extents: Vec<ByteRange>) -> Vec<ByteRange> {
    let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
    let mut claimed = Spans::default();
    let mut kept = Vec::with_capacity(extents.len());
    for extent in extents {
        let left = medium_len.saturating_sub(extent.start.get());
        let held = ByteRange::new(extent.start, extent.len.min(left));
        if !claimed.insert(held) {
            break;
        }
        kept.push(held);
        if held.len < extent.len {
            break;
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use super::{ExtentBuilder, MAX_FOLDER_DEPTH, MAX_PATH_BYTES, PathInterner, valid_prefix};
    use crate::finding::{ByteOffset, ByteRange};

    /// The path of `folder` among `known` ones, each a number, a name and the
    /// number of the folder it is in.
    fn path(
        paths: &mut PathInterner,
        known: &[(usize, &str, usize)],
        folder: usize,
    ) -> Option<Arc<str>> {
        paths.resolve(&folder, |number| {
            let mut known = known.iter();
            let (_, name, within) = known.find(|(known, ..)| known == number)?;
            Some((*name, *within))
        })
    }

    #[test]
    fn a_path_begins_at_the_root_or_at_the_first_folder_that_is_known() {
        let known = [
            (1, "", 1),
            (2, "Photos", 1),
            (3, "2008", 2),
            (5, "Beach", 4),
            (6, "Morning", 5),
        ];
        let paths = &mut PathInterner::default();
        for (folder, expected) in [
            (1, Some("/")),
            (2, Some("/Photos")),
            (3, Some("/Photos/2008")),
            (4, None),
            (5, Some("Beach")),
            (6, Some("Beach/Morning")),
        ] {
            assert_eq!(path(paths, &known, folder).as_deref(), expected);
        }

        // However many files are in one, its path is held once.
        let [one, other] = [3, 3].map(|folder| path(paths, &known, folder).expect("a path"));
        assert!(Arc::ptr_eq(&one, &other));
    }

    #[test]
    fn folders_that_are_in_each_other_have_no_path() {
        let paths = &mut PathInterner::default();
        assert_eq!(path(paths, &[(1, "itself", 1)], 1), None);
        assert_eq!(path(paths, &[(1, "one", 2), (2, "other", 1)], 1), None);
        // Nor have more of them, or longer names, than there can be.
        let deep = |folders| {
            let known: Vec<_> = (0..folders)
                .map(|folder| (folder, "a", folder + 1))
                .collect();
            path(&mut PathInterner::default(), &known, 0)
        };
        assert!(deep(MAX_FOLDER_DEPTH).is_some());
        assert_eq!(deep(MAX_FOLDER_DEPTH + 1), None);
        let long = "a".repeat(MAX_PATH_BYTES);
        assert!(path(paths, &[(1, &long[1..], 2)], 1).is_some());
        assert_eq!(path(paths, &[(1, &long, 2)], 1), None);
    }

    #[test]
    fn a_file_ends_before_its_first_gap_and_at_its_size() {
        let held = |at, len| ByteRange::new(ByteOffset::new(at), len);

        let mut content = ExtentBuilder::new(100);
        content.append_at(0, held(5000, 30));
        content.append_at(30, held(5030, 10));
        content.append_at(60, held(6000, 40));
        assert_eq!(content.extents, [held(5000, 40)], "20 bytes are missing");

        content.append_at(40, held(7000, 4096));
        content.append_at(100, held(8000, 4096));
        assert_eq!(content.extents, [held(5000, 40), held(7000, 60)]);
        assert!(content.is_complete());
    }

    #[test]
    fn a_table_is_read_up_to_the_first_piece_that_cannot_be_its_own() {
        // Without a piece in the middle, all that follows would be counted from
        // a wrong place.
        let held = |at, len| ByteRange::new(ByteOffset::new(at), len);
        let (first, last) = (held(0, 100), held(200, 100));
        for (second, expected) in [
            (held(300, 100), vec![first, held(300, 100), last]),
            (held(50, 100), vec![first]),
            (held(1000, 100), vec![first]),
            (held(950, 100), vec![first, held(950, 50)]),
        ] {
            let medium = &mut Cursor::new([0; 1000]);
            let read = valid_prefix(medium, vec![first, second, last]);
            assert_eq!(read, expected, "{second:?}");
        }
    }
}
