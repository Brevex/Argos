//! Read-only access to a medium: the disks of this machine, files holding the
//! image of one, and the copy of the first into the second.
//!
//! [`Source`] is the medium being read, whichever kind it is. [`disks`] says
//! which disks there are and which of them a path is on. [`acquire`] copies a
//! medium that is failing before anything else reads it, and says in a
//! [`CopyMap`] what such a copy has.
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
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::iter;
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::acquire::{CopyMap, RegionState};
use crate::platform::Disk;

pub mod acquire;
pub mod disks;

/// What this crate asks an operating system, one file per system.
///
/// Each answers the same four questions: `Disk` opens and reads a disk, `list`
/// names the disks of the machine, `list_mounts` says what is mounted from which of
/// them, and `overlap` whether a directory is on the disk being read. Whatever
/// can be decided without asking is decided in [`disks`], which is compiled and
/// tested on every target.
mod platform {
    #[cfg(target_os = "linux")]
    mod linux;
    #[cfg(target_os = "linux")]
    pub(crate) use linux::{Disk, list, list_mounts, overlap};

    #[cfg(target_os = "macos")]
    mod macos;
    #[cfg(target_os = "macos")]
    pub(crate) use macos::{Disk, list, list_mounts, overlap};

    #[cfg(windows)]
    mod windows;
    #[cfg(windows)]
    pub(crate) use windows::{Disk, list, list_mounts, overlap};

    /// A system this crate does not know: images can be read, disks cannot.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    mod unknown {
        use std::io;
        use std::path::Path;

        use crate::MediumInfo;
        use crate::disks::{BackedMount, DeviceInfo, Overlap};

        #[derive(Debug)]
        pub(crate) struct Disk {
            pub(crate) info: MediumInfo,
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

        pub(crate) fn list_mounts() -> Vec<BackedMount> {
            Vec::new()
        }

        pub(crate) fn overlap(_source: &Path, _out: &Path) -> Overlap {
            Overlap::Unknown
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub(crate) use unknown::{Disk, list, list_mounts, overlap};
}

/// Sector size an image is addressed in.
///
/// An image does not record the size its disk had. This is the one virtually
/// every image of a consumer disk uses.
const IMAGE_SECTOR_SIZE: SectorSize =
    SectorSize::new(512).expect("a disk can have 512-byte sectors");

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
    pub const fn byte_offset_of(self, range: SectorRange) -> Option<u64> {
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

/// What a medium says of itself.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MediumInfo {
    pub(crate) geometry: Geometry,
    pub(crate) physical_sector: SectorSize,
    pub(crate) class: DeviceClass,
    pub(crate) trim: TrimState,
}

impl MediumInfo {
    /// What is known of a medium that says nothing but its size.
    fn of_size(geometry: Geometry, class: DeviceClass) -> Self {
        Self {
            geometry,
            physical_sector: geometry.sector_size(),
            class,
            trim: TrimState::Unknown,
        }
    }
}

/// A medium opened read-only, by sector or by byte.
///
/// Reading by sector is for a copy, which has to know exactly which sectors
/// failed. Everything that interprets what is on the medium reads by byte,
/// through [`Read`] and [`Seek`], at any position and length.
///
/// Damage is the expected condition: a sector that cannot be read is an error
/// of that read, and what was in the buffer then is not data.
#[derive(Debug)]
pub struct Source {
    medium: Medium,
    info: MediumInfo,
    trailing_bytes: u64,
    /// Where the next read by byte starts.
    position: u64,
    /// One sector, for a read that wants only part of it.
    sector_buffer: AlignedBuffer,
}

#[derive(Debug)]
enum Medium {
    Disk(Disk),
    Image {
        file: File,
        /// What the copy that made it did not read, in order and with something read between
        /// any two.
        unread: Box<[Range<u64>]>,
    },
    #[cfg(feature = "test-util")]
    Memory {
        data: AlignedBuffer,
        fails: FailurePredicate,
    },
}

impl Medium {
    /// Fills `buf` from byte `offset`. Both are whole sectors on the medium.
    fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        match self {
            Self::Disk(disk) => disk.read_exact_at(buf, offset),
            Self::Image { file, unread } => {
                if readable_until(unread, offset) < offset + buf.len() as u64 {
                    return Err(not_copied_error());
                }
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(buf)
            }
            #[cfg(feature = "test-util")]
            Self::Memory { data, fails } => {
                if fails.0(offset..offset + buf.len() as u64) {
                    return Err(io::Error::other("bad sector"));
                }
                let start = usize::try_from(offset).expect("the data is in memory");
                buf.copy_from_slice(&data.0[start..start + buf.len()]);
                Ok(())
            }
        }
    }
}

/// How far what was read of an image goes on from `offset`. No further than `offset` when it
/// lies in `unread`.
fn readable_until(unread: &[Range<u64>], offset: u64) -> u64 {
    let next = unread.partition_point(|run| run.end <= offset);
    unread
        .get(next)
        .map_or(u64::MAX, |run| run.start.max(offset))
}

fn not_copied_error() -> io::Error {
    io::Error::other("the copy that made this image did not read it")
}

/// Says of the bytes of each read of a medium in memory whether it fails.
#[cfg(feature = "test-util")]
struct FailurePredicate(Box<dyn FnMut(Range<u64>) -> bool + Send>);

#[cfg(feature = "test-util")]
impl fmt::Debug for FailurePredicate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FailurePredicate(..)")
    }
}

