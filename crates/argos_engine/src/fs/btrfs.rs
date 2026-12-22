//! btrfs: deleted files from the trees of earlier generations.
//!
//! btrfs never overwrites a tree block in place, so deleting a file leaves the
//! blocks that described it. The superblock names the roots of the last four
//! generations, and what one of those trees still holds and the current ones do
//! not is a deleted file. Beyond that ring the freed blocks stay on the surface
//! until something reuses them, and each one states which volume and which
//! address it belongs to, so they are found by reading the volume through.
//!
//! Every address in a tree is **logical**. The chunk map turns it into a
//! position on this device, and an address the map does not cover is never
//! guessed at.
//!
//! Layout from the btrfs on-disk format documentation and from
//! `include/uapi/linux/btrfs_tree.h`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek};
use std::time::Duration;

use super::{DeletedFile, read_at, u16_le, u32_le, u64_le, unix_time};
use crate::finding::{ByteOffset, ByteRange, Confidence, MediumError, Timestamps};

/// Superblock magic: `_BHRfS_M`.
const SUPERBLOCK_MAGIC: u64 = 0x4D5F_5366_5248_425F;

/// Bytes of one superblock copy.
const SUPERBLOCK_BYTES: usize = 4096;

/// Where the copies of the superblock lie in a volume, the primary first. Each
/// states which of these it is, so any copy fixes where the volume begins.
const MIRROR_OFFSETS: [u64; 4] = [0x1_0000, 0x400_0000, 0x40_0000_0000, 0x4_0000_0000_0000];

/// The checksum this reader verifies. A volume sealed with another one yields
/// nothing, rather than something unverified.
const CSUM_TYPE_CRC32C: u16 = 0;

/// Bytes of a tree block's header, of a leaf's item, of an interior node's
/// pointer, and of the key each of those two begins with.
const HEADER_BYTES: usize = 101;
const ITEM_BYTES: usize = 25;
const KEY_PTR_BYTES: usize = 33;
const KEY_BYTES: usize = 17;

/// Where the stripes begin in a `btrfs_chunk`, and the bytes of each.
const CHUNK_STRIPES_AT: usize = 48;
const STRIPE_BYTES: usize = 32;

/// Key types read here.
const KEY_INODE_ITEM: u8 = 1;
const KEY_INODE_REF: u8 = 12;
const KEY_EXTENT_DATA: u8 = 108;
const KEY_ROOT_ITEM: u8 = 132;
const KEY_CHUNK_ITEM: u8 = 228;

/// The trees that hold files: the filesystem's own, and the range subvolumes and
/// snapshots are numbered in.
const FS_TREE: u64 = 5;
const FIRST_SUBVOLUME: u64 = 256;
const LAST_SUBVOLUME: u64 = u64::MAX - 255;

/// Kinds of file extent.
const EXTENT_INLINE: u8 = 0;
const EXTENT_REGULAR: u8 = 1;
const EXTENT_PREALLOC: u8 = 2;

/// Chunk profiles that spread one stripe over several devices: RAID 0, 10, 5
/// and 6. Part of each is on a device this scan does not see, so such a chunk is
/// not mapped at all.
const STRIPED_PROFILES: u64 = (1 << 3) | (1 << 6) | (1 << 7) | (1 << 8);

/// The file-type bits of a mode, and the value for a regular file.
const MODE_FORMAT: u32 = 0xF000;
const MODE_REGULAR: u32 = 0x8000;

/// Largest tree block the format allows.
const MAX_NODE_BYTES: u64 = 65_536;

/// Longest name the format allows.
const MAX_NAME_BYTES: usize = 255;

/// What crafted trees can cost (`A-BOUNDED-ALLOC`): blocks read and queued in
/// one recovery, records of each kind and extents kept from one generation,
/// extents of one file, chunks mapped, and stripes of one chunk.
const MAX_NODES: usize = 65_536;
const MAX_QUEUED: usize = 8_192;
const MAX_RECORDS: usize = 1 << 16;
const MAX_EXTENTS: usize = 64 * MAX_RECORDS;
const MAX_EXTENTS_PER_FILE: usize = 4_096;
const MAX_CHUNKS: usize = 8_192;
const MAX_STRIPES: usize = 128;

/// Blocks read in search of stale leaves: 16 TiB of surface at the usual size.
const MAX_ORPHAN_BLOCKS: u64 = 1 << 30;

