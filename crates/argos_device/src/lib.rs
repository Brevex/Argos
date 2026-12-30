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

const IMAGE_SECTOR: SectorSize = SectorSize::new(512).expect("a disk can have 512-byte sectors");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lba(u64);

impl Lba {
    #[must_use]
    pub const fn new(sector: u64) -> Self {
        Self(sector)
    }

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SectorSize(u32);

impl SectorSize {
    #[must_use]
    pub const fn new(bytes: u32) -> Option<Self> {
        if bytes.is_power_of_two() && 512 <= bytes && bytes <= 4096 {
            Some(Self(bytes))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SectorRange {
    pub start: Lba,
    pub sectors: u64,
}

impl SectorRange {
    #[must_use]
    pub const fn new(start: Lba, sectors: u64) -> Self {
        Self { start, sectors }
    }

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    sector_size: SectorSize,
    sector_count: u64,
}

impl Geometry {
    #[must_use]
    pub const fn new(sector_size: SectorSize, bytes: u64) -> Self {
        Self {
            sector_size,
            sector_count: bytes / sector_size.0 as u64,
        }
    }

    #[must_use]
    pub const fn sector_size(self) -> SectorSize {
        self.sector_size
    }

    #[must_use]
    pub const fn sector_count(self) -> u64 {
        self.sector_count
    }

    #[must_use]
    pub const fn capacity_bytes(self) -> u64 {
        self.sector_count * self.sector_size.0 as u64
    }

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeviceClass {
    Hdd,
    Ssd,
    ImageFile,
    Unknown,
}

impl DeviceClass {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrimState {
    Enabled,
    Disabled,
    Unknown,
}

impl TrimState {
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

pub(crate) fn expects_deleted_content(class: DeviceClass, trim: TrimState) -> bool {
    match class {
        DeviceClass::ImageFile => true,
        DeviceClass::Ssd => trim == TrimState::Disabled,
        DeviceClass::Hdd | DeviceClass::Unknown => trim != TrimState::Enabled,
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MediumInfo {
    pub(crate) geometry: Geometry,
    pub(crate) physical_sector: SectorSize,
    pub(crate) class: DeviceClass,
    pub(crate) trim: TrimState,
}

impl MediumInfo {
    fn of_size(geometry: Geometry, class: DeviceClass) -> Self {
        Self {
            geometry,
            physical_sector: geometry.sector_size(),
            class,
            trim: TrimState::Unknown,
        }
    }
}

#[derive(Debug)]
pub struct Source {
    medium: Medium,
    info: MediumInfo,
    trailing_bytes: u64,
    position: u64,
    sector_buffer: AlignedBuffer,
}

impl Source {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, OpenError> {
        let path = path.as_ref();
        let opened = if disks::is_device(path) {
            Self::open_disk(path)
        } else {
            Self::open_image(path, None)
        };
        opened.map_err(|cause| OpenError::new(path, cause))
    }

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
        let geometry = Geometry::new(IMAGE_SECTOR, bytes);
        let info = MediumInfo::of_size(geometry, DeviceClass::ImageFile);
        Ok(Self {
            trailing_bytes: bytes - geometry.capacity_bytes(),
            ..Self::new(Medium::Image { file, unread }, info)
        })
    }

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

    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn with_physical_sector(mut self, size: SectorSize) -> Self {
        self.info.physical_sector = size;
        self
    }

    fn new(medium: Medium, info: MediumInfo) -> Self {
        Self {
            medium,
            info,
            trailing_bytes: 0,
            position: 0,
            sector_buffer: AlignedBuffer::default(),
        }
    }

    #[must_use]
    pub fn geometry(&self) -> Geometry {
        self.info.geometry
    }

    #[must_use]
    pub fn physical_sector(&self) -> SectorSize {
        self.info.physical_sector
    }

    #[must_use]
    pub fn class(&self) -> DeviceClass {
        self.info.class
    }

    #[must_use]
    pub fn trailing_bytes(&self) -> u64 {
        self.trailing_bytes
    }

    #[must_use]
    pub fn expects_deleted_content(&self) -> bool {
        expects_deleted_content(self.info.class, self.info.trim)
    }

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

impl Seek for Source {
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

#[derive(Debug)]
enum Medium {
    Disk(Disk),
    Image {
        file: File,
        unread: Box<[Range<u64>]>,
    },
    #[cfg(feature = "test-util")]
    Memory {
        data: AlignedBuffer,
        fails: FailurePredicate,
    },
}

impl Medium {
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

#[cfg(feature = "test-util")]
struct FailurePredicate(Box<dyn FnMut(Range<u64>) -> bool + Send>);

#[cfg(feature = "test-util")]
impl fmt::Debug for FailurePredicate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FailurePredicate(..)")
    }
}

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

fn readable_until(unread: &[Range<u64>], offset: u64) -> u64 {
    let next = unread.partition_point(|run| run.end <= offset);
    unread
        .get(next)
        .map_or(u64::MAX, |run| run.start.max(offset))
}

fn not_copied_error() -> io::Error {
    io::Error::other("the copy that made this image did not read it")
}

fn find_unread_ranges(map: &CopyMap, held: u64) -> io::Result<(u64, Box<[Range<u64>]>)> {
    if map.min_image_len() > held {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("its map has more as read than the {held} bytes of it"),
        ));
    }
    let bytes = map.size().max(held);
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

#[derive(Default)]
pub(crate) struct AlignedBuffer(Vec<u8>);

impl AlignedBuffer {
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

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Debug, thiserror::Error)]
#[error("cannot read {range}: {cause}")]
pub struct ReadError {
    range: SectorRange,
    cause: io::Error,
}

impl ReadError {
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
