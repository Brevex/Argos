//! The medium being read: a disk, or a file holding the image of one.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::map::{Map, State};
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
    physical_sector: SectorSize,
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
    Image {
        file: File,
        /// What the copy that made it did not read, in order and with something read between
        /// any two.
        unread: Box<[Range<u64>]>,
    },
    #[cfg(feature = "test-util")]
    Memory {
        data: Buffer,
        fails: Fails,
    },
}

impl Medium {
    /// Fills `buf` from byte `offset`. Both are whole sectors on the medium.
    fn read_exact_at(&mut self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        match self {
            Self::Disk(disk) => disk.read_exact_at(buf, offset),
            Self::Image { file, unread } => {
                if read_until(unread, offset) < offset + buf.len() as u64 {
                    return Err(not_in_the_copy());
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
fn read_until(unread: &[Range<u64>], offset: u64) -> u64 {
    let next = unread.partition_point(|run| run.end <= offset);
    unread
        .get(next)
        .map_or(u64::MAX, |run| run.start.max(offset))
}

fn not_in_the_copy() -> io::Error {
    io::Error::other("the copy that made this image did not read it")
}

/// Says of the bytes of each read of a medium in memory whether it fails.
#[cfg(feature = "test-util")]
struct Fails(Box<dyn FnMut(Range<u64>) -> bool + Send>);

#[cfg(feature = "test-util")]
impl fmt::Debug for Fails {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Fails(..)")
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
        opened.map_err(|source| OpenError::new(path, source))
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
    pub fn open_copy(path: impl AsRef<Path>, map: &Map) -> Result<Self, OpenError> {
        let path = path.as_ref();
        Self::open_image(path, Some(map)).map_err(|source| OpenError::new(path, source))
    }

    fn open_disk(path: &Path) -> io::Result<Self> {
        let disk = Disk::open(path)?;
        let (geometry, physical_sector) = (disk.geometry, disk.physical_sector);
        let (class, trim) = (disk.class, disk.trim);
        Ok(Self {
            physical_sector,
            class,
            trim,
            ..Self::new(Medium::Disk(disk), geometry)
        })
    }

    fn open_image(path: &Path, map: Option<&Map>) -> io::Result<Self> {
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
            Some(map) => unread(map, held)?,
            None => (held, Vec::new()),
        };
        let unread = unread.into_boxed_slice();
        let geometry = Geometry::new(IMAGE_SECTOR, bytes);
        Ok(Self {
            class: DeviceClass::ImageFile,
            trailing_bytes: bytes - geometry.capacity_bytes(),
            ..Self::new(Medium::Image { file, unread }, geometry)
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
        let (data, fails) = (Buffer(data), Fails(Box::new(fails)));
        Self::new(Medium::Memory { data, fails }, geometry)
    }

    /// The same medium, whose sectors are really of `size`.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn with_physical_sector(mut self, size: SectorSize) -> Self {
        self.physical_sector = size;
        self
    }

    /// A medium of which nothing is known but how it is addressed.
    fn new(medium: Medium, geometry: Geometry) -> Self {
        Self {
            medium,
            geometry,
            physical_sector: geometry.sector_size(),
            class: DeviceClass::Unknown,
            trim: TrimState::Unknown,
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

    /// The sectors that the medium really has, each of which holds one or more of those that it
    /// is addressed in. Such a sector fails as a whole.
    ///
    /// Where the system does not say, they are taken for the same.
    #[must_use]
    pub fn physical_sector(&self) -> SectorSize {
        self.physical_sector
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
    /// most solid-state disks and on some hard disks.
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

        let read = if let Medium::Image { file, unread } = &mut self.medium {
            // A file is read at any position and length.
            let there = read_until(unread, self.position) - self.position;
            if there == 0 {
                return Err(not_in_the_copy());
            }
            let want = usize::try_from(there).unwrap_or(usize::MAX).min(want);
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

/// How large the medium was whose copy `map` is of, and what is missing from an image of it
/// that has `held` bytes.
fn unread(map: &Map, held: u64) -> io::Result<(u64, Vec<Range<u64>>)> {
    let needed = map.image_len();
    if needed > held {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("its map has more as read than the {held} bytes of it"),
        ));
    }
    let bytes = map.size().max(held);
    let mut unread: Vec<Range<u64>> = Vec::new();
    // Of what the map does not speak of, nothing says that it was read.
    let behind = (map.size()..bytes, State::Untried);
    let runs = map.runs().chain([behind]);
    for (run, _) in runs.filter(|(_, state)| *state != State::Read) {
        match unread.last_mut() {
            Some(last) if last.end == run.start => last.end = run.end,
            _ => unread.push(run),
        }
    }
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
    fn new(path: &Path, source: io::Error) -> Self {
        Self {
            path: path.to_path_buf(),
            source,
            backtrace: Backtrace::capture(),
        }
    }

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
