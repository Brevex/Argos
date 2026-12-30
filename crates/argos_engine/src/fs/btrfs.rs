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
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::{
    ExtentBuilder, Files, FsKind, KnownFile, MAX_DELETED_ITEMS, MAX_EXTENTS_PER_FILE,
    MAX_ITEMS_IN_MEMORY, MAX_NODES_QUEUED, MAX_NODES_VISITED, PathInterner, Volume,
    append_zero_filled, array, for_each_block, for_each_chunk, keep_newest, read_exact_at, u16_le,
    u32_le, u64_le, unix_time,
};
use crate::finding::{ByteOffset, ByteRange, Confidence, Spans, Timestamps};

/// Superblock magic: `_BHRfS_M`.
const SUPERBLOCK_MAGIC: u64 = 0x4D5F_5366_5248_425F;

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
const METADATA_UUID: u64 = 1 << 10;

/// Least and most bytes of a sector and of a tree block.
const BLOCK_BYTES: RangeInclusive<u64> = 4096..=65_536;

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
const KEY_DEVICE: u8 = 216;
const KEY_CHUNK_ITEM: u8 = 228;

/// The trees read here: the one of roots, the one of extents, the one of chunks,
/// the one of devices, the files of the volume itself, and the range subvolumes
/// and snapshots are numbered in.
const ROOT_TREE: u64 = 1;
const EXTENT_TREE: u64 = 2;
const CHUNK_TREE: u64 = 3;
const DEVICE_TREE: u64 = 4;
const FS_TREE: u64 = 5;
const SUBVOLUMES: RangeInclusive<u64> = 256..=u64::MAX - 255;

/// The folder in the tree of roots, whose only entry is the tree that is mounted.
/// It is made with the volume, and nothing writes its inode again
/// (`BTRFS_ROOT_TREE_DIR_OBJECTID`).
const ROOT_TREE_FOLDER: u64 = 6;

/// The kinds of file extent that hold content. The third is space allotted and
/// not written yet.
const EXTENT_INLINE: u8 = 0;
const EXTENT_REGULAR: u8 = 1;

/// What a chunk is for: the chunk tree, or the other trees.
const SYSTEM: u64 = 1 << 1;
const METADATA: u64 = 1 << 2;

/// Chunk profiles that spread one stripe over several devices: RAID 0, 10, 5
/// and 6. Part of each is on a device this scan does not see, so where the
/// content of such a chunk lies is not known.
const STRIPED_PROFILES: u64 = (1 << 3) | (1 << 6) | (1 << 7) | (1 << 8);

/// Most copies of a chunk. `DUP` keeps two on one device, and `RAID1C4` one on
/// each of four.
const MAX_COPIES: usize = 4;

/// Most chunks that begin at or before an address and are asked whether they
/// had it. Chunks do not overlap, but one that is given up can leave its
/// addresses to several others in turn.
const MAX_OVERLAPS: usize = 16;

/// Most volumes without a superblock that are put together, and most of the
/// blocks of one that are tried for how large they are.
const MAX_VOLUMES: usize = 64;
const MAX_TRIED: usize = 16;

/// Most places that are held of where one of them could begin. Its blocks all
/// show the same, and each copy one other for every chunk.
const MAX_STARTS: usize = 1 << 16;

/// Generations that a superblock leads to: the last, and the three before it
/// that btrfs keeps for recovery.
const GENERATIONS: usize = 4;

/// The file-type bits of a mode, and the value for a regular file.
const MODE_FORMAT: u32 = 0xF000;
const MODE_DIRECTORY: u32 = 0x4000;
const MODE_REGULAR: u32 = 0x8000;

/// The number of the uppermost folder of every tree of files.
const ROOT_FOLDER: u64 = 256;

/// Longest name the format allows.
const MAX_NAME_BYTES: usize = 255;

/// Tables for CRC-32C, the Castagnoli polynomial. `crc32fast` computes the other
/// CRC-32, the one GPT uses. Each table is for a byte with one more byte behind
/// it than the last, so that eight are taken at once.
static CRC32C_TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0_u32; 256]; 8];
    let mut byte = 0_u32;
    while byte < 256 {
        let mut value = byte;
        let mut bit = 1;
        while bit <= 64 {
            value = if value & 1 == 0 {
                value >> 1
            } else {
                (value >> 1) ^ 0x82F6_3B78
            };
            if bit % 8 == 0 {
                tables[bit / 8 - 1][byte as usize] = value;
            }
            bit += 1;
        }
        byte += 1;
    }
    tables
};

/// The checksum every btrfs block carries of what follows it.
#[must_use]
pub fn crc32c(body: &[u8]) -> u32 {
    let (words, rest) = body.as_chunks::<8>();
    let crc = words.iter().fold(u32::MAX, |crc, word| {
        let word = u64::from_le_bytes(*word) ^ u64::from(crc);
        let tables = CRC32C_TABLES.iter().rev();
        tables
            .zip(word.to_le_bytes())
            .fold(0, |crc, (table, byte)| crc ^ table[usize::from(byte)])
    });
    !rest.iter().fold(crc, |crc, &byte| {
        let [low, ..] = crc.to_le_bytes();
        CRC32C_TABLES[0][usize::from(low ^ byte)] ^ (crc >> 8)
    })
}

/// Bytes of the tree blocks of the volume that `blocks` are of: as many as the
/// checksum of one of them is for.
fn node_bytes<R: Read + Seek>(src: &mut R, blocks: &[TreeBlock]) -> Option<u64> {
    let mut raw = Vec::new();
    blocks.iter().take(MAX_TRIED).find_map(|block| {
        raw.clear();
        append_zero_filled(src, block.at.get(), *BLOCK_BYTES.end(), &mut raw);
        let sum = u32_le(&raw, 0)?;
        let sizes = iter::successors(Some(*BLOCK_BYTES.start()), |bytes| Some(bytes * 2));
        let mut sizes = sizes.take_while(|bytes| BLOCK_BYTES.contains(bytes));
        sizes.find(|bytes| {
            let end = usize::try_from(*bytes).unwrap_or(usize::MAX);
            raw.get(32..end).is_some_and(|body| crc32c(body) == sum)
        })
    })
}

