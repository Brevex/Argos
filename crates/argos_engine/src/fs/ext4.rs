//! ext4: deleted files, from the journal.
//!
//! Deleting a file on ext4 clears the extent tree in its inode, so the inode
//! itself says nothing any more. The journal keeps older copies of the blocks
//! of the inode tables, and in those the trees are whole.
//!
//! ext2 has no journal, and what ext3 lists in block maps instead of extents is
//! not read, so nothing of either comes back this way.
//!
//! Layout from the ext4 disk layout documentation of the Linux kernel, which
//! describes the journal (jbd2) as well.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek};
use std::time::{Duration, SystemTime};

use super::{DeletedFile, Pieces, each_once, read_at, u16_le, u32_be, u32_le, unix_time};
use crate::finding::{ByteOffset, ByteRange, Confidence, Timestamps};

/// Superblock magic, at offset 56 within the superblock. Source: ext4 layout.
const SUPERBLOCK_MAGIC: u16 = 0xEF53;

/// Where the first superblock lies in a volume. The bytes before it are for
/// boot code.
pub(super) const SUPERBLOCK_OFFSET: u64 = 1024;

/// Size of the superblock structure in bytes.
const SUPERBLOCK_BYTES: usize = 1024;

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

/// Most block groups walked. The largest volume of 1 KiB blocks has half as
/// many, and a crafted superblock could claim any number
/// (`A-UNTRUSTED-ONDISK`).
const MAX_GROUPS: u64 = 1 << 20;

/// Most extent entries read outside the inodes of one volume.
///
/// The copies of an inode share the blocks of its tree, so these are read for
/// every copy. One budget for all keeps a few crafted blocks from standing for
/// any amount of work. It is room for twelve thousand files of 340 extents, the
/// most a block of 4 KiB holds.
const MAX_TREE_ENTRIES: usize = 1 << 22;

/// Geometry of an ext filesystem, parsed from its superblock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ext4 {
    /// Absolute byte offset of the volume start.
    pub volume_offset: ByteOffset,
    /// Bytes per filesystem block.
    pub block_bytes: u64,
    /// Bytes per inode structure.
    pub inode_bytes: u16,
    /// Inodes per block group.
    pub inodes_per_group: u32,
    /// Blocks per block group.
    pub blocks_per_group: u32,
    /// Total block count.
    pub block_count: u64,
    /// Inode number holding the journal (`$sb.s_journal_inum`).
    pub journal_inode: u32,
    /// Size of a group descriptor in bytes (32 or 64).
    pub desc_bytes: u16,
}

impl Ext4 {
    /// Reads the superblock at `volume_offset` or, when that is none, the first
    /// of its copies that is.
    pub fn open<R: Read + Seek>(src: &mut R, volume_offset: ByteOffset) -> Option<Self> {
        let mut buf = Vec::new();
        let primary = volume_offset.get().saturating_add(SUPERBLOCK_OFFSET);
        if read_at(src, primary, SUPERBLOCK_BYTES, &mut buf)
            && let Some(fs) = Self::from_superblock(&buf, volume_offset)
        {
            return Some(fs);
        }

        // The groups that hold a copy (`sparse_super`), as many as it takes.
        for group in [1_u64, 3, 5, 7, 9, 25, 27, 49, 81] {
            // Only the superblock says how large a block is, so each size is
            // tried.
            for block_bytes in [1024_u64, 2048, 4096] {
                let blocks_per_group = block_bytes * 8;
                let at = volume_offset
                    .get()
                    .saturating_add(group.saturating_mul(blocks_per_group) * block_bytes);
                let sb_at = if block_bytes == 1024 {
                    at.saturating_add(1024)
                } else {
                    at
                };
                if read_at(src, sb_at, SUPERBLOCK_BYTES, &mut buf)
                    && let Some(fs) = Self::from_superblock(&buf, volume_offset)
                    && fs.block_bytes == block_bytes
                {
                    return Some(fs);
                }
            }
        }
        None
    }

