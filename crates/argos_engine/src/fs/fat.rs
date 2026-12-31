use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{iter, mem};

use super::{
    BOOT_SIGNATURE, ExtentBuilder, Files, FsKind, KnownFile, Layout, MAX_EXTENTS_PER_FILE, Origin,
    PathInterner, SECTOR, Volume, is_media_name, read_exact_at, read_zero_filled, readable_blocks,
    readable_chunks, u16_le, u32_le, u64_le, unix_time, utf16le_name,
};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Format, Spans, Timestamps, days_since_epoch,
};

const EXFAT_NAME: &[u8; 8] = b"EXFAT   ";

const DELETED_MARK: u8 = 0xE5;
const ESCAPED_E5: u8 = 0x05;
const DOT_ENTRY_NAME: &[u8; 11] = b".          ";
const LAST_NAME_PART_BIT: u8 = 0x40;
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_LONG_NAME: u8 = 0x0F;

const EXFAT_BITMAP_ENTRY: u8 = 0x81;
const EXFAT_FILE_ENTRY: u8 = 0x85;
const EXFAT_STREAM_ENTRY: u8 = 0xC0;
const EXFAT_NAME_ENTRY: u8 = 0xC1;
const EXFAT_IN_USE_BIT: u8 = 0x80;
const EXFAT_SECONDARY_BIT: u8 = 0x40;

const MAX_NAME_ENTRIES: usize = 20;
const MAX_NAME_CHARS: usize = 255;

const LINK32_BYTES: u64 = 4;
const FAT32_LINK_MASK: u32 = 0x0FFF_FFFF;

const MIN_FAT16_CLUSTERS: u64 = 4085;
const MIN_FAT32_CLUSTERS: u64 = 65_525;
const FIRST_CLUSTER: u64 = 2;
const LOW_HALF_VALUES: u64 = 1 << 16;

const MAX_CLUSTER_BYTES: u64 = 32 * 1024 * 1024;
const MAX_FAT32_CLUSTER_BYTES: u64 = 128 * 4096;
const MAX_TABLES_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ALIGNMENT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_BITMAP_BYTES: u64 = 16 * 1024 * 1024;
const MAX_UPCASE_BYTES: u64 = 128 * 1024;

const MAX_FOLDERS: usize = 65_536;
const MAX_FOLDER_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LISTED_FILES: usize = 1 << 20;
const MAX_CHAIN_RUNS: usize = 1 << 20;
const MAX_SEARCH_ROUNDS: usize = 32;

type RawEntry = [u8; 32];
const ENTRIES_PER_SECTOR: usize = SECTOR / size_of::<RawEntry>();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fat {
    pub kind: FsKind,
    range: ByteRange,
    cluster_bytes: u64,
    cluster_count: u64,
    data_start: u64,
    root: Option<RootDirectory>,
    table_start: u64,
    table_bytes: u64,
    table_count: u8,
    backup_offset: u64,
}

#[derive(Debug)]
pub struct ImageLookup<'a, F> {
    pub starts: &'a [ByteOffset],
    pub whole_len: F,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootDirectory {
    Cluster(u64),
    Area(ByteRange),
}