/// Whether `block` is a superblock, the first or a copy.
pub(super) fn is_superblock(block: &[u8]) -> bool {
    SuperBlock::parse(block).is_some()
}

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
        /// That it was written, and in the highest byte how its references are
        /// kept. One that a balance moved has the next bit as well.
        const WRITTEN: u64 = 1 << 56 | 1;
        const MOVED: u64 = 1 << 1;

        if u64_le(raw, 56)? & !MOVED != WRITTEN {
            return None;
        }
        // Of the 32 bytes there are for a checksum, the one read here has four.
        let is_crc32c = raw.get(4..32)?.iter().all(|byte| *byte == 0);
        is_crc32c.then_some(Self {
            volume: array(raw, 32)?,
            tree: u64_le(raw, 88)?,
            at,
            address: u64_le(raw, 48)?,
        })
    }
}

/// Where a tree leads to: an address, and the generation that wrote there. A
/// block found at the address is the one meant only when it states both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Pointer {
    address: u64,
    generation: u64,
}

/// What a superblock says of its volume.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SuperBlock {
    /// Which of [`MIRROR_OFFSETS`] this copy is.
    bytenr: u64,
    /// The identity of the volume, and the one its tree blocks state.
    fsid: [u8; 16],
    tree_id: [u8; 16],
    sector_bytes: u64,
    node_bytes: u64,
    /// How many devices there are, the number of this one, and its share. The
    /// size of the whole pool would reach past it.
    devices: u64,
    device: u64,
    device_bytes: u64,
    /// The tree of roots of today, and those of the generations before it that
    /// btrfs keeps for recovery, the newest first.
    root: Pointer,
    backups: Vec<Pointer>,
    /// The chunks that hold the chunk tree itself.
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
            || !BLOCK_BYTES.contains(&sector_bytes)
            || !BLOCK_BYTES.contains(&node_bytes)
            || !sector_bytes.is_power_of_two()
            || !node_bytes.is_power_of_two()
            || node_bytes < sector_bytes
        {
            return None;
        }
        let fsid = array(raw, 32)?;
        let is_renamed = u64_le(raw, 188)? & METADATA_UUID != 0;
        // The array has 2048 bytes, of which this many are in use.
        let array_bytes = usize::try_from(u32_le(raw, 160)?).ok()?;
        let chunks = raw.get(811..811 + 2048)?.get(..array_bytes)?;
        let pointer = |address, generation| {
            Some(Pointer {
                address: u64_le(raw, address)?,
                generation: u64_le(raw, generation)?,
            })
        };
        let backups = (0..4).map(|index| 2859 + index * 168);
        let mut backups: Vec<Pointer> = backups.filter_map(|at| pointer(at, at + 8)).collect();
        backups.sort_by_key(|root| Reverse(root.generation));
        Some(Self {
            bytenr,
            fsid,
            tree_id: if is_renamed { array(raw, 571)? } else { fsid },
            sector_bytes,
            node_bytes,
            devices: u64_le(raw, 136)?,
            device: u64_le(raw, 201)?,
            device_bytes: u64_le(raw, 209)?,
            root: pointer(80, 72)?,
            backups,
            chunks: Chunk::read_array(chunks),
        })
    }
}

/// A range of addresses, and which devices hold it where.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Chunk {
    address: u64,
    len: u64,
    /// What it is for, and its profile. Zero when only a device tells of it.
    kind: u64,
    /// The device that each of its copies is on, and where that begins. There is
    /// none of a chunk of which each device has only stripes.
    copies: Vec<(u64, u64)>,
}

impl Chunk {
    /// Reads the `btrfs_chunk` at the start of `raw`, which has the addresses
    /// from `address` on, and returns it with its length in bytes.
    fn read(raw: &[u8], address: u64) -> Option<(Self, usize)> {
        let kind = u64_le(raw, 24)?;
        let count = usize::from(u16_le(raw, 44)?);
        let end = CHUNK_STRIPES_AT + count * STRIPE_BYTES;
        let (stripes, _) = raw.get(CHUNK_STRIPES_AT..end)?.as_chunks::<STRIPE_BYTES>();
        let is_striped = kind & STRIPED_PROFILES != 0;
        let copies = stripes.iter().take(MAX_COPIES).filter(|_| !is_striped);
        let chunk = Self {
            address,
            len: u64_le(raw, 0)?,
            kind,
            copies: copies
                .filter_map(|stripe| Some((u64_le(stripe, 0)?, u64_le(stripe, 8)?)))
                .collect(),
        };
        (!stripes.is_empty()).then_some((chunk, end))
    }

    /// Reads the superblock's array of keys and chunks.
    fn read_array(array: &[u8]) -> Vec<Self> {
        let mut chunks = Vec::new();
        let mut rest = array;
        while let Some((key, after)) = rest.split_at_checked(KEY_BYTES)
            && let Some(address) = u64_le(key, 9)
            && let Some((chunk, len)) = Self::read(after, address)
        {
            chunks.push(chunk);
            rest = &after[len..];
        }
        chunks
    }
}

/// What the leaves of two trees say of where the addresses of a volume lie: the
/// tree of chunks, and the one of devices.
#[derive(Clone, Default)]
struct Map {
    /// Each chunk, with the first generation known to have it.
    chunks: BTreeMap<Chunk, u64>,
    /// The extents that devices have for a chunk, likewise: its address, the
    /// device, where the extent begins there, and its length.
    extents: BTreeMap<(u64, u64, u64, u64), u64>,
    /// The bytes of each device, as the last generation that is known says.
    devices: BTreeMap<u64, (u64, u64)>,
}

