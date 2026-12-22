//! Where the volumes are: partition tables, and what earlier formats left.
//!
//! [`partition_tables`] reads the classic MBR (bootstrap, four 16-byte entries,
//! `55 AA`) and the UEFI GPT (header at LBA 1, entry array, backup header at
//! the last LBA). GPT headers are validated by signature and CRC32 before any
//! field is trusted, and when the primary is damaged the backup is used, which
//! is what recovers a wiped LBA 1.
//!
//! A quick re-format overwrites a small metadata region and nothing else, so
//! the anchors of the *previous* filesystem survive elsewhere on the medium.
//! [`scan_window`] tests every sector boundary for NTFS boot sectors, `FILE`
//! records and `INDX` buffers, ext superblocks, FAT and exFAT boot sectors,
//! APFS container superblocks and btrfs superblocks, and validates each hit by
//! **internal consistency**, never by position. Overlapping candidates are all
//! kept; later stages decide by yield.

use std::io::{Read, Seek};

use argos_core::{ByteOffset, ByteRange};

use super::apfs::Apfs;
use super::btrfs;
use super::ext4::{Ext4, SUPERBLOCK_OFFSET};
use super::fat::Fat;
use super::ntfs::{self, Ntfs};
use super::{Anchor, FsError, FsKind, Origin, Volume, read_at, u16_le, u32_le, u64_le};

/// MBR boot signature at offset 510. Source: classic PC/AT layout.
const MBR_BOOT_SIG: u16 = 0xAA55;

/// Offset of the four MBR partition entries. Source: PC/AT MBR layout.
const MBR_ENTRIES_AT: usize = 446;

/// MBR partition type meaning "protective GPT". Source: UEFI spec §5.2.3.
const MBR_TYPE_PROTECTIVE_GPT: u8 = 0xEE;

/// GPT header signature. Source: UEFI spec §5.3.2.
const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";

/// Sector size GPT structures are addressed in for this parser. GPT is
/// LBA-addressed; 512 is the addressing unit of every raw image this tool
/// ingests (4Kn devices arrive via the device HAL with real geometry later).
const SECTOR: u64 = 512;

/// Cap on GPT partition entries walked. The spec minimum reserve is 128
/// entries; a corrupt count above 1024 is rejected rather than walked.
const MAX_GPT_ENTRIES: u32 = 1024;

/// Cap on the size of one GPT partition entry. The spec fixes 128 bytes and
/// allows growth in future revisions; anything above one sector is a corrupt
/// field, and without this bound `entry_count * entry_size` is medium-sized
/// (A-BOUNDED-ALLOC).
const MAX_GPT_ENTRY_BYTES: u32 = 512;

/// A partition slot from MBR or GPT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Partition {
    /// Byte range of the partition on the medium.
    pub range: ByteRange,
    /// Filesystem family hinted by the entry type, when recognizable.
    pub kind_hint: Option<FsKind>,
}

/// Outcome of reading the partition tables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tables {
    /// Partitions from the table that validated (GPT preferred over MBR).
    pub partitions: Vec<Partition>,
    /// Whether the *backup* GPT supplied the data because the primary failed
    /// validation — itself evidence of damage worth reporting.
    pub used_backup_gpt: bool,
}

/// Reads MBR and GPT (primary, then backup) from `src` of `len` bytes.
///
/// # Errors
///
/// Fails only on I/O faults; corrupt or absent tables yield an empty result.
pub fn partition_tables<R: Read + Seek>(src: &mut R, len: u64) -> Result<Tables, FsError> {
    let mut buf = Vec::new();

    // MBR at LBA 0.
    if !read_at(src, 0, 512, &mut buf)? {
        return Ok(Tables::default());
    }
    let Some(mbr) = parse_mbr(&buf) else {
        return Ok(Tables::default());
    };

    let gpt_protective = mbr
        .iter()
        .any(|entry| entry.type_byte == MBR_TYPE_PROTECTIVE_GPT);

    if gpt_protective {
        // Primary GPT header at LBA 1.
        if read_at(src, SECTOR, 512, &mut buf)?
            && let Some(partitions) = parse_gpt(src, &buf.clone(), len)?
        {
            return Ok(Tables {
                partitions,
                used_backup_gpt: false,
            });
        }
        // Backup GPT header at the last LBA.
        let backup_at = len.saturating_sub(SECTOR);
        if read_at(src, backup_at, 512, &mut buf)?
            && let Some(partitions) = parse_gpt(src, &buf.clone(), len)?
        {
            return Ok(Tables {
                partitions,
                used_backup_gpt: true,
            });
        }
        return Ok(Tables::default());
    }

    // Plain MBR partitions.
    let partitions = mbr
        .iter()
        .filter(|entry| entry.type_byte != 0 && entry.sectors > 0)
        .filter_map(|entry| {
            let start = entry.start_lba.checked_mul(SECTOR)?;
            let bytes = entry.sectors.checked_mul(SECTOR)?;
            Some(Partition {
                range: ByteRange::new(ByteOffset::new(start), bytes),
                kind_hint: mbr_kind_hint(entry.type_byte),
            })
        })
        .collect();
    Ok(Tables {
        partitions,
        used_backup_gpt: false,
    })
}

