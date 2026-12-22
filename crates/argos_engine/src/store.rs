//! The output directory: artifact files, previews and the scan manifest.
//!
//! [`Store`] is the [`ArtifactSink`] that owns one output directory. Every
//! artifact is streamed to disk as the scan reads it, and everything ends up
//! in a machine-readable `manifest.json` carrying full provenance: the exact
//! source extents, the stage that recovered them, the evidence tier and the
//! hash (A-PROVENANCE).
//!
//! The manifest is deliberate report output and may carry a recovered file
//! name; log and error messages never do (A-NO-CONTENT-IN-LOGS).

use std::backtrace::{Backtrace, BacktraceStatus};
use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::finding::{Artifact, ArtifactSink, Digest};
use crate::manifest::{ArtifactRecord, Manifest};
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

/// Writes artifacts and the manifest into one output directory.
#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    records: Vec<ArtifactRecord>,
    /// Where each digest's record sits in `records`: the first one, when two
    /// carry the same digest. A whole-disk recovery writes hundreds of
    /// thousands of them, and each is found again for its preview and for what
    /// triage said about it.
    by_digest: HashMap<Digest, usize>,
    /// Who every file is given to once it is written. `None` when nobody was
    /// named, and when the directory itself was refused: its files are on the
    /// same file system and would be refused one by one.
    owner: Option<Owner>,
    /// Why the directory could not be given to its owner.
    refusal: Option<io::Error>,
    /// Reused streaming buffer, so saving many artifacts does not allocate per
    /// artifact.
    copy_buf: Vec<u8>,
    /// Whether the preview directory has been created and handed over.
    ///
    /// Lazily, and once: a session that rendered no previews should not be left
    /// with an empty `previews/` explaining nothing.
    previews_ready: bool,
}

impl Store {
    /// Creates `dir` (and parents) and an empty store over it.
    ///
    /// `owner` is the account the recovered files belong to. A scan of a raw
    /// device runs elevated, so without it every file would be the
    /// administrator's and the person who asked for the recovery could not use
    /// what came back. A destination that does not allow it fails nothing, as
    /// the bytes are recovered either way: [`Store::refusal`] says why.
    ///
    /// # Errors
    ///
    /// Fails when the directory cannot be created.
    pub fn create(dir: impl AsRef<Path>, owner: Option<Owner>) -> Result<Self, ReportError> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir).map_err(|source| ReportError::writing(dir, source))?;
        let refusal = owner.and_then(|owner| owner.give(dir).err());
        Ok(Self {
            dir: dir.to_path_buf(),
            records: Vec::new(),
            by_digest: HashMap::new(),
            owner: owner.filter(|_| refusal.is_none()),
            refusal,
            copy_buf: Vec::new(),
            previews_ready: false,
        })
    }

    /// The directory this store writes into.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Why what is written here stays with the administrator, when it does.
    #[must_use]
    pub fn refusal(&self) -> Option<&io::Error> {
        self.refusal.as_ref()
    }

    /// Gives one file this store just created to the account that asked.
    ///
    /// Failures are dropped on purpose: the directory was handed over a moment
    /// ago on the same filesystem, so a file that refuses is a surprise with
    /// nowhere useful to be reported — and losing a recovered artifact over
    /// its ownership would be the wrong trade in a recovery tool.
    fn give(&self, path: &Path) {
        if let Some(owner) = self.owner {
            let _ = owner.give(path);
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

    /// Copies `bytes` into a new file at `path`, which must hold `length` of
    /// them.
    fn copy(&mut self, path: &Path, bytes: &mut dyn Read, length: u64) -> io::Result<()> {
        let mut out = File::create(path)?;
        self.copy_buf.resize(COPY_CHUNK_BYTES, 0);
        let mut written = 0_u64;
        loop {
            let n = bytes.read(&mut self.copy_buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&self.copy_buf[..n])?;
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

    /// The preview directory, created and handed over on the first call.
    fn preview_dir(&mut self) -> Result<PathBuf, ReportError> {
        let dir = self.dir.join(PREVIEW_DIR);
        if !self.previews_ready {
            fs::create_dir_all(&dir).map_err(|source| ReportError::writing(&dir, source))?;
            self.give(&dir);
            self.previews_ready = true;
        }
        Ok(dir)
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
        let path = manifest.write(&self.dir)?;
        self.give(&path);
        Ok(path)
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
            "{:06}.{}",
            self.records.len(),
            artifact.finding.format.extension()
        );
        let path = self.dir.join(&name);
        if let Err(source) = self.copy(&path, bytes, artifact.finding.length()) {
            let _ = fs::remove_file(&path);
            return Err(ReportError::writing(&path, source));
        }
        self.give(&path);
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
        let path = self.preview_dir()?.join(&name);
        fs::write(&path, jpeg).map_err(|source| ReportError::writing(&path, source))?;
        self.give(&path);
        if let Some(record) = self.record_of(sha256) {
            record.preview = Some(format!("{PREVIEW_DIR}/{name}"));
        }
        Ok(())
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
/// Whoever runs the scan finds out who that is; the engine is told.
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

    /// Gives `path` to this account.
    ///
    /// Does nothing on Windows, where a file inherits the access rules of its
    /// folder: whoever chose the folder keeps the access they had to it.
    ///
    /// # Errors
    ///
    /// Fails when the file system cannot represent the change (FAT and exFAT
    /// have no ownership at all), or when this process may not make it.
    pub fn give(self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        return std::os::unix::fs::chown(path, Some(self.uid), self.gid);
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::{Owner, Store};

    #[test]
    fn files_go_to_the_account_the_directory_could_be_given_to() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let mine = dir.path().metadata().expect("a directory just created");
        let me = Owner::new(mine.uid(), Some(mine.gid()));
        let create = |owner| Store::create(dir.path(), owner).expect("the directory is there");

        let store = create(None);
        assert!(store.refusal().is_none() && store.owner.is_none());

        // Every account may give away to itself what it owns, so this makes the
        // real call without privileges.
        let store = create(Some(me));
        assert!(store.refusal().is_none());
        assert_eq!(store.owner, Some(me));

        // Only the administrator may give a file to somebody else.
        let stranger = Owner::new(mine.uid() ^ 1, None);
        let store = create(Some(stranger));
        let allowed = mine.uid() == 0;
        assert_eq!(store.refusal().is_none(), allowed);
        assert_eq!(store.owner, allowed.then_some(stranger));
    }
}
