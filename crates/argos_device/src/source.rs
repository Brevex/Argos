//! The medium being read: a disk, or a file holding the image of one.

use std::backtrace::{Backtrace, BacktraceStatus};
#[cfg(feature = "test-util")]
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::platform::Disk;
use crate::{
    DeviceClass, Geometry, Lba, SectorRange, SectorSize, TrimState, disks, expects_deleted_content,
};

/// Sector size an image is addressed in.
///
/// An image does not record the size its disk had. This is the one virtually
/// every image of a consumer disk uses.
const IMAGE_SECTOR: SectorSize = SectorSize::new(512).expect("a disk can have 512-byte sectors");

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
    geometry: Geometry,
    class: DeviceClass,
    trim: TrimState,
    trailing_bytes: u64,
    /// Where the next read by byte starts.
    position: u64,
    /// One sector, for a read that wants only part of it.
    staged: Buffer,
}

#[derive(Debug)]
enum Medium {
    Disk(Disk),
    Image(File),
    #[cfg(feature = "test-util")]
    Memory {
        data: Buffer,
        /// Where each sector that cannot be read starts.
        bad: BTreeSet<u64>,
    },
}

impl Medium {
    /// Fills `buf` from byte `offset`. Both are whole sectors on the medium.
    fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        match self {
            Self::Disk(disk) => disk.read_exact_at(buf, offset),
            Self::Image(file) => {
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(buf)
            }
            #[cfg(feature = "test-util")]
            Self::Memory { data, bad } => {
                let end = offset + buf.len() as u64;
                if bad.range(offset..end).next().is_some() {
                    return Err(io::Error::other("bad sector"));
                }
                let start = usize::try_from(offset).expect("the data is in memory");
                buf.copy_from_slice(&data.0[start..start + buf.len()]);
                Ok(())
            }
        }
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
            Self::open_image(path)
        };
        opened.map_err(|source| OpenError {
            path: path.to_path_buf(),
            source,
            backtrace: Backtrace::capture(),
        })
    }

    fn open_disk(path: &Path) -> io::Result<Self> {
        let disk = Disk::open(path)?;
        let (geometry, class, trim) = (disk.geometry, disk.class, disk.trim);
        Ok(Self::new(Medium::Disk(disk), geometry, class, trim))
    }

    fn open_image(path: &Path) -> io::Result<Self> {
        // Asked first, because opening a pipe waits for whoever writes to it.
        if !std::fs::metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "it is neither a regular file nor a block device",
            ));
        }
        let file = File::open(path)?;
        let bytes = file.metadata()?.len();
        let geometry = Geometry::new(IMAGE_SECTOR, bytes);
        let mut source = Self::new(
            Medium::Image(file),
            geometry,
            DeviceClass::ImageFile,
            TrimState::Unknown,
        );
        source.trailing_bytes = bytes - geometry.capacity_bytes();
        Ok(source)
    }

    /// A medium holding `data`, on which the sectors `bad` cannot be read.
    ///
    /// # Panics
    ///
    /// Panics when `data` is not whole sectors.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn in_memory(sector_size: SectorSize, data: Vec<u8>, bad: &[u64]) -> Self {
        let geometry = Geometry::new(sector_size, data.len() as u64);
        assert_eq!(
            geometry.capacity_bytes(),
            data.len() as u64,
            "the data must be whole sectors of {} bytes",
            sector_size.get()
        );
        let bad = bad
            .iter()
            .map(|sector| sector * u64::from(sector_size.get()))
            .collect();
        let data = Buffer(data);
        Self::new(
            Medium::Memory { data, bad },
            geometry,
            DeviceClass::Unknown,
            TrimState::Unknown,
        )
    }

    fn new(medium: Medium, geometry: Geometry, class: DeviceClass, trim: TrimState) -> Self {
        Self {
            medium,
            geometry,
            class,
            trim,
            trailing_bytes: 0,
            position: 0,
            staged: Buffer::default(),
        }
    }

    /// How large the medium is and what its sectors are.
    #[must_use]
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// What kind of medium it is.
    #[must_use]
    pub fn class(&self) -> DeviceClass {
        self.class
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
    /// most solid-state disks.
    #[must_use]
    pub fn expects_deleted_content(&self) -> bool {
        expects_deleted_content(self.class, self.trim)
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
        let sector_bytes = self.geometry.sector_size().get() as usize;
        assert!(
            !buf.is_empty() && buf.len().is_multiple_of(sector_bytes),
            "a buffer of {} bytes is not one or more sectors of {sector_bytes}",
            buf.len(),
        );
        let range = SectorRange::new(lba, (buf.len() / sector_bytes) as u64);
        let read = match self.geometry.locate(range) {
            Some(offset) => self.medium.read_exact_at(buf, offset),
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("the medium has {} sectors", self.geometry.sector_count()),
            )),
        };
        read.map_err(|source| ReadError {
            range,
            source,
            backtrace: Backtrace::capture(),
        })
    }
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.geometry.capacity_bytes().saturating_sub(self.position);
        let want = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
        if want == 0 {
            return Ok(0);
        }
        let sector_size = self.geometry.sector_size().get();
        let sector_bytes = sector_size as usize;
        let past_sector = self.position % u64::from(sector_size);

        let read = if let Medium::Image(file) = &mut self.medium {
            // A file is read at any position and length.
            file.seek(SeekFrom::Start(self.position))?;
            file.read(&mut buf[..want])?
        } else if past_sector == 0 && want >= sector_bytes {
            let whole = want - want % sector_bytes;
            self.medium
                .read_exact_at(&mut buf[..whole], self.position)?;
            whole
        } else {
            let sector = self.staged.aligned(sector_bytes, sector_bytes);
            self.medium
                .read_exact_at(sector, self.position - past_sector)?;
            let rest = &sector[usize::try_from(past_sector).unwrap_or(sector_bytes)..];
            let part = want.min(rest.len());
            buf[..part].copy_from_slice(&rest[..part]);
            part
        };
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for Source {
    /// Any position is accepted from the start on. Past the end there is
    /// nothing to read, however far that is.
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.geometry.capacity_bytes().checked_add_signed(delta),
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

/// Memory a read goes through when it cannot go straight to the caller.
///
/// A read that bypasses the system's cache needs memory that starts on a
/// sector boundary, and a caller's promises nothing. Kept from one read to the
/// next.
///
/// What it holds came from the medium, so its `Debug` tells how much there is
/// and never what.
#[derive(Default)]
pub(crate) struct Buffer(Vec<u8>);

impl Buffer {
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

impl fmt::Debug for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes", self.0.len())
    }
}

/// A medium could not be opened.
#[derive(Debug)]
pub struct OpenError {
    path: PathBuf,
    source: io::Error,
    backtrace: Backtrace,
}

impl OpenError {
    /// What was to be opened.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Backtrace captured where the open failed.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { path, source, .. } = self;
        write!(f, "cannot open {} read-only: {source}", path.display())?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl Error for OpenError {
    /// What is under the cause, which the message already gives.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.source()
    }
}

/// Sectors could not be read.
#[derive(Debug)]
pub struct ReadError {
    range: SectorRange,
    source: io::Error,
    backtrace: Backtrace,
}

impl ReadError {
    /// The sectors that were asked for, one or more of which failed.
    #[must_use]
    pub fn range(&self) -> SectorRange {
        self.range
    }

    /// Backtrace captured where the read failed.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { range, source, .. } = self;
        write!(f, "cannot read {range}: {source}")?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl Error for ReadError {
    /// What is under the cause, which the message already gives.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.source()
    }
}

#[cfg(test)]
mod tests {
    use super::Buffer;

    #[test]
    fn a_buffer_starts_on_a_sector_and_never_shows_what_it_holds() {
        let mut buffer = Buffer::default();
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