struct MbrEntry {
    type_byte: u8,
    start_lba: u64,
    sectors: u64,
}

fn parse_mbr(sector: &[u8]) -> Option<Vec<MbrEntry>> {
    if u16_le(sector, 510)? != MBR_BOOT_SIG {
        return None;
    }
    let mut entries = Vec::with_capacity(4);
    for slot in 0..4 {
        let base = MBR_ENTRIES_AT + slot * 16;
        entries.push(MbrEntry {
            type_byte: *sector.get(base + 4)?,
            start_lba: u64::from(u32_le(sector, base + 8)?),
            sectors: u64::from(u32_le(sector, base + 12)?),
        });
    }
    Some(entries)
}

/// Filesystem hint from an MBR type byte; only types Argos recovers.
fn mbr_kind_hint(type_byte: u8) -> Option<FsKind> {
    match type_byte {
        // FAT32 (CHS and LBA variants).
        0x0B | 0x0C => Some(FsKind::Fat32),
        // NTFS/exFAT share 0x07; the volume anchor disambiguates later.
        0x07 => Some(FsKind::Ntfs),
        // Linux native.
        0x83 => Some(FsKind::Ext4),
        _ => None,
    }
}

/// Validates a GPT header and reads its entry array; `None` when anything
/// fails validation (the caller then tries the backup header).
fn parse_gpt<R: Read + Seek>(
    src: &mut R,
    header: &[u8],
    len: u64,
) -> Result<Option<Vec<Partition>>, FsError> {
    if header.get(..8).is_none_or(|sig| sig != GPT_SIGNATURE) {
        return Ok(None);
    }
    let Some(fields) = GptHeader::parse(header) else {
        return Ok(None);
    };
    if !fields.header_crc_ok(header) {
        return Ok(None);
    }

    let Some(array_bytes) = fields
        .entry_count
        .checked_mul(fields.entry_size)
        .map(u64::from)
    else {
        return Ok(None);
    };
    let Some(array_at) = fields.entries_lba.checked_mul(SECTOR) else {
        return Ok(None);
    };
    if array_at.saturating_add(array_bytes) > len {
        return Ok(None);
    }
    let Ok(array_len) = usize::try_from(array_bytes) else {
        return Ok(None);
    };

    let mut array = Vec::new();
    if !read_at(src, array_at, array_len, &mut array)? {
        return Ok(None);
    }
    let mut crc = crc32fast::Hasher::new();
    crc.update(&array);
    if crc.finalize() != fields.array_crc {
        return Ok(None);
    }

    let entry_size = fields.entry_size as usize;
    let mut partitions = Vec::new();
    for entry in array.chunks_exact(entry_size) {
        // A zero type GUID marks an unused slot. Source: UEFI spec §5.3.3.
        if entry
            .get(..16)
            .is_none_or(|guid| guid.iter().all(|&b| b == 0))
        {
            continue;
        }
        let (Some(first), Some(last)) = (u64_le(entry, 32), u64_le(entry, 40)) else {
            continue;
        };
        if last < first {
            continue;
        }
        let (Some(start), Some(bytes)) = (
            first.checked_mul(SECTOR),
            (last - first)
                .checked_add(1)
                .and_then(|s| s.checked_mul(SECTOR)),
        ) else {
            continue;
        };
        partitions.push(Partition {
            range: ByteRange::new(ByteOffset::new(start), bytes),
            kind_hint: None,
        });
    }
    Ok(Some(partitions))
}

struct GptHeader {
    entries_lba: u64,
    entry_count: u32,
    entry_size: u32,
    array_crc: u32,
    header_size: u32,
    header_crc: u32,
}

