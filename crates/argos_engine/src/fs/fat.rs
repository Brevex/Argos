//! FAT and exFAT: files that are gone, from the directories that listed them.
//!
//! Deleting a file marks its entries and frees its clusters. The entries still
//! say when it was made, how long it was and in which cluster it began. Where it
//! went on from there is another matter:
//!
//! - exFAT says of most files that they were in one piece. For the others it
//!   leaves the chain in its table until the clusters are used again.
//! - FAT clears the chain. A driver gives a file the next clusters that are
//!   free, so the content is looked for there, around the files that were in the
//!   way. That is an assumption, and the evidence tier says so.
//!
//! FAT12 and FAT16, of old cards and floppy disks, differ from FAT32 in how long
//! an entry of the table is, and in that their root lies before the first
//! cluster.
//!
//! A folder that was deleted itself, or that a quick format cut off from the
//! root, still lists its files. Nothing leads to it any more, so the sweep of
//! the surface has to say where it lies ([`is_folder_sector`]).
//!
//! What a residual volume still had is listed like the files of any other, and
//! its table says where each went on. When a format wrote over both copies of its
//! boot sector, what its folders say ([`layout_clues`]) shows where its clusters lay,
//! and the rest of it is found from there ([`Fat::from_layout`]).
//!
//! Layout from Microsoft's FAT32 File System Specification 1.03, which describes
//! all three of FAT, and from its exFAT file system specification.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::iter;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::{
    ExtentBuilder, Files, FsKind, KnownFile, Layout, Origin, PathInterner, SECTOR, Volume,
    append_zero_filled, for_each_chunk, is_media_name, read_exact_at, u16_le, u32_le, u64_le,
    unix_time, utf16le_name,
};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Format, Spans, Timestamps, days_since_epoch,
};

/// Signature that ends a boot sector of either family.
const BOOT_SIGNATURE: u16 = 0xAA55;

/// Name an exFAT boot sector holds at byte 3.
const EXFAT_NAME: &[u8; 8] = b"EXFAT   ";

/// First byte of a deleted FAT entry, in place of the first character of the
/// name, and the byte that stands for that character when it is this one.
const DELETED_MARK: u8 = 0xE5;
const ESCAPED_E5: u8 = 0x05;

/// Name of the entry that every FAT folder but the root begins with, which
/// states the first cluster of that folder itself.
const DOT_ENTRY_NAME: &[u8; 11] = b".          ";

/// Attributes of an entry, in both families. A FAT entry that is part of a long
/// name has the first and more.
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_LONG_NAME: u8 = 0x0F;

/// Types of exFAT entries. Deleting one clears the first of the two bits, and
/// the second says that it belongs to the entry before it.
const EXFAT_BITMAP_ENTRY: u8 = 0x81;
const EXFAT_FILE_ENTRY: u8 = 0x85;
const EXFAT_STREAM_ENTRY: u8 = 0xC0;
const EXFAT_NAME_ENTRY: u8 = 0xC1;
const EXFAT_IN_USE_BIT: u8 = 0x80;
const EXFAT_SECONDARY_BIT: u8 = 0x40;

/// Entries a FAT name may take, 13 characters each, and the most characters a
/// name can have in either family.
const MAX_NAME_ENTRIES: usize = 20;
const MAX_NAME_CHARS: usize = 255;

/// Bytes of one entry of the allocation table, in FAT32 and exFAT, and the bits
/// of it that FAT32 uses.
const LINK32_BYTES: u64 = 4;
const FAT32_LINK_MASK: u32 = 0x0FFF_FFFF;

/// The fewest clusters that make a volume with a short table FAT16, and the
/// fewest that would make it neither.
const MIN_FAT16_CLUSTERS: u64 = 4085;
const MIN_FAT32_CLUSTERS: u64 = 65_525;

/// Number of the first cluster that a file can have.
const FIRST_CLUSTER: u64 = 2;

/// Largest cluster either format allows: 32 MiB, in exFAT. Without a bound, one
/// wrong byte in a boot sector asks for a terabyte (`A-BOUNDED-ALLOC`). FAT32
/// has at most 128 sectors in one, and those at most 4,096 bytes.
const MAX_CLUSTER_BYTES: u64 = 32 * 1024 * 1024;
const MAX_FAT32_CLUSTER_BYTES: u64 = 128 * 4096;

/// How far before the first cluster the allocation tables of a volume without a
/// boot sector are looked for (`A-BOUNDED-ALLOC`). Both of a FAT32 volume of two
/// terabytes take that much.
const MAX_TABLES_BYTES: u64 = 512 * 1024 * 1024;

/// Most bytes between the table of exFAT and the first cluster. Cards are made
/// with up to half of that, so that the clusters begin where their blocks do.
const MAX_ALIGNMENT_BYTES: u64 = 32 * 1024 * 1024;

/// Most bytes of what lies before the root of exFAT: the bitmap of the clusters
/// in use, here of a volume of 16 TB, and the table of upper case letters.
const MAX_BITMAP_BYTES: u64 = 16 * 1024 * 1024;
const MAX_UPCASE_BYTES: u64 = 128 * 1024;

/// What a crafted volume can cost (`A-BOUNDED-ALLOC`): folders read, bytes of
/// each, files and runs of clusters kept in memory, and pieces of one file.
/// Real ones stay far below, and what lies past a limit is not reported.
const MAX_FOLDERS: usize = 65_536;
const MAX_FOLDER_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LISTED_ITEMS: usize = 1 << 20;
const MAX_PIECES: usize = 4096;

/// How often the files not found yet are looked for again, with those found
/// before out of the way. It takes one round for each file that lies around
/// another, which lies around another.
const MAX_SEARCH_ROUNDS: usize = 32;

/// The clusters that the lower half of a FAT32 cluster number tells apart. That
/// half is all that FAT12 and FAT16 have.
const LOW_HALF_VALUES: u64 = 1 << 16;

/// One directory entry. Both families use this size.
type RawEntry = [u8; 32];

/// A FAT or exFAT volume, as its boot sector describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fat {
    /// Which of the four this volume is.
    pub kind: FsKind,
    range: ByteRange,
    cluster_bytes: u64,
    /// Clusters it has. The first is number 2 and lies at `data_at`.
    cluster_count: u64,
    data_start: u64,
    /// Not known when the boot sector is gone and nothing is where the root
    /// should be.
    root: Option<RootDirectory>,
    /// Where the allocation table lies, its length, and how many copies of it
    /// follow one another.
    table_start: u64,
    table_bytes: u64,
    tables: u64,
    /// Bytes from the boot sector to its copy.
    backup_offset: u64,
}

/// Where the root directory lies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootDirectory {
    /// It begins in this cluster, and goes on like any other folder.
    Cluster(u64),
    /// It has a place of its own before the first cluster, in FAT12 and FAT16.
    Area(ByteRange),
}

/// What a boot sector of either family states, counted in sectors.
struct BootSector {
    /// `None` for FAT12 and FAT16, which the number of clusters tells apart.
    kind: Option<FsKind>,
    sector_bytes: u64,
    sectors_per_cluster: u64,
    /// Clusters it says there are. FAT leaves that to be worked out.
    cluster_count: Option<u64>,
    table_start: u64,
    table_sectors: u64,
    table_count: u64,
    /// The sectors that the root has before the first cluster, in FAT12 and
    /// FAT16. In the others it begins in the cluster `root`.
    root_sectors: u64,
    root_cluster: u64,
    data_start: u64,
    volume_sectors: u64,
    backup_start: u64,
}

impl BootSector {
    fn fat(sector: &[u8]) -> Option<Self> {
        let [
            sector_bytes,
            reserved,
            root_entries,
            short_volume,
            short_table,
        ] = [11, 14, 17, 19, 22].map(|at| u16_le(sector, at).map(u64::from));
        let sector_bytes = sector_bytes.filter(|bytes| *bytes > 0)?;
        let (reserved, root_entries) = (reserved?, root_entries?);
        let tables = u64::from(*sector.get(16)?);
        // FAT32 sets no entries aside for the root, and its table is too long for
        // the field that the others have for that.
        let is_fat32 = root_entries == 0;
        let table = if is_fat32 {
            u64::from(u32_le(sector, 36)?)
        } else {
            short_table?
        };
        let is_medium = is_fat32 || matches!(sector.get(21)?, 0xF0 | 0xF8..);
        if !is_medium || !(1..=4).contains(&tables) || reserved == 0 {
            return None;
        }
        // None of the fields has more than 32 bits, so nothing here comes near the
        // 64 that it is counted in.
        let root_area = (root_entries * size_of::<RawEntry>() as u64).div_ceil(sector_bytes);
        let volume = short_volume.filter(|sectors| *sectors > 0 && !is_fat32);
        Some(Self {
            kind: is_fat32.then_some(FsKind::Fat32),
            sector_bytes,
            sectors_per_cluster: u64::from(*sector.get(13)?),
            cluster_count: None,
            table_start: reserved,
            table_sectors: table,
            table_count: tables,
            root_sectors: root_area,
            root_cluster: u64::from(u32_le(sector, 44)?),
            data_start: reserved + tables * table + root_area,
            volume_sectors: volume.or(u32_le(sector, 32).map(u64::from))?,
            backup_start: if is_fat32 {
                u64::from(u16_le(sector, 50)?)
            } else {
                0
            },
        })
    }

