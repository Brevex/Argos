//! FAT32 and exFAT: deleted files, from the directories that listed them.
//!
//! Deleting a file marks its entries and frees its clusters. The entries still
//! say when it was made, how long it was and in which cluster it began. Where it
//! went on from there is another matter:
//!
//! - exFAT says of most files that they were in one piece. For the others it
//!   leaves the chain in its table until the clusters are used again.
//! - FAT32 clears the chain. A driver gives a file the next clusters that are
//!   free, so the content is looked for there, around the files that were in the
//!   way. That is an assumption, and the evidence tier says so.
//!
//! Layout from Microsoft's FAT32 File System Specification 1.03 and from its
//! exFAT file system specification.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::iter;
use std::ops::Range;
use std::time::{Duration, SystemTime};

use super::{
    DeletedFile, FsKind, Pieces, SECTOR, Volume, read_at, read_pieces, u16_le, u32_le, u64_le,
    unix_time, utf16le_name,
};
use crate::finding::{ByteOffset, ByteRange, Confidence, Timestamps};

/// Signature that ends a boot sector of either family.
const BOOT_SIGNATURE: u16 = 0xAA55;

/// Name an exFAT boot sector holds at byte 3.
const EXFAT_NAME: &[u8; 8] = b"EXFAT   ";

/// First byte of a deleted FAT32 entry, in place of the first character of the
/// name, and the byte that stands for that character when it is this one.
const FAT_DELETED: u8 = 0xE5;
const FAT_E5: u8 = 0x05;

/// Attributes of an entry, in both families. A FAT32 entry that is part of a
/// long name has the first and more.
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_LONG_NAME: u8 = 0x0F;

/// Types of exFAT entries. Deleting one clears the first of the two bits, and
/// the second says that it belongs to the entry before it.
const EXFAT_BITMAP: u8 = 0x81;
const EXFAT_FILE: u8 = 0x85;
const EXFAT_STREAM: u8 = 0xC0;
const EXFAT_FILE_NAME: u8 = 0xC1;
const EXFAT_IN_USE: u8 = 0x80;
const EXFAT_SECONDARY: u8 = 0x40;

/// Entries a FAT32 name may take, 13 characters each, and the most characters a
/// name can have in either family.
const MAX_NAME_ENTRIES: usize = 20;
const MAX_NAME_CHARS: usize = 255;

/// Bytes of one entry of the allocation table, in both families.
const LINK_BYTES: u64 = 4;

/// Largest cluster either format allows: 32 MiB, in exFAT. Without a bound, one
/// wrong byte in a boot sector asks for a terabyte (`A-BOUNDED-ALLOC`).
const MAX_CLUSTER_BYTES: u64 = 32 * 1024 * 1024;

/// What a crafted volume can cost (`A-BOUNDED-ALLOC`): folders read, bytes of
/// each, files and runs of clusters kept in memory, and pieces of one file.
/// Real ones stay far below, and what lies past a limit is not reported.
const MAX_FOLDERS: usize = 65_536;
const MAX_FOLDER_BYTES: u64 = 8 * 1024 * 1024;
const MAX_HELD: usize = 1 << 20;
const MAX_PIECES: usize = 4096;

/// How often the files not found yet are looked for again, with those found
/// before out of the way. It takes one round for each file that lies around
/// another, which lies around another.
const MAX_ROUNDS: usize = 32;

/// The clusters that the lower half of a FAT32 cluster number tells apart.
const HALF: u64 = 1 << 16;

/// One directory entry. Both families use this size.
type Entry = [u8; 32];

/// A FAT32 or exFAT volume, as its boot sector describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fat {
    /// Which of the two families this volume is.
    pub kind: FsKind,
    range: ByteRange,
    cluster_bytes: u64,
    /// Clusters it has. The first is number 2 and lies at `data_at`.
    clusters: u64,
    data_at: u64,
    /// First cluster of the root directory.
    root: u64,
    /// Where the allocation table lies, its length, and how many copies of it
    /// follow one another.
    table_at: u64,
    table_bytes: u64,
    tables: u64,
    /// Bytes from the boot sector to its copy.
    copy_at: u64,
}

