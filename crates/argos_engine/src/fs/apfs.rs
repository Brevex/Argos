//! APFS: files that are gone, from the blocks its trees use and used before.
//!
//! APFS never overwrites a block of a tree in place. What changes is written
//! elsewhere, and the block it replaces stays on the medium until something
//! takes its place. Each states its number, the transaction that wrote it and
//! what it is, under a checksum. So the former ones are found by reading the
//! medium.
//!
//! What is there today is what the root of each tree of files leads to. The
//! nodes lead to each other by number, and the map of their volume says which
//! block a number is in. The map alone does not tell, because it also has what
//! only a snapshot needs.
//!
//! A file is deleted when a former leaf describes it and no volume of the
//! container has it any more. Of a residual container, the files that its last
//! trees have are lost as well.
//!
//! Layout from Apple's *Apple File System Reference*.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{iter, mem};

use super::{
    ExtentBuilder, Files, FsKind, KnownFile, MAX_DELETED_ITEMS, MAX_EXTENTS_PER_FILE,
    MAX_ITEMS_IN_MEMORY, MAX_NODES_QUEUED, MAX_NODES_VISITED, PathInterner, Volume, array,
    keep_newest, read_exact_at, readable_blocks, u16_le, u32_le, u64_le, unix_time,
};
use crate::finding::{ByteOffset, ByteRange, Confidence, Spans, Timestamps, push_coalescing};

/// Bytes of a block. The format allows larger ones, but a container only has
/// them when somebody asked `newfs_apfs` for it.
const BLOCK_LEN: usize = 4096;
pub(super) const BLOCK_BYTES: u64 = BLOCK_LEN as u64;

/// What an object is: a superblock of the container, the root or another node
/// of a tree, a map, or the superblock of a volume.
const TYPE_CONTAINER_SUPERBLOCK: u32 = 0x1;
const TYPE_BTREE_ROOT: u32 = 0x2;
const TYPE_BTREE_NODE: u32 = 0x3;
const TYPE_OBJECT_MAP: u32 = 0xB;
const TYPE_VOLUME_SUPERBLOCK: u32 = 0xD;

/// What a tree of files holds. A map is a tree as well, of [`TYPE_OBJECT_MAP`].
const TYPE_FILE_TREE: u32 = 0xE;

/// Magic of the two superblocks: `NXSB` and `APSB`.
const CONTAINER_MAGIC: u32 = u32::from_le_bytes(*b"NXSB");
const VOLUME_MAGIC: u32 = u32::from_le_bytes(*b"APSB");

const NODE_ROOT: u16 = 0x1;
const NODE_LEAF: u16 = 0x2;
const NODE_FIXED_SIZES: u16 = 0x4;

/// Most blocks of the ring that superblocks are written to. The ring of a disk
/// of 500 GB has 280.
const MAX_CHECKPOINT_BLOCKS: u32 = 1 << 14;

/// Most volumes in a container.
const MAX_VOLUMES: usize = 100;

/// Most places that are held of where a container could begin. The objects of
/// one all name the same.
const MAX_START_CANDIDATES: usize = 1 << 16;

/// Kinds of record in a tree of files.
const RECORD_INODE: u64 = 3;
const RECORD_FILE_EXTENT: u64 = 8;

/// What the mode of an inode says of a folder, and the bits that say it.
const MODE_TYPE_MASK: u16 = 0xF000;
const MODE_DIRECTORY: u16 = 0x4000;

/// The number of the uppermost folder of every volume.
const ROOT_DIRECTORY: u64 = 2;

/// Whether `raw` begins with an object, of today or a former one.
pub(super) fn is_object(raw: &[u8]) -> bool {
    Object::parse(raw).is_some()
}

/// Whether `raw` begins with the superblock of a container.
pub(super) fn is_superblock(raw: &[u8]) -> bool {
    Superblock::parse(raw).is_some()
}

/// An APFS container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Apfs {
    range: ByteRange,
    /// The superblocks that are left, the newest first. Without any, all of its
    /// files are deleted.
    superblocks: Vec<Superblock>,
}

