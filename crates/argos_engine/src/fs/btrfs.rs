//! btrfs: files that are gone, from the blocks its trees use and used before.
//!
//! btrfs never overwrites a tree block in place. What changes is written
//! elsewhere, and the block it replaces stays on the medium until something
//! takes its place. Each block states its volume, its address, the generation
//! that wrote it and the tree it was written for, all under a checksum. So the
//! former ones are found by reading where trees lie, and they are told from
//! those of today by following the trees of today.
//!
//! A file is deleted when a former leaf describes it and its tree has it no
//! more. Snapshots share the blocks they have in common with their source, so
//! which tree a leaf was written for matters as much as which tree leads to it.
//! Of a residual volume, the files that its last trees have are lost as well.
//!
//! Every address in a tree is **logical**. The chunk tree turns it into a
//! position on this device, and an address that no chunk has is never guessed
//! at.
//!
//! The superblocks and the chunk tree lie where a volume begins, and a later
//! format writes there first. Where the chunks lie is also in the tree of
//! devices, which is among all the others, and every block states its volume and
//! its address. So the blocks that a sweep of the medium finds are enough to put
//! a volume together that has lost the rest.
//!
//! Layout from the btrfs on-disk format documentation and from
//! `include/uapi/linux/btrfs_tree.h`.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::collections::btree_map::{BTreeMap, Entry};
use std::io::{Read, Seek, SeekFrom};
use std::iter;
use std::mem;
use std::ops::{Range, RangeInclusive};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crc32c::crc32c;

use super::{
    ExtentBuilder, Files, FsKind, KnownFile, MAX_DELETED_ITEMS, MAX_EXTENTS_PER_FILE,
    MAX_ITEMS_IN_MEMORY, MAX_NODES_QUEUED, MAX_NODES_VISITED, PathInterner, Volume, array,
    for_each_block, keep_newest, read_exact_at, read_zero_filled, readable_chunks, u16_le, u32_le,
    u64_le, unix_time,
};
use crate::finding::{ByteOffset, ByteRange, Confidence, Spans, Timestamps};

/// Superblock magic: `_BHRfS_M`.
const SUPERBLOCK_MAGIC: u64 = u64::from_le_bytes(*b"_BHRfS_M");

/// Bytes of one superblock copy.
const SUPERBLOCK_BYTES: usize = 4096;

/// Where the copies of the superblock lie in a volume, the primary first. Each
/// states which of these it is, so any copy fixes where the volume begins.
pub(super) const MIRROR_OFFSETS: [u64; 4] =
    [0x1_0000, 0x400_0000, 0x40_0000_0000, 0x4_0000_0000_0000];

/// The checksum this reader verifies. A volume sealed with another one yields
/// nothing, rather than something unverified.
const CSUM_TYPE_CRC32C: u16 = 0;

/// The feature of a volume that was given another identity: its blocks keep the
/// one they had, which the superblock then states as well.
const INCOMPAT_METADATA_UUID: u64 = 1 << 10;

const BLOCK_SIZES: [u64; 5] = [4096, 8192, 16_384, 32_768, 65_536];
const MAX_BLOCK_BYTES: u64 = 65_536;
const USUAL_SECTOR_BYTES: u64 = 4096;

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
const KEY_EXTENT_ITEM: u8 = 168;
const KEY_DEVICE_EXTENT: u8 = 204;
const KEY_DEVICE_ITEM: u8 = 216;
const KEY_CHUNK_ITEM: u8 = 228;

/// The trees read here: the one of roots, the one of extents, the one of chunks,
/// the one of devices, the files of the volume itself, and the range subvolumes
/// and snapshots are numbered in.
const ROOT_TREE: u64 = 1;
const EXTENT_TREE: u64 = 2;
const CHUNK_TREE: u64 = 3;
const DEVICE_TREE: u64 = 4;
const FS_TREE: u64 = 5;
const SUBVOLUME_TREES: RangeInclusive<u64> = 256..=u64::MAX - 255;

/// The folder in the tree of roots, whose only entry is the tree that is mounted.
/// It is made with the volume, and nothing writes its inode again
/// (`BTRFS_ROOT_TREE_DIR_OBJECTID`).
const ROOT_TREE_DIRECTORY: u64 = 6;

/// The kinds of file extent that hold content. The third is space allotted and
/// not written yet.
const EXTENT_INLINE: u8 = 0;
const EXTENT_REGULAR: u8 = 1;

/// What a chunk is for: the chunk tree, or the other trees.
const UNKNOWN_FLAGS: u64 = 0;
const BLOCK_GROUP_SYSTEM: u64 = 1 << 1;
const BLOCK_GROUP_METADATA: u64 = 1 << 2;
const BLOCK_GROUP_RAID0: u64 = 1 << 3;
const BLOCK_GROUP_RAID10: u64 = 1 << 6;
const BLOCK_GROUP_RAID5: u64 = 1 << 7;
const BLOCK_GROUP_RAID6: u64 = 1 << 8;

/// Chunk profiles that spread one stripe over several devices: RAID 0, 10, 5
/// and 6. Part of each is on a device this scan does not see, so where the
/// content of such a chunk lies is not known.
const STRIPED_PROFILES: u64 =
    BLOCK_GROUP_RAID0 | BLOCK_GROUP_RAID10 | BLOCK_GROUP_RAID5 | BLOCK_GROUP_RAID6;

/// Most copies of a chunk. `DUP` keeps two on one device, and `RAID1C4` one on
/// each of four.
const MAX_COPIES: usize = 4;

/// Most chunks that begin at or before an address and are asked whether they
/// had it. Chunks do not overlap, but one that is given up can leave its
/// addresses to several others in turn.
const MAX_OVERLAPPING_CHUNKS: usize = 16;

/// Most volumes without a superblock that are put together, and most of the
/// blocks of one that are tried for how large they are.
const MAX_VOLUMES: usize = 64;
const MAX_BLOCKS_TRIED: usize = 16;

/// Most places that are held of where one of them could begin. Its blocks all
/// show the same, and each copy one other for every chunk.
const MAX_START_CANDIDATES: usize = 1 << 16;

/// Generations that a superblock leads to: the last, and the three before it
/// that btrfs keeps for recovery.
const KEPT_GENERATIONS: usize = 4;

/// The file-type bits of a mode, and the value for a regular file.
const MODE_TYPE_MASK: u32 = 0xF000;
const MODE_DIRECTORY: u32 = 0x4000;
const MODE_REGULAR_FILE: u32 = 0x8000;

/// The number of the uppermost folder of every tree of files.
const ROOT_DIRECTORY: u64 = 256;

/// Longest name the format allows.
const MAX_NAME_BYTES: usize = 255;

/// A tree block as a sweep of the medium notes it, by its header alone.
///
/// Its checksum is not verified: how much it covers is for the volume to say.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TreeBlock {
    /// The identity that its volume gives to blocks.
    volume: [u8; 16],
    /// The tree it was written for.
    tree: u64,
    /// Where it lies on the medium, and its address in the volume.
    at: ByteOffset,
    address: u64,
}