    fn exfat(sector: &[u8]) -> Option<Self> {
        Some(Self {
            kind: Some(FsKind::ExFat),
            sector_bytes: 1_u64.checked_shl(u32::from(*sector.get(108)?))?,
            sectors_per_cluster: 1_u64.checked_shl(u32::from(*sector.get(109)?))?,
            cluster_count: Some(u64::from(u32_le(sector, 92)?)),
            table_start: u64::from(u32_le(sector, 80)?),
            table_sectors: u64::from(u32_le(sector, 84)?),
            table_count: 1,
            root_sectors: 0,
            root_cluster: u64::from(u32_le(sector, 96)?),
            data_start: u64::from(u32_le(sector, 88)?),
            volume_sectors: u64_le(sector, 72)?,
            backup_start: 12,
        })
    }
}

impl Fat {
    /// The volume that the boot sector at `anchor` belongs to; `None` when it is
    /// not one.
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let mut sector = Vec::new();
        if !read_exact_at(src, anchor.get(), SECTOR, &mut sector) {
            return None;
        }
        let stated = Self::from_boot_sector(&sector, anchor)?;
        // FAT32 and exFAT keep a copy, and nothing in it says that it is one. The
        // sector itself is before it, or the tables are where they must be for
        // this to be the copy.
        let copied = anchor
            .get()
            .checked_sub(stated.backup_offset)
            .and_then(|start| {
                let volume = Self::from_boot_sector(&sector, ByteOffset::new(start))?;
                let mut itself = Vec::new();
                let is_there = read_exact_at(src, start, SECTOR, &mut itself) && itself == sector;
                (is_there || volume.has_table(src)).then_some(volume)
            });
        let mut volume = copied.unwrap_or(stated);
        // A size is the volume's own claim, and the medium may end before.
        let medium_len = src.seek(SeekFrom::End(0)).ok()?;
        let held = medium_len.saturating_sub(volume.data_start) / volume.cluster_bytes;
        volume.cluster_count = volume.cluster_count.min(held);
        Some(volume)
    }

    /// Interprets `sector` as the boot sector of a volume at `start`.
    #[must_use]
    pub fn from_boot_sector(sector: &[u8], start: ByteOffset) -> Option<Self> {
        if u16_le(sector, 510)? != BOOT_SIGNATURE {
            return None;
        }
        let stated = if sector.get(3..11)? == EXFAT_NAME {
            BootSector::exfat(sector)?
        } else {
            BootSector::fat(sector)?
        };
        let sector_bytes = stated.sector_bytes;
        if !(512..=4096).contains(&sector_bytes)
            || !sector_bytes.is_power_of_two()
            || !stated.sectors_per_cluster.is_power_of_two()
        {
            return None;
        }
        let bytes = |sectors: u64| sectors.checked_mul(sector_bytes);
        let place = |sectors: u64| start.checked_add(bytes(sectors)?);
        let has_room_for =
            stated.volume_sectors.checked_sub(stated.data_start)? / stated.sectors_per_cluster;
        let kind = stated.kind.or(match has_room_for {
            1..MIN_FAT16_CLUSTERS => Some(FsKind::Fat12),
            MIN_FAT16_CLUSTERS..MIN_FAT32_CLUSTERS => Some(FsKind::Fat16),
            _ => None,
        })?;
        let mut volume = Self {
            kind,
            range: ByteRange::new(start, bytes(stated.volume_sectors)?),
            cluster_bytes: bytes(stated.sectors_per_cluster)
                .filter(|&bytes| bytes <= MAX_CLUSTER_BYTES)?,
            cluster_count: has_room_for.min(stated.cluster_count.unwrap_or(u64::MAX)),
            data_start: place(stated.data_start)?.get(),
            root: None,
            table_start: place(stated.table_start)?.get(),
            table_bytes: bytes(stated.table_sectors)?,
            tables: stated.table_count,
            backup_offset: bytes(stated.backup_start)?,
        };
        volume.range.end()?;
        volume.cluster_count = volume
            .cluster_count
            .min(volume.link_count().checked_sub(FIRST_CLUSTER)?);
        volume.root = if stated.root_sectors > 0 {
            let at = place(stated.data_start - stated.root_sectors)?;
            Some(RootDirectory::Area(ByteRange::new(
                at,
                bytes(stated.root_sectors)?,
            )))
        } else {
            let is_one = volume.cluster_numbers().contains(&stated.root_cluster);
            is_one.then_some(RootDirectory::Cluster(stated.root_cluster))
        };
        volume.root.is_some().then_some(volume)
    }

    /// How many entries the allocation table has.
    const fn link_count(&self) -> u64 {
        self.table_bytes * 8 / self.link_bits()
    }

    /// How many bits each of them takes.
    const fn link_bits(&self) -> u64 {
        match self.kind {
            FsKind::Fat12 => 12,
            FsKind::Fat16 => 16,
            _ => 32,
        }
    }

    /// The volume of `kind` with this `layout` that has lost its boot sector and
    /// the copy of it, and that goes as far as `end` at least. `None` when no
    /// clusters of that family have this size.
    ///
    /// What its folders say shows the layout: see [`LayoutClue::candidate_layouts`]. The rest of
    /// what the boot sector stated is looked for around that.
    pub fn from_layout<R: Read + Seek>(
        src: &mut R,
        kind: FsKind,
        layout: Layout,
        end: ByteOffset,
    ) -> Option<Self> {
        let Layout {
            start,
            cluster_bytes,
        } = layout;
        let medium_len = src.seek(SeekFrom::End(0)).ok()?;
        let held = medium_len.checked_sub(start.get())?;
        cluster_sizes(kind).find(|bytes| *bytes == cluster_bytes)?;
        let mut volume = Self {
            kind,
            range: ByteRange::new(start, end.get().saturating_sub(start.get())),
            cluster_bytes,
            cluster_count: held / cluster_bytes,
            data_start: start.get(),
            root: None,
            table_start: start.get(),
            table_bytes: 0,
            tables: 0,
            backup_offset: 0,
        };
        let is_counted = volume.find_tables(src) | volume.find_root(src);
        let end = if is_counted {
            volume.bytes_of(volume.cluster_numbers()).end_saturating()
        } else {
            end
        };
        let start = ByteOffset::new(volume.table_start);
        volume.range = ByteRange::new(start, end.get().saturating_sub(start.get()));
        Some(volume)
    }

    /// Finds the allocation tables by what is left of any part of them, and says
    /// whether that tells how many clusters there are.
    ///
    /// They lie before the first cluster, and have an entry for each that is
    /// known of. FAT32 has two, one right behind the other.
    fn find_tables<R: Read + Seek>(&mut self, src: &mut R) -> bool {
        let bytes_for = |clusters: u64| (clusters + FIRST_CLUSTER) * LINK32_BYTES;
        let most = bytes_for(self.cluster_count) * 2 + MAX_ALIGNMENT_BYTES;
        let most = most.min(MAX_TABLES_BYTES).min(self.data_start);
        let from = (self.data_start - most).next_multiple_of(SECTOR as u64);
        let known = bytes_for(self.range.len.div_ceil(self.cluster_bytes));
        let mut seen = find_table_starts(src, from..self.data_start);
        seen.retain(|table, _| table.saturating_add(known) <= self.data_start);
        let best = seen
            .iter()
            .max_by_key(|(table, entries)| (**entries, **table));
        let Some((&table, _)) = best else {
            return false;
        };

        let left = self.data_start - table;
        let as_second = table.checked_sub(left).map(|first| (first, left));
        let as_first = (table, left / 2);
        let mut pairs = as_second.into_iter().chain([as_first]);
        let is_seen = |(first, len): &(u64, u64)| {
            seen.contains_key(first) && seen.contains_key(&(first + len))
        };
        let pair = pairs.find(|pair| self.kind == FsKind::Fat32 && is_seen(pair));
        self.tables = if pair.is_some() { 2 } else { 1 };
        (self.table_start, self.table_bytes) = pair.unwrap_or((table, left));
        let entries = self.table_bytes / LINK32_BYTES;
        self.cluster_count = self
            .cluster_count
            .min(entries.saturating_sub(FIRST_CLUSTER));
        pair.is_some()
    }

    /// Finds the root directory, and says whether that tells how many clusters
    /// there are.
    ///
    /// Every system puts the one of FAT32 in the first cluster, where nothing
    /// names the folder itself. That of exFAT comes behind what the format keeps
    /// for itself, and no other folder has an entry for the bitmap of the
    /// clusters in use, which has a bit for each.
    fn find_root<R: Read + Seek>(&mut self, src: &mut R) -> bool {
        let is_exfat = self.kind == FsKind::ExFat;
        let before = if is_exfat {
            self.cluster_count.div_ceil(8).min(MAX_BITMAP_BYTES) + MAX_UPCASE_BYTES
        } else {
            0
        };
        // Neither of the two fills its last cluster.
        let places = before / self.cluster_bytes + if is_exfat { 3 } else { 1 };
        let places = self.bytes_of(FIRST_CLUSTER..FIRST_CLUSTER + places);
        let mut clusters = None;
        for_each_chunk(src, &[self.data_start], places.len, SECTOR, |at, piece| {
            for (at, sector) in (at..).step_by(SECTOR).zip(piece.as_chunks::<SECTOR>().0) {
                if !at.is_multiple_of(self.cluster_bytes) {
                    continue;
                }
                let entries = sector.as_chunks().0;
                let is_root = if is_exfat {
                    clusters = cluster_count_by_bitmap(entries);
                    clusters.is_some()
                } else {
                    holds_entries(self.kind, sector) && self.own_cluster(&entries[0]).is_none()
                };
                if is_root {
                    let first = at / self.cluster_bytes + FIRST_CLUSTER;
                    self.root = Some(RootDirectory::Cluster(first));
                    return false;
                }
            }
            true
        });
        self.cluster_count = self.cluster_count.min(clusters.unwrap_or(u64::MAX));
        clusters.is_some()
    }

    /// The bytes it covers, and the units it allocates in.
    #[must_use]
    pub fn volume(&self) -> Volume {
        let start = self.range.start;
        Volume {
            allocation_offset: self.data_start - start.get(),
            ..Volume::residual(self.kind, start, self.range.len, self.cluster_bytes)
        }
    }

    /// The numbers of its clusters.
    const fn cluster_numbers(&self) -> Range<u64> {
        FIRST_CLUSTER..self.cluster_count + FIRST_CLUSTER
    }

    /// The bytes of the medium that `run` covers, or as much of it as is in the
    /// volume.
    fn bytes_of(&self, run: Range<u64>) -> ByteRange {
        let numbers = self.cluster_numbers();
        let first = run.start.clamp(numbers.start, numbers.end);
        let end = run.end.clamp(first, numbers.end);
        let at = self.data_start + (first - FIRST_CLUSTER) * self.cluster_bytes;
        ByteRange::new(ByteOffset::new(at), (end - first) * self.cluster_bytes)
    }

    /// The clusters that hold `extent`.
    fn clusters_of(&self, extent: ByteRange) -> Range<u64> {
        let within = extent.start.get().saturating_sub(self.data_start);
        let first = within / self.cluster_bytes + FIRST_CLUSTER;
        first..first + extent.len.div_ceil(self.cluster_bytes)
    }

    /// Where the copies of the allocation table lie.
    fn tables(&self) -> Vec<u64> {
        iter::successors(Some(self.table_start), |at| {
            at.checked_add(self.table_bytes)
        })
        .take(usize::try_from(self.tables).unwrap_or(1))
        .collect()
    }

    /// Whether an allocation table begins where this volume has one. Its first
    /// two entries belong to no cluster: one repeats the kind of the medium, and
    /// of the other all bits are set but two that say how the volume was left.
    fn has_table<R: Read + Seek>(&self, src: &mut R) -> bool {
        let mut begin = Vec::new();
        self.tables().into_iter().any(|at| {
            read_exact_at(src, at, 8, &mut begin)
                && u32_le(&begin, 0).is_some_and(|kind| kind | 0xF000_0000 >= 0xFFFF_FFF0)
                && u32_le(&begin, 4).is_some_and(|state| state | 0xFC00_0000 == u32::MAX)
        })
    }

    /// The files of this volume that are gone and those that are not, and where
    /// the medium held them.
    ///
    /// Where an entry does not say how its file went on, the content is looked
    /// for around the clusters of other files, deleted ones included. That takes
    /// knowing which of those lie where, and an image tells: `whole` says how
    /// long the file is that some extents hold, by the images in it, if all of
    /// the first is there. `images` are the offsets where one may begin, and
    /// `folders` the sectors that a sweep found to be those of folders
    /// ([`is_folder_sector`]), whether anything leads to them or not.
    pub fn recover_deleted<R: Read + Seek>(
        &self,
        src: &mut R,
        folders: &[ByteRange],
        images: &[ByteOffset],
        whole: &mut dyn FnMut(&mut R, &[ByteRange]) -> Option<u64>,
        origin: Origin,
    ) -> Files {
        let mut clusters = ClusterMap {
            table: self.read_table(src, origin),
            used: Spans::default(),
            owned: Spans::default(),
        };
        let mut listing = self.walk_tree(src, &mut clusters);
        let of_others = clusters.owned.runs();
        let in_use = of_others.map(|run| self.bytes_of(run)).collect();
        self.mark_in_use(src, listing.bitmap.as_ref(), &mut clusters);
        let mut is_ours = self.add_orphans(src, folders, origin, &mut clusters, &mut listing);
        let Listing {
            deleted: mut lost,
            existing,
            live_contents: kept,
            mut folders,
            orphan_subfolders: stray,
            ..
        } = listing;

        // Windows clears the upper half of the cluster number when it deletes a
        // file from FAT32. It did here when images lie past the clusters that a
        // half can name, and no entry says so. A stray folder may be of another
        // time than the rest, so it answers for itself.
        let halves = self.images_by_low_half(images, &clusters.used);
        let high = lost
            .iter()
            .filter(|file| file.is_deleted && file.first >= LOW_HALF_VALUES);
        let are_whole: HashSet<Option<usize>> = high.map(|file| file.orphan).collect();
        let is_half = |file: &FileEntry| {
            file.is_deleted && !halves.is_empty() && !are_whole.contains(&file.orphan)
        };
        let is_known = |file: &FileEntry, is_ours: &[bool]| {
            !is_half(file) && file.orphan.is_none_or(|folder| is_ours[folder])
        };

        // Moving a file leaves an entry behind as well. Half a number does not say
        // whether that is what happened.
        let was_moved = |file: &FileEntry| kept.contains(&(file.first, file.size));
        lost.retain(|file| is_half(file) || !was_moved(file));
        // When several entries state one place, the last to have it is the one
        // that the image there fits best.
        lost.sort_by_key(|file| file.size);

        // What is taken for proof that a file lay somewhere, the strictest first
        // and the next one when that finds no more:
        //
        // 1. An image of the very length, where the entry says.
        // 2. One in another cluster whose number has the lower half it says.
        // 3. An image where the entry says that is shorter than the file. Many
        //    phones append data to theirs. A number of which half is gone proves
        //    too little for this, and so does one that may be of another volume.
        let mut proof = 1;
        let mut found = Vec::new();
        for _ in 0..MAX_SEARCH_ROUNDS {
            let before = found.len();
            if proof == 3 {
                let free = lost
                    .iter()
                    .filter(|file| !clusters.owned.contains(file.first));
                confirm_orphans(free, &mut is_ours, |file| {
                    let place = self.locate_content(file, file.first, &clusters)?;
                    whole(src, &place.extents)
                });
            }
            lost.retain(|file| {
                let is_known = is_known(file, &is_ours);
                let others = halves
                    .range((file.first, 0)..=(file.first, u64::MAX))
                    .map(|&(_, first)| first)
                    .filter(|_| proof >= 2 && is_half(file));
                let place = iter::once(file.first).chain(others).find_map(|first| {
                    let place = self.locate_content(file, first, &clusters)?;
                    let len = whole(src, &place.extents)?;
                    let is_proven = len == file.written_len || proof == 3 && is_known;
                    is_proven.then_some(place)
                });
                let Some(place) = place else { return true };
                if let Some(folder) = file.orphan {
                    is_ours[folder] = true;
                }
                for &extent in &place.extents {
                    clusters.used.insert(self.clusters_of(extent));
                    clusters.owned.insert(self.clusters_of(extent));
                }
                found.push((file.to_known_file(Some(place)), file.parent));
                false
            });
            if found.len() == before {
                proof += 1;
            }
            if proof > 3 {
                break;
            }
        }

        // What is left is no image, or not all of it is there. An entry may also
        // be older than that of the file found in its place.
        lost.retain(|file| !was_moved(file));
        found.extend(lost.iter().map(|file| {
            let is_known = is_known(file, &is_ours);
            let place = is_known.then(|| self.locate_content(file, file.first, &clusters));
            (file.to_known_file(place.flatten()), file.parent)
        }));

        // A stray folder of the volume before numbers the clusters as that did, and
        // says nothing of the folders here.
        for folder in &stray {
            if folder.orphan.is_none_or(|index| is_ours[index]) {
                folders.add(folder);
            }
        }
        let deleted = found.into_iter().map(|(file, within)| KnownFile {
            folder: within.and_then(|cluster| folders.path(cluster)),
            ..file
        });
        let deleted = deleted.collect();
        let existing = existing.iter().map(|file| KnownFile {
            folder: file.parent.and_then(|cluster| folders.path(cluster)),
            ..file.to_known_file(self.existing_content(file, &clusters.table))
        });
        Files {
            deleted,
            existing: existing.collect(),
            in_use,
        }
    }

    /// Where the content of a file lies that nobody deleted: where the `table`
    /// says. Where that was written over, the file is taken to go on in the next
    /// cluster, as most do.
    fn existing_content(
        &self,
        file: &FileEntry,
        table: &AllocationTable,
    ) -> Option<ContentLocation> {
        if !self.cluster_numbers().contains(&file.first) {
            return None;
        }
        let recorded = self.recorded_runs(file, file.first, table);
        let mut content = ExtentBuilder::new(file.written_len);
        for run in &recorded {
            content.push(content.len, self.bytes_of(run.clone()));
        }
        let is_recorded = content.is_complete();
        content.push(
            content.len,
            self.bytes_of(self.clusters_behind(&recorded, file.first)),
        );
        Some(ContentLocation {
            extents: content.extents,
            is_recorded,
        })
    }

    /// The runs of clusters that the `table` records for `file` when it begins in
    /// cluster `first`.
    fn recorded_runs(
        &self,
        file: &FileEntry,
        first: u64,
        table: &AllocationTable,
    ) -> Vec<Range<u64>> {
        let needed = file.written_len.div_ceil(self.cluster_bytes);
        let runs = table.chain(file, first, needed);
        runs.take(MAX_PIECES).collect()
    }

    /// The clusters that a file from cluster `first` on can go on in, behind those
    /// that are `recorded`: up to the first that it has already, or that the volume
    /// does not have.
    fn clusters_behind(&self, recorded: &[Range<u64>], first: u64) -> Range<u64> {
        let next = recorded.last().map_or(first, |run| run.end);
        let own = recorded.iter().map(|run| run.start);
        let end = own.filter(|&start| start >= next).min();
        next..end.unwrap_or(self.cluster_numbers().end)
    }

    /// Adds to the `listing` what those of `folders` list that nothing leads to any
    /// more, and says of each whether it is one of this volume.
    ///
    /// They lie in `clusters` that are free. In a residual volume, they can also
    /// lie in those that nothing is known to have: what led there is gone. In one
    /// of today, such a folder is not lost, and was not come to.
    ///
    /// It may be older than the last format, and then it numbers the clusters as
    /// the volume before did. A FAT folder states its own number.
    ///
    /// Whatever wrote to a cluster that still begins with entries, it was no
    /// file. So the clusters of all `folders` join those that are taken.
    fn add_orphans<R: Read + Seek>(
        &self,
        src: &mut R,
        folders: &[ByteRange],
        origin: Origin,
        clusters: &mut ClusterMap,
        listing: &mut Listing,
    ) -> Vec<bool> {
        let of_others = match origin {
            Origin::Current => &clusters.used,
            Origin::Residual => &clusters.owned,
        };
        let mut is_ours = Vec::new();
        let data: Range<u64> = self.bytes_of(self.cluster_numbers()).into();
        let folders = folders.iter().map(|&sectors| {
            let Range { start, end } = sectors.into();
            start.max(data.start)..end.min(data.end)
        });
        for mut left in folders.clone() {
            while !left.is_empty() {
                let part = left.start..left.end.min(left.start + MAX_FOLDER_BYTES);
                left.start = part.end;
                for folder in self.find_folders(src, part, of_others) {
                    let stray = Some(is_ours.len());
                    is_ours.push(folder.is_proven);
                    let entries = match self.kind {
                        FsKind::ExFat => folder.entries.as_slice(),
                        _ => skip_truncated_name(&folder.entries),
                    };
                    let left = MAX_LISTED_ITEMS
                        .saturating_sub(listing.deleted.len() + listing.orphan_subfolders.len());
                    for listed in self.parse_entries(entries).into_iter().take(left) {
                        let listed = FileEntry {
                            orphan: stray,
                            parent: Some(folder.cluster),
                            ..listed
                        };
                        if listed.is_folder {
                            listing.orphan_subfolders.push(listed);
                        } else if listed.size > 0 {
                            listing.deleted.push(listed);
                        }
                    }
                }
            }
        }
        // The first cluster that begins at `at` or behind it.
        let next = |at: u64| {
            let within = at.saturating_sub(data.start);
            within.div_ceil(self.cluster_bytes) + FIRST_CLUSTER
        };
        for sectors in folders {
            clusters.used.insert(next(sectors.start)..next(sectors.end));
        }
        is_ours
    }

    /// The folders in `sectors`. The clusters `of_others` are left out.
    fn find_folders<R: Read + Seek>(
        &self,
        src: &mut R,
        sectors: Range<u64>,
        of_others: &Spans,
    ) -> Vec<OrphanFolder> {
        let mut found: Vec<OrphanFolder> = Vec::new();
        // Whether the last folder goes on in the next sector.
        let mut goes_on = false;
        let mut from = sectors.start;
        while from < sectors.end {
            let cluster = (from - self.data_start) / self.cluster_bytes + FIRST_CLUSTER;
            let Range { start, end } = self.bytes_of(cluster..cluster + 1).into();
            let end = end.min(sectors.end);
            if of_others.contains(cluster) {
                (goes_on, from) = (false, end);
                continue;
            }
            for_each_chunk(src, &[from], end - from, SECTOR, |at, piece| {
                let places = (from + at..).step_by(SECTOR);
                for (at, sector) in places.zip(piece.as_chunks::<SECTOR>().0) {
                    let entries = sector.as_chunks::<{ size_of::<RawEntry>() }>().0;
                    if !holds_entries(self.kind, sector) {
                        goes_on = false;
                        continue;
                    }
                    let itself = self.own_cluster(&entries[0]);
                    if !goes_on || itself.is_some() {
                        found.push(OrphanFolder {
                            cluster,
                            is_proven: at == start && itself == Some(cluster),
                            entries: Vec::new(),
                        });
                    }
                    let used = entries.iter().take_while(|entry| entry[0] != 0);
                    goes_on = used.clone().count() == entries.len();
                    if let Some(folder) = found.last_mut() {
                        folder.entries.extend(used);
                    }
                }
                true
            });
            from = end;
        }
        found
    }

    /// The clusters past the first 65,536 where an image may begin and that no
    /// file uses, each behind the lower half of its number. Only FAT32 states
    /// those numbers in halves.
    fn images_by_low_half(&self, images: &[ByteOffset], taken: &Spans) -> BTreeSet<(u64, u64)> {
        let images = images.iter().filter(|_| self.kind == FsKind::Fat32);
        let clusters = images.filter_map(|at| {
            let within = at.get().checked_sub(self.data_start)?;
            let cluster = within / self.cluster_bytes + FIRST_CLUSTER;
            let is_free = self.cluster_numbers().contains(&cluster) && !taken.contains(cluster);
            let is_start = within.is_multiple_of(self.cluster_bytes);
            (is_start && is_free && cluster >= LOW_HALF_VALUES)
                .then_some((cluster % LOW_HALF_VALUES, cluster))
        });
        clusters.collect()
    }

    /// Where the content of `file` lies if it begins in cluster `first`, around
    /// the `clusters` of others. `None` when nothing says, or when it is another
    /// file that begins there or goes through it.
    fn locate_content(
        &self,
        file: &FileEntry,
        first: u64,
        clusters: &ClusterMap,
    ) -> Option<ContentLocation> {
        let ClusterMap {
            table,
            used: taken,
            owned: settled,
        } = clusters;
        if !self.cluster_numbers().contains(&first) {
            return None;
        }
        let recorded = self.recorded_runs(file, first, table);
        let mut content = ExtentBuilder::new(file.written_len);

        if taken.contains(first) {
            // Either none was ever freed, or that cluster is another file's.
            let is_held = |run: &Range<u64>| {
                taken.next_uncovered(run.start) >= run.end && !settled.overlaps(run.clone())
            };
            let is_kept = recorded.iter().all(is_held);
            for run in &recorded {
                content.push(content.len, self.bytes_of(run.clone()));
            }
            return (content.is_complete() && is_kept).then_some(ContentLocation {
                extents: content.extents,
                is_recorded: true,
            });
        }

        for run in &recorded {
            let end = run.end.min(taken.next_covered(run.start));
            content.push(content.len, self.bytes_of(run.start..end));
            if end < run.end {
                // That cluster was given to another file, and where this one
                // went on from there is not known.
                return Some(ContentLocation {
                    extents: content.extents,
                    is_recorded: true,
                });
            }
        }
        let is_recorded = content.is_complete();
        let mut rest = self.clusters_behind(&recorded, first);
        while !content.is_complete() && !rest.is_empty() && content.extents.len() < MAX_PIECES {
            let start = taken.next_uncovered(rest.start);
            rest.start = taken.next_covered(start);
            content.push(content.len, self.bytes_of(start..rest.start.min(rest.end)));
        }
        Some(ContentLocation {
            extents: content.extents,
            is_recorded,
        })
    }

    /// Reads the allocation table of a volume of this `origin`.
    ///
    /// Of a volume of today, any copy that reads has all of it. Of an earlier one
    /// something else can be in the place of either. Then the last copy of a
    /// sector counts that can be one of a table and says anything: formats write
    /// to the front, and to that of the first copy.
    fn read_table<R: Read + Seek>(&self, src: &mut R, origin: Origin) -> AllocationTable {
        /// How much of one copy is read before the next. A hard disk goes from
        /// one to the other for each.
        const PIECE_BYTES: usize = 1024 * 1024;

        let mut table = AllocationTable::default();
        let copies = self.tables();
        let bits = self.link_bits();
        let len = (self.cluster_numbers().end * bits).div_ceil(8);
        // An entry of FAT12 can go on in the next sector, but for the last of
        // three. All of such a table is in the first piece.
        let unit = if self.kind == FsKind::Fat12 {
            3 * SECTOR
        } else {
            SECTOR
        };
        if origin == Origin::Current {
            for_each_chunk(src, &copies, len, unit, |at, piece| {
                table.add(at * 8 / bits, self.decode_links(piece));
                table.0.len() < MAX_LISTED_ITEMS
            });
            return table;
        }
        let mut pieces = vec![Vec::new(); copies.len()];
        for at in (0..len).step_by(PIECE_BYTES) {
            let wanted = (len - at).min(PIECE_BYTES as u64);
            for (piece, copy) in pieces.iter_mut().zip(&copies) {
                piece.clear();
                append_zero_filled(src, copy.saturating_add(at), wanted, piece);
            }
            for (index, at) in (at..at + wanted).step_by(unit).enumerate() {
                let first = at * 8 / bits;
                let parts = pieces.iter().rev();
                let mut parts = parts.filter_map(|copy| copy.chunks(unit).nth(index));
                if let Some(entries) = parts.find(|entries| self.is_table_sector(first, entries)) {
                    table.add(first, self.decode_links(entries));
                }
            }
            if table.0.len() >= MAX_LISTED_ITEMS {
                break;
            }
        }
        table
    }

    /// What the entries of the allocation table in `raw` say, the first of which
    /// begins there. FAT32 reserves the top four bits.
    fn decode_links(&self, raw: &[u8]) -> impl Iterator<Item = u64> + Clone {
        let last = self.max_link();
        let bits = usize::try_from(self.link_bits()).unwrap_or(32);
        (0..raw.len() * 8 / bits).map(move |index| {
            let at = index * bits;
            let mut entry = [0; 4];
            for (byte, held) in entry.iter_mut().zip(&raw[at / 8..]) {
                *byte = *held;
            }
            u64::from(u32::from_le_bytes(entry) >> (at % 8)) & last
        })
    }

    /// The highest number that an entry of the allocation table can hold, which
    /// ends a chain. A few before it are no numbers of clusters either.
    const fn max_link(&self) -> u64 {
        match self.kind {
            FsKind::Fat12 => 0xFFF,
            FsKind::Fat16 => 0xFFFF,
            FsKind::ExFat => u32::MAX as u64,
            _ => FAT32_LINK_MASK as u64,
        }
    }

    /// Whether `raw` can be what the table has from the entry of cluster `first`
    /// on, and says anything.
    fn is_table_sector(&self, first: u64, raw: &[u8]) -> bool {
        let entries = self.link_count();
        let last = self.max_link();
        let is_link =
            |next: u64| next == 0 || (FIRST_CLUSTER..entries).contains(&next) || next > last - 16;
        let of_none = usize::try_from(FIRST_CLUSTER.saturating_sub(first)).unwrap_or(0);
        let links = self.decode_links(raw).skip(of_none);
        links.clone().all(is_link) && links.into_iter().any(|next| next != 0)
    }

    /// Adds the clusters that hold something: in exFAT those that `bitmap` says,
    /// and in FAT those that the table has an entry for.
    fn mark_in_use<R: Read + Seek>(
        &self,
        src: &mut R,
        bitmap: Option<&FileEntry>,
        clusters: &mut ClusterMap,
    ) {
        if self.kind != FsKind::ExFat {
            for link in &clusters.table.0 {
                clusters.used.insert(link.run.clone());
            }
        }
        let Some(bitmap) = bitmap else { return };
        let held = self.locate_content(bitmap, bitmap.first, clusters);
        // The cluster that the first bit of the next piece is about.
        let mut first = FIRST_CLUSTER;
        for extent in held.map(|place| place.extents).unwrap_or_default() {
            for_each_chunk(
                src,
                &[extent.start.get()],
                extent.len,
                SECTOR,
                |at, piece| {
                    clusters.used.insert_bitmap(first + at * 8, 1, piece);
                    true
                },
            );
            first += extent.len * 8;
        }
    }

    /// Reads every folder that can be reached from the root, and settles the
    /// `clusters` of what they still have.
    fn walk_tree<R: Read + Seek>(&self, src: &mut R, clusters: &mut ClusterMap) -> Listing {
        let mut listing = Listing::default();
        let mut read = Spans::default();
        let (mut within, mut entries) = match self.root {
            Some(RootDirectory::Cluster(first)) => {
                let root = FileEntry::unnamed(first, MAX_FOLDER_BYTES);
                self.note_existing(&root, &mut listing, clusters);
                let entries = self.read_folder(src, &root, &clusters.table, &mut read);
                (first, entries)
            }
            Some(RootDirectory::Area(area)) => {
                let mut entries = Vec::new();
                append_entries(src, area, &mut entries);
                (0, entries)
            }
            None => return listing,
        };
        let root = (String::new(), within);
        listing.folders.named.insert(within, root);
        // Breadth first, so a tree that reaches the limit still yields what lies
        // nearest the root, where a person's own folders are.
        let mut queue = VecDeque::new();
        for _ in 0..MAX_FOLDERS {
            if self.kind == FsKind::ExFat && listing.bitmap.is_none() {
                let mut held = entries
                    .iter()
                    .filter(|entry| entry[0] == EXFAT_BITMAP_ENTRY);
                listing.bitmap = held.next().and_then(|entry| {
                    let first = u64::from(u32_le(entry, 20)?);
                    let len = u64_le(entry, 24)?.min(self.cluster_count.div_ceil(8));
                    Some(FileEntry::unnamed(first, len))
                });
            }
            for listed in self.parse_entries(&entries) {
                let listed = FileEntry {
                    parent: Some(within),
                    ..listed
                };
                if !listed.is_deleted {
                    self.note_existing(&listed, &mut listing, clusters);
                }
                let of_its_kind = match (listed.is_folder, listed.is_deleted) {
                    (false, true) => &mut listing.deleted,
                    (false, false) => &mut listing.existing,
                    (true, false) if queue.len() < MAX_FOLDERS => {
                        listing.folders.add(&listed);
                        queue.push_back(listed);
                        continue;
                    }
                    (true, _) => continue,
                };
                if listed.size > 0 {
                    of_its_kind.push(listed);
                }
            }
            let held = listing.deleted.len() + listing.existing.len() + listing.live_contents.len();
            let next = queue.pop_front().filter(|_| held < MAX_LISTED_ITEMS);
            let Some(folder) = next else { break };
            within = folder.first;
            entries = self.read_folder(src, &folder, &clusters.table, &mut read);
        }
        listing
    }

    /// Notes a file or folder that the volume still has, and that the clusters it
    /// is in are no other's.
    fn note_existing(&self, file: &FileEntry, listing: &mut Listing, clusters: &mut ClusterMap) {
        listing.live_contents.insert((file.first, file.size));
        // It may have more than its size takes, up to where its chain ends.
        let needed = if file.is_contiguous {
            file.size.div_ceil(self.cluster_bytes)
        } else {
            u64::MAX
        };
        let mut runs = clusters.table.chain(file, file.first, needed).peekable();
        // It has the one it begins in, even when the table does not say so.
        let first = file.first..file.first.saturating_add(1);
        let first = runs.peek().is_none().then_some(first);
        for run in first.into_iter().chain(runs) {
            clusters.used.insert(run.clone());
            // A chain that leads into another file, or back into itself, is
            // corrupt from there on.
            if !clusters.owned.insert(run) {
                break;
            }
        }
    }

    /// The entries of `folder`, up to the one that ends it.
    ///
    /// `read` holds every cluster this walk has been through. A cluster belongs
    /// to one folder, so a table that puts it in two is corrupt.
    fn read_folder<R: Read + Seek>(
        &self,
        src: &mut R,
        folder: &FileEntry,
        table: &AllocationTable,
        read: &mut Spans,
    ) -> Vec<RawEntry> {
        // FAT states no size for a folder, and one always has a cluster.
        let stated = folder.is_contiguous.then_some(folder.written_len);
        let needed = stated.unwrap_or(u64::MAX).min(MAX_FOLDER_BYTES);
        let needed = needed.div_ceil(self.cluster_bytes);
        let runs = table.chain(folder, folder.first, needed);
        let clusters = iter::once(folder.first).chain(runs.flatten().skip(1));

        let mut entries: Vec<RawEntry> = Vec::new();
        for cluster in clusters {
            if !self.cluster_numbers().contains(&cluster) || !read.insert(cluster..cluster + 1) {
                break;
            }
            let held = self.bytes_of(cluster..cluster + 1);
            if append_entries(src, held, &mut entries) {
                break;
            }
        }
        entries
    }

    /// The files and folders that `entries` are about.
    fn parse_entries(&self, entries: &[RawEntry]) -> Vec<FileEntry> {
        if self.kind == FsKind::ExFat {
            return exfat_entry_sets(entries)
                .filter_map(FileEntry::from_exfat)
                .collect();
        }
        let listed = entries.iter().enumerate().filter_map(|(index, entry)| {
            let listed = FileEntry::from_fat(&entries[..index], entry)?;
            let first = self.cluster_number(listed.first);
            Some(FileEntry { first, ..listed })
        });
        listed.collect()
    }

    /// The number of the cluster that a FAT folder states for itself, when
    /// `entry` is the one that does.
    fn own_cluster(&self, entry: &RawEntry) -> Option<u64> {
        FileEntry::own_cluster(entry).map(|first| self.cluster_number(first))
    }

    /// The number of a cluster that an entry has as `stated`. What FAT32 has for
    /// the upper half, others used for something else.
    const fn cluster_number(&self, stated: u64) -> u64 {
        match self.kind {
            FsKind::Fat12 | FsKind::Fat16 => stated % LOW_HALF_VALUES,
            _ => stated,
        }
    }
}