impl Fat {
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let sector = read_exact_at(src, anchor.get(), SECTOR)?;
        let stated = Self::from_boot_sector(&sector, anchor)?;
        let original_start = anchor.get().checked_sub(stated.backup_offset);
        let original = original_start.and_then(|start| {
            let volume = Self::from_boot_sector(&sector, ByteOffset::new(start))?;
            let is_there = read_exact_at(src, start, SECTOR).as_ref() == Some(&sector);
            (is_there || volume.has_table(src)).then_some(volume)
        });
        let mut volume = original.unwrap_or(stated);
        let medium_len = src.seek(SeekFrom::End(0)).ok()?;
        let clusters_on_medium =
            medium_len.saturating_sub(volume.data_start) / volume.cluster_bytes;
        volume.cluster_count = volume.cluster_count.min(clusters_on_medium);
        Some(volume)
    }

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

    #[must_use]
    pub fn volume(&self) -> Volume {
        let start = self.range.start;
        Volume {
            allocation_offset: self.data_start - start.get(),
            ..Volume::residual(self.kind, start, self.range.len, self.cluster_bytes)
        }
    }

    pub fn recover_deleted<R, F>(
        &self,
        src: &mut R,
        folder_sectors: &[ByteRange],
        mut images: ImageLookup<'_, F>,
        origin: Origin,
    ) -> Files
    where
        R: Read + Seek,
        F: FnMut(&mut R, &[ByteRange]) -> Option<u64>,
    {
        let table = self.read_table(src, origin);
        let mut listing = self.walk_tree(src, table);
        let owned = listing.clusters.owned.runs();
        let in_use = owned.map(|run| self.bytes_of(run)).collect();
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

        let has_full_number = |file: &&FileEntry| file.is_deleted && file.first >= LOW_HALF_VALUES;
        let with_full_numbers = deleted.iter().filter(has_full_number);
        let mut search = ContentSearch {
            volume: self,
            images_by_low_half: self.images_by_low_half(images.starts, &clusters.used),
            folders_with_full_numbers: with_full_numbers.map(|file| file.orphan).collect(),
            clusters,
            is_confirmed,
            image_len: &mut |extents| (images.whole_len)(src, extents),
        };
        let deleted = search.run(deleted, &live_contents);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutClue {
    pub kind: FsKind,
    cluster: u64,
    pub folder: ByteOffset,
    pub size: Option<u64>,
}

impl LayoutClue {
    pub fn candidate_layouts(&self, at: ByteOffset) -> impl Iterator<Item = Layout> {
        let index = self.cluster - FIRST_CLUSTER;
        let folder = self.folder;
        cluster_sizes(self.kind)
            .map_while(move |bytes| Layout::with_cluster_at(index, bytes, at))
            .filter(move |layout| layout.start <= folder)
    }
}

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
    let sets = exfat_entry_sets(entries)
        .filter_map(FileEntry::from_exfat)
        .map(|file| (FsKind::ExFat, file));
    files.extend(sets);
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

#[must_use]
pub fn is_folder_sector(raw: &[u8]) -> bool {
    let Some(sector) = raw.first_chunk::<SECTOR>() else {
        return false;
    };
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

struct BootSector {
    kind: Option<FsKind>,
    sector_bytes: u64,
    sectors_per_cluster: u64,
    cluster_count: Option<u64>,
    table_start: u64,
    table_sectors: u64,
    table_count: u8,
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
        let is_fat32 = root_entries == 0;
        let is_medium = is_fat32 || matches!(sector.get(21)?, 0xF0 | 0xF8..);
        if sector_bytes == 0
            || reserved_sectors == 0
            || !(1..=4).contains(&table_count)
            || !is_medium
        {
            return None;
        }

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
    const fn link_count(&self) -> u64 {
        self.table_bytes * 8 / self.link_bits()
    }

    const fn link_bits(&self) -> u64 {
        match self.kind {
            FsKind::Fat12 => 12,
            FsKind::Fat16 => 16,
            _ => 32,
        }
    }

    const fn max_link(&self) -> u64 {
        match self.kind {
            FsKind::Fat12 => 0xFFF,
            FsKind::Fat16 => 0xFFFF,
            FsKind::ExFat => u32::MAX as u64,
            _ => FAT32_LINK_MASK as u64,
        }
    }

    const fn cluster_numbers(&self) -> Range<u64> {
        FIRST_CLUSTER..self.cluster_count + FIRST_CLUSTER
    }

    fn bytes_of(&self, run: Range<u64>) -> ByteRange {
        let numbers = self.cluster_numbers();
        let first = run.start.clamp(numbers.start, numbers.end);
        let end = run.end.clamp(first, numbers.end);
        let at = self.data_start + (first - FIRST_CLUSTER) * self.cluster_bytes;
        ByteRange::new(ByteOffset::new(at), (end - first) * self.cluster_bytes)
    }

    fn clusters_of(&self, extent: ByteRange) -> Range<u64> {
        let first = self.cluster_at(extent.start.get());
        first..first + extent.len.div_ceil(self.cluster_bytes)
    }

    const fn cluster_at(&self, at: u64) -> u64 {
        (at - self.data_start) / self.cluster_bytes + FIRST_CLUSTER
    }

    const fn cluster_of_link(&self, at: u64) -> u64 {
        at * 8 / self.link_bits()
    }

    const fn cluster_number(&self, stated: u64) -> u64 {
        match self.kind {
            FsKind::Fat12 | FsKind::Fat16 => stated % LOW_HALF_VALUES,
            _ => stated,
        }
    }

    fn own_cluster(&self, entry: &RawEntry) -> Option<u64> {
        own_cluster(entry).map(|first| self.cluster_number(first))
    }

    fn table_offsets(&self) -> Vec<u64> {
        let next = |at: &u64| at.checked_add(self.table_bytes);
        iter::successors(Some(self.table_start), next)
            .take(self.table_count.into())
            .collect()
    }

    fn has_table<R: Read + Seek>(&self, src: &mut R) -> bool {
        let begins_table = |links: Vec<u8>| {
            let (media_link, state_link) = (u32_le(&links, 0), u32_le(&links, 4));
            media_link.is_some_and(|link| link | 0xF000_0000 >= 0xFFFF_FFF0)
                && state_link.is_some_and(|link| link | 0xFC00_0000 == u32::MAX)
        };
        self.table_offsets()
            .into_iter()
            .any(|at| read_exact_at(src, at, 8).is_some_and(begins_table))
    }
}

impl Fat {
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

    fn find_root<R: Read + Seek>(&mut self, src: &mut R) -> bool {
        let is_exfat = self.kind == FsKind::ExFat;
        let searched_clusters = if is_exfat {
            let bitmap_bytes = self.cluster_count.div_ceil(8).min(MAX_BITMAP_BYTES);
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

fn table_start_in(at: u64, sector: &[u8; SECTOR]) -> Option<(u64, usize)> {
    let link_ends = (at..).step_by(size_of::<u32>()).skip(1);
    let starts = sector
        .as_chunks()
        .0
        .iter()
        .zip(link_ends)
        .map(|(link, end)| {
            let next = u64::from(u32::from_le_bytes(*link) & FAT32_LINK_MASK);
            let start = end.checked_sub(next * LINK32_BYTES)?;
            (next > FIRST_CLUSTER && start.is_multiple_of(SECTOR as u64)).then_some(start)
        });
    let table = starts
        .clone()
        .zip(starts.clone().skip(1))
        .find_map(|(one, other)| one.filter(|_| one == other))?;
    let links = starts.filter(|start| *start == Some(table)).count();
    Some((table, links))
}

fn cluster_count_by_bitmap(entries: &[RawEntry]) -> Option<u64> {
    let bitmap = entries
        .iter()
        .take_while(|entry| entry[0] != 0)
        .find(|entry| entry[0] == EXFAT_BITMAP_ENTRY)?;
    let first = u64::from(u32_le(bitmap, 20)?);
    let is_one = first >= FIRST_CLUSTER && bitmap[2..20].iter().all(|byte| *byte == 0);
    let bytes = u64_le(bitmap, 24).filter(|bytes| is_one && *bytes > 0)?;
    bytes.checked_mul(8)
}

fn cluster_sizes(kind: FsKind) -> impl Iterator<Item = u64> {
    let largest = match kind {
        FsKind::ExFat => MAX_CLUSTER_BYTES,
        _ => MAX_FAT32_CLUSTER_BYTES,
    };
    iter::successors(Some(SECTOR as u64), |bytes| bytes.checked_mul(2))
        .take_while(move |bytes| *bytes <= largest)
}

fn fat_folder_sectors(entries: &[RawEntry]) -> impl Iterator<Item = (usize, &[RawEntry])> {
    let (sectors, _) = entries.as_chunks::<ENTRIES_PER_SECTOR>();
    sectors
        .iter()
        .enumerate()
        .filter(|(_, sector)| holds_entries(FsKind::Fat32, *sector))
        .map(|(index, sector)| (index * ENTRIES_PER_SECTOR, sector.as_slice()))
}

fn fat_folder_clues(start: u64, entries: &[RawEntry]) -> Vec<LayoutClue> {
    fat_folder_sectors(entries)
        .filter_map(|(before, sector)| {
            let at = start + size_of_val(&entries[..before]) as u64;
            Some(LayoutClue {
                kind: FsKind::Fat32,
                cluster: own_cluster(&sector[0])?,
                folder: ByteOffset::new(at),
                size: None,
            })
        })
        .collect()
}

fn fat_files(entries: &[RawEntry]) -> impl Iterator<Item = FileEntry> {
    fat_folder_sectors(entries).flat_map(|(before, sector)| {
        let used = sector.iter().take_while(|entry| entry[0] != 0).count();
        (before..before + used).filter_map(|at| FileEntry::from_fat(&entries[..at], &entries[at]))
    })
}

#[derive(Default)]
struct AllocationTable {
    runs: Vec<ChainRun>,
}

struct ChainRun {
    run: Range<u64>,
    next: u64,
}

impl AllocationTable {
    fn extend_from(&mut self, first: u64, links: impl Iterator<Item = u64>) {
        for (cluster, next) in (first..).zip(links) {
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
    fn read_table<R: Read + Seek>(&self, src: &mut R, origin: Origin) -> AllocationTable {
        let len = (self.cluster_numbers().end * self.link_bits()).div_ceil(8);
        let whole_links_bytes = match self.kind {
            FsKind::Fat12 => 3 * SECTOR,
            _ => SECTOR,
        };
        match origin {
            Origin::Current => self.read_current_table(src, len, whole_links_bytes),
            Origin::Residual => self.read_residual_table(src, len, whole_links_bytes),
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
        const PIECE_BYTES: usize = 1024 * 1024;

        let mut table = AllocationTable::default();
        for start in (0..len).step_by(PIECE_BYTES) {
            let piece_len = (len - start).min(PIECE_BYTES as u64);
            let copies: Vec<Vec<u8>> = self
                .table_offsets()
                .into_iter()
                .map(|at| read_zero_filled(src, at.saturating_add(start), piece_len))
                .collect();
            for (index, at) in (start..start + piece_len).step_by(unit).enumerate() {
                let first = self.cluster_of_link(at);
                let links = copies
                    .iter()
                    .rev()
                    .filter_map(|copy| copy.chunks(unit).nth(index))
                    .find(|links| self.is_table_sector(first, links));
                if let Some(links) = links {
                    table.extend_from(first, self.decode_links(links));
                }
            }
            if table.runs.len() >= MAX_CHAIN_RUNS {
                break;
            }
        }
        table
    }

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

    fn is_table_sector(&self, first: u64, raw: &[u8]) -> bool {
        let clusters = FIRST_CLUSTER..self.link_count();
        let ends = self.max_link() - 15..;
        let is_link = |next: u64| next == 0 || clusters.contains(&next) || ends.contains(&next);
        let of_no_cluster = usize::try_from(FIRST_CLUSTER.saturating_sub(first)).unwrap_or(0);
        let mut links = self.decode_links(raw).skip(of_no_cluster);
        links.clone().all(is_link) && links.any(|next| next != 0)
    }
}

#[derive(Default)]
struct ClusterMap {
    table: AllocationTable,
    used: Spans,
    owned: Spans,
}

#[derive(Default)]
struct Listing {
    clusters: ClusterMap,
    deleted: Vec<FileEntry>,
    existing: Vec<FileEntry>,
    live_contents: HashSet<(u64, u64)>,
    folders: FolderTree,
    orphan_subfolders: Vec<FileEntry>,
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

    fn len(&self) -> usize {
        self.deleted.len() + self.existing.len() + self.live_contents.len()
    }
}

#[derive(Default)]
struct FolderTree {
    named: HashMap<u64, (String, u64)>,
    paths: PathInterner,
}

impl FolderTree {
    fn add(&mut self, folder: &FileEntry) {
        if let (Some(name), Some(parent)) = (&folder.name, folder.parent)
            && !folder.is_deleted
        {
            let named = || (name.clone(), parent);
            self.named.entry(folder.first).or_insert_with(named);
        }
    }

    fn path(&mut self, first: u64) -> Option<Arc<str>> {
        let named = &self.named;
        self.paths.resolve(&first, |first| {
            let (name, parent) = named.get(first)?;
            Some((name.as_str(), *parent))
        })
    }
}

struct OrphanFolder {
    cluster: u64,
    is_proven: bool,
    entries: Vec<RawEntry>,
}

impl Fat {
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

    fn find_bitmap(&self, entries: &[RawEntry]) -> Option<FileEntry> {
        let bitmap = entries
            .iter()
            .find(|entry| entry[0] == EXFAT_BITMAP_ENTRY)?;
        let first = u64::from(u32_le(bitmap, 20)?);
        let len = u64_le(bitmap, 24)?.min(self.cluster_count.div_ceil(8));
        Some(FileEntry::unnamed(first, len))
    }

    fn note_existing(&self, file: &FileEntry, listing: &mut Listing) {
        listing.live_contents.insert((file.first, file.size));
        let needed = if file.is_contiguous {
            file.size.div_ceil(self.cluster_bytes)
        } else {
            u64::MAX
        };
        let ClusterMap { table, used, owned } = &mut listing.clusters;
        let mut runs = table.chain(file, file.first, needed).peekable();
        let stated_run = file.first..file.first.saturating_add(1);
        let unrecorded = runs.peek().is_none().then_some(stated_run);
        for run in unrecorded.into_iter().chain(runs) {
            used.insert(run.clone());
            if !owned.insert(run) {
                break;
            }
        }
    }

    fn read_folder<R: Read + Seek>(
        &self,
        src: &mut R,
        folder: &FileEntry,
        table: &AllocationTable,
        visited: &mut Spans,
    ) -> Vec<RawEntry> {
        let stated = folder.is_contiguous.then_some(folder.written_len);
        let size = stated.unwrap_or(u64::MAX).min(MAX_FOLDER_BYTES);
        let runs = table
            .chain(folder, folder.first, size.div_ceil(self.cluster_bytes))
            .flatten()
            .skip(1);
        let clusters = iter::once(folder.first).chain(runs);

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

    fn parse_entries(&self, entries: &[RawEntry]) -> Vec<FileEntry> {
        if self.kind == FsKind::ExFat {
            return exfat_entry_sets(entries)
                .filter_map(FileEntry::from_exfat)
                .collect();
        }
        entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let listed = FileEntry::from_fat(&entries[..index], entry)?;
                let first = self.cluster_number(listed.first);
                Some(FileEntry { first, ..listed })
            })
            .collect()
    }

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
        let mut first = FIRST_CLUSTER;
        for extent in location.unwrap_or_default().extents {
            let start = vec![extent.start.get()];
            for (at, bits) in readable_chunks(src, start, extent.len, SECTOR) {
                clusters.used.insert_bitmap(first + at * 8, 1, &bits);
            }
            first += extent.len * 8;
        }
    }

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
        let regions: Vec<_> = folder_sectors
            .iter()
            .map(clamp_to_data)
            .filter(|region| !region.is_empty())
            .collect();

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

        let first_cluster_from =
            |at: u64| (at - data.start).div_ceil(self.cluster_bytes) + FIRST_CLUSTER;
        for Range { start, end } in regions {
            let clusters = first_cluster_from(start)..first_cluster_from(end);
            listing.clusters.used.insert(clusters);
        }
        is_proven
    }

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

    fn find_folders<R: Read + Seek>(
        &self,
        src: &mut R,
        sectors: Range<u64>,
        of_others: &Spans,
    ) -> Vec<OrphanFolder> {
        let mut found: Vec<OrphanFolder> = Vec::new();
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

fn append_entries<R: Read + Seek>(
    src: &mut R,
    held: ByteRange,
    entries: &mut Vec<RawEntry>,
) -> bool {
    for (_, chunk) in readable_chunks(src, vec![held.start.get()], held.len, SECTOR) {
        let (chunk, _) = chunk.as_chunks();
        let used = chunk
            .iter()
            .take_while(|entry: &&RawEntry| entry[0] != 0)
            .count();
        entries.extend_from_slice(&chunk[..used]);
        if used < chunk.len() {
            return true;
        }
    }
    false
}

#[derive(Default)]
struct ContentLocation {
    extents: Vec<ByteRange>,
    is_recorded: bool,
}

impl Fat {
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

    fn images_by_low_half(&self, images: &[ByteOffset], used: &Spans) -> BTreeSet<(u64, u64)> {
        if self.kind != FsKind::Fat32 {
            return BTreeSet::new();
        }
        images
            .iter()
            .filter_map(|at| {
                let skip = at.get().checked_sub(self.data_start)?;
                let cluster = skip / self.cluster_bytes + FIRST_CLUSTER;
                let can_begin = skip.is_multiple_of(self.cluster_bytes)
                    && cluster >= LOW_HALF_VALUES
                    && self.cluster_numbers().contains(&cluster)
                    && !used.contains(cluster);
                can_begin.then_some((cluster % LOW_HALF_VALUES, cluster))
            })
            .collect()
    }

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

    fn content_never_freed(
        &self,
        file: &FileEntry,
        recorded: &[Range<u64>],
        clusters: &ClusterMap,
    ) -> Option<ContentLocation> {
        let is_unclaimed = |run: &Range<u64>| {
            clusters.used.next_uncovered(run.start) >= run.end
                && !clusters.owned.overlaps(run.clone())
        };
        let content = self.recorded_content(file, recorded);
        let is_whole = content.is_complete() && recorded.iter().all(is_unclaimed);
        is_whole.then_some(ContentLocation {
            extents: content.extents,
            is_recorded: true,
        })
    }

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

    fn recorded_runs(
        &self,
        file: &FileEntry,
        first: u64,
        table: &AllocationTable,
    ) -> Vec<Range<u64>> {
        let needed = file.written_len.div_ceil(self.cluster_bytes);
        table
            .chain(file, first, needed)
            .take(MAX_EXTENTS_PER_FILE)
            .collect()
    }

    fn recorded_content(&self, file: &FileEntry, recorded: &[Range<u64>]) -> ExtentBuilder {
        let mut content = ExtentBuilder::new(file.written_len);
        for run in recorded {
            content.append(self.bytes_of(run.clone()));
        }
        content
    }

    fn clusters_behind(&self, recorded: &[Range<u64>], first: u64) -> Range<u64> {
        let next = recorded.last().map_or(first, |run| run.end);
        let end = recorded
            .iter()
            .map(|run| run.start)
            .filter(|&start| start >= next)
            .min();
        next..end.unwrap_or(self.cluster_numbers().end)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Proof {
    ExactLength,
    ExactLengthAtLowHalf,
    ShorterImage,
}

struct ContentSearch<'a> {
    volume: &'a Fat,
    clusters: ClusterMap,
    images_by_low_half: BTreeSet<(u64, u64)>,
    folders_with_full_numbers: HashSet<Option<usize>>,
    is_confirmed: Vec<bool>,
    image_len: &'a mut dyn FnMut(&[ByteRange]) -> Option<u64>,
}

impl ContentSearch<'_> {
    fn run(
        &mut self,
        mut files: Vec<FileEntry>,
        live_contents: &HashSet<(u64, u64)>,
    ) -> Vec<(FileEntry, Option<ContentLocation>)> {
        let was_moved = |file: &FileEntry| live_contents.contains(&(file.first, file.size));
        files.retain(|file| self.has_half_number(file) || !was_moved(file));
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
        let others = self
            .images_by_low_half
            .range(with_low_half)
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
            *present += usize::from(len.is_some_and(|len| len >= file.written_len / 2));
        }
        for (is_confirmed, (listed, present)) in self.is_confirmed.iter_mut().zip(counts) {
            *is_confirmed |= present > 1 && present > listed / 2;
        }
    }

    fn has_half_number(&self, file: &FileEntry) -> bool {
        file.is_deleted
            && !self.images_by_low_half.is_empty()
            && !self.folders_with_full_numbers.contains(&file.orphan)
    }

    fn has_reliable_number(&self, file: &FileEntry) -> bool {
        !self.has_half_number(file) && self.is_of_this_volume(file)
    }

    fn is_of_this_volume(&self, file: &FileEntry) -> bool {
        file.orphan.is_none_or(|folder| self.is_confirmed[folder])
    }
}

struct FileEntry {
    name: Option<String>,
    timestamps: Timestamps,
    first: u64,
    size: u64,
    written_len: u64,
    is_contiguous: bool,
    is_folder: bool,
    is_deleted: bool,
    parent: Option<u64>,
    orphan: Option<usize>,
}

impl FileEntry {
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

    fn has_image_name(&self) -> bool {
        let name = self.name.as_deref();
        name.is_some_and(|name| Format::of_name(name).is_some())
    }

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

fn first_cluster(entry: &RawEntry) -> u64 {
    let first = u32::from_le_bytes([entry[26], entry[27], entry[20], entry[21]]);
    u64::from(first)
}

fn own_cluster(entry: &RawEntry) -> Option<u64> {
    let is_own = entry.starts_with(DOT_ENTRY_NAME);
    is_own.then(|| first_cluster(entry))
}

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

    let first_by_checksum = entry[1..11]
        .iter()
        .rev()
        .fold(checksum, |sum, byte| sum.wrapping_sub(*byte).rotate_left(1));
    let is_own = match name.chars().next() {
        _ if entry[0] != DELETED_MARK => first_by_checksum == entry[0],
        Some(letter) if letter.is_ascii_alphanumeric() => {
            char::from(first_by_checksum) == letter.to_ascii_uppercase()
        }
        _ => first_by_checksum > b' ' && is_short_name_byte(first_by_checksum),
    };
    is_own.then_some(name)
}

fn is_long_name_part(entry: &RawEntry) -> bool {
    entry[11] & 0x3F == ATTR_LONG_NAME
}

fn skip_truncated_name(entries: &[RawEntry]) -> &[RawEntry] {
    let parts = entries.iter().take_while(|entry| is_long_name_part(entry));
    let is_whole = entries.first().is_some_and(|last_part| {
        let is_padded = matches!(last_part[30..], [0, 0] | [0xFF, 0xFF]);
        match last_part[0] {
            DELETED_MARK => is_padded,
            number => number & LAST_NAME_PART_BIT != 0,
        }
    });
    if is_whole {
        entries
    } else {
        &entries[parts.count()..]
    }
}

fn short_name(entry: &RawEntry) -> Option<String> {
    let mut name = [0; 11];
    name.copy_from_slice(&entry[..11]);
    name[0] = match name[0] {
        DELETED_MARK => b'_',
        ESCAPED_E5 => DELETED_MARK,
        first => first,
    };
    let text = |part: &[u8], is_lower: bool| -> String {
        part.trim_ascii_end()
            .iter()
            .map(|&byte| match byte {
                0x80.. => char::REPLACEMENT_CHARACTER,
                _ if is_lower => char::from(byte.to_ascii_lowercase()),
                _ => char::from(byte),
            })
            .collect()
    };
    let mut whole = text(&name[..8], entry[12] & 0x08 != 0);
    let extension = text(&name[8..], entry[12] & 0x10 != 0);
    if !extension.is_empty() {
        whole.push('.');
        whole.push_str(&extension);
    }
    (!whole.contains(char::is_control)).then_some(whole)
}

fn dos_time(date: u16, time: u16, hundredths: u8, zone: u8) -> Option<SystemTime> {
    let days = days_since_epoch(1980 + (date >> 9), (date >> 5) & 0x0F, date & 0x1F)?;
    let seconds = u64::from(time >> 11) * 3600
        + u64::from((time >> 5) & 0x3F) * 60
        + u64::from(time & 0x1F) * 2;
    let ahead = match zone & 0x80 {
        0 => 0,
        _ => i64::from((zone << 1).cast_signed() >> 1) * 15 * 60,
    };
    let since_epoch = (days * 86_400 + seconds).checked_add_signed(-ahead)?;
    unix_time(Duration::from_secs(since_epoch) + Duration::from_millis(10) * u32::from(hundredths))
}

fn holds_entries(kind: FsKind, entries: &[RawEntry]) -> bool {
    let is_valid = |entry: &RawEntry| match kind {
        FsKind::ExFat => is_exfat_entry(entry),
        _ => is_fat_entry(entry),
    };
    let used = entries
        .iter()
        .take_while(|entry| entry[0] != 0 && is_valid(entry))
        .count();
    used > 0 && entries[used..].iter().all(|entry| entry[0] == 0)
}

fn is_fat_entry(entry: &RawEntry) -> bool {
    if !has_fat_flags(entry) {
        return false;
    }
    let (first, attributes) = (entry[0], entry[11]);
    if attributes == ATTR_LONG_NAME {
        let number = usize::from(first & !LAST_NAME_PART_BIT);
        let is_numbered = (1..=MAX_NAME_ENTRIES).contains(&number);
        return entry[26..28] == [0; 2] && (is_numbered || first == DELETED_MARK);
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

const fn has_fat_flags(raw: &[u8]) -> bool {
    raw[11] & 0xC0 | raw[12] & !0x18 == 0
}

fn is_short_name_byte(byte: u8) -> bool {
    byte >= b' ' && !byte.is_ascii_lowercase() && !b"\"*+,./:;<=>?[\\]|".contains(&byte)
}

fn is_exfat_entry(entry: &RawEntry) -> bool {
    let is_blank = |mut bytes: Range<usize>| bytes.all(|at| entry[at] == 0);
    match (entry[0] | EXFAT_IN_USE_BIT, entry[1]) {
        (EXFAT_FILE_ENTRY, 2..=18) => is_blank(6..8) && is_blank(25..32),
        (EXFAT_STREAM_ENTRY, 0..=3) => {
            entry[3] > 0 && is_blank(2..3) && is_blank(6..8) && is_blank(16..20)
        }
        (EXFAT_NAME_ENTRY, 0) => u16_le(entry, 2) >= Some(0x20),
        _ => false,
    }
}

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

fn is_valid_set(entries: &[RawEntry]) -> bool {
    const CHECKSUM: Range<usize> = 2..4;

    let is_file = entries[0][0] | EXFAT_IN_USE_BIT == EXFAT_FILE_ENTRY;
    let is_secondary = |entry: &RawEntry| entry[0] & EXFAT_SECONDARY_BIT != 0;
    if !is_file || !entries[1..].iter().all(is_secondary) {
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
