//! ext4: files that are gone, from the journal and from the inode tables.
//!
//! Deleting a file on ext4 clears the extent tree in its inode and its name in
//! the directory, so neither says anything any more. The journal keeps older
//! copies of the blocks both are in, and those do.
//!
//! A format clears neither. The tables of a residual volume still have the
//! inodes of the files it had, as far as nothing was written over them, and its
//! directories have their names.
//!
//! What ext2 and ext3 list in block maps instead of extents is not read, so
//! nothing of either comes back this way.
//!
//! Layout from the ext4 disk layout documentation of the Linux kernel, which
//! describes the journal (jbd2) as well.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::iter;
use std::ops::{Bound, Range};
use std::time::{Duration, SystemTime};

use super::{
    ExtentBuilder, Files, FsKind, KnownFile, MAX_FILES_PER_VOLUME, MAX_ITEMS_IN_MEMORY, Origin,
    PathInterner, SECTOR, Volume, WINDOW_OVERLAP_BYTES, array, for_each_block, read_exact_at,
    read_zero_filled, readable_chunks, u16_le, u32_be, u32_le, unix_time, valid_prefix,
};
use crate::finding::{ByteOffset, ByteRange, Confidence, Spans, Timestamps};

/// Superblock magic, at offset 56 within the superblock. Source: ext4 layout.
const SUPERBLOCK_MAGIC: u16 = 0xEF53;

/// Where the first superblock lies in a volume. The bytes before it are for
/// boot code.
pub(super) const SUPERBLOCK_OFFSET: u64 = 1024;

/// What a superblock says of its volume (`s_feature_incompat`): that it counts
/// blocks with 64 bits.
const INCOMPAT_64BIT: u32 = 0x80;

/// Size of the superblock structure in bytes.
const SUPERBLOCK_BYTES: usize = 1024;

/// What a descriptor says of its group (`bg_flags`): that nobody has written its
/// block bitmap yet, because all it could mark is the group's own tables, and
/// that somebody has zeroed what it does not use of its inode table.
const GROUP_BLOCK_UNINIT: u16 = 0x2;
const GROUP_INODE_ZEROED: u16 = 0x4;

/// Inode of the root directory, and the first that is none of those the system
/// keeps for itself.
const ROOT_INODE: u32 = 2;
const FIRST_USER_INODE: u64 = 11;

/// The bits of `i_mode` that say what an inode is, and what they are for a
/// directory and for a file.
const MODE_TYPE_MASK: u16 = 0xF000;
const MODE_DIRECTORY: u16 = 0x4000;
const MODE_REGULAR_FILE: u16 = 0x8000;

/// What an entry of a directory says of another directory.
const ENTRY_TYPE_DIRECTORY: u8 = 2;

/// Extent tree node header magic. Source: ext4 `ext4_extent_header`.
const EXTENT_MAGIC: u16 = 0xF30A;

/// Deepest extent tree the format allows.
const MAX_EXTENT_DEPTH: u16 = 5;

/// Bytes of one entry of an extent tree, and of the header before the first.
const EXTENT_ENTRY_BYTES: usize = 12;

/// Entries of the tree that an inode has room for.
const EXTENTS_IN_INODE: u16 = 4;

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
    start: ByteOffset,
    block_bytes: u64,
    block_count: u64,
    blocks_per_group: u32,
    inodes_per_group: u32,
    inode_bytes: u16,
    /// What tells it from every other volume, whatever its size is by now.
    uuid: [u8; 16],
    formatted: Option<SystemTime>,
    /// First block of the descriptors of the groups, and the bytes of each.
    first_descriptor_block: u64,
    descriptor_bytes: u16,
    /// Number of the journal's inode, and what the superblock repeats of it,
    /// laid out as an inode.
    journal_inode: u32,
    journal_inode_backup: [u8; 128],
}

