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
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{iter, mem};

use super::{
    ExtentBuilder, Files, FsKind, KnownFile, Layout, MAX_EXTENTS_PER_FILE, Origin, PathInterner,
    SECTOR, Volume, is_media_name, read_exact_at, read_zero_filled, readable_blocks,
    readable_chunks, u16_le, u32_le, u64_le, unix_time, utf16le_name,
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
/// each, and files and runs of clusters kept in memory. Real ones stay far
/// below, and what lies past a limit is not reported.
const MAX_FOLDERS: usize = 65_536;
const MAX_FOLDER_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LISTED_FILES: usize = 1 << 20;
const MAX_CHAIN_RUNS: usize = 1 << 20;

/// How often the files not found yet are looked for again, with those found
/// before out of the way. It takes one round for each file that lies around
/// another, which lies around another.
const MAX_SEARCH_ROUNDS: usize = 32;

/// The clusters that the lower half of a FAT32 cluster number tells apart. That
/// half is all that FAT12 and FAT16 have.
const LOW_HALF_VALUES: u64 = 1 << 16;

/// One directory entry. Both families use this size.
type RawEntry = [u8; 32];

const ENTRIES_PER_SECTOR: usize = SECTOR / size_of::<RawEntry>();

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
    table_count: u8,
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

impl Fat {
    /// The volume that the boot sector at `anchor` belongs to; `None` when it is
    /// not one.
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let sector = read_exact_at(src, anchor.get(), SECTOR)?;
        let stated = Self::from_boot_sector(&sector, anchor)?;
        // FAT32 and exFAT keep a copy, and nothing in it says that it is one. The
        // sector itself is before it, or the tables are where they must be for
        // this to be the copy.
        let original_start = anchor.get().checked_sub(stated.backup_offset);
        let original = original_start.and_then(|start| {
            let volume = Self::from_boot_sector(&sector, ByteOffset::new(start))?;
            let is_there = read_exact_at(src, start, SECTOR).as_ref() == Some(&sector);
            (is_there || volume.has_table(src)).then_some(volume)
        });
        let mut volume = original.unwrap_or(stated);
        // A size is the volume's own claim, and the medium may end before.
        let medium_len = src.seek(SeekFrom::End(0)).ok()?;
        let clusters_on_medium =
            medium_len.saturating_sub(volume.data_start) / volume.cluster_bytes;
        volume.cluster_count = volume.cluster_count.min(clusters_on_medium);
        Some(volume)
    }

    /// Interprets `sector` as the boot sector of a volume at `start`.
    #[must_use]
    pub fn from_boot_sector(sector: &[u8], start: ByteOffset) -> Option<Self> {
        let stated = BootSector::parse(sector)?;
        let bytes = |sectors: u64| sectors.checked_mul(stated.sector_bytes);
        let place = |sectors: u64| start.checked_add(bytes(sectors)?);

        let data_sectors = stated.volume_sectors.checked_sub(stated.data_start)?;
        let clusters_that_fit = data_sectors / stated.sectors_per_cluster;
        let kind = stated.kind.or(match clusters_that_fit {
            1..MIN_FAT16_CLUSTERS => Some(FsKind::Fat12),
            MIN_FAT16_CLUSTERS..MIN_FAT32_CLUSTERS => Some(FsKind::Fat16),
            _ => None,
        })?;
        let cluster_bytes =
            bytes(stated.sectors_per_cluster).filter(|bytes| *bytes <= MAX_CLUSTER_BYTES)?;
        let mut volume = Self {
            kind,
            range: ByteRange::new(start, bytes(stated.volume_sectors)?),
            cluster_bytes,
            cluster_count: clusters_that_fit.min(stated.cluster_count.unwrap_or(u64::MAX)),
            data_start: place(stated.data_start)?.get(),
            root: None,
            table_start: place(stated.table_start)?.get(),
            table_bytes: bytes(stated.table_sectors)?,
            table_count: stated.table_count,
            backup_offset: bytes(stated.backup_start)?,
        };
        volume.range.end()?;
        let linked_clusters = volume.link_count().checked_sub(FIRST_CLUSTER)?;
        volume.cluster_count = volume.cluster_count.min(linked_clusters);
        volume.root = if stated.root_sectors > 0 {
            let start = place(stated.data_start - stated.root_sectors)?;
            let area = ByteRange::new(start, bytes(stated.root_sectors)?);
            Some(RootDirectory::Area(area))
        } else {
            let is_cluster = volume.cluster_numbers().contains(&stated.root_cluster);
            is_cluster.then_some(RootDirectory::Cluster(stated.root_cluster))
        };
        volume.root.is_some().then_some(volume)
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
        let start = layout.start.get();
        let cluster_bytes = cluster_sizes(kind).find(|bytes| *bytes == layout.cluster_bytes)?;
        let medium_len = src.seek(SeekFrom::End(0)).ok()?;
        let mut volume = Self {
            kind,
            range: ByteRange::from(start..end.get()),
            cluster_bytes,
            cluster_count: medium_len.checked_sub(start)? / cluster_bytes,
            data_start: start,
            root: None,
            table_start: start,
            table_bytes: 0,
            table_count: 0,
            backup_offset: 0,
        };
        let has_table_pair = volume.find_tables(src);
        let has_bitmap = volume.find_root(src);
        let end = if has_table_pair || has_bitmap {
            let clusters = volume.bytes_of(volume.cluster_numbers());
            clusters.end_saturating()
        } else {
            end
        };
        volume.range = ByteRange::from(volume.table_start..end.get());
        Some(volume)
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

    /// The files of this volume that are gone and those that are not, and where
    /// the medium held them.
    ///
    /// Where an entry does not say how its file went on, the content is looked
    /// for around the clusters of other files, deleted ones included. That takes
    /// knowing which of those lie where, and an image tells: `image_len` says how
    /// long the file is that some extents hold, by the images in it, if all of
    /// the first is there. `images` are the offsets where one may begin, and
    /// `folder_sectors` those that a sweep found to be of folders
    /// ([`is_folder_sector`]), whether anything leads to them or not.
    pub fn recover_deleted<R: Read + Seek>(
        &self,
        src: &mut R,
        folder_sectors: &[ByteRange],
        images: &[ByteOffset],
        image_len: &mut dyn FnMut(&mut R, &[ByteRange]) -> Option<u64>,
        origin: Origin,
    ) -> Files {
        let table = self.read_table(src, origin);
        let mut listing = self.walk_tree(src, table);
        let in_use = listing.clusters.owned.runs();
        let in_use = in_use.map(|run| self.bytes_of(run)).collect();
        self.mark_in_use(src, &mut listing);
        let is_confirmed = self.add_orphans(src, folder_sectors, origin, &mut listing);
        let Listing {
            clusters,
            deleted,
            existing,
            live_contents,
            mut folders,
            orphan_subfolders,
            ..
        } = listing;

        // Windows clears the upper half of the cluster number when it deletes a
        // file from FAT32. It did here when images lie past the clusters that a
        // half can name, and no entry says so. An orphan folder may be of another
        // time than the rest, so it answers for itself.
        let has_full_number = |file: &&FileEntry| file.is_deleted && file.first >= LOW_HALF_VALUES;
        let with_full_numbers = deleted.iter().filter(has_full_number);
        let mut search = ContentSearch {
            volume: self,
            images_by_low_half: self.images_by_low_half(images, &clusters.used),
            folders_with_full_numbers: with_full_numbers.map(|file| file.orphan).collect(),
            clusters,
            is_confirmed,
            image_len: &mut |extents| image_len(src, extents),
        };
        let deleted = search.run(deleted, &live_contents);

        // An orphan folder of the volume before numbers the clusters as that did,
        // and says nothing of the folders here.
        for folder in &orphan_subfolders {
            if search.is_of_this_volume(folder) {
                folders.add(folder);
            }
        }
        let mut into_known = |file: FileEntry, location| {
            let folder = file.parent.and_then(|cluster| folders.path(cluster));
            file.into_known_file(location, folder)
        };
        Files {
            deleted: deleted
                .into_iter()
                .map(|(file, location)| into_known(file, location))
                .collect(),
            existing: existing
                .into_iter()
                .map(|file| {
                    let location = self.existing_content(&file, &search.clusters.table);
                    into_known(file, location)
                })
                .collect(),
            in_use,
        }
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
        let (index, folder) = (self.cluster - FIRST_CLUSTER, self.folder);
        cluster_sizes(self.kind)
            .map_while(move |bytes| Layout::with_cluster_at(index, bytes, at))
            .filter(move |layout| layout.start <= folder)
    }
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
    let start = sectors.start.get();
    let raw = read_zero_filled(src, start, sectors.len.min(MAX_FOLDER_BYTES));
    let entries: &[RawEntry] = raw.as_chunks().0;

    let mut clues = fat_folder_clues(start, entries);
    let mut files: Vec<(FsKind, FileEntry)> = fat_files(entries)
        .map(|file| (FsKind::Fat32, file))
        .collect();
    let sets = exfat_entry_sets(entries).filter_map(FileEntry::from_exfat);
    files.extend(sets.map(|file| (FsKind::ExFat, file)));
    clues.extend(files.iter().filter_map(|(kind, file)| {
        let has_content = !file.is_folder && file.size > 0 && file.written_len == file.size;
        let may_be_half = *kind == FsKind::Fat32 && file.is_deleted;
        (has_content && !may_be_half).then_some(LayoutClue {
            kind: *kind,
            cluster: file.first,
            folder: sectors.start,
            size: Some(file.size),
        })
    }));
    clues.retain(|clue| clue.cluster >= FIRST_CLUSTER);

    // A file that was moved leaves an entry behind that reads as deleted.
    let live = files.iter().filter(|(_, file)| !file.is_deleted);
    let live_contents: HashSet<_> = live.map(|(_, file)| (file.first, file.size)).collect();
    for (_, file) in files {
        let was_moved = file.is_deleted && live_contents.contains(&(file.first, file.size));
        let is_media = !file.is_folder && file.name.as_deref().is_some_and(is_media_name);
        if is_media && !was_moved {
            listed.push(KnownFile {
                source_object: Some(start),
                ..file.into_known_file(None, None)
            });
        }
    }
    clues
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
    let (entries, _) = sector.as_chunks();
    holds_entries(FsKind::Fat32, entries) || holds_entries(FsKind::ExFat, entries)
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
    table_count: u8,
    /// The sectors that the root has before the first cluster, in FAT12 and
    /// FAT16. In the others it begins in the cluster `root`.
    root_sectors: u64,
    root_cluster: u64,
    data_start: u64,
    volume_sectors: u64,
    backup_start: u64,
}

impl BootSector {
    fn parse(sector: &[u8]) -> Option<Self> {
        if u16_le(sector, 510)? != BOOT_SIGNATURE {
            return None;
        }
        let stated = if sector.get(3..11)? == EXFAT_NAME {
            Self::from_exfat(sector)?
        } else {
            Self::from_fat(sector)?
        };
        let is_valid = (512..=4096).contains(&stated.sector_bytes)
            && stated.sector_bytes.is_power_of_two()
            && stated.sectors_per_cluster.is_power_of_two();
        is_valid.then_some(stated)
    }

    fn from_fat(sector: &[u8]) -> Option<Self> {
        let u16_at = |at| u16_le(sector, at).map(u64::from);
        let u32_at = |at| u32_le(sector, at).map(u64::from);

        let sector_bytes = u16_at(11)?;
        let reserved_sectors = u16_at(14)?;
        let table_count = *sector.get(16)?;
        let root_entries = u16_at(17)?;
        // FAT32 sets no entries aside for the root, and its table is too long for
        // the field that the others have for that.
        let is_fat32 = root_entries == 0;
        let is_medium = is_fat32 || matches!(sector.get(21)?, 0xF0 | 0xF8..);
        if sector_bytes == 0
            || reserved_sectors == 0
            || !(1..=4).contains(&table_count)
            || !is_medium
        {
            return None;
        }

        // None of the fields has more than 32 bits, so nothing here comes near the
        // 64 that it is counted in.
        let root_sectors = (root_entries * size_of::<RawEntry>() as u64).div_ceil(sector_bytes);
        let table_sectors = if is_fat32 { u32_at(36)? } else { u16_at(22)? };
        let data_start = reserved_sectors + u64::from(table_count) * table_sectors + root_sectors;
        let short_volume_sectors = u16_at(19)?;
        Some(Self {
            kind: is_fat32.then_some(FsKind::Fat32),
            sector_bytes,
            sectors_per_cluster: u64::from(*sector.get(13)?),
            cluster_count: None,
            table_start: reserved_sectors,
            table_sectors,
            table_count,
            root_sectors,
            root_cluster: u32_at(44)?,
            data_start,
            volume_sectors: if is_fat32 || short_volume_sectors == 0 {
                u32_at(32)?
            } else {
                short_volume_sectors
            },
            backup_start: if is_fat32 { u16_at(50)? } else { 0 },
        })
    }

    fn from_exfat(sector: &[u8]) -> Option<Self> {
        let u32_at = |at| u32_le(sector, at).map(u64::from);
        let power_of_two_at = |at: usize| 1_u64.checked_shl(u32::from(*sector.get(at)?));
        Some(Self {
            kind: Some(FsKind::ExFat),
            sector_bytes: power_of_two_at(108)?,
            sectors_per_cluster: power_of_two_at(109)?,
            cluster_count: Some(u32_at(92)?),
            table_start: u32_at(80)?,
            table_sectors: u32_at(84)?,
            table_count: 1,
            root_sectors: 0,
            root_cluster: u32_at(96)?,
            data_start: u32_at(88)?,
            volume_sectors: u64_le(sector, 72)?,
            backup_start: 12,
        })
    }
}

impl Fat {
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
        let first = self.cluster_at(extent.start.get());
        first..first + extent.len.div_ceil(self.cluster_bytes)
    }

    /// The cluster that the byte `at` is in, which is not before the first.
    const fn cluster_at(&self, at: u64) -> u64 {
        (at - self.data_start) / self.cluster_bytes + FIRST_CLUSTER
    }

    /// The cluster that the link `at` bytes into the allocation table is about.
    const fn cluster_of_link(&self, at: u64) -> u64 {
        at * 8 / self.link_bits()
    }

    /// The number of a cluster that an entry has as `stated`. What FAT32 has for
    /// the upper half, others used for something else.
    const fn cluster_number(&self, stated: u64) -> u64 {
        match self.kind {
            FsKind::Fat12 | FsKind::Fat16 => stated % LOW_HALF_VALUES,
            _ => stated,
        }
    }

    /// The number of the cluster that a FAT folder states for itself, when
    /// `entry` is the one that does.
    fn own_cluster(&self, entry: &RawEntry) -> Option<u64> {
        own_cluster(entry).map(|first| self.cluster_number(first))
    }

    /// Where the copies of the allocation table lie.
    fn table_offsets(&self) -> Vec<u64> {
        let next = |at: &u64| at.checked_add(self.table_bytes);
        iter::successors(Some(self.table_start), next)
            .take(self.table_count.into())
            .collect()
    }

    /// Whether an allocation table begins where this volume has one. Its first
    /// two entries belong to no cluster: one repeats the kind of the medium, and
    /// of the other all bits are set but two that say how the volume was left.
    fn has_table<R: Read + Seek>(&self, src: &mut R) -> bool {
        self.table_offsets().into_iter().any(|at| {
            read_exact_at(src, at, 8).is_some_and(|links| {
                u32_le(&links, 0).is_some_and(|kind| kind | 0xF000_0000 >= 0xFFFF_FFF0)
                    && u32_le(&links, 4).is_some_and(|state| state | 0xFC00_0000 == u32::MAX)
            })
        })
    }
}

