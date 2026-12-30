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
use std::mem;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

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
const CONTAINER_MAGIC: u32 = 0x4253_584E;
const VOLUME_MAGIC: u32 = 0x4253_5041;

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

/// Whether `raw` begins with an object, of today or a former one.
pub(super) fn is_object(raw: &[u8]) -> bool {
    Object::parse(raw).is_some()
}

/// Whether `raw` begins with the superblock of a container.
pub(super) fn is_superblock(raw: &[u8]) -> bool {
    Superblock::parse(raw).is_some()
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
        /// The bits that say what an object is, and those that no type has. The
        /// others say how it is stored.
        const KIND: u32 = 0x1F;
        const UNUSED: u32 = 0x07FF_FFE0;

        let raw = raw.get(..BLOCK_LEN)?;
        let (kind, content) = (u32_le(raw, 24)?, u32_le(raw, 28)?);
        if (kind | content) & UNUSED != 0 || kind & KIND == 0 {
            return None;
        }
        if u64_le(raw, 0)? != fletcher64(&raw[8..]) {
            return None;
        }
        Some(Self {
            raw,
            id: u64_le(raw, 8)?,
            transaction: u64_le(raw, 16)?,
            kind: kind & KIND,
            subtype: content,
            is_physical: kind >> 30 == 1,
        })
    }

    /// Whether it is a leaf of a tree that holds `content`.
    fn is_leaf_of(&self, content: u32) -> bool {
        self.is_node_of(content) && self.flags() & 2 != 0
    }

    fn is_node_of(&self, content: u32) -> bool {
        matches!(self.kind, TYPE_BTREE_ROOT | TYPE_BTREE_NODE) && self.subtype == content
    }

    fn flags(&self) -> u16 {
        u16_le(self.raw, 32).unwrap_or(0)
    }

    /// The records of a node: the key of each, and what it leads to or holds.
    /// One whose place is outside the node is left out.
    fn records(&self) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + use<'a> {
        /// Bytes before the table that says where the records are, and those
        /// that a root ends with.
        const HEADER_BYTES: usize = 56;
        const ROOT_BYTES: usize = 40;

        let raw = self.raw;
        let field = move |at| u16_le(raw, at).map(usize::from);
        let end = BLOCK_LEN - if self.flags() & 1 != 0 { ROOT_BYTES } else { 0 };
        // The table of a tree whose records all have one size leaves that out.
        let is_fixed = self.flags() & 4 != 0;
        let entry_bytes = if is_fixed { 4 } else { 8 };
        let table = HEADER_BYTES + field(40).unwrap_or(0);
        let keys = table + field(42).unwrap_or(0);
        let stated = u32_le(raw, 36).map_or(0, |count| count as usize);
        (0..stated.min(BLOCK_LEN / entry_bytes)).filter_map(move |index| {
            let at = table + index * entry_bytes;
            // Keys are counted from their first one on, and values back from
            // the end of the last.
            let (key_len, value_at, value_len) = if is_fixed {
                (BLOCK_LEN, field(at + 2)?, BLOCK_LEN)
            } else {
                (field(at + 2)?, field(at + 4)?, field(at + 6)?)
            };
            let key = raw.get(keys + field(at)?..end)?;
            let value = raw.get(end.checked_sub(value_at)?..end)?;
            let key = &key[..key_len.min(key.len())];
            Some((key, &value[..value_len.min(value.len())]))
        })
    }

    /// The records of one kind in a leaf of files, each with the number that it
    /// is about.
    fn records_of_type(
        &self,
        kind: u64,
    ) -> impl Iterator<Item = (u64, &'a [u8], &'a [u8])> + use<'a> {
        self.records().filter_map(move |(key, value)| {
            let number = u64_le(key, 0)?;
            (number >> 60 == kind).then_some((number << 4 >> 4, key, value))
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
        let (ring_blocks, ring) = (u32_le(raw, 104)?, u64_le(raw, 112)?);
        // A ring in pieces has the highest bit of its length set.
        if object.kind != TYPE_CONTAINER_SUPERBLOCK
            || u32_le(raw, 32)? != CONTAINER_MAGIC
            || u32_le(raw, 36)? as usize != BLOCK_LEN
            || !(1..=MAX_CHECKPOINT_BLOCKS).contains(&ring_blocks)
        {
            return None;
        }
        // The checkpoint of a superblock ends with it.
        let (first, count) = (u32_le(raw, 136)?, u32_le(raw, 140)?);
        let last = (u64::from(first) + u64::from(count)).checked_sub(1)?;
        let volumes = (0..MAX_VOLUMES).filter_map(|index| u64_le(raw, 184 + index * 8));
        Some(Self {
            transaction: object.transaction,
            uuid: array(raw, 72)?,
            block_count: u64_le(raw, 40)?,
            checkpoint_area: ring,
            checkpoint_blocks: ring_blocks,
            own_block: ring.checked_add(last % u64::from(ring_blocks))?,
            object_map: u64_le(raw, 160)?,
            volume_ids: volumes.filter(|number| *number != 0).collect(),
        })
    }

    /// Every superblock of its container, if that begins at `start`.
    fn read_checkpoints<R: Read + Seek>(&self, src: &mut R, start: u64) -> Vec<Self> {
        let mut found = Vec::new();
        let is_same = |other: &Self| other.uuid == self.uuid;
        let ring = start.saturating_add(self.checkpoint_area.saturating_mul(BLOCK_BYTES));
        let ring_bytes = u64::from(self.checkpoint_blocks) * BLOCK_BYTES;
        for (at, raw) in readable_blocks::<BLOCK_LEN>(src, ring, ring_bytes) {
            let block = self
                .checkpoint_area
                .saturating_add((at - ring) / BLOCK_BYTES);
            let other = Self::parse(&raw).filter(|other| other.own_block == block);
            found.extend(other.filter(is_same));
        }
        if let Some(raw) = read_exact_at(src, start, BLOCK_LEN) {
            found.extend(Self::parse(&raw).filter(is_same));
        }
        found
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
}

/// The nodes that the maps of a container have.
#[derive(Default)]
struct MappedNodes {
    /// All of them, and of each whether it is a leaf of today whose files all
    /// exist.
    known: BTreeMap<MappedObject, bool>,
    /// What each number leads to today, and the numbers of the roots.
    current: BTreeMap<u64, MappedObject>,
    roots: Vec<u64>,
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
        let head = Superblock::parse(&read_exact_at(src, anchor.get(), BLOCK_LEN)?)?;
        let before = head.own_block.saturating_mul(BLOCK_BYTES);
        let starts = [Some(anchor.get()), anchor.get().checked_sub(before)];
        let readings = starts.into_iter().flatten().map(|start| {
            let heads = head.read_checkpoints(src, start);
            (start, heads)
        });
        let (start, mut heads) = readings.max_by_key(|(_, heads)| heads.len())?;
        heads.sort_by_key(|head| Reverse(head.transaction));
        let bytes = heads.first()?.block_count.saturating_mul(BLOCK_BYTES);
        Some(Self {
            range: ByteRange::new(ByteOffset::new(start), bytes),
            superblocks: heads,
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
        others: &Spans,
    ) -> Option<Self> {
        let mut starts = BTreeMap::new();
        let mut stated = 0_u64;
        for place in objects.iter().filter(|place| !others.overlaps(**place)) {
            for (at, raw) in readable_blocks::<BLOCK_LEN>(src, place.start.get(), place.len) {
                let object = Object::parse(&raw).filter(|object| object.is_physical);
                let before = object.and_then(|object| object.id.checked_mul(BLOCK_BYTES));
                let Some(start) = before.and_then(|before| at.checked_sub(before)) else {
                    continue;
                };
                stated += 1;
                if starts.len() < MAX_START_CANDIDATES || starts.contains_key(&start) {
                    *starts.entry(start).or_insert(0_u64) += 1;
                }
            }
        }
        let (start, agreed) = starts.into_iter().max_by_key(|(_, agreed)| *agreed)?;
        let is_there = agreed * 2 > stated && !others.contains(start);
        let bytes = others.next_covered(start) - start;
        is_there.then(|| Self {
            range: ByteRange::new(ByteOffset::new(start), bytes),
            superblocks: Vec::new(),
        })
    }

    /// The bytes it covers, and the unit it allocates in.
    #[must_use]
    pub fn volume(&self) -> Volume {
        let ByteRange { start, len } = self.range;
        Volume::residual(FsKind::Apfs, start, len, BLOCK_BYTES)
    }

    /// Where `len` bytes from `block` on lie, when the container has them.
    fn block_range(&self, block: u64, len: u64) -> Option<ByteRange> {
        let skip = block.checked_mul(BLOCK_BYTES)?;
        let place = ByteRange::new(self.range.start.checked_add(skip)?, len);
        self.range.contains(place).then_some(place)
    }

    /// Reads the object in `block` into `raw`, unless it was read before.
    ///
    /// `seen` has the blocks read, over every map that shares them. So a cycle
    /// ends (`A-UNTRUSTED-ONDISK`).
    fn read_new_object<'a, R: Read + Seek>(
        &self,
        src: &mut R,
        block: u64,
        seen: &mut BTreeSet<u64>,
        raw: &'a mut Vec<u8>,
    ) -> Option<Object<'a>> {
        let place = self.block_range(block, BLOCK_BYTES)?;
        let is_new = seen.len() < MAX_NODES_VISITED && seen.insert(block);
        if !is_new {
            return None;
        }
        *raw = read_exact_at(src, place.start.get(), BLOCK_LEN)?;
        Object::parse(raw)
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
        let mut raw = Vec::new();
        let map = self
            .read_new_object(src, block, seen, &mut raw)
            .filter(|map| map.kind == TYPE_OBJECT_MAP && is_meant(map, block))?;
        let mut waiting = vec![u64_le(map.raw, 48)?];
        let mut nodes = Vec::new();
        let mut is_there = false;
        while let Some(block) = waiting.pop() {
            let node = self
                .read_new_object(src, block, seen, &mut raw)
                .filter(|node| node.is_node_of(TYPE_OBJECT_MAP) && is_meant(node, block));
            let Some(node) = node else { continue };
            is_there = true;
            let is_leaf = node.is_leaf_of(TYPE_OBJECT_MAP);
            for (key, value) in node.records() {
                if !is_leaf {
                    waiting.extend(u64_le(value, 0));
                } else if nodes.len() < MAX_ITEMS_IN_MEMORY
                    && let (Some(number), Some(transaction)) = (u64_le(key, 0), u64_le(key, 8))
                    && let Some(block) = u64_le(value, 8)
                {
                    nodes.push(MappedObject {
                        block,
                        id: number,
                        transaction,
                    });
                }
            }
            waiting.truncate(MAX_NODES_QUEUED);
        }
        nodes.sort_unstable_by_key(|node| (node.id, node.transaction));
        is_there.then_some(nodes)
    }

    /// The nodes that the superblocks lead to. `None` when they are more than
    /// are held.
    ///
    /// The newest superblock whose map reads says which volumes there are. Each
    /// is as the newest one has it from which its own map reads.
    fn read_mapped_nodes<R: Read + Seek>(&self, src: &mut R) -> Option<MappedNodes> {
        let mut seen = BTreeSet::new();
        let mut nodes = MappedNodes::default();
        let mut todays: Option<BTreeSet<u64>> = None;
        let mut raw = Vec::new();
        for head in &self.superblocks {
            let Some(volumes) =
                self.read_object_map(src, head.object_map, head.transaction, &mut seen)
            else {
                continue;
            };
            let todays = todays.get_or_insert_with(|| head.volume_ids.iter().copied().collect());
            // Of the versions of one, the last goes first.
            for volume in volumes.into_iter().rev() {
                let superblock = self
                    .read_new_object(src, volume.block, &mut seen, &mut raw)
                    .filter(|object| {
                        object.kind == TYPE_VOLUME_SUPERBLOCK
                            && u32_le(object.raw, 32) == Some(VOLUME_MAGIC)
                            && MappedObject::of(volume.block, object) == volume
                    });
                let places = superblock.and_then(|superblock| {
                    let map = u64_le(superblock.raw, 128)?;
                    Some((map, u64_le(superblock.raw, 136)?))
                });
                let Some((map, root)) = places else { continue };
                let Some(held) = self.read_object_map(src, map, head.transaction, &mut seen) else {
                    continue;
                };
                let is_todays = todays.remove(&volume.id);
                nodes.roots.extend(is_todays.then_some(root));
                for node in held {
                    if nodes.known.len() < MAX_ITEMS_IN_MEMORY {
                        nodes.known.insert(node, false);
                        if is_todays {
                            nodes.current.insert(node.id, node);
                        }
                    }
                }
            }
        }
        let is_all = seen.len() < MAX_NODES_VISITED && nodes.known.len() < MAX_ITEMS_IN_MEMORY;
        is_all.then_some(nodes)
    }

    /// Hands `visit` every object in `places`, with the node that it is.
    ///
    /// What does not begin on a block of the container is none of its objects.
    fn for_each_object<R: Read + Seek>(
        &self,
        src: &mut R,
        places: &[ByteRange],
        mut visit: impl FnMut(MappedObject, &Object<'_>),
    ) {
        let start = self.range.start.get();
        for place in places {
            let from = place.start.get().max(start);
            let until = place.end_saturating().min(self.range.end_saturating());
            let len = until.get().saturating_sub(from);
            let skip = place.start.get().abs_diff(start);
            if !skip.is_multiple_of(BLOCK_BYTES) {
                continue;
            }
            for (at, raw) in readable_blocks::<BLOCK_LEN>(src, from, len) {
                if let Some(object) = Object::parse(&raw) {
                    let block = (at - start) / BLOCK_BYTES;
                    visit(MappedObject::of(block, &object), &object);
                }
            }
        }
    }

    /// What the trees of today have. The `folders` they name are added.
    fn read_current_trees<R: Read + Seek>(
        &self,
        src: &mut R,
        nodes: &mut MappedNodes,
        folders: &mut FolderCatalog,
    ) -> CurrentTrees {
        let mut existing = CurrentTrees::default();
        // A number is followed once, so a cycle ends (`A-UNTRUSTED-ONDISK`).
        let roots = mem::take(&mut nodes.roots).into_iter();
        let mut level: BTreeSet<MappedObject> = roots
            .filter_map(|root| nodes.current.remove(&root))
            .collect();
        while !level.is_empty() {
            // Each level of the trees is read in the order of the medium.
            let mut places = Vec::new();
            for node in &level {
                if let Some(place) = self.block_range(node.block, BLOCK_BYTES) {
                    push_coalescing(&mut places, place.start.get(), BLOCK_BYTES);
                }
            }
            let mut next = BTreeSet::new();
            self.for_each_object(src, &places, |node, object| {
                if !level.contains(&node) || !object.is_node_of(TYPE_FILE_TREE) {
                    return;
                }
                if !object.is_leaf_of(TYPE_FILE_TREE) {
                    let children = object.records().filter_map(|(_, child)| u64_le(child, 0));
                    next.extend(children.filter_map(|child| nodes.current.remove(&child)));
                    return;
                }
                folders.add_leaf(object);
                // A file without a name is deleted, and there until nothing has
                // it open.
                let (named, unnamed): (Vec<_>, Vec<_>) =
                    object.inodes().partition(|inode| inode.link_count > 0);
                if existing.files.len() < MAX_ITEMS_IN_MEMORY {
                    let files = named.iter().map(|inode| (inode.number, inode.created));
                    existing.files.extend(files);
                }
                let is_named = |extent: &Extent| {
                    let mut unnamed = unnamed.iter();
                    unnamed.all(|inode| inode.stream != extent.stream)
                };
                let theirs = object.extents().filter(is_named);
                let theirs = theirs.filter_map(|extent| extent.range_in(self));
                existing.in_use.extend(theirs);
                if let Some(place) = self.block_range(node.block, BLOCK_BYTES) {
                    push_coalescing(&mut existing.leaves, place.start.get(), BLOCK_BYTES);
                }
                nodes.known.insert(node, unnamed.is_empty());
            });
            level = next;
        }
        existing.files.sort_unstable();
        existing
    }

    /// The files that former leaves describe and no volume has any more, and those
    /// that one has.
    ///
    /// `objects` are the blocks in which a sweep of the medium found objects.
    pub fn recover_deleted<R: Read + Seek>(&self, src: &mut R, objects: &[ByteRange]) -> Files {
        let Some(mut nodes) = self.read_mapped_nodes(src) else {
            return Files::default();
        };
        let mut folders = FolderCatalog::default();
        let CurrentTrees {
            files,
            mut in_use,
            leaves,
        } = self.read_current_trees(src, &mut nodes, &mut folders);
        if files.len() >= MAX_ITEMS_IN_MEMORY {
            return Files::default();
        }
        let mut former = Vec::new();
        let mut elsewhere = BTreeSet::new();
        self.for_each_object(src, objects, |node, object| {
            if object.is_leaf_of(TYPE_FILE_TREE) && nodes.known.get(&node) != Some(&true) {
                let place = self.block_range(node.block, BLOCK_BYTES);
                if let Some(place) = place.filter(|place| !in_use.overlaps(*place)) {
                    push_coalescing(&mut former, place.start.get(), BLOCK_BYTES);
                }
            } else if object.is_leaf_of(TYPE_OBJECT_MAP)
                && node.id != node.block
                && elsewhere.len() < MAX_ITEMS_IN_MEMORY
            {
                // A map of a container that begins elsewhere: a former one, or
                // one in a file that is the image of a disk.
                let blocks = object.records().filter_map(|(_, value)| {
                    let block = u64_le(value, 8)?.checked_add(node.block)?;
                    block.checked_sub(node.id)
                });
                elsewhere.extend(blocks);
            }
        });

        let mut deleted = FileVersions::default();
        self.for_each_object(src, &former, |node, leaf| {
            let confidence = if nodes.known.contains_key(&node) {
                Confidence::FsMetadata
            } else {
                Confidence::JournalResidue
            };
            if !elsewhere.contains(&node.block) {
                folders.add_leaf(leaf);
                deleted.add_leaf(self, leaf, confidence, |inode| {
                    files.binary_search(&(inode.number, inode.created)).is_err()
                });
            }
        });
        let mut existing = FileVersions::default();
        self.for_each_object(src, &leaves, |_, leaf| {
            existing.add_leaf(self, leaf, Confidence::FsMetadata, |inode| {
                inode.link_count > 0
            });
        });
        // Each object is the last that was written where it lies.
        in_use.extend(objects.iter().copied());
        Files {
            deleted: deleted.into_files(self, &mut folders),
            existing: existing.into_files(self, &mut folders),
            in_use,
        }
    }
}

/// What the trees of today have.
#[derive(Default)]
struct CurrentTrees {
    /// The files, by number and when they were made. Volumes give the same
    /// numbers.
    files: Vec<(u64, u64)>,
    /// The space these take.
    in_use: Spans,
    /// The leaves that describe them.
    leaves: Vec<ByteRange>,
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

impl<'a> Inode<'a> {
    /// Reads a `j_inode_val_t`.
    fn parse(number: u64, raw: &'a [u8]) -> Option<Self> {
        /// The extended fields that have the name and the stream.
        const NAME: u8 = 4;
        const STREAM: u8 = 8;

        let stream = extended_field(raw, STREAM).unwrap_or_default();
        let name = extended_field(raw, NAME)
            .and_then(|name| str::from_utf8(name.strip_suffix(&[0])?).ok());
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
            name: name.filter(|name| !name.is_empty() && !name.contains('\0')),
        })
    }
}