    /// Reads `raw` as a superblock, wherever it lies.
    ///
    /// Its magic number has sixteen bits, and a terabyte holds those
    /// everywhere. So the fields have to agree with each other as `mke2fs`
    /// writes them: the first data block follows from the block size, one block
    /// holds the bitmaps of a group, its inode table fits into it, and the
    /// inodes are those of one group times the groups.
    #[must_use]
    pub fn from_superblock(raw: &[u8], volume_offset: ByteOffset) -> Option<Self> {
        if u16_le(raw, 56)? != SUPERBLOCK_MAGIC {
            return None;
        }
        let log_block_size = u32_le(raw, 24)?;
        if log_block_size > 6 {
            return None;
        }
        let block_bytes = 1024_u64.checked_shl(log_block_size)?;
        let inodes_per_group = u32_le(raw, 40)?;
        let blocks_per_group = u32_le(raw, 32)?;
        if inodes_per_group == 0 || blocks_per_group == 0 {
            return None;
        }
        let inode_bytes = u16_le(raw, 88)?;
        // Pre-ext4 filesystems record 0, meaning the historical 128 bytes.
        let inode_bytes = if inode_bytes == 0 { 128 } else { inode_bytes };
        if !(128..=4096).contains(&inode_bytes) || !inode_bytes.is_power_of_two() {
            return None;
        }

        // The first 1,024 bytes are for boot code, which take a block of their
        // own only when blocks are that small.
        let first_data_block = u32_le(raw, 20)?;
        if first_data_block != u32::from(block_bytes == 1024) {
            return None;
        }
        // One block holds the bitmap of a group's blocks, and one that of its
        // inodes.
        let block_bits = block_bytes.checked_mul(8)?;
        if u64::from(blocks_per_group) > block_bits || u64::from(inodes_per_group) > block_bits {
            return None;
        }
        // A group's inode table lives inside the group.
        if u64::from(inodes_per_group).checked_mul(u64::from(inode_bytes))?
            > u64::from(blocks_per_group).checked_mul(block_bytes)?
        {
            return None;
        }
        let block_count = u64::from(u32_le(raw, 4)?);
        if block_count == 0 {
            return None;
        }
        let groups = block_count.div_ceil(u64::from(blocks_per_group));
        if u64::from(u32_le(raw, 0)?) != groups.checked_mul(u64::from(inodes_per_group))? {
            return None;
        }

        let desc_bytes = u16_le(raw, 254).filter(|&size| size >= 32).unwrap_or(32);
        Some(Self {
            volume_offset,
            block_bytes,
            inode_bytes,
            inodes_per_group,
            blocks_per_group,
            block_count,
            journal_inode: u32_le(raw, 224).filter(|&inum| inum != 0).unwrap_or(8),
            desc_bytes,
        })
    }

    /// The volume the superblock at an anchor describes, or nothing.
    ///
    /// As [`super::ntfs::Ntfs::locate`]: that the fields agree does not mean
    /// that the volume is there, and what settles it is a root directory where
    /// it should be. A copy of the superblock is corrected to the volume it
    /// belongs to, through the group number in it.
    ///
    /// Only this superblock is read. With the search of [`Ext4::open`] for
    /// others, one volume could confirm the anchor of another.
    pub fn locate<R: Read + Seek>(src: &mut R, volume_offset: ByteOffset) -> Option<Self> {
        let mut buf = Vec::new();
        let at = volume_offset.get().saturating_add(SUPERBLOCK_OFFSET);
        if !read_at(src, at, SUPERBLOCK_BYTES, &mut buf) {
            return None;
        }
        let primary = Self::from_superblock(&buf, volume_offset)?;
        if primary.has_root_directory(src) {
            return Some(primary);
        }

        // A copy differs from the first superblock in its group number alone.
        // Taken for the first, it puts the volume and all its blocks a whole
        // number of groups too far.
        let group = u16_le(&buf, 90)
            .map(u64::from)
            .filter(|&group| group != 0)?;
        let first_data_block = u64::from(primary.block_bytes == 1024);
        let start = group
            .checked_mul(u64::from(primary.blocks_per_group))?
            .checked_add(first_data_block)?
            .checked_mul(primary.block_bytes)
            .and_then(|delta| at.checked_sub(delta))?;
        let backup = Self::from_superblock(&buf, ByteOffset::new(start))?;
        backup.has_root_directory(src).then_some(backup)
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

    /// Reads the inode-table start block of group `group`.
    fn inode_table_block<R: Read + Seek>(&self, src: &mut R, group: u32) -> Option<u64> {
        // The group descriptor table starts in the block after the superblock.
        let gdt_block = if self.block_bytes == 1024 { 2 } else { 1 };
        let from_start = u64::from(group).checked_mul(u64::from(self.desc_bytes))?;
        let at = self.block_at(gdt_block)?.checked_add(from_start)?;
        let mut buf = Vec::new();
        if !read_at(src, at.get(), usize::from(self.desc_bytes), &mut buf) {
            return None;
        }
        // `bg_inode_table_lo` at 8, `_hi` at 40 for 64-byte descriptors.
        let lo = u32_le(&buf, 8)?;
        let hi = if self.desc_bytes >= 64 {
            u32_le(&buf, 40).unwrap_or(0)
        } else {
            0
        };
        Some(u64::from(lo) | (u64::from(hi) << 32))
    }

    /// The deleted files the journal still describes, the last to change first.
    ///
    /// Every transaction leaves a copy of each block it changed, so the blocks
    /// of the inode tables are in the journal as they were at several moments.
    /// These are gone through from the newest, and a file is reported as it was
    /// the last time it had content.
    ///
    /// Numbers of inodes are given out again, each time with another
    /// generation. The two together are one file.
    pub fn recover_from_journal<R: Read + Seek>(&self, src: &mut R) -> Vec<DeletedFile> {
        let mut budget = MAX_TREE_ENTRIES;
        let Some(journal) = self.journal(src, &mut budget) else {
            return Vec::new();
        };
        let tables = self.inode_tables(src);
        let block_len = usize::try_from(self.block_bytes).unwrap_or(4096);
        let inode_len = usize::from(self.inode_bytes);

        // The files there is nothing more to learn of: those that exist, and
        // those already found.
        let mut known = BTreeSet::new();
        let mut deletions = BTreeMap::new();
        let mut found = Vec::new();
        let mut block = Vec::new();
        for state in journal.states(|block| self.block_at(block)) {
            let Some(first) = self.first_inode(&tables, state.block) else {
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
                    found.push(deleted);
                }
            }
        }
        found
    }

