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
    for_each_chunk, keep_newest, read_exact_at, u16_le, u32_le, u64_le, unix_time,
};
use crate::finding::{ByteOffset, ByteRange, Confidence, Spans, Timestamps, push_coalescing};

/// Bytes of a block. The format allows larger ones, but a container only has
/// them when somebody asked `newfs_apfs` for it.
const BLOCK: usize = 4096;
pub(super) const BLOCK_BYTES: u64 = BLOCK as u64;

/// What an object is: a superblock of the container, the root or another node
/// of a tree, a map, or the superblock of a volume.
const CONTAINER: u32 = 0x1;
const ROOT: u32 = 0x2;
const NODE: u32 = 0x3;
const MAP: u32 = 0xB;
const VOLUME: u32 = 0xD;

/// What a tree of files holds. A map is a tree as well, of [`MAP`].
const FILES: u32 = 0xE;

/// Magic of the two superblocks: `NXSB` and `APSB`.
const CONTAINER_MAGIC: u32 = 0x4253_584E;
const VOLUME_MAGIC: u32 = 0x4253_5041;

/// Most blocks of the ring that superblocks are written to. The ring of a disk
/// of 500 GB has 280.
const MAX_RING: u32 = 1 << 14;

/// Most volumes in a container.
const MAX_VOLUMES: usize = 100;

/// Most places that are held of where a container could begin. The objects of
/// one all name the same.
const MAX_STARTS: usize = 1 << 16;

/// Kinds of record in a tree of files.
const INODE: u64 = 3;
const EXTENT: u64 = 8;

/// What the mode of an inode says of a folder, and the bits that say it.
const MODE_FORMAT: u16 = 0xF000;
const MODE_FOLDER: u16 = 0x4000;

/// The number of the uppermost folder of every volume.
const ROOT_FOLDER: u64 = 2;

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
    SuperBlock::parse(raw).is_some()
}

/// A block whose header and checksum are those of an object.
struct Object<'a> {
    raw: &'a [u8],
    /// Its number. That of an object that never moves is its block.
    number: u64,
    /// The transaction that wrote it.
    transaction: u64,
    /// What it is, and what the tree holds that it is a node of.
    kind: u32,
    content: u32,
    /// Whether it never moves, so that its number is its block.
    is_fixed: bool,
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

        let raw = raw.get(..BLOCK)?;
        let (kind, content) = (u32_le(raw, 24)?, u32_le(raw, 28)?);
        if (kind | content) & UNUSED != 0 || kind & KIND == 0 {
            return None;
        }
        if u64_le(raw, 0)? != fletcher64(&raw[8..]) {
            return None;
        }
        Some(Self {
            raw,
            number: u64_le(raw, 8)?,
            transaction: u64_le(raw, 16)?,
            kind: kind & KIND,
            content,
            is_fixed: kind >> 30 == 1,
        })
    }

    /// Whether it is a leaf of a tree that holds `content`.
    fn is_leaf_of(&self, content: u32) -> bool {
        self.is_node_of(content) && self.flags() & 2 != 0
    }

    fn is_node_of(&self, content: u32) -> bool {
        matches!(self.kind, ROOT | NODE) && self.content == content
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
        let end = BLOCK - if self.flags() & 1 != 0 { ROOT_BYTES } else { 0 };
        // The table of a tree whose records all have one size leaves that out.
        let is_fixed = self.flags() & 4 != 0;
        let entry_bytes = if is_fixed { 4 } else { 8 };
        let table = HEADER_BYTES + field(40).unwrap_or(0);
        let keys = table + field(42).unwrap_or(0);
        let stated = u32_le(raw, 36).map_or(0, |count| count as usize);
        (0..stated.min(BLOCK / entry_bytes)).filter_map(move |index| {
            let at = table + index * entry_bytes;
            // Keys are counted from their first one on, and values back from
            // the end of the last.
            let (key_len, value_at, value_len) = if is_fixed {
                (BLOCK, field(at + 2)?, BLOCK)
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
    fn records_of(&self, kind: u64) -> impl Iterator<Item = (u64, &'a [u8], &'a [u8])> + use<'a> {
        self.records().filter_map(move |(key, value)| {
            let number = u64_le(key, 0)?;
            (number >> 60 == kind).then_some((number << 4 >> 4, key, value))
        })
    }

    fn inodes(&self) -> impl Iterator<Item = Inode<'a>> + use<'a> {
        self.records_of(INODE)
            .filter_map(|(number, _, value)| Inode::read(number, value))
    }

    fn extents(&self) -> impl Iterator<Item = Extent> + use<'a> {
        self.records_of(EXTENT)
            .filter_map(|(stream, key, value)| Extent::read(stream, key, value))
    }
}

/// What a superblock says of its container.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SuperBlock {
    /// The transaction that wrote it. That of the last is the container of
    /// today.
    transaction: u64,
    /// The identity of the container, and the blocks it has.
    identity: [u8; 16],
    blocks: u64,
    /// The ring that superblocks are written to in turn: its first block, and
    /// how many it has.
    ring: u64,
    ring_blocks: u32,
    /// Which block of the ring it was written to. The first block of the
    /// container has a copy of the last one.
    place: u64,
    /// The block of the map that has the volumes, and their numbers.
    map: u64,
    volumes: Vec<u64>,
}