/// Table for CRC-32C, the Castagnoli polynomial. `crc32fast` computes the other
/// CRC-32, the one GPT uses.
static CRC32C_TABLE: [u32; 256] = {
    let mut table = [0_u32; 256];
    let mut index = 0_u32;
    while index < 256 {
        let mut value = index;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 0 {
                value >> 1
            } else {
                (value >> 1) ^ 0x82F6_3B78
            };
            bit += 1;
        }
        table[index as usize] = value;
        index += 1;
    }
    table
};

/// The checksum every btrfs block carries of what follows it.
#[must_use]
pub fn crc32c(body: &[u8]) -> u32 {
    !body.iter().fold(u32::MAX, |crc, &byte| {
        let [low, ..] = crc.to_le_bytes();
        CRC32C_TABLE[usize::from(low ^ byte)] ^ (crc >> 8)
    })
}

/// A volume that one copy of its superblock describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchored {
    /// Where the volume begins on the medium, whichever copy this was.
    pub volume_offset: ByteOffset,
    /// Bytes in the unit data is allocated in.
    pub sector_bytes: u64,
    /// Bytes this device contributes.
    pub total_bytes: u64,
}

/// Interprets `raw` as a copy of a superblock found at `anchor`.
#[must_use]
pub fn from_superblock(raw: &[u8], anchor: ByteOffset) -> Option<Anchored> {
    let head = SuperBlock::parse(raw)?;
    Some(Anchored {
        volume_offset: ByteOffset::new(anchor.get().checked_sub(head.bytenr)?),
        sector_bytes: head.sector_bytes,
        total_bytes: head.device_bytes,
    })
}

/// What a superblock says that a walk needs.
struct SuperBlock {
    /// Which of [`MIRROR_OFFSETS`] this copy is.
    bytenr: u64,
    generation: u64,
    sector_bytes: u64,
    node_bytes: u64,
    /// This device's share. The size of the whole pool would reach past it.
    device_bytes: u64,
    devid: u64,
    tree_root: u64,
    chunk_root: u64,
    fsid: [u8; 16],
    backups: Vec<Backup>,
    /// The chunks that map the chunk tree itself.
    chunks: Vec<Chunk>,
}

impl SuperBlock {
    fn parse(raw: &[u8]) -> Option<Self> {
        if u64_le(raw, 64)? != SUPERBLOCK_MAGIC || u16_le(raw, 196)? != CSUM_TYPE_CRC32C {
            return None;
        }
        if crc32c(raw.get(32..SUPERBLOCK_BYTES)?) != u32_le(raw, 0)? {
            return None;
        }
        let bytenr = u64_le(raw, 48)?;
        let sector_bytes = u64::from(u32_le(raw, 144)?);
        let node_bytes = u64::from(u32_le(raw, 148)?);
        if !MIRROR_OFFSETS.contains(&bytenr)
            || !(512..=MAX_NODE_BYTES).contains(&sector_bytes)
            || !sector_bytes.is_power_of_two()
            || !(sector_bytes..=MAX_NODE_BYTES).contains(&node_bytes)
            || !node_bytes.is_power_of_two()
        {
            return None;
        }
        // The array has 2048 bytes, of which this many are in use.
        let array_bytes = usize::try_from(u32_le(raw, 160)?).ok()?;
        let array = raw.get(811..811 + 2048)?.get(..array_bytes)?;
        let devid = u64_le(raw, 201)?;
        Some(Self {
            bytenr,
            generation: u64_le(raw, 72)?,
            sector_bytes,
            node_bytes,
            device_bytes: u64_le(raw, 209)?,
            devid,
            tree_root: u64_le(raw, 80)?,
            chunk_root: u64_le(raw, 88)?,
            fsid: super::array(raw, 32)?,
            backups: Backup::read_all(raw),
            chunks: Chunk::read_array(array, devid),
        })
    }
}

/// The root of an earlier generation, which the superblock keeps for recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backup {
    /// Transaction the generation belongs to; higher is newer.
    pub generation: u64,
    /// Address of its tree of roots.
    pub tree_root: u64,
}

impl Backup {
    /// The generations a superblock names, oldest first.
    fn read_all(superblock: &[u8]) -> Vec<Self> {
        let mut backups: Vec<Self> = (0..4)
            .map(|index| 2859 + index * 168)
            .map_while(|at| {
                Some(Self {
                    tree_root: u64_le(superblock, at)?,
                    generation: u64_le(superblock, at + 8)?,
                })
            })
            .filter(|backup| backup.tree_root != 0)
            .collect();
        backups.sort_by_key(|backup| backup.generation);
        backups.dedup_by_key(|backup| backup.generation);
        backups
    }
}