impl Apfs {
    /// Reads the superblocks of the container that the one at `anchor` belongs
    /// to.
    ///
    /// The copy in the first block states the place of the one it was made
    /// from, as that one does itself. So either is taken to be the first, and
    /// the container begins where more of the others are in their place.
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let found = Superblock::parse(&read_exact_at(src, anchor.get(), BLOCK_LEN)?)?;
        let own_offset = found.own_block.saturating_mul(BLOCK_BYTES);
        let start_if_first_block = anchor.get();
        let start_if_checkpoint = anchor.get().checked_sub(own_offset);
        let (start, mut superblocks) = iter::once(start_if_first_block)
            .chain(start_if_checkpoint)
            .map(|start| (start, found.read_checkpoints(src, start)))
            .max_by_key(|(_, superblocks)| superblocks.len())?;
        superblocks.sort_by_key(|superblock| Reverse(superblock.transaction));
        let bytes = superblocks.first()?.block_count.saturating_mul(BLOCK_BYTES);
        Some(Self {
            range: ByteRange::new(ByteOffset::new(start), bytes),
            superblocks,
        })
    }

    /// The container that has lost its superblocks, by what its `objects` say.
    ///
    /// Superblocks are only where a container begins, and a later format writes
    /// there first. But an object that never moves states its block, and so
    /// where the container began. It is there when most of them agree. Those of
    /// a container that lies in pieces inside a file do not.
    ///
    /// `others` is the space of the containers that have a superblock, and what
    /// lies in it is theirs. So is what lies behind one and counts from its
    /// beginning, because a container can be made smaller. How large one without
    /// a superblock was is not known. It is taken to reach up to the next one.
    pub fn from_objects<R: Read + Seek>(
        src: &mut R,
        objects: &[ByteRange],
        known_containers: &Spans,
    ) -> Option<Self> {
        let mut votes = BTreeMap::new();
        let mut object_count = 0_u64;
        for range in objects
            .iter()
            .filter(|range| !known_containers.overlaps(**range))
        {
            for (at, raw) in readable_blocks::<BLOCK_LEN>(src, range.start.get(), range.len) {
                let object = Object::parse(&raw).filter(|object| object.is_physical);
                let own_offset = object.and_then(|object| object.id.checked_mul(BLOCK_BYTES));
                let Some(start) = own_offset.and_then(|own_offset| at.checked_sub(own_offset))
                else {
                    continue;
                };
                object_count += 1;
                if votes.len() < MAX_START_CANDIDATES || votes.contains_key(&start) {
                    *votes.entry(start).or_insert(0_u64) += 1;
                }
            }
        }
        let (start, agreed) = votes.into_iter().max_by_key(|(_, votes)| *votes)?;
        let has_majority = agreed * 2 > object_count;
        if !has_majority || known_containers.contains(start) {
            return None;
        }
        Some(Self {
            range: ByteRange::from(start..known_containers.next_covered(start)),
            superblocks: Vec::new(),
        })
    }

    /// The bytes it covers, and the unit it allocates in.
    #[must_use]
    pub fn volume(&self) -> Volume {
        let ByteRange { start, len } = self.range;
        Volume::residual(FsKind::Apfs, start, len, BLOCK_BYTES)
    }

    /// The files that former leaves describe and no volume has any more, and those
    /// that one has.
    ///
    /// `objects` are the blocks in which a sweep of the medium found objects.
    pub fn recover_deleted<R: Read + Seek>(&self, src: &mut R, objects: &[ByteRange]) -> Files {
        let Some(mut nodes) = self.read_mapped_nodes(src) else {
            return Files::default();
        };
        let mut trees = self.read_current_trees(src, &mut nodes);
        if trees.files.len() >= MAX_ITEMS_IN_MEMORY {
            return Files::default();
        }
        let former = self.find_former_leaves(src, objects, &nodes, &trees.in_use);
        let deleted = self.read_deleted_files(src, &former, &nodes, &mut trees);
        let existing = self.read_existing_files(src, &mut trees);
        // Each object is the last that was written where it lies.
        trees.in_use.extend(objects.iter().copied());
        Files {
            deleted,
            existing,
            in_use: trees.in_use,
        }
    }
}

impl Apfs {
    /// Where `len` bytes from `block` on lie, when the container has them.
    fn block_range(&self, block: u64, len: u64) -> Option<ByteRange> {
        let skip = block.checked_mul(BLOCK_BYTES)?;
        let range = ByteRange::new(self.range.start.checked_add(skip)?, len);
        self.range.contains(range).then_some(range)
    }

    fn push_block(&self, ranges: &mut Vec<ByteRange>, block: u64) {
        if let Some(range) = self.block_range(block, BLOCK_BYTES) {
            push_coalescing(ranges, range.start.get(), BLOCK_BYTES);
        }
    }

    /// Reads `block`, unless it was read before.
    ///
    /// `seen` has the blocks read, over every map that shares them. So a cycle
    /// ends (`A-UNTRUSTED-ONDISK`).
    fn read_new_block<R: Read + Seek>(
        &self,
        src: &mut R,
        block: u64,
        seen: &mut BTreeSet<u64>,
    ) -> Option<Vec<u8>> {
        let range = self.block_range(block, BLOCK_BYTES)?;
        let is_new = seen.len() < MAX_NODES_VISITED && seen.insert(block);
        if !is_new {
            return None;
        }
        read_exact_at(src, range.start.get(), BLOCK_LEN)
    }

    /// Hands `visit` every object in `places`, with the node that it is.
    ///
    /// What does not begin on a block of the container is none of its objects.
    fn for_each_object<R: Read + Seek>(
        &self,
        src: &mut R,
        ranges: &[ByteRange],
        mut visit: impl FnMut(MappedObject, &Object<'_>),
    ) {
        let start = self.range.start.get();
        for range in ranges {
            let skip = range.start.get().abs_diff(start);
            if !skip.is_multiple_of(BLOCK_BYTES) {
                continue;
            }
            let from = range.start.get().max(start);
            let until = range.end_saturating().min(self.range.end_saturating());
            let len = until.get().saturating_sub(from);
            for (at, raw) in readable_blocks::<BLOCK_LEN>(src, from, len) {
                if let Some(object) = Object::parse(&raw) {
                    let block = (at - start) / BLOCK_BYTES;
                    visit(MappedObject::of(block, &object), &object);
                }
            }
        }
    }
}

/// A block whose header and checksum are those of an object.
struct Object<'a> {
    raw: &'a [u8],
    /// Its number. That of an object that never moves is its block.
    id: u64,
    /// The transaction that wrote it.
    transaction: u64,
    /// What it is, and what the tree holds that it is a node of.
    kind: u32,
    subtype: u32,
    /// Whether it never moves, so that its number is its block.
    is_physical: bool,
}