impl Map {
    /// Adds what `leaf` says, and returns the chunks it adds that are for the
    /// chunk tree.
    fn add(&mut self, leaf: &Block<'_>) -> Vec<Chunk> {
        let generation = leaf.pointer.generation;
        let mut systems = Vec::new();
        for Item {
            number,
            kind,
            offset,
            data,
            ..
        } in leaf.items()
        {
            if kind == KEY_CHUNK_ITEM
                && let Some((chunk, _)) = Chunk::read(data, offset)
            {
                let system = (chunk.kind & SYSTEM != 0).then(|| chunk.clone());
                if note(&mut self.chunks, chunk, generation) {
                    systems.extend(system);
                }
            } else if kind == KEY_DEVICE
                && let Some(bytes) = u64_le(data, 8)
            {
                keep_newest(&mut self.devices, offset, generation, bytes);
            } else if kind == KEY_DEVICE_EXTENT
                && let (Some(address), Some(len)) = (u64_le(data, 16), u64_le(data, 24))
            {
                let extent = (address, number, offset, len);
                note(&mut self.extents, extent, generation);
            }
        }
        systems
    }

    /// Whether all that is known is of one device.
    fn is_of_one_device(&self) -> bool {
        let copies = self.chunks.keys().flat_map(|chunk| &chunk.copies);
        let of_chunks = copies.map(|(device, _)| *device);
        let of_extents = self.extents.keys().map(|(_, device, ..)| *device);
        let known = self.devices.keys().copied();
        let mut devices = known.chain(of_chunks).chain(of_extents);
        let first = devices.next();
        devices.all(|device| Some(device) == first)
    }

    /// The chunks by address, each with the first generation known to have it.
    ///
    /// An extent does not say whether it is a copy of its chunk or a stripe. It
    /// is a copy when the volume has one device, and then it says as much as the
    /// chunk does.
    fn into_chunks(mut self, devices: u64) -> Vec<(Chunk, u64)> {
        if devices == 1 && self.is_of_one_device() {
            // Two copies were made in one generation.
            let mut copies: BTreeMap<(u64, u64, u64), Vec<(u64, u64)>> = BTreeMap::new();
            for ((address, device, at, len), since) in self.extents {
                let copies = copies.entry((address, len, since)).or_default();
                copies.extend((copies.len() < MAX_COPIES).then_some((device, at)));
            }
            let chunks = copies.into_iter().map(|((address, len, since), copies)| {
                let chunk = Chunk {
                    address,
                    len,
                    kind: 0,
                    copies,
                };
                (chunk, since)
            });
            self.chunks.extend(chunks);
        }
        self.chunks.into_iter().collect()
    }
}

/// Notes that `fact` was so in `generation`, unless an earlier one is known, and
/// says whether it is new.
fn note<K: Ord>(known: &mut BTreeMap<K, u64>, fact: K, generation: u64) -> bool {
    let is_full = known.len() >= MAX_DELETED_ITEMS;
    match known.entry(fact) {
        Entry::Occupied(mut since) => {
            *since.get_mut() = generation.min(*since.get());
            false
        }
        Entry::Vacant(place) if !is_full => {
            place.insert(generation);
            true
        }
        Entry::Vacant(_) => false,
    }
}

/// A block of a tree, whose volume and checksum are right.
struct Block<'a> {
    raw: &'a [u8],
    /// Where it lies on the medium.
    place: ByteRange,
    pointer: Pointer,
    /// The tree it was written for. Its snapshots have it as well.
    tree: u64,
    level: u8,
}

impl<'a> Block<'a> {
    /// Where its entries begin, each `size` bytes long: as many as it states,
    /// and never more than it holds.
    fn entries(&self, size: usize) -> impl Iterator<Item = usize> + use<> {
        let stated = u32_le(self.raw, 96).map_or(0, |count| count as usize);
        let held = self.raw.len().saturating_sub(HEADER_BYTES) / size;
        (0..stated.min(held)).map(move |index| HEADER_BYTES + index * size)
    }

    /// The items of a leaf, up to the first that reaches past it. An interior
    /// node has none.
    fn items(&self) -> impl Iterator<Item = Item<'a>> + use<'a> {
        let leaf = if self.level == 0 { self.raw } else { &[] };
        self.entries(ITEM_BYTES).map_while(move |at| {
            let data_at = HEADER_BYTES.checked_add(u32_le(leaf, at + KEY_BYTES)? as usize)?;
            let len = u32_le(leaf, at + KEY_BYTES + 4)? as usize;
            Some(Item {
                number: u64_le(leaf, at)?,
                kind: *leaf.get(at + 8)?,
                offset: u64_le(leaf, at + 9)?,
                data_at,
                data: leaf.get(data_at..data_at.checked_add(len)?)?,
            })
        })
    }

    /// The blocks an interior node leads to. A leaf leads to none.
    fn children(&self) -> impl Iterator<Item = Pointer> + use<'a> {
        let node = if self.level > 0 { self.raw } else { &[] };
        self.entries(KEY_PTR_BYTES).map_while(move |at| {
            Some(Pointer {
                address: u64_le(node, at + KEY_BYTES)?,
                generation: u64_le(node, at + KEY_BYTES + 8)?,
            })
        })
    }
}

/// One item of a leaf, with its key.
struct Item<'a> {
    /// The object it is about: an inode, a tree, or the address of an extent.
    number: u64,
    kind: u8,
    offset: u64,
    /// Where `data` begins in the block.
    data_at: usize,
    data: &'a [u8],
}