    /// What the journal holds, if it can be read.
    fn journal<R: Read + Seek>(&self, src: &mut R, budget: &mut usize) -> Option<Journal> {
        let inode = self.inode(src, self.journal_inode)?;
        let extents = self.extents(src, &inode, budget, |block| self.block_at(block));
        let blocks: Vec<ByteOffset> = each_once(src, extents)
            .iter()
            .flat_map(|extent| {
                (0..extent.len / self.block_bytes)
                    .filter_map(|index| extent.start.checked_add(index * self.block_bytes))
            })
            .take(MAX_JOURNAL_BLOCKS)
            .collect();
        Journal::read(src, &blocks, usize::try_from(self.block_bytes).ok()?)
    }

    /// First block of every group's inode table, with the group, in ascending
    /// order.
    fn inode_tables<R: Read + Seek>(&self, src: &mut R) -> Vec<(u64, u32)> {
        let groups = self
            .block_count
            .div_ceil(u64::from(self.blocks_per_group))
            .min(MAX_GROUPS);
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
        let volume_bytes = self.block_count.saturating_mul(self.block_bytes);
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
        if !read_at(src, blocks.first()?.get(), block_len, &mut block)
            || u32_be(&block, 0)? != JBD2_MAGIC
        {
            return None;
        }
        let features = match u32_be(&block, 4)? {
            JBD2_SUPERBLOCK_V1 => 0,
            JBD2_SUPERBLOCK_V2 => u32_be(&block, 40)?,
            _ => return None,
        };
        let log = blocks.get(usize::try_from(u32_be(&block, 20)?).ok()?..)?;
        // A replay begins at the block in this field, or is not needed.
        let first_not_in_place = match u32_be(&block, 28)? {
            0 => None,
            _ => u32_be(&block, 24),
        };

        let mut copies = Vec::new();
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
            first_not_in_place,
        })
    }

    /// `block` as it was once `transaction` was complete, if the journal has it.
    fn copy(&self, block: u64, transaction: u32) -> Option<&Copied> {
        let older = |copy: &Copied| (copy.block, copy.transaction) <= (block, transaction);
        self.copies[..self.copies.partition_point(older)]
            .last()
            .filter(|copy| copy.block == block)
    }

    /// Every block the journal has a copy of, as it is today and then as the
    /// copies have it, the newest first.
    ///
    /// `place` says where a block belongs. What is there is today's state,
    /// except for what a replay would write.
    fn states(&self, place: impl Fn(u64) -> Option<ByteOffset>) -> Vec<Copied> {
        let of_one_block = self.copies.chunk_by(|one, next| one.block == next.block);
        let mut states: Vec<Copied> = of_one_block
            .filter_map(|copies| {
                let mut today = *copies.last()?;
                if self
                    .first_not_in_place
                    .is_none_or(|first| today.transaction < first)
                {
                    today.at = place(today.block)?;
                }
                today.transaction = TODAY;
                Some(today)
            })
            .collect();
        states.extend(&self.copies);
        states.sort_by_key(|state| (Reverse(state.transaction), state.at));
        states
    }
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