/// Adds the entries in `held` to those of its folder, up to the one that ends
/// it, and says whether that is there.
fn append_entries<R: Read + Seek>(
    src: &mut R,
    held: ByteRange,
    entries: &mut Vec<RawEntry>,
) -> bool {
    let mut has_ended = false;
    for_each_chunk(src, &[held.start.get()], held.len, SECTOR, |_, piece| {
        let (piece, _) = piece.as_chunks();
        let end = piece.iter().position(|entry: &RawEntry| entry[0] == 0);
        entries.extend_from_slice(&piece[..end.unwrap_or(piece.len())]);
        has_ended = end.is_some();
        !has_ended
    });
    has_ended
}

/// Where the content of a file lies.
#[derive(Default)]
struct ContentLocation {
    extents: Vec<ByteRange>,
    /// Whether the volume says so, for all of it.
    is_recorded: bool,
}

/// What is known of the clusters of a volume.
struct ClusterMap {
    table: AllocationTable,
    /// Those that hold something.
    used: Spans,
    /// Those of them that are known to be a file's: one that exists, or a
    /// deleted one that was found in them.
    owned: Spans,
}

/// What the folders of a volume list.
#[derive(Default)]
struct Listing {
    /// The files that were deleted, and those that were not.
    deleted: Vec<FileEntry>,
    existing: Vec<FileEntry>,
    /// First cluster and size of the files and folders that still exist. A deleted
    /// entry that states both was one of theirs, and with another size the cluster
    /// was given to a later file.
    live_contents: HashSet<(u64, u64)>,
    /// The folders that can be reached from the root, and those listed in one that
    /// nothing leads to.
    folders: FolderTree,
    orphan_subfolders: Vec<FileEntry>,
    /// What says which clusters are in use, in exFAT.
    bitmap: Option<FileEntry>,
}

