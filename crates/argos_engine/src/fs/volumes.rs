//! Where the volumes are: partition tables, and what earlier formats left.
//!
//! [`partition_tables`] lists what the medium says it holds now. A quick format
//! overwrites a small region and nothing else, so the anchors of the filesystem
//! before it survive elsewhere. [`scan_window`] looks for them at every sector
//! and judges each by **internal consistency**, never by position. Candidates
//! that overlap are all kept; later stages decide by what each one yields.
//!
//! Partition tables from the UEFI specification, chapter 5, which describes the
//! older MBR as well.

use std::io::{Read, Seek};

use super::ext4::{Ext4, SUPERBLOCK_OFFSET};
use super::fat::Fat;
use super::ntfs::{self, Ntfs};
use super::{FsKind, Origin, Volume, apfs, btrfs, read_at, u32_le, u64_le};
use crate::finding::{ByteOffset, ByteRange, MediumError};

/// The unit partition tables count in, and the finest step a volume can begin
/// at.
const SECTOR: usize = 512;

/// Most entries a GPT may state, and the largest each may be. The specification
/// has 128 entries of 128 bytes and lets both grow (`A-BOUNDED-ALLOC`).
const MAX_GPT_ENTRIES: usize = 1024;
const MAX_GPT_ENTRY_BYTES: usize = 512;

/// The partitions a medium of `len` bytes lists: those of its GPT when its MBR
/// says there is one, else the four an MBR has room for.
///
/// When the GPT header after the MBR fails its checks, the copy in the last
/// sector is read instead.
///
/// # Errors
///
/// Fails only when the medium cannot be read; a corrupt or absent table lists
/// nothing.
pub fn partition_tables<R: Read + Seek>(
    src: &mut R,
    len: u64,
) -> Result<Vec<ByteRange>, MediumError> {
    /// Type of the one entry that covers a disk with a GPT.
    const PROTECTIVE: u8 = 0xEE;

    let mut mbr = Vec::new();
    if !read_at(src, 0, SECTOR, &mut mbr)? || !mbr.ends_with(&[0x55, 0xAA]) {
        return Ok(Vec::new());
    }
    let (entries, _) = mbr[446..510].as_chunks::<16>();
    if entries.iter().any(|entry| entry[4] == PROTECTIVE) {
        for at in [SECTOR as u64, len.saturating_sub(SECTOR as u64)] {
            if let Some(partitions) = read_gpt(src, at, len)? {
                return Ok(partitions);
            }
        }
        return Ok(Vec::new());
    }
    let used = entries.iter().filter(|entry| entry[4] != 0);
    let partitions = used.filter_map(|entry| {
        let (first, count) = (u32_le(entry, 8)?, u32_le(entry, 12)?);
        sectors(first.into(), count.into())
    });
    Ok(partitions.collect())
}

/// The partitions of the GPT whose header lies at `at`. `None` when a checksum
/// or a bound of the header, or the checksum of its entries, does not hold.
fn read_gpt<R: Read + Seek>(
    src: &mut R,
    at: u64,
    len: u64,
) -> Result<Option<Vec<ByteRange>>, MediumError> {
    let mut raw = Vec::new();
    if !read_at(src, at, SECTOR, &mut raw)? {
        return Ok(None);
    }
    let Some(array) = EntryArray::parse(&raw) else {
        return Ok(None);
    };
    let fits = array.start.saturating_add(array.len as u64) <= len;
    if !fits
        || !read_at(src, array.start, array.len, &mut raw)?
        || crc32fast::hash(&raw) != array.crc
    {
        return Ok(None);
    }
    let entries = raw.chunks_exact(array.entry_bytes);
    Ok(Some(entries.filter_map(gpt_partition).collect()))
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
/// It is the largest anchor there is, a 4 KiB superblock, so one that straddles
/// the end of a window is whole in the next.
pub const WINDOW_OVERLAP_BYTES: usize = 4096;

/// Bytes of an `INDX` buffer read for its slack: the default size of one, and
/// the first part, where the entries are, of a larger one.
const INDEX_BUFFER_BYTES: u64 = 4096;

/// Most volumes, and most regions of each NTFS kind, one sweep reports. A disk
/// has a handful and a crafted one an anchor in every sector
/// (`A-BOUNDED-ALLOC`).
const MAX_VOLUMES: usize = 4096;
const MAX_REGIONS: usize = 65_536;

/// What a sweep of the surface found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sweep {
    /// Volumes, current and residual.
    pub volumes: Vec<Volume>,
    /// Regions of NTFS file records, for [`Ntfs::orphan_scan`].
    pub ntfs_records: Vec<ByteRange>,
    /// NTFS index buffers, whose slack names files a directory no longer lists.
    pub ntfs_indexes: Vec<ByteRange>,
}

impl Sweep {
    /// Adds what other windows held. [`Sweep::normalize`] follows the last one.
    pub fn merge(&mut self, other: Self) {
        self.volumes.extend(other.volumes);
        self.ntfs_records.extend(other.ntfs_records);
        self.ntfs_indexes.extend(other.ntfs_indexes);
    }