impl TreeBlock {
    /// Reads the header that `raw`, which lies at `at`, begins with.
    ///
    /// The sweep asks this of every sector, so the flags come first: they are
    /// the same in every block.
    pub(super) fn parse(raw: &[u8], at: ByteOffset) -> Option<Self> {
        const WRITTEN: u64 = 1;
        const RELOCATED: u64 = 1 << 1;
        const MIXED_BACKREF_REVISION: u64 = 1 << 56;

        if u64_le(raw, 56)? & !RELOCATED != MIXED_BACKREF_REVISION | WRITTEN {
            return None;
        }
        let is_crc32c = raw.get(4..32)?.iter().all(|byte| *byte == 0);
        is_crc32c.then_some(Self {
            volume: array(raw, 32)?,
            tree: u64_le(raw, 88)?,
            at,
            address: u64_le(raw, 48)?,
        })
    }
}

/// Whether `block` is a superblock, the first or a copy.
pub(super) fn is_superblock(block: &[u8]) -> bool {
    Superblock::parse(block).is_some()
}

/// A btrfs volume, with the map from its addresses to this device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Btrfs {
    range: ByteRange,
    /// The identity that its tree blocks state.
    metadata_uuid: [u8; 16],
    sector_bytes: u64,
    node_bytes: u64,
    /// The number of this device.
    device_id: u64,
    /// The trees of roots, of the last generation and of those before it that
    /// are known, the newest first.
    root_trees: Vec<BlockPointer>,
    /// By address, each with the first generation known to have it. Those that
    /// were given up are among them.
    chunks: Vec<(Chunk, u64)>,
    formatted: Option<SystemTime>,
}

impl Btrfs {
    /// Reads the volume that the superblock at `anchor` belongs to, and maps its
    /// chunks.
    ///
    /// A superblock says which of its copies it is, and so where the volume
    /// begins. The newest copy that verifies is the one read, so a volume whose
    /// primary was overwritten still opens.
    ///
    /// The superblock has the chunks that hold the chunk tree. The former leaves
    /// of that tree are there too, with the chunks that were given up since, and
    /// some of these held the chunk tree before. Then the leaves are read that
    /// tell of chunks and lie elsewhere. They are among `blocks`, the tree blocks
    /// that a sweep of the medium found.
    pub fn locate<R: Read + Seek>(
        src: &mut R,
        anchor: ByteOffset,
        blocks: &[TreeBlock],
    ) -> Option<Self> {
        let (start, superblock) = Superblock::read_newest(src, anchor)?;
        let mut volume = Self {
            range: ByteRange::new(start, superblock.device_bytes),
            metadata_uuid: superblock.metadata_uuid,
            sector_bytes: superblock.sector_bytes,
            node_bytes: superblock.node_bytes,
            device_id: superblock.device_id,
            root_trees: iter::once(superblock.root_tree)
                .chain(superblock.backup_root_trees)
                .collect(),
            chunks: Vec::new(),
            formatted: None,
        };
        let mut map = volume.read_system_chunks(src, superblock.system_chunks);
        volume.chunks = map.clone().into_chunks(superblock.device_count);
        volume.read_chunk_leaves(src, blocks, &mut map);
        volume.chunks = map.into_chunks(superblock.device_count);
        volume.formatted = volume.read_format_time(src);
        Some(volume)
    }

    /// The volumes that have lost their superblocks, by what their tree `blocks`
    /// say, which a sweep of the medium found and which are in order.
    ///
    /// `known` are those that have one, and `starts` is where partitions begin.
    pub fn from_blocks<R: Read + Seek>(
        src: &mut R,
        blocks: &[TreeBlock],
        known: &[&Self],
        partition_starts: &[ByteOffset],
    ) -> Vec<Self> {
        let is_known = |volume| known.iter().any(|known| known.metadata_uuid == volume);
        let mut volumes: Vec<&[TreeBlock]> = blocks
            .chunk_by(|one, other| one.volume == other.volume)
            .filter(|blocks| !is_known(blocks[0].volume))
            .collect();
        volumes.sort_by_key(|blocks| Reverse(blocks.len()));
        volumes
            .into_iter()
            .take(MAX_VOLUMES)
            .filter_map(|blocks| Self::assemble(src, blocks, partition_starts))
            .collect()
    }

    /// The bytes it covers, and the unit it allocates in.
    #[must_use]
    pub fn volume(&self) -> Volume {
        let ByteRange { start, len } = self.range;
        Volume {
            formatted: self.formatted,
            ..Volume::residual(FsKind::Btrfs, start, len, self.sector_bytes)
        }
    }

    /// The files that former leaves describe and their tree has no more, and those
    /// that it has.
    ///
    /// The leaves are those in the chunks for trees, and those among `blocks`,
    /// which a sweep of the medium found, that lie anywhere else.
    pub fn recover_deleted<R: Read + Seek>(&self, src: &mut R, blocks: &[TreeBlock]) -> Files {
        let Some(reachable) = self.read_generations(src) else {
            return Files::default();
        };
        let Some(mut found) = self.classify_blocks(src, blocks, &reachable) else {
            return Files::default();
        };
        let (deleted, last_references) = self.read_deleted_files(src, &reachable, &mut found);
        let existing = self.read_existing_files(src, &mut found);
        self.add_extents_in_use(src, &last_references, &mut found);
        Files {
            deleted,
            existing,
            in_use: found.in_use,
        }
    }
}

impl Btrfs {
    /// The volume that all of `blocks` are of, if any of them says where its
    /// addresses lie.
    fn assemble<R: Read + Seek>(
        src: &mut R,
        blocks: &[TreeBlock],
        partition_starts: &[ByteOffset],
    ) -> Option<Self> {
        let mut volume = Self {
            range: ByteRange::new(ByteOffset::new(0), 0),
            metadata_uuid: blocks.first()?.volume,
            sector_bytes: USUAL_SECTOR_BYTES,
            node_bytes: detect_node_bytes(src, blocks)?,
            device_id: 0,
            root_trees: Vec::new(),
            chunks: Vec::new(),
            formatted: None,
        };
        let mut map = ChunkMap::default();
        volume.read_chunk_leaves(src, blocks, &mut map);
        let device_bytes = map.device_bytes.clone();
        volume.chunks = map.into_chunks(1);
        let start = volume.locate_start(blocks, partition_starts)?;
        volume.device_id = start.device;
        let len = match device_bytes.get(&start.device) {
            Some((_, bytes)) => *bytes,
            None => volume.end_of_last_chunk(),
        };
        volume.range = ByteRange::new(ByteOffset::new(start.offset), len);
        volume.root_trees = volume.find_root_trees(src, blocks);
        volume.formatted = volume.read_format_time(src);
        Some(volume)
    }

    /// The device that `blocks` lie on, and where the volume begins there: so that
    /// the most of them are where a chunk has the address that they state.
    ///
    /// Of a chunk with a copy, each block shows a second beginning, as far from
    /// the first as the copies are from each other. The two are equals when
    /// all of one copy is gone, or on another device. Then it is the one among
    /// `starts`, if any is, or else the first.
    fn locate_start(
        &self,
        blocks: &[TreeBlock],
        partition_starts: &[ByteOffset],
    ) -> Option<DeviceOffset> {
        let mut votes: BTreeMap<DeviceOffset, usize> = BTreeMap::new();
        for block in blocks {
            // A chunk and the extents of devices for it say the same.
            let copies: BTreeSet<DeviceOffset> = self
                .chunks_covering(block.address, self.node_bytes)
                .flat_map(|(chunk, _)| chunk.copies_of(block.address))
                .collect();
            for DeviceOffset { device, offset } in copies {
                let Some(offset) = block.at.get().checked_sub(offset) else {
                    continue;
                };
                let start = DeviceOffset { device, offset };
                if votes.len() < MAX_START_CANDIDATES || votes.contains_key(&start) {
                    *votes.entry(start).or_default() += 1;
                }
            }
        }
        let best = votes.into_iter().max_by_key(|(start, votes)| {
            let begins_partition = partition_starts.contains(&ByteOffset::new(start.offset));
            let lowest_first = Reverse((start.offset, start.device));
            (*votes, begins_partition, lowest_first)
        });
        best.map(|(start, _)| start)
    }

