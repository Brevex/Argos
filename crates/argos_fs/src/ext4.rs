//! ext2/3/4 deleted-file recovery, primarily through the jbd2 journal.
//!
//! On-disk layout implemented (source: the ext4 disk layout documentation and
//! the jbd2 format): the superblock (magic `0xEF53` at offset 56 of the 1024
//! byte superblock area) and its backups, the group descriptor table, inodes
//! with extent trees (`0xF30A` header magic), linked directory blocks, and
//! jbd2 descriptor/data blocks.
//!
//! Why the journal: deleting a file on ext4 zeroes the inode's extent tree in
//! place, so an in-place inode yields nothing. The journal retains *older
//! copies* of those inode-table blocks, whose extent trees are intact — that
//! is where deleted extents come from, at tier `JournalResidue`.

use std::collections::BTreeSet;
use std::io::{Read, Seek};
use std::time::{Duration, SystemTime};

use argos_core::{ByteOffset, ByteRange, Confidence};

use crate::{DeletedFile, FsError, FsKind, Timestamps};
use crate::{each_once, read_at, u16_le, u32_be, u32_le};

/// Superblock magic, at offset 56 within the superblock. Source: ext4 layout.
const SUPERBLOCK_MAGIC: u16 = 0xEF53;

/// Byte offset of the primary superblock within a volume. Source: ext4 layout
/// (the first 1024 bytes are reserved for boot code).
pub(crate) const SUPERBLOCK_OFFSET: u64 = 1024;

/// Size of the superblock structure in bytes.
const SUPERBLOCK_BYTES: usize = 1024;

/// Inode number of the root directory. Source: ext4 layout — inode 1 is the
/// bad-block list, 2 is `/`, and the first 10 are reserved.
const ROOT_INODE: u32 = 2;

/// Mask selecting the file-type bits of `i_mode`, and the value meaning a
/// directory. Source: `stat(2)` `S_IFMT` and `S_IFDIR`.
const MODE_FORMAT: u16 = 0xF000;
const MODE_DIRECTORY: u16 = 0x4000;

/// Extent tree node header magic. Source: ext4 `ext4_extent_header`.
const EXTENT_MAGIC: u16 = 0xF30A;

/// Maximum extent-tree depth the walker follows. The format caps real trees
/// at 5 levels; deeper is corrupt.
const MAX_EXTENT_DEPTH: u16 = 5;

/// Bytes of one extent-tree entry, and of the header before the first.
/// Source: ext4 `ext4_extent`, `ext4_extent_idx` and `ext4_extent_header`.
const EXTENT_ENTRY_BYTES: usize = 12;

/// Longest extent that holds content, in blocks; a larger length marks space
/// allotted and never written. Source: ext4 `EXT_INIT_MAX_LEN`.
const MAX_EXTENT_BLOCKS: u16 = 32_768;

/// jbd2 block header magic (big-endian). Source: jbd2 `journal_header_t`.
const JBD2_MAGIC: u32 = 0xC03B_3998;

/// jbd2 block types used here. Source: jbd2 format.
const JBD2_DESCRIPTOR_BLOCK: u32 = 1;

/// jbd2 tag flags: last tag in the descriptor, and "same uuid as previous".
const JBD2_FLAG_SAME_UUID: u32 = 2;
const JBD2_FLAG_LAST_TAG: u32 = 8;

/// Cap on journal blocks walked, so a crafted journal cannot spin forever.
const MAX_JOURNAL_BLOCKS: usize = 1 << 20;

/// Cap on block groups walked. A 1 KiB-block filesystem tops out near 512 Ki
/// groups at the format's maximum size; a superblock claiming more has
/// inconsistent counts, and without this bound the group walk is driven
/// directly by two unvalidated fields (A-UNTRUSTED-ONDISK).
const MAX_GROUPS: u64 = 1 << 20;