impl SuperBlock {
    fn parse(raw: &[u8]) -> Option<Self> {
        let object = Object::parse(raw)?;
        let raw = object.raw;
        let (ring_blocks, ring) = (u32_le(raw, 104)?, u64_le(raw, 112)?);
        // A ring in pieces has the highest bit of its length set.
        if object.kind != CONTAINER
            || u32_le(raw, 32)? != CONTAINER_MAGIC
            || u32_le(raw, 36)? as usize != BLOCK
            || !(1..=MAX_RING).contains(&ring_blocks)
        {
            return None;
        }
        // The checkpoint of a superblock ends with it.
        let (first, count) = (u32_le(raw, 136)?, u32_le(raw, 140)?);
        let last = (u64::from(first) + u64::from(count)).checked_sub(1)?;
        let volumes = (0..MAX_VOLUMES).filter_map(|index| u64_le(raw, 184 + index * 8));
        Some(Self {
            transaction: object.transaction,
            identity: array(raw, 72)?,
            blocks: u64_le(raw, 40)?,
            ring,
            ring_blocks,
            place: ring.checked_add(last % u64::from(ring_blocks))?,
            map: u64_le(raw, 160)?,
            volumes: volumes.filter(|number| *number != 0).collect(),
        })
    }

    /// Every superblock of its container, if that begins at `start`.
    fn all<R: Read + Seek>(&self, src: &mut R, start: u64) -> Vec<Self> {
        let mut found = Vec::new();
        let is_same = |other: &Self| other.identity == self.identity;
        let ring = start.saturating_add(self.ring.saturating_mul(BLOCK_BYTES));
        let ring_bytes = u64::from(self.ring_blocks) * BLOCK_BYTES;
        for_each_chunk(src, &[ring], ring_bytes, BLOCK, |skip, piece| {
            let first = self.ring.saturating_add(skip / BLOCK_BYTES);
            for (block, raw) in (first..).zip(piece.as_chunks::<BLOCK>().0) {
                let other = Self::parse(raw).filter(|other| other.place == block);
                found.extend(other.filter(is_same));
            }
            true
        });
        let mut raw = Vec::new();
        if read_exact_at(src, start, BLOCK, &mut raw) {
            found.extend(Self::parse(&raw).filter(is_same));
        }
        found
    }
}

/// A node as a map has it: the block it is in, and the number and transaction
/// that it states there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Node {
    block: u64,
    number: u64,
    transaction: u64,
}

impl Node {
    const fn of(block: u64, object: &Object<'_>) -> Self {
        Self {
            block,
            number: object.number,
            transaction: object.transaction,
        }
    }
}

/// The nodes that the maps of a container have.
#[derive(Default)]
struct Nodes {
    /// All of them, and of each whether it is a leaf of today whose files all
    /// exist.
    known: BTreeMap<Node, bool>,
    /// What each number leads to today, and the numbers of the roots.
    todays: BTreeMap<u64, Node>,
    roots: Vec<u64>,
}