    fn end_of_last_chunk(&self) -> u64 {
        let ends = self.chunks.iter().flat_map(|(chunk, _)| {
            let copies = chunk.copies.iter();
            let here = copies.filter(|copy| copy.device == self.device_id);
            here.map(|copy| copy.offset.saturating_add(chunk.len))
        });
        ends.max().unwrap_or(0)
    }

    /// The trees of roots of the last generations that `blocks` have any of. The
    /// root of one is written in every generation, and is its uppermost block.
    fn find_root_trees<R: Read + Seek>(
        &self,
        src: &mut R,
        blocks: &[TreeBlock],
    ) -> Vec<BlockPointer> {
        let mut uppermost: BTreeMap<u64, (u8, u64)> = BTreeMap::new();
        let root_tree_blocks = self.own_blocks(blocks, ROOT_TREE..=ROOT_TREE);
        self.visit_blocks(src, root_tree_blocks, |block| {
            let root = uppermost.entry(block.pointer.generation).or_default();
            *root = (block.level, block.pointer.address).max(*root);
            if uppermost.len() > KEPT_GENERATIONS {
                uppermost.pop_first();
            }
        });
        let newest_first = uppermost.into_iter().rev();
        newest_first
            .map(|(generation, (_, address))| BlockPointer {
                address,
                generation,
            })
            .collect()
    }

    /// When the volume was formatted, by the last tree of roots that says it.
    fn read_format_time<R: Read + Seek>(&self, src: &mut R) -> Option<SystemTime> {
        let mut seen = BTreeSet::new();
        self.root_trees.iter().find_map(|root| {
            let mut formatted = None;
            self.walk_tree(src, *root, &mut seen, |block, waiting| {
                waiting.extend(block.children());
                let directory = block.items().find(|item| {
                    (item.object_id, item.key_type) == (ROOT_TREE_DIRECTORY, KEY_INODE_ITEM)
                });
                formatted = formatted.or_else(|| u64_le(directory?.data, 136));
            });
            unix_time(Duration::from_secs(formatted?))
        })
    }
}

/// Bytes of the tree blocks of the volume that `blocks` are of: as many as the
/// checksum of one of them is for.
fn detect_node_bytes<R: Read + Seek>(src: &mut R, blocks: &[TreeBlock]) -> Option<u64> {
    blocks.iter().take(MAX_BLOCKS_TRIED).find_map(|block| {
        let raw = read_zero_filled(src, block.at.get(), MAX_BLOCK_BYTES);
        let checksum = u32_le(&raw, 0)?;
        BLOCK_SIZES.into_iter().find(|bytes| {
            let end = usize::try_from(*bytes).unwrap_or(usize::MAX);
            let body = raw.get(32..end);
            body.is_some_and(|body| crc32c(body) == checksum)
        })
    })
}

/// What a superblock says of its volume.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Superblock {
    /// Which of [`MIRROR_OFFSETS`] this copy is.
    own_offset: u64,
    /// The identity of the volume, and the one its tree blocks state.
    fsid: [u8; 16],
    metadata_uuid: [u8; 16],
    sector_bytes: u64,
    node_bytes: u64,
    /// How many devices there are, the number of this one, and its share. The
    /// size of the whole pool would reach past it.
    device_count: u64,
    device_id: u64,
    device_bytes: u64,
    /// The tree of roots of today, and those of the generations before it that
    /// btrfs keeps for recovery, the newest first.
    root_tree: BlockPointer,
    backup_root_trees: Vec<BlockPointer>,
    /// The chunks that hold the chunk tree itself.
    system_chunks: Vec<Chunk>,
}

impl Superblock {
    fn parse(raw: &[u8]) -> Option<Self> {
        const SYSTEM_CHUNK_ARRAY: Range<usize> = 811..2859;
        const BACKUP_ROOTS: Range<usize> = 2859..3531;
        const BACKUP_ROOT_BYTES: usize = 168;

        if u64_le(raw, 64)? != SUPERBLOCK_MAGIC || u16_le(raw, 196)? != CSUM_TYPE_CRC32C {
            return None;
        }
        if crc32c(raw.get(32..SUPERBLOCK_BYTES)?) != u32_le(raw, 0)? {
            return None;
        }
        let fsid = array(raw, 32)?;
        let has_metadata_uuid = u64_le(raw, 188)? & INCOMPAT_METADATA_UUID != 0;
        let system_chunks_len = usize::try_from(u32_le(raw, 160)?).ok()?;
        let system_chunks = raw.get(SYSTEM_CHUNK_ARRAY)?.get(..system_chunks_len)?;
        let mut backup_root_trees: Vec<BlockPointer> = BACKUP_ROOTS
            .step_by(BACKUP_ROOT_BYTES)
            .filter_map(|at| BlockPointer::parse(raw, at, at + 8))
            .collect();
        backup_root_trees.sort_by_key(|root| Reverse(root.generation));
        let superblock = Self {
            own_offset: u64_le(raw, 48)?,
            fsid,
            metadata_uuid: if has_metadata_uuid {
                array(raw, 571)?
            } else {
                fsid
            },
            sector_bytes: u32_le(raw, 144)?.into(),
            node_bytes: u32_le(raw, 148)?.into(),
            device_count: u64_le(raw, 136)?,
            device_id: u64_le(raw, 201)?,
            device_bytes: u64_le(raw, 209)?,
            root_tree: BlockPointer::parse(raw, 80, 72)?,
            backup_root_trees,
            system_chunks: Chunk::parse_array(system_chunks),
        };
        let is_consistent = MIRROR_OFFSETS.contains(&superblock.own_offset)
            && BLOCK_SIZES.contains(&superblock.sector_bytes)
            && BLOCK_SIZES.contains(&superblock.node_bytes)
            && superblock.sector_bytes <= superblock.node_bytes;
        is_consistent.then_some(superblock)
    }

    fn read_newest<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<(ByteOffset, Self)> {
        let mut newest = Self::parse(&read_exact_at(src, anchor.get(), SUPERBLOCK_BYTES)?)?;
        let start = ByteOffset::new(anchor.get().checked_sub(newest.own_offset)?);
        for mirror in MIRROR_OFFSETS {
            if let Some(at) = start.checked_add(mirror)
                && let Some(raw) = read_exact_at(src, at.get(), SUPERBLOCK_BYTES)
                && let Some(copy) = Self::parse(&raw)
                && copy.own_offset == mirror
                && copy.fsid == newest.fsid
                && copy.root_tree.generation > newest.root_tree.generation
            {
                newest = copy;
            }
        }
        Some((start, newest))
    }
}

/// Where a tree leads to: an address, and the generation that wrote there. A
/// block found at the address is the one meant only when it states both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct BlockPointer {
    address: u64,
    generation: u64,
}

