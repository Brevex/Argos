//! Read-only access to a medium: block devices, raw image files, and the
//! multi-pass acquisition of one into the other.
//!
//! This is the only crate in the workspace allowed to contain `unsafe`, and the
//! `unsafe` is confined to the platform syscall layer. Every open is read-only at
//! the lowest layer; no write path to a source medium exists.
//!
//! The root holds what a medium is measured in — [`Lba`], [`SectorSize`],
//! [`Geometry`] — and how reading one fails. Positions here count sectors and
//! nothing else does: a sector number is never mistaken for a byte offset,
//! because they are not the same type. All arithmetic over a value a medium
//! could have influenced is checked and returns `Option`.

#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

use std::backtrace::{Backtrace, BacktraceStatus};
use std::error::Error;
use std::fmt;
use std::io;

pub mod acquire;
pub mod class;
pub mod disks;
pub mod inventory;
pub mod mount;
pub mod naming;

mod device;

/// Everything this crate asks an operating system, one file per platform.
///
/// The decisions — which node is a whole disk, what a rotational flag means,
/// where two paths share a disk — live in [`naming`], [`class`] and [`disks`],
/// compiled and tested on every target. Only what has to ask the system is
/// behind `cfg`, and it is here.
mod platform {
    #[cfg(target_os = "linux")]
    pub mod linux;
    #[cfg(target_os = "macos")]
    pub(crate) mod macos;
    #[cfg(windows)]
    pub(crate) mod windows;
}

pub use class::TrimState;
pub use device::{BlockReader, Device, DeviceError, ImageSource};
pub use inventory::{DeviceInfo, MountPoint, ShadowCopy};

#[cfg(feature = "test-util")]
pub use device::{Ctrl, MemDisk};

/// Logical block address: a position on a medium, counted in sectors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lba(u64);

impl Lba {
    /// Address of sector `sector`.
    #[must_use]
    pub const fn new(sector: u64) -> Self {
        Self(sector)
    }

    /// The sector number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Address `sectors` past `self`, or `None` on overflow.
    #[must_use]
    pub const fn checked_add(self, sectors: u64) -> Option<Self> {
        match self.0.checked_add(sectors) {
            Some(sector) => Some(Self(sector)),
            None => None,
        }
    }

    /// Byte position of the first byte of this sector, or `None` on overflow.
    #[must_use]
    pub const fn to_byte_offset(self, sector_size: SectorSize) -> Option<u64> {
        self.0.checked_mul(sector_size.as_u64())
    }
}

impl fmt::Display for Lba {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Size of a logical sector in bytes; guarded to a power of two in
/// `SectorSize::MIN_BYTES..=SectorSize::MAX_BYTES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SectorSize(u32);

impl SectorSize {
    /// Smallest supported logical sector size — 512 bytes, the floor for every
    /// ATA/SCSI/NVMe block device.
    pub(crate) const MIN_BYTES: u32 = 512;

    /// Largest supported logical sector size — 4096 bytes (4Kn devices).
    pub(crate) const MAX_BYTES: u32 = 4096;

    /// Validates `bytes` as a sector size.
    ///
    /// # Errors
    ///
    /// Fails unless `bytes` is a power of two in `MIN_BYTES..=MAX_BYTES`.
    pub fn from_u32(bytes: u32) -> Result<Self, GeometryError> {
        if bytes.is_power_of_two() && (Self::MIN_BYTES..=Self::MAX_BYTES).contains(&bytes) {
            Ok(Self(bytes))
        } else {
            Err(GeometryError::new(bytes))
        }
    }

    /// Like [`SectorSize::from_u32`], for values known at compile time.
    ///
    /// # Panics
    ///
    /// Panics if `bytes` is not a power of two in `MIN_BYTES..=MAX_BYTES`; in a
    /// `const` context this is a compile error.
    #[must_use]
    pub const fn new(bytes: u32) -> Self {
        assert!(
            bytes.is_power_of_two() && bytes >= Self::MIN_BYTES && bytes <= Self::MAX_BYTES,
            "sector size must be a power of two in 512..=4096"
        );
        Self(bytes)
    }

    /// The sector size in bytes.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// The sector size in bytes, widened for offset arithmetic.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0 as u64
    }
}

impl fmt::Display for SectorSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes", self.0)
    }
}

impl TryFrom<u32> for SectorSize {
    type Error = GeometryError;

    fn try_from(bytes: u32) -> Result<Self, Self::Error> {
        Self::from_u32(bytes)
    }
}

/// A contiguous run of sectors: `start` inclusive, `sectors` long.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SectorRange {
    /// First sector of the run.
    pub start: Lba,
    /// Number of sectors in the run.
    pub sectors: u64,
}

impl SectorRange {
    /// The run of `sectors` sectors starting at `start`.
    #[must_use]
    pub const fn new(start: Lba, sectors: u64) -> Self {
        Self { start, sectors }
    }

    /// First sector past the end of the run, or `None` on overflow.
    #[must_use]
    pub const fn end(self) -> Option<Lba> {
        self.start.checked_add(self.sectors)
    }
}

impl fmt::Display for SectorRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sectors {}..+{}", self.start, self.sectors)
    }
}

/// A value could not be interpreted as valid storage geometry.
#[derive(Debug)]
pub struct GeometryError {
    bytes: u32,
    backtrace: Backtrace,
}

impl GeometryError {
    fn new(bytes: u32) -> Self {
        Self {
            bytes,
            backtrace: Backtrace::capture(),
        }
    }

    /// The rejected value.
    #[must_use]
    pub fn bytes(&self) -> u32 {
        self.bytes
    }

