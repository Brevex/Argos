//! The output directory: artifact files, previews and the scan manifest.
//!
//! [`Store`] is the [`ArtifactSink`] of a scan. Every artifact is streamed to
//! disk as the scan reads it, and everything ends up in a machine-readable
//! `manifest.json` carrying full provenance: the exact source extents, the
//! stage that recovered them, the evidence tier and the hash (A-PROVENANCE).
//!
//! [`Folder`] is where all of it is created, for the account that asked.
//!
//! The manifest is deliberate report output and may carry a recovered file
//! name; log and error messages never do (A-NO-CONTENT-IN-LOGS).

use std::backtrace::{Backtrace, BacktraceStatus};
use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::finding::{Artifact, ArtifactSink, Digest};
use crate::manifest::{ArtifactRecord, MANIFEST_FILE, Manifest};
use crate::session::ScanReport;

/// Subdirectory of the output holding preview images.
///
/// Separate from the artifacts on purpose: it is the one part of a session
/// directory that holds derived rather than recovered bytes, so a viewer can
/// be given access to it without being given access to the evidence
/// (`A-DTO-VERSIONED`).
pub const PREVIEW_DIR: &str = "previews";

/// Bytes copied per streaming step while writing an artifact.
///
/// One megabyte puts a three-megabyte photograph on disk in three writes
/// rather than the forty-eight of a default buffer, and is the same buffer for
/// every artifact of a run (`M-MEM-REUSE`).
const COPY_CHUNK_BYTES: usize = 1024 * 1024;

/// Fewest digits in the name of an artifact's file.
const NAME_DIGITS: usize = 6;

/// Writes artifacts and the manifest into one output directory.
#[derive(Debug)]
pub struct Store {
    folder: Folder,
    records: Vec<ArtifactRecord>,
    /// Where each digest's record sits in `records`: the first one, when two
    /// carry the same digest. A whole-disk recovery writes hundreds of
    /// thousands of them, and each is found again for its preview and for what
    /// triage said about it.
    by_digest: HashMap<Digest, usize>,
    /// Reused streaming buffer, so saving many artifacts does not allocate per
    /// artifact.
    copy_buf: Vec<u8>,
}

impl Store {
    /// Creates an empty store that writes into `folder`.
    #[must_use]
    pub fn new(folder: Folder) -> Self {
        Self {
            folder,
            records: Vec::new(),
            by_digest: HashMap::new(),
            copy_buf: Vec::new(),
        }
    }

    /// Records saved so far, in save order.
    #[must_use]
    pub fn records(&self) -> &[ArtifactRecord] {
        &self.records
    }

    fn push(&mut self, record: ArtifactRecord) {
        self.by_digest
            .entry(record.sha256)
            .or_insert(self.records.len());
        self.records.push(record);
    }

    /// The record `digest` was stored under, if this store holds one.
    fn record_of(&mut self, digest: Digest) -> Option<&mut ArtifactRecord> {
        let index = *self.by_digest.get(&digest)?;
        self.records.get_mut(index)
    }

    /// Writes `manifest.json` and returns its path.
    ///
    /// `report` is what the scan returned, or `None` for one that failed: a
    /// manifest is written either way, because artifacts already on disk
    /// without one would be bytes nothing can attribute to a sector
    /// (`A-PROVENANCE`).
    ///
    /// # Errors
    ///
    /// Fails when the manifest cannot be serialized or written.
    pub fn finish(
        mut self,
        tool_version: &str,
        source: &str,
        report: Option<&ScanReport>,
    ) -> Result<PathBuf, ReportError> {
        for annotation in report.iter().flat_map(|report| &report.annotations) {
            if let Some(record) = self.record_of(annotation.sha256) {
                record.annotate(annotation);
            }
        }
        let told = report.map_or_else(
            || Manifest {
                scan_state: "failed".to_owned(),
                ..Manifest::default()
            },
            |report| Manifest {
                scan_state: report.state.to_string(),
                rejected_candidates: report.rejected_candidates,
                unreadable: report.unreadable.clone(),
                triage: Some(report.triage.clone()),
                coverage: Some(report.coverage.clone()),
                volumes: report.volumes.clone(),
                fragmentation: report.fragmentation.clone(),
                lost_files: report.lost_files.clone(),
                ..Manifest::default()
            },
        );
        let manifest = Manifest {
            tool_version: tool_version.to_owned(),
            source: source.to_owned(),
            artifacts: std::mem::take(&mut self.records),
            ..told
        };
        manifest.write(&mut self.folder)
    }
}

impl ArtifactSink for Store {
    type Error = ReportError;

    /// Streams `bytes` into the output directory and records the artifact.
    ///
    /// The file is named `<index>.<extension>` from its position in the store
    /// and its format. One that cannot be written whole is removed: left there,
    /// it would be bytes in the output directory that no manifest record
    /// describes (A-PROVENANCE).
    fn accept(&mut self, artifact: &Artifact<'_>, bytes: &mut dyn Read) -> Result<(), Self::Error> {
        let name = format!(
            "{:0NAME_DIGITS$}.{}",
            self.records.len(),
            artifact.finding.format.extension()
        );
        let length = artifact.finding.length();
        self.folder.write(&name, |file| {
            stream(bytes, file, &mut self.copy_buf, length)
        })?;
        self.push(ArtifactRecord::new(artifact, Some(name)));
        Ok(())
    }

