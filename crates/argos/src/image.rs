//! The image of a medium as a file, and the map beside it that says what was read.
//!
//! A copy writes both, and the map is written so that GNU `ddrescue` can go on from it as well
//! as this program. Whoever reads an image finds its map without being told of it: what the
//! copy did not read is then damage, as it was on the medium, and not the zeros that hold its
//! place.
//!
//! A copy of a disk runs as the administrator, in a folder that any program of the person who
//! asked can write to. So a map is a new file each time, which takes the place of the one
//! before, and an image that is there is only written to when it belongs to whom its map does.

use std::fs::{self, File};
use std::io::{self, Read as _, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use argos_device::acquire::CopyMap;
use argos_device::{Source, disks};
use argos_engine::finding::Digest;
use argos_engine::store::Owner;
use sha2::{Digest as _, Sha256};

/// How the file of a map begins, whoever wrote it. The second is what `ddrescue` wrote before
/// version 1.20.
const HEADINGS: [&str; 2] = ["# Mapfile.", "# Rescue Logfile."];

/// What stands in front of the digest of an image in its map. To `ddrescue` it is a comment.
const DIGEST: &str = "# SHA-256 of the image: ";

/// Largest map that is read. One with as many runs as a map may have is smaller.
const MAX_MAP_BYTES: u64 = 64 * 1024 * 1024;

/// Bytes read at once from an image to compute its digest.
const READ_BYTES: usize = 1024 * 1024;

/// The map of a copy, and the file it was read from.
pub struct MapFile {
    pub path: PathBuf,
    pub map: CopyMap,
    /// The digest of the image, when the copy was over and somebody waited for it.
    pub digest: Option<Digest>,
    file: File,
}

impl MapFile {
    /// The map of `image`, if it lies beside it.
    ///
    /// A copy calls it `<image>.map`, and the manual of `ddrescue` calls the one of `hd.img`
    /// `hd.map`. A file of either name that does not begin as a map does is something else.
    pub fn beside(image: &Path) -> anyhow::Result<Option<Self>> {
        for path in [map_path(image), image.with_extension("map")] {
            if fs::metadata(&path).is_ok_and(|found| found.is_file()) {
                let mut begins = Vec::new();
                let opened = File::open(&path);
                let mut file = opened.with_context(|| format!("cannot read {}", path.display()))?;
                let longest = HEADINGS.map(str::len).into_iter().max().unwrap_or(0);
                (&mut file).take(longest as u64).read_to_end(&mut begins)?;
                let is_map = HEADINGS
                    .iter()
                    .any(|own| begins.starts_with(own.as_bytes()));
                if is_map {
                    return Self::read(&path).map(Some);
                }
            }
        }
        Ok(None)
    }

    /// The map in the file at `path`.
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let read = || {
            let file = File::open(path)?;
            let mut bytes = Vec::new();
            (&file).take(MAX_MAP_BYTES + 1).read_to_end(&mut bytes)?;
            Ok::<_, io::Error>((file, bytes))
        };
        let (file, bytes) = read().with_context(|| format!("cannot read {}", path.display()))?;
        ensure!(
            bytes.len() as u64 <= MAX_MAP_BYTES,
            "{} is too large to be the map of a copy",
            path.display()
        );
        // The comments can hold the name of a file, in any encoding.
        let text = String::from_utf8_lossy(&bytes);
        let map = text
            .parse()
            .with_context(|| format!("cannot use {}", path.display()))?;
        let digest = text.lines().find_map(|line| line.strip_prefix(DIGEST));
        Ok(Self {
            path: path.to_path_buf(),
            map,
            digest: digest.and_then(|hex| serde_json::from_value(hex.trim().into()).ok()),
            file,
        })
    }
}

/// Where a copy keeps the map of `image`.
fn map_path(image: &Path) -> PathBuf {
    let mut name = image.as_os_str().to_owned();
    name.push(".map");
    name.into()
}

/// The file that `path` leads to when it is a link. The map of an image lies beside that file,
/// which can be on another disk than the link.
fn behind_link(path: &Path) -> PathBuf {
    let is_link = fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink());
    let target = is_link.then(|| fs::canonicalize(path).ok()).flatten();
    target.unwrap_or_else(|| path.to_path_buf())
}

/// What a job reads: a disk, or an image with the map of the copy that made it.
pub struct Input {
    pub path: PathBuf,
    pub map: Option<MapFile>,
}