impl<'a> Object<'a> {
    /// Reads the object that `raw` begins with.
    ///
    /// The sweep asks this of every sector, so the few values that a type has
    /// come before the checksum.
    fn parse(raw: &'a [u8]) -> Option<Self> {
        const TYPE_MASK: u32 = 0x1F;
        const UNUSED_BITS: u32 = 0x07FF_FFE0;
        const STORAGE_MASK: u32 = 0xC000_0000;
        const STORAGE_PHYSICAL: u32 = 0x4000_0000;

        let raw = raw.get(..BLOCK_LEN)?;
        let (type_and_storage, subtype) = (u32_le(raw, 24)?, u32_le(raw, 28)?);
        let kind = type_and_storage & TYPE_MASK;
        if (type_and_storage | subtype) & UNUSED_BITS != 0 || kind == 0 {
            return None;
        }
        if u64_le(raw, 0)? != fletcher64(&raw[8..]) {
            return None;
        }
        Some(Self {
            raw,
            id: u64_le(raw, 8)?,
            transaction: u64_le(raw, 16)?,
            kind,
            subtype,
            is_physical: type_and_storage & STORAGE_MASK == STORAGE_PHYSICAL,
        })
    }

    /// Whether it is a leaf of a tree that holds `content`.
    fn is_leaf_of(&self, tree: u32) -> bool {
        self.is_node_of(tree) && self.has_flag(NODE_LEAF)
    }

    fn is_node_of(&self, tree: u32) -> bool {
        matches!(self.kind, TYPE_BTREE_ROOT | TYPE_BTREE_NODE) && self.subtype == tree
    }

    fn has_flag(&self, flag: u16) -> bool {
        u16_le(self.raw, 32).is_some_and(|flags| flags & flag != 0)
    }

    /// The records of a node: the key of each, and what it leads to or holds.
    /// One whose place is outside the node is left out.
    fn records(&self) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + use<'a> {
        const HEADER_BYTES: usize = 56;
        const ROOT_FOOTER_BYTES: usize = 40;

        let raw = self.raw;
        let field = move |at| u16_le(raw, at).map(usize::from);
        let has_footer = self.has_flag(NODE_ROOT);
        let values_end = BLOCK_LEN - if has_footer { ROOT_FOOTER_BYTES } else { 0 };
        let has_fixed_sizes = self.has_flag(NODE_FIXED_SIZES);
        let entry_bytes = if has_fixed_sizes { 4 } else { 8 };
        let table = HEADER_BYTES + field(40).unwrap_or(0);
        let keys = table + field(42).unwrap_or(0);
        let stated = u32_le(raw, 36).map_or(0, |count| count as usize);
        (0..stated.min(BLOCK_LEN / entry_bytes)).filter_map(move |index| {
            let entry = table + index * entry_bytes;
            let (key_len, from_values_end, value_len) = if has_fixed_sizes {
                (BLOCK_LEN, field(entry + 2)?, BLOCK_LEN)
            } else {
                (field(entry + 2)?, field(entry + 4)?, field(entry + 6)?)
            };
            let key = raw.get(keys + field(entry)?..values_end)?;
            let value = raw.get(values_end.checked_sub(from_values_end)?..values_end)?;
            let key = &key[..key_len.min(key.len())];
            Some((key, &value[..value_len.min(value.len())]))
        })
    }

    fn children(&self) -> impl Iterator<Item = u64> + use<'a> {
        self.records().filter_map(|(_, child)| u64_le(child, 0))
    }

    /// The records of one kind in a leaf of files, each with the number that it
    /// is about.
    fn records_of_type(
        &self,
        record_type: u64,
    ) -> impl Iterator<Item = (u64, &'a [u8], &'a [u8])> + use<'a> {
        self.records().filter_map(move |(key, value)| {
            let id_and_type = u64_le(key, 0)?;
            let id = id_and_type << 4 >> 4;
            (id_and_type >> 60 == record_type).then_some((id, key, value))
        })
    }

    fn inodes(&self) -> impl Iterator<Item = Inode<'a>> + use<'a> {
        self.records_of_type(RECORD_INODE)
            .filter_map(|(number, _, value)| Inode::parse(number, value))
    }

    fn extents(&self) -> impl Iterator<Item = Extent> + use<'a> {
        self.records_of_type(RECORD_FILE_EXTENT)
            .filter_map(|(stream, key, value)| Extent::parse(stream, key, value))
    }
}