    fn omit(&mut self, artifact: &Artifact<'_>) -> Result<(), Self::Error> {
        self.push(ArtifactRecord::new(artifact, None));
        Ok(())
    }

    /// Writes the preview of an artifact already saved, named by its hash, so
    /// that a rerun overwrites rather than accumulating. One of an artifact
    /// this store never saved is dropped.
    fn preview(&mut self, sha256: Digest, jpeg: &[u8]) -> Result<(), Self::Error> {
        if !self.by_digest.contains_key(&sha256) {
            return Ok(());
        }
        let name = format!("{sha256}.jpg");
        self.folder
            .folder(PREVIEW_DIR)?
            .write(&name, |file| file.write_all(jpeg))?;
        if let Some(record) = self.record_of(sha256) {
            record.preview = Some(format!("{PREVIEW_DIR}/{name}"));
        }
        Ok(())
    }
}

/// Whether the folder `path` holds results of an earlier run: a manifest, or
/// files under the numbers a [`Store`] gives its own.
///
/// Every run counts from zero, so one that writes there would write over them.
///
/// # Errors
///
/// Fails when the folder is there and cannot be read.
pub fn holds_results(path: impl AsRef<Path>) -> io::Result<bool> {
    let entries = match fs::read_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        entries => entries?,
    };
    for entry in entries {
        let name = PathBuf::from(entry?.file_name());
        let is_numbered = name.extension().is_some()
            && name.file_stem().is_some_and(|stem| {
                stem.len() >= NAME_DIGITS && stem.as_encoded_bytes().iter().all(u8::is_ascii_digit)
            });
        if is_numbered || name.as_os_str() == MANIFEST_FILE {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Copies `bytes`, which must be `length` of them, into `file`.
fn stream(bytes: &mut dyn Read, file: &mut File, buf: &mut Vec<u8>, length: u64) -> io::Result<()> {
    buf.resize(COPY_CHUNK_BYTES, 0);
    let mut written = 0_u64;
    loop {
        let n = bytes.read(buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        written += n as u64;
    }
    if written == length {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "short artifact: expected {length} bytes from the source, got {written}"
        )))
    }
}

/// A session directory could not be written, or read back.
#[derive(Debug)]
pub struct ReportError {
    /// What was being done to the path, as the message says it.
    verb: &'static str,
    path: PathBuf,
    source: io::Error,
    backtrace: Backtrace,
}

impl ReportError {
    pub(crate) fn reading(path: &Path, source: io::Error) -> Self {
        Self::new("read", path, source)
    }

    pub(crate) fn writing(path: &Path, source: io::Error) -> Self {
        Self::new("write", path, source)
    }

    fn new(verb: &'static str, path: &Path, source: io::Error) -> Self {
        Self {
            verb,
            path: path.to_path_buf(),
            source,
            backtrace: Backtrace::capture(),
        }
    }

    /// The path the failure concerns.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Backtrace captured where the failure was detected.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for ReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            verb, path, source, ..
        } = self;
        write!(f, "cannot {verb} {}: {source}", path.display())?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl Error for ReportError {
    /// What is under the cause, which the message already gives.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.source()
    }
}

/// The account that asked for a job a privileged process does.
///
/// Whoever runs the job finds out who that is; the engine is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    uid: u32,
    gid: Option<u32>,
}

impl Owner {
    /// The account with this user id, and optionally this group.
    ///
    /// Not every way of becoming the administrator says which group asked, and
    /// leaving the group alone is better than guessing at one.
    #[must_use]
    pub fn new(uid: u32, gid: Option<u32>) -> Self {
        Self { uid, gid }
    }

    /// Gives an open file to this account.
    ///
    /// The file and not its name, which may lead to another file by now. Does
    /// nothing on Windows, where a file inherits the access rules of its
    /// folder: whoever chose the folder keeps the access they had to it.
    ///
    /// # Errors
    ///
    /// Fails when the file system cannot represent the change (FAT and exFAT
    /// have no ownership at all), or when this process may not make it.
    pub fn give(self, file: &File) -> io::Result<()> {
        #[cfg(unix)]
        return std::os::unix::fs::fchown(file, Some(self.uid), self.gid);
        #[cfg(not(unix))]
        {
            let _ = file;
            Ok(())
        }
    }
}

/// A folder that a job fills with files for the account that asked.
///
/// A scan of a raw device runs as the administrator, and the person who asked
/// for it could not use what came back if it stayed the administrator's.
///
/// Any program of theirs can leave a link in the folder, or on the way to it,
/// and the administrator must neither write over what a link leads to nor give
/// it away. So what already has the name of a new file is removed and never
/// opened, and ownership changes through the open file. On Linux the folder
/// itself stays open too, and one that takes its place later receives nothing.
#[derive(Debug)]
pub struct Folder {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    open: File,
    /// Who the files are given to. `None` when nobody was named, and after the
    /// first refusal: on that file system every file would be refused.
    owner: Option<Owner>,
    refusal: Option<io::Error>,
}