impl Input {
    /// The medium at `path`, with the map at `map` or else the one beside it.
    ///
    /// # Errors
    ///
    /// Fails when a disk is given a map, and when a map cannot be read or is none.
    pub fn find(path: &Path, map: Option<&Path>) -> anyhow::Result<Self> {
        let is_disk = disks::is_device(path);
        let map = match map {
            Some(map) if is_disk => bail!(
                "{} is the map of a copy, and {} is a disk, which says by itself what it does \
                 not read",
                map.display(),
                path.display()
            ),
            Some(map) => Some(MapFile::read(map)?),
            None if is_disk => None,
            None => MapFile::beside(&behind_link(path))?,
        };
        Ok(Self {
            path: path.to_path_buf(),
            map,
        })
    }

    /// Opens it, once for every thread that is to read it.
    pub fn open(&self) -> anyhow::Result<Source> {
        let Some(MapFile { path, map, .. }) = &self.map else {
            return Ok(Source::open(&self.path)?);
        };
        Source::open_copy(&self.path, map).with_context(|| {
            format!(
                "{} does not go with the image; move it away if it is the map of another copy",
                path.display()
            )
        })
    }
}

/// The image that a copy writes, and the file that keeps its map.
pub struct Image {
    pub path: PathBuf,
    pub map_path: PathBuf,
    file: File,
    owner: Option<Owner>,
    /// Where the next write goes.
    at: u64,
    /// Where the file ends, and where what was written does. What lies between is zeros.
    len: u64,
    end: u64,
    /// The digest of the first bytes, as far as they came one behind the other.
    hasher: Sha256,
    hashed: u64,
}

impl Image {
    /// Creates the image at `path`, or opens the one that a copy left there with its map.
    ///
    /// # Errors
    ///
    /// Fails when an image is there without a map or a map without an image, when anything
    /// else is in the place of either, and when the image cannot be written.
    pub fn open(path: &Path, owner: Option<Owner>) -> anyhow::Result<(Self, Option<MapFile>)> {
        if fs::metadata(path).is_ok_and(|found| !found.is_file()) {
            bail!(
                "refusing to acquire into {}: an image is written to an ordinary file, and \
                 writing to a device would overwrite it",
                path.display()
            );
        }
        let path = behind_link(path);
        let kept = MapFile::beside(&path)?;
        let (file, map_path) = if let Some(kept) = &kept {
            (reopen(&path, kept)?, kept.path.clone())
        } else {
            let map_path = map_path(&path);
            (create(&path, &map_path)?, map_path)
        };
        let len = file.metadata()?.len();
        let image = Self {
            path,
            map_path,
            file,
            owner,
            at: 0,
            len,
            end: len,
            hasher: Sha256::new(),
            hashed: 0,
        };
        Ok((image, kept))
    }

    /// Gives the image to the account that asked, if there is one.
    pub fn give(&self) -> io::Result<()> {
        self.owner
            .map_or(Ok(()), |owner| owner.take_ownership(&self.file))
    }

    /// The file itself, which can be read.
    pub fn file(&self) -> &File {
        &self.file
    }

    /// How many bytes it has by now.
    pub fn held(&self) -> u64 {
        self.len
    }

    /// What keeps the map of the image from another thread, while the image is written.
    pub fn keeper(&self) -> io::Result<Keeper> {
        Ok(Keeper {
            image: self.file.try_clone()?,
            path: self.map_path.clone(),
            owner: self.owner,
        })
    }

    /// Makes the file as long as what was written, which can end in zeros, and at least `size`.
    pub fn extend(&mut self, size: u64) -> io::Result<()> {
        self.end = self.end.max(size);
        if self.len < self.end {
            self.file.set_len(self.end)?;
            self.len = self.end;
        }
        Ok(())
    }

    /// The SHA-256 of the whole image, reading back what did not come in order. `advance` hears
    /// how many bytes it covers by then, and says whether to go on. `None` when it says no.
    pub fn digest(&mut self, mut advance: impl FnMut(u64) -> bool) -> io::Result<Option<Digest>> {
        let mut buf = vec![0; READ_BYTES];
        self.file.seek(SeekFrom::Start(self.hashed))?;
        while self.hashed < self.len {
            let left = usize::try_from(self.len - self.hashed).unwrap_or(usize::MAX);
            let part = &mut buf[..left.min(READ_BYTES)];
            self.file.read_exact(part)?;
            self.hasher.update(&part);
            self.hashed += part.len() as u64;
            if !advance(self.hashed) {
                return Ok(None);
            }
        }
        Ok(Some(Digest::new(self.hasher.finalize_reset().into())))
    }
}