/// Cap on extent-tree entries read outside the inodes of one volume.
///
/// Copies of an inode share the blocks of its tree, so these are read again for
/// every copy, and one budget for all of them is what stops a few crafted
/// blocks from standing for any amount of work or memory. It is room for some
/// twelve thousand files of 340 extents each, the most one 4 KiB block holds.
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
    /// Reads the superblock at `volume_offset`, falling back to backup
    /// superblocks at the conventional group starts when the primary fails.
    ///
    /// # Errors
    ///
    /// Fails only on I/O faults.
    pub fn open<R: Read + Seek>(
        src: &mut R,
        volume_offset: ByteOffset,
    ) -> Result<Option<Self>, FsError> {
        let mut buf = Vec::new();
        let primary = volume_offset.get().saturating_add(SUPERBLOCK_OFFSET);
        if read_at(src, primary, SUPERBLOCK_BYTES, &mut buf)?
            && let Some(fs) = Self::from_superblock(&buf, volume_offset)
        {
            return Ok(Some(fs));
        }

        // Backup superblocks live at the start of groups 1, 3, 5^n, 7^n, 9^n
        // (sparse_super). Trying the first few recovers a wiped primary.
        for group in [1_u64, 3, 5, 7, 9, 25, 27, 49, 81] {
            // Block size is unknown without a superblock; probe the standard
            // 1/2/4 KiB block sizes.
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
                if read_at(src, sb_at, SUPERBLOCK_BYTES, &mut buf)?
                    && let Some(fs) = Self::from_superblock(&buf, volume_offset)
                    && fs.block_bytes == block_bytes
                {
                    return Ok(Some(fs));
                }
            }
        }
        Ok(None)
    }

    /// Interprets `raw` as a superblock (also the residue-sweep anchor
    /// validator: self-consistency decides, never position).
    ///
    /// The magic is sixteen bits, which on a terabyte of arbitrary content
    /// occurs constantly, so the magic alone decides nothing. What decides is
    /// that the fields agree with each other the way `mke2fs` writes them: the
    /// first data block follows from the block size, the bitmaps bound the
    /// per-group counts, the inode table fits in its group, and the inode
    /// count is exactly the per-group count times the number of groups. Bytes
    /// that are not a superblock do not satisfy those at once.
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

        // The first 1024 bytes are reserved for boot code, so with 1 KiB
        // blocks the filesystem starts at block 1 and otherwise at block 0.
        // There is no third possibility.
        let first_data_block = u32_le(raw, 20)?;
        if first_data_block != u32::from(block_bytes == 1024) {
            return None;
        }
        // One block holds each group's block bitmap and each group's inode
        // bitmap, so neither per-group count can exceed the bits in a block.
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
        // Every group holds the same number of inodes, so the total is the
        // per-group count times the group count — exactly, with no remainder
        // to absorb a coincidence.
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

    /// Resolves an anchor to the filesystem it claims, or to nothing.
    ///
    /// The counterpart of [`crate::ntfs::locate`], and for the same reason: a
    /// sweep reports an anchor for any sector whose fields are consistent, and
    /// consistency is not existence. This settles it by the one thing that
    /// does — whichever anchor has a real root directory behind it is a
    /// filesystem. An anchor that cannot be confirmed is not reported
    /// (`A-CONFIDENCE-HONEST`).
    ///
    /// Reads only this anchor's own superblock: the backup search in
    /// [`Ext4::open`] exists to rescue a volume already known to be there, and
    /// running it here would let one filesystem confirm a different anchor.
    /// A backup superblock is instead corrected to the volume it belongs to,
    /// by the group number it carries.
    ///
    /// # Errors
    ///
    /// Fails only on I/O faults.
    pub fn locate<R: Read + Seek>(
        src: &mut R,
        volume_offset: ByteOffset,
    ) -> Result<Option<Self>, FsError> {
        let mut buf = Vec::new();
        let at = volume_offset.get().saturating_add(SUPERBLOCK_OFFSET);
        if !read_at(src, at, SUPERBLOCK_BYTES, &mut buf)? {
            return Ok(None);
        }
        let Some(primary) = Self::from_superblock(&buf, volume_offset) else {
            return Ok(None);
        };
        if primary.has_root_directory(src)? {
            return Ok(Some(primary));
        }

        // Read instead as one of the backups ext writes at the start of some
        // groups. A backup is byte-identical to the primary but for the group
        // it names, and taken as a primary it puts the volume — and every
        // block address resolved against it — a whole number of groups past
        // where it is. The same correction `ntfs::locate` makes for the boot
        // sector's copy, and the reason a volume whose primary superblock a
        // later format overwrote is still reachable.
        let Some(group) = u16_le(&buf, 90).map(u64::from).filter(|&group| group != 0) else {
            return Ok(None);
        };
        let first_data_block = u64::from(primary.block_bytes == 1024);
        let Some(start) = group
            .checked_mul(u64::from(primary.blocks_per_group))
            .and_then(|blocks| blocks.checked_add(first_data_block))
            .and_then(|blocks| blocks.checked_mul(primary.block_bytes))
            .and_then(|delta| at.checked_sub(delta))
        else {
            return Ok(None);
        };
        let Some(backup) = Self::from_superblock(&buf, ByteOffset::new(start)) else {
            return Ok(None);
        };
        Ok(backup.has_root_directory(src)?.then_some(backup))
    }

    /// Whether group 0's inode table holds a plausible root directory.
    ///
    /// Inode 2 of any ext filesystem is `/`, so a filesystem that is here has
    /// one here, with at least the two links `.` and `..` give it. Unreadable
    /// is not confirmation: a geometry that cannot be checked is one that must
    /// not be acted on.
    fn has_root_directory<R: Read + Seek>(&self, src: &mut R) -> Result<bool, FsError> {
        let Some(table) = self.inode_table_block(src, 0)? else {
            return Ok(false);
        };
        let Some(at) = u64::from(ROOT_INODE - 1)
            .checked_mul(u64::from(self.inode_bytes))
            .and_then(|delta| self.block_at(table)?.checked_add(delta))
        else {
            return Ok(false);
        };
        let mut buf = Vec::new();
        if !read_at(src, at.get(), usize::from(self.inode_bytes), &mut buf)? {
            return Ok(false);
        }
        let (Some(mode), Some(links)) = (u16_le(&buf, 0), u16_le(&buf, 26)) else {
            return Ok(false);
        };
        Ok(mode & MODE_FORMAT == MODE_DIRECTORY && links >= 2)
    }

    /// Absolute byte offset of filesystem block `block`.
    fn block_at(&self, block: u64) -> Option<ByteOffset> {
        self.volume_offset
            .checked_add(block.checked_mul(self.block_bytes)?)
    }

    /// Reads the inode-table start block of group `group`.
    fn inode_table_block<R: Read + Seek>(
        &self,
        src: &mut R,
        group: u32,
    ) -> Result<Option<u64>, FsError> {
        // The group descriptor table starts in the block after the superblock.
        let gdt_block = if self.block_bytes == 1024 { 2 } else { 1 };
        let Some(gdt_at) = self.block_at(gdt_block) else {
            return Ok(None);
        };
        let Some(entry_at) = u64::from(group)
            .checked_mul(u64::from(self.desc_bytes))
            .and_then(|delta| gdt_at.checked_add(delta))
        else {
            return Ok(None);
        };
        let mut buf = Vec::new();
        if !read_at(src, entry_at.get(), usize::from(self.desc_bytes), &mut buf)? {
            return Ok(None);
        }
        // `bg_inode_table_lo` at 8, `_hi` at 40 for 64-byte descriptors.
        let Some(lo) = u32_le(&buf, 8) else {
            return Ok(None);
        };
        let hi = if self.desc_bytes >= 64 {
            u32_le(&buf, 40).unwrap_or(0)
        } else {
            0
        };
        Ok(Some(u64::from(lo) | (u64::from(hi) << 32)))
    }

    /// Mines the jbd2 journal for stale inode-table copies and returns the
    /// deleted files whose extent trees survive there.
    ///
    /// # Errors
    ///
    /// Fails only on I/O faults; corrupt journal blocks are skipped.
    pub fn recover_from_journal<R: Read + Seek>(
        &self,
        src: &mut R,
    ) -> Result<Vec<DeletedFile>, FsError> {
        let mut budget = MAX_TREE_ENTRIES;
        let journal = each_once(self.journal_extents(src, &mut budget)?);
        let tables = self.inode_tables(src)?;
        let table_blocks = u64::from(self.inodes_per_group)
            .saturating_mul(u64::from(self.inode_bytes))
            .div_ceil(self.block_bytes);
        // The tables all have one length, so the last that begins at or before
        // a block is the one that holds it, if any does.
        let in_a_table = |block: u64| {
            let after = tables.partition_point(|&start| start <= block);
            after > 0 && block - tables[after - 1] < table_blocks
        };

        let mut found = Vec::new();
        let mut header = Vec::new();
        let mut payload = Vec::new();
        let block_len = usize::try_from(self.block_bytes).unwrap_or(4096);
        let mut blocks = journal
            .iter()
            .flat_map(|extent| {
                (0..extent.len.div_ceil(self.block_bytes)).filter_map(|index| {
                    let delta = index.checked_mul(self.block_bytes)?;
                    extent.start.get().checked_add(delta)
                })
            })
            .take(MAX_JOURNAL_BLOCKS);
        while let Some(at) = blocks.next() {
            if !read_at(src, at, block_len, &mut header)? {
                break;
            }
            if u32_be(&header, 0) != Some(JBD2_MAGIC)
                || u32_be(&header, 4) != Some(JBD2_DESCRIPTOR_BLOCK)
            {
                continue;
            }
            // Tags map the data blocks that follow, in order.
            for target in descriptor_targets(&header) {
                let Some(at) = blocks.next() else {
                    break;
                };
                if !in_a_table(target) {
                    continue;
                }
                if !read_at(src, at, block_len, &mut payload)? {
                    break;
                }
                // The journalled block is a stale copy of an inode-table
                // block: every slot in it is an inode as it was before the
                // deletion, extent tree intact.
                for (slot, raw) in payload
                    .chunks_exact(usize::from(self.inode_bytes))
                    .enumerate()
                {
                    // Inode numbers are one-based within the table.
                    let number = slot as u64 + 1;
                    found.extend(self.deleted_from_inode(src, raw, number, &mut budget));
                }
            }
        }
        Ok(found)
    }

    /// First blocks of every group's inode table, in ascending order.
    fn inode_tables<R: Read + Seek>(&self, src: &mut R) -> Result<Vec<u64>, FsError> {
        let groups = self
            .block_count
            .div_ceil(u64::from(self.blocks_per_group))
            .min(MAX_GROUPS);
        let mut tables = Vec::new();
        for group in 0..u32::try_from(groups).unwrap_or(u32::MAX) {
            tables.extend(self.inode_table_block(src, group)?);
        }
        tables.sort_unstable();
        Ok(tables)
    }

    /// Where the journal file lies, from its inode. Empty when that inode
    /// cannot be read or is not one.
    fn journal_extents<R: Read + Seek>(
        &self,
        src: &mut R,
        budget: &mut usize,
    ) -> Result<Vec<ByteRange>, FsError> {
        let group = (self.journal_inode - 1) / self.inodes_per_group;
        let index = (self.journal_inode - 1) % self.inodes_per_group;
        let Some(table) = self.inode_table_block(src, group)? else {
            return Ok(Vec::new());
        };
        let Some(at) = self.block_at(table).and_then(|base| {
            base.checked_add(u64::from(index).checked_mul(u64::from(self.inode_bytes))?)
        }) else {
            return Ok(Vec::new());
        };
        let mut inode = Vec::new();
        if !read_at(src, at.get(), usize::from(self.inode_bytes), &mut inode)? {
            return Ok(Vec::new());
        }
        self.extents(src, &inode, budget)
    }

    /// Interprets a journalled inode copy: a deleted file keeps its extent
    /// tree here even though the in-place inode has it zeroed.
    fn deleted_from_inode<R: Read + Seek>(
        &self,
        src: &mut R,
        raw: &[u8],
        inode_number: u64,
        budget: &mut usize,
    ) -> Option<DeletedFile> {
        let links = u16_le(raw, 26)?;
        let dtime = u32_le(raw, 20)?;
        let mode = u16_le(raw, 0)?;
        // Regular file (S_IFREG), unlinked, with a deletion time recorded.
        if mode & 0xF000 != 0x8000 || links != 0 || dtime == 0 {
            return None;
        }
        let size = inode_size(raw)?;
        let extents = self.extents(src, raw, budget).ok()?;
        if size == 0 || extents.is_empty() {
            return None;
        }
        Some(DeletedFile {
            name: None,
            timestamps: Timestamps {
                created: unix_time(u32_le(raw, 12)?),
                modified: unix_time(u32_le(raw, 16)?),
            },
            size,
            extents,
            fs: FsKind::Ext4,
            confidence: Confidence::JournalResidue,
            source_object: Some(inode_number),
        })
    }

    /// Where an inode's content lies, in file order.
    ///
    /// The extents are inside the inode while a file has few of them; past that
    /// ext4 moves them out into blocks of their own, so a file with a deep tree
    /// is a heavily fragmented one, which is what this stage exists to recover.
    ///
    /// The tree is read as far as it holds together: what follows a node that
    /// cannot be read would land at the wrong place in the file. A crafted one
    /// ends as well, because each level is one below the last, a block is one
    /// node of one tree, no file is larger than its volume, and `budget` is
    /// shared by every tree of the volume (`A-UNTRUSTED-ONDISK`).
    fn extents<R: Read + Seek>(
        &self,
        src: &mut R,
        inode: &[u8],
        budget: &mut usize,
    ) -> Result<Vec<ByteRange>, FsError> {
        let volume_bytes = self.block_count.saturating_mul(self.block_bytes);
        let mut tree = ExtentTree {
            extents: Vec::new(),
            missing: inode_size(inode).unwrap_or(0).min(volume_bytes),
            pending: Vec::new(),
            nodes: BTreeSet::new(),
        };
        let root = inode.get(40..100).unwrap_or_default();
        let depth = u16_le(root, 6).filter(|depth| *depth <= MAX_EXTENT_DEPTH);
        if depth.is_none_or(|depth| tree.absorb(self, root, depth).is_none()) {
            return Ok(Vec::new());
        }

        let mut node = Vec::new();
        let block_len = usize::try_from(self.block_bytes).unwrap_or(4096);
        while let Some((block, depth)) = tree.pending.pop()
            && tree.missing > 0
            && *budget > 0
            && let Some(at) = self.block_at(block)
            && read_at(src, at.get(), block_len, &mut node)?
            && let Some(entries) = tree.absorb(self, &node, depth)
        {
            *budget = budget.saturating_sub(entries + 1);
        }
        Ok(tree.extents)
    }
}