/// What a boot sector of either family states, counted in sectors.
struct Layout {
    kind: FsKind,
    sector_bytes: u64,
    cluster: u64,
    /// Clusters it says there are. FAT32 leaves that to be worked out.
    clusters: Option<u64>,
    table_at: u64,
    table: u64,
    tables: u64,
    data_at: u64,
    root: u64,
    volume: u64,
    copy_at: u64,
}

impl Layout {
    fn fat32(sector: &[u8]) -> Option<Self> {
        let reserved = u64::from(u16_le(sector, 14)?);
        let tables = u64::from(*sector.get(16)?);
        let table = u64::from(u32_le(sector, 36)?);
        // The number of root entries is zero in FAT32 and in no other FAT.
        if u16_le(sector, 17)? != 0 || !(1..=4).contains(&tables) || reserved == 0 || table == 0 {
            return None;
        }
        Some(Self {
            kind: FsKind::Fat32,
            sector_bytes: u64::from(u16_le(sector, 11)?),
            cluster: u64::from(*sector.get(13)?),
            clusters: None,
            table_at: reserved,
            table,
            tables,
            data_at: reserved.checked_add(tables.checked_mul(table)?)?,
            root: u64::from(u32_le(sector, 44)?),
            volume: u64::from(u32_le(sector, 32)?),
            copy_at: u64::from(u16_le(sector, 50)?),
        })
    }

    fn exfat(sector: &[u8]) -> Option<Self> {
        Some(Self {
            kind: FsKind::ExFat,
            sector_bytes: 1_u64.checked_shl(u32::from(*sector.get(108)?))?,
            cluster: 1_u64.checked_shl(u32::from(*sector.get(109)?))?,
            clusters: Some(u64::from(u32_le(sector, 92)?)),
            table_at: u64::from(u32_le(sector, 80)?),
            table: u64::from(u32_le(sector, 84)?),
            tables: 1,
            data_at: u64::from(u32_le(sector, 88)?),
            root: u64::from(u32_le(sector, 96)?),
            volume: u64_le(sector, 72)?,
            copy_at: 12,
        })
    }
}