/// The checksum an object carries of what follows it: Fletcher's of 64 bits,
/// over words of 32. It is the two words that bring both of its sums to zero.
///
/// The sums of a block stay far below what a `u64` holds.
#[must_use]
pub(crate) fn fletcher64(body: &[u8]) -> u64 {
    const MODULUS: u64 = 0xFFFF_FFFF;

    let (words, _) = body.as_chunks::<4>();
    let (first, second) = words.iter().fold((0_u64, 0_u64), |(first, second), word| {
        let first = first + u64::from(u32::from_le_bytes(*word));
        (first, second + first)
    });
    let low = MODULUS - (first + second) % MODULUS;
    let high = MODULUS - (first + low) % MODULUS;
    high << 32 | low
}

/// What a superblock says of its container.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Superblock {
    /// The transaction that wrote it. That of the last is the container of
    /// today.
    transaction: u64,
    /// The identity of the container, and the blocks it has.
    uuid: [u8; 16],
    block_count: u64,
    /// The ring that superblocks are written to in turn: its first block, and
    /// how many it has.
    checkpoint_area: u64,
    checkpoint_blocks: u32,
    /// Which block of the ring it was written to. The first block of the
    /// container has a copy of the last one.
    own_block: u64,
    /// The block of the map that has the volumes, and their numbers.
    object_map: u64,
    volume_ids: Vec<u64>,
}

impl Superblock {
    fn parse(raw: &[u8]) -> Option<Self> {
        let object = Object::parse(raw)?;
        let raw = object.raw;
        let checkpoint_blocks = u32_le(raw, 104)?;
        let is_contiguous = (1..=MAX_CHECKPOINT_BLOCKS).contains(&checkpoint_blocks);
        if object.kind != TYPE_CONTAINER_SUPERBLOCK
            || u32_le(raw, 32)? != CONTAINER_MAGIC
            || u32_le(raw, 36)? as usize != BLOCK_LEN
            || !is_contiguous
        {
            return None;
        }
        let checkpoint_area = u64_le(raw, 112)?;
        let checkpoint_start = u64::from(u32_le(raw, 136)?);
        let checkpoint_len = u64::from(u32_le(raw, 140)?);
        let last = (checkpoint_start + checkpoint_len).checked_sub(1)?;
        let volume_ids = (0..MAX_VOLUMES).filter_map(|index| u64_le(raw, 184 + index * 8));
        Some(Self {
            transaction: object.transaction,
            uuid: array(raw, 72)?,
            block_count: u64_le(raw, 40)?,
            checkpoint_area,
            checkpoint_blocks,
            own_block: checkpoint_area.checked_add(last % u64::from(checkpoint_blocks))?,
            object_map: u64_le(raw, 160)?,
            volume_ids: volume_ids.filter(|id| *id != 0).collect(),
        })
    }

    /// Every superblock of its container, if that begins at `start`.
    fn read_checkpoints<R: Read + Seek>(&self, src: &mut R, start: u64) -> Vec<Self> {
        let area = start.saturating_add(self.checkpoint_area.saturating_mul(BLOCK_BYTES));
        let area_bytes = u64::from(self.checkpoint_blocks) * BLOCK_BYTES;
        let mut found: Vec<Self> = readable_blocks::<BLOCK_LEN>(src, area, area_bytes)
            .filter_map(|(at, raw)| {
                let index = (at - area) / BLOCK_BYTES;
                let block = self.checkpoint_area.saturating_add(index);
                Self::parse(&raw).filter(|superblock| superblock.own_block == block)
            })
            .collect();
        let copy_in_first_block = read_exact_at(src, start, BLOCK_LEN);
        found.extend(copy_in_first_block.and_then(|raw| Self::parse(&raw)));
        found.retain(|superblock| superblock.uuid == self.uuid);
        found
    }
}

struct VolumeSuperblock {
    object_map: u64,
    file_tree: u64,
}

impl VolumeSuperblock {
    fn parse(object: &Object<'_>) -> Option<Self> {
        let is_volume = object.kind == TYPE_VOLUME_SUPERBLOCK;
        if !is_volume || u32_le(object.raw, 32)? != VOLUME_MAGIC {
            return None;
        }
        Some(Self {
            object_map: u64_le(object.raw, 128)?,
            file_tree: u64_le(object.raw, 136)?,
        })
    }
}

impl Apfs {
    /// The nodes that the superblocks lead to. `None` when they are more than
    /// are held.
    ///
    /// The newest superblock whose map reads says which volumes there are. Each
    /// is as the newest one has it from which its own map reads.
    fn read_mapped_nodes<R: Read + Seek>(&self, src: &mut R) -> Option<MappedNodes> {
        let mut seen = BTreeSet::new();
        let mut nodes = MappedNodes::default();
        let mut current_volumes: Option<BTreeSet<u64>> = None;
        for container in &self.superblocks {
            let transaction = container.transaction;
            let map = self.read_object_map(src, container.object_map, transaction, &mut seen);
            let Some(volumes) = map else { continue };
            let current_volumes = current_volumes
                .get_or_insert_with(|| container.volume_ids.iter().copied().collect());
            let newest_first = volumes.into_iter().rev();
            for id in newest_first {
                if let Some(volume) = self.read_volume_superblock(src, id, &mut seen)
                    && let map = volume.object_map
                    && let Some(mapped) = self.read_object_map(src, map, transaction, &mut seen)
                {
                    let is_current = current_volumes.remove(&id.id);
                    nodes.add_volume(mapped, volume.file_tree, is_current);
                }
            }
        }
        let is_complete = seen.len() < MAX_NODES_VISITED && nodes.known.len() < MAX_ITEMS_IN_MEMORY;
        is_complete.then_some(nodes)
    }

