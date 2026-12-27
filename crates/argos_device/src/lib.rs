//! Read-only access to a medium: the disks of this machine, files holding the
//! image of one, and the copy of the first into the second.
//!
//! [`Source`] is the medium being read, whichever kind it is. [`disks`] says
//! which disks there are and which of them a path is on. [`acquire`] copies a
//! medium that is failing before anything else reads it, and a [`map`] says what
//! such a copy has.
//!
//! This is the only crate in the workspace allowed to contain `unsafe`, and the
//! `unsafe` is confined to the platform files. Every open is read-only at the
//! lowest layer, and nothing here offers a way to write to a medium.
//!
//! The root holds what a medium is measured in. Positions count sectors, and
//! an [`Lba`] is never mistaken for a byte offset because the two are not the
//! same type.

#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

use std::fmt;

pub mod acquire;
pub mod disks;
pub mod map;

mod source;

/// What this crate asks an operating system, one file per system.
///
/// Each answers the same four questions: `Disk` opens and reads a disk, `list`
/// names the disks of the machine, `mounted` says what is mounted from which of
/// them, and `overlap` whether a directory is on the disk being read. Whatever
/// can be decided without asking is decided in [`disks`], which is compiled and
/// tested on every target.
mod platform {
    #[cfg(target_os = "linux")]
    mod linux;
    #[cfg(target_os = "linux")]
    pub(crate) use linux::{Disk, list, mounted, overlap};

    #[cfg(target_os = "macos")]
    mod macos;
    #[cfg(target_os = "macos")]
    pub(crate) use macos::{Disk, list, mounted, overlap};

    #[cfg(windows)]
    mod windows;
    #[cfg(windows)]
    pub(crate) use windows::{Disk, list, mounted, overlap};

    /// A system this crate does not know: images can be read, disks cannot.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    mod unknown {
        use std::io;
        use std::path::Path;

        use crate::disks::{DeviceInfo, Mounted, Overlap};
        use crate::{DeviceClass, Geometry, SectorSize, TrimState};

        #[derive(Debug)]
        pub(crate) struct Disk {
            pub(crate) geometry: Geometry,
            pub(crate) physical_sector: SectorSize,
            pub(crate) class: DeviceClass,
            pub(crate) trim: TrimState,
        }

        impl Disk {
            pub(crate) fn open(_path: &Path) -> io::Result<Self> {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "disks cannot be read on this system, only image files",
                ))
            }

            pub(crate) fn read_exact_at(&mut self, _buf: &mut [u8], _at: u64) -> io::Result<()> {
                unreachable!("no disk opens on this system")
            }
        }

        pub(crate) fn list() -> Vec<DeviceInfo> {
            Vec::new()
        }

        pub(crate) fn mounted() -> Vec<Mounted> {
            Vec::new()
        }

        pub(crate) fn overlap(_source: &Path, _out: &Path) -> Overlap {
            Overlap::Unknown
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub(crate) use unknown::{Disk, list, mounted, overlap};
}

pub use source::{OpenError, ReadError, Source};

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
}

impl fmt::Display for Lba {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Size of a logical sector: a power of two from 512 bytes, the least any disk
/// has, to 4,096.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SectorSize(u32);

impl SectorSize {
    /// A sector of `bytes`, or `None` if no disk has one that size.
    #[must_use]
    pub const fn new(bytes: u32) -> Option<Self> {
        if bytes.is_power_of_two() && 512 <= bytes && bytes <= 4096 {
            Some(Self(bytes))
        } else {
            None
        }
    }

    /// The size in bytes.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// A run of sectors: the first of them, and how many there are.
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
        match self.start.0.checked_add(self.sectors) {
            Some(end) => Some(Lba(end)),
            None => None,
        }
    }
}

impl fmt::Display for SectorRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sectors {}..+{}", self.start, self.sectors)
    }
}

/// How a medium is addressed: how large its sectors are and how many it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    sector_size: SectorSize,
    sector_count: u64,
}

impl Geometry {
    /// The whole sectors of `sector_size` that `bytes` hold.
    #[must_use]
    pub const fn new(sector_size: SectorSize, bytes: u64) -> Self {
        Self {
            sector_size,
            sector_count: bytes / sector_size.0 as u64,
        }
    }

    /// Size of every sector.
    #[must_use]
    pub const fn sector_size(self) -> SectorSize {
        self.sector_size
    }

    /// Number of sectors.
    #[must_use]
    pub const fn sector_count(self) -> u64 {
        self.sector_count
    }