impl BlockPointer {
    fn parse(raw: &[u8], address_at: usize, generation_at: usize) -> Option<Self> {
        Some(Self {
            address: u64_le(raw, address_at)?,
            generation: u64_le(raw, generation_at)?,
        })
    }
}

/// A range of addresses, and which devices hold it where.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Chunk {
    address: u64,
    len: u64,
    /// What it is for, and its profile. Zero when only a device tells of it.
    flags: u64,
    /// The device that each of its copies is on, and where that begins. There is
    /// none of a chunk of which each device has only stripes.
    copies: Vec<DeviceOffset>,
}

impl Chunk {
    /// Reads the `btrfs_chunk` at the start of `raw`, which has the addresses
    /// from `address` on, and returns it with its length in bytes.
    fn parse(raw: &[u8], address: u64) -> Option<(Self, usize)> {
        let flags = u64_le(raw, 24)?;
        let stripe_count = usize::from(u16_le(raw, 44)?);
        let end = CHUNK_STRIPES_AT + stripe_count * STRIPE_BYTES;
        let (stripes, _) = raw.get(CHUNK_STRIPES_AT..end)?.as_chunks::<STRIPE_BYTES>();
        if stripes.is_empty() {
            return None;
        }
        let is_striped = flags & STRIPED_PROFILES != 0;
        let copies = if is_striped { &[] } else { stripes };
        let chunk = Self {
            address,
            len: u64_le(raw, 0)?,
            flags,
            copies: copies
                .iter()
                .take(MAX_COPIES)
                .filter_map(|stripe| DeviceOffset::parse(stripe))
                .collect(),
        };
        Some((chunk, end))
    }

    /// Reads the superblock's array of keys and chunks.
    fn parse_array(mut array: &[u8]) -> Vec<Self> {
        let mut chunks = Vec::new();
        while let Some((key, rest)) = array.split_at_checked(KEY_BYTES)
            && let Some(address) = u64_le(key, 9)
            && let Some((chunk, len)) = Self::parse(rest, address)
        {
            chunks.push(chunk);
            array = &rest[len..];
        }
        chunks
    }