impl Source {
    /// Opens the disk or the image file at `path`, read-only.
    ///
    /// # Errors
    ///
    /// Fails when `path` is neither, when the system refuses to open it, and
    /// when a disk does not say how large it is.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, OpenError> {
        let path = path.as_ref();
        let opened = if disks::is_device(path) {
            Self::open_disk(path)
        } else {
            Self::open_image(path, None)
        };
        opened.map_err(|cause| OpenError::new(path, cause))
    }

    /// Opens the image file at `path`, of which `map` says what its medium gave.
    ///
    /// The rest are zeros that say nothing, or is behind the end of the file. To read it is an
    /// error, as it was on the medium, and the image is as large as that was.
    ///
    /// # Errors
    ///
    /// Fails when `path` is not a file, when the system refuses to open it, and when the file
    /// ends before something that the map has as read. It is then the map of another copy.
    pub fn open_copy(path: impl AsRef<Path>, map: &CopyMap) -> Result<Self, OpenError> {
        let path = path.as_ref();
        Self::open_image(path, Some(map)).map_err(|cause| OpenError::new(path, cause))
    }

    fn open_disk(path: &Path) -> io::Result<Self> {
        let disk = Disk::open(path)?;
        let info = disk.info;
        Ok(Self::new(Medium::Disk(disk), info))
    }

    fn open_image(path: &Path, map: Option<&CopyMap>) -> io::Result<Self> {
        // Asked first, because opening a pipe waits for whoever writes to it.
        if !std::fs::metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "it is neither a regular file nor a block device",
            ));
        }
        let file = File::open(path)?;
        let held = file.metadata()?.len();
        let (bytes, unread) = match map {
            Some(map) => find_unread_ranges(map, held)?,
            None => (held, Box::default()),
        };
        let geometry = Geometry::new(IMAGE_SECTOR_SIZE, bytes);
        let info = MediumInfo::of_size(geometry, DeviceClass::ImageFile);
        Ok(Self {
            trailing_bytes: bytes - geometry.capacity_bytes(),
            ..Self::new(Medium::Image { file, unread }, info)
        })
    }

    /// A medium holding `data`, on which a read fails when `fails` says so of its bytes.
    ///
    /// # Panics
    ///
    /// Panics when `data` is not whole sectors.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn in_memory(
        sector_size: SectorSize,
        data: Vec<u8>,
        fails: impl FnMut(Range<u64>) -> bool + Send + 'static,
    ) -> Self {
        let geometry = Geometry::new(sector_size, data.len() as u64);
        assert_eq!(
            geometry.capacity_bytes(),
            data.len() as u64,
            "the data must be whole sectors of {} bytes",
            sector_size.get()
        );
        let medium = Medium::Memory {
            data: AlignedBuffer(data),
            fails: FailurePredicate(Box::new(fails)),
        };
        Self::new(medium, MediumInfo::of_size(geometry, DeviceClass::Unknown))
    }

    /// The same medium, whose sectors are really of `size`.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn with_physical_sector(mut self, size: SectorSize) -> Self {
        self.info.physical_sector = size;
        self
    }

    /// A medium of which nothing is known but how it is addressed.
    fn new(medium: Medium, info: MediumInfo) -> Self {
        Self {
            medium,
            info,
            trailing_bytes: 0,
            position: 0,
            sector_buffer: AlignedBuffer::default(),
        }
    }

    /// How large the medium is and what its sectors are.
    #[must_use]
    pub fn geometry(&self) -> Geometry {
        self.info.geometry
    }

    /// The sectors that the medium really has, each of which holds one or more of those that it
    /// is addressed in. Such a sector fails as a whole.
    ///
    /// Where the system does not say, they are taken for the same.
    #[must_use]
    pub fn physical_sector(&self) -> SectorSize {
        self.info.physical_sector
    }

    /// What kind of medium it is.
    #[must_use]
    pub fn class(&self) -> DeviceClass {
        self.info.class
    }

    /// Bytes after the last whole sector of an image, which are not read.
    ///
    /// Not zero for an image that was cut short. A report has to say so, or it
    /// would claim to cover more than it did.
    #[must_use]
    pub fn trailing_bytes(&self) -> u64 {
        self.trailing_bytes
    }

    /// Whether the medium is still expected to hold what was deleted from it.
    ///
    /// It is not where the controller has probably erased it, as TRIM does on
    /// most solid-state disks and on some hard disks.
    #[must_use]
    pub fn expects_deleted_content(&self) -> bool {
        expects_deleted_content(self.info.class, self.info.trim)
    }

    /// Fills `buf` with the sectors from `lba` on.
    ///
    /// # Errors
    ///
    /// Fails when any of the sectors cannot be read or is not on the medium.
    /// What `buf` holds then is not data.
    ///
    /// # Panics
    ///
    /// Panics when `buf` is empty or is not whole sectors.
    pub fn read_at(&mut self, lba: Lba, buf: &mut [u8]) -> Result<(), ReadError> {
        let geometry = self.info.geometry;
        let sector_bytes = geometry.sector_size().get() as usize;
        assert!(
            !buf.is_empty() && buf.len().is_multiple_of(sector_bytes),
            "a buffer of {} bytes is not one or more sectors of {sector_bytes}",
            buf.len(),
        );
        let range = SectorRange::new(lba, (buf.len() / sector_bytes) as u64);
        let read = match geometry.byte_offset_of(range) {
            Some(offset) => self.medium.read_exact_at(buf, offset),
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("the medium has {} sectors", geometry.sector_count()),
            )),
        };
        read.map_err(|cause| ReadError { range, cause })
    }

    /// Reads by byte from what reads whole sectors only: as many as `buf` holds, or a part of one.
    fn read_sectors(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let sector_size = self.info.geometry.sector_size().get();
        let sector_bytes = sector_size as usize;
        let past_sector = self.position % u64::from(sector_size);
        if past_sector == 0 && buf.len() >= sector_bytes {
            let whole = buf.len() - buf.len() % sector_bytes;
            self.medium
                .read_exact_at(&mut buf[..whole], self.position)?;
            return Ok(whole);
        }
        let sector = self.sector_buffer.aligned(sector_bytes, sector_bytes);
        self.medium
            .read_exact_at(sector, self.position - past_sector)?;
        let rest = &sector[usize::try_from(past_sector).unwrap_or(sector_bytes)..];
        let part = buf.len().min(rest.len());
        buf[..part].copy_from_slice(&rest[..part]);
        Ok(part)
    }
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let capacity = self.info.geometry.capacity_bytes();
        let left = usize::try_from(capacity.saturating_sub(self.position)).unwrap_or(usize::MAX);
        let want = left.min(buf.len());
        if want == 0 {
            return Ok(0);
        }
        let buf = &mut buf[..want];
        let read = if let Medium::Image { file, unread } = &mut self.medium {
            read_image(file, unread, self.position, buf)?
        } else {
            self.read_sectors(buf)?
        };
        self.position += read as u64;
        Ok(read)
    }
}