/// A range of logical addresses, and where this device holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Chunk {
    logical: u64,
    length: u64,
    physical: u64,
}

impl Chunk {
    /// Reads the `btrfs_chunk` at the start of `raw`, which maps the addresses
    /// from `logical`, and returns it with its length in bytes.
    ///
    /// There is no mapping when this device holds none of the chunk, or only
    /// stripes of it. Every other profile stores whole copies, so the first
    /// stripe on this device is all of it.
    fn read(raw: &[u8], logical: u64, devid: u64) -> Option<(Option<Self>, usize)> {
        let length = u64_le(raw, 0)?;
        let profile = u64_le(raw, 24)?;
        let count = usize::from(u16_le(raw, 44)?).min(MAX_STRIPES);
        let end = CHUNK_STRIPES_AT + count * STRIPE_BYTES;
        let (stripes, _) = raw.get(CHUNK_STRIPES_AT..end)?.as_chunks::<STRIPE_BYTES>();
        if stripes.is_empty() || length == 0 {
            return None;
        }
        let here = stripes
            .iter()
            .filter(|_| profile & STRIPED_PROFILES == 0)
            .find(|stripe| u64_le(*stripe, 0) == Some(devid))
            .and_then(|stripe| u64_le(stripe, 8));
        let chunk = here.map(|physical| Self {
            logical,
            length,
            physical,
        });
        Some((chunk, end))
    }

    /// Reads the superblock's array of keys and chunks.
    fn read_array(array: &[u8], devid: u64) -> Vec<Self> {
        let mut chunks = Vec::new();
        let mut rest = array;
        while let Some((key, after)) = rest.split_at_checked(KEY_BYTES)
            && let Some(logical) = u64_le(key, 9)
            && let Some((chunk, len)) = Self::read(after, logical, devid)
        {
            chunks.extend(chunk);
            rest = &after[len..];
        }
        chunks
    }
}

/// A btrfs volume, with the map from its addresses to this device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Btrfs {
    /// Where the volume begins on the medium.
    pub volume_offset: ByteOffset,
    /// Bytes per tree block.
    pub node_bytes: u64,
    /// Address of the current tree of roots.
    pub tree_root: u64,
    /// The generations before it that the superblock names, oldest first.
    pub backups: Vec<Backup>,
    /// In order of logical address.
    chunks: Vec<Chunk>,
    /// Identity every tree block of the volume repeats.
    fsid: [u8; 16],
}

impl Btrfs {
    /// Reads the superblock of the volume at `volume_offset` and maps its
    /// chunks. The newest copy that verifies is the one read, so a volume whose
    /// primary was overwritten still opens.
    ///
    /// # Errors
    ///
    /// Fails only when the medium cannot be read.
    pub fn open<R: Read + Seek>(
        src: &mut R,
        volume_offset: ByteOffset,
    ) -> Result<Option<Self>, MediumError> {
        let mut raw = Vec::new();
        let mut newest: Option<SuperBlock> = None;
        for mirror in MIRROR_OFFSETS {
            let Some(at) = volume_offset.checked_add(mirror) else {
                break;
            };
            if read_at(src, at.get(), SUPERBLOCK_BYTES, &mut raw)?
                && let Some(head) = SuperBlock::parse(&raw)
                && head.bytenr == mirror
                && newest
                    .as_ref()
                    .is_none_or(|held| head.generation > held.generation)
            {
                newest = Some(head);
            }
        }
        let Some(head) = newest else {
            return Ok(None);
        };

        let mut volume = Self {
            volume_offset,
            node_bytes: head.node_bytes,
            tree_root: head.tree_root,
            backups: head.backups,
            chunks: head.chunks,
            fsid: head.fsid,
        };
        volume.chunks.sort_by_key(|chunk| chunk.logical);
        let mut chunks = Vec::new();
        volume.walk(src, head.chunk_root, &mut MAX_NODES.clone(), |_, leaf| {
            for item in leaf_items(leaf) {
                if item.key_type == KEY_CHUNK_ITEM && chunks.len() < MAX_CHUNKS {
                    let read = Chunk::read(item.data, item.key_offset, head.devid);
                    chunks.extend(read.and_then(|(chunk, _)| chunk));
                }
            }
        })?;
        volume.chunks.append(&mut chunks);
        volume.chunks.sort_by_key(|chunk| chunk.logical);
        Ok(Some(volume))
    }