/// An APFS container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Apfs {
    range: ByteRange,
    /// The superblocks that are left, the newest first. Without any, all of its
    /// files are deleted.
    heads: Vec<SuperBlock>,
}

impl Apfs {
    /// Reads the superblocks of the container that the one at `anchor` belongs
    /// to.
    ///
    /// The copy in the first block states the place of the one it was made
    /// from, as that one does itself. So either is taken to be the first, and
    /// the container begins where more of the others are in their place.
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let mut raw = Vec::new();
        if !read_exact_at(src, anchor.get(), BLOCK, &mut raw) {
            return None;
        }
        let head = SuperBlock::parse(&raw)?;
        let before = head.place.saturating_mul(BLOCK_BYTES);
        let starts = [Some(anchor.get()), anchor.get().checked_sub(before)];
        let readings = starts.into_iter().flatten().map(|start| {
            let heads = head.all(src, start);
            (start, heads)
        });
        let (start, mut heads) = readings.max_by_key(|(_, heads)| heads.len())?;
        heads.sort_by_key(|head| Reverse(head.transaction));
        let bytes = heads.first()?.blocks.saturating_mul(BLOCK_BYTES);
        Some(Self {
            range: ByteRange::new(ByteOffset::new(start), bytes),
            heads,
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
            let from = place.start.get();
            for_each_chunk(src, &[from], place.len, BLOCK, |skip, piece| {
                for (at, raw) in (from + skip..)
                    .step_by(BLOCK)
                    .zip(piece.as_chunks::<BLOCK>().0)
                {
                    let object = Object::parse(raw).filter(|object| object.is_fixed);
                    let before = object.and_then(|object| object.number.checked_mul(BLOCK_BYTES));
                    let Some(start) = before.and_then(|before| at.checked_sub(before)) else {
                        continue;
                    };
                    stated += 1;
                    if starts.len() < MAX_STARTS || starts.contains_key(&start) {
                        *starts.entry(start).or_insert(0_u64) += 1;
                    }
                }
                true
            });
        }
        let (start, agreed) = starts.into_iter().max_by_key(|(_, agreed)| *agreed)?;
        let is_there = agreed * 2 > stated && !others.contains(start);
        let bytes = others.next_covered(start) - start;
        is_there.then(|| Self {
            range: ByteRange::new(ByteOffset::new(start), bytes),
            heads: Vec::new(),
        })
    }

    /// The bytes it covers, and the unit it allocates in.
    #[must_use]
    pub fn volume(&self) -> Volume {
        let ByteRange { start, len } = self.range;
        Volume::residual(FsKind::Apfs, start, len, BLOCK_BYTES)
    }

    /// Where `len` bytes from `block` on lie, when the container has them.
    fn place(&self, block: u64, len: u64) -> Option<ByteRange> {
        let skip = block.checked_mul(BLOCK_BYTES)?;
        let place = ByteRange::new(self.range.start.checked_add(skip)?, len);
        self.range.contains(place).then_some(place)
    }