/// An image reads at any position and length, up to the next range that its copy did not read.
fn read_image(
    file: &mut File,
    unread: &[Range<u64>],
    position: u64,
    buf: &mut [u8],
) -> io::Result<usize> {
    let readable = readable_until(unread, position) - position;
    if readable == 0 {
        return Err(not_copied_error());
    }
    let want = usize::try_from(readable)
        .unwrap_or(usize::MAX)
        .min(buf.len());
    file.seek(SeekFrom::Start(position))?;
    file.read(&mut buf[..want])
}

impl Seek for Source {
    /// Any position is accepted from the start on. Past the end there is
    /// nothing to read, however far that is.
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self
                .info
                .geometry
                .capacity_bytes()
                .checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        };
        self.position = target.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "a position before the start of the medium",
            )
        })?;
        Ok(self.position)
    }
}

/// How large the medium was whose copy `map` is of, and what is missing from an image of it
/// that has `held` bytes.
fn find_unread_ranges(map: &CopyMap, held: u64) -> io::Result<(u64, Box<[Range<u64>]>)> {
    if map.min_image_len() > held {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("its map has more as read than the {held} bytes of it"),
        ));
    }
    let bytes = map.size().max(held);
    // Behind the end of its map nothing says that an image was read.
    let runs: Vec<Range<u64>> = map
        .runs()
        .filter(|(_, state)| *state != RegionState::Read)
        .map(|(run, _)| run)
        .chain(iter::once(map.size()..bytes))
        .collect();
    let unread = runs
        .chunk_by(|before, after| before.end == after.start)
        .map(|joined| joined[0].start..joined[joined.len() - 1].end)
        .collect();
    Ok((bytes, unread))
}