impl Fat {
    /// Finds the allocation tables by what is left of any part of them, and says
    /// whether that tells how many clusters there are.
    ///
    /// They lie before the first cluster, and have an entry for each that is
    /// known of. FAT32 has two, one right behind the other.
    fn find_tables<R: Read + Seek>(&mut self, src: &mut R) -> bool {
        let table_bytes_for = |clusters: u64| (clusters + FIRST_CLUSTER) * LINK32_BYTES;
        let searched_bytes = (table_bytes_for(self.cluster_count) * 2 + MAX_ALIGNMENT_BYTES)
            .min(MAX_TABLES_BYTES)
            .min(self.data_start);
        let search_start = (self.data_start - searched_bytes).next_multiple_of(SECTOR as u64);
        let min_table_bytes = table_bytes_for(self.range.len.div_ceil(self.cluster_bytes));

        let mut links_by_start = find_table_starts(src, search_start..self.data_start);
        links_by_start.retain(|start, _| start.saturating_add(min_table_bytes) <= self.data_start);
        let most_linked = links_by_start
            .iter()
            .max_by_key(|&(start, links)| (links, start));
        let Some((&table, _)) = most_linked else {
            return false;
        };

        let bytes_to_data = self.data_start - table;
        let as_first = (table, bytes_to_data / 2);
        let as_second = table
            .checked_sub(bytes_to_data)
            .map(|first| (first, bytes_to_data));
        let is_pair = |(first, len): &(u64, u64)| {
            self.kind == FsKind::Fat32
                && links_by_start.contains_key(first)
                && links_by_start.contains_key(&(first + len))
        };
        let pair = as_second.into_iter().chain([as_first]).find(is_pair);
        (self.table_start, self.table_bytes) = pair.unwrap_or((table, bytes_to_data));
        self.table_count = if pair.is_some() { 2 } else { 1 };
        let linked_clusters = self.link_count().saturating_sub(FIRST_CLUSTER);
        self.cluster_count = self.cluster_count.min(linked_clusters);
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
        let searched_clusters = if is_exfat {
            let bitmap_bytes = self.cluster_count.div_ceil(8).min(MAX_BITMAP_BYTES);
            // Neither of the two fills its last cluster.
            (bitmap_bytes + MAX_UPCASE_BYTES) / self.cluster_bytes + 3
        } else {
            1
        };
        let searched = self.bytes_of(FIRST_CLUSTER..FIRST_CLUSTER + searched_clusters);
        for (at, sector) in readable_blocks::<SECTOR>(src, searched.start.get(), searched.len) {
            if !(at - self.data_start).is_multiple_of(self.cluster_bytes) {
                continue;
            }
            let entries: &[RawEntry] = sector.as_chunks().0;
            let clusters_in_bitmap = if is_exfat {
                cluster_count_by_bitmap(entries)
            } else {
                None
            };
            let is_fat_root = !is_exfat
                && holds_entries(self.kind, entries)
                && self.own_cluster(&entries[0]).is_none();
            if clusters_in_bitmap.is_some() || is_fat_root {
                self.root = Some(RootDirectory::Cluster(self.cluster_at(at)));
                let most_clusters = clusters_in_bitmap.unwrap_or(u64::MAX);
                self.cluster_count = self.cluster_count.min(most_clusters);
                return clusters_in_bitmap.is_some();
            }
        }
        false
    }
}

