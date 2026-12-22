//! Partition tables, filesystem metadata recovery and prior-filesystem residue.
//!
//! Everything here parses **untrusted on-disk bytes**: every length, offset and
//! count is bounds-checked, every self-referencing structure walk is bounded,
//! and a value that fails validation fails that object's parse — the scan
//! continues past it. The crate is sans-IO over `impl Read + Seek` and contains
//! no `unsafe`.
//!
//! Modules follow the recovery pipeline: [`part`] reads the current partition
//! tables, [`residue`] sweeps the surface for anchors of *previous* filesystems
//! (what survives re-formatting), and the per-filesystem modules ([`ntfs`],
//! [`ext4`], [`fat`], [`apfs`], [`btrfs`]) recover deleted files — names,
//! timestamps and extents — from current or residual volumes.
//!
//! What this cannot do: content overwritten by later writes is gone, `TRIM`med
//! SSD blocks read as zeros, and a file whose metadata and content are both
//! destroyed is only reachable by carving, not from here.
//!
//! The crate-wide vocabulary and the checked reads every parser is built on
//! live in this root: each field accessor returns `Option`, so a field that
//! runs off the end of a buffer fails that object's parse instead of
//! panicking (A-UNTRUSTED-ONDISK, A-PARSER-SAFE).

use std::backtrace::{Backtrace, BacktraceStatus};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};

use argos_core::{ByteOffset, ByteRange, Confidence};

pub mod apfs;
pub mod btrfs;
pub mod ext4;
pub mod fat;
pub mod ntfs;
pub mod part;
pub mod residue;

/// Recovered-metadata timestamps are shared domain vocabulary.
pub use argos_core::Timestamps;

#[cfg(feature = "test-util")]
pub mod fixture;

/// Filesystem family a volume or finding belongs to.
///
/// [`FsKind::Ext4`] covers ext2 and ext3 as well; [`FsKind::Apfs`] is the
/// container, not a volume inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FsKind {
    Ntfs,
    Ext4,
    Fat32,
    ExFat,
    Apfs,
    Btrfs,
}

impl fmt::Display for FsKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Ntfs => "ntfs",
            Self::Ext4 => "ext4",
            Self::Fat32 => "fat32",
            Self::ExFat => "exfat",
            Self::Apfs => "apfs",
            Self::Btrfs => "btrfs",
        };
        f.write_str(name)
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Current => "current",
            Self::Residual => "residual",
        };
        f.write_str(name)
    }
}

/// What a residue-sweep anchor turned out to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Anchor {
    /// A volume anchor: a boot sector or superblock.
    Volume(FsKind),
    /// An orphaned NTFS `FILE` record — metadata of a filesystem whose
    /// `$MFT` no longer describes it, the primary residue after a re-format.
    NtfsRecord,
    /// An NTFS `INDX` directory index buffer.
    ///
    /// Its slack holds the `$FILE_NAME` copies of entries a directory has
    /// removed — names of deleted files, surviving where the directory itself
    /// no longer lists them.
    NtfsIndex,
}

/// How a volume was located.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    /// Listed in the current partition table.
    Current,
    /// Found by the residue sweep: a filesystem an earlier format left behind.
    Residual,
}

/// A located (current or residual) filesystem volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Volume {
    /// Filesystem family detected at the anchor.
    pub kind: FsKind,
    /// Byte range of the volume within the medium.
    pub range: ByteRange,
    /// Whether the volume is current or residue of an earlier format.
    pub origin: Origin,
    /// Bytes in the unit this filesystem allocates in — cluster or block.
    ///
    /// A file's fragments begin and end on multiples of it, counted from the
    /// volume's start, so it is the grid a reassembly search should step on.
    /// Zero when the anchor did not state a usable one, which a caller reads
    /// as "assume nothing" rather than as a size.
    pub allocation_bytes: u64,
}

/// A deleted file recovered from filesystem metadata.
///
/// `Debug` redacts the recovered name: names read off a medium are identifying
/// content and must never leak into logs or panics (A-NO-CONTENT-IN-LOGS);
/// they are reported only through deliberate report output.
#[derive(Clone, PartialEq, Eq)]
pub struct DeletedFile {
    /// File name recovered from metadata, when one survived.
    pub name: Option<String>,
    /// Timestamps recovered from metadata.
    pub timestamps: Timestamps,
    /// File size in bytes claimed by the metadata.
    pub size: u64,
    /// Content extents, absolute in the medium, in file order. Empty when
    /// only the name survived (a directory-entry ghost).
    pub extents: Vec<ByteRange>,
    /// Filesystem the metadata came from.
    pub fs: FsKind,
    /// Evidence tier of this recovery.
    pub confidence: Confidence,
    /// Identity of the filesystem object the metadata came from — MFT record
    /// number, inode number or first cluster — so a finding can be correlated
    /// back to its source and merged across stages (A-PROVENANCE).
    pub source_object: Option<u64>,
}