    fn read_volume_superblock<R: Read + Seek>(
        &self,
        src: &mut R,
        volume: MappedObject,
        seen: &mut BTreeSet<u64>,
    ) -> Option<VolumeSuperblock> {
        let raw = self.read_new_block(src, volume.block, seen)?;
        let object = Object::parse(&raw)?;
        let is_meant = MappedObject::of(volume.block, &object) == volume;
        VolumeSuperblock::parse(&object).filter(|_| is_meant)
    }

    /// Every node that the map in `block` has for `transaction`, by number. Of
    /// those with one number, all but the last are there for snapshots.
    ///
    /// `None` when that is no map, and when it was read before.
    fn read_object_map<R: Read + Seek>(
        &self,
        src: &mut R,
        block: u64,
        transaction: u64,
        seen: &mut BTreeSet<u64>,
    ) -> Option<Vec<MappedObject>> {
        // A map and its nodes never move, and what a later transaction wrote to
        // the place is another one.
        let is_meant =
            |object: &Object<'_>, block| object.id == block && object.transaction <= transaction;
        let raw = self.read_new_block(src, block, seen)?;
        let map = Object::parse(&raw)
            .filter(|object| object.kind == TYPE_OBJECT_MAP && is_meant(object, block))?;
        let mut waiting = vec![u64_le(map.raw, 48)?];
        let mut objects = Vec::new();
        let mut has_nodes = false;
        while let Some(block) = waiting.pop() {
            let raw = self.read_new_block(src, block, seen).unwrap_or_default();
            let node = Object::parse(&raw)
                .filter(|object| object.is_node_of(TYPE_OBJECT_MAP) && is_meant(object, block));
            let Some(node) = node else { continue };
            has_nodes = true;
            if node.is_leaf_of(TYPE_OBJECT_MAP) {
                let left = MAX_ITEMS_IN_MEMORY - objects.len();
                objects.extend(node.records().filter_map(MappedObject::parse).take(left));
            } else {
                waiting.extend(node.children());
                waiting.truncate(MAX_NODES_QUEUED);
            }
        }
        objects.sort_unstable_by_key(|object| (object.id, object.transaction));
        has_nodes.then_some(objects)
    }
}

/// The nodes that the maps of a container have.
#[derive(Default)]
struct MappedNodes {
    known: BTreeSet<MappedObject>,
    /// The leaves of today whose files all exist.
    leaves_without_deleted_files: BTreeSet<MappedObject>,
    /// What each number leads to today, and the numbers of the roots.
    current: BTreeMap<u64, MappedObject>,
    roots: Vec<u64>,
}

impl MappedNodes {
    fn add_volume(&mut self, oldest_first: Vec<MappedObject>, file_tree: u64, is_current: bool) {
        self.roots.extend(is_current.then_some(file_tree));
        for node in oldest_first {
            if self.known.len() < MAX_ITEMS_IN_MEMORY {
                self.known.insert(node);
                if is_current {
                    self.current.insert(node.id, node);
                }
            }
        }
    }
}

/// A node as a map has it: the block it is in, and the number and transaction
/// that it states there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct MappedObject {
    block: u64,
    id: u64,
    transaction: u64,
}

impl MappedObject {
    const fn of(block: u64, object: &Object<'_>) -> Self {
        Self {
            block,
            id: object.id,
            transaction: object.transaction,
        }
    }

    fn parse((key, value): (&[u8], &[u8])) -> Option<Self> {
        Some(Self {
            block: u64_le(value, 8)?,
            id: u64_le(key, 0)?,
            transaction: u64_le(key, 8)?,
        })
    }
}

impl Apfs {
    /// What the trees of today have. The `folders` they name are added.
    fn read_current_trees<R: Read + Seek>(
        &self,
        src: &mut R,
        nodes: &mut MappedNodes,
    ) -> CurrentTrees {
        let mut trees = CurrentTrees::default();
        // A number is followed once, so a cycle ends (`A-UNTRUSTED-ONDISK`).
        let roots = mem::take(&mut nodes.roots).into_iter();
        let mut level: BTreeSet<MappedObject> = roots
            .filter_map(|root| nodes.current.remove(&root))
            .collect();
        while !level.is_empty() {
            // Each level of the trees is read in the order of the medium.
            let mut ranges = Vec::new();
            for node in &level {
                self.push_block(&mut ranges, node.block);
            }
            let mut next_level = BTreeSet::new();
            self.for_each_object(src, &ranges, |node, object| {
                if !level.contains(&node) || !object.is_node_of(TYPE_FILE_TREE) {
                    return;
                }
                if object.is_leaf_of(TYPE_FILE_TREE) {
                    if trees.add_leaf(self, node.block, object) {
                        nodes.leaves_without_deleted_files.insert(node);
                    }
                } else {
                    let children = object.children();
                    next_level.extend(children.filter_map(|child| nodes.current.remove(&child)));
                }
            });
            level = next_level;
        }
        trees.files.sort_unstable();
        trees
    }
}

