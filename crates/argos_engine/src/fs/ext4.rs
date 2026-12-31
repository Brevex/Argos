use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::iter;
use std::mem;
use std::ops::{Bound, ControlFlow, Range};
use std::time::{Duration, SystemTime};

use super::{
    ExtentBuilder, Files, FsKind, KnownFile, MAX_FILES_PER_VOLUME, MAX_ITEMS_IN_MEMORY, Origin,
    PathInterner, SECTOR, Volume, WINDOW_OVERLAP_BYTES, array, for_each_block, join_halves,
    read_exact_at, read_zero_filled, readable_chunks, u16_le, u32_be, u32_le, unix_time,
    valid_prefix,
};
use crate::finding::{ByteOffset, ByteRange, Confidence, Spans, Timestamps};

const SUPERBLOCK_MAGIC: u16 = 0xEF53;

pub(super) const SUPERBLOCK_OFFSET: u64 = 1024;

const INCOMPAT_64BIT: u32 = 0x80;

const SUPERBLOCK_BYTES: usize = 1024;

const MAX_LOG_BLOCK_BYTES: u32 = 6;
const MIN_INODE_BYTES: u16 = 128;
const MAX_INODE_BYTES: u16 = 4096;

const GROUP_BLOCK_UNINIT: u16 = 0x2;
const GROUP_INODE_ZEROED: u16 = 0x4;

const ROOT_INODE: u32 = 2;
const JOURNAL_INODE: u32 = 8;
const FIRST_USER_INODE: u64 = 11;

const MODE_TYPE_MASK: u16 = 0xF000;
const MODE_DIRECTORY: u16 = 0x4000;
const MODE_REGULAR_FILE: u16 = 0x8000;

const ENTRY_TYPE_DIRECTORY: u8 = 2;

const EXTENT_MAGIC: u16 = 0xF30A;

const MAX_EXTENT_DEPTH: u16 = 5;

const EXTENT_ENTRY_BYTES: usize = 12;

const EXTENTS_IN_INODE: u16 = 4;

const BASE_INODE_BYTES: usize = 128;
const INODE_SIZE_LOW_AT: usize = 4;
const INODE_SIZE_HIGH_AT: usize = 108;
const INODE_EXTENT_ROOT: Range<usize> = 40..100;

const MAX_INITIALIZED_EXTENT_BLOCKS: u16 = 32_768;

const JBD2_MAGIC: u32 = 0xC03B_3998;
const JBD2_HEADER_BYTES: usize = 12;

const JBD2_DESCRIPTOR: u32 = 1;
const JBD2_SUPERBLOCK_V1: u32 = 3;
const JBD2_SUPERBLOCK_V2: u32 = 4;

const JBD2_64BIT: u32 = 0x2;
const JBD2_CSUM_V2: u32 = 0x8;
const JBD2_CSUM_V3: u32 = 0x10;

const JBD2_FLAG_SAME_UUID: u32 = 2;
const JBD2_FLAG_LAST_TAG: u32 = 8;

const MAX_JOURNAL_BLOCKS: usize = 1 << 20;

const MAX_GROUPS: u64 = 1 << 20;

const MAX_EXTENT_ENTRIES_READ: usize = 1 << 22;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ext4 {
    start: ByteOffset,
    block_bytes: u64,
    block_count: u64,
    first_data_block: u64,
    blocks_per_group: u32,
    inodes_per_group: u32,
    inode_bytes: u16,
    uuid: [u8; 16],
    formatted: Option<SystemTime>,
    first_descriptor_block: u64,
    descriptor_bytes: u16,
    journal_inode: u32,
    journal_inode_backup: [u8; BASE_INODE_BYTES],
}