    /// Orders every list, so that windows scanned in any order give one result,
    /// drops what two windows both saw, and joins the record regions that touch.
    pub fn normalize(&mut self) {
        self.volumes
            .sort_unstable_by_key(|volume| (volume.range, volume.kind, volume.allocation_bytes));
        self.volumes.dedup();
        self.ntfs_indexes.sort_unstable();
        self.ntfs_indexes.dedup();
        self.ntfs_records.sort_unstable();
        self.ntfs_records.dedup_by(|next, last| {
            let touch = next.start <= last.end_saturating();
            if touch {
                let end = last.end_saturating().max(next.end_saturating());
                last.len = end.get() - last.start.get();
            }
            touch
        });
    }

    /// Marks as [`Origin::Current`] every volume that begins where one of the
    /// partitions in `current` does.
    pub fn mark_current(&mut self, current: &[ByteRange]) {
        for volume in &mut self.volumes {
            if current
                .iter()
                .any(|partition| partition.start == volume.range.start)
            {
                volume.origin = Origin::Current;
            }
        }
    }
}

/// Looks for anchors at every sector of `window`, and adds them to `out`.
///
/// `start` is where the window begins on the medium, and `medium_len` is what
/// bounds the length an anchor may claim. Consecutive windows must share
/// [`WINDOW_OVERLAP_BYTES`]. Volumes are added as [`Origin::Residual`].
///
/// Returns `false` once `out` is full, which means the sweep is incomplete.
pub fn scan_window(window: &[u8], start: ByteOffset, medium_len: u64, out: &mut Sweep) -> bool {
    for end in (SECTOR..=window.len()).step_by(SECTOR) {
        if out.volumes.len() >= MAX_VOLUMES
            || out.ntfs_records.len() >= MAX_REGIONS
            || out.ntfs_indexes.len() >= MAX_REGIONS
        {
            return false;
        }
        let sector = end - SECTOR;
        let raw = &window[sector..];
        let at = start.get().saturating_add(sector as u64);
        if let Some(volume) = volume_at(raw, at, medium_len) {
            out.volumes.push(volume);
        } else if ntfs::is_plausible_record(raw) {
            push_record(&mut out.ntfs_records, at);
        } else if ntfs::is_index(raw) {
            let buffer = ByteRange::new(ByteOffset::new(at), INDEX_BUFFER_BYTES);
            out.ntfs_indexes.push(buffer);
        }
    }
    true
}

/// Adds the record at `at`, to the last region when it begins where that ends.
fn push_record(regions: &mut Vec<ByteRange>, at: u64) {
    let len = u64::from(ntfs::DEFAULT_RECORD_SIZE);
    match regions.last_mut() {
        Some(last) if last.end_saturating().get() == at => last.len += len,
        _ => regions.push(ByteRange::new(ByteOffset::new(at), len)),
    }
}

/// The volume whose boot sector or superblock `raw` begins with, at `at`.
///
/// Every reader tests its signature first, because this runs at each sector of
/// the medium.
fn volume_at(raw: &[u8], at: u64, medium_len: u64) -> Option<Volume> {
    // A size is the volume's own claim, and none reaches past the medium.
    let volume = |kind, start: u64, bytes: u64, allocation_bytes| Volume {
        kind,
        origin: Origin::Residual,
        range: ByteRange::new(
            ByteOffset::new(start),
            bytes.min(medium_len.saturating_sub(start)),
        ),
        allocation_bytes,
    };
    let here = ByteOffset::new(at);
    if let Some(fs) = Ntfs::from_boot_sector(raw, here) {
        return Some(volume(FsKind::Ntfs, at, fs.volume_bytes, fs.cluster_bytes));
    }
    if let Some(fs) = Fat::from_boot_sector(raw, here) {
        return Some(volume(fs.kind, at, fs.volume_bytes, fs.cluster_bytes));
    }
    if let Some(start) = at.checked_sub(SUPERBLOCK_OFFSET)
        && let Some(fs) = Ext4::from_superblock(raw, ByteOffset::new(start))
    {
        // A size that overflows is corrupt, and then none is claimed.
        let bytes = fs.block_count.checked_mul(fs.block_bytes).unwrap_or(0);
        return Some(volume(FsKind::Ext4, start, bytes, fs.block_bytes));
    }
    let block = raw.get(..WINDOW_OVERLAP_BYTES)?;
    if let Some((block_bytes, bytes)) = apfs::container_bytes(block) {
        return Some(volume(FsKind::Apfs, at, bytes, block_bytes));
    }
    // A btrfs superblock says which of its copies it is, and so where its volume
    // begins, even when the first copy was what a later format overwrote.
    let fs = btrfs::from_superblock(block, here)?;
    let start = fs.volume_offset.get();
    Some(volume(
        FsKind::Btrfs,
        start,
        fs.total_bytes,
        fs.sector_bytes,
    ))
}
