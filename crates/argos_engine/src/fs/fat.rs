//! FAT32 and exFAT: deleted files, from the directories that listed them.
//!
//! Deleting a file marks its directory entry and frees its clusters. The entry
//! still says where the content began and how long it was, but the chain that
//! joined its clusters is gone, so the content is taken to be contiguous, as
//! most camera and card writes are. That is an assumption, and the evidence tier
//! says so. An exFAT entry can state that its file *is* contiguous, which is
//! metadata like any other.
//!
//! Layout from Microsoft's FAT32 File System Specification 1.03 and from its
//! exFAT file system specification.

use std::collections::{BTreeSet, VecDeque};
use std::io::{Read, Seek};
use std::iter;
use std::time::{Duration, SystemTime};

use super::{DeletedFile, FsKind, read_at, u16_le, u32_le, u64_le, unix_time, utf16le_name};
use crate::finding::{ByteOffset, ByteRange, Confidence, MediumError, Timestamps};

/// Signature that ends a boot sector of either family.
const BOOT_SIGNATURE: u16 = 0xAA55;

/// Name an exFAT boot sector holds at byte 3.
const EXFAT_NAME: &[u8; 8] = b"EXFAT   ";

/// First byte of a deleted FAT32 entry.
const FAT_DELETED: u8 = 0xE5;

/// Attributes of a FAT32 entry.
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_LONG_NAME: u8 = 0x0F;

/// Types of exFAT entries, and the bit that deleting one clears.
const EXFAT_FILE: u8 = 0x85;
const EXFAT_STREAM: u8 = 0xC0;
const EXFAT_FILE_NAME: u8 = 0xC1;
const EXFAT_IN_USE: u8 = 0x80;

/// Entries one name may take, 13 characters each in FAT32 and 15 in exFAT, and
/// the most characters it can have.
const MAX_NAME_ENTRIES: usize = 20;
const MAX_NAME_CHARS: usize = 255;

/// Largest cluster either format allows: 32 MiB, in exFAT. Without a bound, one
/// wrong byte in a boot sector asks for a terabyte (`A-BOUNDED-ALLOC`).
const MAX_CLUSTER_BYTES: u64 = 32 * 1024 * 1024;

/// Values of an allocation-table entry from here on end a chain. The first of
/// them marks a bad cluster.
const END_OF_CHAIN: u64 = 0x0FFF_FFF7;

/// What a crafted directory tree can cost (`A-BOUNDED-ALLOC`): directories read
/// in one volume, how far below the root, and bytes of each.
const MAX_DIRECTORIES: usize = 4096;
const MAX_DIRECTORY_DEPTH: usize = 16;
const MAX_DIRECTORY_BYTES: usize = 8 * 1024 * 1024;

/// One directory entry. Both families use this size.
type Entry = [u8; 32];

/// A FAT32 or exFAT volume, as its boot sector describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fat {
    /// Which of the two families this volume is.
    pub kind: FsKind,
    /// Where the volume begins on the medium.
    pub volume_offset: ByteOffset,
    /// Bytes per cluster.
    pub cluster_bytes: u64,
    /// Where the first cluster, which is number 2, lies on the medium.
    pub data_offset: ByteOffset,
    /// First cluster of the root directory.
    pub root_cluster: u64,
    /// Where the first allocation table lies on the medium.
    pub fat_offset: ByteOffset,
    /// Length of one allocation table in bytes.
    pub fat_bytes: u64,
    /// Volume length in bytes.
    pub volume_bytes: u64,
}

/// What a boot sector of either family states, counted in sectors.
struct Layout {
    kind: FsKind,
    sector_bytes: u64,
    cluster: u64,
    fat_at: u64,
    fat: u64,
    data_at: u64,
    root_cluster: u64,
    volume: u64,
}

impl Layout {
    fn fat32(sector: &[u8]) -> Option<Self> {
        let reserved = u64::from(u16_le(sector, 14)?);
        let fats = u64::from(*sector.get(16)?);
        let fat = u64::from(u32_le(sector, 36)?);
        // The number of root entries is zero in FAT32 and in no other FAT.
        if u16_le(sector, 17)? != 0 || !(1..=4).contains(&fats) || reserved == 0 || fat == 0 {
            return None;
        }
        Some(Self {
            kind: FsKind::Fat32,
            sector_bytes: u64::from(u16_le(sector, 11)?),
            cluster: u64::from(*sector.get(13)?),
            fat_at: reserved,
            fat,
            data_at: reserved.checked_add(fats.checked_mul(fat)?)?,
            root_cluster: u64::from(u32_le(sector, 44)?),
            volume: u64::from(u32_le(sector, 32)?),
        })
    }