/// What the folders of a volume are called and which one each is in, by their
/// first clusters. The root of FAT12 and FAT16 has none, and counts as zero.
#[derive(Default)]
struct FolderTree {
    named: HashMap<u64, (String, u64)>,
    paths: PathInterner,
}

impl FolderTree {
    /// Adds a folder, unless another is known to begin where it does.
    ///
    /// Where a deleted one began another folder may have been since, and Windows
    /// clears half of that number in FAT32. So it is not added.
    fn add(&mut self, folder: &FileEntry) {
        if let (Some(name), Some(within)) = (&folder.name, folder.parent)
            && !folder.is_deleted
        {
            let named = || (name.clone(), within);
            self.named.entry(folder.first).or_insert_with(named);
        }
    }

    /// The path of the folder that begins in this cluster.
    fn path(&mut self, first: u64) -> Option<Arc<str>> {
        let known = &self.named;
        self.paths.resolve(&first, |first| {
            let (name, within) = known.get(first)?;
            Some((name.as_str(), *within))
        })
    }
}

/// What is left of a folder that nothing leads to.
struct OrphanFolder {
    /// The cluster it was found in. That is of one folder alone: when one is known
    /// to begin there it is this one, even without its first sector.
    cluster: u64,
    /// Whether it states that it lies where it does.
    is_proven: bool,
    entries: Vec<RawEntry>,
}