/// A btrfs volume, with the map from its addresses to this device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Btrfs {
    range: ByteRange,
    /// The identity that its tree blocks state.
    identity: [u8; 16],
    sector_bytes: u64,
    node_bytes: u64,
    /// The number of this device.
    device: u64,
    /// The trees of roots, of the last generation and of those before it that
    /// are known, the newest first.
    roots: Vec<Pointer>,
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
        let mut raw = Vec::new();
        if !read_exact_at(src, anchor.get(), SUPERBLOCK_BYTES, &mut raw) {
            return None;
        }
        let mut head = SuperBlock::parse(&raw)?;
        let start = ByteOffset::new(anchor.get().checked_sub(head.bytenr)?);
        for mirror in MIRROR_OFFSETS {
            if let Some(at) = start.checked_add(mirror)
                && read_exact_at(src, at.get(), SUPERBLOCK_BYTES, &mut raw)
                && let Some(copy) = SuperBlock::parse(&raw)
                && copy.bytenr == mirror
                && copy.fsid == head.fsid
                && copy.root.generation > head.root.generation
            {
                head = copy;
            }
        }
        let mut volume = Self {
            range: ByteRange::new(start, head.device_bytes),
            identity: head.tree_id,
            sector_bytes: head.sector_bytes,
            node_bytes: head.node_bytes,
            device: head.device,
            roots: iter::once(head.root).chain(head.backups).collect(),
            chunks: Vec::new(),
            formatted: None,
        };
        let mut map = Map::default();
        let mut waiting = head.chunks;
        let known = waiting.iter().cloned().map(|chunk| (chunk, 0));
        map.chunks.extend(known);
        let mut swept = Spans::default();
        while let Some(next) = waiting.pop() {
            volume.sweep(src, &next, &mut swept, |block| {
                waiting.extend(map.add(block));
            });
        }
        volume.chunks = map.clone().into_chunks(head.devices);
        let maps = volume.own(blocks, CHUNK_TREE..=DEVICE_TREE);
        volume.read(src, maps, |leaf| {
            map.add(leaf);
        });
        volume.chunks = map.into_chunks(head.devices);
        volume.formatted = volume.made(src);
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
        starts: &[ByteOffset],
    ) -> Vec<Self> {
        let is_known = |volume| known.iter().any(|known| known.identity == volume);
        let volumes = blocks.chunk_by(|one, other| one.volume == other.volume);
        let mut volumes: Vec<&[TreeBlock]> = volumes
            .filter(|blocks| !is_known(blocks[0].volume))
            .collect();
        volumes.sort_by_key(|blocks| Reverse(blocks.len()));
        volumes.truncate(MAX_VOLUMES);
        let volumes = volumes.into_iter();
        volumes
            .filter_map(|blocks| Self::of_blocks(src, blocks, starts))
            .collect()
    }

    /// The volume that all of `blocks` are of, if any of them says where its
    /// addresses lie.
    fn of_blocks<R: Read + Seek>(
        src: &mut R,
        blocks: &[TreeBlock],
        starts: &[ByteOffset],
    ) -> Option<Self> {
        let mut volume = Self {
            range: ByteRange::new(ByteOffset::new(0), 0),
            identity: blocks.first()?.volume,
            // Only a few machines had larger ones.
            sector_bytes: *BLOCK_BYTES.start(),
            node_bytes: node_bytes(src, blocks)?,
            device: 0,
            roots: Vec::new(),
            chunks: Vec::new(),
            formatted: None,
        };
        let mut map = Map::default();
        let maps = volume.own(blocks, CHUNK_TREE..=DEVICE_TREE);
        volume.read(src, maps, |leaf| {
            map.add(leaf);
        });
        let devices = map.devices.clone();
        volume.chunks = map.into_chunks(1);
        let (device, start) = volume.beginning(blocks, starts)?;
        volume.device = device;
        let ends = volume.chunks.iter().flat_map(|(chunk, _)| {
            let here = chunk.copies.iter().filter(|copy| copy.0 == device);
            here.map(|(_, at)| at.saturating_add(chunk.len))
        });
        let stated = devices.get(&device).map(|(_, bytes)| *bytes);
        volume.range = ByteRange::new(start, stated.or(ends.max()).unwrap_or(0));
        volume.roots = volume.last_roots(src, blocks);
        volume.formatted = volume.made(src);
        Some(volume)
    }

    /// When the volume was formatted, by the last tree of roots that says it.
    fn made<R: Read + Seek>(&self, src: &mut R) -> Option<SystemTime> {
        let mut seen = BTreeSet::new();
        self.roots.iter().find_map(|root| {
            let mut made = None;
            self.follow(src, *root, &mut seen, |block, waiting| {
                waiting.extend(block.children());
                let folder = block
                    .items()
                    .find(|item| (item.number, item.kind) == (ROOT_TREE_FOLDER, KEY_INODE_ITEM));
                made = made.or_else(|| u64_le(folder?.data, 136));
            });
            made.and_then(|made| unix_time(Duration::from_secs(made)))
        })
    }

    /// The device that `blocks` lie on, and where the volume begins there: so that
    /// the most of them are where a chunk has the address that they state.
    ///
    /// Of a chunk with a copy, each block shows a second beginning, as far from
    /// the first as the copies are from each other. The two are equals when
    /// all of one copy is gone, or on another device. Then it is the one among
    /// `starts`, if any is, or else the first.
    fn beginning(&self, blocks: &[TreeBlock], starts: &[ByteOffset]) -> Option<(u64, ByteOffset)> {
        let mut shown: BTreeMap<(u64, ByteOffset), usize> = BTreeMap::new();
        for block in blocks {
            let chunks = self.chunks_with(block.address, self.node_bytes);
            let copies = chunks.flat_map(|(chunk, _)| {
                let skip = block.address - chunk.address;
                let copies = chunk.copies.iter();
                copies.map(move |(device, at)| (*device, at.saturating_add(skip)))
            });
            // A chunk and the extents of devices for it say the same.
            let copies: BTreeSet<(u64, u64)> = copies.collect();
            for (device, before) in copies {
                let Some(start) = block.at.get().checked_sub(before) else {
                    continue;
                };
                let beginning = (device, ByteOffset::new(start));
                if shown.len() < MAX_STARTS || shown.contains_key(&beginning) {
                    *shown.entry(beginning).or_default() += 1;
                }
            }
        }
        let shown = shown.into_iter().max_by_key(|((device, start), agreed)| {
            let is_known = starts.contains(start);
            (*agreed, is_known, Reverse((*start, *device)))
        });
        shown.map(|(beginning, _)| beginning)
    }

    /// The trees of roots of the last generations that `blocks` have any of. The
    /// root of one is written in every generation, and is its uppermost block.
    fn last_roots<R: Read + Seek>(&self, src: &mut R, blocks: &[TreeBlock]) -> Vec<Pointer> {
        let mut uppermost: BTreeMap<u64, (u8, u64)> = BTreeMap::new();
        let roots = self.own(blocks, ROOT_TREE..=ROOT_TREE);
        self.read(src, roots, |block| {
            let Pointer {
                address,
                generation,
            } = block.pointer;
            let root = uppermost.entry(generation).or_default();
            *root = (*root).max((block.level, address));
            if uppermost.len() > GENERATIONS {
                uppermost.pop_first();
            }
        });
        let newest = uppermost.into_iter().rev();
        newest
            .map(|(generation, (_, address))| Pointer {
                address,
                generation,
            })
            .collect()
    }

    /// Where those of `blocks` lie that are of this volume and of one of these
    /// trees.
    ///
    /// One that does not lie where a chunk has its address is of a copy of the
    /// volume. When no chunk is known to have that, it can be anywhere.
    fn own(
        &self,
        blocks: &[TreeBlock],
        trees: RangeInclusive<u64>,
    ) -> impl Iterator<Item = ByteOffset> {
        let own = blocks
            .iter()
            .filter(move |block| block.volume == self.identity && trees.contains(&block.tree));
        let own = own.filter(|block| {
            let chunks = self.chunks_with(block.address, self.node_bytes);
            let places = chunks.flat_map(|(chunk, _)| self.places(chunk, block.address));
            let mut places = places.peekable();
            places.peek().is_none() || places.any(|at| at == block.at.get())
        });
        own.map(|block| block.at)
    }

    /// Hands `visit` the tree blocks at `places`, in the order of the medium.
    fn read<R: Read + Seek>(
        &self,
        src: &mut R,
        places: impl Iterator<Item = ByteOffset>,
        mut visit: impl FnMut(&Block<'_>),
    ) {
        let mut places: Vec<ByteOffset> = places.collect();
        places.sort_unstable();
        for_each_block(src, &places, self.node_len(), |at, raw| {
            if let Some(block) = self.block(raw, at.get()) {
                visit(&block);
            }
        });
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

    /// The chunks that had the `len` bytes at `address`, each with the first
    /// generation known to have it.
    fn chunks_with(&self, address: u64, len: u64) -> impl Iterator<Item = &(Chunk, u64)> {
        let after = self
            .chunks
            .partition_point(|(chunk, _)| chunk.address <= address);
        let near = self.chunks[..after].iter().rev().take(MAX_OVERLAPS);
        near.filter(move |(chunk, _)| chunk.len.saturating_sub(address - chunk.address) >= len)
    }

    /// The chunks that had the `len` bytes at an address, first the one that had
    /// them in that generation.
    fn chunks_at(&self, at: Pointer, len: u64) -> Vec<&Chunk> {
        let mut chunks: Vec<_> = self.chunks_with(at.address, len).collect();
        chunks.sort_by_key(|(_, since)| (*since > at.generation, since.abs_diff(at.generation)));
        chunks.into_iter().map(|(chunk, _)| chunk).collect()
    }

    /// Where this device holds each copy of an address that `chunk` has.
    fn places(&self, chunk: &Chunk, address: u64) -> impl Iterator<Item = u64> {
        let start = self.range.start.get();
        let from = start.saturating_add(address - chunk.address);
        let here = chunk.copies.iter().filter(|copy| copy.0 == self.device);
        here.map(move |(_, at)| from.saturating_add(*at))
    }

    /// The tree block that `raw` is, which lies at `at`, when its volume and its
    /// checksum are right.
    fn block<'a>(&self, raw: &'a [u8], at: u64) -> Option<Block<'a>> {
        if array(raw, 32)? != self.identity || u32_le(raw, 0)? != crc32c(raw.get(32..)?) {
            return None;
        }
        Some(Block {
            raw,
            place: ByteRange::new(ByteOffset::new(at), self.node_bytes),
            pointer: Pointer {
                address: u64_le(raw, 48)?,
                generation: u64_le(raw, 80)?,
            },
            tree: u64_le(raw, 88)?,
            level: *raw.get(100)?,
        })
    }

    /// Reads the tree block at `at` into `raw`.
    fn load<'a, R: Read + Seek>(
        &self,
        src: &mut R,
        at: u64,
        raw: &'a mut Vec<u8>,
    ) -> Option<Block<'a>> {
        let is_read = read_exact_at(src, at, self.node_len(), raw);
        self.block(raw, at).filter(|_| is_read)
    }

    fn node_len(&self) -> usize {
        usize::try_from(self.node_bytes).unwrap_or(usize::MAX)
    }

    /// Hands `visit` every tree block where `chunk` lies, those that no tree has
    /// any more included. A block that was written twice comes twice.
    ///
    /// `swept` has the places read before, which chunks can have in turn. None is
    /// read twice.
    fn sweep<R: Read + Seek>(
        &self,
        src: &mut R,
        chunk: &Chunk,
        swept: &mut Spans,
        mut visit: impl FnMut(&Block<'_>),
    ) {
        let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
        for place in self.places(chunk, chunk.address) {
            let until = place.saturating_add(chunk.len).min(medium_len);
            let mut from = swept.next_uncovered(place);
            while from < until {
                let end = swept.next_covered(from).min(until);
                for_each_chunk(src, &[from], end - from, self.node_len(), |skip, piece| {
                    let nodes = piece.chunks_exact(self.node_len());
                    for (index, raw) in (0_u64..).zip(nodes) {
                        let at = from + skip + index * self.node_bytes;
                        if let Some(block) = self.block(raw, at) {
                            visit(&block);
                        }
                    }
                    true
                });
                swept.insert(from..end);
                from = swept.next_uncovered(end);
            }
        }
    }

    /// Follows the tree at `root`. `visit` gets each block, and adds those it
    /// leads to that are to be followed as well.
    ///
    /// `seen` has the places read, over every tree that shares it. None is read
    /// twice, so a cycle ends (`A-UNTRUSTED-ONDISK`).
    fn follow<R: Read + Seek>(
        &self,
        src: &mut R,
        root: Pointer,
        seen: &mut BTreeSet<u64>,
        mut visit: impl FnMut(&Block<'_>, &mut Vec<Pointer>),
    ) {
        let mut waiting = vec![root];
        let mut raw = Vec::new();
        while let Some(next) = waiting.pop() {
            let chunks = self.chunks_at(next, self.node_bytes);
            let places = chunks
                .into_iter()
                .flat_map(|chunk| self.places(chunk, next.address));
            for at in places {
                if seen.len() < MAX_NODES_VISITED
                    && seen.insert(at)
                    && let Some(block) = self.load(src, at, &mut raw)
                    && block.pointer == next
                {
                    visit(&block, &mut waiting);
                    waiting.truncate(MAX_NODES_QUEUED);
                    break;
                }
            }
        }
    }

    /// The trees that the tree of roots at `root` leads to: those of files, and
    /// the one of extents. One without references is being deleted.
    fn trees<R: Read + Seek>(
        &self,
        src: &mut R,
        root: Pointer,
        seen: &mut BTreeSet<u64>,
    ) -> BTreeSet<(u64, Pointer)> {
        let mut trees = BTreeSet::new();
        self.follow(src, root, seen, |block, waiting| {
            waiting.extend(block.children());
            for item in block.items().filter(|item| item.kind == KEY_ROOT_ITEM) {
                if (holds_files(item.number) || item.number == EXTENT_TREE)
                    && u32_le(item.data, 216).is_some_and(|references| references > 0)
                    && let Some(address) = u64_le(item.data, 176)
                    && let Some(generation) = u64_le(item.data, 160)
                {
                    let root = Pointer {
                        address,
                        generation,
                    };
                    trees.insert((item.number, root));
                }
            }
        });
        trees
    }

    /// The blocks that the generations that are known lead to, and the trees of
    /// the last. `None` when these are more than are held.
    fn generations<R: Read + Seek>(&self, src: &mut R) -> Option<Generations> {
        let mut seen = BTreeSet::new();
        let mut trees = BTreeSet::new();
        let mut known = BTreeMap::new();
        for (age, root) in self.roots.iter().enumerate() {
            // In order of number, a tree comes before the snapshots of it.
            for (tree, root) in self.trees(src, *root, &mut seen) {
                let tree = (age == 0).then_some(tree);
                trees.extend(tree);
                known.entry(root).or_insert(tree);
                self.follow(src, root, &mut seen, |node, waiting| {
                    for child in node.children() {
                        if known.len() < MAX_ITEMS_IN_MEMORY
                            && let Entry::Vacant(block) = known.entry(child)
                        {
                            block.insert(tree);
                            // Below that are the leaves, which the sweep reads.
                            if node.level > 1 {
                                waiting.push(child);
                            }
                        }
                    }
                });
            }
        }
        let is_all = seen.len() < MAX_NODES_VISITED && known.len() < MAX_ITEMS_IN_MEMORY;
        is_all.then_some(Generations { trees, known })
    }

    /// The files that former leaves describe and their tree has no more, and those
    /// that it has.
    ///
    /// The leaves are those in the chunks for trees, and those among `blocks`,
    /// which a sweep of the medium found, that lie anywhere else.
    pub fn recover_deleted<R: Read + Seek>(&self, src: &mut R, blocks: &[TreeBlock]) -> Files {
        let Some(Generations { trees, known }) = self.generations(src) else {
            return Files::default();
        };
        let mut todays = Existing::of(trees);
        let mut folders = Folders::default();
        let mut in_use = Spans::default();
        let mut former = Vec::new();
        let mut leaves = Vec::new();
        let mut extents = Vec::new();
        let mut read = BTreeSet::new();
        let mut visit = |block: &Block<'_>| {
            let is_first = read.len() < MAX_ITEMS_IN_MEMORY && read.insert(block.pointer);
            let is_todays = match known.get(&block.pointer) {
                Some(&Some(tree)) => tree == block.tree || !todays.trees.contains(&block.tree),
                _ => false,
            };
            let is_leaf = is_first && block.level == 0;
            if is_leaf && holds_files(block.tree) {
                folders.add(block);
                leaves.extend(is_todays.then_some(block.place.start));
                if !is_todays || !todays.add(block) {
                    former.push(block.place.start);
                    return;
                }
            }
            in_use.insert(block.place);
            if is_leaf && block.tree == EXTENT_TREE && is_todays {
                extents.push(block.place.start);
            }
        };
        let mut swept = Spans::default();
        for (chunk, _) in &self.chunks {
            if chunk.kind & (SYSTEM | METADATA) != 0 {
                self.sweep(src, chunk, &mut swept, &mut visit);
            }
        }
        let elsewhere = self.own(blocks, 0..=u64::MAX);
        let elsewhere = elsewhere.filter(|at| !swept.contains(at.get()));
        self.read(src, elsewhere, &mut visit);
        if read.len() >= MAX_ITEMS_IN_MEMORY || todays.files.len() >= MAX_ITEMS_IN_MEMORY {
            return Files::default();
        }
        todays.files.sort_unstable();
        todays.made.sort_unstable();

        let mut deleted = Described::default();
        self.read(src, former.into_iter(), |leaf| {
            let confidence = if known.contains_key(&leaf.pointer) {
                Confidence::FsMetadata
            } else {
                Confidence::JournalResidue
            };
            let holds_content = deleted.add(self, leaf, confidence, |number, inode| {
                !todays.has(leaf.tree, number, inode.map(|inode| inode.made))
            });
            if !holds_content {
                in_use.insert(leaf.place);
            }
        });
        let (deleted, theirs) = deleted.into_files(&mut folders);

        let mut existing = Described::default();
        self.read(src, leaves.into_iter(), |leaf| {
            existing.add(self, leaf, Confidence::FsMetadata, |_, inode| {
                inode.is_none_or(|inode| inode.links > 0)
            });
        });
        let (existing, _) = existing.into_files(&mut folders);

        self.read(src, extents.into_iter(), |leaf| {
            for item in leaf.items().filter(|item| item.kind == KEY_EXTENT_ITEM) {
                // An extent that was there when a deleted file had it is still
                // the one that file had.
                let seen = theirs.get(&item.number);
                let made = u64_le(item.data, 8);
                if seen.is_none_or(|seen| made.is_some_and(|made| made > *seen)) {
                    in_use.extend(self.copies(item.number, item.offset));
                }
            }
        });
        Files {
            deleted,
            existing,
            in_use,
        }
    }

    /// Every place that has the `len` bytes at an address today.
    fn copies(&self, address: u64, len: u64) -> impl Iterator<Item = ByteRange> {
        let today = Pointer {
            address,
            generation: u64::MAX,
        };
        let chunk = self.chunks_at(today, len).into_iter().next();
        let places = chunk
            .into_iter()
            .flat_map(move |chunk| self.places(chunk, address));
        places.map(move |at| ByteRange::new(ByteOffset::new(at), len))
    }

    /// Where the content of a file extent lies.
    ///
    /// `None` when what lies there are not the file's own bytes, because the
    /// extent is compressed, encrypted, a hole or not written yet, and when no
    /// chunk on this device has it.
    fn part(&self, leaf: &Block<'_>, item: &Item<'_>) -> Option<Part> {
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
                let within = (item.data_at + INLINE_AT) as u64;
                let len = u64_le(extent, 8)?.min(held);
                Some(Part {
                    place: ByteRange::new(leaf.place.start.checked_add(within)?, len),
                    extent: None,
                })
            }
            EXTENT_REGULAR => {
                let address = u64_le(extent, 21)?;
                let len = u64_le(extent, 45)?;
                let at = Pointer {
                    address: address.checked_add(u64_le(extent, 37)?)?,
                    generation: leaf.pointer.generation,
                };
                // An address of zero is a hole.
                let chunk = *self.chunks_at(at, len).first().filter(|_| address > 0)?;
                let start = self.places(chunk, at.address).next()?;
                Some(Part {
                    place: ByteRange::new(ByteOffset::new(start), len),
                    extent: Some(address),
                })
            }
            _ => None,
        }
    }
}