    fn exfat(sector: &[u8]) -> Option<Self> {
        Some(Self {
            kind: FsKind::ExFat,
            sector_bytes: 1_u64.checked_shl(u32::from(*sector.get(108)?))?,
            cluster: 1_u64.checked_shl(u32::from(*sector.get(109)?))?,
            fat_at: u64::from(u32_le(sector, 80)?),
            fat: u64::from(u32_le(sector, 84)?),
            data_at: u64::from(u32_le(sector, 88)?),
            root_cluster: u64::from(u32_le(sector, 96)?),
            volume: u64_le(sector, 72)?,
        })
    }
}

impl Fat {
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
        if !read_at(src, volume_offset.get(), 512, &mut sector)? {
            return Ok(None);
        }
        Ok(Self::from_boot_sector(&sector, volume_offset))
    }

    /// Interprets `sector` as the boot sector of a volume at `volume_offset`.
    #[must_use]
    pub fn from_boot_sector(sector: &[u8], volume_offset: ByteOffset) -> Option<Self> {
        if u16_le(sector, 510)? != BOOT_SIGNATURE {
            return None;
        }
        let layout = if sector.get(3..11)? == EXFAT_NAME {
            Layout::exfat(sector)?
        } else {
            Layout::fat32(sector)?
        };
        let sector_bytes = layout.sector_bytes;
        if !(512..=4096).contains(&sector_bytes)
            || !sector_bytes.is_power_of_two()
            || !layout.cluster.is_power_of_two()
        {
            return None;
        }
        let bytes = |sectors: u64| sectors.checked_mul(sector_bytes);
        let volume = Self {
            kind: layout.kind,
            volume_offset,
            cluster_bytes: bytes(layout.cluster).filter(|&bytes| bytes <= MAX_CLUSTER_BYTES)?,
            data_offset: volume_offset.checked_add(bytes(layout.data_at)?)?,
            root_cluster: layout.root_cluster,
            fat_offset: volume_offset.checked_add(bytes(layout.fat_at)?)?,
            fat_bytes: bytes(layout.fat)?,
            volume_bytes: bytes(layout.volume)?,
        };
        volume.cluster_at(volume.root_cluster).map(|_| volume)
    }

    /// Where cluster `cluster` lies on the medium.
    fn cluster_at(&self, cluster: u64) -> Option<ByteOffset> {
        let from_first = cluster.checked_sub(2)?.checked_mul(self.cluster_bytes)?;
        self.data_offset.checked_add(from_first)
    }

    /// Every deleted file a directory of this volume still lists.
    ///
    /// # Errors
    ///
    /// Fails only when the medium cannot be read; a corrupt entry is skipped.
    pub fn recover_deleted<R: Read + Seek>(
        &self,
        src: &mut R,
    ) -> Result<Vec<DeletedFile>, MediumError> {
        let mut found = Vec::new();
        let mut read = BTreeSet::new();
        let mut directories = 0_usize;
        // Breadth first, so a tree that reaches a limit still yields what lies
        // nearest the root, where a person's own folders are.
        let mut queue = VecDeque::from([(self.root_cluster, 0)]);
        while directories < MAX_DIRECTORIES
            && let Some((cluster, depth)) = queue.pop_front()
        {
            let dir = self.read_chain(src, cluster, &mut read)?;
            if dir.is_empty() {
                continue;
            }
            directories += 1;
            found.extend(self.deleted_in_directory(&dir));
            if depth < MAX_DIRECTORY_DEPTH {
                let children = self.subdirectories(&dir);
                queue.extend(children.into_iter().map(|child| (child, depth + 1)));
            }
        }
        Ok(found)
    }

    /// Reads the directory whose chain begins at cluster `first`.
    ///
    /// The chain of a directory that still exists is intact. It ends here at
    /// [`MAX_DIRECTORY_BYTES`], at the end of the volume, and at any cluster in
    /// `read`, which holds every one this walk has been through: a cluster
    /// belongs to one chain, so a table that puts it in two is corrupt.
    fn read_chain<R: Read + Seek>(
        &self,
        src: &mut R,
        first: u64,
        read: &mut BTreeSet<u64>,
    ) -> Result<Vec<u8>, MediumError> {
        let mut dir = Vec::new();
        let mut piece = Vec::new();
        let volume_end = self.volume_offset.get().saturating_add(self.volume_bytes);
        let step = usize::try_from(self.cluster_bytes).unwrap_or(usize::MAX);
        let mut next = Some(first);
        while let Some(cluster) = next
            && dir.len().saturating_add(step) <= MAX_DIRECTORY_BYTES
            && let Some(at) = self.cluster_at(cluster)
            && at.get() < volume_end
            && read.insert(cluster)
            && read_at(src, at.get(), step, &mut piece)?
        {
            dir.extend_from_slice(&piece);
            next = self.next_cluster(src, cluster)?;
        }
        Ok(dir)
    }

    /// The cluster after `cluster` in its chain, if any.
    fn next_cluster<R: Read + Seek>(
        &self,
        src: &mut R,
        cluster: u64,
    ) -> Result<Option<u64>, MediumError> {
        /// Bytes of one entry of the table, in both families.
        const ENTRY_BYTES: u64 = 4;

        let Some(at) = cluster
            .checked_mul(ENTRY_BYTES)
            .filter(|at| at.saturating_add(ENTRY_BYTES) <= self.fat_bytes)
            .and_then(|at| self.fat_offset.checked_add(at))
        else {
            return Ok(None);
        };
        let mut entry = Vec::new();
        if !read_at(src, at.get(), 4, &mut entry)? {
            return Ok(None);
        }
        let next = u64::from(u32_le(&entry, 0).unwrap_or(0));
        // FAT32 reserves the top four bits.
        let next = match self.kind {
            FsKind::ExFat => next,
            _ => next & 0x0FFF_FFFF,
        };
        Ok((2..END_OF_CHAIN).contains(&next).then_some(next))
    }

    /// First clusters of the directories `dir` lists.
    ///
    /// Only of those that still exist: what now lies in the clusters of a
    /// deleted one is not that directory.
    fn subdirectories(&self, dir: &[u8]) -> Vec<u64> {
        let clusters: Vec<u64> = match self.kind {
            FsKind::ExFat => exfat_sets(dir, EXFAT_FILE)
                .filter(|(file, _)| file[4] & ATTR_DIRECTORY != 0)
                .flat_map(|(_, rest)| rest)
                .filter(|entry| entry[0] == EXFAT_STREAM)
                .filter_map(|stream| u32_le(stream, 20).map(u64::from))
                .collect(),
            _ => fat32_entries(dir)
                .filter(|entry| {
                    let attributes = entry[11];
                    // `.` and `..` lead back up.
                    entry[0] != FAT_DELETED
                        && entry[0] != b'.'
                        && !is_long_name(entry)
                        && attributes & (ATTR_DIRECTORY | ATTR_VOLUME_ID) == ATTR_DIRECTORY
                })
                .filter_map(fat32_cluster)
                .collect(),
        };
        clusters
            .into_iter()
            .filter(|&cluster| cluster >= 2)
            .collect()
    }

    /// The deleted files that a directory with the bytes `dir` still lists.
    #[must_use]
    pub fn deleted_in_directory(&self, dir: &[u8]) -> Vec<DeletedFile> {
        match self.kind {
            FsKind::ExFat => exfat_sets(dir, EXFAT_FILE & !EXFAT_IN_USE)
                .filter_map(|(file, rest)| self.exfat_file(file, rest))
                .collect(),
            _ => self.fat32_deleted(dir),
        }
    }

    fn fat32_deleted(&self, dir: &[u8]) -> Vec<DeletedFile> {
        let mut found = Vec::new();
        let mut long_name = Vec::new();
        for entry in fat32_entries(dir) {
            if is_long_name(entry) {
                if long_name.len() < MAX_NAME_ENTRIES {
                    long_name.push(entry);
                }
                continue;
            }
            // A long name belongs to the entry that follows it, whatever that is.
            let name = join_long_name(&mut long_name);
            if entry[0] == FAT_DELETED && entry[11] & (ATTR_DIRECTORY | ATTR_VOLUME_ID) == 0 {
                found.extend(self.fat32_file(entry, name));
            }
        }
        found
    }

    fn fat32_file(&self, entry: &Entry, long_name: Option<String>) -> Option<DeletedFile> {
        let size = u64::from(u32_le(entry, 28)?);
        let cluster = fat32_cluster(entry)?;
        Some(DeletedFile {
            name: long_name.or_else(|| short_name(entry)),
            timestamps: Timestamps {
                created: dos_time(u16_le(entry, 16)?, u16_le(entry, 14)?),
                modified: dos_time(u16_le(entry, 24)?, u16_le(entry, 22)?),
            },
            size,
            extents: self.contiguous(cluster, size),
            confidence: Confidence::Reassembled,
            source_object: Some(cluster),
        })
    }

    fn exfat_file(&self, file: &Entry, rest: &[Entry]) -> Option<DeletedFile> {
        let mut name = Vec::new();
        let (mut size, mut cluster, mut stated_contiguous) = (0, 0, false);
        for entry in rest {
            match entry[0] | EXFAT_IN_USE {
                EXFAT_STREAM => {
                    stated_contiguous = entry[1] & 0x02 != 0;
                    size = u64_le(entry, 24)?;
                    cluster = u64::from(u32_le(entry, 20)?);
                }
                EXFAT_FILE_NAME => name.extend_from_slice(&entry[2..]),
                _ => {}
            }
        }
        Some(DeletedFile {
            name: utf16le_name(&name, MAX_NAME_CHARS),
            timestamps: Timestamps {
                created: dos_time(u16_le(file, 10)?, u16_le(file, 8)?),
                modified: dos_time(u16_le(file, 14)?, u16_le(file, 12)?),
            },
            size,
            extents: self.contiguous(cluster, size),
            confidence: if stated_contiguous {
                Confidence::FsMetadata
            } else {
                Confidence::Reassembled
            },
            source_object: Some(cluster),
        })
    }

    /// The `size` bytes from the start of `cluster`, as far as the volume goes.
    fn contiguous(&self, cluster: u64, size: u64) -> Vec<ByteRange> {
        let held = self.cluster_at(cluster).and_then(|start| {
            let end = self.volume_offset.checked_add(self.volume_bytes)?;
            let len = size.min(end.get().checked_sub(start.get())?);
            (len > 0).then_some(ByteRange::new(start, len))
        });
        held.into_iter().collect()
    }
}