impl Ext4 {
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let raw = read_exact_at(src, anchor.get(), SUPERBLOCK_BYTES)?;
        let volume = Self::from_superblock(&raw, anchor)?;
        let mut entries_left = MAX_EXTENT_ENTRIES_READ;
        let may_be_journaled_copy = volume.is_from_primary_superblock();
        let is_there = volume.has_root_directory(src)
            || volume.locate_journal(src, &mut entries_left).is_some()
            || !may_be_journaled_copy && volume.has_inode_in_sample(src);
        is_there.then_some(volume)
    }

    #[must_use]
    pub fn from_superblock(raw: &[u8], at: ByteOffset) -> Option<Self> {
        if u16_le(raw, 56)? != SUPERBLOCK_MAGIC {
            return None;
        }
        let log_block_bytes = u32_le(raw, 24).filter(|log| *log <= MAX_LOG_BLOCK_BYTES)?;
        let block_bytes = 1024 << log_block_bytes;
        let has_64bit_fields = u32_le(raw, 96)? & INCOMPAT_64BIT != 0;
        let (block_count_high, descriptor_bytes) = if has_64bit_fields {
            let bytes = u16_le(raw, 254).filter(|bytes| (64..=1024).contains(bytes))?;
            (u32_le(raw, 336)?, bytes)
        } else {
            (0, 32)
        };

        let first_data_block = u64::from(u32_le(raw, 20)?);
        let blocks_per_group = u32_le(raw, 32)?;
        let group = u64::from(u16_le(raw, 90)?);
        let group_block = first_data_block + group * u64::from(blocks_per_group);
        let from_start = if group == 0 {
            SUPERBLOCK_OFFSET
        } else {
            group_block * block_bytes
        };
        let formatted = Duration::from_secs(join_halves(u32_le(raw, 264)?, *raw.get(630)?));
        let journal_inode = u32_le(raw, 224).filter(|number| *number != 0);
        let volume = Self {
            start: ByteOffset::new(at.get().checked_sub(from_start)?),
            block_bytes,
            block_count: join_halves(u32_le(raw, 4)?, block_count_high),
            first_data_block,
            blocks_per_group,
            inodes_per_group: u32_le(raw, 40)?,
            inode_bytes: u16_le(raw, 88)?.max(MIN_INODE_BYTES),
            uuid: array(raw, 104)?,
            formatted: unix_time(formatted),
            first_descriptor_block: group_block + 1,
            descriptor_bytes,
            journal_inode: journal_inode.unwrap_or(JOURNAL_INODE),
            journal_inode_backup: journal_inode_backup(raw)?,
        };
        volume.is_consistent(u32_le(raw, 0)?).then_some(volume)
    }

    pub(super) fn is_journaled_superblock(raw: &[u8], at: ByteOffset) -> bool {
        let primary = Self::from_superblock(raw, at).filter(Self::is_from_primary_superblock);
        let Some(volume) = primary else {
            return false;
        };
        let descriptor_at = volume.first_descriptor_block * volume.block_bytes - SUPERBLOCK_OFFSET;
        let from = usize::try_from(descriptor_at).unwrap_or(usize::MAX);
        let to = from.saturating_add(volume.descriptor_bytes.into());
        let descriptor = raw.get(from..to).and_then(GroupDescriptor::parse);
        let table = descriptor.and_then(|descriptor| volume.inode_table(0, &descriptor));
        let is_always_in_window = to <= WINDOW_OVERLAP_BYTES;
        is_always_in_window && table.is_none()
    }

    #[must_use]
    pub fn is_same_volume(&self, other: &Self) -> bool {
        let has_uuid = self.uuid != [0; 16];
        has_uuid && self.uuid == other.uuid && self.start == other.start
    }

    #[must_use]
    pub fn volume(&self) -> Volume {
        Volume {
            formatted: self.formatted,
            ..Volume::residual(
                FsKind::Ext4,
                self.start,
                self.volume_bytes(),
                self.block_bytes,
            )
        }
    }

    pub fn recover_deleted<R: Read + Seek>(&self, src: &mut R, origin: Origin) -> Files {
        let mut entries_left = MAX_EXTENT_ENTRIES_READ;
        let journal = self
            .locate_journal(src, &mut entries_left)
            .and_then(|blocks| Journal::read(src, &blocks, self.block_len()))
            .unwrap_or_default();
        let tables = self.read_inode_tables(src);
        let deleted = self.read_deleted_files(src, &journal, &tables, &mut entries_left);
        let relevant = match origin {
            Origin::Current => Spans::from_iter([self.volume().range]),
            Origin::Residual => deleted
                .iter()
                .flat_map(|file| file.extents.iter().copied())
                .collect(),
        };
        Files {
            in_use: self.read_space_in_use(src, &journal, &tables, &relevant),
            existing: self.read_existing_files(src, &tables),
            deleted,
        }
    }
}

impl Ext4 {
    fn is_consistent(&self, inode_count: u32) -> bool {
        let bitmap_capacity = 1..=self.block_bytes * 8;
        self.first_data_block == u64::from(self.block_bytes == SUPERBLOCK_OFFSET)
            && bitmap_capacity.contains(&self.blocks_per_group.into())
            && bitmap_capacity.contains(&self.inodes_per_group.into())
            && self.inode_bytes <= MAX_INODE_BYTES
            && self.inode_bytes.is_power_of_two()
            && self.inode_table_bytes() <= self.group_bytes()
            && self.block_count.checked_mul(self.block_bytes).is_some()
            && inode_count > 0
            && self.group_count().checked_mul(self.inodes_per_group.into())
                == Some(inode_count.into())
    }

    const fn is_from_primary_superblock(&self) -> bool {
        self.first_descriptor_block == self.first_data_block + 1
    }

    const fn volume_bytes(&self) -> u64 {
        self.block_count * self.block_bytes
    }

    fn block_len(&self) -> usize {
        usize::try_from(self.block_bytes).unwrap_or(usize::MAX)
    }

    fn offset_of(&self, block: u64) -> Option<ByteOffset> {
        self.start.checked_add(block.checked_mul(self.block_bytes)?)
    }

    fn block_offsets(&self, extent: ByteRange) -> impl Iterator<Item = ByteOffset> + use<> {
        let block_bytes = self.block_bytes;
        let blocks = 0..extent.len / block_bytes;
        blocks.filter_map(move |index| extent.start.checked_add(index * block_bytes))
    }

    fn group_count(&self) -> u64 {
        let blocks = self.block_count.saturating_sub(self.first_data_block);
        blocks.div_ceil(self.blocks_per_group.into())
    }

    fn first_block_of(&self, group: u64) -> u64 {
        self.first_data_block + group * u64::from(self.blocks_per_group)
    }

    fn first_inode_of(&self, group: u64) -> u64 {
        group * u64::from(self.inodes_per_group) + 1
    }

    fn group_bytes(&self) -> u64 {
        u64::from(self.blocks_per_group) * self.block_bytes
    }

    fn inode_table_bytes(&self) -> u64 {
        u64::from(self.inodes_per_group) * u64::from(self.inode_bytes)
    }
}

fn journal_inode_backup(superblock: &[u8]) -> Option<[u8; BASE_INODE_BYTES]> {
    let mut inode = [0; BASE_INODE_BYTES];
    inode[INODE_EXTENT_ROOT].copy_from_slice(superblock.get(268..328)?);
    inode[INODE_SIZE_HIGH_AT..][..4].copy_from_slice(superblock.get(328..332)?);
    inode[INODE_SIZE_LOW_AT..][..4].copy_from_slice(superblock.get(332..336)?);
    Some(inode)
}

struct GroupDescriptor {
    block_bitmap: u64,
    inode_bitmap: u64,
    inode_table: u64,
    free_blocks: u32,
    unused_inodes: u32,
    flags: u16,
}