/// Memory a read goes through when it cannot go straight to the caller.
///
/// A read that bypasses the system's cache needs memory that starts on a
/// sector boundary, and a caller's promises nothing. Kept from one read to the
/// next.
///
/// What it holds came from the medium, so its `Debug` tells how much there is
/// and never what.
#[derive(Default)]
pub(crate) struct AlignedBuffer(Vec<u8>);

impl AlignedBuffer {
    /// `len` bytes starting on a multiple of `align`, a power of two.
    pub(crate) fn aligned(&mut self, len: usize, align: usize) -> &mut [u8] {
        let needed = len + align;
        if self.0.len() < needed {
            self.0.resize(needed, 0);
        }
        let start = self.0.as_ptr().align_offset(align);
        &mut self.0[start..start + len]
    }
}

impl fmt::Debug for AlignedBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes", self.0.len())
    }
}

/// A medium could not be opened.
#[derive(Debug, thiserror::Error)]
#[error("cannot open {path} read-only: {cause}")]
pub struct OpenError {
    path: PathBuf,
    cause: io::Error,
}

impl OpenError {
    fn new(path: &Path, cause: io::Error) -> Self {
        let path = path.to_owned();
        Self { path, cause }
    }

    /// What was to be opened.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Sectors could not be read.
#[derive(Debug, thiserror::Error)]
#[error("cannot read {range}: {cause}")]
pub struct ReadError {
    range: SectorRange,
    cause: io::Error,
}

impl ReadError {
    /// The sectors that were asked for, one or more of which failed.
    #[must_use]
    pub fn range(&self) -> SectorRange {
        self.range
    }
}

#[cfg(test)]
mod tests {
    use super::{AlignedBuffer, DeviceClass, TrimState, expects_deleted_content};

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

    #[test]
    fn a_buffer_starts_on_a_sector_and_never_shows_what_it_holds() {
        let mut buffer = AlignedBuffer::default();
        for (len, align) in [(512, 512), (8192, 4096), (512, 512)] {
            let bytes = buffer.aligned(len, align);
            assert_eq!(bytes.len(), len);
            assert_eq!(bytes.as_ptr().addr() % align, 0);
            bytes.fill(0xAB);
        }
        let shown = format!("{buffer:?}");
        assert_eq!(shown, "12288 bytes", "content of the medium was shown");
    }
}