    fn copies_of(&self, address: u64) -> impl Iterator<Item = DeviceOffset> {
        let skip = address - self.address;
        self.copies.iter().map(move |copy| DeviceOffset {
            device: copy.device,
            offset: copy.offset.saturating_add(skip),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DeviceOffset {
    device: u64,
    offset: u64,
}

impl DeviceOffset {
    fn parse(stripe: &[u8]) -> Option<Self> {
        Some(Self {
            device: u64_le(stripe, 0)?,
            offset: u64_le(stripe, 8)?,
        })
    }
}

impl Btrfs {
    fn read_system_chunks<R: Read + Seek>(&self, src: &mut R, known: Vec<Chunk>) -> ChunkMap {
        let mut map = ChunkMap::default();
        map.chunks
            .extend(known.iter().map(|chunk| (chunk.clone(), 0)));
        let mut waiting = known;
        let mut swept = Spans::default();
        while let Some(chunk) = waiting.pop() {
            self.sweep_chunk(src, &chunk, &mut swept, |block| {
                waiting.extend(map.add_leaf(block));
            });
        }
        map
    }

    fn read_chunk_leaves<R: Read + Seek>(
        &self,
        src: &mut R,
        blocks: &[TreeBlock],
        map: &mut ChunkMap,
    ) {
        let leaves = self.own_blocks(blocks, CHUNK_TREE..=DEVICE_TREE);
        self.visit_blocks(src, leaves, |leaf| {
            map.add_leaf(leaf);
        });
    }

    /// The chunks that had the `len` bytes at `address`, each with the first
    /// generation known to have it.
    fn chunks_covering(&self, address: u64, len: u64) -> impl Iterator<Item = &(Chunk, u64)> {
        let end = self
            .chunks
            .partition_point(|(chunk, _)| chunk.address <= address);
        self.chunks[..end]
            .iter()
            .rev()
            .take(MAX_OVERLAPPING_CHUNKS)
            .filter(move |(chunk, _)| chunk.len.saturating_sub(address - chunk.address) >= len)
    }

    /// The chunks that had the `len` bytes at an address, first the one that had
    /// them in that generation.
    fn chunks_by_generation(&self, address: u64, len: u64, generation: u64) -> Vec<&Chunk> {
        let mut chunks: Vec<_> = self.chunks_covering(address, len).collect();
        chunks.sort_by_key(|(_, first)| {
            let is_newer = *first > generation;
            (is_newer, first.abs_diff(generation))
        });
        chunks.into_iter().map(|(chunk, _)| chunk).collect()
    }

    /// Where this device holds each copy of an address that `chunk` has.
    fn medium_offsets(&self, chunk: &Chunk, address: u64) -> impl Iterator<Item = u64> {
        chunk
            .copies_of(address)
            .filter(|copy| copy.device == self.device_id)
            .map(|copy| self.range.start.get().saturating_add(copy.offset))
    }

    /// Every place that has the `len` bytes at an address today.
    fn current_copies(&self, address: u64, len: u64) -> impl Iterator<Item = ByteRange> {
        self.chunks_by_generation(address, len, u64::MAX)
            .into_iter()
            .take(1)
            .flat_map(move |chunk| self.medium_offsets(chunk, address))
            .map(move |at| ByteRange::new(ByteOffset::new(at), len))
    }
}

/// What the leaves of two trees say of where the addresses of a volume lie: the
/// tree of chunks, and the one of devices.
#[derive(Clone, Default)]
struct ChunkMap {
    /// Each chunk, with the first generation known to have it.
    chunks: BTreeMap<Chunk, u64>,
    /// The extents that devices have for a chunk, likewise.
    device_extents: BTreeMap<DeviceExtent, u64>,
    /// The bytes of each device, as the last generation that is known says.
    device_bytes: BTreeMap<u64, (u64, u64)>,
}

impl ChunkMap {
    /// Adds what `leaf` says, and returns the chunks it adds that are for the
    /// chunk tree.
    fn add_leaf(&mut self, leaf: &VerifiedBlock<'_>) -> Vec<Chunk> {
        let generation = leaf.pointer.generation;
        let mut new_system_chunks = Vec::new();
        for item in leaf.items() {
            if item.key_type == KEY_CHUNK_ITEM
                && let Some((chunk, _)) = Chunk::parse(item.data, item.offset)
            {
                let is_system = chunk.flags & BLOCK_GROUP_SYSTEM != 0;
                let system_chunk = is_system.then(|| chunk.clone());
                if note_first_generation(&mut self.chunks, chunk, generation) {
                    new_system_chunks.extend(system_chunk);
                }
            } else if item.key_type == KEY_DEVICE_ITEM
                && let Some(bytes) = u64_le(item.data, 8)
            {
                keep_newest(&mut self.device_bytes, item.offset, generation, bytes);
            } else if item.key_type == KEY_DEVICE_EXTENT
                && let Some(extent) = DeviceExtent::parse(&item)
            {
                note_first_generation(&mut self.device_extents, extent, generation);
            }
        }
        new_system_chunks
    }

    /// Whether all that is known is of one device.
    fn is_on_one_device(&self) -> bool {
        let of_copies = self.chunks.keys().flat_map(|chunk| &chunk.copies);
        let of_extents = self.device_extents.keys().map(|extent| &extent.start);
        let of_starts = of_copies.chain(of_extents).map(|start| start.device);
        let mut devices = self.device_bytes.keys().copied().chain(of_starts);
        devices
            .next()
            .is_none_or(|first| devices.all(|device| device == first))
    }

    /// The chunks by address, each with the first generation known to have it.
    ///
    /// An extent does not say whether it is a copy of its chunk or a stripe. It
    /// is a copy when the volume has one device, and then it says as much as the
    /// chunk does.
    fn into_chunks(mut self, device_count: u64) -> Vec<(Chunk, u64)> {
        let extents_are_copies = device_count == 1 && self.is_on_one_device();
        if extents_are_copies {
            let mut copies: BTreeMap<(u64, u64, u64), Vec<DeviceOffset>> = BTreeMap::new();
            for (extent, first_generation) in self.device_extents {
                let chunk = (extent.chunk_address, extent.len, first_generation);
                let copies = copies.entry(chunk).or_default();
                if copies.len() < MAX_COPIES {
                    copies.push(extent.start);
                }
            }
            let chunks = copies.into_iter().map(|((address, len, first), copies)| {
                let chunk = Chunk {
                    address,
                    len,
                    flags: UNKNOWN_FLAGS,
                    copies,
                };
                (chunk, first)
            });
            self.chunks.extend(chunks);
        }
        self.chunks.into_iter().collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DeviceExtent {
    chunk_address: u64,
    start: DeviceOffset,
    len: u64,
}

impl DeviceExtent {
    fn parse(item: &Item<'_>) -> Option<Self> {
        Some(Self {
            chunk_address: u64_le(item.data, 16)?,
            start: DeviceOffset {
                device: item.object_id,
                offset: item.offset,
            },
            len: u64_le(item.data, 24)?,
        })
    }
}

/// Notes that `fact` was so in `generation`, unless an earlier one is known, and
/// says whether it is new.
fn note_first_generation<K: Ord>(known: &mut BTreeMap<K, u64>, fact: K, generation: u64) -> bool {
    let is_full = known.len() >= MAX_DELETED_ITEMS;
    match known.entry(fact) {
        Entry::Occupied(mut first) => {
            *first.get_mut() = generation.min(*first.get());
            false
        }
        Entry::Vacant(_) if is_full => false,
        Entry::Vacant(place) => {
            place.insert(generation);
            true
        }
    }
}

impl Btrfs {
    /// Where those of `blocks` lie that are of this volume and of one of these
    /// trees.
    ///
    /// One that does not lie where a chunk has its address is of a copy of the
    /// volume. When no chunk is known to have that, it can be anywhere.
    fn own_blocks(
        &self,
        blocks: &[TreeBlock],
        trees: RangeInclusive<u64>,
    ) -> impl Iterator<Item = ByteOffset> {
        let is_in_place = |block: &TreeBlock| {
            let mut offsets = self
                .chunks_covering(block.address, self.node_bytes)
                .flat_map(|(chunk, _)| self.medium_offsets(chunk, block.address))
                .peekable();
            let is_unmapped = offsets.peek().is_none();
            is_unmapped || offsets.any(|offset| offset == block.at.get())
        };
        blocks
            .iter()
            .filter(move |block| block.volume == self.metadata_uuid && trees.contains(&block.tree))
            .filter(move |block| is_in_place(block))
            .map(|block| block.at)
    }

    /// Hands `visit` the tree blocks at `places`, in the order of the medium.
    fn visit_blocks<R: Read + Seek>(
        &self,
        src: &mut R,
        offsets: impl IntoIterator<Item = ByteOffset>,
        mut visit: impl FnMut(&VerifiedBlock<'_>),
    ) {
        let mut offsets: Vec<ByteOffset> = offsets.into_iter().collect();
        offsets.sort_unstable();
        for_each_block(src, &offsets, self.node_len(), |at, raw| {
            if let Some(block) = self.verify(raw, at) {
                visit(&block);
            }
        });
    }

    /// Hands `visit` every tree block where `chunk` lies, those that no tree has
    /// any more included. A block that was written twice comes twice.
    ///
    /// `swept` has the places read before, which chunks can have in turn. None is
    /// read twice.
    fn sweep_chunk<R: Read + Seek>(
        &self,
        src: &mut R,
        chunk: &Chunk,
        swept: &mut Spans,
        mut visit: impl FnMut(&VerifiedBlock<'_>),
    ) {
        let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
        for start in self.medium_offsets(chunk, chunk.address) {
            let copy = start..start.saturating_add(chunk.len).min(medium_len);
            for unread in swept.gaps_in(copy.clone()) {
                self.sweep_range(src, unread, &mut visit);
            }
            swept.insert(copy);
        }
    }

    fn sweep_range<R: Read + Seek>(
        &self,
        src: &mut R,
        Range { start, end }: Range<u64>,
        visit: &mut impl FnMut(&VerifiedBlock<'_>),
    ) {
        let node_len = self.node_len();
        for (skip, nodes) in readable_chunks(src, vec![start], end - start, node_len) {
            let offsets = (start + skip..).step_by(node_len);
            for (at, raw) in offsets.zip(nodes.chunks_exact(node_len)) {
                if let Some(block) = self.verify(raw, ByteOffset::new(at)) {
                    visit(&block);
                }
            }
        }
    }

    /// Follows the tree at `root`. `visit` gets each block, and adds those it
    /// leads to that are to be followed as well.
    ///
    /// `seen` has the places read, over every tree that shares it. None is read
    /// twice, so a cycle ends (`A-UNTRUSTED-ONDISK`).
    fn walk_tree<R: Read + Seek>(
        &self,
        src: &mut R,
        root: BlockPointer,
        seen: &mut BTreeSet<u64>,
        mut visit: impl FnMut(&VerifiedBlock<'_>, &mut Vec<BlockPointer>),
    ) {
        let mut waiting = vec![root];
        while let Some(next) = waiting.pop() {
            let copies = self
                .chunks_by_generation(next.address, self.node_bytes, next.generation)
                .into_iter()
                .flat_map(|chunk| self.medium_offsets(chunk, next.address));
            for at in copies {
                if seen.len() < MAX_NODES_VISITED
                    && seen.insert(at)
                    && let Some(raw) = read_exact_at(src, at, self.node_len())
                    && let Some(block) = self.verify(&raw, ByteOffset::new(at))
                    && block.pointer == next
                {
                    visit(&block, &mut waiting);
                    waiting.truncate(MAX_NODES_QUEUED);
                    break;
                }
            }
        }
    }

    /// The tree block that `raw` is, which lies at `at`, when its volume and its
    /// checksum are right.
    fn verify<'a>(&self, raw: &'a [u8], at: ByteOffset) -> Option<VerifiedBlock<'a>> {
        if array(raw, 32)? != self.metadata_uuid || u32_le(raw, 0)? != crc32c(raw.get(32..)?) {
            return None;
        }
        Some(VerifiedBlock {
            raw,
            range: ByteRange::new(at, self.node_bytes),
            pointer: BlockPointer::parse(raw, 48, 80)?,
            tree: u64_le(raw, 88)?,
            level: *raw.get(100)?,
        })
    }

    fn node_len(&self) -> usize {
        usize::try_from(self.node_bytes).unwrap_or(usize::MAX)
    }
}

/// A block of a tree, whose volume and checksum are right.
struct VerifiedBlock<'a> {
    raw: &'a [u8],
    /// Where it lies on the medium.
    range: ByteRange,
    pointer: BlockPointer,
    /// The tree it was written for. Its snapshots have it as well.
    tree: u64,
    level: u8,
}

impl<'a> VerifiedBlock<'a> {
    /// Where its entries begin, each `size` bytes long: as many as it states,
    /// and never more than it holds.
    fn entry_offsets(&self, size: usize) -> impl Iterator<Item = usize> + use<> {
        let stated = u32_le(self.raw, 96).map_or(0, |count| count as usize);
        let held = self.raw.len().saturating_sub(HEADER_BYTES) / size;
        (0..stated.min(held)).map(move |index| HEADER_BYTES + index * size)
    }

    /// The items of a leaf, up to the first that reaches past it. An interior
    /// node has none.
    fn items(&self) -> impl Iterator<Item = Item<'a>> + use<'a> {
        let leaf = if self.level == 0 { self.raw } else { &[] };
        self.entry_offsets(ITEM_BYTES).map_while(move |at| {
            let data_at = HEADER_BYTES.checked_add(u32_le(leaf, at + KEY_BYTES)? as usize)?;
            let len = u32_le(leaf, at + KEY_BYTES + 4)? as usize;
            Some(Item {
                object_id: u64_le(leaf, at)?,
                key_type: *leaf.get(at + 8)?,
                offset: u64_le(leaf, at + 9)?,
                data_at,
                data: leaf.get(data_at..data_at.checked_add(len)?)?,
            })
        })
    }

    /// The blocks an interior node leads to. A leaf leads to none.
    fn children(&self) -> impl Iterator<Item = BlockPointer> + use<'a> {
        let node = if self.level > 0 { self.raw } else { &[] };
        self.entry_offsets(KEY_PTR_BYTES)
            .map_while(move |at| BlockPointer::parse(node, at + KEY_BYTES, at + KEY_BYTES + 8))
    }
}

/// One item of a leaf, with its key.
struct Item<'a> {
    /// The object it is about: an inode, a tree, or the address of an extent.
    object_id: u64,
    key_type: u8,
    offset: u64,
    /// Where `data` begins in the block.
    data_at: usize,
    data: &'a [u8],
}

impl Btrfs {
    /// The blocks that the generations that are known lead to, and the trees of
    /// the last. `None` when these are more than are held.
    fn read_generations<R: Read + Seek>(&self, src: &mut R) -> Option<ReachableBlocks> {
        let mut seen = BTreeSet::new();
        let mut reachable = ReachableBlocks::default();
        for (age, root_tree) in self.root_trees.iter().enumerate() {
            let trees_before_snapshots = self.read_tree_roots(src, *root_tree, &mut seen);
            for (tree, root) in trees_before_snapshots {
                let current_tree = (age == 0).then_some(tree);
                reachable.current_trees.extend(current_tree);
                reachable.add(root, current_tree);
                self.walk_tree(src, root, &mut seen, |node, waiting| {
                    let are_leaves = node.level == 1;
                    for child in node.children() {
                        if reachable.add(child, current_tree) && !are_leaves {
                            waiting.push(child);
                        }
                    }
                });
            }
        }
        let is_complete =
            seen.len() < MAX_NODES_VISITED && reachable.owners.len() < MAX_ITEMS_IN_MEMORY;
        is_complete.then_some(reachable)
    }

    /// The trees that the tree of roots at `root` leads to: those of files, and
    /// the one of extents. One without references is being deleted.
    fn read_tree_roots<R: Read + Seek>(
        &self,
        src: &mut R,
        root_tree: BlockPointer,
        seen: &mut BTreeSet<u64>,
    ) -> BTreeSet<(u64, BlockPointer)> {
        let mut roots = BTreeSet::new();
        self.walk_tree(src, root_tree, seen, |block, waiting| {
            waiting.extend(block.children());
            roots.extend(block.items().filter_map(|item| parse_root_item(&item)));
        });
        roots
    }
}

fn parse_root_item(item: &Item<'_>) -> Option<(u64, BlockPointer)> {
    let tree = item.object_id;
    let is_relevant = item.key_type == KEY_ROOT_ITEM && (is_file_tree(tree) || tree == EXTENT_TREE);
    let reference_count = u32_le(item.data, 216)?;
    let root = BlockPointer::parse(item.data, 176, 160)?;
    (is_relevant && reference_count > 0).then_some((tree, root))
}

/// Whether the tree with this number holds files, rather than what the
/// filesystem keeps about itself.
fn is_file_tree(tree: u64) -> bool {
    tree == FS_TREE || SUBVOLUME_TREES.contains(&tree)
}

#[derive(Default)]
struct ReachableBlocks {
    /// The trees of today.
    current_trees: BTreeSet<u64>,
    /// Every block, with the first tree of today that has it. There is none when
    /// only an earlier generation does.
    owners: BTreeMap<BlockPointer, Option<u64>>,
}

impl ReachableBlocks {
    fn add(&mut self, block: BlockPointer, current_tree: Option<u64>) -> bool {
        if self.owners.len() < MAX_ITEMS_IN_MEMORY
            && let Entry::Vacant(owner) = self.owners.entry(block)
        {
            owner.insert(current_tree);
            return true;
        }
        false
    }

    fn is_current(&self, block: &VerifiedBlock<'_>) -> bool {
        let owner = self.owners.get(&block.pointer).copied().flatten();
        owner.is_some_and(|tree| tree == block.tree || !self.current_trees.contains(&block.tree))
    }
}

impl Btrfs {
    fn classify_blocks<R: Read + Seek>(
        &self,
        src: &mut R,
        blocks: &[TreeBlock],
        reachable: &ReachableBlocks,
    ) -> Option<ClassifiedBlocks> {
        let mut found = ClassifiedBlocks::default();
        let mut swept = Spans::default();
        for (chunk, _) in &self.chunks {
            if chunk.flags & (BLOCK_GROUP_SYSTEM | BLOCK_GROUP_METADATA) != 0 {
                self.sweep_chunk(src, chunk, &mut swept, |block| found.add(block, reachable));
            }
        }
        let elsewhere = self
            .own_blocks(blocks, 0..=u64::MAX)
            .filter(|at| !swept.contains(at.get()));
        self.visit_blocks(src, elsewhere, |block| found.add(block, reachable));
        if found.seen.len() >= MAX_ITEMS_IN_MEMORY || found.current_files.is_full() {
            return None;
        }
        found.current_files.sort();
        Some(found)
    }

    fn read_deleted_files<R: Read + Seek>(
        &self,
        src: &mut R,
        reachable: &ReachableBlocks,
        found: &mut ClassifiedBlocks,
    ) -> (Vec<KnownFile>, BTreeMap<u64, u64>) {
        let mut deleted = FileVersions::default();
        self.visit_blocks(src, mem::take(&mut found.former_leaves), |leaf| {
            let confidence = if reachable.owners.contains_key(&leaf.pointer) {
                Confidence::FsMetadata
            } else {
                Confidence::JournalResidue
            };
            let is_current_tree = reachable.current_trees.contains(&leaf.tree);
            let files = &found.current_files;
            let is_deleted = |number, inode: Option<&Inode>| {
                if is_current_tree {
                    !files.has(leaf.tree, number)
                } else {
                    inode.is_none_or(|inode| !files.is_in_snapshot(number, inode.created_in))
                }
            };
            let has_inline_content = deleted.add_leaf(self, leaf, confidence, is_deleted);
            if !has_inline_content {
                found.in_use.insert(leaf.range);
            }
        });
        deleted.into_files(&mut found.folders)
    }

    fn read_existing_files<R: Read + Seek>(
        &self,
        src: &mut R,
        found: &mut ClassifiedBlocks,
    ) -> Vec<KnownFile> {
        let mut existing = FileVersions::default();
        self.visit_blocks(src, mem::take(&mut found.current_leaves), |leaf| {
            existing.add_leaf(self, leaf, Confidence::FsMetadata, |_, inode| {
                inode.is_none_or(|inode| inode.link_count > 0)
            });
        });
        existing.into_files(&mut found.folders).0
    }

    fn add_extents_in_use<R: Read + Seek>(
        &self,
        src: &mut R,
        last_references: &BTreeMap<u64, u64>,
        found: &mut ClassifiedBlocks,
    ) {
        self.visit_blocks(src, mem::take(&mut found.extent_leaves), |leaf| {
            for item in leaf.items().filter(|item| item.key_type == KEY_EXTENT_ITEM) {
                let created_in = u64_le(item.data, 8);
                let was_of_deleted_file = last_references
                    .get(&item.object_id)
                    .is_some_and(|last| created_in.is_none_or(|created_in| created_in <= *last));
                if !was_of_deleted_file {
                    let copies = self.current_copies(item.object_id, item.offset);
                    found.in_use.extend(copies);
                }
            }
        });
    }
}

#[derive(Default)]
struct ClassifiedBlocks {
    seen: BTreeSet<BlockPointer>,
    former_leaves: Vec<ByteOffset>,
    current_leaves: Vec<ByteOffset>,
    extent_leaves: Vec<ByteOffset>,
    current_files: CurrentFiles,
    folders: FolderCatalog,
    in_use: Spans,
}

impl ClassifiedBlocks {
    fn add(&mut self, block: &VerifiedBlock<'_>, reachable: &ReachableBlocks) {
        let is_first_copy =
            self.seen.len() < MAX_ITEMS_IN_MEMORY && self.seen.insert(block.pointer);
        let is_new_leaf = is_first_copy && block.level == 0;
        let is_current = reachable.is_current(block);
        let at = block.range.start;
        if is_new_leaf && is_file_tree(block.tree) {
            self.folders.add_leaf(block);
            if is_current {
                self.current_leaves.push(at);
            }
            let describes_deleted_files = !is_current || !self.current_files.add_leaf(block);
            if describes_deleted_files {
                self.former_leaves.push(at);
                return;
            }
        }
        self.in_use.insert(block.range);
        if is_new_leaf && is_current && block.tree == EXTENT_TREE {
            self.extent_leaves.push(at);
        }
    }
}

/// The files that the trees of today have.
#[derive(Default)]
struct CurrentFiles {
    /// By tree and number. A tree gives no number twice.
    by_tree: Vec<InodeId>,
    /// By number and the generation that made them, which a snapshot takes over
    /// from its source.
    by_creation: Vec<(u64, u64)>,
}

type InodeId = (u64, u64);

impl CurrentFiles {
    /// Adds the files in a leaf, and says whether each has a name. One without
    /// is deleted, and there until nothing has it open.
    fn add_leaf(&mut self, leaf: &VerifiedBlock<'_>) -> bool {
        let mut have_names = true;
        for item in leaf.items().filter(|item| item.key_type == KEY_INODE_ITEM) {
            let Some(inode) = Inode::parse(item.data) else {
                continue;
            };
            if inode.link_count == 0 {
                have_names = false;
            } else if !self.is_full() {
                self.by_tree.push((leaf.tree, item.object_id));
                self.by_creation.push((item.object_id, inode.created_in));
            }
        }
        have_names
    }

    const fn is_full(&self) -> bool {
        self.by_tree.len() >= MAX_ITEMS_IN_MEMORY
    }

    fn sort(&mut self) {
        self.by_tree.sort_unstable();
        self.by_creation.sort_unstable();
    }

    fn has(&self, tree: u64, number: u64) -> bool {
        self.by_tree.binary_search(&(tree, number)).is_ok()
    }

    fn is_in_snapshot(&self, number: u64, created_in: u64) -> bool {
        self.by_creation
            .binary_search(&(number, created_in))
            .is_ok()
    }
}

/// What leaves say of the folders of a volume, by tree and number: what each is
/// called and which one it is in. A tree gives no number twice, so what a former
/// leaf says of one is of the same folder.
#[derive(Default)]
struct FolderCatalog {
    folders: BTreeMap<InodeId, (u64, InodeRef)>,
    paths: PathInterner,
}

impl FolderCatalog {
    /// Adds the folders that `leaf` names.
    fn add_leaf(&mut self, leaf: &VerifiedBlock<'_>) {
        let mut known_file = None;
        for item in leaf.items() {
            if item.key_type == KEY_INODE_ITEM {
                let is_directory = inode_type(item.data) == Some(MODE_DIRECTORY);
                known_file = (!is_directory).then_some(item.object_id);
            }
            // A name can be the first thing in a leaf, with the inode in the one
            // before it. Nothing is in a file, so that of one does no harm.
            let may_be_directory = known_file != Some(item.object_id);
            if item.key_type == KEY_INODE_REF
                && may_be_directory
                && let Some(name) = InodeRef::parse(&item)
            {
                let folder = (leaf.tree, item.object_id);
                keep_newest(&mut self.folders, folder, leaf.pointer.generation, name);
            }
        }
    }

    /// The path of the folder that has this number in `tree`.
    fn path(&mut self, tree: u64, number: u64) -> Option<Arc<str>> {
        let folders = &self.folders;
        self.paths.resolve(&number, |&number| {
            if number == ROOT_DIRECTORY {
                return Some(("", number));
            }
            let (_, InodeRef { name, directory }) = folders.get(&(tree, number))?;
            Some((name, *directory))
        })
    }
}

#[derive(Default)]
struct FileVersions {
    /// A file is emptied while it is deleted, so an inode with a size goes
    /// before a later one without.
    files: BTreeMap<InodeId, ((bool, u64), KnownFile)>,
    names: BTreeMap<InodeId, (u64, InodeRef)>,
    /// By where they begin in the file as well. A gap is kept, so that what an
    /// older leaf had there does not fill it.
    extents: BTreeMap<(InodeId, u64), (u64, Option<ExtentLocation>)>,
}

impl FileVersions {
    /// Adds what `leaf` says of the files that are wanted, and says whether it
    /// holds content of one. `is_wanted` tells by the number of a file, and by its
    /// inode when the leaf has that.
    fn add_leaf(
        &mut self,
        volume: &Btrfs,
        leaf: &VerifiedBlock<'_>,
        confidence: Confidence,
        is_wanted: impl Fn(u64, Option<&Inode>) -> bool,
    ) -> bool {
        let generation = leaf.pointer.generation;
        let mut has_inline_content = false;
        let mut previous = None;
        for item in leaf.items() {
            let number = item.object_id;
            let inode = (item.key_type == KEY_INODE_ITEM).then(|| Inode::parse(item.data));
            let is_wanted = match (&inode, previous) {
                (Some(inode), _) => inode
                    .as_ref()
                    .is_some_and(|inode| is_wanted(number, Some(inode))),
                (None, Some((previous, is_wanted))) if previous == number => is_wanted,
                (None, _) => is_wanted(number, None),
            };
            previous = Some((number, is_wanted));
            if !is_wanted {
                continue;
            }
            let id = (leaf.tree, number);
            if let Some(Some(inode)) = inode {
                let has_content = inode.size > 0;
                let version = (has_content, generation);
                let file = inode.into_known_file(number, confidence);
                keep_newest(&mut self.files, id, version, file);
            } else if item.key_type == KEY_INODE_REF
                && let Some(name) = InodeRef::parse(&item)
            {
                keep_newest(&mut self.names, id, generation, name);
            } else if item.key_type == KEY_EXTENT_DATA {
                let extent = volume.locate_extent(leaf, &item);
                let is_inline = extent
                    .as_ref()
                    .is_some_and(|extent| extent.address.is_none());
                has_inline_content |= is_inline;
                keep_newest(&mut self.extents, (id, item.offset), generation, extent);
            }
        }
        has_inline_content
    }

    /// The files that are not empty, in the `folders` they are in, and the last
    /// generation that led to each of their extents.
    fn into_files(mut self, folders: &mut FolderCatalog) -> (Vec<KnownFile>, BTreeMap<u64, u64>) {
        let mut files = Vec::new();
        let mut last_references = BTreeMap::new();
        for (id, ((has_content, _), mut file)) in self.files {
            if !has_content {
                continue;
            }
            let mut content = ExtentBuilder::new(file.size);
            let extents = self.extents.range((id, 0)..=(id, u64::MAX));
            for ((_, file_offset), (generation, extent)) in extents.take(MAX_EXTENTS_PER_FILE) {
                let Some(extent) = extent else { continue };
                content.append_at(*file_offset, extent.range);
                if let Some(address) = extent.address {
                    let last = last_references.entry(address).or_default();
                    *last = (*generation).max(*last);
                }
            }
            file.extents = content.extents;
            if let Some((_, InodeRef { name, directory })) = self.names.remove(&id) {
                let (tree, _) = id;
                file.name = Some(name);
                file.folder = folders.path(tree, directory);
            }
            files.push(file);
        }
        (files, last_references)
    }
}

/// What the inode of a regular file says.
struct Inode {
    /// The generation that made it.
    created_in: u64,
    size: u64,
    /// How many names it has.
    link_count: u32,
    timestamps: Timestamps,
}

impl Inode {
    /// Reads a `btrfs_inode_item`, unless it is that of anything else.
    fn parse(raw: &[u8]) -> Option<Self> {
        if inode_type(raw)? != MODE_REGULAR_FILE {
            return None;
        }
        Some(Self {
            created_in: u64_le(raw, 0)?,
            size: u64_le(raw, 16)?,
            link_count: u32_le(raw, 40)?,
            timestamps: Timestamps {
                created: unix_time(Duration::from_secs(u64_le(raw, 148)?)),
                modified: unix_time(Duration::from_secs(u64_le(raw, 136)?)),
                deleted: None,
            },
        })
    }

    const fn into_known_file(self, number: u64, confidence: Confidence) -> KnownFile {
        KnownFile {
            name: None,
            folder: None,
            timestamps: self.timestamps,
            size: self.size,
            extents: Vec::new(),
            confidence,
            source_object: Some(number),
        }
    }
}

fn inode_type(inode: &[u8]) -> Option<u32> {
    u32_le(inode, 52).map(|mode| mode & MODE_TYPE_MASK)
}

struct InodeRef {
    name: String,
    directory: u64,
}

impl InodeRef {
    fn parse(item: &Item<'_>) -> Option<Self> {
        let len = usize::from(u16_le(item.data, 8)?).min(MAX_NAME_BYTES);
        let name = str::from_utf8(item.data.get(10..10 + len)?).ok()?;
        let is_valid = !name.is_empty() && !name.contains('\0');
        is_valid.then(|| Self {
            name: name.to_owned(),
            directory: item.offset,
        })
    }
}

impl Btrfs {
    /// Where the content of a file extent lies.
    ///
    /// `None` when what lies there are not the file's own bytes, because the
    /// extent is compressed, encrypted, a hole or not written yet, and when no
    /// chunk on this device has it.
    fn locate_extent(&self, leaf: &VerifiedBlock<'_>, item: &Item<'_>) -> Option<ExtentLocation> {
        let (compression, encryption) = (*item.data.get(16)?, *item.data.get(17)?);
        if (compression, encryption) != (0, 0) {
            return None;
        }
        match *item.data.get(20)? {
            EXTENT_INLINE => locate_inline_extent(leaf, item),
            EXTENT_REGULAR => self.locate_regular_extent(item.data, leaf.pointer.generation),
            _ => None,
        }
    }

    fn locate_regular_extent(&self, extent: &[u8], generation: u64) -> Option<ExtentLocation> {
        let address = u64_le(extent, 21).filter(|address| *address != 0)?;
        let content = address.checked_add(u64_le(extent, 37)?)?;
        let len = u64_le(extent, 45)?;
        let chunk = *self
            .chunks_by_generation(content, len, generation)
            .first()?;
        let start = self.medium_offsets(chunk, content).next()?;
        Some(ExtentLocation {
            range: ByteRange::new(ByteOffset::new(start), len),
            address: Some(address),
        })
    }
}

/// Where one extent of a file lies.
struct ExtentLocation {
    range: ByteRange,
    /// The address of the whole extent. There is none when the leaf that
    /// describes the file holds it.
    address: Option<u64>,
}

fn locate_inline_extent(leaf: &VerifiedBlock<'_>, item: &Item<'_>) -> Option<ExtentLocation> {
    const CONTENT_AT: usize = 21;

    let stored = item.data.get(CONTENT_AT..)?.len() as u64;
    let len = u64_le(item.data, 8)?.min(stored);
    let start = (item.data_at + CONTENT_AT) as u64;
    Some(ExtentLocation {
        range: ByteRange::new(leaf.range.start.checked_add(start)?, len),
        address: None,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{ByteOffset, TreeBlock, crc32c, detect_node_bytes};

    #[test]
    fn a_tree_block_is_as_large_as_its_checksum_says() {
        const AT: usize = 65_536;
        for bytes in [4096, 8192, 16_384, 32_768, 65_536] {
            let mut medium = vec![0x5A; 2 * AT];
            let sum = crc32c(&medium[AT + 32..AT + bytes]);
            medium[AT..AT + 4].copy_from_slice(&sum.to_le_bytes());
            let blocks = [0, AT].map(|at| TreeBlock {
                volume: [7; 16],
                tree: 5,
                at: ByteOffset::new(at as u64),
                address: 0,
            });
            let of = |medium: &[u8], blocks| detect_node_bytes(&mut Cursor::new(medium), blocks);
            // The first was written over in part, and the next one is asked.
            assert_eq!(of(&medium, &blocks), Some(bytes as u64));
            assert_eq!(of(&medium, &blocks[..1]), None);
            assert_eq!(of(&medium[..AT + bytes - 1], &blocks), None);
        }
    }
}
