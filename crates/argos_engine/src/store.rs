//! The output directory: artifact files, previews and the scan manifest.
//!
//! [`Store`] is the [`ArtifactSink`] of a scan. It streams every artifact to
//! disk as the scan reads it, and writes a `manifest.json` that says of each
//! which extents it came from, what found it, how strong the evidence is and
//! its hash (`A-PROVENANCE`).
//!
//! [`Folder`] is where all of it is created, for the account that asked.
//!
//! The manifest may name a recovered file. Messages never do
//! (`A-NO-CONTENT-IN-LOGS`).
//!
//! The manifest: what a session recovered, as a file other programs can read.
//!
//! Exports, reports and the window all read a session from here. A fact the
//! engine has a type for is recorded as that type, so the serialized form of
//! those types is part of this file's format, and sessions written by earlier
//! versions hold it.
//!
//! A manifest may name recovered files. Logs and error messages never do
//! (`A-NO-CONTENT-IN-LOGS`).

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ScanReport;
use crate::carve::{BrokenImage, Cost};
use crate::finding::{
    Artifact, ArtifactSink, ByteOffset, ByteRange, Confidence, Digest, Format, LostFile,
    ResumePoint, Stage, display_as_serialized, unix_seconds,
};
use crate::fs::Volume;
use crate::fs::ntfs::Census;
use crate::triage::{Annotation, Decision, Standing, TriageLabel};

/// Folder of the output that holds previews.
///
/// On its own, because it is the one part of a session with derived bytes and
/// not recovered ones, and a viewer can be given access to it alone
/// (`A-DTO-VERSIONED`).
pub const PREVIEW_DIR: &str = "previews";

/// Bytes copied per step while writing an artifact: a photograph takes three
/// writes, and all artifacts share the buffer (`M-MEM-REUSE`).
const COPY_CHUNK_BYTES: usize = 1024 * 1024;

/// Fewest digits in the name of an artifact's file.
const NAME_DIGITS: usize = 6;

/// Writes artifacts and the manifest into one output directory.
#[derive(Debug)]
pub struct Store {
    folder: Folder,
    records: Vec<ArtifactRecord>,
    /// Where each digest's record sits in `records`, the first when two carry
    /// the same. A run writes hundreds of thousands, and each is found again
    /// for its preview and its label.
    by_digest: HashMap<Digest, usize>,
    copy_buffer: Vec<u8>,
}