/// A file or folder, as its entries describe it.
struct FileEntry {
    name: Option<String>,
    timestamps: Timestamps,
    /// First cluster of the content.
    first: u64,
    size: u64,
    /// How much of the size was ever written. exFAT may reserve more.
    written_len: u64,
    /// Whether the entry states that the clusters follow each other. The table
    /// then says nothing of them.
    is_contiguous: bool,
    is_folder: bool,
    is_deleted: bool,
    /// The first cluster of the folder that lists it, when that is known.
    parent: Option<u64>,
    /// Which of the folders that nothing leads to lists it, if one does.
    orphan: Option<usize>,
}

impl FileEntry {
    /// What the volume keeps for itself, which has a chain and no name.
    fn unnamed(first: u64, size: u64) -> Self {
        Self {
            name: None,
            timestamps: Timestamps::default(),
            first,
            size,
            written_len: size,
            is_contiguous: false,
            is_folder: false,
            is_deleted: false,
            parent: None,
            orphan: None,
        }
    }

    /// The number a FAT folder states for its own first cluster, when `entry` is
    /// the one that does.
    fn own_cluster(entry: &RawEntry) -> Option<u64> {
        let first = u32::from(u16_le(entry, 20)?) << 16 | u32::from(u16_le(entry, 26)?);
        entry
            .starts_with(DOT_ENTRY_NAME)
            .then_some(u64::from(first))
    }