/// What the trees of today have.
#[derive(Default)]
struct CurrentTrees {
    /// The files, by number and when they were made. Volumes give the same
    /// numbers.
    files: Vec<InodeId>,
    folders: FolderCatalog,
    /// The space these take.
    in_use: Spans,
    /// The leaves that describe them.
    leaves: Vec<ByteRange>,
}

impl CurrentTrees {
    fn add_leaf(&mut self, container: &Apfs, block: u64, leaf: &Object<'_>) -> bool {
        self.folders.add_leaf(leaf);
        container.push_block(&mut self.leaves, block);
        // A file without a name is deleted, and there until nothing has it open.
        let (named, unnamed): (Vec<_>, Vec<_>) =
            leaf.inodes().partition(|inode| inode.link_count > 0);
        if self.files.len() < MAX_ITEMS_IN_MEMORY {
            self.files.extend(named.iter().map(Inode::id));
        }
        let of_named_files = leaf
            .extents()
            .filter(|extent| unnamed.iter().all(|inode| inode.stream != extent.stream));
        let ranges = of_named_files.filter_map(|extent| extent.range_in(container));
        self.in_use.extend(ranges);
        unnamed.is_empty()
    }
}

impl Apfs {
    fn find_former_leaves<R: Read + Seek>(
        &self,
        src: &mut R,
        objects: &[ByteRange],
        nodes: &MappedNodes,
        in_use: &Spans,
    ) -> FormerLeaves {
        let mut former = FormerLeaves::default();
        self.for_each_object(src, objects, |node, object| {
            if object.is_leaf_of(TYPE_FILE_TREE)
                && !nodes.leaves_without_deleted_files.contains(&node)
            {
                let range = self.block_range(node.block, BLOCK_BYTES);
                if range.is_some_and(|range| !in_use.overlaps(range)) {
                    self.push_block(&mut former.leaves, node.block);
                }
            } else if object.is_leaf_of(TYPE_OBJECT_MAP) {
                former.add_map_of_other_container(node, object);
            }
        });
        former
    }

    fn read_deleted_files<R: Read + Seek>(
        &self,
        src: &mut R,
        former: &FormerLeaves,
        nodes: &MappedNodes,
        trees: &mut CurrentTrees,
    ) -> Vec<KnownFile> {
        let mut deleted = FileVersions::default();
        self.for_each_object(src, &former.leaves, |node, leaf| {
            if former.blocks_of_other_containers.contains(&node.block) {
                return;
            }
            let confidence = if nodes.known.contains(&node) {
                Confidence::FsMetadata
            } else {
                Confidence::JournalResidue
            };
            trees.folders.add_leaf(leaf);
            deleted.add_leaf(self, leaf, confidence, |inode| {
                trees.files.binary_search(&inode.id()).is_err()
            });
        });
        deleted.into_files(self, &mut trees.folders)
    }

    fn read_existing_files<R: Read + Seek>(
        &self,
        src: &mut R,
        trees: &mut CurrentTrees,
    ) -> Vec<KnownFile> {
        let mut existing = FileVersions::default();
        self.for_each_object(src, &trees.leaves, |_, leaf| {
            existing.add_leaf(self, leaf, Confidence::FsMetadata, |inode| {
                inode.link_count > 0
            });
        });
        existing.into_files(self, &mut trees.folders)
    }
}

#[derive(Default)]
struct FormerLeaves {
    leaves: Vec<ByteRange>,
    /// Those that the map of a container has that begins elsewhere: a former one,
    /// or one in a file that is the image of a disk.
    blocks_of_other_containers: BTreeSet<u64>,
}

impl FormerLeaves {
    fn add_map_of_other_container(&mut self, node: MappedObject, map: &Object<'_>) {
        let is_of_other_container = node.id != node.block;
        if is_of_other_container && self.blocks_of_other_containers.len() < MAX_ITEMS_IN_MEMORY {
            let blocks = map.records().filter_map(|(_, value)| {
                let block = u64_le(value, 8)?.checked_add(node.block)?;
                block.checked_sub(node.id)
            });
            self.blocks_of_other_containers.extend(blocks);
        }
    }
}

/// What leaves say of the folders of a container, as the last that has it: what
/// each is called and which one it is in, by its number and when it was made.
///
/// A volume gives no number twice, but another has the same ones, and no leaf
/// says of which it is. So a number that two folders have says nothing.
#[derive(Default)]
struct FolderCatalog {
    folders: BTreeMap<InodeId, (u64, Folder)>,
    paths: PathInterner,
}

struct Folder {
    name: String,
    parent: u64,
}