    /// Backtrace captured where the value was rejected.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for GeometryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid sector size: {} bytes (must be a power of two in {}..={})",
            self.bytes,
            SectorSize::MIN_BYTES,
            SectorSize::MAX_BYTES
        )?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl Error for GeometryError {}

/// Geometry of a medium: sector size, extent and device class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    /// Logical sector size used for all addressing on this medium.
    pub sector_size: SectorSize,
    /// Total number of addressable sectors.
    pub sector_count: u64,
    /// What kind of medium this is.
    pub class: DeviceClass,
}

impl Geometry {
    /// Geometry of a `class` medium with `sector_count` sectors of `sector_size`.
    #[must_use]
    pub const fn new(sector_size: SectorSize, sector_count: u64, class: DeviceClass) -> Self {
        Self {
            sector_size,
            sector_count,
            class,
        }
    }

    /// Total capacity in bytes, or `None` on overflow.
    #[must_use]
    pub const fn capacity_bytes(&self) -> Option<u64> {
        self.sector_count.checked_mul(self.sector_size.as_u64())
    }

    /// Whether `range` (starting at `lba`, `sectors` long) lies within the medium.
    #[must_use]
    pub const fn contains(&self, lba: Lba, sectors: u64) -> bool {
        match lba.get().checked_add(sectors) {
            Some(end) => end <= self.sector_count,
            None => false,
        }
    }
}

/// Kind of medium behind a [`BlockSource`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeviceClass {
    /// Rotational disk: sequential access dominates throughput.
    Hdd,
    /// Solid-state device: TRIM may have erased deleted data.
    Ssd,
    /// A file holding a raw image of a medium.
    ImageFile,
    /// The class could not be determined.
    Unknown,
}

impl fmt::Display for DeviceClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Hdd => "hdd",
            Self::Ssd => "ssd",
            Self::ImageFile => "image file",
            Self::Unknown => "unknown",
        };
        f.write_str(name)
    }
}

/// Sector-addressed, read-only access to a medium under analysis.
///
/// Implementations report unreadable regions as [`ReadError`]s — corruption and bad
/// sectors are the expected operating condition, never a reason to panic — and must
/// never fabricate data for sectors they could not read.
pub trait BlockSource: Send {
    /// The medium's geometry, queried once at open time.
    fn geometry(&self) -> Geometry;

    /// Reads exactly `buf.len()` bytes starting at the first byte of sector `lba`.
    ///
    /// # Errors
    ///
    /// Fails when the range lies outside the medium, when the underlying medium
    /// reports unreadable sectors, or on an I/O fault. On error the contents of
    /// `buf` are unspecified and must not be used.
    ///
    /// # Panics
    ///
    /// Implementations panic if `buf.len()` is zero or not a multiple of the sector
    /// size — that is a caller bug, not a property of the medium.
    fn read_at(&mut self, lba: Lba, buf: &mut [u8]) -> Result<(), ReadError>;
}

/// A read from a [`BlockSource`] failed.
///
/// Carries the failed range so reports can map damage precisely; accessors expose
/// what a caller can act on without making internal failure modes public API.
#[derive(Debug)]
pub struct ReadError {
    lba: Lba,
    sectors: u64,
    kind: ReadErrorKind,
    backtrace: Backtrace,
}

#[derive(Debug)]
enum ReadErrorKind {
    BadSector,
    OutOfRange { sector_count: u64 },
    Io(io::Error),
}

impl ReadError {
    /// The medium reported the range starting at `lba` unreadable.
    #[must_use]
    pub fn bad_sector(lba: Lba, sectors: u64) -> Self {
        Self::with_kind(lba, sectors, ReadErrorKind::BadSector)
    }

    /// The requested range does not fit a medium of `sector_count` sectors.
    #[must_use]
    pub fn out_of_range(lba: Lba, sectors: u64, sector_count: u64) -> Self {
        Self::with_kind(lba, sectors, ReadErrorKind::OutOfRange { sector_count })
    }

    /// An I/O fault occurred while reading the range.
    #[must_use]
    pub fn io(lba: Lba, sectors: u64, source: io::Error) -> Self {
        Self::with_kind(lba, sectors, ReadErrorKind::Io(source))
    }

    fn with_kind(lba: Lba, sectors: u64, kind: ReadErrorKind) -> Self {
        Self {
            lba,
            sectors,
            kind,
            backtrace: Backtrace::capture(),
        }
    }

    /// First sector of the failed range.
    #[must_use]
    pub fn lba(&self) -> Lba {
        self.lba
    }

    /// Length of the failed range in sectors.
    #[must_use]
    pub fn sectors(&self) -> u64 {
        self.sectors
    }

    /// Whether the medium itself reported the sectors unreadable.
    #[must_use]
    pub fn is_bad_sector(&self) -> bool {
        matches!(self.kind, ReadErrorKind::BadSector)
    }

    /// Whether the request lay outside the medium.
    #[must_use]
    pub fn is_out_of_range(&self) -> bool {
        matches!(self.kind, ReadErrorKind::OutOfRange { .. })
    }

    /// Backtrace captured where the failure was detected.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "read of sectors {}..+{} failed: ",
            self.lba, self.sectors
        )?;
        match &self.kind {
            ReadErrorKind::BadSector => f.write_str("medium reports bad sector"),
            ReadErrorKind::OutOfRange { sector_count } => {
                write!(f, "range exceeds medium of {sector_count} sectors")
            }
            ReadErrorKind::Io(source) => write!(f, "i/o fault: {source}"),
        }?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl Error for ReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.kind {
            ReadErrorKind::Io(source) => Some(source),
            ReadErrorKind::BadSector | ReadErrorKind::OutOfRange { .. } => None,
        }
    }
}
