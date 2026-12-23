//! Where the volumes are: partition tables, and what earlier formats left.
//!
//! [`partition_tables`] lists what the medium says it holds now. A quick format
//! overwrites a small region and nothing else, so the anchors of the filesystem
//! before it survive elsewhere. [`scan_window`] looks for them at every sector
//! and judges each by **internal consistency**, never by position. The reader of
//! its filesystem then says which volume an anchor belongs to, if any.
//!
//! Partition tables from the UEFI specification, chapter 5, which describes the
//! older MBR as well.

use std::io::{Read, Seek};

use super::ext4::Ext4;
use super::fat::{self, Fat};
use super::ntfs::{self, Ntfs};
use super::{FsKind, SECTOR, apfs, btrfs, read_at, u32_le, u64_le};
use crate::finding::{ByteOffset, ByteRange};

/// Most entries a GPT may state, and the largest each may be. The specification
/// has 128 entries of 128 bytes and lets both grow (`A-BOUNDED-ALLOC`).
const MAX_GPT_ENTRIES: usize = 1024;
const MAX_GPT_ENTRY_BYTES: usize = 512;

/// The partitions a medium of `len` bytes lists: those of its GPT when its MBR
/// says there is one, else the four an MBR has room for.
///
/// When the GPT header after the MBR fails its checks, the copy in the last
/// sector is read instead.
pub fn partition_tables<R: Read + Seek>(src: &mut R, len: u64) -> Vec<ByteRange> {
    /// Type of the one entry that covers a disk with a GPT.
    const PROTECTIVE: u8 = 0xEE;

    let mut mbr = Vec::new();
    if !read_at(src, 0, SECTOR, &mut mbr) || !mbr.ends_with(&[0x55, 0xAA]) {
        return Vec::new();
    }
    let (entries, _) = mbr[446..510].as_chunks::<16>();
    if entries.iter().any(|entry| entry[4] == PROTECTIVE) {
        let headers = [SECTOR as u64, len.saturating_sub(SECTOR as u64)];
        let table = headers.into_iter().find_map(|at| read_gpt(src, at, len));
        return table.unwrap_or_default();
    }
    let used = entries.iter().filter(|entry| entry[4] != 0);
    let partitions = used.filter_map(|entry| {
        let (first, count) = (u32_le(entry, 8)?, u32_le(entry, 12)?);
        sectors(first.into(), count.into())
    });
    partitions.collect()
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

/// Bytes of an `INDX` buffer read for its slack: the default size of one, and
/// the first part, where the entries are, of a larger one.
const INDEX_BUFFER_BYTES: u64 = 4096;

/// Most anchors, and most regions of each NTFS kind, one sweep reports. A disk
/// has a handful and a crafted one an anchor in every sector
/// (`A-BOUNDED-ALLOC`).
const MAX_ANCHORS: usize = 4096;
const MAX_REGIONS: usize = 65_536;

/// Most regions of FAT folders and of APFS objects one sweep keeps. A large disk
/// can have more, and then goes without what the rest says: it is no reason to
/// end the sweep.
const MAX_FOLDERS: usize = 1 << 18;
const MAX_OBJECTS: usize = 1 << 20;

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
    /// Regions of NTFS file records, for [`Ntfs::orphan_scan`].
    pub ntfs_records: Vec<ByteRange>,
    /// NTFS index buffers, whose slack names files a directory no longer lists.
    pub ntfs_indexes: Vec<ByteRange>,
    /// Sectors of FAT32 and exFAT folders, for [`Fat::recover_deleted`].
    pub fat_folders: Vec<ByteRange>,
    /// Blocks of APFS trees and of what else a container keeps about itself but
    /// for its superblocks, of today and former ones, for
    /// [`apfs::Apfs::recover_deleted`].
    pub apfs_objects: Vec<ByteRange>,
}

impl Sweep {
    /// Adds what other windows held. [`Sweep::normalize`] follows the last one.
    pub fn merge(&mut self, other: Self) {
        self.anchors.extend(other.anchors);
        self.ntfs_records.extend(other.ntfs_records);
        self.ntfs_indexes.extend(other.ntfs_indexes);
        self.fat_folders.extend(other.fat_folders);
        self.apfs_objects.extend(other.apfs_objects);
    }

    /// Orders every list, so that windows scanned in any order give one result,
    /// drops what two windows both saw, and joins the regions that touch. Only
    /// index buffers stay apart.
    pub fn normalize(&mut self) {
        self.anchors.sort_unstable();
        self.anchors.dedup();
        self.ntfs_indexes.sort_unstable();
        self.ntfs_indexes.dedup();
        for regions in [
            &mut self.ntfs_records,
            &mut self.fat_folders,
            &mut self.apfs_objects,
        ] {
            regions.sort_unstable();
            regions.dedup_by(|next, last| {
                let touch = next.start <= last.end_saturating();
                if touch {
                    let end = last.end_saturating().max(next.end_saturating());
                    last.len = end.get() - last.start.get();
                }
                touch
            });
        }
    }
}

/// Looks for anchors at every sector of `window`, and adds them to `out`.
///
/// `start` is where the window begins on the medium. Consecutive windows must
/// share [`WINDOW_OVERLAP_BYTES`].
///
/// Returns `false` once `out` is full, which means the sweep is incomplete.
pub fn scan_window(window: &[u8], start: ByteOffset, out: &mut Sweep) -> bool {
    for end in (SECTOR..=window.len()).step_by(SECTOR) {
        if out.anchors.len() >= MAX_ANCHORS
            || out.ntfs_records.len() >= MAX_REGIONS
            || out.ntfs_indexes.len() >= MAX_REGIONS
        {
            return false;
        }
        let sector = end - SECTOR;
        let raw = &window[sector..];
        let at = start.get().saturating_add(sector as u64);
        if let Some(anchor) = anchor_at(raw, ByteOffset::new(at)) {
            out.anchors.push(anchor);
        } else if let Some(len) = ntfs::record_len(raw) {
            push_joined(&mut out.ntfs_records, at, len as u64);
        } else if ntfs::is_index(raw) {
            let buffer = ByteRange::new(ByteOffset::new(at), INDEX_BUFFER_BYTES);
            out.ntfs_indexes.push(buffer);
        } else if apfs::is_object(raw) {
            if out.apfs_objects.len() < MAX_OBJECTS {
                push_joined(&mut out.apfs_objects, at, apfs::BLOCK_BYTES);
            }
        } else if fat::is_folder(raw) && out.fat_folders.len() < MAX_FOLDERS {
            push_joined(&mut out.fat_folders, at, SECTOR as u64);
        }
    }
    true
}

/// Adds `len` bytes at `at`, to the last region when they begin where that ends.
pub(super) fn push_joined(regions: &mut Vec<ByteRange>, at: u64, len: u64) {
    match regions.last_mut() {
        Some(last) if last.end_saturating().get() == at => last.len += len,
        _ => regions.push(ByteRange::new(ByteOffset::new(at), len)),
    }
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