/// The entries of a FAT32 directory, up to the one that ends it.
fn fat32_entries(dir: &[u8]) -> impl Iterator<Item = &Entry> {
    let (entries, _) = dir.as_chunks::<32>();
    entries.iter().take_while(|entry| entry[0] != 0)
}

/// Whether a FAT32 entry holds part of the long name of the entry after it.
fn is_long_name(entry: &Entry) -> bool {
    entry[11] & ATTR_LONG_NAME == ATTR_LONG_NAME
}

/// The cluster where a FAT32 entry says its content begins.
fn fat32_cluster(entry: &Entry) -> Option<u64> {
    let (high, low) = (u16_le(entry, 20)?, u16_le(entry, 26)?);
    Some(u64::from(high) << 16 | u64::from(low))
}

/// Joins and clears the entries of a long name, which say in their first byte
/// which part of it each one is.
fn join_long_name(entries: &mut Vec<&Entry>) -> Option<String> {
    entries.sort_by_key(|entry| entry[0] & 0x1F);
    let mut name = Vec::new();
    for entry in entries.drain(..) {
        for part in [1..11, 14..26, 28..32] {
            name.extend_from_slice(&entry[part]);
        }
    }
    utf16le_name(&name, MAX_NAME_CHARS)
}

/// The 8.3 name of a deleted entry, whose first character the mark replaced.
fn short_name(entry: &Entry) -> Option<String> {
    let base = str::from_utf8(&entry[..8]).ok()?.trim_end();
    let extension = str::from_utf8(&entry[8..11]).ok()?.trim_end();
    let mut name = format!("_{}", base.get(1..)?);
    if !extension.is_empty() {
        name.push('.');
        name.push_str(extension);
    }
    Some(name)
}

