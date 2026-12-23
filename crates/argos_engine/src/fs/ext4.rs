//! ext4: deleted files, from the journal.
//!
//! Deleting a file on ext4 clears the extent tree in its inode and its name in
//! the directory, so neither says anything any more. The journal keeps older
//! copies of the blocks both are in, and those do.
//!
//! ext2 has no journal, and what ext3 lists in block maps instead of extents is
//! not read, so nothing of either comes back this way.
//!
//! Layout from the ext4 disk layout documentation of the Linux kernel, which
//! describes the journal (jbd2) as well.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::ops::{Bound, Range};
use std::time::{Duration, SystemTime};

use super::{
    DeletedFile, Files, FsKind, Pieces, Volume, each_once, read_at, u16_le, u32_be, u32_le,
    unix_time,
};
use crate::finding::{ByteOffset, ByteRange, Confidence, Spans, Timestamps};

/// Superblock magic, at offset 56 within the superblock. Source: ext4 layout.
const SUPERBLOCK_MAGIC: u16 = 0xEF53;

/// Where the first superblock lies in a volume. The bytes before it are for
/// boot code.
const SUPERBLOCK_OFFSET: u64 = 1024;

/// What a superblock says of its volume (`s_feature_incompat`): that it counts
/// blocks with 64 bits.
const INCOMPAT_64BIT: u32 = 0x80;

/// Size of the superblock structure in bytes.
const SUPERBLOCK_BYTES: usize = 1024;

/// What a descriptor says of its group (`bg_flags`): that nobody has written its
/// block bitmap yet, because all it could mark is the group's own tables.
const GROUP_BLOCK_UNINIT: u16 = 0x2;

/// Inode of the root directory.
const ROOT_INODE: u32 = 2;

/// The bits of `i_mode` that say what an inode is, and what they are for a
/// directory and for a file.
const MODE_FORMAT: u16 = 0xF000;
const MODE_DIRECTORY: u16 = 0x4000;
const MODE_FILE: u16 = 0x8000;

/// Extent tree node header magic. Source: ext4 `ext4_extent_header`.
const EXTENT_MAGIC: u16 = 0xF30A;

/// Deepest extent tree the format allows.
const MAX_EXTENT_DEPTH: u16 = 5;

/// Bytes of one entry of an extent tree, and of the header before the first.
const EXTENT_ENTRY_BYTES: usize = 12;

/// Longest extent that holds content, in blocks. A larger length marks space
/// allotted and never written (`EXT_INIT_MAX_LEN`).
const MAX_EXTENT_BLOCKS: u16 = 32_768;

/// What the blocks of the journal's own begin with, as the copies in it never
/// do. Their type follows, and the number of their transaction, big-endian as
/// everything in a journal (`journal_header_t`).
const JBD2_MAGIC: u32 = 0xC03B_3998;
const JBD2_HEADER_BYTES: usize = 12;

/// Types of those blocks: the list of the copies that follow, and the two
/// versions of the superblock.
const JBD2_DESCRIPTOR: u32 = 1;
const JBD2_SUPERBLOCK_V1: u32 = 3;
const JBD2_SUPERBLOCK_V2: u32 = 4;

/// What a journal says of itself (`s_feature_incompat`): that it numbers blocks
/// with 64 bits, and which checksums are in its tags.
const JBD2_64BIT: u32 = 0x2;
const JBD2_CSUM_V2: u32 = 0x8;
const JBD2_CSUM_V3: u32 = 0x10;

/// Flags of a tag: the identity of the journal does not follow it, and it is
/// the last of its block.
const JBD2_FLAG_SAME_UUID: u32 = 2;
const JBD2_FLAG_LAST_TAG: u32 = 8;

/// Most blocks of a journal walked. `mke2fs` makes none of more than a quarter
/// of this unless told to (`A-UNTRUSTED-ONDISK`).
const MAX_JOURNAL_BLOCKS: usize = 1 << 20;

/// Most block groups walked, which is 128 TiB in blocks of 4 KiB. A crafted
/// superblock could claim any number (`A-UNTRUSTED-ONDISK`).
const MAX_GROUPS: u64 = 1 << 20;

/// Most extent entries read outside the inodes of one volume.
///
/// The copies of an inode share the blocks of its tree, so these are read for
/// every copy. One budget for all keeps a few crafted blocks from standing for
/// any amount of work. It is room for twelve thousand files of 340 extents, the
/// most a block of 4 KiB holds.
const MAX_TREE_ENTRIES: usize = 1 << 22;