impl GptHeader {
    fn parse(header: &[u8]) -> Option<Self> {
        let header_size = u32_le(header, 12)?;
        // The spec fixes the header between 92 bytes and one sector.
        if !(92..=512).contains(&header_size) {
            return None;
        }
        let entry_count = u32_le(header, 80)?;
        let entry_size = u32_le(header, 84)?;
        // Entry size is 128 per spec; tolerate larger powers of two only.
        if entry_count > MAX_GPT_ENTRIES
            || !entry_size.is_power_of_two()
            || !(128..=MAX_GPT_ENTRY_BYTES).contains(&entry_size)
        {
            return None;
        }
        Some(Self {
            entries_lba: u64_le(header, 72)?,
            entry_count,
            entry_size,
            array_crc: u32_le(header, 88)?,
            header_size,
            header_crc: u32_le(header, 16)?,
        })
    }

    /// CRC32 over the header with its own CRC field zeroed (UEFI §5.3.2).
    fn header_crc_ok(&self, header: &[u8]) -> bool {
        let Ok(size) = usize::try_from(self.header_size) else {
            return false;
        };
        let Some(bytes) = header.get(..size) else {
            return false;
        };
        let mut zeroed = bytes.to_vec();
        zeroed[16..20].fill(0);
        let mut crc = crc32fast::Hasher::new();
        crc.update(&zeroed);
        crc.finalize() == self.header_crc
    }
}

/// Sector granularity of the sweep. Volume anchors are always sector-aligned;
/// stepping by 512 bytes is what makes a whole-surface sweep affordable.
const STEP_BYTES: u64 = 512;

/// Bytes read per sweep window. 1 MiB keeps the sweep in large sequential
/// reads while the window buffer stays small.
const WINDOW_BYTES: usize = 1024 * 1024;

/// Overlap a caller must carry between consecutive [`scan_window`] buffers.
///
/// It is the largest structure a validator inspects (an APFS block), so an
/// anchor straddling a buffer boundary is still whole in the next one. Feeding
/// disjoint buffers silently loses the anchors on those boundaries.
pub const WINDOW_OVERLAP_BYTES: usize = 4096;

/// Cap on volume anchors one sweep reports.
///
/// A medium can hold a crafted superblock at every sector; without a ceiling
/// the sweep's own result set would exhaust memory before anything could be
/// reported (A-BOUNDED-ALLOC). Real media hold a handful of volumes, so a
/// sweep that reaches this has found a pattern, not a disk.
const MAX_VOLUMES: usize = 4096;

/// Cap on orphaned `FILE`-record regions one sweep reports. Adjacent records
/// coalesce into runs, so this bounds genuinely scattered residue.
const MAX_RECORD_REGIONS: usize = 65_536;

/// Everything one sweep located.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sweep {
    /// Volumes found, current and residual.
    pub volumes: Vec<Volume>,
    /// Regions holding orphaned NTFS `FILE` records, in ascending order.
    /// Hand these to [`ntfs::orphan_scan`] with the geometry of the
    /// volume they belong to.
    pub ntfs_records: Vec<ByteRange>,
    /// Regions holding NTFS `INDX` directory index buffers, whose slack names
    /// files a directory no longer lists.
    pub ntfs_indexes: Vec<ByteRange>,
}

impl Sweep {
    /// Appends everything `other` found; call [`Sweep::normalize`] afterwards.
    ///
    /// This is how the results of windows scanned out of order — by parallel
    /// workers, say — become one sweep.
    pub fn merge(&mut self, other: Self) {
        self.volumes.extend(other.volumes);
        self.ntfs_records.extend(other.ntfs_records);
        self.ntfs_indexes.extend(other.ntfs_indexes);
    }

    /// Orders both result lists, drops the duplicates that window overlap
    /// produces, and coalesces adjacent `FILE`-record regions into runs.
    pub fn normalize(&mut self) {
        self.volumes
            .sort_by_key(|volume| (volume.range.start, volume.range.len));
        self.volumes.dedup();

        self.ntfs_records
            .sort_by_key(|region| (region.start, region.len));
        self.ntfs_records.dedup();
        let merged = self.ntfs_records.drain(..).fold(
            Vec::<ByteRange>::new(),
            |mut runs: Vec<ByteRange>, region| {
                match runs.last_mut() {
                    // Adjacent or overlapping: extend the run to the furthest end.
                    Some(last)
                        if last.end().map(ByteOffset::get) >= Some(region.start.get())
                            && last.start <= region.start =>
                    {
                        let end = last
                            .end_saturating()
                            .get()
                            .max(region.end_saturating().get());
                        last.len = end.saturating_sub(last.start.get());
                    }
                    _ => runs.push(region),
                }
                runs
            },
        );
        self.ntfs_records = merged;
    }

    /// Re-labels as [`Origin::Current`] every volume whose start matches one
    /// of the ranges the current partition table lists.
    pub fn mark_current(&mut self, current: &[ByteRange]) {
        for volume in &mut self.volumes {
            if current
                .iter()
                .any(|range| range.start == volume.range.start)
            {
                volume.origin = Origin::Current;
            }
        }
    }
}