    /// Where the medium holds a logical address, if the map covers it.
    fn physical(&self, logical: u64) -> Option<u64> {
        let after = self
            .chunks
            .partition_point(|chunk| chunk.logical <= logical);
        let chunk = self.chunks.get(after.checked_sub(1)?)?;
        let delta = logical - chunk.logical;
        if delta >= chunk.length {
            return None;
        }
        let in_volume = chunk.physical.checked_add(delta)?;
        Some(self.volume_offset.checked_add(in_volume)?.get())
    }

    /// Whether `raw` is the tree block of this volume that belongs at `logical`:
    /// its volume, its checksum and its own address must all agree.
    fn is_node(&self, raw: &[u8], logical: u64) -> bool {
        raw.get(32..48) == Some(&self.fsid[..])
            && u64_le(raw, 48) == Some(logical)
            && u32_le(raw, 0) == Some(crc32c(&raw[32..]))
    }

    /// Hands every leaf of the tree at `root` to `visit`, with where it lies on
    /// the medium.
    ///
    /// `budget` is the number of blocks that may still be read, over every tree
    /// that shares it. A block is one node of a tree, so one that several
    /// others name is read once, and a cycle ends (`A-UNTRUSTED-ONDISK`).
    fn walk<R: Read + Seek>(
        &self,
        src: &mut R,
        root: u64,
        budget: &mut usize,
        mut visit: impl FnMut(u64, &[u8]),
    ) -> Result<(), MediumError> {
        let len = usize::try_from(self.node_bytes).unwrap_or(usize::MAX);
        let mut queue = vec![root];
        let mut visited = BTreeSet::new();
        let mut block = Vec::new();
        while *budget > 0
            && let Some(logical) = queue.pop()
        {
            if !visited.insert(logical) {
                continue;
            }
            *budget -= 1;
            let Some(at) = self.physical(logical) else {
                continue;
            };
            if !read_at(src, at, len, &mut block)? || !self.is_node(&block, logical) {
                continue;
            }
            if is_leaf(&block) {
                visit(at, &block);
            } else {
                let free = MAX_QUEUED.saturating_sub(queue.len());
                queue.extend(children(&block).take(free));
            }
        }
        Ok(())
    }

    /// Everything the trees of one generation say about files.
    ///
    /// Its tree of roots names every subvolume and snapshot, so a file deleted
    /// from any of them is reachable.
    fn records_of<R: Read + Seek>(
        &self,
        src: &mut R,
        tree_root: u64,
        budget: &mut usize,
    ) -> Result<Records, MediumError> {
        let mut trees = BTreeSet::new();
        self.walk(src, tree_root, budget, |_, leaf| {
            for item in leaf_items(leaf) {
                if item.key_type == KEY_ROOT_ITEM
                    && holds_files(item.objectid)
                    && let Some(root) = u64_le(item.data, 176)
                {
                    trees.insert((item.objectid, root));
                }
            }
        })?;
        let mut records = Records::default();
        for (tree, root) in trees {
            self.walk(src, root, budget, |at, leaf| {
                records.absorb_leaf(self, tree, at, leaf);
            })?;
        }
        Ok(records)
    }

    /// Reads which files the current trees hold.
    ///
    /// # Errors
    ///
    /// Fails only when the medium cannot be read.
    pub fn live<R: Read + Seek>(&self, src: &mut R) -> Result<Live, MediumError> {
        let records = self.records_of(src, self.tree_root, &mut MAX_NODES.clone())?;
        Ok(Live(records.inodes.into_keys().collect()))
    }

    /// The files that the generations the superblock names hold and `live` does
    /// not.
    ///
    /// # Errors
    ///
    /// Fails only when the medium cannot be read; a corrupt tree yields fewer
    /// records.
    pub fn recover_deleted<R: Read + Seek>(
        &self,
        src: &mut R,
        live: &Live,
    ) -> Result<Vec<DeletedFile>, MediumError> {
        let mut budget = MAX_NODES;
        let mut found = Vec::new();
        for backup in self.backups.iter().rev() {
            if backup.tree_root != self.tree_root {
                let past = self.records_of(src, backup.tree_root, &mut budget)?;
                past.emit_missing(live, Confidence::FsMetadata, &mut found);
            }
        }
        Ok(found)
    }