    /// Reads the object in `block` into `raw`, unless it was read before.
    ///
    /// `seen` has the blocks read, over every map that shares them. So a cycle
    /// ends (`A-UNTRUSTED-ONDISK`).
    fn load<'a, R: Read + Seek>(
        &self,
        src: &mut R,
        block: u64,
        seen: &mut BTreeSet<u64>,
        raw: &'a mut Vec<u8>,
    ) -> Option<Object<'a>> {
        let place = self.place(block, BLOCK_BYTES)?;
        let is_new = seen.len() < MAX_NODES_VISITED && seen.insert(block);
        if !is_new || !read_exact_at(src, place.start.get(), BLOCK, raw) {
            return None;
        }
        Object::parse(raw)
    }

    /// Every node that the map in `block` has for `transaction`, by number. Of
    /// those with one number, all but the last are there for snapshots.
    ///
    /// `None` when that is no map, and when it was read before.
    fn map<R: Read + Seek>(
        &self,
        src: &mut R,
        block: u64,
        transaction: u64,
        seen: &mut BTreeSet<u64>,
    ) -> Option<Vec<Node>> {
        // A map and its nodes never move, and what a later transaction wrote to
        // the place is another one.
        let is_meant = |object: &Object<'_>, block| {
            object.number == block && object.transaction <= transaction
        };
        let mut raw = Vec::new();
        let map = self
            .load(src, block, seen, &mut raw)
            .filter(|map| map.kind == MAP && is_meant(map, block))?;
        let mut waiting = vec![u64_le(map.raw, 48)?];
        let mut nodes = Vec::new();
        let mut is_there = false;
        while let Some(block) = waiting.pop() {
            let node = self
                .load(src, block, seen, &mut raw)
                .filter(|node| node.is_node_of(MAP) && is_meant(node, block));
            let Some(node) = node else { continue };
            is_there = true;
            let is_leaf = node.is_leaf_of(MAP);
            for (key, value) in node.records() {
                if !is_leaf {
                    waiting.extend(u64_le(value, 0));
                } else if nodes.len() < MAX_ITEMS_IN_MEMORY
                    && let (Some(number), Some(transaction)) = (u64_le(key, 0), u64_le(key, 8))
                    && let Some(block) = u64_le(value, 8)
                {
                    nodes.push(Node {
                        block,
                        number,
                        transaction,
                    });
                }
            }
            waiting.truncate(MAX_NODES_QUEUED);
        }
        nodes.sort_unstable_by_key(|node| (node.number, node.transaction));
        is_there.then_some(nodes)
    }

    /// The nodes that the superblocks lead to. `None` when they are more than
    /// are held.
    ///
    /// The newest superblock whose map reads says which volumes there are. Each
    /// is as the newest one has it from which its own map reads.
    fn nodes<R: Read + Seek>(&self, src: &mut R) -> Option<Nodes> {
        let mut seen = BTreeSet::new();
        let mut nodes = Nodes::default();
        let mut todays: Option<BTreeSet<u64>> = None;
        let mut raw = Vec::new();
        for head in &self.heads {
            let Some(volumes) = self.map(src, head.map, head.transaction, &mut seen) else {
                continue;
            };
            let todays = todays.get_or_insert_with(|| head.volumes.iter().copied().collect());
            // Of the versions of one, the last goes first.
            for volume in volumes.into_iter().rev() {
                let superblock =
                    self.load(src, volume.block, &mut seen, &mut raw)
                        .filter(|object| {
                            object.kind == VOLUME
                                && u32_le(object.raw, 32) == Some(VOLUME_MAGIC)
                                && Node::of(volume.block, object) == volume
                        });
                let places = superblock.and_then(|superblock| {
                    let map = u64_le(superblock.raw, 128)?;
                    Some((map, u64_le(superblock.raw, 136)?))
                });
                let Some((map, root)) = places else { continue };
                let Some(held) = self.map(src, map, head.transaction, &mut seen) else {
                    continue;
                };
                let is_todays = todays.remove(&volume.number);
                nodes.roots.extend(is_todays.then_some(root));
                for node in held {
                    if nodes.known.len() < MAX_ITEMS_IN_MEMORY {
                        nodes.known.insert(node, false);
                        if is_todays {
                            nodes.todays.insert(node.number, node);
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
    fn read<R: Read + Seek>(
        &self,
        src: &mut R,
        places: &[ByteRange],
        mut visit: impl FnMut(Node, &Object<'_>),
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
            for_each_chunk(src, &[from], len, BLOCK, |at, piece| {
                let first = (from - start + at) / BLOCK_BYTES;
                for (block, raw) in (first..).zip(piece.as_chunks::<BLOCK>().0) {
                    if let Some(object) = Object::parse(raw) {
                        visit(Node::of(block, &object), &object);
                    }
                }
                true
            });
        }
    }

    /// What the trees of today have. The `folders` they name are added.
    fn existing<R: Read + Seek>(
        &self,
        src: &mut R,
        nodes: &mut Nodes,
        folders: &mut Folders,
    ) -> Existing {
        let mut existing = Existing::default();
        // A number is followed once, so a cycle ends (`A-UNTRUSTED-ONDISK`).
        let roots = mem::take(&mut nodes.roots).into_iter();
        let mut level: BTreeSet<Node> = roots
            .filter_map(|root| nodes.todays.remove(&root))
            .collect();
        while !level.is_empty() {
            // Each level of the trees is read in the order of the medium.
            let mut places = Vec::new();
            for node in &level {
                if let Some(place) = self.place(node.block, BLOCK_BYTES) {
                    push_coalescing(&mut places, place.start.get(), BLOCK_BYTES);
                }
            }
            let mut next = BTreeSet::new();
            self.read(src, &places, |node, object| {
                if !level.contains(&node) || !object.is_node_of(FILES) {
                    return;
                }
                if !object.is_leaf_of(FILES) {
                    let children = object.records().filter_map(|(_, child)| u64_le(child, 0));
                    next.extend(children.filter_map(|child| nodes.todays.remove(&child)));
                    return;
                }
                folders.add(object);
                // A file without a name is deleted, and there until nothing has
                // it open.
                let (named, unnamed): (Vec<_>, Vec<_>) =
                    object.inodes().partition(|inode| inode.links > 0);
                if existing.files.len() < MAX_ITEMS_IN_MEMORY {
                    let files = named.iter().map(|inode| (inode.number, inode.made));
                    existing.files.extend(files);
                }
                let is_named = |extent: &Extent| {
                    let mut unnamed = unnamed.iter();
                    unnamed.all(|inode| inode.stream != extent.stream)
                };
                let theirs = object.extents().filter(is_named);
                let theirs = theirs.filter_map(|extent| extent.place(self));
                existing.in_use.extend(theirs);
                if let Some(place) = self.place(node.block, BLOCK_BYTES) {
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
        let Some(mut nodes) = self.nodes(src) else {
            return Files::default();
        };
        let mut folders = Folders::default();
        let Existing {
            files,
            mut in_use,
            leaves,
        } = self.existing(src, &mut nodes, &mut folders);
        if files.len() >= MAX_ITEMS_IN_MEMORY {
            return Files::default();
        }
        let mut former = Vec::new();
        let mut elsewhere = BTreeSet::new();
        self.read(src, objects, |node, object| {
            if object.is_leaf_of(FILES) && nodes.known.get(&node) != Some(&true) {
                let place = self.place(node.block, BLOCK_BYTES);
                if let Some(place) = place.filter(|place| !in_use.overlaps(*place)) {
                    push_coalescing(&mut former, place.start.get(), BLOCK_BYTES);
                }
            } else if object.is_leaf_of(MAP)
                && node.number != node.block
                && elsewhere.len() < MAX_ITEMS_IN_MEMORY
            {
                // A map of a container that begins elsewhere: a former one, or
                // one in a file that is the image of a disk.
                let blocks = object.records().filter_map(|(_, value)| {
                    let block = u64_le(value, 8)?.checked_add(node.block)?;
                    block.checked_sub(node.number)
                });
                elsewhere.extend(blocks);
            }
        });

        let mut deleted = Described::default();
        self.read(src, &former, |node, leaf| {
            let confidence = if nodes.known.contains_key(&node) {
                Confidence::FsMetadata
            } else {
                Confidence::JournalResidue
            };
            if !elsewhere.contains(&node.block) {
                folders.add(leaf);
                deleted.add(self, leaf, confidence, |inode| {
                    files.binary_search(&(inode.number, inode.made)).is_err()
                });
            }
        });
        let mut existing = Described::default();
        self.read(src, &leaves, |_, leaf| {
            existing.add(self, leaf, Confidence::FsMetadata, |inode| inode.links > 0);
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
struct Existing {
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
    within: u64,
    is_folder: bool,
    /// When it was made, in nanoseconds.
    made: u64,
    modified: u64,
    /// How many names it has.
    links: u32,
    /// The number that its extents are listed under. Copies of a file can share
    /// them.
    stream: u64,
    /// Bytes of its content, and of the blocks it was allotted.
    size: u64,
    allotted: u64,
    name: Option<&'a str>,
}

impl<'a> Inode<'a> {
    /// Reads a `j_inode_val_t`.
    fn read(number: u64, raw: &'a [u8]) -> Option<Self> {
        /// The extended fields that have the name and the stream.
        const NAME: u8 = 4;
        const STREAM: u8 = 8;

        let stream = field(raw, STREAM).unwrap_or_default();
        let name = field(raw, NAME).and_then(|name| str::from_utf8(name.strip_suffix(&[0])?).ok());
        Some(Self {
            number,
            within: u64_le(raw, 0)?,
            is_folder: u16_le(raw, 80)? & MODE_FORMAT == MODE_FOLDER,
            made: u64_le(raw, 16)?,
            modified: u64_le(raw, 24)?,
            links: u32_le(raw, 56)?,
            stream: u64_le(raw, 8)?,
            size: u64_le(stream, 0).unwrap_or(0),
            allotted: u64_le(stream, 8).unwrap_or(0),
            name: name.filter(|name| !name.is_empty() && !name.contains('\0')),
        })
    }
}

/// The extended field of an inode with this type.
fn field(inode: &[u8], kind: u8) -> Option<&[u8]> {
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
    at: u64,
    len: u64,
    /// Its first block. A hole has none.
    block: Option<u64>,
    /// Whether the medium has the bytes as they are in the file.
    is_plain: bool,
}

impl Extent {
    /// Reads the key and the value of a `j_file_extent`.
    fn read(stream: u64, key: &[u8], value: &[u8]) -> Option<Self> {
        // The highest byte has flags: that it is encrypted, or that it was
        // allotted and nothing was written to it.
        let stated = u64_le(value, 0)?;
        let key_of_content = u64_le(value, 16)?;
        Some(Self {
            stream,
            at: u64_le(key, 8)?,
            len: stated << 8 >> 8,
            block: Some(u64_le(value, 8)?).filter(|block| *block != 0),
            is_plain: stated >> 56 == 0 && key_of_content == 0,
        })
    }

    fn place(&self, fs: &Apfs) -> Option<ByteRange> {
        fs.place(self.block?, self.len)
    }
}

/// What leaves say of the folders of a container, as the last that has it: what
/// each is called and which one it is in, by its number and when it was made.
///
/// A volume gives no number twice, but another has the same ones, and no leaf
/// says of which it is. So a number that two folders have says nothing.
#[derive(Default)]
struct Folders {
    known: BTreeMap<(u64, u64), (u64, (String, u64))>,
    paths: PathInterner,
}

impl Folders {
    /// Adds the folders that `leaf` has.
    fn add(&mut self, leaf: &Object<'_>) {
        for inode in leaf.inodes().filter(|inode| inode.is_folder) {
            if let Some(name) = inode.name {
                let folder = (inode.number, inode.made);
                let named = (name.to_owned(), inode.within);
                keep_newest(&mut self.known, folder, leaf.transaction, named);
            }
        }
    }

    /// The path of the folder that has this number.
    fn path(&mut self, number: u64) -> Option<Arc<str>> {
        let known = &self.known;
        self.paths.resolve(&number, |&number| {
            if number == ROOT_FOLDER {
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
struct Described {
    /// By number and when they were made.
    files: BTreeMap<(u64, u64), ((Held, u64), Placed)>,
    /// Those whose leaf does not have all of their extents.
    open: Vec<Open>,
    /// The extents in a leaf that does not have the file, by stream, where they
    /// begin and the transaction.
    extents: BTreeMap<(u64, u64, u64), Extent>,
}

/// How much is known of where the content of a file lies.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Held {
    Nowhere,
    Partly,
    Wholly,
}

/// A file, and the number of the folder it is in.
struct Placed {
    file: KnownFile,
    within: u64,
}

/// One as a leaf has it that goes on in another.
struct Open {
    made: u64,
    transaction: u64,
    stream: u64,
    allotted: u64,
    extents: Vec<Extent>,
    placed: Placed,
}

impl Described {
    /// Adds what `leaf` says of the files that are wanted, as `is_wanted` tells by
    /// their inodes.
    fn add(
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
            if !is_theirs && self.extents.len() < MAX_DELETED_ITEMS {
                let key = (extent.stream, extent.at, transaction);
                self.extents.insert(key, extent);
            }
        }
        for (inode, extents) in files {
            let key = (inode.number, inode.made);
            if inode.size == 0 || !is_wanted(&inode) {
                continue;
            }
            let content = content(fs, inode.size, &extents);
            let is_whole = content.is_complete();
            let file = KnownFile {
                name: inode.name.map(str::to_owned),
                folder: None,
                timestamps: Timestamps {
                    created: time(inode.made),
                    modified: time(inode.modified),
                    deleted: None,
                },
                size: inode.size,
                extents: content.extents,
                confidence,
                source_object: Some(inode.number),
            };
            let within = inode.within;
            let placed = Placed { file, within };
            if is_whole {
                keep_newest(&mut self.files, key, (Held::Wholly, transaction), placed);
            } else if self.open.len() < MAX_DELETED_ITEMS {
                self.open.push(Open {
                    made: inode.made,
                    transaction,
                    stream: inode.stream,
                    allotted: inode.allotted,
                    extents,
                    placed,
                });
            }
        }
    }

    /// The extents of `file` that other leaves had when its own was written.
    ///
    /// Another volume can have a file of the same number. So they are only
    /// taken when all of the extents come to what the file was allotted.
    fn rest(&self, file: &Open) -> Option<Vec<Extent>> {
        let last = file.extents.last();
        let from = last.map_or(0, |last| last.at.saturating_add(last.len));
        let rest = (file.stream, from, 0)..=(file.stream, u64::MAX, u64::MAX);
        let mut extents = file.extents.clone();
        for (&(_, at, transaction), extent) in self.extents.range(rest).take(MAX_EXTENTS_PER_FILE) {
            if transaction > file.transaction {
                continue;
            }
            // Of several versions of one, the last is the one it had.
            match extents.last_mut().filter(|last| last.at == at) {
                Some(last) => *last = *extent,
                None => extents.push(*extent),
            }
        }
        let allotted = extents
            .iter()
            .fold(0_u64, |sum, extent| sum.saturating_add(extent.len));
        (allotted == file.allotted).then_some(extents)
    }

    /// The files, in the `folders` they are in.
    fn into_files(mut self, fs: &Apfs, folders: &mut Folders) -> Vec<KnownFile> {
        for mut open in mem::take(&mut self.open) {
            let mut is_whole = false;
            let rest = self.rest(&open);
            let file = &mut open.placed.file;
            if let Some(extents) = rest {
                let content = content(fs, file.size, &extents);
                is_whole = content.is_complete();
                file.extents = content.extents;
            }
            let held = match file.extents.as_slice() {
                [] => Held::Nowhere,
                _ if is_whole => Held::Wholly,
                _ => Held::Partly,
            };
            let key = (file.source_object.unwrap_or(0), open.made);
            keep_newest(&mut self.files, key, (held, open.transaction), open.placed);
        }
        let files = self.files.into_values().map(|(_, placed)| KnownFile {
            folder: folders.path(placed.within),
            ..placed.file
        });
        files.collect()
    }
}

/// The content of a file of `size` bytes with these extents.
fn content(fs: &Apfs, size: u64, extents: &[Extent]) -> ExtentBuilder {
    let mut content = ExtentBuilder::new(size);
    for extent in extents.iter().filter(|extent| extent.is_plain) {
        if let Some(place) = extent.place(fs) {
            content.push(extent.at, place);
        }
    }
    content
}

/// A time in nanoseconds from the Unix epoch. What was before that is not told.
fn time(nanoseconds: u64) -> Option<SystemTime> {
    let since_epoch = i64::try_from(nanoseconds).ok()?;
    unix_time(Duration::from_nanos(since_epoch.unsigned_abs()))
}