impl FolderCatalog {
    /// Adds the folders that `leaf` has.
    fn add_leaf(&mut self, leaf: &Object<'_>) {
        for inode in leaf.inodes().filter(|inode| inode.is_directory) {
            if let Some(name) = inode.name {
                let folder = Folder {
                    name: name.to_owned(),
                    parent: inode.parent,
                };
                keep_newest(&mut self.folders, inode.id(), leaf.transaction, folder);
            }
        }
    }

    /// The path of the folder that has this number.
    fn path(&mut self, number: u64) -> Option<Arc<str>> {
        let folders = &self.folders;
        self.paths.resolve(&number, |&number| {
            if number == ROOT_DIRECTORY {
                return Some(("", number));
            }
            let mut with_number = folders.range((number, 0)..=(number, u64::MAX));
            let (_, (_, Folder { name, parent })) = with_number.next()?;
            let is_only = with_number.next().is_none();
            is_only.then_some((name.as_str(), *parent))
        })
    }
}

#[derive(Default)]
struct FileVersions {
    files: BTreeMap<InodeId, ((Completeness, u64), FileInFolder)>,
    /// Those whose leaf does not have all of their extents.
    split_files: Vec<SplitFile>,
    /// The extents in a leaf that does not have the file, by stream, where they
    /// begin and the transaction.
    extents_without_inode: BTreeMap<(u64, u64, u64), Extent>,
}

/// How much is known of where the content of a file lies.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Completeness {
    Unlocated,
    Partial,
    Complete,
}

/// A file, and the number of the folder it is in.
struct FileInFolder {
    file: KnownFile,
    parent: u64,
}

/// One as a leaf has it that goes on in another.
struct SplitFile {
    id: InodeId,
    transaction: u64,
    stream: u64,
    allocated: u64,
    parent: u64,
    extents: Vec<Extent>,
    file: KnownFile,
}

impl FileVersions {
    /// Adds what `leaf` says of the files that are wanted, as `is_wanted` tells by
    /// their inodes.
    fn add_leaf(
        &mut self,
        container: &Apfs,
        leaf: &Object<'_>,
        confidence: Confidence,
        is_wanted: impl Fn(&Inode<'_>) -> bool,
    ) {
        let transaction = leaf.transaction;
        let mut files: Vec<_> = leaf.inodes().map(|inode| (inode, Vec::new())).collect();
        for extent in leaf.extents() {
            let mut has_file = false;
            for (inode, extents) in &mut files {
                if inode.stream == extent.stream {
                    extents.push(extent);
                    has_file = true;
                }
            }
            if !has_file && self.extents_without_inode.len() < MAX_DELETED_ITEMS {
                let version = (extent.stream, extent.file_offset, transaction);
                self.extents_without_inode.insert(version, extent);
            }
        }
        files.retain(|(inode, _)| inode.size > 0 && is_wanted(inode));
        for (inode, extents) in files {
            let content = locate_content(container, inode.size, &extents);
            let is_complete = content.is_complete();
            let file = inode.to_known_file(content.extents, confidence);
            let (id, parent) = (inode.id(), inode.parent);
            if is_complete {
                let version = (Completeness::Complete, transaction);
                let file = FileInFolder { file, parent };
                keep_newest(&mut self.files, id, version, file);
            } else if self.split_files.len() < MAX_DELETED_ITEMS {
                self.split_files.push(SplitFile {
                    id,
                    transaction,
                    stream: inode.stream,
                    allocated: inode.allocated,
                    parent,
                    extents,
                    file,
                });
            }
        }
    }

    /// The extents of `file` that other leaves had when its own was written.
    ///
    /// Another volume can have a file of the same number. So they are only
    /// taken when all of the extents come to what the file was allotted.
    fn gather_extents(&self, file: &SplitFile) -> Option<Vec<Extent>> {
        let mut extents = file.extents.clone();
        let end = extents
            .last()
            .map_or(0, |last| last.file_offset.saturating_add(last.len));
        let rest = (file.stream, end, 0)..=(file.stream, u64::MAX, u64::MAX);
        let others = self
            .extents_without_inode
            .range(rest)
            .take(MAX_EXTENTS_PER_FILE);
        for (&(_, file_offset, transaction), extent) in others {
            if transaction > file.transaction {
                continue;
            }
            // Of several versions of one, the last is the one it had.
            match extents.last_mut() {
                Some(older) if older.file_offset == file_offset => *older = *extent,
                _ => extents.push(*extent),
            }
        }
        let allocated = extents
            .iter()
            .fold(0_u64, |sum, extent| sum.saturating_add(extent.len));
        let are_of_same_file = allocated == file.allocated;
        are_of_same_file.then_some(extents)
    }

    /// The files, in the `folders` they are in.
    fn into_files(mut self, container: &Apfs, folders: &mut FolderCatalog) -> Vec<KnownFile> {
        for mut split in mem::take(&mut self.split_files) {
            let mut is_complete = false;
            if let Some(extents) = self.gather_extents(&split) {
                let content = locate_content(container, split.file.size, &extents);
                is_complete = content.is_complete();
                split.file.extents = content.extents;
            }
            let completeness = match split.file.extents.as_slice() {
                [] => Completeness::Unlocated,
                _ if is_complete => Completeness::Complete,
                _ => Completeness::Partial,
            };
            let version = (completeness, split.transaction);
            let file = FileInFolder {
                file: split.file,
                parent: split.parent,
            };
            keep_newest(&mut self.files, split.id, version, file);
        }
        let files = self.files.into_values();
        files
            .map(|(_, FileInFolder { file, parent })| KnownFile {
                folder: folders.path(parent),
                ..file
            })
            .collect()
    }
}

/// The content of a file of `size` bytes with these extents.
fn locate_content(container: &Apfs, size: u64, extents: &[Extent]) -> ExtentBuilder {
    let mut content = ExtentBuilder::new(size);
    for extent in extents.iter().filter(|extent| extent.is_readable) {
        if let Some(range) = extent.range_in(container) {
            content.append_at(extent.file_offset, range);
        }
    }
    content
}

/// What an inode says. That of a folder has no stream, and so no content.
struct Inode<'a> {
    number: u64,
    /// The number of the folder it is in.
    parent: u64,
    is_directory: bool,
    /// When it was made, in nanoseconds.
    created: u64,
    modified: u64,
    /// How many names it has.
    link_count: u32,
    /// The number that its extents are listed under. Copies of a file can share
    /// them.
    stream: u64,
    /// Bytes of its content, and of the blocks it was allotted.
    size: u64,
    allocated: u64,
    name: Option<&'a str>,
}