/// An ext volume, as one of its superblocks describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ext4 {
    /// Where the volume begins on the medium.
    volume_offset: ByteOffset,
    block_bytes: u64,
    block_count: u64,
    blocks_per_group: u32,
    inodes_per_group: u32,
    inode_bytes: u16,
    /// First block of the descriptors of the groups, and the bytes of each.
    descriptors: u64,
    descriptor_bytes: u16,
    /// Number of the journal's inode, and what the superblock repeats of it,
    /// laid out as an inode.
    journal_inode: u32,
    journal_copy: [u8; 128],
}

impl Ext4 {
    /// The volume that `raw`, as a superblock that lies at `at`, belongs to.
    ///
    /// Its magic number has sixteen bits, and a terabyte holds those
    /// everywhere. So the fields have to agree with each other as `mke2fs`
    /// writes them: the first data block follows from the block size, one block
    /// holds the bitmaps of a group, its inode table fits into it, and the
    /// inodes are those of one group times the groups.
    ///
    /// Several groups keep a copy, which says of which group it is, and so
    /// where the volume begins. The descriptors of all groups are behind each.
    #[must_use]
    pub fn from_superblock(raw: &[u8], at: ByteOffset) -> Option<Self> {
        if u16_le(raw, 56)? != SUPERBLOCK_MAGIC {
            return None;
        }
        let log_block_bytes = u32_le(raw, 24).filter(|&log| log <= 6)?;
        let block_bytes = 1024_u64 << log_block_bytes;
        // The boot code before the first superblock takes a block of its own
        // only when blocks are that small.
        let first_block = u64::from(block_bytes == SUPERBLOCK_OFFSET);
        if u64::from(u32_le(raw, 20)?) != first_block {
            return None;
        }

        // One block holds the bitmap of a group's blocks, and one that of its
        // inodes.
        let blocks_per_group = u32_le(raw, 32)?;
        let inodes_per_group = u32_le(raw, 40)?;
        let one_bitmap = 1..=block_bytes * 8;
        if ![blocks_per_group, inodes_per_group]
            .map(u64::from)
            .iter()
            .all(|count| one_bitmap.contains(count))
        {
            return None;
        }
        // Before ext4 the size of an inode was 128, and the field could be zero.
        let inode_bytes = u16_le(raw, 88)?.max(128);
        let table_bytes = u64::from(inodes_per_group) * u64::from(inode_bytes);
        if inode_bytes > 4096
            || !inode_bytes.is_power_of_two()
            || table_bytes > u64::from(blocks_per_group) * block_bytes
        {
            return None;
        }

        // Without the feature, the fields for it may hold anything.
        let (count_high, descriptor_bytes) = if u32_le(raw, 96)? & INCOMPAT_64BIT != 0 {
            let bytes = u16_le(raw, 254).filter(|bytes| (64..=1024).contains(bytes))?;
            (u32_le(raw, 336)?, bytes)
        } else {
            (0, 32)
        };
        let block_count = u64::from(u32_le(raw, 4)?) | (u64::from(count_high) << 32);
        block_count.checked_mul(block_bytes)?;

        let group = u64::from(u16_le(raw, 90)?);
        let group_block = group * u64::from(blocks_per_group) + first_block;
        let from_start = if group == 0 {
            SUPERBLOCK_OFFSET
        } else {
            group_block * block_bytes
        };

        let mut journal_copy = [0; 128];
        journal_copy[40..100].copy_from_slice(raw.get(268..328)?);
        journal_copy[108..112].copy_from_slice(raw.get(328..332)?);
        journal_copy[4..8].copy_from_slice(raw.get(332..336)?);

        let volume = Self {
            volume_offset: ByteOffset::new(at.get().checked_sub(from_start)?),
            block_bytes,
            block_count,
            blocks_per_group,
            inodes_per_group,
            inode_bytes,
            descriptors: group_block + 1,
            descriptor_bytes,
            journal_inode: u32_le(raw, 224).filter(|&inode| inode != 0).unwrap_or(8),
            journal_copy,
        };
        let inodes = volume.groups().checked_mul(inodes_per_group.into())?;
        (inodes > 0 && inodes == u64::from(u32_le(raw, 0)?)).then_some(volume)
    }