    /// Whether its name is that of a picture.
    fn has_image_name(&self) -> bool {
        let name = self.name.as_deref();
        name.is_some_and(|name| Format::of_name(name).is_some())
    }

    /// What a FAT entry says, given those `before` it. `None` for one that is no
    /// file or folder: part of a long name, the label of the volume, or a way
    /// back up.
    fn from_fat(before: &[RawEntry], entry: &RawEntry) -> Option<Self> {
        let attributes = entry[11];
        if attributes & ATTR_VOLUME_ID != 0 || entry[0] == b'.' {
            return None;
        }
        let first = u32::from(u16_le(entry, 20)?) << 16 | u32::from(u16_le(entry, 26)?);
        let size = u64::from(u32_le(entry, 28)?);
        Some(Self {
            name: long_name(before, entry).or_else(|| short_name(entry)),
            timestamps: Timestamps {
                created: dos_time(u16_le(entry, 16)?, u16_le(entry, 14)?, entry[13], 0),
                modified: dos_time(u16_le(entry, 24)?, u16_le(entry, 22)?, 0, 0),
                deleted: None,
            },
            is_folder: attributes & ATTR_DIRECTORY != 0,
            is_deleted: entry[0] == DELETED_MARK,
            ..Self::unnamed(u64::from(first), size)
        })
    }

    /// What a set of exFAT entries says.
    fn from_exfat(set: &[RawEntry]) -> Option<Self> {
        let (file, rest) = set.split_first()?;
        let stream = rest
            .first()
            .filter(|entry| entry[0] | EXFAT_IN_USE_BIT == EXFAT_STREAM_ENTRY)?;
        let name: Vec<u8> = rest
            .iter()
            .filter(|entry| entry[0] | EXFAT_IN_USE_BIT == EXFAT_NAME_ENTRY)
            .flat_map(|entry| entry[2..].iter().copied())
            .collect();
        let size = u64_le(stream, 24)?;
        Some(Self {
            name: utf16le_name(&name, usize::from(stream[3])),
            timestamps: Timestamps {
                created: dos_time(u16_le(file, 10)?, u16_le(file, 8)?, file[20], file[22]),
                modified: dos_time(u16_le(file, 14)?, u16_le(file, 12)?, file[21], file[23]),
                deleted: None,
            },
            written_len: u64_le(stream, 8)?.min(size),
            is_contiguous: stream[1] & 0x02 != 0,
            is_folder: file[4] & ATTR_DIRECTORY != 0,
            is_deleted: file[0] & EXFAT_IN_USE_BIT == 0,
            ..Self::unnamed(u64::from(u32_le(stream, 20)?), size)
        })
    }

    /// The deleted file this was, with its content at `place` when that is
    /// known.
    fn to_known_file(&self, place: Option<ContentLocation>) -> KnownFile {
        let place = place.unwrap_or_default();
        KnownFile {
            name: self.name.clone(),
            folder: None,
            timestamps: self.timestamps,
            size: self.size,
            confidence: match place.extents.len() {
                _ if place.is_recorded => Confidence::FsMetadata,
                1 => Confidence::ContiguousCarve,
                _ => Confidence::Reassembled,
            },
            source_object: Some(self.first),
            extents: place.extents,
        }
    }
}

/// The allocation table, as the runs its chains are made of, by cluster.
#[derive(Default)]
struct AllocationTable(Vec<ChainRun>);

/// Clusters of which each leads to the one after it, and the last to `next`.
struct ChainRun {
    run: Range<u64>,
    /// No cluster at all where a chain ends.
    next: u64,
}

impl AllocationTable {
    /// Adds what the entries say that begin with the one of cluster `first`, which
    /// comes behind those that are there.
    fn add(&mut self, first: u64, links: impl Iterator<Item = u64>) {
        for (cluster, next) in (first..).zip(links) {
            // Zero is a free cluster, and the first two entries are of none.
            if next == 0 || cluster < FIRST_CLUSTER {
                continue;
            }
            match self.0.last_mut() {
                Some(link) if link.next == cluster && link.run.end == cluster => {
                    link.run.end = cluster + 1;
                    link.next = next;
                }
                _ => self.0.push(ChainRun {
                    run: cluster..cluster + 1,
                    next,
                }),
            }
        }
    }

    /// The runs of clusters that the volume records for `needed` clusters of
    /// `file` from its cluster `first` on. No file has a cluster twice, so a
    /// chain that comes back to one ends there.
    fn chain(&self, file: &FileEntry, first: u64, needed: u64) -> impl Iterator<Item = Range<u64>> {
        let is_contiguous = file.is_contiguous;
        let (mut next, mut left) = (first, needed);
        let mut seen = Spans::default();
        iter::from_fn(move || {
            let end = next.saturating_add(left);
            let (run, after) = if is_contiguous {
                (next..end, end)
            } else {
                let after = self.0.partition_point(|link| link.run.start <= next);
                let link = self.0[..after].last();
                let link = link.filter(|link| link.run.contains(&next))?;
                (next..link.run.end.min(end), link.next)
            };
            left -= run.end - run.start;
            next = after;
            seen.insert(run.clone()).then_some(run)
        })
    }
}