/// The extended field of an inode with this type.
fn extended_field(inode: &[u8], kind: u8) -> Option<&[u8]> {
    const FIELDS_AT: usize = 96;

    let count = usize::from(u16_le(inode, 92)?);
    let mut at = FIELDS_AT + count * 4;
    for entry in (FIELDS_AT..at).step_by(4) {
        let len = usize::from(u16_le(inode, entry + 2)?);
        if *inode.get(entry)? == kind {
            return inode.get(at..at + len);
        }
        at += len.next_multiple_of(8);
    }
    None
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
        // The highest byte has flags: that it is encrypted, or that it was
        // allotted and nothing was written to it.
        let stated = u64_le(value, 0)?;
        let key_of_content = u64_le(value, 16)?;
        Some(Self {
            stream,
            file_offset: u64_le(key, 8)?,
            len: stated << 8 >> 8,
            block: Some(u64_le(value, 8)?).filter(|block| *block != 0),
            is_readable: stated >> 56 == 0 && key_of_content == 0,
        })
    }

    fn range_in(&self, fs: &Apfs) -> Option<ByteRange> {
        fs.block_range(self.block?, self.len)
    }
}

/// What leaves say of the folders of a container, as the last that has it: what
/// each is called and which one it is in, by its number and when it was made.
///
/// A volume gives no number twice, but another has the same ones, and no leaf
/// says of which it is. So a number that two folders have says nothing.
#[derive(Default)]
struct FolderCatalog {
    folders: BTreeMap<(u64, u64), (u64, (String, u64))>,
    paths: PathInterner,
}