/// Sweeps `src` (of `len` bytes) for filesystem anchors.
///
/// Anchors matching a volume already listed in `current` are reported as
/// [`Origin::Current`]; everything else is [`Origin::Residual`].
///
/// # Errors
///
/// Fails only on I/O faults.
pub fn sweep<R: Read + Seek>(
    src: &mut R,
    len: u64,
    current: &[ByteRange],
) -> Result<Sweep, FsError> {
    let mut window = Vec::new();
    let mut found = Sweep::default();
    let mut pos = 0_u64;

    while pos < len {
        let want = usize::try_from((len - pos).min(WINDOW_BYTES as u64)).unwrap_or(WINDOW_BYTES);
        if !read_at(src, pos, want, &mut window)? {
            // A short read at the tail still yields whatever was readable.
            if window.is_empty() {
                break;
            }
        }
        if !scan_window(&window, ByteOffset::new(pos), len, &mut found) {
            break;
        }
        if pos + want as u64 >= len {
            break;
        }
        pos += (want - WINDOW_OVERLAP_BYTES) as u64;
    }

    found.mark_current(current);
    found.normalize();
    Ok(found)
}

/// Tests every sector boundary in `window` for anchors, appending to `out`.
///
/// `start` is the absolute position of `window[0]` and `medium_len` bounds
/// what an anchor may claim. Consecutive windows must overlap by
/// [`WINDOW_OVERLAP_BYTES`]; the resulting duplicates are removed by
/// [`Sweep::normalize`], which the caller runs once at the end.
///
/// Volumes are appended with [`Origin::Residual`]; [`Sweep::mark_current`]
/// re-labels the ones the current partition table also lists.
///
/// Returns `false` once `MAX_VOLUMES` or `MAX_RECORD_REGIONS` is reached,
/// meaning the sweep stopped early and its result is incomplete.
pub fn scan_window(window: &[u8], start: ByteOffset, medium_len: u64, out: &mut Sweep) -> bool {
    let step = usize::try_from(STEP_BYTES).unwrap_or(512);
    let mut at = 0_usize;
    while at + 512 <= window.len() {
        if out.volumes.len() >= MAX_VOLUMES
            || out.ntfs_records.len() >= MAX_RECORD_REGIONS
            || out.ntfs_indexes.len() >= MAX_RECORD_REGIONS
        {
            return false;
        }
        let absolute = start.get().saturating_add(at as u64);
        match anchor_at(&window[at..], absolute, medium_len) {
            Some(Anchor::Volume(_)) => {
                if let Some(volume) = volume_at(&window[at..], absolute, medium_len) {
                    out.volumes.push(volume);
                }
            }
            Some(Anchor::NtfsRecord) => push_record_region(&mut out.ntfs_records, absolute),
            Some(Anchor::NtfsIndex) => out.ntfs_indexes.push(ByteRange::new(
                ByteOffset::new(absolute),
                INDEX_BUFFER_BYTES,
            )),
            None => {}
        }
        at += step;
    }
    true
}

/// Bytes of one `INDX` buffer read for its slack.
///
/// The default index-allocation unit; a larger one simply yields the first
/// part of it, which is where the entries are.
const INDEX_BUFFER_BYTES: u64 = 4096;

/// Extends the last record region when adjacent, so a run of orphaned
/// records becomes one range instead of thousands.
fn push_record_region(regions: &mut Vec<ByteRange>, at: u64) {
    let record = u64::from(ntfs::DEFAULT_RECORD_SIZE);
    if let Some(last) = regions.last_mut()
        && last.end().map(ByteOffset::get) == Some(at)
    {
        last.len += record;
    } else {
        regions.push(ByteRange::new(ByteOffset::new(at), record));
    }
}

/// Tests one sector-aligned position for any known anchor.
///
/// `window` starts at absolute offset `at`; `medium_len` bounds what an
/// anchor may claim.
fn anchor_at(window: &[u8], at: u64, medium_len: u64) -> Option<Anchor> {
    if let Some(volume) = volume_at(window, at, medium_len) {
        return Some(Anchor::Volume(volume.kind));
    }
    // An orphaned MFT record: the primary NTFS residue after a re-format,
    // recognised by its signature plus a verifiable fixup array.
    if window.get(..4) == Some(NTFS_RECORD_MAGIC) && ntfs::is_plausible_record(window) {
        return Some(Anchor::NtfsRecord);
    }
    // A directory index buffer. Its slack keeps the names of entries the
    // directory has removed, which is how a deleted file can still be named
    // when nothing else about it survived.
    if window.get(..4) == Some(NTFS_INDEX_MAGIC) {
        return Some(Anchor::NtfsIndex);
    }
    None
}