/// The inode table of a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct InodeTable {
    /// Its first block.
    first_block: u64,
    group: u32,
    /// How many of its inodes, from the first on, the volume has written. A
    /// format reserves the tables of all groups and writes no more of them than
    /// it needs, so the others hold what was there before, until the first mount
    /// zeroes them.
    written_inodes: u32,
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

        // Of the seconds, 32 bits come first and eight more far behind them.
        let formatted = u64::from(u32_le(raw, 264)?) | u64::from(*raw.get(630)?) << 32;

        let mut journal_copy = [0; 128];
        journal_copy[40..100].copy_from_slice(raw.get(268..328)?);
        journal_copy[108..112].copy_from_slice(raw.get(328..332)?);
        journal_copy[4..8].copy_from_slice(raw.get(332..336)?);

        let volume = Self {
            start: ByteOffset::new(at.get().checked_sub(from_start)?),
            block_bytes,
            block_count,
            blocks_per_group,
            inodes_per_group,
            inode_bytes,
            uuid: array(raw, 104)?,
            formatted: unix_time(Duration::from_secs(formatted)),
            first_descriptor_block: group_block + 1,
            descriptor_bytes,
            journal_inode: u32_le(raw, 224).filter(|&inode| inode != 0).unwrap_or(8),
            journal_inode_backup: journal_copy,
        };
        let inodes = volume.group_count().checked_mul(inodes_per_group.into())?;
        (inodes > 0 && inodes == u64::from(u32_le(raw, 0)?)).then_some(volume)
    }

    /// Whether `raw`, which lies at `at`, is a copy of the first superblock that a
    /// journal has.
    ///
    /// Older versions of Linux change the first superblock with every file they
    /// delete, so a journal has thousands of copies of it, and none says where
    /// the volume begins. Behind the first superblock are the descriptors of the
    /// groups, and behind a copy is what else its transaction changed.
    ///
    /// `raw` is what a sweep has from there on. A superblock at the end of a
    /// window is seen again in the next.
    pub(super) fn is_journaled_superblock(raw: &[u8], at: ByteOffset) -> bool {
        let first = Self::from_superblock(raw, at).filter(Self::is_from_primary_superblock);
        first.is_some_and(|volume| {
            let descriptors = volume
                .offset_of(volume.first_descriptor_block)
                .unwrap_or(at);
            let behind = descriptors.get().saturating_sub(at.get());
            let start = usize::try_from(behind).unwrap_or(usize::MAX);
            let end = start.saturating_add(volume.descriptor_bytes.into());
            let descriptor = raw.get(start..end);
            let is_there = descriptor.is_some_and(|raw| volume.inode_table(0, raw).is_some());
            end <= WINDOW_OVERLAP_BYTES && !is_there
        })
    }

    /// The volume the superblock at `anchor` belongs to, or nothing.
    ///
    /// That its fields agree does not mean that the volume is there. What
    /// settles it is its root directory or its journal, where they should be
    /// (`A-CONFIDENCE-HONEST`). Later formats may have written over both, and
    /// then the inodes of other groups do. That is not enough for the first
    /// superblock, of which a journal has copies.
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let raw = read_exact_at(src, anchor.get(), SUPERBLOCK_BYTES)?;
        let volume = Self::from_superblock(&raw, anchor)?;
        let mut budget = MAX_TREE_ENTRIES;
        let is_there = volume.has_root_directory(src)
            || volume.locate_journal(src, &mut budget).is_some()
            || !volume.is_from_primary_superblock() && volume.has_inode_in_sample(src);
        is_there.then_some(volume)
    }

    /// Whether it was read from the first superblock, and not from the copy of
    /// another group.
    fn is_from_primary_superblock(&self) -> bool {
        self.first_descriptor_block == self.first_data_block() + 1
    }

    /// Whether `other` is this volume when it had another size. One that was
    /// made smaller leaves copies of its superblock behind its new end.
    #[must_use]
    pub fn is_same_volume(&self, other: &Self) -> bool {
        let is_named = self.uuid != [0; 16];
        is_named && self.uuid == other.uuid && self.start == other.start
    }

    /// The bytes it covers, and the unit it allocates in.
    #[must_use]
    pub fn volume(&self) -> Volume {
        let bytes = self.block_count * self.block_bytes;
        Volume {
            formatted: self.formatted,
            ..Volume::residual(FsKind::Ext4, self.start, bytes, self.block_bytes)
        }
    }

    /// The block that group 0 begins with. In blocks of 1 KiB, the boot code has
    /// the one before.
    fn first_data_block(&self) -> u64 {
        u64::from(self.block_bytes == SUPERBLOCK_OFFSET)
    }

    /// How many groups the volume has. The last may be a short one.
    fn group_count(&self) -> u64 {
        let blocks = self.block_count.saturating_sub(self.first_data_block());
        blocks.div_ceil(u64::from(self.blocks_per_group))
    }

    /// Whether the inode table of group 0 holds a root directory, which has two
    /// links at least, `.` and `..`. One that cannot be read does not count.
    fn has_root_directory<R: Read + Seek>(&self, src: &mut R) -> bool {
        let Some(root) = self.read_inode(src, ROOT_INODE) else {
            return false;
        };
        let (mode, links) = (u16_le(&root, 0), u16_le(&root, 26));
        mode.is_some_and(|mode| mode & MODE_TYPE_MASK == MODE_DIRECTORY)
            && links.is_some_and(|links| links >= 2)
    }

    /// Whether the table of some group has the inode of a file or a directory.
    /// A few are looked at, spread over all, and in each those that are given
    /// out first.
    fn has_inode_in_sample<R: Read + Seek>(&self, src: &mut R) -> bool {
        const LOOKED_AT: usize = 16;
        const LOOKED_AT_BYTES: usize = 16 * 1024;

        let tables = self.read_inode_tables(src);
        let step = tables.len().div_ceil(LOOKED_AT).max(1);
        tables.iter().step_by(step).any(|table| {
            let at = self.offset_of(table.first_block);
            let inodes = at.and_then(|at| read_exact_at(src, at.get(), LOOKED_AT_BYTES));
            inodes.is_some_and(|inodes| {
                let mut inodes = inodes.chunks_exact(self.inode_bytes.into());
                inodes.any(has_extents)
            })
        })
    }

    /// The inode numbered `number`, as the table has it.
    fn read_inode<R: Read + Seek>(&self, src: &mut R, number: u32) -> Option<Vec<u8>> {
        let index = number.checked_sub(1)?;
        let group = u64::from(index / self.inodes_per_group);
        let descriptor = self.read_descriptor(src, group, |block| self.offset_of(block))?;
        let table = self.inode_table(index / self.inodes_per_group, &descriptor)?;
        let from_start =
            u64::from(index % self.inodes_per_group).checked_mul(u64::from(self.inode_bytes))?;
        let at = self.offset_of(table.first_block)?.checked_add(from_start)?;
        read_exact_at(src, at.get(), usize::from(self.inode_bytes))
    }

    /// Absolute byte offset of filesystem block `block`.
    fn offset_of(&self, block: u64) -> Option<ByteOffset> {
        self.start.checked_add(block.checked_mul(self.block_bytes)?)
    }

    /// The inode table of `group` that `descriptor` states, when that is one of a
    /// group: the table and the two bitmaps lie in the volume, each in blocks of
    /// its own.
    fn inode_table(&self, group: u32, descriptor: &[u8]) -> Option<InodeTable> {
        // Only a descriptor of 64 bytes has room for the high halves.
        let [blocks, inodes, table] = [0, 4, 8].map(|at| {
            let high = u32_le(descriptor, at + 32).unwrap_or(0);
            Some(u64::from(u32_le(descriptor, at)?) | (u64::from(high) << 32))
        });
        let (blocks, inodes, table) = (blocks?, inodes?, table?);
        let bytes = u64::from(self.inodes_per_group) * u64::from(self.inode_bytes);
        let end = table.checked_add(bytes.div_ceil(self.block_bytes))?;
        let is_apart = |bitmap: u64| {
            (1..self.block_count).contains(&bitmap) && !(table..end).contains(&bitmap)
        };
        let is_one = is_apart(blocks) && is_apart(inodes) && blocks != inodes;
        let is_zeroed = u16_le(descriptor, 18)? & GROUP_INODE_ZEROED != 0;
        let [low, high] = [28, 50].map(|at| u16_le(descriptor, at).unwrap_or(0));
        let unwritten = u32::from(low) | (u32::from(high) << 16);
        let unwritten = if is_zeroed { 0 } else { unwritten };
        (is_one && table > 0 && end <= self.block_count).then_some(InodeTable {
            first_block: table,
            group,
            written_inodes: self.inodes_per_group.saturating_sub(unwritten),
        })
    }

    /// The part of `table` that the volume never wrote.
    fn unwritten_range(&self, table: &InodeTable) -> Option<ByteRange> {
        let [written, all] = [table.written_inodes, self.inodes_per_group].map(|inodes| {
            let bytes = u64::from(inodes) * u64::from(self.inode_bytes);
            bytes.next_multiple_of(self.block_bytes)
        });
        let start = self.offset_of(table.first_block)?.checked_add(written)?;
        Some(ByteRange::new(start, all - written))
    }

    /// The descriptor of group `group`. `place` says where to read a block.
    fn read_descriptor<R: Read + Seek>(
        &self,
        src: &mut R,
        group: u64,
        place: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<Vec<u8>> {
        let from_first = group.checked_mul(self.descriptor_bytes.into())?;
        let block = place(self.first_descriptor_block + from_first / self.block_bytes)?;
        let at = block.checked_add(from_first % self.block_bytes)?;
        read_exact_at(src, at.get(), usize::from(self.descriptor_bytes))
    }

    /// The bitmap of the blocks that the volume has in group `group`, when there
    /// is one and it is the volume's own.
    ///
    /// The descriptor has the number of the free ones, and both change
    /// together. A bitmap with another number was written over, or the
    /// descriptor is a copy from the day the volume was made. That of the last
    /// group marks the blocks behind the end of the volume as well.
    fn read_block_bitmap<R: Read + Seek>(
        &self,
        src: &mut R,
        group: u64,
        place: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<Vec<u8>> {
        let descriptor = self.read_descriptor(src, group, &place)?;
        if u16_le(&descriptor, 18)? & GROUP_BLOCK_UNINIT != 0 {
            return None;
        }
        let high = u32_le(&descriptor, 32).unwrap_or(0);
        let block = u64::from(u32_le(&descriptor, 0)?) | (u64::from(high) << 32);
        let high = u16_le(&descriptor, 44).unwrap_or(0);
        let free = u64::from(u16_le(&descriptor, 12)?) | (u64::from(high) << 16);

        let per_group = u64::from(self.blocks_per_group);
        let before = self.first_data_block() + group * per_group;
        let blocks = self.block_count.saturating_sub(before).min(per_group);
        let len = usize::try_from(per_group.div_ceil(8)).ok()?;
        let mut bitmap = read_exact_at(src, place(block)?.get(), len)?;
        let bits = bitmap
            .iter()
            .flat_map(|byte| (0..8).map(move |bit| byte >> bit & 1));
        let zeros = (0..blocks).zip(bits).filter(|(_, bit)| *bit == 0);
        if zeros.count() as u64 != free {
            return None;
        }
        bitmap.truncate(usize::try_from(blocks.div_ceil(8)).ok()?);
        if let Some(last) = bitmap.last_mut().filter(|_| blocks % 8 != 0) {
            *last &= (1 << (blocks % 8)) - 1;
        }
        Some(bitmap)
    }

    /// What is in use of the groups that `places` lie in, but for what the volume
    /// never wrote of its `tables`.
    fn read_space_in_use<R: Read + Seek>(
        &self,
        src: &mut R,
        journal: &Journal,
        tables: &[InodeTable],
        places: &Spans,
    ) -> Spans {
        let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
        let group_bytes = u64::from(self.blocks_per_group) * self.block_bytes;
        let first = self.start.get() + self.first_data_block() * self.block_bytes;

        let mut marked = Spans::default();
        let mut at = places.next_covered(first);
        while at < medium_len {
            let group = (at - first) / group_bytes;
            if group >= MAX_GROUPS {
                break;
            }
            let start = first + group * group_bytes;
            let place = |block| journal.current_offset(block, |block| self.offset_of(block));
            if let Some(bitmap) = self.read_block_bitmap(src, group, place) {
                marked.insert_bitmap(start, self.block_bytes, &bitmap);
            }
            at = places.next_covered(start + group_bytes);
        }

        let unwritten = tables
            .iter()
            .filter_map(|table| self.unwritten_range(table));
        let unwritten: Spans = unwritten.collect();
        let mut in_use = Spans::default();
        for run in marked.runs() {
            for written in unwritten.gaps_in(run) {
                in_use.insert(written);
            }
        }
        in_use
    }

    /// The files that are gone, which the journal describes, and those that are
    /// not, which the tables have.
    ///
    /// Of the bitmaps of a residual volume only those are read that say something
    /// of deleted files.
    pub fn recover_deleted<R: Read + Seek>(&self, src: &mut R, origin: Origin) -> Files {
        let mut budget = MAX_TREE_ENTRIES;
        let block_len = usize::try_from(self.block_bytes).unwrap_or(4096);
        let blocks = self.locate_journal(src, &mut budget);
        let journal = blocks.and_then(|blocks| Journal::read(src, &blocks, block_len));
        // ext2 has none, and a later format may have written over it.
        let journal = journal.unwrap_or_default();
        let tables = self.read_inode_tables(src);
        let deleted = self.read_deleted_files(src, &journal, &tables, &mut budget);
        let places = match origin {
            Origin::Current => Spans::from_iter([self.volume().range]),
            Origin::Residual => {
                let extents = deleted.iter().flat_map(|file| file.extents.clone());
                extents.collect()
            }
        };
        Files {
            in_use: self.read_space_in_use(src, &journal, &tables, &places),
            existing: self.read_existing_files(src, &tables),
            deleted,
        }
    }

    /// The files that `tables` still have, with what the directories say of them:
    /// their names and the folders they are in.
    fn read_existing_files<R: Read + Seek>(
        &self,
        src: &mut R,
        tables: &[InodeTable],
    ) -> Vec<KnownFile> {
        let mut budget = MAX_TREE_ENTRIES;
        let mut files: Vec<KnownFile> = Vec::new();
        // The blocks of the directories, each with the number of its own.
        let mut blocks: Vec<(ByteOffset, u64)> = Vec::new();
        self.for_each_inode(src, tables, |src, number, raw| {
            if link_count(raw) == 0 {
                return true;
            }
            let place = |block| self.offset_of(block);
            if u16_le(raw, 0).is_some_and(|mode| mode & MODE_TYPE_MASK == MODE_DIRECTORY) {
                let extents = self.read_extents(src, raw, &mut budget, place);
                let places = extents
                    .iter()
                    .flat_map(|extent| self.block_offsets(*extent));
                blocks.extend(places.map(|at| (at, number)));
            } else if number >= FIRST_USER_INODE
                && let Some(file) = self.read_file(src, number, raw, &mut budget, place)
                && file.size > 0
            {
                files.push(KnownFile {
                    confidence: Confidence::FsMetadata,
                    ..file
                });
            }
            files.len() < MAX_FILES_PER_VOLUME && blocks.len() < MAX_ITEMS_IN_MEMORY
        });

        files.sort_unstable_by_key(|file| file.source_object);
        blocks.sort_unstable();
        blocks.dedup_by_key(|(at, _)| *at);
        let places: Vec<ByteOffset> = blocks.iter().map(|(at, _)| *at).collect();
        let block_len = usize::try_from(self.block_bytes).unwrap_or(4096);
        // What each directory is called and which one it is in, and which one each
        // of the files is in.
        let root = u64::from(ROOT_INODE);
        let mut folders = BTreeMap::from([(root, (String::new(), root))]);
        let mut within = vec![None; files.len()];
        for_each_block(src, &places, block_len, |at, block| {
            let Ok(index) = blocks.binary_search_by_key(&at, |(at, _)| *at) else {
                return;
            };
            let folder = blocks[index].1;
            let entries = directory_entries(block).unwrap_or_default();
            // Another directory was written there since, as it states itself.
            let itself = entries.first().filter(|entry| entry.name == b".");
            if itself.is_some_and(|itself| itself.inode != folder) {
                return;
            }
            for entry in entries {
                let Ok(name) = str::from_utf8(entry.name) else {
                    continue;
                };
                let of_number = |file: &KnownFile| file.source_object;
                if let Ok(index) = files.binary_search_by_key(&Some(entry.inode), of_number) {
                    if files[index].name.is_none() {
                        files[index].name = Some(name.to_owned());
                        within[index] = Some(folder);
                    }
                } else if entry.is_directory
                    && !matches!(name, "." | "..")
                    && folders.len() < MAX_FILES_PER_VOLUME
                {
                    let named = || (name.to_owned(), folder);
                    folders.entry(entry.inode).or_insert_with(named);
                }
            }
        });
        let mut paths = PathInterner::default();
        for (file, folder) in files.iter_mut().zip(within) {
            file.folder = folder.and_then(|folder| {
                paths.resolve(&folder, |number| {
                    let (name, within) = folders.get(number)?;
                    Some((name.as_str(), *within))
                })
            });
        }
        files
    }

    /// Hands every inode in `tables` to `take`, with its number, until `take`
    /// returns `false`.
    fn for_each_inode<R: Read + Seek>(
        &self,
        src: &mut R,
        tables: &[InodeTable],
        mut take: impl FnMut(&mut R, u64, &[u8]) -> bool,
    ) {
        /// Read at once: a multiple of every size an inode has.
        const PIECE_BYTES: u64 = 1024 * 1024;

        let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
        let table_bytes = u64::from(self.inodes_per_group) * u64::from(self.inode_bytes);
        let mut read = 0;
        for table in tables {
            // Tables do not overlap, so what a damaged volume has twice is read
            // once.
            let at = self.offset_of(table.first_block);
            let Some(at) = at.filter(|at| at.get() >= read) else {
                continue;
            };
            read = at.get().saturating_add(table_bytes).min(medium_len);
            let mut number = u64::from(table.group) * u64::from(self.inodes_per_group);
            let mut from = at.get();
            while from < read {
                let len = PIECE_BYTES.min(read - from);
                let inodes = read_zero_filled(src, from, len);
                from += len;
                for raw in inodes.chunks_exact(self.inode_bytes.into()) {
                    // Numbers begin at one.
                    number += 1;
                    if !take(src, number, raw) {
                        return;
                    }
                }
            }
        }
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
    fn read_deleted_files<R: Read + Seek>(
        &self,
        src: &mut R,
        journal: &Journal,
        tables: &[InodeTable],
        budget: &mut usize,
    ) -> Vec<KnownFile> {
        let block_len = usize::try_from(self.block_bytes).unwrap_or(4096);
        let inode_len = usize::from(self.inode_bytes);

        // The files there is nothing more to learn of: those that exist, and
        // those already found.
        let mut known = BTreeSet::new();
        let mut deletions = BTreeMap::new();
        let mut found = Vec::new();
        let mut owners = Owners::new();
        let mut elsewhere = Vec::new();
        for state in journal.versions(|block| self.offset_of(block)) {
            let Some(first) = self.first_inode_in_block(tables, state.block) else {
                elsewhere.push(state);
                continue;
            };
            let Some(block) = read_exact_at(src, state.at.get(), block_len) else {
                continue;
            };
            for (number, raw) in (first..).zip(block.chunks_exact(inode_len)) {
                let file = (number, generation(raw));
                if link_count(raw) == 0 {
                    deletions.entry(file).or_insert_with(|| deletion_time(raw));
                } else if state.transaction == CURRENT {
                    known.insert(file);
                }
                if known.contains(&file) {
                    continue;
                }
                // The blocks of an extent tree are in the journal too, and
                // where they lay another file may have its own by now.
                let as_it_was = |block| {
                    let then = journal.version_at(block, state.transaction);
                    then.map(|copy| copy.at).or_else(|| self.offset_of(block))
                };
                if let Some(mut deleted) = self.read_file(src, number, raw, budget, as_it_was)
                    && !deleted.extents.is_empty()
                {
                    deleted.timestamps.deleted = deletions.get(&file).copied().flatten();
                    known.insert(file);
                    let had = journal.lifetime(state);
                    owners.insert((number, had.end), (had.start, found.len()));
                    found.push(deleted);
                }
            }
        }

        // An inode does not say what its file is called. The directories do, in
        // blocks the journal has copies of, and the newest has the last name.
        elsewhere.retain(|state| state.transaction != CURRENT);
        for copy in elsewhere {
            if let Some(block) = read_exact_at(src, copy.at.get(), block_len) {
                name_files(&mut found, &owners, &block, copy.transaction);
            }
        }
        found
    }

    /// Where the blocks of the journal lie, the first of which is its
    /// superblock.
    ///
    /// The superblock of the volume repeats what the inode of the journal says,
    /// because that inode is at the start of the volume, where a later format
    /// writes.
    fn locate_journal<R: Read + Seek>(
        &self,
        src: &mut R,
        budget: &mut usize,
    ) -> Option<Vec<ByteOffset>> {
        let in_table = self.read_inode(src, self.journal_inode);
        let inodes = [Some(self.journal_inode_backup.to_vec()), in_table];
        inodes.into_iter().flatten().find_map(|inode| {
            let extents = self.read_extents(src, &inode, budget, |block| self.offset_of(block));
            let blocks: Vec<ByteOffset> = valid_prefix(src, extents)
                .into_iter()
                .flat_map(|extent| self.block_offsets(extent))
                .take(MAX_JOURNAL_BLOCKS)
                .collect();
            let head = read_exact_at(src, blocks.first()?.get(), JBD2_HEADER_BYTES)?;
            let is_journal = u32_be(&head, 0)? == JBD2_MAGIC
                && [JBD2_SUPERBLOCK_V1, JBD2_SUPERBLOCK_V2].contains(&u32_be(&head, 4)?);
            is_journal.then_some(blocks)
        })
    }

    /// Where the blocks lie that `extent` is made of.
    fn block_offsets(&self, extent: ByteRange) -> impl Iterator<Item = ByteOffset> + use<> {
        let block_bytes = self.block_bytes;
        let blocks = 0..extent.len / block_bytes;
        blocks.filter_map(move |index| extent.start.checked_add(index * block_bytes))
    }

    /// The inode table of every group, in the order they lie in.
    ///
    /// Several groups have a copy of the descriptors of all, as they do of the
    /// superblock. A table is where it was when the volume was made, so what one
    /// copy has lost another says.
    fn read_inode_tables<R: Read + Seek>(&self, src: &mut R) -> Vec<InodeTable> {
        let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
        let descriptor_bytes = u64::from(self.descriptor_bytes);
        let mut found = BTreeMap::new();
        let groups = self.group_count().min(MAX_GROUPS);
        for block in self.descriptor_table_copies() {
            if found.len() as u64 == groups {
                break;
            }
            let Some(at) = self.offset_of(block).map(ByteOffset::get) else {
                continue;
            };
            let len = (groups * descriptor_bytes).min(medium_len.saturating_sub(at));
            for (skip, piece) in readable_chunks(src, vec![at], len, SECTOR) {
                let descriptors = piece.chunks_exact(self.descriptor_bytes.into());
                for (group, descriptor) in (skip / descriptor_bytes..).zip(descriptors) {
                    if let Ok(group) = u32::try_from(group)
                        && let Some(table) = self.inode_table(group, descriptor)
                    {
                        found.entry(group).or_insert(table);
                    }
                }
            }
        }
        let mut tables: Vec<InodeTable> = found.into_values().collect();
        tables.sort_unstable();
        tables
    }

    /// First block of each copy of the descriptors, that behind the superblock
    /// that was read before the others.
    fn descriptor_table_copies(&self) -> impl Iterator<Item = u64> {
        let groups = self.group_count();
        let powers = [3, 5, 7].into_iter().flat_map(move |base: u64| {
            let powers = iter::successors(Some(base), move |power| power.checked_mul(base));
            powers.take_while(move |power| *power < groups)
        });
        let copies = [0, 1].into_iter().chain(powers).map(|group| {
            let before = group * u64::from(self.blocks_per_group);
            self.first_data_block() + before + 1
        });
        iter::once(self.first_descriptor_block).chain(copies)
    }

    /// The number of the first inode in `block`, when one of `tables` holds it.
    fn first_inode_in_block(&self, tables: &[InodeTable], block: u64) -> Option<u64> {
        let behind = tables.partition_point(|table| table.first_block <= block);
        let table = tables[..behind].last()?;
        let per_block = self.block_bytes / u64::from(self.inode_bytes);
        let index = (block - table.first_block).checked_mul(per_block)?;
        let per_group = u64::from(self.inodes_per_group);
        // Numbers begin at one.
        (index < per_group).then_some(u64::from(table.group) * per_group + index + 1)
    }

    /// The file an inode describes, if it is one. `place` says where to read a
    /// block of its extent tree.
    fn read_file<R: Read + Seek>(
        &self,
        src: &mut R,
        number: u64,
        raw: &[u8],
        budget: &mut usize,
        place: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<KnownFile> {
        if u16_le(raw, 0)? & MODE_TYPE_MASK != MODE_REGULAR_FILE {
            return None;
        }
        Some(KnownFile {
            name: None,
            folder: None,
            timestamps: Timestamps {
                created: inode_time(raw, 144, 148),
                modified: inode_time(raw, 16, 136),
                deleted: None,
            },
            size: inode_size(raw)?,
            extents: self.read_extents(src, raw, budget, place),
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
    fn read_extents<R: Read + Seek>(
        &self,
        src: &mut R,
        inode: &[u8],
        budget: &mut usize,
        place: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Vec<ByteRange> {
        let volume_bytes = self.block_count * self.block_bytes;
        let size = inode_size(inode).unwrap_or(0).min(volume_bytes);
        let mut tree = ExtentTree {
            content: ExtentBuilder::new(size),
            pending: Vec::new(),
            seen_nodes: BTreeSet::new(),
        };
        let root = inode.get(40..100).unwrap_or_default();
        let depth = u16_le(root, 6).filter(|depth| *depth <= MAX_EXTENT_DEPTH);
        if depth.is_none_or(|depth| tree.add_node(self, root, depth).is_none()) {
            return Vec::new();
        }

        let block_len = usize::try_from(self.block_bytes).unwrap_or(4096);
        while let Some((block, depth)) = tree.pending.pop()
            && !tree.content.is_complete()
            && *budget > 0
            && let Some(at) = place(block)
            && let Some(node) = read_exact_at(src, at.get(), block_len)
            && let Some(entries) = tree.add_node(self, &node, depth)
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
fn name_files(found: &mut [KnownFile], owners: &Owners, block: &[u8], transaction: u32) {
    for DirectoryEntry {
        inode: number,
        name,
        ..
    } in directory_entries(block).unwrap_or_default()
    {
        let after = (
            Bound::Excluded((number, transaction)),
            Bound::Included((number, CURRENT)),
        );
        if let Some((_, &(since, index))) = owners.range(after).next()
            && since <= transaction
            && let Some(file) = found.get_mut(index).filter(|file| file.name.is_none())
        {
            file.name = str::from_utf8(name).ok().map(str::to_owned);
        }
    }
}

/// An entry of a directory.
struct DirectoryEntry<'a> {
    /// The number of the inode that it names.
    inode: u64,
    name: &'a [u8],
    is_directory: bool,
}

/// The entries of a directory block. They cover it, one right behind the other,
/// which no other block in a journal does.
fn directory_entries(block: &[u8]) -> Option<Vec<DirectoryEntry<'_>>> {
    let mut entries = Vec::new();
    let mut rest = block;
    while !rest.is_empty() {
        let entry_len = usize::from(u16_le(rest, 4)?);
        let name_end = 8 + usize::from(*rest.get(6)?);
        if entry_len % 4 != 0 || entry_len < name_end {
            return None;
        }
        entries.push(DirectoryEntry {
            inode: u32_le(rest, 0)?.into(),
            name: rest.get(8..name_end)?,
            is_directory: *rest.get(7)? == ENTRY_TYPE_DIRECTORY,
        });
        rest = rest.get(entry_len..)?;
    }
    Some(entries)
}

/// Whether an inode is that of a file or a directory which exists and has its
/// extents in a tree. Some forty bits have to be right for that, which is more
/// than any other bytes are by chance.
fn has_extents(raw: &[u8]) -> bool {
    let mode = u16_le(raw, 0).map(|mode| mode & MODE_TYPE_MASK);
    let tree = raw.get(40..100).unwrap_or_default();
    let field = |at| u16_le(tree, at).unwrap_or(u16::MAX);
    let (held, room, depth) = (field(2), field(4), field(6));
    mode.is_some_and(|mode| [MODE_DIRECTORY, MODE_REGULAR_FILE].contains(&mode))
        && link_count(raw) > 0
        && field(0) == EXTENT_MAGIC
        && (1..=room).contains(&held)
        && room == EXTENTS_IN_INODE
        && depth <= MAX_EXTENT_DEPTH
}

/// What an inode was given out with. Its number is given out again, and the two
/// together tell a file from every other its volume ever had.
fn generation(raw: &[u8]) -> u32 {
    u32_le(raw, 100).unwrap_or(0)
}

/// How many names an inode has. That of a deleted file has none.
fn link_count(raw: &[u8]) -> u16 {
    u16_le(raw, 26).unwrap_or(0)
}

/// The time in the field at `at` of an inode. Two bits of the one at `more`
/// carry it past 2038.
fn inode_time(raw: &[u8], at: usize, more: usize) -> Option<SystemTime> {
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
fn deletion_time(raw: &[u8]) -> Option<SystemTime> {
    let seconds = u32_le(raw, 12).max(u32_le(raw, 20))?;
    unix_time(Duration::from_secs(seconds.into()))
}

/// The copies of blocks in a journal (jbd2).
///
/// A journal is a log that goes round: transactions follow each other, and new
/// ones take the place of the oldest. A transaction is one or more descriptors,
/// each with the copies of the blocks it lists behind it, and a block that says
/// it is complete.
#[derive(Default)]
struct Journal {
    /// By block, then by transaction.
    copies: Vec<BlockVersion>,
    /// The first and the last of the transactions that followed each other, with
    /// none in between that the log has lost.
    unbroken_runs: Vec<(u32, u32)>,
    /// The first transaction whose changes the volume itself may not have yet.
    /// `None` when it has them all, as after an orderly unmount.
    first_unapplied: Option<u32>,
}

/// A block as a transaction left it.
#[derive(Clone, Copy)]
struct BlockVersion {
    /// Which block of the volume it is.
    block: u64,
    /// The transaction, or [`CURRENT`].
    transaction: u32,
    /// Where the copy lies.
    at: ByteOffset,
}

/// Stands for the last transaction there was, whichever that is.
const CURRENT: u32 = u32::MAX;

impl Journal {
    /// Reads the journal in `blocks`, the first of which is its superblock.
    fn read<R: Read + Seek>(src: &mut R, blocks: &[ByteOffset], block_len: usize) -> Option<Self> {
        let block = read_exact_at(src, blocks.first()?.get(), block_len)?;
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
        let mut listed: Vec<BlockVersion> = Vec::new();
        let mut round = log.iter().chain(log).enumerate();
        while let Some((index, at)) = round.next()
            && (index < log.len() || !listed.is_empty())
        {
            let block = read_exact_at(src, at.get(), block_len);
            let Some(block) = block.filter(|block| u32_be(block, 0) == Some(JBD2_MAGIC)) else {
                continue;
            };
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
                let behind = tagged_blocks(&block, features).into_iter().zip(&mut round);
                listed.extend(behind.map(|(block, (_, &at))| BlockVersion {
                    block,
                    transaction,
                    at,
                }));
            }
        }
        copies.sort_unstable_by_key(|copy| (copy.block, copy.transaction));
        Some(Self {
            copies,
            unbroken_runs: unbroken_runs(&headers),
            first_unapplied: first_not_in_place,
        })
    }

    /// The copies up to that of `block` once `transaction` was complete, and
    /// those after it.
    fn split_after(&self, block: u64, transaction: u32) -> (&[BlockVersion], &[BlockVersion]) {
        let older = |copy: &BlockVersion| (copy.block, copy.transaction) <= (block, transaction);
        self.copies.split_at(self.copies.partition_point(older))
    }

    /// `block` as it was once `transaction` was complete, if the journal has it.
    fn version_at(&self, block: u64, transaction: u32) -> Option<&BlockVersion> {
        let (older, _) = self.split_after(block, transaction);
        older.last().filter(|copy| copy.block == block)
    }

    /// Where `block` is as it is today: in its place, which `place` says, unless
    /// a replay would write it.
    fn current_offset(
        &self,
        block: u64,
        place: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<ByteOffset> {
        let last = self.version_at(block, CURRENT);
        let first = self.first_unapplied.unwrap_or(CURRENT);
        match last.filter(|copy| copy.transaction >= first) {
            Some(copy) => Some(copy.at),
            None => place(block),
        }
    }

    /// The transactions in which `state` is what the block was or was to become,
    /// up to the one that changed it next. They end where the log has lost some,
    /// on either side.
    fn lifetime(&self, state: BlockVersion) -> Range<u32> {
        let (_, newer) = self.split_after(state.block, state.transaction);
        let next = newer.first().filter(|copy| copy.block == state.block);
        let run = self
            .unbroken_runs
            .partition_point(|run| run.1 < state.transaction);
        let (first, last) = *self
            .unbroken_runs
            .get(run)
            .or(self.unbroken_runs.last())
            .unwrap_or(&(0, 0));
        let changed = next.map_or(CURRENT, |copy| copy.transaction);
        first..changed.min(last.saturating_add(1))
    }

    /// Every block the journal has a copy of, as it is today and then as the
    /// copies have it, the newest first.
    ///
    /// `place` says where a block belongs.
    fn versions(&self, place: impl Fn(u64) -> Option<ByteOffset>) -> Vec<BlockVersion> {
        let of_one_block = self.copies.chunk_by(|one, next| one.block == next.block);
        let mut states: Vec<BlockVersion> = of_one_block
            .filter_map(|copies| {
                let block = copies.first()?.block;
                Some(BlockVersion {
                    block,
                    transaction: CURRENT,
                    at: self.current_offset(block, &place)?,
                })
            })
            .collect();
        states.extend(&self.copies);
        states.sort_by_key(|state| (Reverse(state.transaction), state.at));
        states
    }
}

/// The transactions of a log, as [`Journal::unbroken_runs`] has them. `headers` are the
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
fn tagged_blocks(block: &[u8], features: u32) -> Vec<u64> {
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
    content: ExtentBuilder,
    /// Blocks of the nodes still to read and the depth each must state, the
    /// next one last.
    pending: Vec<(u64, u16)>,
    /// Every block some node has named as another.
    seen_nodes: BTreeSet<u64>,
}

impl ExtentTree {
    /// Takes the entries of one node: extents at the bottom, more nodes above
    /// it. Returns how many there were, or `None` when `node` is no extent node
    /// of that depth.
    fn add_node(&mut self, fs: &Ext4, node: &[u8], depth: u16) -> Option<usize> {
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
                if self.seen_nodes.insert(block) {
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
                .append_at(at, ByteRange::new(fs.offset_of(block)?, bytes));
        }
        self.pending[listed..].reverse();
        Some(entries.len())
    }
}

/// Bytes of content an inode states.
fn inode_size(inode: &[u8]) -> Option<u64> {
    Some(u64::from(u32_le(inode, 4)?) | (u64::from(u32_le(inode, 108)?) << 32))
}