impl FolderCatalog {
    /// Adds the folders that `leaf` has.
    fn add_leaf(&mut self, leaf: &Object<'_>) {
        for inode in leaf.inodes().filter(|inode| inode.is_directory) {
            if let Some(name) = inode.name {
                let folder = (inode.number, inode.created);
                let named = (name.to_owned(), inode.parent);
                keep_newest(&mut self.folders, folder, leaf.transaction, named);
            }
        }
    }

    /// The path of the folder that has this number.
    fn path(&mut self, number: u64) -> Option<Arc<str>> {
        let known = &self.folders;
        self.paths.resolve(&number, |&number| {
            if number == ROOT_DIRECTORY {
                return Some(("", number));
            }
            let mut of_number = known.range((number, 0)..=(number, u64::MAX));
            let (_, (_, (name, within))) = of_number.next()?;
            let is_only = of_number.next().is_none();
            is_only.then_some((name.as_str(), *within))
        })
    }
}

/// What leaves say of files.
///
/// A leaf that is changed is written again, so one file is described by several
/// of them. Each file is as the last of them has it that has all of it, or else
/// as the last that has any of it, or as the last one has it.
#[derive(Default)]
struct FileVersions {
    /// By number and when they were made.
    files: BTreeMap<(u64, u64), ((Completeness, u64), FileInFolder)>,
    /// Those whose leaf does not have all of their extents.
    split_files: Vec<SplitFile>,
    /// The extents in a leaf that does not have the file, by stream, where they
    /// begin and the transaction.
    other_extents: BTreeMap<(u64, u64, u64), Extent>,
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
    created: u64,
    transaction: u64,
    stream: u64,
    allocated: u64,
    extents: Vec<Extent>,
    file: FileInFolder,
}