/// What the generations that are known lead to.
struct Generations {
    /// The trees of today.
    trees: BTreeSet<u64>,
    /// Every block, with the first tree of today that has it. There is none when
    /// only an earlier generation does.
    known: BTreeMap<Pointer, Option<u64>>,
}

/// The files that the trees of today have.
struct Existing {
    trees: BTreeSet<u64>,
    /// By tree and number. A tree gives no number twice.
    files: Vec<(u64, u64)>,
    /// By number and the generation that made them, which a snapshot takes over
    /// from its source.
    made: Vec<(u64, u64)>,
}

impl Existing {
    const fn of(trees: BTreeSet<u64>) -> Self {
        Self {
            trees,
            files: Vec::new(),
            made: Vec::new(),
        }
    }

    /// Adds the files in a leaf, and says whether each has a name. One without
    /// is deleted, and there until nothing has it open.
    fn add(&mut self, leaf: &Block<'_>) -> bool {
        let mut are_named = true;
        for item in leaf.items().filter(|item| item.kind == KEY_INODE_ITEM) {
            let Some(inode) = Inode::read(item.data) else {
                continue;
            };
            are_named &= inode.links > 0;
            if inode.links > 0 && self.files.len() < MAX_ITEMS_IN_MEMORY {
                self.files.push((leaf.tree, item.number));
                self.made.push((item.number, inode.made));
            }
        }
        are_named
    }