    /// The files that freed leaves in `range` still describe and `live` does not
    /// hold.
    ///
    /// The space such a leaf names may have been allocated again since, which is
    /// why this evidence is weaker than that of a generation btrfs kept.
    ///
    /// # Errors
    ///
    /// Fails only when the medium cannot be read.
    pub fn orphan_scan<R: Read + Seek>(
        &self,
        src: &mut R,
        live: &Live,
        range: ByteRange,
    ) -> Result<Vec<DeletedFile>, MediumError> {
        let len = usize::try_from(self.node_bytes).unwrap_or(usize::MAX);
        let blocks = range.len.div_ceil(self.node_bytes).min(MAX_ORPHAN_BLOCKS);
        let mut stale = Records::default();
        let mut block = Vec::new();
        for index in 0..blocks {
            let at = range.start.get().saturating_add(index * self.node_bytes);
            if read_at(src, at, len, &mut block)?
                && block.get(32..48) == Some(&self.fsid[..])
                && let (Some(logical), Some(tree)) = (u64_le(&block, 48), u64_le(&block, 88))
                && holds_files(tree)
                && is_leaf(&block)
                && self.physical(logical) == Some(at)
                && self.is_node(&block, logical)
            {
                stale.absorb_leaf(self, tree, at, &block);
            }
        }
        let mut found = Vec::new();
        stale.emit_missing(live, Confidence::JournalResidue, &mut found);
        Ok(found)
    }
}

/// The files a volume's current trees hold, by tree and inode number.
///
/// An inode number is unique only within its tree: by the number alone, a live
/// file of one subvolume would hide a deleted one of another.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Live(BTreeSet<(u64, u64)>);

/// Whether the tree numbered `objectid` holds files, rather than what the
/// filesystem keeps about itself.
fn holds_files(objectid: u64) -> bool {
    objectid == FS_TREE || (FIRST_SUBVOLUME..=LAST_SUBVOLUME).contains(&objectid)
}

/// One file, as its tree describes it.
#[derive(Default)]
struct FileRecord {
    size: u64,
    timestamps: Timestamps,
    is_regular: bool,
    /// Its extents, by where each begins in the file.
    parts: BTreeMap<u64, ByteRange>,
    /// Whether one of its extents could not be placed. The others would then be
    /// spliced into something the file never was (`A-CONFIDENCE-HONEST`).
    is_broken: bool,
}

/// What some leaves say about files, by tree and inode number.
#[derive(Default)]
struct Records {
    inodes: BTreeMap<(u64, u64), FileRecord>,
    names: BTreeMap<(u64, u64), String>,
    /// Extents held, over every file.
    extents: usize,
}

impl Records {
    /// Reads the leaf at `at`, which belongs to the tree numbered `tree`.
    fn absorb_leaf(&mut self, fs: &Btrfs, tree: u64, at: u64, leaf: &[u8]) {
        for item in leaf_items(leaf) {
            let key = (tree, item.objectid);
            match item.key_type {
                KEY_INODE_ITEM if self.inodes.len() < MAX_RECORDS => {
                    self.absorb_inode(key, item.data);
                }
                KEY_INODE_REF if self.names.len() < MAX_RECORDS => {
                    if let Some(name) = inode_ref_name(item.data) {
                        self.names.entry(key).or_insert(name);
                    }
                }
                KEY_EXTENT_DATA if self.inodes.len() < MAX_RECORDS => {
                    let record = self.inodes.entry(key).or_default();
                    let has_room =
                        record.parts.len() < MAX_EXTENTS_PER_FILE && self.extents < MAX_EXTENTS;
                    if !record.is_broken
                        && has_room
                        && let Some(part) = locate(fs, at, &item)
                    {
                        let earlier = record.parts.insert(item.key_offset, part);
                        self.extents += usize::from(earlier.is_none());
                    } else {
                        self.extents -= record.parts.len();
                        record.parts.clear();
                        record.is_broken = true;
                    }
                }
                _ => {}
            }
        }
    }

    fn absorb_inode(&mut self, key: (u64, u64), item: &[u8]) {
        if let (Some(size), Some(mode), Some(modified), Some(created)) = (
            u64_le(item, 16),
            u32_le(item, 52),
            u64_le(item, 136),
            u64_le(item, 148),
        ) {
            let record = self.inodes.entry(key).or_default();
            record.size = size;
            record.is_regular = mode & MODE_FORMAT == MODE_REGULAR;
            record.timestamps = Timestamps {
                created: unix_time(Duration::from_secs(created)),
                modified: unix_time(Duration::from_secs(modified)),
            };
        }
    }