/// An extent tree part-way through being read.
struct ExtentTree {
    /// The file so far.
    extents: Vec<ByteRange>,
    /// Bytes of the file no extent has covered yet.
    missing: u64,
    /// Blocks of the nodes still to read and the depth each must state, the
    /// next one last.
    pending: Vec<(u64, u16)>,
    /// Every block some node has named as another.
    nodes: BTreeSet<u64>,
}

impl ExtentTree {
    /// Takes one node's entries: extents at the bottom, more nodes above it.
    ///
    /// Returns how many there were; `None` when `node` is not an extent node of
    /// that depth.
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
            // An extent: its length, then its first block, high half first.
            let blocks = u16_le(entry, 4)?;
            let block = u64::from(u32_le(entry, 8)?) | (u64::from(u16_le(entry, 6)?) << 32);
            if blocks == 0 || blocks > MAX_EXTENT_BLOCKS || self.missing == 0 {
                continue;
            }
            let bytes = u64::from(blocks)
                .checked_mul(fs.block_bytes)?
                .min(self.missing);
            self.extents
                .push(ByteRange::new(fs.block_at(block)?, bytes));
            self.missing -= bytes;
        }
        self.pending[listed..].reverse();
        Some(entries.len())
    }
}

/// Bytes of content an inode states.
fn inode_size(inode: &[u8]) -> Option<u64> {
    Some(u64::from(u32_le(inode, 4)?) | (u64::from(u32_le(inode, 108)?) << 32))
}