impl Fat {
    /// The volume that the boot sector at `anchor` belongs to; `None` when it is
    /// not one.
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let mut sector = Vec::new();
        if !read_at(src, anchor.get(), SECTOR, &mut sector) {
            return None;
        }
        let stated = Self::from_boot_sector(&sector, anchor)?;
        // Both families keep a copy, and nothing in it says that it is one. The
        // sector itself is before it, or the tables are where they must be for
        // this to be the copy.
        let copied = anchor.get().checked_sub(stated.copy_at).and_then(|start| {
            let volume = Self::from_boot_sector(&sector, ByteOffset::new(start))?;
            let mut itself = Vec::new();
            let is_there = read_at(src, start, SECTOR, &mut itself) && itself == sector;
            (is_there || volume.has_table(src)).then_some(volume)
        });
        let mut volume = copied.unwrap_or(stated);
        // A size is the volume's own claim, and the medium may end before.
        let medium_len = src.seek(SeekFrom::End(0)).ok()?;
        let held = medium_len.saturating_sub(volume.data_at) / volume.cluster_bytes;
        volume.clusters = volume.clusters.min(held);
        Some(volume)
    }

    /// Interprets `sector` as the boot sector of a volume at `start`.
    #[must_use]
    pub fn from_boot_sector(sector: &[u8], start: ByteOffset) -> Option<Self> {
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
        let table_bytes = bytes(layout.table)?;
        let clusters = (layout.volume.checked_sub(layout.data_at)? / layout.cluster)
            .min(layout.clusters.unwrap_or(u64::MAX))
            .min((table_bytes / LINK_BYTES).checked_sub(2)?);
        let volume = Self {
            kind: layout.kind,
            range: ByteRange::new(start, bytes(layout.volume)?),
            cluster_bytes: bytes(layout.cluster).filter(|&bytes| bytes <= MAX_CLUSTER_BYTES)?,
            clusters,
            data_at: start.checked_add(bytes(layout.data_at)?)?.get(),
            root: layout.root,
            table_at: start.checked_add(bytes(layout.table_at)?)?.get(),
            table_bytes,
            tables: layout.tables,
            copy_at: bytes(layout.copy_at)?,
        };
        volume.range.end()?;
        volume.numbers().contains(&volume.root).then_some(volume)
    }

    /// The bytes it covers, and the units it allocates in.
    #[must_use]
    pub fn volume(&self) -> Volume {
        let start = self.range.start;
        Volume {
            allocation_offset: self.data_at - start.get(),
            ..Volume::residual(self.kind, start, self.range.len, self.cluster_bytes)
        }
    }

    /// The numbers of its clusters.
    const fn numbers(&self) -> Range<u64> {
        2..self.clusters + 2
    }

    /// The bytes of the medium that `run` covers, or as much of it as is in the
    /// volume.
    fn extent(&self, run: Range<u64>) -> ByteRange {
        let numbers = self.numbers();
        let first = run.start.clamp(numbers.start, numbers.end);
        let end = run.end.clamp(first, numbers.end);
        let at = self.data_at + (first - 2) * self.cluster_bytes;
        ByteRange::new(ByteOffset::new(at), (end - first) * self.cluster_bytes)
    }

    /// The clusters that hold `extent`.
    fn run_of(&self, extent: ByteRange) -> Range<u64> {
        let first = extent.start.get().saturating_sub(self.data_at) / self.cluster_bytes + 2;
        first..first + extent.len.div_ceil(self.cluster_bytes)
    }

    /// Where the copies of the allocation table lie.
    fn tables(&self) -> Vec<u64> {
        iter::successors(Some(self.table_at), |at| at.checked_add(self.table_bytes))
            .take(usize::try_from(self.tables).unwrap_or(1))
            .collect()
    }

    /// Whether an allocation table begins where this volume has one. Its first
    /// two entries belong to no cluster: one repeats the kind of the medium, and
    /// of the other all bits are set but two that say how the volume was left.
    fn has_table<R: Read + Seek>(&self, src: &mut R) -> bool {
        let mut begin = Vec::new();
        self.tables().into_iter().any(|at| {
            read_at(src, at, 8, &mut begin)
                && u32_le(&begin, 0).is_some_and(|kind| kind | 0xF000_0000 >= 0xFFFF_FFF0)
                && u32_le(&begin, 4).is_some_and(|state| state | 0xFC00_0000 == u32::MAX)
        })
    }

    /// The files of this volume that are gone, and where the medium held them.
    ///
    /// Where an entry does not say how its file went on, the content is looked
    /// for around the clusters of other files, deleted ones included. That takes
    /// knowing which of those lie where, and an image tells: `whole` says how
    /// long the one is that some extents hold, if all of it is there. `images`
    /// are the offsets where one may begin.
    pub fn recover_deleted<R: Read + Seek>(
        &self,
        src: &mut R,
        images: &[ByteOffset],
        whole: &mut dyn FnMut(&mut R, &[ByteRange]) -> Option<u64>,
    ) -> Vec<DeletedFile> {
        let table = self.read_table(src);
        let Listing {
            mut lost,
            kept,
            bitmap,
        } = self.walk(src, &table);
        let mut taken = self.in_use(src, &table, bitmap.as_ref());

        // Windows clears the upper half of the cluster number when it deletes a
        // file from FAT32. It did here when images lie past the clusters that a
        // half can name, and no entry says so.
        let halves = self.by_half(images, &taken);
        let is_cleared = !halves.is_empty() && lost.iter().all(|file| file.first < HALF);

        // Moving a file leaves an entry behind as well.
        lost.retain(|file| !kept.contains(&file.first));
        // When several entries state one place, the last to have it is the one
        // that the image there fits best.
        lost.sort_by_key(|file| file.size);

        // What is taken for proof that a file lay somewhere, the strictest first
        // and the next one when that finds no more:
        //
        // 1. An image of the very length, where the entry says.
        // 2. One in another cluster whose number has the lower half it says.
        // 3. An image where the entry says that is shorter than the file. Many
        //    cameras append previews to theirs. A number of which half is gone
        //    proves too little for this.
        let last = if is_cleared { 2 } else { 3 };
        let mut proof = 1;
        let mut found = Vec::new();
        let mut settled = Clusters::default();
        for _ in 0..MAX_ROUNDS {
            let before = found.len();
            lost.retain(|file| {
                let stated = Some(file.first).filter(|&first| !settled.has(first));
                let others = halves
                    .range((file.first, 0)..=(file.first, u64::MAX))
                    .map(|&(_, first)| first)
                    .filter(|&first| proof >= 2 && !taken.has(first));
                let place = stated.into_iter().chain(others).find_map(|first| {
                    let place = self.content(file, first, &table, &taken)?;
                    let len = whole(src, &place.extents)?;
                    let is_proven = len == file.written || proof == 3 && first == file.first;
                    is_proven.then_some(place)
                });
                let Some(place) = place else { return true };
                for &extent in &place.extents {
                    taken.add(self.run_of(extent));
                    settled.add(self.run_of(extent));
                }
                found.push(file.at(Some(place)));
                false
            });
            if found.len() == before {
                proof += 1;
            }
            if proof > last {
                break;
            }
        }

        // What is left is no image, or not all of it is there. An entry may also
        // be older than that of the file found in its place.
        found.extend(lost.iter().map(|file| {
            let is_known = !is_cleared && !settled.has(file.first);
            let place = is_known.then(|| self.content(file, file.first, &table, &taken));
            file.at(place.flatten())
        }));
        found
    }

    /// The clusters past the first 65,536 where an image may begin and that no
    /// file uses, each behind the lower half of its number. Only FAT32 states
    /// those numbers in halves.
    fn by_half(&self, images: &[ByteOffset], taken: &Clusters) -> BTreeSet<(u64, u64)> {
        let images = images.iter().filter(|_| self.kind == FsKind::Fat32);
        let clusters = images.filter_map(|at| {
            let within = at.get().checked_sub(self.data_at)?;
            let cluster = within / self.cluster_bytes + 2;
            let is_free = self.numbers().contains(&cluster) && !taken.has(cluster);
            let is_start = within.is_multiple_of(self.cluster_bytes);
            (is_start && is_free && cluster >= HALF).then_some((cluster % HALF, cluster))
        });
        clusters.collect()
    }

    /// Where the content of `file` lies if it begins in cluster `first`, around
    /// the clusters in `taken`. `None` when nothing says.
    fn content(&self, file: &Listed, first: u64, table: &Table, taken: &Clusters) -> Option<Place> {
        let end = self.numbers().end;
        if !self.numbers().contains(&first) {
            return None;
        }
        let recorded = table.recorded(file, first, file.written.div_ceil(self.cluster_bytes));
        let mut content = Pieces::of(file.written);

        if taken.has(first) {
            // Either none was ever freed, or that cluster is another file's.
            let is_held = |run: &Range<u64>| taken.first_out(run.start) >= run.end;
            let was_freed = !recorded.iter().all(is_held);
            for run in recorded {
                content.push(content.len, self.extent(run));
            }
            return (content.is_whole() && !was_freed).then_some(Place {
                extents: content.extents,
                is_recorded: true,
            });
        }

        let mut next = first;
        for run in recorded {
            next = run.end.min(taken.first_in(run.start));
            content.push(content.len, self.extent(run.start..next));
            if next < run.end {
                // That cluster was given to another file, and where this one
                // went on from there is not known.
                return Some(Place {
                    extents: content.extents,
                    is_recorded: true,
                });
            }
        }
        let is_recorded = content.is_whole();
        while !content.is_whole() && next < end && content.extents.len() < MAX_PIECES {
            let start = taken.first_out(next);
            next = taken.first_in(start);
            content.push(content.len, self.extent(start..next));
        }
        Some(Place {
            extents: content.extents,
            is_recorded,
        })
    }

    /// Reads the allocation table.
    fn read_table<R: Read + Seek>(&self, src: &mut R) -> Table {
        // FAT32 reserves the top four bits.
        let bits = match self.kind {
            FsKind::ExFat => u32::MAX,
            _ => 0x0FFF_FFFF,
        };
        let mut links: Vec<Link> = Vec::new();
        let len = self.numbers().end * LINK_BYTES;
        read_pieces(src, &self.tables(), len, |at, piece| {
            for (cluster, next) in (at / LINK_BYTES..).zip(piece.as_chunks().0) {
                let next = u64::from(u32::from_le_bytes(*next) & bits);
                // Zero is a free cluster, and the first two entries are of none.
                if next == 0 || cluster < 2 {
                    continue;
                }
                match links.last_mut() {
                    Some(link) if link.next == cluster && link.run.end == cluster => {
                        link.run.end = cluster + 1;
                        link.next = next;
                    }
                    _ => links.push(Link {
                        run: cluster..cluster + 1,
                        next,
                    }),
                }
            }
            links.len() < MAX_HELD
        });
        Table(links)
    }

    /// The clusters that hold something: in exFAT those that `bitmap` says, and
    /// in FAT32 those that the table has an entry for.
    fn in_use<R: Read + Seek>(
        &self,
        src: &mut R,
        table: &Table,
        bitmap: Option<&Listed>,
    ) -> Clusters {
        let mut taken = Clusters::default();
        if self.kind == FsKind::Fat32 {
            for link in &table.0 {
                taken.add(link.run.clone());
            }
        }
        let Some(bitmap) = bitmap else { return taken };
        let held = self.content(bitmap, bitmap.first, table, &Clusters::default());
        // The cluster that the first bit of the next piece is about.
        let mut first = 2;
        for extent in held.map(|place| place.extents).unwrap_or_default() {
            read_pieces(src, &[extent.start.get()], extent.len, |at, piece| {
                for (byte, bits) in (at..).zip(piece) {
                    let cluster = first + byte * 8;
                    if *bits == 0xFF {
                        taken.add(cluster..cluster + 8);
                        continue;
                    }
                    for cluster in (0..8)
                        .filter(|bit| bits >> bit & 1 == 1)
                        .map(|bit| cluster + bit)
                    {
                        taken.add(cluster..cluster + 1);
                    }
                }
                true
            });
            first += extent.len * 8;
        }
        taken
    }

    /// Reads every folder that can be reached from the root.
    fn walk<R: Read + Seek>(&self, src: &mut R, table: &Table) -> Listing {
        let mut listing = Listing::default();
        let mut read = Clusters::default();
        // Breadth first, so a tree that reaches the limit still yields what lies
        // nearest the root, where a person's own folders are.
        let mut queue = VecDeque::from([Listed::system(self.root, MAX_FOLDER_BYTES)]);
        let mut folders = 0;
        while folders < MAX_FOLDERS
            && listing.lost.len() + listing.kept.len() < MAX_HELD
            && let Some(folder) = queue.pop_front()
        {
            let entries = self.read_folder(src, &folder, table, &mut read);
            folders += 1;
            if self.kind == FsKind::ExFat && listing.bitmap.is_none() {
                let mut held = entries.iter().filter(|entry| entry[0] == EXFAT_BITMAP);
                listing.bitmap = held.next().and_then(|entry| {
                    let first = u64::from(u32_le(entry, 20)?);
                    let len = u64_le(entry, 24)?.min(self.clusters.div_ceil(8));
                    Some(Listed::system(first, len))
                });
            }
            for listed in self.listed(&entries) {
                if !listed.is_deleted {
                    listing.kept.insert(listed.first);
                    if listed.is_folder && queue.len() < MAX_FOLDERS {
                        queue.push_back(listed);
                    }
                } else if !listed.is_folder && listed.size > 0 {
                    listing.lost.push(listed);
                }
            }
        }
        listing
    }

    /// The entries of `folder`, up to the one that ends it.
    ///
    /// `read` holds every cluster this walk has been through. A cluster belongs
    /// to one folder, so a table that puts it in two is corrupt.
    fn read_folder<R: Read + Seek>(
        &self,
        src: &mut R,
        folder: &Listed,
        table: &Table,
        read: &mut Clusters,
    ) -> Vec<Entry> {
        // FAT32 states no size for a folder, and one always has a cluster.
        let stated = folder.is_contiguous.then_some(folder.written);
        let needed = stated.unwrap_or(u64::MAX).min(MAX_FOLDER_BYTES);
        let mut runs = table.recorded(folder, folder.first, needed.div_ceil(self.cluster_bytes));
        if runs.is_empty() {
            runs.push(folder.first..folder.first.saturating_add(1));
        }

        let mut entries: Vec<Entry> = Vec::new();
        for cluster in runs.into_iter().flatten() {
            if !self.numbers().contains(&cluster) || !read.add(cluster..cluster + 1) {
                break;
            }
            let held = self.extent(cluster..cluster + 1);
            let mut has_ended = false;
            read_pieces(src, &[held.start.get()], held.len, |_, piece| {
                let (piece, _) = piece.as_chunks();
                let end = piece.iter().position(|entry: &Entry| entry[0] == 0);
                entries.extend_from_slice(&piece[..end.unwrap_or(piece.len())]);
                has_ended = end.is_some();
                !has_ended
            });
            if has_ended {
                break;
            }
        }
        entries
    }

    /// The files and folders that `entries` are about.
    fn listed(&self, entries: &[Entry]) -> Vec<Listed> {
        match self.kind {
            FsKind::ExFat => exfat_sets(entries).filter_map(Listed::exfat).collect(),
            _ => (0..entries.len())
                .filter_map(|index| Listed::fat32(&entries[..index], &entries[index]))
                .collect(),
        }
    }
}