/// Zeros behind the end of the file are not written: it is made longer when it is of use, and
/// takes no more room than the medium has content.
impl Write for Image {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let end = self.at + buf.len() as u64;
        if self.at < self.len || buf.iter().any(|byte| *byte != 0) {
            self.file.seek(SeekFrom::Start(self.at))?;
            self.file.write_all(buf)?;
            self.len = self.len.max(end);
        }
        if self.at == self.hashed {
            self.hasher.update(buf);
            self.hashed = end;
        }
        self.at = end;
        self.end = self.end.max(end);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Image {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(delta) => self.end.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.at.checked_add_signed(delta),
        };
        self.at = target.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

/// Writes the map of an image that is being written.
pub struct Keeper {
    image: File,
    path: PathBuf,
    owner: Option<Owner>,
}

impl Keeper {
    /// Keeps `map`, and the `digest` of the image if it is known.
    ///
    /// What the map has as read is on the disk before the map is, so that one that is found
    /// after a power cut says nothing that is not true of its image.
    pub fn keep(&self, map: &CopyMap, digest: Option<Digest>) -> io::Result<()> {
        self.image.sync_data()?;
        let mut name = self.path.as_os_str().to_owned();
        name.push(".part");
        let part = PathBuf::from(name);
        // What has this name was left by a copy that was killed, or it is a link.
        match fs::remove_file(&part) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let mut file = File::options().write(true).create_new(true).open(&part)?;
        if let Some(owner) = self.owner {
            // A destination without owners refused it for the image too, and that was said.
            let _ = owner.take_ownership(&file);
        }
        let version = env!("CARGO_PKG_VERSION");
        let digest = digest.map_or_else(String::new, |digest| format!("{DIGEST}{digest}\n"));
        let text = format!("{} Created by Argos {version}\n{digest}{map}", HEADINGS[0]);
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&part, &self.path)
    }
}

/// Creates the image at `path`, whose map will be at `map`.
fn create(path: &Path, map: &Path) -> anyhow::Result<File> {
    ensure!(
        fs::symlink_metadata(map).is_err(),
        "refusing to write the map of the copy over {}, which is something else",
        map.display()
    );
    // Never over an earlier image, which may be the only copy of a medium that no longer reads.
    let mut options = File::options();
    options.read(true).write(true).create_new(true);
    options.open(path).with_context(|| {
        format!(
            "cannot create the image {} (it must not already exist, unless a copy left it there \
             with its map {})",
            path.display(),
            map.display()
        )
    })
}

/// Opens the image that a copy left at `path` with the map `kept`.
fn reopen(path: &Path, kept: &MapFile) -> anyhow::Result<File> {
    let mut options = File::options();
    options.read(true).write(true);
    let file = options.open(path).with_context(|| {
        format!(
            "{} is the map of a copy, and its image {} cannot be opened; move the map away to \
             begin a new copy",
            kept.path.display(),
            path.display()
        )
    })?;
    // Any program of whoever asked can leave a link here that leads to a file of the
    // administrator, and a map that would have it written over.
    ensure!(
        have_one_owner(&file, &kept.file)?,
        "refusing to go on with {}: it belongs to another account than its map {}",
        path.display(),
        kept.path.display()
    );
    Ok(file)
}

/// Whether two files belong to the same account.
fn have_one_owner(one: &File, other: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(one.metadata()?.uid() == other.metadata()?.uid())
    }
    // Windows has no way for one account to become another that a link here could abuse.
    #[cfg(not(unix))]
    {
        let _ = (one, other);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{Input, MapFile};

    #[test]
    fn a_map_is_known_by_how_it_begins_and_found_under_either_name() {
        const MAP: &str = "# Mapfile. Created by GNU ddrescue version 1.30\n0 + 1\n0 512 +\n";
        let dir = tempfile::tempdir().expect("temp dir");
        let at = |name: &str| dir.path().join(name);
        let write = |name: &str, text: &str| fs::write(at(name), text).expect("write a file");
        let found = || {
            let map = MapFile::beside(&at("hd.img")).expect("no map is damaged");
            map.map(|map| map.path)
        };
        write("hd.img", "");
        assert_eq!(found(), None);
        write("hd.img.map", "a chart of the sea");
        write("hd.map", MAP);
        assert_eq!(found(), Some(at("hd.map")));
        write("hd.img.map", &MAP.replace("Mapfile", "Rescue Logfile"));
        assert_eq!(found(), Some(at("hd.img.map")));

        // One that begins as a map and does not go on as one is not passed over in silence, or
        // the zeros of the image would pass for data.
        write(
            "hd.img.map",
            "# Mapfile. Created by GNU ddrescue version 1.30\n0 + 1\n0 5",
        );
        assert!(MapFile::beside(&at("hd.img")).is_err());
        assert!(Input::find(&at("hd.img"), None).is_err());
        // Any file can be named, however it begins.
        write("saved", "0 + 1\n0 512 +\n");
        Input::find(&at("hd.img"), Some(&at("saved"))).expect("a map with another beginning");
        // To a disk a map says nothing. Its name is enough to refuse it.
        let disk = Path::new(r"\\.\PhysicalDrive0");
        assert!(Input::find(disk, Some(&at("saved"))).is_err());
    }
}