/// Descriptor-block tag targets, in the order their data blocks follow.
fn descriptor_targets(block: &[u8]) -> Vec<u64> {
    let mut targets = Vec::new();
    // Tags start after the 12-byte journal header (v2 tags are 12 bytes plus
    // 16 for the UUID when not flagged same-uuid).
    let mut at = 12_usize;
    while at + 8 <= block.len() {
        let (Some(blocknr), Some(flags)) = (u32_be(block, at), u32_be(block, at + 4)) else {
            break;
        };
        targets.push(u64::from(blocknr));
        at += 8;
        if flags & JBD2_FLAG_SAME_UUID == 0 {
            at += 16;
        }
        if flags & JBD2_FLAG_LAST_TAG != 0 {
            break;
        }
    }
    targets
}

/// A deleted directory entry recovered by carving a directory block.
#[derive(Clone, PartialEq, Eq)]
pub struct NameGhost {
    /// Name from the entry.
    pub name: String,
    /// Inode number the entry pointed at.
    pub inode: u32,
}

impl std::fmt::Debug for NameGhost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NameGhost")
            .field("name", &"<redacted>")
            .field("inode", &self.inode)
            .finish()
    }
}

/// Carves `ext4_dir_entry_2` records out of a directory block, including
/// entries hidden in the slack of a preceding entry's `rec_len`.
#[must_use]
pub fn dir_entries(block: &[u8]) -> Vec<NameGhost> {
    let mut out = Vec::new();
    let mut at = 0_usize;
    while at + 8 <= block.len() {
        let (Some(inode), Some(rec_len), Some(&name_len)) =
            (u32_le(block, at), u16_le(block, at + 4), block.get(at + 6))
        else {
            break;
        };
        let rec_len = usize::from(rec_len);
        // A self-consistent entry: 4-byte aligned record holding its name.
        if rec_len < 12 || rec_len % 4 != 0 || at + rec_len > block.len() {
            at += 4;
            continue;
        }
        if inode != 0
            && name_len > 0
            && usize::from(name_len) + 8 <= rec_len
            && let Some(raw) = block.get(at + 8..at + 8 + usize::from(name_len))
            && let Ok(name) = std::str::from_utf8(raw)
            && !name.contains('\0')
        {
            out.push(NameGhost {
                name: name.to_owned(),
                inode,
            });
        }
        at += rec_len;
    }
    out
}

/// Unix seconds to `SystemTime`; zero means unset.
fn unix_time(secs: u32) -> Option<SystemTime> {
    if secs == 0 {
        return None;
    }
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(u64::from(secs)))
}