    /// Appends every file here that `live` does not hold.
    fn emit_missing(mut self, live: &Live, confidence: Confidence, found: &mut Vec<DeletedFile>) {
        for (key, record) in self.inodes {
            if live.0.contains(&key) || !record.is_regular || record.is_broken {
                continue;
            }
            if record.size > 0 && !record.parts.is_empty() {
                found.push(DeletedFile {
                    name: self.names.remove(&key),
                    timestamps: record.timestamps,
                    size: record.size,
                    extents: record.parts.into_values().collect(),
                    confidence,
                    source_object: Some(key.1),
                });
            }
        }
    }
}

/// Where the medium holds the content of one file extent.
///
/// `None` when what lies there is not the file's own bytes, because the extent
/// is compressed, encrypted or a hole, and when no chunk maps it.
fn locate(fs: &Btrfs, leaf_at: u64, item: &Item<'_>) -> Option<ByteRange> {
    /// Where the content of an inline extent begins in its item.
    const INLINE_AT: usize = 21;

    let extent = item.data;
    if *extent.get(16)? != 0 || *extent.get(17)? != 0 {
        return None;
    }
    match *extent.get(20)? {
        // The leaf itself holds the bytes.
        EXTENT_INLINE => {
            let held = extent.get(INLINE_AT..)?.len() as u64;
            let start = leaf_at.checked_add((item.data_at + INLINE_AT) as u64)?;
            let len = u64_le(extent, 8)?.min(held);
            Some(ByteRange::new(ByteOffset::new(start), len))
        }
        EXTENT_REGULAR | EXTENT_PREALLOC => {
            let (address, offset) = (u64_le(extent, 21)?, u64_le(extent, 37)?);
            let len = u64_le(extent, 45)?;
            // An address of zero is a hole.
            if address == 0 || len == 0 {
                return None;
            }
            let start = fs.physical(address.checked_add(offset)?)?;
            Some(ByteRange::new(ByteOffset::new(start), len))
        }
        _ => None,
    }
}

/// Whether a tree block is a leaf rather than an interior node.
fn is_leaf(block: &[u8]) -> bool {
    block.get(100) == Some(&0)
}

/// Where the entries of a tree block begin, each `size` bytes long: as many as
/// the block states, and never more than it holds.
fn entries(block: &[u8], size: usize) -> impl Iterator<Item = usize> {
    let stated = u32_le(block, 96).map_or(0, |count| count as usize);
    let held = block.len().saturating_sub(HEADER_BYTES) / size;
    (0..stated.min(held)).map(move |index| HEADER_BYTES + index * size)
}

/// One item of a leaf.
struct Item<'a> {
    objectid: u64,
    key_type: u8,
    key_offset: u64,
    /// Where `data` begins in the block.
    data_at: usize,
    data: &'a [u8],
}

/// The items of a leaf, up to the first that reaches past it.
fn leaf_items(leaf: &[u8]) -> impl Iterator<Item = Item<'_>> {
    entries(leaf, ITEM_BYTES).map_while(|at| {
        let data_at = HEADER_BYTES.checked_add(u32_le(leaf, at + KEY_BYTES)? as usize)?;
        let len = u32_le(leaf, at + KEY_BYTES + 4)? as usize;
        Some(Item {
            objectid: u64_le(leaf, at)?,
            key_type: *leaf.get(at + 8)?,
            key_offset: u64_le(leaf, at + 9)?,
            data_at,
            data: leaf.get(data_at..data_at.checked_add(len)?)?,
        })
    })
}

/// The addresses an interior node points to.
fn children(node: &[u8]) -> impl Iterator<Item = u64> {
    entries(node, KEY_PTR_BYTES).map_while(|at| u64_le(node, at + KEY_BYTES))
}

/// The name in a `btrfs_inode_ref`.
fn inode_ref_name(item: &[u8]) -> Option<String> {
    let len = usize::from(u16_le(item, 8)?).min(MAX_NAME_BYTES);
    let name = str::from_utf8(item.get(10..10 + len)?).ok()?;
    (!name.is_empty() && !name.contains('\0')).then(|| name.to_owned())
}