/// Where allocation tables begin of which something is left in `bytes`, and how
/// many entries say so of each.
fn find_table_starts<R: Read + Seek>(src: &mut R, bytes: Range<u64>) -> HashMap<u64, usize> {
    let mut links_by_start = HashMap::new();
    let len = bytes.end.saturating_sub(bytes.start);
    for (at, sector) in readable_blocks::<SECTOR>(src, bytes.start, len) {
        if let Some((start, links)) = table_start_in(at, &sector) {
            *links_by_start.entry(start).or_default() += links;
        }
    }
    links_by_start
}

/// Where the allocation table begins that has the `sector` at `at`, and how many
/// entries of it say so.
///
/// Most clusters lead to the one behind them, and so most entries have the
/// number of the next. That says which entry it is, and how far the first lies
/// before it. No other bytes say the same twice in a row but by chance.
fn table_start_in(at: u64, sector: &[u8; SECTOR]) -> Option<(u64, usize)> {
    let link_ends = (at..).step_by(size_of::<u32>()).skip(1);
    let links = sector.as_chunks().0.iter().zip(link_ends);
    let starts = links.map(|(link, end)| {
        let next = u64::from(u32::from_le_bytes(*link) & FAT32_LINK_MASK);
        let start = end.checked_sub(next * LINK32_BYTES)?;
        (next > FIRST_CLUSTER && start.is_multiple_of(SECTOR as u64)).then_some(start)
    });
    let mut pairs = starts.clone().zip(starts.clone().skip(1));
    let table = pairs.find_map(|(one, other)| one.filter(|_| one == other))?;
    let links = starts.filter(|start| *start == Some(table)).count();
    Some((table, links))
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

/// The sizes that the clusters of a volume of `kind` can have.
fn cluster_sizes(kind: FsKind) -> impl Iterator<Item = u64> {
    let largest = match kind {
        FsKind::ExFat => MAX_CLUSTER_BYTES,
        _ => MAX_FAT32_CLUSTER_BYTES,
    };
    iter::successors(Some(SECTOR as u64), |bytes| bytes.checked_mul(2))
        .take_while(move |bytes| *bytes <= largest)
}

/// The sectors of `entries` that are of a FAT folder, each with how many entries
/// lie before it.
fn fat_folder_sectors(entries: &[RawEntry]) -> impl Iterator<Item = (usize, &[RawEntry])> {
    let (sectors, _) = entries.as_chunks::<ENTRIES_PER_SECTOR>();
    let sectors = sectors.iter().enumerate();
    sectors
        .filter(|(_, sector)| holds_entries(FsKind::Fat32, *sector))
        .map(|(index, sector)| (index * ENTRIES_PER_SECTOR, sector.as_slice()))
}

/// Where the FAT folders among `entries`, which lie at `start`, say that they are
/// themselves.
fn fat_folder_clues(start: u64, entries: &[RawEntry]) -> Vec<LayoutClue> {
    let clues = fat_folder_sectors(entries).filter_map(|(before, sector)| {
        let at = start + size_of_val(&entries[..before]) as u64;
        Some(LayoutClue {
            kind: FsKind::Fat32,
            cluster: own_cluster(&sector[0])?,
            folder: ByteOffset::new(at),
            size: None,
        })
    });
    clues.collect()
}

/// The files and folders that the FAT folders among `entries` list.
fn fat_files(entries: &[RawEntry]) -> impl Iterator<Item = FileEntry> {
    fat_folder_sectors(entries).flat_map(|(before, sector)| {
        let used = sector.iter().take_while(|entry| entry[0] != 0).count();
        // A long name can begin in the sector before.
        (before..before + used).filter_map(|at| FileEntry::from_fat(&entries[..at], &entries[at]))
    })
}

/// The allocation table, as the runs its chains are made of, by cluster.
#[derive(Default)]
struct AllocationTable {
    runs: Vec<ChainRun>,
}

/// Clusters of which each leads to the one after it, and the last to `next`.
struct ChainRun {
    run: Range<u64>,
    /// No cluster at all where a chain ends.
    next: u64,
}

impl AllocationTable {
    /// Adds what the entries say that begin with the one of cluster `first`, which
    /// comes behind those that are there.
    fn extend_from(&mut self, first: u64, links: impl Iterator<Item = u64>) {
        for (cluster, next) in (first..).zip(links) {
            // Zero is a free cluster, and the first two entries are of none.
            if next == 0 || cluster < FIRST_CLUSTER {
                continue;
            }
            match self.runs.last_mut() {
                Some(last) if last.next == cluster && last.run.end == cluster => {
                    last.run.end = cluster + 1;
                    last.next = next;
                }
                _ => self.runs.push(ChainRun {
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
                let behind = self.runs.partition_point(|link| link.run.start <= next);
                let link = self.runs[..behind].last()?;
                if !link.run.contains(&next) {
                    return None;
                }
                (next..link.run.end.min(end), link.next)
            };
            left -= run.end - run.start;
            next = after;
            seen.insert(run.clone()).then_some(run)
        })
    }
}

impl Fat {
    /// Reads the allocation table of a volume of this `origin`.
    ///
    /// Of a volume of today, any copy that reads has all of it. Of an earlier one
    /// something else can be in the place of either. Then the last copy of a
    /// sector counts that can be one of a table and says anything: formats write
    /// to the front, and to that of the first copy.
    fn read_table<R: Read + Seek>(&self, src: &mut R, origin: Origin) -> AllocationTable {
        let len = (self.cluster_numbers().end * self.link_bits()).div_ceil(8);
        // An entry of FAT12 can go on in the next sector, but for the last of
        // three. All of such a table is in the first piece.
        let unit = match self.kind {
            FsKind::Fat12 => 3 * SECTOR,
            _ => SECTOR,
        };
        match origin {
            Origin::Current => self.read_current_table(src, len, unit),
            Origin::Residual => self.read_residual_table(src, len, unit),
        }
    }

    fn read_current_table<R: Read + Seek>(
        &self,
        src: &mut R,
        len: u64,
        unit: usize,
    ) -> AllocationTable {
        let mut table = AllocationTable::default();
        for (at, links) in readable_chunks(src, self.table_offsets(), len, unit) {
            table.extend_from(self.cluster_of_link(at), self.decode_links(&links));
            if table.runs.len() >= MAX_CHAIN_RUNS {
                break;
            }
        }
        table
    }

    fn read_residual_table<R: Read + Seek>(
        &self,
        src: &mut R,
        len: u64,
        unit: usize,
    ) -> AllocationTable {
        /// How much of one copy is read before the next. A hard disk goes from
        /// one to the other for each.
        const PIECE_BYTES: usize = 1024 * 1024;

        let mut table = AllocationTable::default();
        for start in (0..len).step_by(PIECE_BYTES) {
            let piece_len = (len - start).min(PIECE_BYTES as u64);
            let offsets = self.table_offsets().into_iter();
            let copies =
                offsets.map(|at| read_zero_filled(src, at.saturating_add(start), piece_len));
            let copies: Vec<Vec<u8>> = copies.collect();
            for (index, at) in (start..start + piece_len).step_by(unit).enumerate() {
                let first = self.cluster_of_link(at);
                let last_copy_first = copies.iter().rev();
                let mut sectors = last_copy_first.filter_map(|copy| copy.chunks(unit).nth(index));
                if let Some(links) = sectors.find(|links| self.is_table_sector(first, links)) {
                    table.extend_from(first, self.decode_links(links));
                }
            }
            if table.runs.len() >= MAX_CHAIN_RUNS {
                break;
            }
        }
        table
    }

    /// What the entries of the allocation table in `raw` say, the first of which
    /// begins there. FAT32 reserves the top four bits.
    fn decode_links(&self, raw: &[u8]) -> impl Iterator<Item = u64> + Clone {
        let mask = self.max_link();
        let bits = usize::try_from(self.link_bits()).unwrap_or(32);
        (0..raw.len() * 8 / bits).map(move |index| {
            let at = index * bits;
            let mut link = [0; 4];
            for (byte, held) in link.iter_mut().zip(&raw[at / 8..]) {
                *byte = *held;
            }
            u64::from(u32::from_le_bytes(link) >> (at % 8)) & mask
        })
    }

    /// Whether `raw` can be what the table has from the entry of cluster `first`
    /// on, and says anything.
    fn is_table_sector(&self, first: u64, raw: &[u8]) -> bool {
        let clusters = FIRST_CLUSTER..self.link_count();
        let ends = self.max_link() - 15..;
        let is_link = |next: u64| next == 0 || clusters.contains(&next) || ends.contains(&next);
        let of_no_cluster = usize::try_from(FIRST_CLUSTER.saturating_sub(first)).unwrap_or(0);
        let mut links = self.decode_links(raw).skip(of_no_cluster);
        links.clone().all(is_link) && links.any(|next| next != 0)
    }
}

/// What is known of the clusters of a volume.
#[derive(Default)]
struct ClusterMap {
    table: AllocationTable,
    /// Those that hold something.
    used: Spans,
    /// Those of them that are known to be a file's: one that exists, or a
    /// deleted one that was found in them.
    owned: Spans,
}

/// What the folders of a volume list, and the clusters that this is in.
#[derive(Default)]
struct Listing {
    clusters: ClusterMap,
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

impl Listing {
    fn new(table: AllocationTable) -> Self {
        let clusters = ClusterMap {
            table,
            ..ClusterMap::default()
        };
        Self {
            clusters,
            ..Self::default()
        }
    }

    fn add_file(&mut self, file: FileEntry) {
        let of_its_kind = if file.is_deleted {
            &mut self.deleted
        } else {
            &mut self.existing
        };
        if file.size > 0 {
            of_its_kind.push(file);
        }
    }

    /// How much is held in memory.
    fn len(&self) -> usize {
        self.deleted.len() + self.existing.len() + self.live_contents.len()
    }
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
        if let (Some(name), Some(parent)) = (&folder.name, folder.parent)
            && !folder.is_deleted
        {
            let named = || (name.clone(), parent);
            self.named.entry(folder.first).or_insert_with(named);
        }
    }

    /// The path of the folder that begins in this cluster.
    fn path(&mut self, first: u64) -> Option<Arc<str>> {
        let named = &self.named;
        self.paths.resolve(&first, |first| {
            let (name, parent) = named.get(first)?;
            Some((name.as_str(), *parent))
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

impl Fat {
    /// Reads every folder that can be reached from the root, and settles the
    /// clusters of what they still have.
    fn walk_tree<R: Read + Seek>(&self, src: &mut R, table: AllocationTable) -> Listing {
        let mut listing = Listing::new(table);
        let mut visited = Spans::default();
        let (mut parent, mut entries) = match self.root {
            Some(RootDirectory::Cluster(first)) => {
                let root = FileEntry::unnamed(first, MAX_FOLDER_BYTES);
                self.note_existing(&root, &mut listing);
                let table = &listing.clusters.table;
                (first, self.read_folder(src, &root, table, &mut visited))
            }
            Some(RootDirectory::Area(area)) => {
                let mut entries = Vec::new();
                append_entries(src, area, &mut entries);
                (0, entries)
            }
            None => return listing,
        };
        let root = (String::new(), parent);
        listing.folders.named.insert(parent, root);
        // Breadth first, so a tree that reaches the limit still yields what lies
        // nearest the root, where a person's own folders are.
        let mut queue = VecDeque::new();
        for _ in 0..MAX_FOLDERS {
            if self.kind == FsKind::ExFat && listing.bitmap.is_none() {
                listing.bitmap = self.find_bitmap(&entries);
            }
            for file in self.parse_entries(&entries) {
                let file = FileEntry {
                    parent: Some(parent),
                    ..file
                };
                if !file.is_deleted {
                    self.note_existing(&file, &mut listing);
                }
                if !file.is_folder {
                    listing.add_file(file);
                } else if !file.is_deleted && queue.len() < MAX_FOLDERS {
                    listing.folders.add(&file);
                    queue.push_back(file);
                }
            }
            let has_room = listing.len() < MAX_LISTED_FILES;
            let Some(folder) = queue.pop_front().filter(|_| has_room) else {
                break;
            };
            parent = folder.first;
            entries = self.read_folder(src, &folder, &listing.clusters.table, &mut visited);
        }
        listing
    }

    /// The file that says which clusters are in use, when these `entries` of the
    /// root have it.
    fn find_bitmap(&self, entries: &[RawEntry]) -> Option<FileEntry> {
        let mut entries = entries.iter();
        let bitmap = entries.find(|entry| entry[0] == EXFAT_BITMAP_ENTRY)?;
        let first = u64::from(u32_le(bitmap, 20)?);
        let len = u64_le(bitmap, 24)?.min(self.cluster_count.div_ceil(8));
        Some(FileEntry::unnamed(first, len))
    }

    /// Notes a file or folder that the volume still has, and that the clusters it
    /// is in are no other's.
    fn note_existing(&self, file: &FileEntry, listing: &mut Listing) {
        listing.live_contents.insert((file.first, file.size));
        // It may have more than its size takes, up to where its chain ends.
        let needed = if file.is_contiguous {
            file.size.div_ceil(self.cluster_bytes)
        } else {
            u64::MAX
        };
        let ClusterMap { table, used, owned } = &mut listing.clusters;
        let mut runs = table.chain(file, file.first, needed).peekable();
        // It has the one it begins in, even when the table does not say so.
        let first = file.first..file.first.saturating_add(1);
        let first = runs.peek().is_none().then_some(first);
        for run in first.into_iter().chain(runs) {
            used.insert(run.clone());
            // A chain that leads into another file, or back into itself, is
            // corrupt from there on.
            if !owned.insert(run) {
                break;
            }
        }
    }

    /// The entries of `folder`, up to the one that ends it.
    ///
    /// `visited` holds every cluster this walk has been through. A cluster belongs
    /// to one folder, so a table that puts it in two is corrupt.
    fn read_folder<R: Read + Seek>(
        &self,
        src: &mut R,
        folder: &FileEntry,
        table: &AllocationTable,
        visited: &mut Spans,
    ) -> Vec<RawEntry> {
        // FAT states no size for a folder, and one always has a cluster.
        let stated = folder.is_contiguous.then_some(folder.written_len);
        let size = stated.unwrap_or(u64::MAX).min(MAX_FOLDER_BYTES);
        let runs = table.chain(folder, folder.first, size.div_ceil(self.cluster_bytes));
        let clusters = iter::once(folder.first).chain(runs.flatten().skip(1));

        let mut entries = Vec::new();
        for cluster in clusters {
            let run = cluster..cluster + 1;
            if !self.cluster_numbers().contains(&cluster)
                || !visited.insert(run.clone())
                || append_entries(src, self.bytes_of(run), &mut entries)
            {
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

    /// Adds the clusters that hold something: in exFAT those that the bitmap says,
    /// and in FAT those that the table has an entry for.
    fn mark_in_use<R: Read + Seek>(&self, src: &mut R, listing: &mut Listing) {
        let clusters = &mut listing.clusters;
        if self.kind != FsKind::ExFat {
            for ChainRun { run, .. } in &clusters.table.runs {
                clusters.used.insert(run.clone());
            }
            return;
        }
        let Some(bitmap) = &listing.bitmap else {
            return;
        };
        let location = self.locate_content(bitmap, bitmap.first, clusters);
        // The cluster that the first bit of the next extent is about.
        let mut first = FIRST_CLUSTER;
        for extent in location.unwrap_or_default().extents {
            let start = vec![extent.start.get()];
            for (at, bits) in readable_chunks(src, start, extent.len, SECTOR) {
                clusters.used.insert_bitmap(first + at * 8, 1, &bits);
            }
            first += extent.len * 8;
        }
    }

    /// Adds to the `listing` what those folders list that nothing leads to any
    /// more, and says of each whether it is proven to be one of this volume.
    ///
    /// They lie in clusters that are free. In a residual volume, they can also
    /// lie in those that nothing is known to have: what led there is gone. In one
    /// of today, such a folder is not lost, and was not come to.
    ///
    /// It may be older than the last format, and then it numbers the clusters as
    /// the volume before did. A FAT folder states its own number.
    ///
    /// Whatever wrote to a cluster that still begins with entries, it was no
    /// file. So the clusters of all folders join those that are used.
    fn add_orphans<R: Read + Seek>(
        &self,
        src: &mut R,
        folder_sectors: &[ByteRange],
        origin: Origin,
        listing: &mut Listing,
    ) -> Vec<bool> {
        let data: Range<u64> = self.bytes_of(self.cluster_numbers()).into();
        let clamp_to_data = |&sectors: &ByteRange| {
            let Range { start, end } = sectors.into();
            start.max(data.start)..end.min(data.end)
        };
        let regions = folder_sectors.iter().map(clamp_to_data);
        let regions: Vec<_> = regions.filter(|region| !region.is_empty()).collect();

        let mut is_proven = Vec::new();
        for region in &regions {
            let mut start = region.start;
            while start < region.end {
                let end = region.end.min(start + MAX_FOLDER_BYTES);
                let of_others = match origin {
                    Origin::Current => &listing.clusters.used,
                    Origin::Residual => &listing.clusters.owned,
                };
                for folder in self.find_folders(src, start..end, of_others) {
                    self.list_orphan(&folder, is_proven.len(), listing);
                    is_proven.push(folder.is_proven);
                }
                start = end;
            }
        }

        let next_cluster = |at: u64| (at - data.start).div_ceil(self.cluster_bytes) + FIRST_CLUSTER;
        for region in regions {
            let begun = next_cluster(region.start)..next_cluster(region.end);
            listing.clusters.used.insert(begun);
        }
        is_proven
    }

    /// Adds what the orphan `folder` lists, which is the one at `index` of them.
    fn list_orphan(&self, folder: &OrphanFolder, index: usize, listing: &mut Listing) {
        let entries = match self.kind {
            FsKind::ExFat => folder.entries.as_slice(),
            _ => skip_truncated_name(&folder.entries),
        };
        let listed = listing.deleted.len() + listing.orphan_subfolders.len();
        let room = MAX_LISTED_FILES.saturating_sub(listed);
        for file in self.parse_entries(entries).into_iter().take(room) {
            let file = FileEntry {
                parent: Some(folder.cluster),
                orphan: Some(index),
                ..file
            };
            if file.is_folder {
                listing.orphan_subfolders.push(file);
            } else if file.size > 0 {
                listing.deleted.push(file);
            }
        }
    }

    /// The folders in `sectors`, which are some. The clusters `of_others` are left
    /// out.
    fn find_folders<R: Read + Seek>(
        &self,
        src: &mut R,
        sectors: Range<u64>,
        of_others: &Spans,
    ) -> Vec<OrphanFolder> {
        let mut found: Vec<OrphanFolder> = Vec::new();
        // Whether the last folder goes on in the next sector.
        let mut goes_on = false;
        for cluster in self.cluster_at(sectors.start)..=self.cluster_at(sectors.end - 1) {
            if of_others.contains(cluster) {
                goes_on = false;
                continue;
            }
            let Range { start, end } = self.bytes_of(cluster..cluster + 1).into();
            let (from, end) = (start.max(sectors.start), end.min(sectors.end));
            for (at, sector) in readable_blocks::<SECTOR>(src, from, end - from) {
                let entries: &[RawEntry] = sector.as_chunks().0;
                if !holds_entries(self.kind, entries) {
                    goes_on = false;
                    continue;
                }
                let stated = self.own_cluster(&entries[0]);
                if !goes_on || stated.is_some() {
                    found.push(OrphanFolder {
                        cluster,
                        is_proven: at == start && stated == Some(cluster),
                        entries: Vec::new(),
                    });
                }
                let used = entries.iter().take_while(|entry| entry[0] != 0).count();
                goes_on = used == entries.len();
                if let Some(folder) = found.last_mut() {
                    folder.entries.extend_from_slice(&entries[..used]);
                }
            }
        }
        found
    }
}

/// Adds the entries in `held` to those of its folder, up to the one that ends
/// it, and says whether that is there.
fn append_entries<R: Read + Seek>(
    src: &mut R,
    held: ByteRange,
    entries: &mut Vec<RawEntry>,
) -> bool {
    for (_, chunk) in readable_chunks(src, vec![held.start.get()], held.len, SECTOR) {
        let (chunk, _) = chunk.as_chunks();
        let used = chunk.iter().take_while(|entry: &&RawEntry| entry[0] != 0);
        let used = used.count();
        entries.extend_from_slice(&chunk[..used]);
        if used < chunk.len() {
            return true;
        }
    }
    false
}

/// Where the content of a file lies.
#[derive(Default)]
struct ContentLocation {
    extents: Vec<ByteRange>,
    /// Whether the volume says so, for all of it.
    is_recorded: bool,
}

impl Fat {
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
        let mut content = self.recorded_content(file, &recorded);
        let is_recorded = content.is_complete();
        content.append(self.bytes_of(self.clusters_behind(&recorded, file.first)));
        Some(ContentLocation {
            extents: content.extents,
            is_recorded,
        })
    }

    /// The clusters past the first 65,536 where an image may begin and that no
    /// file uses, each behind the lower half of its number. Only FAT32 states
    /// those numbers in halves.
    fn images_by_low_half(&self, images: &[ByteOffset], used: &Spans) -> BTreeSet<(u64, u64)> {
        if self.kind != FsKind::Fat32 {
            return BTreeSet::new();
        }
        let clusters = images.iter().filter_map(|at| {
            let skip = at.get().checked_sub(self.data_start)?;
            let cluster = skip / self.cluster_bytes + FIRST_CLUSTER;
            let can_begin = skip.is_multiple_of(self.cluster_bytes)
                && cluster >= LOW_HALF_VALUES
                && self.cluster_numbers().contains(&cluster)
                && !used.contains(cluster);
            can_begin.then_some((cluster % LOW_HALF_VALUES, cluster))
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
        if !self.cluster_numbers().contains(&first) {
            return None;
        }
        let recorded = self.recorded_runs(file, first, &clusters.table);
        if clusters.used.contains(first) {
            self.content_never_freed(file, &recorded, clusters)
        } else {
            Some(self.content_around_others(file, first, &recorded, &clusters.used))
        }
    }

    /// The content of a file whose first cluster is in use. Either none was ever
    /// freed, or that cluster is another file's.
    fn content_never_freed(
        &self,
        file: &FileEntry,
        recorded: &[Range<u64>],
        clusters: &ClusterMap,
    ) -> Option<ContentLocation> {
        let is_held = |run: &Range<u64>| {
            clusters.used.next_uncovered(run.start) >= run.end
                && !clusters.owned.overlaps(run.clone())
        };
        let content = self.recorded_content(file, recorded);
        let is_whole = content.is_complete() && recorded.iter().all(is_held);
        is_whole.then_some(ContentLocation {
            extents: content.extents,
            is_recorded: true,
        })
    }

    /// The content of a file in clusters that are not `used`, first in those that
    /// are `recorded` and then in the next.
    fn content_around_others(
        &self,
        file: &FileEntry,
        first: u64,
        recorded: &[Range<u64>],
        used: &Spans,
    ) -> ContentLocation {
        let mut content = ExtentBuilder::new(file.written_len);
        for run in recorded {
            let end = run.end.min(used.next_covered(run.start));
            content.append(self.bytes_of(run.start..end));
            if end < run.end {
                // That cluster was given to another file, and where this one
                // went on from there is not known.
                return ContentLocation {
                    extents: content.extents,
                    is_recorded: true,
                };
            }
        }
        let is_recorded = content.is_complete();
        for free in used.gaps_in(self.clusters_behind(recorded, first)) {
            if content.is_complete() || content.extents.len() >= MAX_EXTENTS_PER_FILE {
                break;
            }
            content.append(self.bytes_of(free));
        }
        ContentLocation {
            extents: content.extents,
            is_recorded,
        }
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
        runs.take(MAX_EXTENTS_PER_FILE).collect()
    }

    /// As much of `file` as lies in the `recorded` runs of clusters.
    fn recorded_content(&self, file: &FileEntry, recorded: &[Range<u64>]) -> ExtentBuilder {
        let mut content = ExtentBuilder::new(file.written_len);
        for run in recorded {
            content.append(self.bytes_of(run.clone()));
        }
        content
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
}

/// What is taken for proof that a file lay somewhere, the strictest first. Each
/// adds to what the ones before accept.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Proof {
    /// An image of the very length, where the entry says.
    ExactLength,
    /// One in another cluster whose number has the lower half it says.
    ExactLengthAtLowHalf,
    /// An image where the entry says that is shorter than the file. Many phones
    /// append data to theirs. A number of which half is gone proves too little
    /// for this, and so does one that may be of another volume.
    ShorterImage,
}

/// The search for the content of deleted files. Each that is found is out of the
/// way of the others.
struct ContentSearch<'a> {
    volume: &'a Fat,
    clusters: ClusterMap,
    images_by_low_half: BTreeSet<(u64, u64)>,
    /// The orphan folders, and all others together, that have an entry which was
    /// deleted with all of its cluster number.
    folders_with_full_numbers: HashSet<Option<usize>>,
    /// Which of the orphan folders are of this volume.
    is_confirmed: Vec<bool>,
    image_len: &'a mut dyn FnMut(&[ByteRange]) -> Option<u64>,
}

impl ContentSearch<'_> {
    fn run(
        &mut self,
        mut files: Vec<FileEntry>,
        live_contents: &HashSet<(u64, u64)>,
    ) -> Vec<(FileEntry, Option<ContentLocation>)> {
        // Moving a file leaves an entry behind as well. Half a number does not say
        // whether that is what happened.
        let was_moved = |file: &FileEntry| live_contents.contains(&(file.first, file.size));
        files.retain(|file| self.has_half_number(file) || !was_moved(file));
        // When several entries state one place, the last to have it is the one
        // that the image there fits best.
        files.sort_by_key(|file| file.size);

        let mut found = Vec::new();
        let mut rounds_left = MAX_SEARCH_ROUNDS;
        for proof in [
            Proof::ExactLength,
            Proof::ExactLengthAtLowHalf,
            Proof::ShorterImage,
        ] {
            let mut finds_more = true;
            while finds_more && rounds_left > 0 {
                rounds_left -= 1;
                finds_more = self.run_round(proof, &mut files, &mut found);
            }
        }

        // What is left is no image, or not all of it is there. An entry may also
        // be older than that of the file found in its place.
        files.retain(|file| !was_moved(file));
        found.extend(files.into_iter().map(|file| {
            let location = if self.has_reliable_number(&file) {
                self.volume
                    .locate_content(&file, file.first, &self.clusters)
            } else {
                None
            };
            (file, location)
        }));
        found
    }

    /// Moves the files that this `proof` shows to those that are `found`, and says
    /// whether there was any.
    fn run_round(
        &mut self,
        proof: Proof,
        files: &mut Vec<FileEntry>,
        found: &mut Vec<(FileEntry, Option<ContentLocation>)>,
    ) -> bool {
        if proof == Proof::ShorterImage {
            self.confirm_orphans(files);
        }
        let found_before = found.len();
        for file in mem::take(files) {
            if let Some(location) = self.locate(&file, proof) {
                self.claim(&file, &location);
                found.push((file, Some(location)));
            } else {
                files.push(file);
            }
        }
        found.len() > found_before
    }

    fn locate(&mut self, file: &FileEntry, proof: Proof) -> Option<ContentLocation> {
        let accepts_shorter = proof == Proof::ShorterImage && self.has_reliable_number(file);
        let accepts_others = proof >= Proof::ExactLengthAtLowHalf && self.has_half_number(file);
        let with_low_half = (file.first, 0)..=(file.first, u64::MAX);
        let others = self.images_by_low_half.range(with_low_half);
        let others = others
            .map(|&(_, first)| first)
            .take_while(|_| accepts_others);
        iter::once(file.first).chain(others).find_map(|first| {
            let location = self.volume.locate_content(file, first, &self.clusters)?;
            let len = (self.image_len)(&location.extents)?;
            (len == file.written_len || accepts_shorter).then_some(location)
        })
    }

    fn claim(&mut self, file: &FileEntry, location: &ContentLocation) {
        if let Some(folder) = file.orphan {
            self.is_confirmed[folder] = true;
        }
        for &extent in &location.extents {
            let run = self.volume.clusters_of(extent);
            self.clusters.used.insert(run.clone());
            self.clusters.owned.insert(run);
        }
    }

    /// Takes an orphan folder for one of this volume when most of the pictures
    /// that it lists, and more than one, are where it says. Otherwise a few may be
    /// there by chance, and would get the names of others.
    ///
    /// A picture whose first cluster was given to another file is not there in
    /// either case, so those do not count.
    fn confirm_orphans(&mut self, files: &[FileEntry]) {
        let mut counts = vec![(0_usize, 0_usize); self.is_confirmed.len()];
        for file in files {
            let Some(folder) = file.orphan.filter(|&folder| !self.is_confirmed[folder]) else {
                continue;
            };
            if !file.has_image_name() || self.clusters.owned.contains(file.first) {
                continue;
            }
            let location = self.volume.locate_content(file, file.first, &self.clusters);
            let len = location.and_then(|location| (self.image_len)(&location.extents));
            let (listed, present) = &mut counts[folder];
            *listed += 1;
            // What a phone appends is seldom longer than the picture.
            *present += usize::from(len.is_some_and(|len| len >= file.written_len / 2));
        }
        for (is_confirmed, (listed, present)) in self.is_confirmed.iter_mut().zip(counts) {
            *is_confirmed |= present > 1 && present > listed / 2;
        }
    }

    /// Whether the entry has only the lower half of the number of its first
    /// cluster.
    fn has_half_number(&self, file: &FileEntry) -> bool {
        file.is_deleted
            && !self.images_by_low_half.is_empty()
            && !self.folders_with_full_numbers.contains(&file.orphan)
    }

    /// Whether the number of its first cluster is whole and of this volume.
    fn has_reliable_number(&self, file: &FileEntry) -> bool {
        !self.has_half_number(file) && self.is_of_this_volume(file)
    }

    fn is_of_this_volume(&self, file: &FileEntry) -> bool {
        file.orphan.is_none_or(|folder| self.is_confirmed[folder])
    }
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
            ..Self::unnamed(first_cluster(entry), size)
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

    /// The file this was, with its content at `location` when that is known.
    fn into_known_file(
        self,
        location: Option<ContentLocation>,
        folder: Option<Arc<str>>,
    ) -> KnownFile {
        let ContentLocation {
            extents,
            is_recorded,
        } = location.unwrap_or_default();
        KnownFile {
            name: self.name,
            folder,
            timestamps: self.timestamps,
            size: self.size,
            confidence: match extents.len() {
                _ if is_recorded => Confidence::FsMetadata,
                1 => Confidence::ContiguousCarve,
                _ => Confidence::Reassembled,
            },
            source_object: Some(self.first),
            extents,
        }
    }
}

/// The first cluster that a FAT entry states, in two halves.
fn first_cluster(entry: &RawEntry) -> u64 {
    let first = u32::from_le_bytes([entry[26], entry[27], entry[20], entry[21]]);
    u64::from(first)
}

/// The number a FAT folder states for its own first cluster, when `entry` is the
/// one that does.
fn own_cluster(entry: &RawEntry) -> Option<u64> {
    let is_own = entry.starts_with(DOT_ENTRY_NAME);
    is_own.then(|| first_cluster(entry))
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

/// Whether these `entries` of a sector are of this family, but for empty ones at
/// the end.
fn holds_entries(kind: FsKind, entries: &[RawEntry]) -> bool {
    let is_valid = match kind {
        FsKind::ExFat => is_exfat_entry,
        _ => is_fat_entry,
    };
    let used = entries
        .iter()
        .take_while(|entry| entry[0] != 0 && is_valid(entry));
    let used = used.count();
    used > 0 && entries[used..].iter().all(|entry| entry[0] == 0)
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
    const CHECKSUM: Range<usize> = 2..4;

    let is_file = entries[0][0] | EXFAT_IN_USE_BIT == EXFAT_FILE_ENTRY;
    let mut others = entries[1..].iter();
    if !is_file || others.any(|entry| entry[0] & EXFAT_SECONDARY_BIT == 0) {
        return false;
    }
    let mut sum = 0_u16;
    for (at, byte) in entries.as_flattened().iter().enumerate() {
        if CHECKSUM.contains(&at) {
            continue;
        }
        let is_type = at % size_of::<RawEntry>() == 0;
        let in_use = if is_type { EXFAT_IN_USE_BIT } else { 0 };
        sum = sum.rotate_right(1).wrapping_add((byte | in_use).into());
    }
    u16_le(&entries[0], CHECKSUM.start) == Some(sum)
}