impl Store {
    /// Creates an empty store that writes into `folder`.
    #[must_use]
    pub fn new(folder: Folder) -> Self {
        Self {
            folder,
            records: Vec::new(),
            by_digest: HashMap::new(),
            copy_buffer: Vec::new(),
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
    fn find_record(&mut self, digest: Digest) -> Option<&mut ArtifactRecord> {
        let index = *self.by_digest.get(&digest)?;
        self.records.get_mut(index)
    }

    /// Writes `manifest.json` and returns its path.
    ///
    /// `report` is what the scan returned, or `None` for one that failed. Its
    /// artifacts need a manifest too: without one, nothing says which sectors
    /// they came from (`A-PROVENANCE`).
    ///
    /// # Errors
    ///
    /// Fails when the manifest cannot be serialized or written.
    pub fn finish(
        mut self,
        tool_version: &str,
        source: &str,
        report: Option<&ScanReport>,
    ) -> Result<PathBuf, StoreError> {
        for annotation in report.iter().flat_map(|report| &report.annotations) {
            if let Some(record) = self.find_record(annotation.sha256) {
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
                leftovers: report.leftovers.clone(),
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
    type Error = StoreError;

    /// Streams `bytes` into the output directory and records the artifact.
    ///
    /// The file is named `<index>.<extension>`, from its position in the store
    /// and its format. One that cannot be written whole is removed, because no
    /// record describes it (`A-PROVENANCE`).
    fn accept(&mut self, artifact: &Artifact<'_>, bytes: &mut dyn Read) -> Result<(), Self::Error> {
        let name = format!(
            "{:0NAME_DIGITS$}.{}",
            self.records.len(),
            artifact.finding.format.extension()
        );
        let length = artifact.length;
        self.folder.write_file(&name, |file| {
            copy_exactly(bytes, file, &mut self.copy_buffer, length)
        })?;
        self.push(ArtifactRecord::new(artifact, Some(name)));
        Ok(())
    }

    fn omit(&mut self, artifact: &Artifact<'_>) -> Result<(), Self::Error> {
        self.push(ArtifactRecord::new(artifact, None));
        Ok(())
    }

    /// Writes the preview of a saved artifact, named by its hash. One of an
    /// artifact this store never saved is dropped.
    fn preview(&mut self, sha256: Digest, jpeg: &[u8]) -> Result<(), Self::Error> {
        if !self.by_digest.contains_key(&sha256) {
            return Ok(());
        }
        let name = format!("{sha256}.jpg");
        self.folder
            .subfolder(PREVIEW_DIR)?
            .write_file(&name, |file| file.write_all(jpeg))?;
        if let Some(record) = self.find_record(sha256) {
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
fn copy_exactly(
    bytes: &mut dyn Read,
    file: &mut File,
    buf: &mut Vec<u8>,
    length: u64,
) -> io::Result<()> {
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
#[derive(Debug, thiserror::Error)]
#[error("cannot {verb} {path}: {cause}")]
pub struct StoreError {
    /// What was being done to the path, as the message says it.
    verb: &'static str,
    path: PathBuf,
    cause: io::Error,
}

impl StoreError {
    pub(crate) fn reading(path: &Path, cause: io::Error) -> Self {
        Self::new("read", path, cause)
    }

    pub(crate) fn writing(path: &Path, cause: io::Error) -> Self {
        Self::new("write", path, cause)
    }

    fn new(verb: &'static str, path: &Path, cause: io::Error) -> Self {
        let path = path.to_owned();
        Self { verb, path, cause }
    }
}

/// The account that asked for a job a privileged process does. Whoever runs the
/// job finds out which that is, and tells the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    uid: u32,
    gid: Option<u32>,
}

impl Owner {
    /// The account with this user id and, if known, this group. Not every way
    /// of becoming the administrator says which group asked. The group of a
    /// file then stays as it is.
    #[must_use]
    pub fn new(uid: u32, gid: Option<u32>) -> Self {
        Self { uid, gid }
    }

    /// Gives an open file to this account.
    ///
    /// The file and not its name, which may lead to another file by now. Does
    /// nothing on Windows, where a file inherits the access rules of its
    /// folder.
    ///
    /// # Errors
    ///
    /// Fails when the file system has no owners (FAT, exFAT), or when this
    /// process may not change them.
    pub fn take_ownership(self, file: &File) -> io::Result<()> {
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
/// A scan of a disk runs as the administrator, and the person who asked could
/// not use files that stayed the administrator's.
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
    handle: File,
    /// Who the files are given to. `None` when nobody was named, and after the
    /// first refusal, which every other file would meet too.
    owner: Option<Owner>,
    refusal: Option<io::Error>,
}

impl Folder {
    /// Creates the folder `path`, and every one above it that is missing, and
    /// gives them to `owner`.
    ///
    /// One that was there keeps the owner it has, because a person may name
    /// `/tmp` or the top of a disk, unless it is empty: then a dialog that runs
    /// as the administrator has just made it. When the destination allows no
    /// change of owner, the files are written all the same, and
    /// [`Folder::refusal`] says why.
    ///
    /// # Errors
    ///
    /// Fails when the folder cannot be created or read.
    pub fn create(path: impl AsRef<Path>, owner: Option<Owner>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        let failed = |error| StoreError::writing(path, error);
        #[cfg(unix)]
        let new: Vec<&Path> = path
            .ancestors()
            .take_while(|folder| !folder.as_os_str().is_empty() && !folder.exists())
            .collect();
        fs::create_dir_all(path).map_err(failed)?;
        #[cfg(unix)]
        let open = File::open(path).map_err(failed)?;
        #[cfg(unix)]
        let refusal = owner.and_then(|owner| transfer_ownership(owner, &open, path, &new).err());
        #[cfg(not(unix))]
        let refusal = None;
        Ok(Self {
            path: path.to_path_buf(),
            #[cfg(target_os = "linux")]
            handle: open,
            owner: owner.filter(|_| refusal.is_none()),
            refusal,
        })
    }

    /// Creates the folder `name` in this one, or takes the one that is there.
    ///
    /// # Errors
    ///
    /// Fails when it cannot be created or read.
    pub fn subfolder(&self, name: &str) -> Result<Self, StoreError> {
        let at = self.system_path(name);
        if fs::symlink_metadata(&at).is_ok_and(|found| !found.is_dir()) {
            self.remove_file(name);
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
    pub fn create_file(&mut self, name: &str) -> Result<File, StoreError> {
        self.remove_file(name);
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(self.system_path(name))
            .map_err(|error| StoreError::writing(&self.path.join(name), error))?;
        if let Some(Err(refusal)) = self.owner.map(|owner| owner.take_ownership(&file)) {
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
    pub fn write_file<T>(
        &mut self,
        name: &str,
        with: impl FnOnce(&mut File) -> io::Result<T>,
    ) -> Result<T, StoreError> {
        with(&mut self.create_file(name)?).map_err(|error| {
            self.remove_file(name);
            StoreError::writing(&self.path.join(name), error)
        })
    }

    /// Removes the file `name`, if there is one. Whoever creates another in its
    /// place finds out whether that worked.
    pub fn remove_file(&self, name: &str) {
        let _ = fs::remove_file(self.system_path(name));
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
    fn system_path(&self, name: &str) -> PathBuf {
        #[cfg(target_os = "linux")]
        return Path::new("/proc/self/fd")
            .join(self.handle.as_raw_fd().to_string())
            .join(name);
        #[cfg(not(target_os = "linux"))]
        self.path.join(name)
    }
}

/// Gives `owner` the folders in `new`, just created on the way to `path`, and
/// says whether they may have what is written into `path`, which is `open`.
///
/// They may not when a link that is not the administrator's leads to a folder
/// that is not theirs: whoever made the link would come to own files among
/// those of the system.
#[cfg(unix)]
fn transfer_ownership(owner: Owner, open: &File, path: &Path, new: &[&Path]) -> io::Result<()> {
    for folder in new {
        let created = File::open(folder)?;
        let (found, named) = (created.metadata()?, fs::symlink_metadata(folder)?);
        if (found.dev(), found.ino()) != (named.dev(), named.ino()) {
            return Err(io::Error::other("a link has taken its place"));
        }
        owner.take_ownership(&created)?;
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
        owner.take_ownership(open)?;
    }
    Ok(())
}

/// Name of the manifest file inside the output directory.
pub(crate) const MANIFEST_FILE: &str = "manifest.json";

/// Bytes of write buffer. A large medium has hundreds of thousands of records,
/// serialized one field at a time.
const WRITE_BUFFER_BYTES: usize = 1024 * 1024;

/// Why an artifact was recorded and its bytes were not written.
const BELOW_SIZE_FLOOR: &str = "below-size-floor";

/// The scan manifest: tool identity, source description and every artifact.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Manifest {
    /// `CARGO_PKG_VERSION` of the binary that wrote this file.
    pub tool_version: String,
    /// User-supplied description of the scanned source (path or label).
    pub source: String,
    /// How the run ended: `finished`, `cancelled` or `failed`. Every run leaves
    /// a manifest, so that no file of it goes without its origin
    /// (`A-PROVENANCE`).
    pub scan_state: String,
    /// Signature hits that failed validation and were not recovered.
    pub rejected_candidates: u64,
    /// Bytes the medium refused to read. What they held is unknown.
    pub unreadable: Vec<ByteRange>,
    /// How triage ran over this scan. Absent when the scan failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage: Option<TriageRun>,
    /// What the run reached and what it left. It tells a medium that held
    /// nothing more from a run that did not look (`A-CONFIDENCE-HONEST`).
    /// Absent when the scan failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    /// Volumes the run located, those of earlier formats among them. Metadata
    /// can be read only where one was found.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<Volume>,
    /// Images that break off and no file system could complete, whether or not
    /// the search that followed did. One is not here when the place where it
    /// begins has an owner: a file of today, or an image that came back.
    ///
    /// A photograph that is among the artifacts as a whole one is here as well
    /// when its pixels are torn. It can be the halves of two.
    ///
    /// Finding these is what takes a scan its hours. Searching from them again,
    /// with more time or a lower floor, takes minutes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fragmentation: Vec<BrokenImage>,
    /// Where the data of JPEGs lies that nothing has, in the order of the medium:
    /// the pieces that a later search can still find. When there are too many it
    /// is the longest.
    ///
    /// Absent when the surface was never looked at, and in a manifest of an
    /// earlier version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leftovers: Option<Vec<ByteRange>>,
    /// Pictures and films that a file system had and lost, and that did not come
    /// back under their names, folder by folder. No volume of today has one of
    /// that name and size.
    ///
    /// They are no artifacts: no extent is claimed (`A-CONFIDENCE-HONEST`). What
    /// one of them held can be among the artifacts without a name. A manifest of
    /// an earlier version lists only those of NTFS whose volume was not found.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lost_files: Vec<LostFile>,
    /// Every artifact the run accounts for, those it did not write
    /// ([`Coverage::omitted_assets`]) included.
    pub artifacts: Vec<ArtifactRecord>,
}

impl Manifest {
    /// Reads the manifest of the session in the directory `dir`.
    ///
    /// # Errors
    ///
    /// Fails when it is missing, cannot be read, or is not what this tool
    /// writes.
    pub fn read(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = dir.as_ref().join(MANIFEST_FILE);
        let bytes = fs::read(&path).map_err(|source| StoreError::reading(&path, source))?;
        serde_json::from_slice(&bytes)
            .map_err(|source| StoreError::reading(&path, io::Error::other(source)))
    }

    /// Writes this manifest into `folder` and returns its path. It is streamed,
    /// because in memory it would take as much again as the records
    /// (`A-BOUNDED-ALLOC`).
    ///
    /// # Errors
    ///
    /// Fails when it cannot be written.
    pub fn write(&self, folder: &mut Folder) -> Result<PathBuf, StoreError> {
        folder.write_file(MANIFEST_FILE, |file| {
            let mut out = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);
            serde_json::to_writer_pretty(&mut out, self)?;
            out.flush()
        })?;
        Ok(folder.path().join(MANIFEST_FILE))
    }
}

/// What a run reached and where it stopped short. These counts tell a recovery
/// that failed from one that was never tried.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    /// Bytes of the medium the sweep covered.
    pub bytes_swept: u64,
    /// Findings dropped because the same bytes were found with more evidence, or
    /// under a name.
    pub duplicates: u64,
    /// Findings whose bytes could not be read back, and so were not reported.
    pub unrecoverable: u64,
    /// Findings that run into bytes the medium refused. What lies before those
    /// is reported when it can be, and of a photograph what lies behind them. A
    /// high count means that damage cost recoveries.
    pub dropped_unreadable: u64,
    /// Artifacts recorded and not written, for being under the size floor. A
    /// run with a lower one writes them.
    pub omitted_assets: u64,
    /// Images reported as the part of themselves that decodes.
    pub partial_prefixes: u64,
    /// Photographs put together without what is gone of them: from the parts on both
    /// sides of that, or behind what is left of their header.
    #[serde(default)]
    pub rebuilt: u64,
    /// Pieces of photographs whose header is gone, each as a picture of its own with a
    /// header that reads it.
    #[serde(default)]
    pub grafted: u64,
    /// Broken candidates reassembly was offered.
    pub reassembly_attempted: u64,
    /// Images recovered by reassembling fragments.
    pub reassembled: u64,
    /// Broken images not searched for, because they declare a picture under the
    /// size floor.
    pub reassembly_skipped_small: u64,
    /// Broken images not searched for, because it is known whose they are: a file
    /// of today has the place where they begin, or one that came back.
    #[serde(default)]
    pub reassembly_skipped_known: u64,
    /// Deletions read from change journals: names and times, never extents.
    pub journal_deletions: u64,
    /// Regions of leftover `FILE` records of which none is known to be of a
    /// volume that was found. Their run lists say where a file lay, counted from
    /// the start of a volume nobody knows.
    pub unattributed_residue: u64,
    /// Regions of leftover `FILE` records of which some are.
    #[serde(default)]
    pub attributed_residue: u64,
    /// Files with the name of an image that metadata describes and that are not
    /// reported, because it does not say where they lay, because no image begins
    /// there, or because what lies there is another file's.
    #[serde(default)]
    pub metadata_unconfirmed: u64,
    /// What the leftover records held. Three files back from four records and
    /// three from forty thousand are different results.
    #[serde(default)]
    pub residue_census: Census,
    /// What the reassembly searches spent, by kind of work.
    #[serde(default)]
    pub reassembly_cost: Cost,
    /// What became of the bytes that were swept. Absent when none were: a search
    /// can go on from where an earlier run left it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<Balance>,
    /// Limits the run reached, each of which made it look at less.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub ceilings: BTreeSet<Ceiling>,
}

/// What the bytes that a run swept are. Each counts once, as the first of these
/// that it is, so together they are [`Coverage::bytes_swept`].
///
/// It says how much a medium can still have to give: a photograph that was not
/// recovered is in [`Balance::orphaned_jpeg`], or it is gone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Balance {
    /// The medium refused them.
    pub unreadable: u64,
    /// An artifact has them, written or not.
    pub recovered: u64,
    /// They are in use today, by what the file systems that were read say. Not
    /// all that these keep for themselves is here; the rest is `other`.
    pub in_use: u64,
    /// They lie in blocks with one value throughout: never written, or erased.
    pub blank: u64,
    /// They lie in blocks that hold the data of a JPEG, and nothing above has
    /// any of the block. Films and documents hold such data too, so this may be
    /// more than is left of pictures. It is hardly less: only flat areas go
    /// unnoticed.
    pub orphaned_jpeg: u64,
    /// Anything else.
    pub other: u64,
}

/// A limit that, once reached, makes a run look at less than it set out to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Ceiling {
    /// The time fragment reassembly was given ran out with candidates left.
    #[serde(rename = "reassembly decode budget")]
    ReassemblyBudget,
    /// The medium holds more data of JPEGs that nothing has than there is room
    /// for. No piece was looked for in the rest of it.
    #[serde(rename = "reassembly memory cap")]
    ReassemblyMemory,
    /// The sweep met more signatures than it keeps candidates for.
    #[serde(rename = "detection cap")]
    Detection,
    /// The run met more of what file systems keep about themselves, or more files
    /// that they name, than it has room for. What only the rest says is not in the
    /// report.
    #[serde(rename = "metadata cap")]
    Metadata,
}

/// How triage ran over a scan. When it did not, the reason is here, so that
/// missing labels are accounted for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageRun {
    /// Whether triage ran.
    pub status: TriageStatus,
    /// Why triage did not run, when it did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// Version of the rules that labelled the scan, by which a label can be
    /// reproduced (`A-MODEL-PINNED`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_version: Option<String>,
    /// Artifacts that received a label.
    pub scored: u64,
    /// Artifacts triage saw but could not label, because they do not decode.
    pub unscored: u64,
    /// Always false. Sessions from versions whose triage could fail halfway say
    /// so here, and readers of the format expect the field.
    pub degraded: bool,
}

impl TriageRun {
    /// A run in which the rules `version` labelled `scored` artifacts, while
    /// `unscored` more did not decode.
    #[must_use]
    pub fn scored(version: &str, scored: u64, unscored: u64) -> Self {
        Self {
            status: TriageStatus::Scored,
            disabled_reason: None,
            model_version: Some(version.to_owned()),
            scored,
            unscored,
            degraded: false,
        }
    }
}

/// A run nobody asked to label anything.
impl Default for TriageRun {
    fn default() -> Self {
        Self {
            status: TriageStatus::Disabled,
            disabled_reason: Some("not requested".to_owned()),
            model_version: None,
            scored: 0,
            unscored: 0,
            degraded: false,
        }
    }
}

/// Whether triage ran over a scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TriageStatus {
    /// It labelled what decoded.
    Scored,
    /// It did not run.
    Disabled,
}

display_as_serialized!(Ceiling, TriageStatus);

/// Provenance record of one recovered artifact.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct ArtifactRecord {
    /// Name of the file in the output directory, when the bytes were stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Recovery stage that produced the artifact.
    pub stage: Stage,
    /// Image format the artifact validated as.
    pub format: Format,
    /// Absolute byte offset of the artifact's first byte in the source.
    pub source_offset: u64,
    /// Artifact length in bytes: what was actually recovered and stored. It is
    /// that of the extents together, unless there are [`rests`].
    ///
    /// [`rests`]: ArtifactRecord::rests
    pub length: u64,
    /// Width of the picture, as its own header declares it: what tells a
    /// photograph from the icons and cache entries a used disk is full of. An
    /// artifact with a whole header and damaged data still states it.
    ///
    /// Absent when there is no header, or when it declares a frame out of
    /// bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Height of the picture, on the same terms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Camera manufacturer the picture records.
    ///
    /// With the three fields below, this is how people find their own
    /// photographs among hundreds of thousands of pictures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    /// Camera model the picture records about itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    /// When it was taken, as stored: `YYYY:MM:DD HH:MM:SS`, without a time
    /// zone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken: Option<String>,
    /// Width the picture's metadata claims, which can differ from [`width`] and
    /// survives when the header does not.
    ///
    /// [`width`]: ArtifactRecord::width
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_width: Option<u32>,
    /// Pixel height the picture's own metadata claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_height: Option<u32>,
    /// Length the source metadata claimed, when it said one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_length: Option<u64>,
    /// Bytes the metadata expected and that were not recovered, when there are
    /// any (`A-CONFIDENCE-HONEST`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_bytes: Option<u64>,
    /// Evidence tier.
    pub confidence: Confidence,
    /// Every source extent the artifact was assembled from, in file order.
    pub extents: Box<[ByteRange]>,
    /// How the photograph goes on behind what is gone of it, when its artifact is
    /// more than its extents one behind the other. With these it can be made again
    /// from the extents, bit by bit
    /// ([`compose`](crate::carve::compose::compose)).
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub rests: Box<[ResumePoint]>,
    /// The rows of pixels that are grey in it, all or part of them, because what
    /// they showed is gone: the first of them, and the one behind the last.
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub missing_rows: Box<[[u32; 2]]>,
    /// Source offset of the photograph whose header the artifact is read with, because its
    /// own is gone, or of what is left of its own. Nothing else of that other one is in it.
    /// It is left out when the header comes from no image on the medium: from one that was
    /// given for the scan, or from what most cameras write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_of: Option<u64>,
    /// Two source offsets at one of which a photograph goes on that is not whole.
    ///
    /// What lies there tells it as surely at the one as at the other. So neither
    /// was chosen, and nothing of them is in the artifact
    /// (`A-CONFIDENCE-HONEST`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub may_go_on_at: Option<[u64; 2]>,
    /// Creation time from filesystem metadata, in seconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_unix: Option<i64>,
    /// Last modification from filesystem metadata, in seconds since the Unix
    /// epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_unix: Option<i64>,
    /// Deletion from filesystem metadata, in seconds since the Unix epoch. Files
    /// that share one were removed together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_unix: Option<i64>,
    /// File name recovered from filesystem metadata, when one survived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_name: Option<String>,
    /// The folder that had the file of that name: a path from the root of its
    /// volume, or without a slash in front from the first folder that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_folder: Option<String>,
    /// Filesystem object the metadata came from: MFT record, inode or first
    /// cluster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_object: Option<u64>,
    /// The file that this probably was, when no file system names it: one that did
    /// not come back, as long as this to the byte, and last written when this says
    /// that it was taken or changed.
    ///
    /// It is a deduction. No metadata leads from that file to these bytes, so
    /// nothing of it is in the fields above (`A-CONFIDENCE-HONEST`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probable_file: Option<LostFile>,
    /// For embedded thumbnails, the source offset of the parent candidate. When that did
    /// not come back whole, the thumbnail is written whatever its own size, and the camera
    /// and the date are those of the parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_offset: Option<u64>,
    /// SHA-256 of the artifact's bytes.
    pub sha256: Digest,
    /// Label, when the artifact got one. It orders and groups, and removes
    /// nothing (`A-TRIAGE-NOT-VERDICT`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_label: Option<TriageLabel>,
    /// The property that settled the label, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_decided_by: Option<Decision>,
    /// Whether the bytes were stored. They are not when the picture is under
    /// the size floor. The extents then say where they are, for a scan with a
    /// lower one.
    #[serde(default = "written_by_default")]
    pub written: bool,
    /// Why the bytes were not stored, when they were not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_because: Option<String>,
    /// How many artifacts of the same dimensions it was found among, one after
    /// the other, when it was.
    ///
    /// Thumbnail caches do that: they write one size in one place. A large
    /// number says that this is a preview of a picture that may not have
    /// survived (`A-CONFIDENCE-HONEST`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_size_neighbours: Option<u32>,
    /// Where the artifact stands in a list, by the strongest fact about it.
    ///
    /// A used disk gives hundreds of thousands of artifacts and a few hundred
    /// photographs, which nobody finds without an order. It hides nothing
    /// (`A-TRIAGE-NOT-VERDICT`), and it follows from the fields beside it:
    /// dimensions, camera, date and neighbours of the same size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standing: Option<Standing>,
    /// Perceptual hash of the decoded image, 16 hex digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perceptual_hash: Option<String>,
    /// SHA-256 of the artifact this one is a near-duplicate of; both stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub near_duplicate_of: Option<Digest>,
    /// Path of the preview, relative to the output directory. Absent when
    /// previews were not asked for, or when the artifact did not decode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

impl ArtifactRecord {
    /// The record of `artifact`, stored under `name`, or left on the medium for
    /// being under the size floor.
    pub(crate) fn new(artifact: &Artifact<'_>, name: Option<String>) -> Self {
        let Artifact {
            finding,
            length,
            sha256,
            pixels,
            missing_rows,
            capture,
            probable_file,
        } = *artifact;
        let (width, height) = pixels.unzip();
        let (declared_width, declared_height) = capture.pixels.unzip();
        Self {
            written: name.is_some(),
            omitted_because: name.is_none().then(|| BELOW_SIZE_FLOOR.to_owned()),
            name,
            stage: finding.stage,
            format: finding.format,
            source_offset: finding.extents.first().map_or(0, |first| first.start.get()),
            length,
            width,
            height,
            camera_make: capture.make.clone(),
            camera_model: capture.model.clone(),
            taken: capture.taken.clone(),
            declared_width,
            declared_height,
            expected_length: finding.declared_size,
            missing_bytes: Some(finding.missing_bytes()).filter(|missing| *missing > 0),
            confidence: finding.confidence,
            extents: finding.extents.clone(),
            rests: finding.resume_points.clone(),
            missing_rows: missing_rows.into(),
            header_of: finding
                .donated_header
                .as_ref()
                .and_then(|lent| lent.donor)
                .map(ByteOffset::get),
            may_go_on_at: finding
                .possible_continuations
                .map(|places| places.map(ByteOffset::get)),
            created_unix: finding.timestamps.created.map(unix_seconds),
            modified_unix: finding.timestamps.modified.map(unix_seconds),
            deleted_unix: finding.timestamps.deleted.map(unix_seconds),
            recovered_name: finding.name.as_deref().map(str::to_owned),
            recovered_folder: finding.folder.as_deref().map(str::to_owned),
            source_object: finding.source_object,
            probable_file: probable_file.cloned(),
            parent_offset: finding.parent.map(ByteOffset::get),
            sha256,
            triage_label: None,
            triage_decided_by: None,
            same_size_neighbours: None,
            standing: None,
            perceptual_hash: None,
            near_duplicate_of: None,
            preview: None,
        }
    }

    /// Adds what triage found out. It fills fields, and can neither remove nor
    /// move a record (`A-TRIAGE-NOT-VERDICT`).
    pub(crate) fn annotate(&mut self, annotation: &Annotation) {
        self.standing = Some(annotation.standing);
        self.same_size_neighbours = annotation.same_size_neighbours;
        self.triage_label = annotation.score.map(|score| score.label);
        self.triage_decided_by = annotation.score.map(|score| score.decided_by);
        self.perceptual_hash = annotation
            .perceptual_hash
            .map(|hash| format!("{hash:016x}"));
        self.near_duplicate_of = annotation.near_duplicate_of;
    }
}

/// Manifests from before this field describe stored artifacts only.
const fn written_by_default() -> bool {
    true
}