    /// Whether `tree` has the file with this number.
    ///
    /// When the tree is gone, its files can be in a snapshot of it. There they
    /// have the same number and were made in the same generation.
    fn has(&self, tree: u64, number: u64, made: Option<u64>) -> bool {
        if self.trees.contains(&tree) {
            self.files.binary_search(&(tree, number)).is_ok()
        } else {
            made.is_some_and(|made| self.made.binary_search(&(number, made)).is_ok())
        }
    }
}

/// What the inode of a regular file says.
struct Inode {
    /// The generation that made it.
    made: u64,
    size: u64,
    /// How many names it has.
    links: u32,
    timestamps: Timestamps,
}

impl Inode {
    /// Reads a `btrfs_inode_item`, unless it is that of anything else.
    fn read(raw: &[u8]) -> Option<Self> {
        let is_regular = u32_le(raw, 52)? & MODE_FORMAT == MODE_REGULAR;
        let (modified, created) = (u64_le(raw, 136)?, u64_le(raw, 148)?);
        is_regular.then_some(Self {
            made: u64_le(raw, 0)?,
            size: u64_le(raw, 16)?,
            links: u32_le(raw, 40)?,
            timestamps: Timestamps {
                created: unix_time(Duration::from_secs(created)),
                modified: unix_time(Duration::from_secs(modified)),
                deleted: None,
            },
        })
    }
}