/// Where the content of a file lies.
#[derive(Default)]
struct Place {
    extents: Vec<ByteRange>,
    /// Whether the volume says so, for all of it.
    is_recorded: bool,
}

/// What the folders of a volume list.
#[derive(Default)]
struct Listing {
    /// The files that were deleted.
    lost: Vec<Listed>,
    /// First clusters of the files and folders that still exist.
    kept: HashSet<u64>,
    /// What says which clusters are in use, in exFAT.
    bitmap: Option<Listed>,
}

/// A file or folder, as its entries describe it.
struct Listed {
    name: Option<String>,
    timestamps: Timestamps,
    /// First cluster of the content.
    first: u64,
    size: u64,
    /// How much of the size was ever written. exFAT may reserve more.
    written: u64,
    /// Whether the entry states that the clusters follow each other. The table
    /// then says nothing of them.
    is_contiguous: bool,
    is_folder: bool,
    is_deleted: bool,
}

impl Listed {
    /// What the volume keeps for itself, which has a chain and no name.
    fn system(first: u64, size: u64) -> Self {
        Self {
            name: None,
            timestamps: Timestamps::default(),
            first,
            size,
            written: size,
            is_contiguous: false,
            is_folder: false,
            is_deleted: false,
        }
    }

    /// What a FAT32 entry says, given those `before` it. `None` for one that is
    /// no file or folder: part of a long name, the label of the volume, or a way
    /// back up.
    fn fat32(before: &[Entry], entry: &Entry) -> Option<Self> {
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
            is_deleted: entry[0] == FAT_DELETED,
            ..Self::system(u64::from(first), size)
        })
    }

    /// What a set of exFAT entries says.
    fn exfat(set: &[Entry]) -> Option<Self> {
        let (file, rest) = set.split_first()?;
        let stream = rest
            .first()
            .filter(|entry| entry[0] | EXFAT_IN_USE == EXFAT_STREAM)?;
        let name: Vec<u8> = rest
            .iter()
            .filter(|entry| entry[0] | EXFAT_IN_USE == EXFAT_FILE_NAME)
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
            written: u64_le(stream, 8)?.min(size),
            is_contiguous: stream[1] & 0x02 != 0,
            is_folder: file[4] & ATTR_DIRECTORY != 0,
            is_deleted: file[0] & EXFAT_IN_USE == 0,
            ..Self::system(u64::from(u32_le(stream, 20)?), size)
        })
    }

    /// The deleted file this was, with its content at `place` when that is
    /// known.
    fn at(&self, place: Option<Place>) -> DeletedFile {
        let place = place.unwrap_or_default();
        DeletedFile {
            name: self.name.clone(),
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
struct Table(Vec<Link>);

/// Clusters of which each leads to the one after it, and the last to `next`.
struct Link {
    run: Range<u64>,
    /// No cluster at all where a chain ends.
    next: u64,
}

impl Table {
    /// The runs of clusters that the volume records for `needed` clusters of
    /// `file` from its cluster `first` on.
    fn recorded(&self, file: &Listed, first: u64, needed: u64) -> Vec<Range<u64>> {
        if file.is_contiguous {
            return iter::once(first..first.saturating_add(needed)).collect();
        }
        let (mut runs, mut next, mut left) = (Vec::new(), first, needed);
        while left > 0
            && runs.len() < MAX_PIECES
            && let after = self.0.partition_point(|link| link.run.start <= next)
            && let Some(link) = self.0[..after].last()
            && link.run.contains(&next)
        {
            let run = next..link.run.end.min(next.saturating_add(left));
            left -= run.end - run.start;
            next = link.next;
            runs.push(run);
        }
        runs
    }
}

/// A set of clusters, as runs that neither overlap nor touch: where each begins,
/// and where it ends.
#[derive(Default)]
struct Clusters(BTreeMap<u64, u64>);

impl Clusters {
    /// Adds `run`, and says whether there was room and it held none of them.
    fn add(&mut self, run: Range<u64>) -> bool {
        if run.is_empty() || self.0.len() >= MAX_HELD {
            return false;
        }
        let is_new = !self.has(run.start) && self.first_in(run.start) >= run.end;
        let Range { mut start, mut end } = run;
        while let Some((&before, &until)) = self.0.range(..=end).next_back()
            && until >= start
        {
            self.0.remove(&before);
            start = start.min(before);
            end = end.max(until);
        }
        self.0.insert(start, end);
        is_new
    }

    /// The first cluster from `from` on that is in the set.
    fn first_in(&self, from: u64) -> u64 {
        if self.has(from) {
            return from;
        }
        let next = self.0.range(from..).next();
        next.map_or(u64::MAX, |(&start, _)| start)
    }

    /// The first cluster from `from` on that is not in the set.
    fn first_out(&self, from: u64) -> u64 {
        let within = self.0.range(..=from).next_back();
        within.map_or(from, |(_, &end)| end.max(from))
    }

    fn has(&self, cluster: u64) -> bool {
        self.first_out(cluster) != cluster
    }
}

/// The long name of the FAT32 file `entry` is about, from the entries before
/// it: the nearest holds the first part.
///
/// All parts repeat a checksum of the short name. Deleting the file replaced the
/// first character of that name, and the checksum gives it back. Parts that
/// belong to another file give one that the long name does not begin with.
fn long_name(before: &[Entry], entry: &Entry) -> Option<String> {
    let is_part = |part: &&Entry| part[11] & 0x3F == ATTR_LONG_NAME;
    let checksum = before.last().filter(is_part)?[13];
    let name: Vec<u8> = before
        .iter()
        .rev()
        .take(MAX_NAME_ENTRIES)
        .take_while(|part| is_part(part) && part[13] == checksum)
        .flat_map(|part| [&part[1..11], &part[14..26], &part[28..]].concat())
        .collect();
    let name = utf16le_name(&name, MAX_NAME_CHARS)?;

    // The sum is turned right by one bit before each character is added.
    let first = entry[1..11]
        .iter()
        .rev()
        .fold(checksum, |sum, byte| sum.wrapping_sub(*byte).rotate_left(1));
    let is_own = match name.chars().next() {
        _ if entry[0] != FAT_DELETED => first == entry[0],
        Some(letter) if letter.is_ascii_alphanumeric() => {
            char::from(first) == letter.to_ascii_uppercase()
        }
        _ => first > b' ' && !first.is_ascii_lowercase() && !b"\"*+,./:;<=>?[\\]|".contains(&first),
    };
    is_own.then_some(name)
}

/// The 8.3 name of a FAT32 entry, with a `_` for the character that the mark of
/// a deleted one replaced.
fn short_name(entry: &Entry) -> Option<String> {
    let mut name = [0; 11];
    name.copy_from_slice(&entry[..11]);
    name[0] = match name[0] {
        FAT_DELETED => b'_',
        FAT_E5 => FAT_DELETED,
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

/// The sets of entries that describe a file of exFAT each.
///
/// An entry that heads none is passed over by itself. The ones after it may head
/// a set even when it claims them.
fn exfat_sets(entries: &[Entry]) -> impl Iterator<Item = &[Entry]> {
    let mut left = entries;
    iter::from_fn(move || {
        while let Some(first) = left.first() {
            let set = left.get(..=usize::from(first[1])).filter(|set| is_set(set));
            left = &left[set.map_or(1, <[Entry]>::len)..];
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
fn is_set(entries: &[Entry]) -> bool {
    let is_file = entries[0][0] | EXFAT_IN_USE == EXFAT_FILE;
    if !is_file
        || entries[1..]
            .iter()
            .any(|entry| entry[0] & EXFAT_SECONDARY == 0)
    {
        return false;
    }
    let mut sum = 0_u16;
    for (at, byte) in entries.as_flattened().iter().enumerate() {
        // The sum leaves itself out.
        if at == 2 || at == 3 {
            continue;
        }
        let is_type = at % size_of::<Entry>() == 0;
        let byte = if is_type { byte | EXFAT_IN_USE } else { *byte };
        sum = sum.rotate_right(1).wrapping_add(u16::from(byte));
    }
    u16_le(&entries[0], 2) == Some(sum)
}

/// A DOS date and time, with the hundredths of a second that some entries add.
/// A date of zero means none was recorded.
///
/// `zone` is how far the clock was ahead of UTC, in quarters of an hour, when
/// its top bit is set. exFAT states it. FAT32 does not, and its times are taken
/// as UTC.
fn dos_time(date: u16, time: u16, hundredths: u8, zone: u8) -> Option<SystemTime> {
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
    // Seven bits with a sign, in the top of a byte that has eight.
    let ahead = match zone & 0x80 {
        0 => 0,
        _ => i64::from((zone << 1).cast_signed() >> 1) * 15 * 60,
    };
    // 719,468 days lie between 0000-03-01 and 1970-01-01.
    let since_epoch = ((days - 719_468) * 86_400 + seconds).checked_add_signed(-ahead)?;
    unix_time(Duration::from_secs(since_epoch) + Duration::from_millis(10) * u32::from(hundredths))
}