/// The exFAT entry sets in `dir` that begin with an entry of type `kind`: that
/// entry, and the secondary ones that say the rest about its file.
fn exfat_sets(dir: &[u8], kind: u8) -> impl Iterator<Item = (&Entry, &[Entry])> {
    let (mut left, _) = dir.as_chunks::<32>();
    iter::from_fn(move || {
        loop {
            let (file, after) = left.split_first()?;
            left = after;
            if file[0] == kind {
                let secondary = usize::from(file[1]).min(MAX_NAME_ENTRIES + 1);
                let (rest, after) = after.split_at(secondary.min(after.len()));
                left = after;
                return Some((file, rest));
            }
        }
    })
}

/// A DOS date and time, taken as UTC because the medium names no zone. A date of
/// zero means none was recorded.
fn dos_time(date: u16, time: u16) -> Option<SystemTime> {
    let (month, day) = (u64::from((date >> 5) & 0x0F), u64::from(date & 0x1F));
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days in the proleptic Gregorian calendar, by years that begin in March so
    // that a leap day comes last.
    let year = 1980 + u64::from(date >> 9) - u64::from(month <= 2);
    let (era, year_of_era) = (year / 400, year % 400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era;
    let seconds = u64::from(time >> 11) * 3600
        + u64::from((time >> 5) & 0x3F) * 60
        + u64::from(time & 0x1F) * 2;
    // 719,468 days lie between 0000-03-01 and 1970-01-01.
    let since_epoch = (days - 719_468) * 86_400 + seconds;
    unix_time(Duration::from_secs(since_epoch))
}