/// The long name of the FAT file `entry` is about, from the entries before it:
/// the nearest holds the first part.
///
/// All parts repeat a checksum of the short name. Deleting the file replaced the
/// first character of that name, and the checksum gives it back. Parts that
/// belong to another file give one that the long name does not begin with.
fn long_name(before: &[RawEntry], entry: &RawEntry) -> Option<String> {
    let checksum = before.last().filter(|part| is_long_name_part(part))?[13];
    let name: Vec<u8> = before
        .iter()
        .rev()
        .take(MAX_NAME_ENTRIES)
        .take_while(|part| is_long_name_part(part) && part[13] == checksum)
        .flat_map(|part| [&part[1..11], &part[14..26], &part[28..]].concat())
        .collect();
    let name = utf16le_name(&name, MAX_NAME_CHARS)?;

    // The sum is turned right by one bit before each character is added.
    let first = entry[1..11]
        .iter()
        .rev()
        .fold(checksum, |sum, byte| sum.wrapping_sub(*byte).rotate_left(1));
    let is_own = match name.chars().next() {
        _ if entry[0] != DELETED_MARK => first == entry[0],
        Some(letter) if letter.is_ascii_alphanumeric() => {
            char::from(first) == letter.to_ascii_uppercase()
        }
        _ => first > b' ' && is_short_name_byte(first),
    };
    is_own.then_some(name)
}

/// Whether a FAT entry holds a part of a long name.
fn is_long_name_part(entry: &RawEntry) -> bool {
    entry[11] & 0x3F == ATTR_LONG_NAME
}

/// `entries` without a FAT long name at their start that may have begun before
/// them. Its last part comes first and says that it is the last, until the file
/// is deleted. Then only what fills it up behind the name still does.
fn skip_truncated_name(entries: &[RawEntry]) -> &[RawEntry] {
    let parts = entries.iter().take_while(|entry| is_long_name_part(entry));
    let is_whole = entries.first().is_some_and(|last| match last[0] {
        DELETED_MARK => matches!(last[30..], [0, 0] | [0xFF, 0xFF]),
        number => number & 0x40 != 0,
    });
    if is_whole {
        entries
    } else {
        &entries[parts.count()..]
    }
}

/// The 8.3 name of a FAT entry, with a `_` for the character that the mark of a
/// deleted one replaced.
fn short_name(entry: &RawEntry) -> Option<String> {
    let mut name = [0; 11];
    name.copy_from_slice(&entry[..11]);
    name[0] = match name[0] {
        DELETED_MARK => b'_',
        ESCAPED_E5 => DELETED_MARK,
        first => first,
    };
    // The characters past ASCII depend on the language the system was set to.
    let text = |part: &[u8], is_lower: bool| -> String {
        let part = part.trim_ascii_end().iter().map(|&byte| match byte {
            0x80.. => char::REPLACEMENT_CHARACTER,
            _ if is_lower => char::from(byte.to_ascii_lowercase()),
            _ => char::from(byte),
        });
        part.collect()
    };
    let mut whole = text(&name[..8], entry[12] & 0x08 != 0);
    let extension = text(&name[8..], entry[12] & 0x10 != 0);
    if !extension.is_empty() {
        whole.push('.');
        whole.push_str(&extension);
    }
    (!whole.contains(char::is_control)).then_some(whole)
}

/// Takes a stray folder for one of this volume when most of the pictures that
/// it lists among `lost`, and more than one, are where it says. `whole` tells how
/// long the image there is. Otherwise a few may be there by chance, and would
/// get the names of others.
///
/// A picture whose first cluster was given to another file is not there in
/// either case, so `lost` has none of those.
fn confirm_orphans<'a>(
    lost: impl Iterator<Item = &'a FileEntry>,
    is_ours: &mut [bool],
    mut whole: impl FnMut(&FileEntry) -> Option<u64>,
) {
    let mut seen = vec![(0_usize, 0_usize); is_ours.len()];
    for file in lost.filter(|file| file.has_image_name()) {
        let Some(folder) = file.orphan.filter(|&folder| !is_ours[folder]) else {
            continue;
        };
        // What a phone appends is seldom longer than the picture.
        let is_there = whole(file).is_some_and(|len| len >= file.written_len / 2);
        let (pictures, there) = &mut seen[folder];
        *pictures += 1;
        *there += usize::from(is_there);
    }
    for (is_ours, (pictures, there)) in is_ours.iter_mut().zip(seen) {
        *is_ours |= there > 1 && there > pictures / 2;
    }
}

/// What a folder says is in a cluster, when nothing shows its volume.
///
/// Where the thing itself lies tells how that volume was laid out, but for how
/// large its clusters were, which no entry says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutClue {
    /// The family that the folder is of.
    pub kind: FsKind,
    /// The number of the cluster.
    cluster: u64,
    /// Where the folder lies, or the region of folders that it is in.
    pub folder: ByteOffset,
    /// Bytes of the file that begins in the cluster, or nothing when the folder
    /// itself does. Only one of FAT32 says that.
    pub size: Option<u64>,
}

impl LayoutClue {
    /// How the volume was laid out if the cluster lies at `at`, for each size that
    /// clusters can have. It had the folder in it, so it did not begin behind
    /// that.
    pub fn candidate_layouts(&self, at: ByteOffset) -> impl Iterator<Item = Layout> {
        let Self {
            kind,
            cluster,
            folder,
            ..
        } = *self;
        let before = cluster - FIRST_CLUSTER;
        let layouts =
            cluster_sizes(kind).map_while(move |bytes| Layout::with_cluster_at(before, bytes, at));
        layouts.filter(move |layout| layout.start <= folder)
    }
}

/// The sizes that the clusters of a volume of `kind` can have.
fn cluster_sizes(kind: FsKind) -> impl Iterator<Item = u64> {
    let largest = match kind {
        FsKind::ExFat => MAX_CLUSTER_BYTES,
        _ => MAX_FAT32_CLUSTER_BYTES,
    };
    let sizes = iter::successors(Some(SECTOR as u64), |bytes| bytes.checked_mul(2));
    sizes.take_while(move |bytes| *bytes <= largest)
}

/// What the folders in `sectors` say of the clusters of their volumes.
///
/// A sweep found these sectors ([`is_folder_sector`]). The pictures that they list go to
/// `listed`, with where the sectors begin as the object that tells of them.
///
/// A deleted entry of FAT32 says nothing of clusters here. Windows clears half of
/// its number, and files that were deleted together would all show the same wrong
/// place.
pub fn layout_clues<R: Read + Seek>(
    src: &mut R,
    sectors: ByteRange,
    listed: &mut Vec<KnownFile>,
) -> Vec<LayoutClue> {
    let mut raw = Vec::new();
    let len = sectors.len.min(MAX_FOLDER_BYTES);
    append_zero_filled(src, sectors.start.get(), len, &mut raw);
    let clue = |kind, cluster, folder, size| LayoutClue {
        kind,
        cluster,
        folder,
        size,
    };
    let of_file = |kind, file: &FileEntry| {
        let is_one = !file.is_folder && file.size > 0 && file.written_len == file.size;
        let says = is_one && !(kind == FsKind::Fat32 && file.is_deleted);
        says.then(|| clue(kind, file.first, sectors.start, Some(file.size)))
    };
    let mut clues = Vec::new();
    let entries: &[RawEntry] = raw.as_chunks().0;
    let mut files = Vec::new();
    for (index, sector) in raw.as_chunks::<SECTOR>().0.iter().enumerate() {
        if !holds_entries(FsKind::Fat32, sector) {
            continue;
        }
        let at = ByteOffset::new(sectors.start.get() + (index * SECTOR) as u64);
        let of_sector = SECTOR / size_of::<RawEntry>();
        let first = index * of_sector;
        let itself = FileEntry::own_cluster(&entries[first]);
        clues.extend(itself.map(|cluster| clue(FsKind::Fat32, cluster, at, None)));
        for index in first..first + of_sector {
            if entries[index][0] == 0 {
                break;
            }
            // A long name can begin in the sector before.
            let file = FileEntry::from_fat(&entries[..index], &entries[index]);
            files.extend(file.map(|file| (FsKind::Fat32, file)));
        }
    }
    let sets = exfat_entry_sets(entries).filter_map(FileEntry::from_exfat);
    files.extend(sets.map(|file| (FsKind::ExFat, file)));
    clues.extend(files.iter().filter_map(|(kind, file)| of_file(*kind, file)));
    clues.retain(|clue| clue.cluster >= FIRST_CLUSTER);

    // A file that was moved leaves an entry behind that reads as deleted.
    let kept = files.iter().filter(|(_, file)| !file.is_deleted);
    let kept: HashSet<(u64, u64)> = kept.map(|(_, file)| (file.first, file.size)).collect();
    for (_, file) in files {
        let was_moved = file.is_deleted && kept.contains(&(file.first, file.size));
        let is_one = !file.is_folder && !was_moved;
        if is_one && file.name.as_deref().is_some_and(is_media_name) {
            listed.push(KnownFile {
                source_object: Some(sectors.start.get()),
                ..file.to_known_file(None)
            });
        }
    }
    clues
}

/// Where allocation tables begin of which something is left in `bytes`, and how
/// many entries say so of each.
fn find_table_starts<R: Read + Seek>(src: &mut R, bytes: Range<u64>) -> HashMap<u64, usize> {
    let mut seen = HashMap::new();
    let len = bytes.end.saturating_sub(bytes.start);
    for_each_chunk(src, &[bytes.start], len, SECTOR, |at, piece| {
        let places = (bytes.start + at..).step_by(SECTOR);
        for (at, sector) in places.zip(piece.as_chunks::<SECTOR>().0) {
            if let Some((table, entries)) = table_start_in(at, sector) {
                *seen.entry(table).or_default() += entries;
            }
        }
        true
    });
    seen
}