    /// Bytes in all the sectors together.
    #[must_use]
    pub const fn capacity_bytes(self) -> u64 {
        // No more than the bytes this was made from.
        self.sector_count * self.sector_size.0 as u64
    }

    /// Byte position of the first sector of `range`, or `None` unless every
    /// sector of it is on the medium.
    #[must_use]
    pub const fn locate(self, range: SectorRange) -> Option<u64> {
        match range.end() {
            Some(end) if end.0 <= self.sector_count => {
                Some(range.start.0 * self.sector_size.0 as u64)
            }
            _ => None,
        }
    }
}

/// What kind of medium is being read.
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

impl DeviceClass {
    /// Class of a disk, from whether the system calls it rotational.
    ///
    /// `None` is a driver that declined to answer, as several USB bridges and
    /// virtual disks do. It is never made into a guess: one way would tell the
    /// user that the data is probably gone when it may not be, and the other
    /// way the reverse.
    pub(crate) const fn from_rotational(rotational: Option<bool>) -> Self {
        match rotational {
            Some(true) => Self::Hdd,
            Some(false) => Self::Ssd,
            None => Self::Unknown,
        }
    }
}

impl fmt::Display for DeviceClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Hdd => "hdd",
            Self::Ssd => "ssd",
            Self::ImageFile => "image file",
            Self::Unknown => "unknown",
        })
    }
}

/// Whether the medium reports the TRIM/UNMAP command as enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrimState {
    /// The medium reports TRIM enabled: deleted blocks are likely already
    /// zeroed by the controller.
    Enabled,
    /// The medium reports TRIM unavailable or disabled.
    Disabled,
    /// The medium did not say, or the platform has no way to ask.
    Unknown,
}

impl TrimState {
    /// TRIM state from a reported flag; `None` is a driver that declined.
    pub(crate) const fn from_flag(enabled: Option<bool>) -> Self {
        match enabled {
            Some(true) => Self::Enabled,
            Some(false) => Self::Disabled,
            None => Self::Unknown,
        }
    }
}

impl fmt::Display for TrimState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Unknown => "unknown",
        })
    }
}

/// Whether a medium is still expected to hold what was deleted from it.
///
/// After TRIM a solid-state controller returns zeros for the blocks a deletion
/// released. So does a hard disk that takes it, as some do whose tracks lie over
/// each other like shingles (SMR), and so does a virtual one. A solid-state disk
/// with TRIM off, which is usual behind a USB bridge, keeps them exactly as
/// other hard disks do.
pub(crate) fn expects_deleted_content(class: DeviceClass, trim: TrimState) -> bool {
    match class {
        DeviceClass::ImageFile => true,
        // TRIM is on nearly everywhere, so silence is not evidence it is off.
        DeviceClass::Ssd => trim == TrimState::Disabled,
        // Most hard disks take none. That one says it does is the only evidence.
        DeviceClass::Hdd | DeviceClass::Unknown => trim != TrimState::Enabled,
    }
}

#[cfg(test)]
mod tests {
    use super::{DeviceClass, TrimState, expects_deleted_content};

    #[test]
    fn a_driver_that_declines_leaves_the_class_unknown() {
        assert_eq!(DeviceClass::from_rotational(Some(true)), DeviceClass::Hdd);
        assert_eq!(DeviceClass::from_rotational(Some(false)), DeviceClass::Ssd);
        assert_eq!(DeviceClass::from_rotational(None), DeviceClass::Unknown);
    }

    #[test]
    fn an_ssd_with_trim_off_still_expects_its_deleted_content() {
        let ssd = |trim| expects_deleted_content(DeviceClass::Ssd, trim);
        assert!(ssd(TrimState::Disabled));
        assert!(!ssd(TrimState::Enabled));
        assert!(!ssd(TrimState::Unknown));
    }

    #[test]
    fn a_hard_disk_expects_its_deleted_content_unless_it_takes_trim() {
        for class in [DeviceClass::Hdd, DeviceClass::Unknown] {
            let expects = |trim| expects_deleted_content(class, trim);
            assert!(expects(TrimState::Unknown), "{class}");
            assert!(expects(TrimState::Disabled), "{class}");
            assert!(!expects(TrimState::Enabled), "{class}");
        }
        // Whatever became of the medium, what its image has stays there.
        for trim in [TrimState::Enabled, TrimState::Disabled, TrimState::Unknown] {
            assert!(expects_deleted_content(DeviceClass::ImageFile, trim));
        }
    }
}