impl fmt::Debug for DeletedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeletedFile")
            .field("name", &self.name.as_ref().map(|_| "<redacted>"))
            .field("timestamps", &self.timestamps)
            .field("size", &self.size)
            .field("extents", &self.extents)
            .field("fs", &self.fs)
            .field("confidence", &self.confidence)
            .field("source_object", &self.source_object)
            .finish()
    }
}

/// Reading the medium failed while recovering filesystem metadata.
///
/// Corrupt structures are never an error — they fail their own object's parse
/// and the scan continues. This type is I/O only.
#[derive(Debug)]
pub struct FsError {
    offset: ByteOffset,
    source: io::Error,
    backtrace: Backtrace,
}

impl FsError {
    pub(crate) fn io(offset: ByteOffset, source: io::Error) -> Self {
        Self {
            offset,
            source,
            backtrace: Backtrace::capture(),
        }
    }

    /// Byte position the failed read concerned.
    #[must_use]
    pub fn offset(&self) -> ByteOffset {
        self.offset
    }

    /// Backtrace captured where the failure was detected.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot read medium at byte {}: {}",
            self.offset, self.source
        )?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl Error for FsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

/// Largest single structure any parser in this crate reads in one call.
///
/// Every on-disk structure Argos interprets is far smaller (the biggest are a
/// GPT entry array at 128 x 128 bytes and an ext4/APFS block at 64 KiB); this
/// bound is what stops a corrupt size field from turning one read into a
/// multi-terabyte allocation (A-BOUNDED-ALLOC).
pub(crate) const MAX_READ_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn u16_le(buf: &[u8], at: usize) -> Option<u16> {
    let raw = buf.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([raw[0], raw[1]]))
}

pub(crate) fn u32_le(buf: &[u8], at: usize) -> Option<u32> {
    let raw = buf.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

pub(crate) fn u64_le(buf: &[u8], at: usize) -> Option<u64> {
    let raw = buf.get(at..at.checked_add(8)?)?;
    let mut bytes = [0_u8; 8];
    bytes.copy_from_slice(raw);
    Some(u64::from_le_bytes(bytes))
}

pub(crate) fn u32_be(buf: &[u8], at: usize) -> Option<u32> {
    let raw = buf.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

/// Reads exactly `len` bytes at absolute `offset` into the reused `buf`.
///
/// `Ok(false)` when the medium ends first or when `len` exceeds
/// [`MAX_READ_BYTES`] — a request that large is a corrupt size field, so it
/// fails the object's parse rather than allocating. `Err` only on I/O faults.
pub(crate) fn read_at<R: Read + Seek>(
    src: &mut R,
    offset: u64,
    len: usize,
    buf: &mut Vec<u8>,
) -> Result<bool, FsError> {
    if len > MAX_READ_BYTES {
        buf.clear();
        return Ok(false);
    }
    buf.resize(len, 0);
    src.seek(SeekFrom::Start(offset))
        .map_err(|source| FsError::io(ByteOffset::new(offset), source))?;
    let mut filled = 0;
    while filled < len {
        let n = src
            .read(&mut buf[filled..])
            .map_err(|source| FsError::io(ByteOffset::new(offset), source))?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(filled == len)
}

/// `extents` without the ones that overlap an earlier one.
///
/// A filesystem allots each block of its own tables to one place in them. One
/// whose table claims the same blocks twice is damaged or crafted, and what
/// they hold is read once however often it is claimed.
pub(crate) fn each_once(mut extents: Vec<ByteRange>) -> Vec<ByteRange> {
    // Where every extent kept so far begins and ends. They are disjoint, so of
    // those that begin before a new one ends, only the last can reach into it.
    let mut kept: BTreeMap<ByteOffset, ByteOffset> = BTreeMap::new();
    extents.retain(|extent| {
        let end = extent.end_saturating();
        let apart = kept
            .range(..end)
            .next_back()
            .is_none_or(|(_, &before)| before <= extent.start);
        if apart {
            kept.insert(extent.start, end);
        }
        apart
    });
    extents
}

/// UTF-16LE decode with a documented cap, for names read off the medium.
/// Invalid units decode lossily; the cap bounds allocation independently of
/// any on-disk length (A-BOUNDED-ALLOC).
pub(crate) fn utf16le_name(raw: &[u8], max_chars: usize) -> Option<String> {
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .take(max_chars)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|&unit| unit != 0)
        .collect();
    if units.is_empty() {
        return None;
    }
    Some(String::from_utf16_lossy(&units))
}