impl FileVersions {
    /// Adds what `leaf` says of the files that are wanted, as `is_wanted` tells by
    /// their inodes.
    fn add_leaf(
        &mut self,
        fs: &Apfs,
        leaf: &Object<'_>,
        confidence: Confidence,
        is_wanted: impl Fn(&Inode<'_>) -> bool,
    ) {
        let transaction = leaf.transaction;
        let mut files: Vec<_> = leaf.inodes().map(|inode| (inode, Vec::new())).collect();
        for extent in leaf.extents() {
            let mut is_theirs = false;
            for (_, extents) in files
                .iter_mut()
                .filter(|(inode, _)| inode.stream == extent.stream)
            {
                extents.push(extent);
                is_theirs = true;
            }
            if !is_theirs && self.other_extents.len() < MAX_DELETED_ITEMS {
                let key = (extent.stream, extent.file_offset, transaction);
                self.other_extents.insert(key, extent);
            }
        }
        for (inode, extents) in files {
            let key = (inode.number, inode.created);
            if inode.size == 0 || !is_wanted(&inode) {
                continue;
            }
            let content = locate_content(fs, inode.size, &extents);
            let is_whole = content.is_complete();
            let file = KnownFile {
                name: inode.name.map(str::to_owned),
                folder: None,
                timestamps: Timestamps {
                    created: unix_nanoseconds(inode.created),
                    modified: unix_nanoseconds(inode.modified),
                    deleted: None,
                },
                size: inode.size,
                extents: content.extents,
                confidence,
                source_object: Some(inode.number),
            };
            let within = inode.parent;
            let placed = FileInFolder {
                file,
                parent: within,
            };
            if is_whole {
                keep_newest(
                    &mut self.files,
                    key,
                    (Completeness::Complete, transaction),
                    placed,
                );
            } else if self.split_files.len() < MAX_DELETED_ITEMS {
                self.split_files.push(SplitFile {
                    created: inode.created,
                    transaction,
                    stream: inode.stream,
                    allocated: inode.allocated,
                    extents,
                    file: placed,
                });
            }
        }
    }

    /// The extents of `file` that other leaves had when its own was written.
    ///
    /// Another volume can have a file of the same number. So they are only
    /// taken when all of the extents come to what the file was allotted.
    fn gather_extents(&self, file: &SplitFile) -> Option<Vec<Extent>> {
        let last = file.extents.last();
        let from = last.map_or(0, |last| last.file_offset.saturating_add(last.len));
        let rest = (file.stream, from, 0)..=(file.stream, u64::MAX, u64::MAX);
        let mut extents = file.extents.clone();
        for (&(_, at, transaction), extent) in
            self.other_extents.range(rest).take(MAX_EXTENTS_PER_FILE)
        {
            if transaction > file.transaction {
                continue;
            }
            // Of several versions of one, the last is the one it had.
            match extents.last_mut().filter(|last| last.file_offset == at) {
                Some(last) => *last = *extent,
                None => extents.push(*extent),
            }
        }
        let allotted = extents
            .iter()
            .fold(0_u64, |sum, extent| sum.saturating_add(extent.len));
        (allotted == file.allocated).then_some(extents)
    }

    /// The files, in the `folders` they are in.
    fn into_files(mut self, fs: &Apfs, folders: &mut FolderCatalog) -> Vec<KnownFile> {
        for mut open in mem::take(&mut self.split_files) {
            let mut is_whole = false;
            let rest = self.gather_extents(&open);
            let file = &mut open.file.file;
            if let Some(extents) = rest {
                let content = locate_content(fs, file.size, &extents);
                is_whole = content.is_complete();
                file.extents = content.extents;
            }
            let held = match file.extents.as_slice() {
                [] => Completeness::Unlocated,
                _ if is_whole => Completeness::Complete,
                _ => Completeness::Partial,
            };
            let key = (file.source_object.unwrap_or(0), open.created);
            keep_newest(&mut self.files, key, (held, open.transaction), open.file);
        }
        let files = self.files.into_values().map(|(_, placed)| KnownFile {
            folder: folders.path(placed.parent),
            ..placed.file
        });
        files.collect()
    }
}

/// The content of a file of `size` bytes with these extents.
fn locate_content(fs: &Apfs, size: u64, extents: &[Extent]) -> ExtentBuilder {
    let mut content = ExtentBuilder::new(size);
    for extent in extents.iter().filter(|extent| extent.is_readable) {
        if let Some(place) = extent.range_in(fs) {
            content.append_at(extent.file_offset, place);
        }
    }
    content
}

/// A time in nanoseconds from the Unix epoch. What was before that is not told.
fn unix_nanoseconds(nanoseconds: u64) -> Option<SystemTime> {
    let since_epoch = i64::try_from(nanoseconds).ok()?;
    unix_time(Duration::from_nanos(since_epoch.unsigned_abs()))
}