type InodeId = (u64, u64);

impl<'a> Inode<'a> {
    /// Reads a `j_inode_val_t`.
    fn parse(number: u64, raw: &'a [u8]) -> Option<Self> {
        const FIELD_NAME: u8 = 4;
        const FIELD_DATA_STREAM: u8 = 8;

        let stream = extended_field(raw, FIELD_DATA_STREAM).unwrap_or_default();
        let name = extended_field(raw, FIELD_NAME)
            .and_then(|name| str::from_utf8(name.strip_suffix(&[0])?).ok())
            .filter(|name| !name.is_empty() && !name.contains('\0'));
        Some(Self {
            number,
            parent: u64_le(raw, 0)?,
            is_directory: u16_le(raw, 80)? & MODE_TYPE_MASK == MODE_DIRECTORY,
            created: u64_le(raw, 16)?,
            modified: u64_le(raw, 24)?,
            link_count: u32_le(raw, 56)?,
            stream: u64_le(raw, 8)?,
            size: u64_le(stream, 0).unwrap_or(0),
            allocated: u64_le(stream, 8).unwrap_or(0),
            name,
        })
    }

    const fn id(&self) -> InodeId {
        (self.number, self.created)
    }

    fn to_known_file(&self, extents: Vec<ByteRange>, confidence: Confidence) -> KnownFile {
        KnownFile {
            name: self.name.map(str::to_owned),
            folder: None,
            timestamps: Timestamps {
                created: from_unix_nanoseconds(self.created),
                modified: from_unix_nanoseconds(self.modified),
                deleted: None,
            },
            size: self.size,
            extents,
            confidence,
            source_object: Some(self.number),
        }
    }
}

/// The extended field of an inode with this type.
fn extended_field(inode: &[u8], field_type: u8) -> Option<&[u8]> {
    const TABLE_AT: usize = 96;
    const ENTRY_BYTES: usize = 4;

    let count = usize::from(u16_le(inode, 92)?);
    let mut value_at = TABLE_AT + count * ENTRY_BYTES;
    for entry in (TABLE_AT..value_at).step_by(ENTRY_BYTES) {
        let len = usize::from(u16_le(inode, entry + 2)?);
        if *inode.get(entry)? == field_type {
            return inode.get(value_at..value_at + len);
        }
        value_at += len.next_multiple_of(8);
    }
    None
}

/// A time in nanoseconds from the Unix epoch. What was before that is not told.
fn from_unix_nanoseconds(nanoseconds: u64) -> Option<SystemTime> {
    let since_epoch = i64::try_from(nanoseconds).ok()?;
    unix_time(Duration::from_nanos(since_epoch.unsigned_abs()))
}

/// An extent of a file.
#[derive(Clone, Copy)]
struct Extent {
    stream: u64,
    /// Where in the file it begins.
    file_offset: u64,
    len: u64,
    /// Its first block. A hole has none.
    block: Option<u64>,
    /// Whether the medium has the bytes as they are in the file.
    is_readable: bool,
}

impl Extent {
    /// Reads the key and the value of a `j_file_extent`.
    fn parse(stream: u64, key: &[u8], value: &[u8]) -> Option<Self> {
        let len_and_flags = u64_le(value, 0)?;
        let has_flags = len_and_flags >> 56 != 0;
        let is_encrypted = u64_le(value, 16)? != 0;
        Some(Self {
            stream,
            file_offset: u64_le(key, 8)?,
            len: len_and_flags << 8 >> 8,
            block: Some(u64_le(value, 8)?).filter(|block| *block != 0),
            is_readable: !has_flags && !is_encrypted,
        })
    }

    fn range_in(&self, container: &Apfs) -> Option<ByteRange> {
        container.block_range(self.block?, self.len)
    }
}