impl Folder {
    /// Creates the folder `path`, and every one above it that is missing.
    ///
    /// They are given to `owner`. One that was there keeps the owner it has,
    /// because a person may name `/tmp` or the top of a disk, unless it is
    /// empty: then a dialog that runs as the administrator has just made it. A
    /// destination that allows no change of owner fails nothing, as the files
    /// are written either way: [`Folder::refusal`] says why.
    ///
    /// # Errors
    ///
    /// Fails when the folder cannot be created or read.
    pub fn create(path: impl AsRef<Path>, owner: Option<Owner>) -> Result<Self, ReportError> {
        let path = path.as_ref();
        let failed = |error| ReportError::writing(path, error);
        #[cfg(unix)]
        let new: Vec<&Path> = path
            .ancestors()
            .take_while(|folder| !folder.as_os_str().is_empty() && !folder.exists())
            .collect();
        fs::create_dir_all(path).map_err(failed)?;
        #[cfg(unix)]
        let open = File::open(path).map_err(failed)?;
        #[cfg(unix)]
        let refusal = owner.and_then(|owner| hand_over(owner, &open, path, &new).err());
        #[cfg(not(unix))]
        let refusal = None;
        Ok(Self {
            path: path.to_path_buf(),
            #[cfg(target_os = "linux")]
            open,
            owner: owner.filter(|_| refusal.is_none()),
            refusal,
        })
    }

    /// Creates the folder `name` in this one, or takes the one that is there.
    ///
    /// # Errors
    ///
    /// Fails when it cannot be created or read.
    pub fn folder(&self, name: &str) -> Result<Self, ReportError> {
        let at = self.at(name);
        if fs::symlink_metadata(&at).is_ok_and(|found| !found.is_dir()) {
            self.remove(name);
        }
        let mut folder = Self::create(at, self.owner)?;
        folder.path = self.path.join(name);
        Ok(folder)
    }

    /// Creates the file `name`, in place of whatever has that name.
    ///
    /// # Errors
    ///
    /// Fails when it cannot be created.
    pub fn file(&mut self, name: &str) -> Result<File, ReportError> {
        self.remove(name);
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(self.at(name))
            .map_err(|error| ReportError::writing(&self.path.join(name), error))?;
        if let Some(Err(refusal)) = self.owner.map(|owner| owner.give(&file)) {
            self.owner = None;
            self.refusal = Some(refusal);
        }
        Ok(file)
    }

    /// Creates the file `name` and has `with` write it. One that could not be
    /// written whole is removed.
    ///
    /// # Errors
    ///
    /// Fails when it cannot be created, and when `with` does.
    pub fn write<T>(
        &mut self,
        name: &str,
        with: impl FnOnce(&mut File) -> io::Result<T>,
    ) -> Result<T, ReportError> {
        with(&mut self.file(name)?).map_err(|error| {
            self.remove(name);
            ReportError::writing(&self.path.join(name), error)
        })
    }

    /// Removes the file `name`, if there is one. Whoever creates another in its
    /// place finds out whether that worked.
    pub fn remove(&self, name: &str) {
        let _ = fs::remove_file(self.at(name));
    }

    /// Where this folder is, as it was named.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Why what is written here stays with the administrator, when it does.
    #[must_use]
    pub fn refusal(&self) -> Option<&io::Error> {
        self.refusal.as_ref()
    }

    /// The path that leads the system to `name` in this folder.
    fn at(&self, name: &str) -> PathBuf {
        #[cfg(target_os = "linux")]
        return Path::new("/proc/self/fd")
            .join(self.open.as_raw_fd().to_string())
            .join(name);
        #[cfg(not(target_os = "linux"))]
        self.path.join(name)
    }
}

/// Gives `owner` the folders in `new`, just created on the way to `path`, and
/// says whether they may have what is written into `path`, which is `open`.
///
/// They may not when a link that is not the administrator's leads to a folder
/// that is not theirs. Whoever made the link would come to own files among
/// those of the system.
#[cfg(unix)]
fn hand_over(owner: Owner, open: &File, path: &Path, new: &[&Path]) -> io::Result<()> {
    for folder in new {
        let created = File::open(folder)?;
        let (found, named) = (created.metadata()?, fs::symlink_metadata(folder)?);
        if (found.dev(), found.ino()) != (named.dev(), named.ino()) {
            return Err(io::Error::other("a link has taken its place"));
        }
        owner.give(&created)?;
    }
    if open.metadata()?.uid() == owner.uid {
        return Ok(());
    }
    let is_foreign_link = |part: fs::Metadata| part.is_symlink() && part.uid() != 0;
    if path
        .ancestors()
        .any(|part| fs::symlink_metadata(part).is_ok_and(is_foreign_link))
    {
        return Err(io::Error::other(
            "a link leads there, and the folder belongs to another account",
        ));
    }
    if fs::read_dir(path)?.next().is_none() {
        owner.give(open)?;
    }
    Ok(())
}