/// What leaves say of the folders of a volume, by tree and number: what each is
/// called and which one it is in. A tree gives no number twice, so what a former
/// leaf says of one is of the same folder.
#[derive(Default)]
struct Folders {
    known: BTreeMap<(u64, u64), (u64, (String, u64))>,
    paths: PathInterner,
}

impl Folders {
    /// Adds the folders that `leaf` names.
    fn add(&mut self, leaf: &Block<'_>) {
        let mut last = None;
        for item in leaf.items() {
            if item.kind == KEY_INODE_ITEM {
                let mode = u32_le(item.data, 52).map(|mode| mode & MODE_FORMAT);
                last = Some((item.number, mode == Some(MODE_DIRECTORY)));
            }
            // A name can be the first thing in a leaf, with the inode in the one
            // before it. Nothing is in a file, so that of one does no harm.
            let is_folder = last.is_none_or(|(number, is_one)| is_one || number != item.number);
            if item.kind == KEY_INODE_REF
                && is_folder
                && let Some(name) = inode_ref_name(item.data)
            {
                let folder = (leaf.tree, item.number);
                let named = (name, item.offset);
                keep_newest(&mut self.known, folder, leaf.pointer.generation, named);
            }
        }
    }

    /// The path of the folder that has this number in `tree`.
    fn path(&mut self, tree: u64, number: u64) -> Option<Arc<str>> {
        let known = &self.known;
        self.paths.resolve(&number, |&number| {
            if number == ROOT_FOLDER {
                return Some(("", number));
            }
            let (_, (name, within)) = known.get(&(tree, number))?;
            Some((name.as_str(), *within))
        })
    }
}