/// Where the allocation table begins that has the `sector` at `at`, and how many
/// entries of it say so.
///
/// Most clusters lead to the one behind them, and so most entries have the
/// number of the next. That says which entry it is, and how far the first lies
/// before it. No other bytes say the same twice in a row but by chance.
fn table_start_in(at: u64, sector: &[u8; SECTOR]) -> Option<(u64, usize)> {
    let ends = (at..).step_by(size_of::<u32>()).skip(1);
    let begins = sector.as_chunks().0.iter().zip(ends).map(|(entry, end)| {
        let next = u64::from(u32::from_le_bytes(*entry) & FAT32_LINK_MASK);
        let table = end.checked_sub(next * LINK32_BYTES)?;
        (next > FIRST_CLUSTER && table.is_multiple_of(SECTOR as u64)).then_some(table)
    });
    let pairs = begins.clone().zip(begins.clone().skip(1));
    let table = pairs
        .into_iter()
        .find_map(|(one, other)| one.filter(|_| one == other))?;
    let entries = begins.filter(|begin| *begin == Some(table)).count();
    Some((table, entries))
}

/// How many clusters an exFAT volume has at most whose root has `entries`, by the
/// one about the bitmap of those in use. `None` when they have no such entry.
fn cluster_count_by_bitmap(entries: &[RawEntry]) -> Option<u64> {
    let mut used = entries.iter().take_while(|entry| entry[0] != 0);
    let bitmap = used.find(|entry| entry[0] == EXFAT_BITMAP_ENTRY)?;
    let first = u64::from(u32_le(bitmap, 20)?);
    let is_one = first >= FIRST_CLUSTER && bitmap[2..20].iter().all(|byte| *byte == 0);
    let bytes = u64_le(bitmap, 24).filter(|bytes| is_one && *bytes > 0)?;
    bytes.checked_mul(8)
}

/// Whether the sector that `raw` begins with is one of a folder in either
/// family. It says so of any that holds entries of files and nothing else.
#[must_use]
pub fn is_folder_sector(raw: &[u8]) -> bool {
    let Some(sector) = raw.first_chunk::<SECTOR>() else {
        return false;
    };
    // This runs at each sector of the medium, and nearly all end here. A sector
    // can begin with any byte, so a branch on that alone would be guessed wrong
    // half of the time.
    let kind = sector[0] | EXFAT_IN_USE_BIT;
    let [is_file, is_stream, is_name] =
        [EXFAT_FILE_ENTRY, EXFAT_STREAM_ENTRY, EXFAT_NAME_ENTRY].map(|known| kind == known);
    let is_entry = is_file | is_stream | is_name | has_fat_flags(sector);
    if !is_entry || sector[0] == 0 {
        return false;
    }
    holds_entries(FsKind::Fat32, sector) || holds_entries(FsKind::ExFat, sector)
}

/// Whether `sector` begins with entries of this family, and has only empty ones
/// behind them.
fn holds_entries(kind: FsKind, sector: &[u8]) -> bool {
    let (entries, _) = sector.as_chunks::<{ size_of::<RawEntry>() }>();
    let used = entries.iter().take_while(|entry| match kind {
        _ if entry[0] == 0 => false,
        FsKind::ExFat => is_exfat_entry(entry),
        _ => is_fat_entry(entry),
    });
    let used = used.count();
    used > 0 && entries[used..].iter().all(|entry| entry[0] == 0)
}

/// Whether `entry` can be one of an exFAT file. The root has others besides, and
/// is never one of the folders that nothing leads to.
fn is_exfat_entry(entry: &RawEntry) -> bool {
    let is_blank = |mut bytes: Range<usize>| bytes.all(|at| entry[at] == 0);
    // The second byte counts the entries that follow the first of a set. In
    // those it has two flags, about the clusters that only a stream has. What
    // the format reserves is zero. Every file has a name, and no name has a
    // control character.
    match (entry[0] | EXFAT_IN_USE_BIT, entry[1]) {
        (EXFAT_FILE_ENTRY, 2..=18) => is_blank(6..8) && is_blank(25..32),
        (EXFAT_STREAM_ENTRY, 0..=3) => {
            entry[3] > 0 && is_blank(2..3) && is_blank(6..8) && is_blank(16..20)
        }
        (EXFAT_NAME_ENTRY, 0) => u16_le(entry, 2) >= Some(0x20),
        _ => false,
    }
}

/// Whether `entry` can be one of a FAT folder, by the values its fields may
/// have.
fn is_fat_entry(entry: &RawEntry) -> bool {
    if !has_fat_flags(entry) {
        return false;
    }
    let (first, attributes) = (entry[0], entry[11]);
    if attributes == ATTR_LONG_NAME {
        // Its place in the name, of which the last has another bit.
        let is_part = (1..=MAX_NAME_ENTRIES).contains(&usize::from(first & !0x40));
        return entry[26..28] == [0; 2] && (is_part || first == DELETED_MARK);
    }
    let is_time = |at: usize| {
        let time = u16_le(entry, at).unwrap_or(u16::MAX);
        time >> 11 < 24 && (time >> 5) & 0x3F < 60 && time & 0x1F < 30
    };
    let is_date = |at: usize| {
        let date = u16_le(entry, at).unwrap_or(0);
        date == 0 || dos_time(date, 0, 0, 0).is_some()
    };
    let is_name = match entry[..11].trim_ascii_end() {
        b"." | b".." => attributes & ATTR_DIRECTORY != 0,
        name => {
            let is_marked = first == DELETED_MARK || first == ESCAPED_E5;
            let rest = if is_marked { name.get(1..) } else { Some(name) };
            first != b' '
                && rest.is_some_and(|rest| rest.iter().all(|byte| is_short_name_byte(*byte)))
        }
    };
    is_name && is_time(14) && is_time(22) && is_date(16) && is_date(24)
}

/// Whether the attributes of the FAT entry `raw` begins with are ones that
/// exist, and the byte behind them has no bit but the two for lower case.
const fn has_fat_flags(raw: &[u8]) -> bool {
    raw[11] & 0xC0 | raw[12] & !0x18 == 0
}

/// Whether a FAT short name can have this byte in it.
fn is_short_name_byte(byte: u8) -> bool {
    byte >= b' ' && !byte.is_ascii_lowercase() && !b"\"*+,./:;<=>?[\\]|".contains(&byte)
}

/// The sets of entries that describe a file of exFAT each.
///
/// An entry that heads none is passed over by itself. The ones after it may head
/// a set even when it claims them.
fn exfat_entry_sets(entries: &[RawEntry]) -> impl Iterator<Item = &[RawEntry]> {
    let mut left = entries;
    iter::from_fn(move || {
        while let Some(first) = left.first() {
            let set = left
                .get(..=usize::from(first[1]))
                .filter(|set| is_valid_set(set));
            left = &left[set.map_or(1, <[RawEntry]>::len)..];
            if set.is_some() {
                return set;
            }
        }
        None
    })
}

/// Whether `entries` are a file entry with the ones that belong to it, by the
/// checksum over them. Deleting the file changed a bit in the type of each, and
/// left the checksum as it was.
fn is_valid_set(entries: &[RawEntry]) -> bool {
    let is_file = entries[0][0] | EXFAT_IN_USE_BIT == EXFAT_FILE_ENTRY;
    if !is_file
        || entries[1..]
            .iter()
            .any(|entry| entry[0] & EXFAT_SECONDARY_BIT == 0)
    {
        return false;
    }
    let mut sum = 0_u16;
    for (at, byte) in entries.as_flattened().iter().enumerate() {
        // The sum leaves itself out.
        if at == 2 || at == 3 {
            continue;
        }
        let is_type = at % size_of::<RawEntry>() == 0;
        let byte = if is_type {
            byte | EXFAT_IN_USE_BIT
        } else {
            *byte
        };
        sum = sum.rotate_right(1).wrapping_add(u16::from(byte));
    }
    u16_le(&entries[0], 2) == Some(sum)
}

/// A DOS date and time, with the hundredths of a second that some entries add.
/// A date of zero means none was recorded.
///
/// `zone` is how far the clock was ahead of UTC, in quarters of an hour, when
/// its top bit is set. exFAT states it. FAT does not, and its times are taken as
/// UTC.
fn dos_time(date: u16, time: u16, hundredths: u8, zone: u8) -> Option<SystemTime> {
    let days = days_since_epoch(1980 + (date >> 9), (date >> 5) & 0x0F, date & 0x1F)?;
    let seconds = u64::from(time >> 11) * 3600
        + u64::from((time >> 5) & 0x3F) * 60
        + u64::from(time & 0x1F) * 2;
    // Seven bits with a sign, in the top of a byte that has eight.
    let ahead = match zone & 0x80 {
        0 => 0,
        _ => i64::from((zone << 1).cast_signed() >> 1) * 15 * 60,
    };
    let since_epoch = (days * 86_400 + seconds).checked_add_signed(-ahead)?;
    unix_time(Duration::from_secs(since_epoch) + Duration::from_millis(10) * u32::from(hundredths))
}