impl GroupDescriptor {
    fn parse(raw: &[u8]) -> Option<Self> {
        let block = |at| {
            let high = u32_le(raw, at + 32).unwrap_or(0);
            Some(join_halves(u32_le(raw, at)?, high))
        };
        let count = |low_at, high_at| {
            let high = u16_le(raw, high_at).unwrap_or(0);
            Some(u32::from(u16_le(raw, low_at)?) | u32::from(high) << 16)
        };
        Some(Self {
            block_bitmap: block(0)?,
            inode_bitmap: block(4)?,
            inode_table: block(8)?,
            free_blocks: count(12, 44)?,
            unused_inodes: count(28, 50)?,
            flags: u16_le(raw, 18)?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct InodeTable {
    first_block: u64,
    group: u64,
    written_inodes: u32,
}

impl Ext4 {
    fn descriptor_table_copies(&self) -> impl Iterator<Item = u64> {
        let group_count = self.group_count();
        let powers = [3, 5, 7].into_iter().flat_map(move |base: u64| {
            let powers = iter::successors(Some(base), move |power| power.checked_mul(base));
            powers.take_while(move |power| *power < group_count)
        });
        let groups_with_copy = [0, 1].into_iter().chain(powers);
        let copies = groups_with_copy.map(|group| self.first_block_of(group) + 1);
        iter::once(self.first_descriptor_block).chain(copies)
    }

    fn read_descriptor<R: Read + Seek>(
        &self,
        src: &mut R,
        group: u64,
        locate: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<GroupDescriptor> {
        let from_first = group.checked_mul(self.descriptor_bytes.into())?;
        let block = locate(self.first_descriptor_block + from_first / self.block_bytes)?;
        let at = block.checked_add(from_first % self.block_bytes)?;
        let raw = read_exact_at(src, at.get(), self.descriptor_bytes.into())?;
        GroupDescriptor::parse(&raw)
    }

    fn read_inode_tables<R: Read + Seek>(&self, src: &mut R) -> Vec<InodeTable> {
        let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
        let descriptor_bytes = u64::from(self.descriptor_bytes);
        let group_count = self.group_count().min(MAX_GROUPS);
        let mut tables = BTreeMap::new();
        for block in self.descriptor_table_copies() {
            if tables.len() as u64 == group_count {
                break;
            }
            let Some(at) = self.offset_of(block).map(ByteOffset::get) else {
                continue;
            };
            let len = (group_count * descriptor_bytes).min(medium_len.saturating_sub(at));
            for (skip, chunk) in readable_chunks(src, vec![at], len, SECTOR) {
                let descriptors = chunk.chunks_exact(self.descriptor_bytes.into());
                for (group, raw) in (skip / descriptor_bytes..).zip(descriptors) {
                    if let Some(descriptor) = GroupDescriptor::parse(raw)
                        && let Some(table) = self.inode_table(group, &descriptor)
                    {
                        tables.entry(group).or_insert(table);
                    }
                }
            }
        }
        let mut tables: Vec<InodeTable> = tables.into_values().collect();
        tables.sort_unstable();
        tables
    }

    fn inode_table(&self, group: u64, descriptor: &GroupDescriptor) -> Option<InodeTable> {
        let first = descriptor.inode_table;
        let blocks = self.inode_table_bytes().div_ceil(self.block_bytes);
        let end = first.checked_add(blocks)?;
        let may_be_bitmap =
            |block: u64| (1..self.block_count).contains(&block) && !(first..end).contains(&block);
        let is_valid = first > 0
            && end <= self.block_count
            && may_be_bitmap(descriptor.block_bitmap)
            && may_be_bitmap(descriptor.inode_bitmap)
            && descriptor.block_bitmap != descriptor.inode_bitmap;
        let is_zeroed = descriptor.flags & GROUP_INODE_ZEROED != 0;
        let unwritten = if is_zeroed {
            0
        } else {
            descriptor.unused_inodes
        };
        is_valid.then_some(InodeTable {
            first_block: first,
            group,
            written_inodes: self.inodes_per_group.saturating_sub(unwritten),
        })
    }

    fn unwritten_range(&self, table: &InodeTable) -> Option<ByteRange> {
        let written_bytes = u64::from(table.written_inodes) * u64::from(self.inode_bytes);
        let written_bytes = written_bytes.next_multiple_of(self.block_bytes);
        let table_bytes = self.inode_table_bytes().next_multiple_of(self.block_bytes);
        let start = self
            .offset_of(table.first_block)?
            .checked_add(written_bytes)?;
        Some(ByteRange::new(start, table_bytes - written_bytes))
    }

    fn read_block_bitmap<R: Read + Seek>(
        &self,
        src: &mut R,
        group: u64,
        locate: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<Vec<u8>> {
        let descriptor = self.read_descriptor(src, group, &locate)?;
        if descriptor.flags & GROUP_BLOCK_UNINIT != 0 {
            return None;
        }
        let blocks_per_group = u64::from(self.blocks_per_group);
        let bitmap_bytes = usize::try_from(blocks_per_group.div_ceil(8)).ok()?;
        let at = locate(descriptor.block_bitmap)?;
        let mut bitmap = read_exact_at(src, at.get(), bitmap_bytes)?;

        let blocks_left = self.block_count.saturating_sub(self.first_block_of(group));
        let blocks = blocks_left.min(blocks_per_group);
        bitmap.truncate(usize::try_from(blocks.div_ceil(8)).ok()?);
        if let Some(last) = bitmap.last_mut().filter(|_| blocks % 8 != 0) {
            *last &= (1 << (blocks % 8)) - 1;
        }
        let used: u64 = bitmap.iter().map(|byte| u64::from(byte.count_ones())).sum();
        let matches_descriptor = used + u64::from(descriptor.free_blocks) == blocks;
        matches_descriptor.then_some(bitmap)
    }

    fn read_space_in_use<R: Read + Seek>(
        &self,
        src: &mut R,
        journal: &Journal,
        tables: &[InodeTable],
        relevant: &Spans,
    ) -> Spans {
        let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
        let group_bytes = self.group_bytes();
        let first_group = self.start.get() + self.first_data_block * self.block_bytes;

        let mut marked = Spans::default();
        let mut at = relevant.next_covered(first_group);
        while at < medium_len {
            let group = (at - first_group) / group_bytes;
            if group >= MAX_GROUPS {
                break;
            }
            let start = first_group + group * group_bytes;
            let locate = |block| journal.current_offset(block, |block| self.offset_of(block));
            if let Some(bitmap) = self.read_block_bitmap(src, group, locate) {
                marked.insert_bitmap(start, self.block_bytes, &bitmap);
            }
            at = relevant.next_covered(start + group_bytes);
        }

        let unwritten: Spans = tables
            .iter()
            .filter_map(|table| self.unwritten_range(table))
            .collect();
        marked
            .runs()
            .flat_map(|run| unwritten.gaps_in(run))
            .map(ByteRange::from)
            .collect()
    }
}

struct Inode<'a> {
    number: u64,
    raw: &'a [u8],
}

type InodeId = (u64, u32);

impl<'a> Inode<'a> {
    fn new(number: u32, raw: &'a [u8]) -> Self {
        let number = number.into();
        Self { number, raw }
    }

    fn id(&self) -> InodeId {
        let generation = u32_le(self.raw, 100).unwrap_or(0);
        (self.number, generation)
    }

    fn has_type(&self, mode_type: u16) -> bool {
        let mode = u16_le(self.raw, 0);
        mode.is_some_and(|mode| mode & MODE_TYPE_MASK == mode_type)
    }

    fn is_directory(&self) -> bool {
        self.has_type(MODE_DIRECTORY)
    }

    fn is_regular_file(&self) -> bool {
        self.has_type(MODE_REGULAR_FILE)
    }

    fn link_count(&self) -> u16 {
        u16_le(self.raw, 26).unwrap_or(0)
    }

    fn size(&self) -> Option<u64> {
        let low = u32_le(self.raw, INODE_SIZE_LOW_AT)?;
        Some(join_halves(low, u32_le(self.raw, INODE_SIZE_HIGH_AT)?))
    }

    fn time(&self, seconds_at: usize, epoch_bits_at: usize) -> Option<SystemTime> {
        let extra_bytes = u16_le(self.raw, BASE_INODE_BYTES).unwrap_or(0);
        let used_bytes = BASE_INODE_BYTES + usize::from(extra_bytes);
        let field = |at: usize| {
            let is_used = at < BASE_INODE_BYTES || at + 4 <= used_bytes;
            u32_le(self.raw, at).filter(|_| is_used)
        };
        let seconds = i64::from(field(seconds_at)?.cast_signed());
        let epoch = i64::from(field(epoch_bits_at).unwrap_or(0) & 0b11);
        let since_1970 = u64::try_from(seconds + (epoch << 32)).ok()?;
        unix_time(Duration::from_secs(since_1970))
    }

    fn deletion_time(&self) -> Option<SystemTime> {
        let changed = u32_le(self.raw, 12);
        let deleted_or_next_orphan = u32_le(self.raw, 20);
        let last = changed.max(deleted_or_next_orphan)?;
        unix_time(Duration::from_secs(last.into()))
    }

    fn extent_root(&self) -> &'a [u8] {
        self.raw.get(INODE_EXTENT_ROOT).unwrap_or_default()
    }

    fn is_live_with_extents(&self) -> bool {
        let root = self.extent_root();
        let field = |at| u16_le(root, at).unwrap_or(u16::MAX);
        let (magic, entries, capacity, depth) = (field(0), field(2), field(4), field(6));
        (self.is_directory() || self.is_regular_file())
            && self.link_count() > 0
            && magic == EXTENT_MAGIC
            && capacity == EXTENTS_IN_INODE
            && (1..=capacity).contains(&entries)
            && depth <= MAX_EXTENT_DEPTH
    }
}

impl Ext4 {
    fn has_root_directory<R: Read + Seek>(&self, src: &mut R) -> bool {
        self.read_inode(src, ROOT_INODE).is_some_and(|raw| {
            let root = Inode::new(ROOT_INODE, &raw);
            root.is_directory() && root.link_count() >= 2
        })
    }

    fn has_inode_in_sample<R: Read + Seek>(&self, src: &mut R) -> bool {
        const SAMPLED_TABLES: usize = 16;
        const SAMPLED_BYTES: usize = 16 * 1024;

        let tables = self.read_inode_tables(src);
        let step = tables.len().div_ceil(SAMPLED_TABLES).max(1);
        tables.iter().step_by(step).any(|table| {
            let at = self.offset_of(table.first_block);
            let sample = at.and_then(|at| read_exact_at(src, at.get(), SAMPLED_BYTES));
            sample.is_some_and(|sample| {
                self.inodes_in(&sample, self.first_inode_of(table.group))
                    .any(|inode| inode.is_live_with_extents())
            })
        })
    }

    fn read_inode<R: Read + Seek>(&self, src: &mut R, number: u32) -> Option<Vec<u8>> {
        let index = number.checked_sub(1)?;
        let group = u64::from(index / self.inodes_per_group);
        let index_in_group = u64::from(index % self.inodes_per_group);
        let descriptor = self.read_descriptor(src, group, |block| self.offset_of(block))?;
        let table = self.inode_table(group, &descriptor)?;
        let from_start = index_in_group * u64::from(self.inode_bytes);
        let at = self.offset_of(table.first_block)?.checked_add(from_start)?;
        read_exact_at(src, at.get(), self.inode_bytes.into())
    }

    fn inodes_in<'a>(
        &self,
        raw: &'a [u8],
        first_number: u64,
    ) -> impl Iterator<Item = Inode<'a>> + use<'a> {
        let inodes = raw.chunks_exact(self.inode_bytes.into());
        (first_number..)
            .zip(inodes)
            .map(|(number, raw)| Inode { number, raw })
    }

    fn first_inode_in(&self, tables: &[InodeTable], block: u64) -> Option<u64> {
        let behind = tables.partition_point(|table| table.first_block <= block);
        let table = tables[..behind].last()?;
        let inodes_per_block = self.block_bytes / u64::from(self.inode_bytes);
        let index = (block - table.first_block).checked_mul(inodes_per_block)?;
        let is_in_table = index < self.inodes_per_group.into();
        is_in_table.then(|| self.first_inode_of(table.group) + index)
    }

    fn for_each_inode<R: Read + Seek>(
        &self,
        src: &mut R,
        tables: &[InodeTable],
        mut visit: impl FnMut(&mut R, Inode<'_>) -> ControlFlow<()>,
    ) {
        const CHUNK_BYTES: usize = 1024 * 1024;

        let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
        let inodes_per_chunk = (CHUNK_BYTES / usize::from(self.inode_bytes)) as u64;
        let mut read_until = 0;
        for table in tables {
            let at = self.offset_of(table.first_block).map(ByteOffset::get);
            let Some(at) = at.filter(|at| *at >= read_until) else {
                continue;
            };
            read_until = at.saturating_add(self.inode_table_bytes()).min(medium_len);
            let mut first_number = self.first_inode_of(table.group);
            for from in (at..read_until).step_by(CHUNK_BYTES) {
                let len = (read_until - from).min(CHUNK_BYTES as u64);
                let chunk = read_zero_filled(src, from, len);
                for inode in self.inodes_in(&chunk, first_number) {
                    if visit(src, inode).is_break() {
                        return;
                    }
                }
                first_number += inodes_per_chunk;
            }
        }
    }

    fn read_file<R: Read + Seek>(
        &self,
        src: &mut R,
        inode: &Inode<'_>,
        entries_left: &mut usize,
        locate: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<KnownFile> {
        if !inode.is_regular_file() {
            return None;
        }
        Some(KnownFile {
            name: None,
            folder: None,
            timestamps: Timestamps {
                created: inode.time(144, 148),
                modified: inode.time(16, 136),
                deleted: None,
            },
            size: inode.size()?,
            extents: self.read_extents(src, inode, entries_left, locate),
            confidence: Confidence::JournalResidue,
            source_object: Some(inode.number),
        })
    }

    fn read_extents<R: Read + Seek>(
        &self,
        src: &mut R,
        inode: &Inode<'_>,
        entries_left: &mut usize,
        locate: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Vec<ByteRange> {
        let size = inode.size().unwrap_or(0).min(self.volume_bytes());
        let mut tree = ExtentTree {
            content: ExtentBuilder::new(size),
            pending: Vec::new(),
            seen_nodes: BTreeSet::new(),
        };
        let root = inode.extent_root();
        let depth = u16_le(root, 6).filter(|depth| *depth <= MAX_EXTENT_DEPTH);
        if depth.is_none_or(|depth| tree.add_node(self, root, depth).is_none()) {
            return Vec::new();
        }

        while let Some((block, depth)) = tree.pending.pop()
            && !tree.content.is_complete()
            && *entries_left > 0
            && let Some(at) = locate(block)
            && let Some(node) = read_exact_at(src, at.get(), self.block_len())
            && let Some(entry_count) = tree.add_node(self, &node, depth)
        {
            *entries_left = entries_left.saturating_sub(entry_count + 1);
        }
        tree.content.extents
    }
}

struct ExtentTree {
    content: ExtentBuilder,
    pending: Vec<(u64, u16)>,
    seen_nodes: BTreeSet<u64>,
}

impl ExtentTree {
    fn add_node(&mut self, fs: &Ext4, node: &[u8], depth: u16) -> Option<usize> {
        if u16_le(node, 0)? != EXTENT_MAGIC || u16_le(node, 6)? != depth {
            return None;
        }
        let entry_count = usize::from(u16_le(node, 2)?);
        let (entries, _) = node
            .get(EXTENT_ENTRY_BYTES..)?
            .as_chunks::<EXTENT_ENTRY_BYTES>();
        let entries = &entries[..entry_count.min(entries.len())];
        let first_child = self.pending.len();
        for entry in entries {
            if depth == 0 {
                self.add_extent(fs, entry)?;
                continue;
            }
            let child = join_halves(u32_le(entry, 4)?, u16_le(entry, 8)?);
            if self.seen_nodes.insert(child) {
                self.pending.push((child, depth - 1));
            }
        }
        self.pending[first_child..].reverse();
        Some(entries.len())
    }

    fn add_extent(&mut self, fs: &Ext4, entry: &[u8]) -> Option<()> {
        let blocks = u16_le(entry, 4)?;
        if blocks <= MAX_INITIALIZED_EXTENT_BLOCKS {
            let from_start = u64::from(u32_le(entry, 0)?) * fs.block_bytes;
            let first = join_halves(u32_le(entry, 8)?, u16_le(entry, 6)?);
            let len = u64::from(blocks) * fs.block_bytes;
            let extent = ByteRange::new(fs.offset_of(first)?, len);
            self.content.append_at(from_start, extent);
        }
        Some(())
    }
}

impl Ext4 {
    fn read_existing_files<R: Read + Seek>(
        &self,
        src: &mut R,
        tables: &[InodeTable],
    ) -> Vec<KnownFile> {
        let mut entries_left = MAX_EXTENT_ENTRIES_READ;
        let locate = |block| self.offset_of(block);
        let mut listing = Listing::new();
        self.for_each_inode(src, tables, |src, inode| {
            if inode.link_count() == 0 {
                return ControlFlow::Continue(());
            }
            if inode.is_directory() {
                for extent in self.read_extents(src, &inode, &mut entries_left, locate) {
                    let blocks = self.block_offsets(extent).map(|at| (at, inode.number));
                    listing.directory_blocks.extend(blocks);
                }
            } else if inode.number >= FIRST_USER_INODE
                && let Some(file) = self.read_file(src, &inode, &mut entries_left, locate)
                && file.size > 0
            {
                let file = KnownFile {
                    confidence: Confidence::FsMetadata,
                    ..file
                };
                listing.files.push(ListedFile { file, parent: None });
            }
            if listing.is_full() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        listing.read_directories(src, self.block_len());
        listing.into_files()
    }
}

struct Listing {
    files: Vec<ListedFile>,
    directory_blocks: Vec<(ByteOffset, u64)>,
    folders: BTreeMap<u64, Folder>,
}

struct ListedFile {
    file: KnownFile,
    parent: Option<u64>,
}

struct Folder {
    name: String,
    parent: u64,
}

impl Listing {
    fn new() -> Self {
        let parent = u64::from(ROOT_INODE);
        let name = String::new();
        Self {
            files: Vec::new(),
            directory_blocks: Vec::new(),
            folders: BTreeMap::from([(parent, Folder { name, parent })]),
        }
    }

    const fn is_full(&self) -> bool {
        self.files.len() >= MAX_FILES_PER_VOLUME
            || self.directory_blocks.len() >= MAX_ITEMS_IN_MEMORY
    }

    fn read_directories<R: Read + Seek>(&mut self, src: &mut R, block_len: usize) {
        self.files
            .sort_unstable_by_key(|listed| listed.file.source_object);
        let mut blocks = mem::take(&mut self.directory_blocks);
        blocks.sort_unstable();
        blocks.dedup_by_key(|(at, _)| *at);
        let places: Vec<ByteOffset> = blocks.iter().map(|(at, _)| *at).collect();
        for_each_block(src, &places, block_len, |at, block| {
            if let Ok(index) = blocks.binary_search_by_key(&at, |(at, _)| *at) {
                let (_, directory) = blocks[index];
                self.add_directory_block(directory, block);
            }
        });
    }

    fn add_directory_block(&mut self, directory: u64, block: &[u8]) {
        let entries = parse_directory_block(block).unwrap_or_default();
        let itself = entries.first().filter(|entry| entry.name == b".");
        if itself.is_some_and(|itself| itself.inode != directory) {
            return;
        }
        for entry in entries {
            if let Ok(name) = str::from_utf8(entry.name) {
                self.add_entry(directory, name, &entry);
            }
        }
    }

    fn add_entry(&mut self, directory: u64, name: &str, entry: &DirectoryEntry<'_>) {
        let inode_of = |listed: &ListedFile| listed.file.source_object;
        let index = self
            .files
            .binary_search_by_key(&Some(entry.inode), inode_of);
        if let Ok(index) = index {
            let ListedFile { file, parent } = &mut self.files[index];
            if file.name.is_none() {
                file.name = Some(name.to_owned());
                *parent = Some(directory);
            }
        } else if entry.is_directory
            && !matches!(name, "." | "..")
            && self.folders.len() < MAX_FILES_PER_VOLUME
        {
            let folder = self.folders.entry(entry.inode);
            folder.or_insert_with(|| Folder {
                name: name.to_owned(),
                parent: directory,
            });
        }
    }

    fn into_files(self) -> Vec<KnownFile> {
        let mut paths = PathInterner::default();
        let mut path_of = |folder: u64| {
            paths.resolve(&folder, |number| {
                let Folder { name, parent } = self.folders.get(number)?;
                Some((name.as_str(), *parent))
            })
        };
        self.files
            .into_iter()
            .map(|ListedFile { file, parent }| KnownFile {
                folder: parent.and_then(&mut path_of),
                ..file
            })
            .collect()
    }
}

struct DirectoryEntry<'a> {
    inode: u64,
    name: &'a [u8],
    is_directory: bool,
}

fn parse_directory_block(block: &[u8]) -> Option<Vec<DirectoryEntry<'_>>> {
    let mut entries = Vec::new();
    let mut rest = block;
    while !rest.is_empty() {
        let entry_len = usize::from(u16_le(rest, 4)?);
        let name_end = 8 + usize::from(*rest.get(6)?);
        if entry_len % 4 != 0 || entry_len < name_end {
            return None;
        }
        let (entry, after) = rest.split_at_checked(entry_len)?;
        entries.push(DirectoryEntry {
            inode: u32_le(entry, 0)?.into(),
            name: entry.get(8..name_end)?,
            is_directory: *entry.get(7)? == ENTRY_TYPE_DIRECTORY,
        });
        rest = after;
    }
    Some(entries)
}

impl Ext4 {
    fn locate_journal<R: Read + Seek>(
        &self,
        src: &mut R,
        entries_left: &mut usize,
    ) -> Option<Vec<ByteOffset>> {
        let in_table = self.read_inode(src, self.journal_inode);
        let candidates = [Some(self.journal_inode_backup.to_vec()), in_table];
        candidates.into_iter().flatten().find_map(|raw| {
            let inode = Inode::new(self.journal_inode, &raw);
            let extents =
                self.read_extents(src, &inode, entries_left, |block| self.offset_of(block));
            let blocks: Vec<ByteOffset> = valid_prefix(src, extents)
                .into_iter()
                .flat_map(|extent| self.block_offsets(extent))
                .take(MAX_JOURNAL_BLOCKS)
                .collect();
            let head = ControlBlock::read(src, *blocks.first()?, JBD2_HEADER_BYTES)?;
            let is_superblock = matches!(head.kind, JBD2_SUPERBLOCK_V1 | JBD2_SUPERBLOCK_V2);
            is_superblock.then_some(blocks)
        })
    }

    fn read_deleted_files<R: Read + Seek>(
        &self,
        src: &mut R,
        journal: &Journal,
        tables: &[InodeTable],
        entries_left: &mut usize,
    ) -> Vec<KnownFile> {
        let mut deleted = DeletedFiles::default();
        let versions = journal.versions_newest_first(|block| self.offset_of(block));
        let (inode_blocks, other_blocks): (Vec<_>, Vec<_>) = versions
            .into_iter()
            .partition(|version| self.first_inode_in(tables, version.block).is_some());
        for version in inode_blocks {
            let Some(first_number) = self.first_inode_in(tables, version.block) else {
                continue;
            };
            let Some(block) = read_exact_at(src, version.at.get(), self.block_len()) else {
                continue;
            };
            let locate_as_of_version = |block| {
                let copy = journal.version_at(block, version.transaction);
                copy.map(|copy| copy.at).or_else(|| self.offset_of(block))
            };
            for inode in self.inodes_in(&block, first_number) {
                deleted.note_link_count(&inode, version.transaction == CURRENT);
                if !deleted.settled.contains(&inode.id())
                    && let Some(file) =
                        self.read_file(src, &inode, entries_left, locate_as_of_version)
                    && !file.extents.is_empty()
                {
                    deleted.add(&inode, file, journal.lifetime(version));
                }
            }
        }

        for copy in other_blocks {
            if copy.transaction != CURRENT
                && let Some(block) = read_exact_at(src, copy.at.get(), self.block_len())
            {
                deleted.name_from(&block, copy.transaction);
            }
        }
        deleted.files
    }
}

#[derive(Default)]
struct DeletedFiles {
    settled: BTreeSet<InodeId>,
    deletion_times: BTreeMap<InodeId, Option<SystemTime>>,
    files: Vec<KnownFile>,
    index_by_inode_and_end: BTreeMap<(u64, u32), (u32, usize)>,
}

impl DeletedFiles {
    fn note_link_count(&mut self, inode: &Inode<'_>, is_current: bool) {
        let id = inode.id();
        if inode.link_count() == 0 {
            let time = self.deletion_times.entry(id);
            time.or_insert_with(|| inode.deletion_time());
        } else if is_current {
            self.settled.insert(id);
        }
    }

    fn add(&mut self, inode: &Inode<'_>, mut file: KnownFile, transactions: Range<u32>) {
        let id = inode.id();
        file.timestamps.deleted = self.deletion_times.get(&id).copied().flatten();
        self.settled.insert(id);
        let Range { start, end } = transactions;
        let index = self.files.len();
        self.index_by_inode_and_end
            .insert((inode.number, end), (start, index));
        self.files.push(file);
    }

    fn name_from(&mut self, directory: &[u8], transaction: u32) {
        for entry in parse_directory_block(directory).unwrap_or_default() {
            if let Some(file) = self.file_at(entry.inode, transaction)
                && file.name.is_none()
            {
                file.name = str::from_utf8(entry.name).ok().map(str::to_owned);
            }
        }
    }

    fn file_at(&mut self, inode: u64, transaction: u32) -> Option<&mut KnownFile> {
        let ends_after = (
            Bound::Excluded((inode, transaction)),
            Bound::Included((inode, CURRENT)),
        );
        let (_, &(start, index)) = self.index_by_inode_and_end.range(ends_after).next()?;
        self.files.get_mut(index).filter(|_| start <= transaction)
    }
}

const CURRENT: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct BlockVersion {
    block: u64,
    transaction: u32,
    at: ByteOffset,
}

#[derive(Default)]
struct Journal {
    copies: Vec<BlockVersion>,
    unbroken_runs: Vec<Range<u32>>,
    first_unapplied: Option<u32>,
}

impl Journal {
    fn read<R: Read + Seek>(src: &mut R, blocks: &[ByteOffset], block_len: usize) -> Option<Self> {
        let superblock = ControlBlock::read(src, *blocks.first()?, block_len)?;
        let superblock = JournalSuperblock::parse(&superblock)?;
        let log_end = blocks.len().checked_sub(superblock.fast_commit_blocks)?;
        let log = blocks.get(superblock.first_log_block..log_end)?;

        let mut copies = Vec::new();
        let mut positions = Vec::new();
        let mut unconfirmed: Vec<BlockVersion> = Vec::new();
        let mut round = log.iter().chain(log).enumerate();
        while let Some((index, at)) = round.next()
            && (index < log.len() || !unconfirmed.is_empty())
        {
            let Some(block) = ControlBlock::read(src, *at, block_len) else {
                continue;
            };
            let transaction = block.transaction;
            positions.push((index, transaction));
            if let Some(copy) = unconfirmed.last()
                && transaction.wrapping_sub(copy.transaction) <= 1
            {
                copies.append(&mut unconfirmed);
            }
            unconfirmed.clear();
            if block.kind == JBD2_DESCRIPTOR && index < log.len() {
                let blocks = tagged_blocks(&block.raw, superblock.features);
                for (block, (_, &at)) in blocks.into_iter().zip(&mut round) {
                    unconfirmed.push(BlockVersion {
                        block,
                        transaction,
                        at,
                    });
                }
            }
        }
        copies.sort_unstable_by_key(|copy| (copy.block, copy.transaction));
        Some(Self {
            copies,
            unbroken_runs: unbroken_runs(&positions),
            first_unapplied: superblock.first_unapplied,
        })
    }

    fn split_after(&self, block: u64, transaction: u32) -> (&[BlockVersion], &[BlockVersion]) {
        let is_older = |copy: &BlockVersion| (copy.block, copy.transaction) <= (block, transaction);
        self.copies.split_at(self.copies.partition_point(is_older))
    }

    fn version_at(&self, block: u64, transaction: u32) -> Option<&BlockVersion> {
        let (older, _) = self.split_after(block, transaction);
        older.last().filter(|copy| copy.block == block)
    }

    fn current_offset(
        &self,
        block: u64,
        locate: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Option<ByteOffset> {
        let first_unapplied = self.first_unapplied.unwrap_or(CURRENT);
        let last = self.version_at(block, CURRENT);
        match last.filter(|copy| copy.transaction >= first_unapplied) {
            Some(copy) => Some(copy.at),
            None => locate(block),
        }
    }

    fn lifetime(&self, version: BlockVersion) -> Range<u32> {
        let (_, newer) = self.split_after(version.block, version.transaction);
        let replaced = newer
            .first()
            .filter(|copy| copy.block == version.block)
            .map_or(CURRENT, |copy| copy.transaction);
        let ends_before = |run: &Range<u32>| run.end <= version.transaction;
        let run = self.unbroken_runs.partition_point(ends_before);
        let run = self.unbroken_runs.get(run).or(self.unbroken_runs.last());
        let Range { start, end } = run.cloned().unwrap_or_default();
        start..end.min(replaced)
    }

    fn versions_newest_first(
        &self,
        locate: impl Fn(u64) -> Option<ByteOffset>,
    ) -> Vec<BlockVersion> {
        let mut versions: Vec<BlockVersion> = self
            .copies
            .chunk_by(|one, next| one.block == next.block)
            .filter_map(|copies| {
                let block = copies.first()?.block;
                Some(BlockVersion {
                    block,
                    transaction: CURRENT,
                    at: self.current_offset(block, &locate)?,
                })
            })
            .chain(self.copies.iter().copied())
            .collect();
        versions.sort_by_key(|version| (Reverse(version.transaction), version.at));
        versions
    }
}

struct JournalSuperblock {
    features: u32,
    first_log_block: usize,
    fast_commit_blocks: usize,
    first_unapplied: Option<u32>,
}

impl JournalSuperblock {
    fn parse(ControlBlock { kind, raw, .. }: &ControlBlock) -> Option<Self> {
        let (features, fast_commit_blocks) = match *kind {
            JBD2_SUPERBLOCK_V2 => (u32_be(raw, 40)?, u32_be(raw, 84)?),
            _ => (0, 0),
        };
        let is_replay_needed = u32_be(raw, 28)? != 0;
        Some(Self {
            features,
            first_log_block: usize::try_from(u32_be(raw, 20)?).ok()?,
            fast_commit_blocks: usize::try_from(fast_commit_blocks).ok()?,
            first_unapplied: u32_be(raw, 24).filter(|_| is_replay_needed),
        })
    }
}

struct ControlBlock {
    kind: u32,
    transaction: u32,
    raw: Vec<u8>,
}

impl ControlBlock {
    fn read<R: Read + Seek>(src: &mut R, at: ByteOffset, len: usize) -> Option<Self> {
        let raw = read_exact_at(src, at.get(), len)?;
        let is_own = u32_be(&raw, 0)? == JBD2_MAGIC;
        let (kind, transaction) = (u32_be(&raw, 4)?, u32_be(&raw, 8)?);
        is_own.then_some(Self {
            kind,
            transaction,
            raw,
        })
    }
}

fn tagged_blocks(descriptor: &[u8], features: u32) -> Vec<u64> {
    const UUID_BYTES: usize = 16;

    let has = |feature: u32| features & feature != 0;
    let tag_bytes = match (has(JBD2_CSUM_V3), has(JBD2_CSUM_V2), has(JBD2_64BIT)) {
        (true, ..) => 16,
        (_, true, true) => 14,
        (_, true, false) => 10,
        (_, false, true) => 12,
        (_, false, false) => 8,
    };
    let has_checksum = has(JBD2_CSUM_V2 | JBD2_CSUM_V3);
    let checksum_bytes = if has_checksum { 4 } else { 0 };
    let tags_end = descriptor.len().saturating_sub(checksum_bytes);
    let tags = descriptor.get(JBD2_HEADER_BYTES..tags_end);

    let mut blocks = Vec::new();
    let mut rest = tags.unwrap_or_default();
    while let Some((tag, after)) = rest.split_at_checked(tag_bytes)
        && let (Some(low), Some(flags)) = (u32_be(tag, 0), u32_be(tag, 4))
    {
        let high = u32_be(tag, 8).filter(|_| has(JBD2_64BIT)).unwrap_or(0);
        blocks.push(join_halves(low, high));
        if flags & JBD2_FLAG_LAST_TAG != 0 {
            break;
        }
        let has_uuid = flags & JBD2_FLAG_SAME_UUID == 0;
        let uuid_bytes = if has_uuid { UUID_BYTES } else { 0 };
        rest = after.get(uuid_bytes..).unwrap_or_default();
    }
    blocks
}

fn unbroken_runs(positions: &[(usize, u32)]) -> Vec<Range<u32>> {
    const MAX_SKIPPED_BY_MOUNT: u32 = 2;

    let neighbors: BTreeSet<(u32, u32)> = positions
        .array_windows()
        .filter(|[(index, _), (next_index, _)]| index + 1 == *next_index)
        .map(|[(_, transaction), (_, next)]| (*transaction, *next))
        .collect();
    let at_log_start = positions.first().filter(|(index, _)| *index == 0);
    let is_followed_by = |last: &u32, next: &u32| {
        let skipped = next - last - 1;
        let is_at_log_start = at_log_start.is_some_and(|(_, transaction)| transaction == next);
        skipped == 0
            || skipped <= MAX_SKIPPED_BY_MOUNT && is_at_log_start
            || neighbors.contains(&(*last, *next))
    };
    let mut transactions: Vec<u32> = positions.iter().map(|(_, number)| *number).collect();
    transactions.sort_unstable();
    transactions.dedup();
    transactions
        .chunk_by(is_followed_by)
        .filter_map(|run| Some(*run.first()?..run.last()?.saturating_add(1)))
        .collect()
}