/// Where one extent of a file lies.
struct Part {
    place: ByteRange,
    /// The address of the whole extent. There is none when the leaf that
    /// describes the file holds it.
    extent: Option<u64>,
}

/// What leaves say of files, by tree and number.
///
/// A leaf that is changed is written again, so one file is described by several
/// of them. Each fact is from the last that has it.
#[derive(Default)]
struct Described {
    /// A file is emptied while it is deleted, so an inode with a size goes
    /// before a later one without.
    files: BTreeMap<(u64, u64), ((bool, u64), KnownFile)>,
    /// The name of each, and the number of the folder it is in.
    names: BTreeMap<(u64, u64), (u64, (String, u64))>,
    /// By where they begin in the file as well. A gap is kept, so that what an
    /// older leaf had there does not fill it.
    parts: BTreeMap<(u64, u64, u64), (u64, Option<Part>)>,
}

impl Described {
    /// Adds what `leaf` says of the files that are wanted, and says whether it
    /// holds content of one. `is_wanted` tells by the number of a file, and by its
    /// inode when the leaf has that.
    fn add(
        &mut self,
        fs: &Btrfs,
        leaf: &Block<'_>,
        confidence: Confidence,
        is_wanted: impl Fn(u64, Option<&Inode>) -> bool,
    ) -> bool {
        let generation = leaf.pointer.generation;
        let mut holds_content = false;
        let mut last = None;
        for item in leaf.items() {
            let file = (leaf.tree, item.number);
            if item.kind == KEY_INODE_ITEM {
                let inode = Inode::read(item.data);
                let inode = inode.filter(|inode| is_wanted(item.number, Some(inode)));
                last = Some((item.number, inode.is_some()));
                if let Some(inode) = inode {
                    let described = KnownFile {
                        name: None,
                        folder: None,
                        timestamps: inode.timestamps,
                        size: inode.size,
                        extents: Vec::new(),
                        confidence,
                        source_object: Some(item.number),
                    };
                    let age = (inode.size > 0, generation);
                    keep_newest(&mut self.files, file, age, described);
                }
                continue;
            }
            // The first items of a leaf can be those of a file whose inode is
            // in the leaf before it.
            let is_theirs = match last {
                Some((number, is_theirs)) if number == item.number => is_theirs,
                _ => is_wanted(item.number, None),
            };
            last = Some((item.number, is_theirs));
            if !is_theirs {
                continue;
            }
            if item.kind == KEY_INODE_REF
                && let Some(name) = inode_ref_name(item.data)
            {
                keep_newest(&mut self.names, file, generation, (name, item.offset));
            } else if item.kind == KEY_EXTENT_DATA {
                let part = fs.part(leaf, &item);
                holds_content |= part.as_ref().is_some_and(|part| part.extent.is_none());
                let at = (leaf.tree, item.number, item.offset);
                keep_newest(&mut self.parts, at, generation, part);
            }
        }
        holds_content
    }

    /// The files that are not empty, in the `folders` they are in, and the last
    /// generation that led to each of their extents.
    fn into_files(mut self, folders: &mut Folders) -> (Vec<KnownFile>, BTreeMap<u64, u64>) {
        let mut files = Vec::new();
        let mut extents = BTreeMap::new();
        for ((tree, number), ((has_content, _), mut file)) in self.files {
            if !has_content {
                continue;
            }
            let mut content = ExtentBuilder::new(file.size);
            let parts = (tree, number, 0)..=(tree, number, u64::MAX);
            for (&(.., at), (generation, part)) in
                self.parts.range(parts).take(MAX_EXTENTS_PER_FILE)
            {
                let Some(part) = part else { continue };
                content.push(at, part.place);
                if let Some(extent) = part.extent {
                    let last = extents.entry(extent).or_default();
                    *last = (*generation).max(*last);
                }
            }
            file.extents = content.extents;
            if let Some((_, (name, within))) = self.names.remove(&(tree, number)) {
                file.name = Some(name);
                file.folder = folders.path(tree, within);
            }
            files.push(file);
        }
        (files, extents)
    }
}

/// Whether the tree with this number holds files, rather than what the
/// filesystem keeps about itself.
fn holds_files(tree: u64) -> bool {
    tree == FS_TREE || SUBVOLUMES.contains(&tree)
}

/// The name in a `btrfs_inode_ref`.
fn inode_ref_name(item: &[u8]) -> Option<String> {
    let len = usize::from(u16_le(item, 8)?).min(MAX_NAME_BYTES);
    let name = str::from_utf8(item.get(10..10 + len)?).ok()?;
    (!name.is_empty() && !name.contains('\0')).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{ByteOffset, TreeBlock, crc32c, node_bytes};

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
            let of = |medium: &[u8], blocks| node_bytes(&mut Cursor::new(medium), blocks);
            // The first was written over in part, and the next one is asked.
            assert_eq!(of(&medium, &blocks), Some(bytes as u64));
            assert_eq!(of(&medium, &blocks[..1]), None);
            assert_eq!(of(&medium[..AT + bytes - 1], &blocks), None);
        }
    }
}