/// `FILE` record signature. Source: NTFS file-record layout.
const NTFS_RECORD_MAGIC: &[u8; 4] = b"FILE";

/// `INDX` buffer signature. Source: NTFS index-buffer layout.
const NTFS_INDEX_MAGIC: &[u8; 4] = b"INDX";

/// Tests one sector-aligned position for a volume anchor.
///
/// `medium_len` caps reported volume lengths so a corrupt size field cannot
/// claim past the medium.
#[must_use]
pub fn volume_at(window: &[u8], at: u64, medium_len: u64) -> Option<Volume> {
    let remaining = medium_len.saturating_sub(at);

    if let Some(ntfs) = Ntfs::from_boot_sector(window, ByteOffset::new(at)) {
        return Some(Volume {
            kind: FsKind::Ntfs,
            range: ByteRange::new(ByteOffset::new(at), ntfs.volume_bytes.min(remaining)),
            origin: Origin::Residual,
            allocation_bytes: ntfs.cluster_bytes,
        });
    }
    if let Some(fat) = Fat::from_boot_sector(window, ByteOffset::new(at)) {
        return Some(Volume {
            kind: fat.kind,
            // The volume's own total-sector count, capped at the medium; a
            // default of "the rest of the disk" would fabricate its size.
            range: ByteRange::new(ByteOffset::new(at), fat.volume_bytes.min(remaining)),
            origin: Origin::Residual,
            allocation_bytes: fat.cluster_bytes,
        });
    }
    // An ext superblock sits 1024 bytes into its volume, so a hit here means
    // the volume starts one kibibyte earlier.
    if let Some(volume_start) = at.checked_sub(SUPERBLOCK_OFFSET)
        && let Some(ext) = Ext4::from_superblock(window, ByteOffset::new(volume_start))
    {
        // A block count that overflows its own byte size is corrupt: report
        // the anchor with no claimed length rather than inventing one.
        let bytes = ext.block_count.checked_mul(ext.block_bytes).unwrap_or(0);
        return Some(Volume {
            kind: FsKind::Ext4,
            range: ByteRange::new(
                ByteOffset::new(volume_start),
                bytes.min(medium_len.saturating_sub(volume_start)),
            ),
            origin: Origin::Residual,
            allocation_bytes: ext.block_bytes,
        });
    }
    // The magic test comes first: the full container parse stages a block and
    // verifies a checksum, and this runs at every sector of the medium.
    if window.len() >= 4096
        && super::apfs::has_container_magic(window)
        && let Some(container) = apfs_container_bytes(window)
    {
        return Some(Volume {
            kind: FsKind::Apfs,
            range: ByteRange::new(ByteOffset::new(at), container.min(remaining)),
            origin: Origin::Residual,
            allocation_bytes: apfs_block_bytes(window).unwrap_or(0),
        });
    }
    // A btrfs superblock records which of its four fixed copies it is, so an
    // anchor fixes the volume's start rather than merely suggesting it: a
    // mirror 64 MiB in still names the volume it belongs to, even when the
    // primary was what a later format overwrote. The magic test guards the
    // checksum for the same reason it guards the APFS parse.
    if window.len() >= 4096
        && btrfs::has_superblock_magic(window)
        && let Some(found) = btrfs::from_superblock(window, ByteOffset::new(at))
    {
        let start = found.volume_offset.get();
        return Some(Volume {
            kind: FsKind::Btrfs,
            range: ByteRange::new(
                found.volume_offset,
                found.total_bytes.min(medium_len.saturating_sub(start)),
            ),
            origin: Origin::Residual,
            allocation_bytes: found.sector_bytes,
        });
    }
    None
}

/// Container size in bytes when `window` starts with a checksum-valid `NXSB`.
///
/// Validation (magic, Fletcher-64, block-size sanity) lives in the container
/// parser; the sweep reuses it rather than duplicating the checks.
fn apfs_block_bytes(window: &[u8]) -> Option<u64> {
    let mut cursor = std::io::Cursor::new(window);
    let container = Apfs::open(&mut cursor, ByteOffset::new(0)).ok()??;
    Some(container.block_bytes)
}

fn apfs_container_bytes(window: &[u8]) -> Option<u64> {
    let mut cursor = std::io::Cursor::new(window);
    let container = Apfs::open(&mut cursor, ByteOffset::new(0)).ok()??;
    container.total_bytes
}