    /// The volume the superblock at `anchor` belongs to, or nothing.
    ///
    /// That its fields agree does not mean that the volume is there. What
    /// settles it is its root directory or its journal, where they should be
    /// (`A-CONFIDENCE-HONEST`). A later format may have written over the first.
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let mut raw = Vec::new();
        if !read_at(src, anchor.get(), SUPERBLOCK_BYTES, &mut raw) {
            return None;
        }
        let volume = Self::from_superblock(&raw, anchor)?;
        let mut budget = MAX_TREE_ENTRIES;
        let is_there =
            volume.has_root_directory(src) || volume.journal_blocks(src, &mut budget).is_some();
        is_there.then_some(volume)
    }

    /// The bytes it covers, and the unit it allocates in.
    #[must_use]
    pub fn volume(&self) -> Volume {
        let bytes = self.block_count * self.block_bytes;
        Volume::residual(FsKind::Ext4, self.volume_offset, bytes, self.block_bytes)
    }

    /// The block that group 0 begins with. In blocks of 1 KiB, the boot code has
    /// the one before.
    fn first_block(&self) -> u64 {
        u64::from(self.block_bytes == SUPERBLOCK_OFFSET)
    }

    /// How many groups the volume has. The last may be a short one.
    fn groups(&self) -> u64 {
        let blocks = self.block_count.saturating_sub(self.first_block());
        blocks.div_ceil(u64::from(self.blocks_per_group))
    }

    /// Whether the inode table of group 0 holds a root directory, which has two
    /// links at least, `.` and `..`. One that cannot be read does not count.
    fn has_root_directory<R: Read + Seek>(&self, src: &mut R) -> bool {
        let Some(root) = self.inode(src, ROOT_INODE) else {
            return false;
        };
        let (mode, links) = (u16_le(&root, 0), u16_le(&root, 26));
        mode.is_some_and(|mode| mode & MODE_FORMAT == MODE_DIRECTORY)
            && links.is_some_and(|links| links >= 2)
    }

    /// The inode numbered `number`, as the table has it.
    fn inode<R: Read + Seek>(&self, src: &mut R, number: u32) -> Option<Vec<u8>> {
        let index = number.checked_sub(1)?;
        let table = self.inode_table_block(src, index / self.inodes_per_group)?;
        let from_start =
            u64::from(index % self.inodes_per_group).checked_mul(u64::from(self.inode_bytes))?;
        let at = self.block_at(table)?.checked_add(from_start)?;
        let mut inode = Vec::new();
        read_at(src, at.get(), usize::from(self.inode_bytes), &mut inode).then_some(inode)
    }

    /// Absolute byte offset of filesystem block `block`.
    fn block_at(&self, block: u64) -> Option<ByteOffset> {
        self.volume_offset
            .checked_add(block.checked_mul(self.block_bytes)?)
    }

    /// First block of the inode table of group `group`.
    fn inode_table_block<R: Read + Seek>(&self, src: &mut R, group: u32) -> Option<u64> {
        let descriptor = self.descriptor(src, group.into(), |block| self.block_at(block))?;
        // Only a descriptor of 64 bytes has room for the high half.
        let high = u32_le(&descriptor, 40).unwrap_or(0);
        Some(u64::from(u32_le(&descriptor, 8)?) | (u64::from(high) << 32))
    }

    /// The descriptor of group `group`. `place` says where to read a block.
    fn descriptor<R: Read + Seek>(
        &self,
        src: &mut R,
        group: u64,
        place: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<Vec<u8>> {
        let from_first = group.checked_mul(self.descriptor_bytes.into())?;
        let block = place(self.descriptors + from_first / self.block_bytes)?;
        let at = block.checked_add(from_first % self.block_bytes)?;
        let mut descriptor = Vec::new();
        let len = usize::from(self.descriptor_bytes);
        read_at(src, at.get(), len, &mut descriptor).then_some(descriptor)
    }

    /// The bitmap of the blocks of group `group`, when there is one and it is
    /// the volume's own.
    ///
    /// The descriptor has the number of the free ones, and both change
    /// together. A bitmap with another number was written over, or the
    /// descriptor is a copy from the day the volume was made.
    fn block_bitmap<R: Read + Seek>(
        &self,
        src: &mut R,
        group: u64,
        place: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<Vec<u8>> {
        let descriptor = self.descriptor(src, group, &place)?;
        if u16_le(&descriptor, 18)? & GROUP_BLOCK_UNINIT != 0 {
            return None;
        }
        let high = u32_le(&descriptor, 32).unwrap_or(0);
        let block = u64::from(u32_le(&descriptor, 0)?) | (u64::from(high) << 32);
        let high = u16_le(&descriptor, 44).unwrap_or(0);
        let free = u64::from(u16_le(&descriptor, 12)?) | (u64::from(high) << 16);

        let per_group = u64::from(self.blocks_per_group);
        let before = self.first_block() + group * per_group;
        let blocks = self.block_count.saturating_sub(before).min(per_group);
        let mut bitmap = Vec::new();
        let len = usize::try_from(per_group.div_ceil(8)).ok()?;
        if !read_at(src, place(block)?.get(), len, &mut bitmap) {
            return None;
        }
        let bits = bitmap
            .iter()
            .flat_map(|byte| (0..8).map(move |bit| byte >> bit & 1));
        let zeros = (0..blocks).zip(bits).filter(|(_, bit)| *bit == 0);
        (zeros.count() as u64 == free).then_some(bitmap)
    }

    /// What is in use of the groups that `files` lie in.
    fn in_use<R: Read + Seek>(
        &self,
        src: &mut R,
        journal: &Journal,
        files: &[DeletedFile],
    ) -> Spans {
        let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
        let held: Spans = files.iter().flat_map(|file| file.extents.clone()).collect();
        let group_bytes = u64::from(self.blocks_per_group) * self.block_bytes;
        let first = self.volume_offset.get() + self.first_block() * self.block_bytes;

        let mut in_use = Spans::default();
        let mut at = held.first_in(first);
        while at < medium_len {
            let group = (at - first) / group_bytes;
            let start = first + group * group_bytes;
            let place = |block| journal.today(block, |block| self.block_at(block));
            if let Some(bitmap) = self.block_bitmap(src, group, place) {
                in_use.add_marked(start, self.block_bytes, &bitmap);
            }
            at = held.first_in(start + group_bytes);
        }
        in_use
    }

    /// The deleted files the journal still describes, the last to change first,
    /// and what is in use around them.
    ///
    /// Every transaction leaves a copy of each block it changed, so the blocks
    /// of the inode tables are in the journal as they were at several moments.
    /// These are gone through from the newest, and a file is reported as it was
    /// the last time it had content.
    ///
    /// Numbers of inodes are given out again, each time with another
    /// generation. The two together are one file.
    pub fn recover_deleted<R: Read + Seek>(&self, src: &mut R) -> Files {
        let mut budget = MAX_TREE_ENTRIES;
        let block_len = usize::try_from(self.block_bytes).unwrap_or(4096);
        let blocks = self.journal_blocks(src, &mut budget);
        let Some(journal) = blocks.and_then(|blocks| Journal::read(src, &blocks, block_len)) else {
            return Files::default();
        };
        let tables = self.inode_tables(src);
        let inode_len = usize::from(self.inode_bytes);

        // The files there is nothing more to learn of: those that exist, and
        // those already found.
        let mut known = BTreeSet::new();
        let mut deletions = BTreeMap::new();
        let mut found = Vec::new();
        let mut owners = Owners::new();
        let mut elsewhere = Vec::new();
        let mut block = Vec::new();
        for state in journal.states(|block| self.block_at(block)) {
            let Some(first) = self.first_inode(&tables, state.block) else {
                elsewhere.push(state);
                continue;
            };
            if !read_at(src, state.at.get(), block_len, &mut block) {
                continue;
            }
            for (number, raw) in (first..).zip(block.chunks_exact(inode_len)) {
                let file = (number, generation(raw));
                if links(raw) == 0 {
                    deletions.entry(file).or_insert_with(|| last_change(raw));
                } else if state.transaction == TODAY {
                    known.insert(file);
                }
                if known.contains(&file) {
                    continue;
                }
                // The blocks of an extent tree are in the journal too, and
                // where they lay another file may have its own by now.
                let as_it_was = |block| {
                    let then = journal.copy(block, state.transaction);
                    then.map(|copy| copy.at).or_else(|| self.block_at(block))
                };
                if let Some(mut deleted) = self.file_of(src, number, raw, &mut budget, as_it_was) {
                    deleted.timestamps.deleted = deletions.get(&file).copied().flatten();
                    known.insert(file);
                    let had = journal.reach(state);
                    owners.insert((number, had.end), (had.start, found.len()));
                    found.push(deleted);
                }
            }
        }

        // An inode does not say what its file is called. The directories do, in
        // blocks the journal has copies of, and the newest has the last name.
        elsewhere.retain(|state| state.transaction != TODAY);
        for copy in elsewhere {
            if read_at(src, copy.at.get(), block_len, &mut block) {
                name_files(&mut found, &owners, &block, copy.transaction);
            }
        }
        Files {
            in_use: self.in_use(src, &journal, &found),
            deleted: found,
        }
    }

    /// Where the blocks of the journal lie, the first of which is its
    /// superblock.
    ///
    /// The superblock of the volume repeats what the inode of the journal says,
    /// because that inode is at the start of the volume, where a later format
    /// writes.
    fn journal_blocks<R: Read + Seek>(
        &self,
        src: &mut R,
        budget: &mut usize,
    ) -> Option<Vec<ByteOffset>> {
        let in_table = self.inode(src, self.journal_inode);
        let inodes = [Some(self.journal_copy.to_vec()), in_table];
        inodes.into_iter().flatten().find_map(|inode| {
            let extents = self.extents(src, &inode, budget, |block| self.block_at(block));
            let blocks: Vec<ByteOffset> = each_once(src, extents)
                .iter()
                .flat_map(|extent| {
                    (0..extent.len / self.block_bytes)
                        .filter_map(|index| extent.start.checked_add(index * self.block_bytes))
                })
                .take(MAX_JOURNAL_BLOCKS)
                .collect();
            let mut head = Vec::new();
            let is_journal = read_at(src, blocks.first()?.get(), JBD2_HEADER_BYTES, &mut head)
                && u32_be(&head, 0)? == JBD2_MAGIC
                && [JBD2_SUPERBLOCK_V1, JBD2_SUPERBLOCK_V2].contains(&u32_be(&head, 4)?);
            is_journal.then_some(blocks)
        })
    }

    /// First block of every group's inode table, with the group, in ascending
    /// order.
    fn inode_tables<R: Read + Seek>(&self, src: &mut R) -> Vec<(u64, u32)> {
        let groups = self.groups().min(MAX_GROUPS);
        let mut tables: Vec<(u64, u32)> = (0..u32::try_from(groups).unwrap_or(u32::MAX))
            .filter_map(|group| Some((self.inode_table_block(src, group)?, group)))
            .collect();
        tables.sort_unstable();
        tables
    }

    /// The number of the first inode in `block`, when one of `tables` holds it.
    fn first_inode(&self, tables: &[(u64, u32)], block: u64) -> Option<u64> {
        let (start, group) = *tables[..tables.partition_point(|table| table.0 <= block)].last()?;
        let index = (block - start).checked_mul(self.block_bytes / u64::from(self.inode_bytes))?;
        let per_group = u64::from(self.inodes_per_group);
        // Numbers begin at one.
        (index < per_group).then_some(u64::from(group) * per_group + index + 1)
    }

    /// The file an inode describes, if it is one and has content. `place` says
    /// where to read a block of its extent tree.
    fn file_of<R: Read + Seek>(
        &self,
        src: &mut R,
        number: u64,
        raw: &[u8],
        budget: &mut usize,
        place: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<DeletedFile> {
        if u16_le(raw, 0)? & MODE_FORMAT != MODE_FILE {
            return None;
        }
        let extents = self.extents(src, raw, budget, place);
        if extents.is_empty() {
            return None;
        }
        Some(DeletedFile {
            name: None,
            timestamps: Timestamps {
                created: time(raw, 144, 148),
                modified: time(raw, 16, 136),
                deleted: None,
            },
            size: inode_size(raw)?,
            extents,
            confidence: Confidence::JournalResidue,
            source_object: Some(number),
        })
    }

    /// Where the content of an inode lies, in the order of the file.
    ///
    /// An inode has room for four extents. A more fragmented file keeps them in
    /// blocks of their own, as a tree. `place` says where to read one of those.
    ///
    /// The tree is read as far as it holds together. A crafted one ends too:
    /// each level is one below the last, a block is one node of one tree, no
    /// file is larger than its volume, and `budget` is shared by all trees of
    /// the volume (`A-UNTRUSTED-ONDISK`).
    fn extents<R: Read + Seek>(
        &self,
        src: &mut R,
        inode: &[u8],
        budget: &mut usize,
        place: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Vec<ByteRange> {
        let volume_bytes = self.block_count * self.block_bytes;
        let size = inode_size(inode).unwrap_or(0).min(volume_bytes);
        let mut tree = ExtentTree {
            content: Pieces::of(size),
            pending: Vec::new(),
            nodes: BTreeSet::new(),
        };
        let root = inode.get(40..100).unwrap_or_default();
        let depth = u16_le(root, 6).filter(|depth| *depth <= MAX_EXTENT_DEPTH);
        if depth.is_none_or(|depth| tree.absorb(self, root, depth).is_none()) {
            return Vec::new();
        }

        let mut node = Vec::new();
        let block_len = usize::try_from(self.block_bytes).unwrap_or(4096);
        while let Some((block, depth)) = tree.pending.pop()
            && !tree.content.is_whole()
            && *budget > 0
            && let Some(at) = place(block)
            && read_at(src, at.get(), block_len, &mut node)
            && let Some(entries) = tree.absorb(self, &node, depth)
        {
            *budget = budget.saturating_sub(entries + 1);
        }
        tree.content.extents
    }
}

/// Which of the files found had an inode number, and when: by the number and the
/// first transaction it was over in, the first it can be said of and the place
/// of the file among those found.
type Owners = BTreeMap<(u64, u32), (u32, usize)>;

/// Names the files in `found` that `block` has an entry for, if it is a block of
/// a directory. `transaction` left it like that.
fn name_files(found: &mut [DeletedFile], owners: &Owners, block: &[u8], transaction: u32) {
    for (number, name) in directory_entries(block).unwrap_or_default() {
        let after = (
            Bound::Excluded((number, transaction)),
            Bound::Included((number, TODAY)),
        );
        if let Some((_, &(since, index))) = owners.range(after).next()
            && since <= transaction
            && let Some(file) = found.get_mut(index).filter(|file| file.name.is_none())
        {
            file.name = str::from_utf8(name).ok().map(str::to_owned);
        }
    }
}

/// The entries of a directory block, each the number of an inode and its name.
/// They cover the block, one right behind the other, which no other block in a
/// journal does.
fn directory_entries(block: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut entries = Vec::new();
    let mut rest = block;
    while !rest.is_empty() {
        let entry_len = usize::from(u16_le(rest, 4)?);
        let name_end = 8 + usize::from(*rest.get(6)?);
        if entry_len % 4 != 0 || entry_len < name_end {
            return None;
        }
        entries.push((u32_le(rest, 0)?.into(), rest.get(8..name_end)?));
        rest = rest.get(entry_len..)?;
    }
    Some(entries)
}

/// What an inode was given out with. Its number is given out again, and the two
/// together tell a file from every other its volume ever had.
fn generation(raw: &[u8]) -> u32 {
    u32_le(raw, 100).unwrap_or(0)
}

/// How many names an inode has. That of a deleted file has none.
fn links(raw: &[u8]) -> u16 {
    u16_le(raw, 26).unwrap_or(0)
}

/// The time in the field at `at` of an inode. Two bits of the one at `more`
/// carry it past 2038.
fn time(raw: &[u8], at: usize, more: usize) -> Option<SystemTime> {
    // Past byte 128, an inode uses as many bytes as it says there.
    let used = 128 + usize::from(u16_le(raw, 128).unwrap_or(0));
    let field = |at| u32_le(raw, at).filter(|_| at < 128 || at + 4 <= used);
    let seconds = i64::from(field(at)?.cast_signed());
    let since_epoch = seconds + (i64::from(field(more).unwrap_or(0) & 3) << 32);
    unix_time(Duration::from_secs(u64::try_from(since_epoch).ok()?))
}

/// When the inode of a deleted file last changed, which is when that happened.
///
/// There is a field for it. Until the space of the file is free, it holds the
/// number of the next inode that waits for the same, and not a time.
fn last_change(raw: &[u8]) -> Option<SystemTime> {
    let seconds = u32_le(raw, 12).max(u32_le(raw, 20))?;
    unix_time(Duration::from_secs(seconds.into()))
}

/// The copies of blocks in a journal (jbd2).
///
/// A journal is a log that goes round: transactions follow each other, and new
/// ones take the place of the oldest. A transaction is one or more descriptors,
/// each with the copies of the blocks it lists behind it, and a block that says
/// it is complete.
struct Journal {
    /// By block, then by transaction.
    copies: Vec<Copied>,
    /// The first and the last of the transactions that followed each other, with
    /// none in between that the log has lost.
    runs: Vec<(u32, u32)>,
    /// The first transaction whose changes the volume itself may not have yet.
    /// `None` when it has them all, as after an orderly unmount.
    first_not_in_place: Option<u32>,
}

/// A block as a transaction left it.
#[derive(Clone, Copy)]
struct Copied {
    /// Which block of the volume it is.
    block: u64,
    /// The transaction, or [`TODAY`].
    transaction: u32,
    /// Where the copy lies.
    at: ByteOffset,
}

/// Stands for the last transaction there was, whichever that is.
const TODAY: u32 = u32::MAX;

impl Journal {
    /// Reads the journal in `blocks`, the first of which is its superblock.
    fn read<R: Read + Seek>(src: &mut R, blocks: &[ByteOffset], block_len: usize) -> Option<Self> {
        let mut block = Vec::new();
        if !read_at(src, blocks.first()?.get(), block_len, &mut block) {
            return None;
        }
        // The first version has no features. With the second, the last blocks may
        // be for fast commits, which are no part of the log.
        let (features, kept) = match u32_be(&block, 4)? {
            JBD2_SUPERBLOCK_V2 => (u32_be(&block, 40)?, u32_be(&block, 84)?),
            _ => (0, 0),
        };
        let first = usize::try_from(u32_be(&block, 20)?).ok()?;
        let end = blocks.len().checked_sub(usize::try_from(kept).ok()?)?;
        let log = blocks.get(first..end)?;
        // A replay begins at the block in this field, or is not needed.
        let first_not_in_place = match u32_be(&block, 28)? {
            0 => None,
            _ => u32_be(&block, 24),
        };

        let mut copies = Vec::new();
        let mut headers = Vec::new();
        // What the last descriptor lists. The copies count once the block after
        // them is of the same transaction or the next. Where a transaction was
        // cut short, what follows is older.
        let mut listed: Vec<Copied> = Vec::new();
        let mut round = log.iter().chain(log).enumerate();
        while let Some((index, at)) = round.next()
            && (index < log.len() || !listed.is_empty())
        {
            if !read_at(src, at.get(), block_len, &mut block)
                || u32_be(&block, 0) != Some(JBD2_MAGIC)
            {
                continue;
            }
            let kind = u32_be(&block, 4)?;
            let transaction = u32_be(&block, 8)?;
            headers.push((index, transaction));
            if let Some(copy) = listed.last()
                && transaction.wrapping_sub(copy.transaction) <= 1
            {
                copies.append(&mut listed);
            }
            listed.clear();
            if kind == JBD2_DESCRIPTOR && index < log.len() {
                let behind = descriptor_targets(&block, features)
                    .into_iter()
                    .zip(&mut round);
                listed.extend(behind.map(|(block, (_, &at))| Copied {
                    block,
                    transaction,
                    at,
                }));
            }
        }
        copies.sort_unstable_by_key(|copy| (copy.block, copy.transaction));
        Some(Self {
            copies,
            runs: unbroken_runs(&headers),
            first_not_in_place,
        })
    }

    /// The copies up to that of `block` once `transaction` was complete, and
    /// those after it.
    fn around(&self, block: u64, transaction: u32) -> (&[Copied], &[Copied]) {
        let older = |copy: &Copied| (copy.block, copy.transaction) <= (block, transaction);
        self.copies.split_at(self.copies.partition_point(older))
    }

    /// `block` as it was once `transaction` was complete, if the journal has it.
    fn copy(&self, block: u64, transaction: u32) -> Option<&Copied> {
        let (older, _) = self.around(block, transaction);
        older.last().filter(|copy| copy.block == block)
    }

    /// Where `block` is as it is today: in its place, which `place` says, unless
    /// a replay would write it.
    fn today(&self, block: u64, place: impl Fn(u64) -> Option<ByteOffset>) -> Option<ByteOffset> {
        let last = self.copy(block, TODAY);
        let first = self.first_not_in_place.unwrap_or(TODAY);
        match last.filter(|copy| copy.transaction >= first) {
            Some(copy) => Some(copy.at),
            None => place(block),
        }
    }

    /// The transactions in which `state` is what the block was or was to become,
    /// up to the one that changed it next. They end where the log has lost some,
    /// on either side.
    fn reach(&self, state: Copied) -> Range<u32> {
        let (_, newer) = self.around(state.block, state.transaction);
        let next = newer.first().filter(|copy| copy.block == state.block);
        let run = self.runs.partition_point(|run| run.1 < state.transaction);
        let (first, last) = *self.runs.get(run).or(self.runs.last()).unwrap_or(&(0, 0));
        let changed = next.map_or(TODAY, |copy| copy.transaction);
        first..changed.min(last.saturating_add(1))
    }

    /// Every block the journal has a copy of, as it is today and then as the
    /// copies have it, the newest first.
    ///
    /// `place` says where a block belongs.
    fn states(&self, place: impl Fn(u64) -> Option<ByteOffset>) -> Vec<Copied> {
        let of_one_block = self.copies.chunk_by(|one, next| one.block == next.block);
        let mut states: Vec<Copied> = of_one_block
            .filter_map(|copies| {
                let block = copies.first()?.block;
                Some(Copied {
                    block,
                    transaction: TODAY,
                    at: self.today(block, &place)?,
                })
            })
            .collect();
        states.extend(&self.copies);
        states.sort_by_key(|state| (Reverse(state.transaction), state.at));
        states
    }
}

/// The transactions of a log, as [`Journal::runs`] has them. `headers` are the
/// blocks of the journal's own, each its place in the log and its transaction.
///
/// A transaction is written right behind the one before. A mount leaves out one
/// or two numbers, and older versions of Linux then go on at the first block of
/// the log, over some from the middle of those the log holds.
fn unbroken_runs(headers: &[(usize, u32)]) -> Vec<(u32, u32)> {
    let adjacent = headers.windows(2).filter(|two| two[0].0 + 1 == two[1].0);
    let followed: BTreeSet<(u32, u32)> = adjacent.map(|two| (two[0].1, two[1].1)).collect();
    let at_start = headers.first().filter(|header| header.0 == 0);

    let transactions: BTreeSet<u32> = headers.iter().map(|header| header.1).collect();
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for transaction in transactions {
        let goes_on = runs
            .last_mut()
            .filter(|(_, last)| match transaction - *last {
                1 => true,
                2 | 3 if at_start.is_some_and(|start| start.1 == transaction) => true,
                _ => followed.contains(&(*last, transaction)),
            });
        match goes_on {
            Some((_, last)) => *last = transaction,
            None => runs.push((transaction, transaction)),
        }
    }
    runs
}

/// The blocks of the volume whose copies follow a descriptor, in their order.
///
/// `features` is what the superblock of the journal says, and decides how long
/// a tag is (`journal_tag_bytes`).
fn descriptor_targets(block: &[u8], features: u32) -> Vec<u64> {
    let has = |feature: u32| features & feature != 0;
    let tag_bytes = match (has(JBD2_CSUM_V3), has(JBD2_CSUM_V2), has(JBD2_64BIT)) {
        (true, ..) => 16,
        (_, true, true) => 14,
        (_, true, false) => 10,
        (_, false, true) => 12,
        (_, false, false) => 8,
    };
    // With checksums, the block ends in its own.
    let end = block.len()
        - if has(JBD2_CSUM_V2 | JBD2_CSUM_V3) {
            4
        } else {
            0
        };
    let mut targets = Vec::new();
    let mut at = JBD2_HEADER_BYTES;
    while at + tag_bytes <= end
        && let (Some(low), Some(flags)) = (u32_be(block, at), u32_be(block, at + 4))
    {
        let high = if has(JBD2_64BIT) {
            u32_be(block, at + 8).unwrap_or(0)
        } else {
            0
        };
        targets.push(u64::from(low) | (u64::from(high) << 32));
        at += tag_bytes;
        if flags & JBD2_FLAG_SAME_UUID == 0 {
            at += 16;
        }
        if flags & JBD2_FLAG_LAST_TAG != 0 {
            break;
        }
    }
    targets
}

/// An extent tree part-way through being read.
struct ExtentTree {
    /// The file so far.
    content: Pieces,
    /// Blocks of the nodes still to read and the depth each must state, the
    /// next one last.
    pending: Vec<(u64, u16)>,
    /// Every block some node has named as another.
    nodes: BTreeSet<u64>,
}

impl ExtentTree {
    /// Takes the entries of one node: extents at the bottom, more nodes above
    /// it. Returns how many there were, or `None` when `node` is no extent node
    /// of that depth.
    fn absorb(&mut self, fs: &Ext4, node: &[u8], depth: u16) -> Option<usize> {
        if u16_le(node, 0)? != EXTENT_MAGIC || u16_le(node, 6)? != depth {
            return None;
        }
        let count = usize::from(u16_le(node, 2)?);
        let (entries, _) = node
            .get(EXTENT_ENTRY_BYTES..)?
            .as_chunks::<EXTENT_ENTRY_BYTES>();
        let entries = &entries[..count.min(entries.len())];
        let listed = self.pending.len();
        for entry in entries {
            if depth > 0 {
                // An index entry: the child's block, low half first.
                let block = u64::from(u32_le(entry, 4)?) | (u64::from(u16_le(entry, 8)?) << 32);
                if self.nodes.insert(block) {
                    self.pending.push((block, depth - 1));
                }
                continue;
            }
            // An extent: the block of the file it begins at, its length, then
            // its first block on the volume, high half first.
            let blocks = u16_le(entry, 4)?;
            if blocks > MAX_EXTENT_BLOCKS {
                continue;
            }
            let at = u64::from(u32_le(entry, 0)?).checked_mul(fs.block_bytes)?;
            let block = u64::from(u32_le(entry, 8)?) | (u64::from(u16_le(entry, 6)?) << 32);
            let bytes = u64::from(blocks).checked_mul(fs.block_bytes)?;
            self.content
                .push(at, ByteRange::new(fs.block_at(block)?, bytes));
        }
        self.pending[listed..].reverse();
        Some(entries.len())
    }
}

/// Bytes of content an inode states.
fn inode_size(inode: &[u8]) -> Option<u64> {
    Some(u64::from(u32_le(inode, 4)?) | (u64::from(u32_le(inode, 108)?) << 32))
}
