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

pub(crate) const MANIFEST_FILE: &str = "manifest.json";
const WRITE_BUFFER_BYTES: usize = 1024 * 1024;
const BELOW_SIZE_FLOOR: &str = "below-size-floor";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Manifest {
    pub tool_version: String,
    pub source: String,
    pub scan_state: String,
    pub rejected_candidates: u64,
    pub unreadable: Vec<ByteRange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triage: Option<TriageRun>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<Volume>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fragmentation: Vec<BrokenImage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leftovers: Option<Vec<ByteRange>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lost_files: Vec<LostFile>,
    pub artifacts: Vec<ArtifactRecord>,
}

impl Manifest {
    pub fn read(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = dir.as_ref().join(MANIFEST_FILE);
        let bytes = fs::read(&path).map_err(|source| StoreError::reading(&path, source))?;
        serde_json::from_slice(&bytes)
            .map_err(|source| StoreError::reading(&path, io::Error::other(source)))
    }

    pub fn write(&self, folder: &mut Folder) -> Result<PathBuf, StoreError> {
        folder.write_file(MANIFEST_FILE, |file| {
            let mut out = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);
            serde_json::to_writer_pretty(&mut out, self)?;
            out.flush()
        })?;
        Ok(folder.path().join(MANIFEST_FILE))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    pub bytes_swept: u64,
    pub duplicates: u64,
    pub unrecoverable: u64,
    pub dropped_unreadable: u64,
    pub omitted_assets: u64,
    pub partial_prefixes: u64,
    #[serde(default)]
    pub rebuilt: u64,
    #[serde(default)]
    pub grafted: u64,
    pub reassembly_attempted: u64,
    pub reassembled: u64,
    pub reassembly_skipped_small: u64,
    #[serde(default)]
    pub reassembly_skipped_known: u64,
    pub journal_deletions: u64,
    pub unattributed_residue: u64,
    #[serde(default)]
    pub attributed_residue: u64,
    #[serde(default)]
    pub metadata_unconfirmed: u64,
    #[serde(default)]
    pub residue_census: Census,
    #[serde(default)]
    pub reassembly_cost: Cost,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<Balance>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub ceilings: BTreeSet<Ceiling>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Balance {
    pub unreadable: u64,
    pub recovered: u64,
    pub in_use: u64,
    pub blank: u64,
    pub orphaned_jpeg: u64,
    pub other: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Ceiling {
    #[serde(rename = "reassembly decode budget")]
    ReassemblyBudget,
    #[serde(rename = "reassembly memory cap")]
    ReassemblyMemory,
    #[serde(rename = "detection cap")]
    Detection,
    #[serde(rename = "metadata cap")]
    Metadata,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageRun {
    pub status: TriageStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_version: Option<String>,
    pub scored: u64,
    pub unscored: u64,
    pub degraded: bool,
}

impl TriageRun {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TriageStatus {
    Scored,
    Disabled,
}

display_as_serialized!(Ceiling, TriageStatus);

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct ArtifactRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub stage: Stage,
    pub format: Format,
    pub source_offset: u64,
    pub length: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taken: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_bytes: Option<u64>,
    pub confidence: Confidence,
    pub extents: Box<[ByteRange]>,
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub rests: Box<[ResumePoint]>,
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub missing_rows: Box<[[u32; 2]]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header_of: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub may_go_on_at: Option<[u64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_unix: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified_unix: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_unix: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovered_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovered_folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_object: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probable_file: Option<LostFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_offset: Option<u64>,
    pub sha256: Digest,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triage_label: Option<TriageLabel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triage_decided_by: Option<Decision>,
    #[serde(default = "written_by_default")]
    pub written: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omitted_because: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub same_size_neighbours: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standing: Option<Standing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perceptual_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub near_duplicate_of: Option<Digest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

impl ArtifactRecord {
    pub(crate) fn new(artifact: &Artifact<'_>, name: Option<String>) -> Self {
        let Artifact {
            finding, capture, ..
        } = *artifact;
        let (width, height) = artifact.pixels.unzip();
        let (declared_width, declared_height) = capture.pixels.unzip();
        let header = finding.donated_header.as_ref();
        Self {
            written: name.is_some(),
            omitted_because: name.is_none().then(|| BELOW_SIZE_FLOOR.to_owned()),
            name,
            stage: finding.stage,
            format: finding.format,
            source_offset: finding.start().get(),
            length: artifact.length,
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
            missing_rows: artifact.missing_rows.into(),
            header_of: header.and_then(|header| header.donor).map(ByteOffset::get),
            may_go_on_at: finding
                .possible_continuations
                .map(|at| at.map(ByteOffset::get)),
            created_unix: finding.timestamps.created.map(unix_seconds),
            modified_unix: finding.timestamps.modified.map(unix_seconds),
            deleted_unix: finding.timestamps.deleted.map(unix_seconds),
            recovered_name: finding.name.as_deref().map(str::to_owned),
            recovered_folder: finding.folder.as_deref().map(str::to_owned),
            source_object: finding.source_object,
            probable_file: artifact.probable_file.cloned(),
            parent_offset: finding.parent.map(ByteOffset::get),
            sha256: artifact.sha256,
            triage_label: None,
            triage_decided_by: None,
            same_size_neighbours: None,
            standing: None,
            perceptual_hash: None,
            near_duplicate_of: None,
            preview: None,
        }
    }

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

const fn written_by_default() -> bool {
    true
}

pub const PREVIEW_DIR: &str = "previews";
const COPY_CHUNK_BYTES: usize = 1024 * 1024;
const NAME_DIGITS: usize = 6;

#[derive(Debug)]
pub struct Store {
    folder: Folder,
    records: Vec<ArtifactRecord>,
    by_digest: HashMap<Digest, usize>,
    copy_buffer: Box<[u8]>,
}

impl Store {
    #[must_use]
    pub fn new(folder: Folder) -> Self {
        Self {
            folder,
            records: Vec::new(),
            by_digest: HashMap::new(),
            copy_buffer: vec![0; COPY_CHUNK_BYTES].into_boxed_slice(),
        }
    }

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

    pub fn finish(
        mut self,
        tool_version: &str,
        source: &str,
        report: Option<&ScanReport>,
    ) -> Result<PathBuf, StoreError> {
        for annotation in report.iter().flat_map(|report| &report.annotations) {
            if let Some(&index) = self.by_digest.get(&annotation.sha256) {
                self.records[index].annotate(annotation);
            }
        }
        let nothing = ScanReport::default();
        let found = report.unwrap_or(&nothing);
        let manifest = Manifest {
            tool_version: tool_version.to_owned(),
            source: source.to_owned(),
            scan_state: report.map_or("failed".to_owned(), |report| report.state.to_string()),
            rejected_candidates: found.rejected_candidates,
            unreadable: found.unreadable.clone(),
            triage: report.map(|report| report.triage.clone()),
            coverage: report.map(|report| report.coverage.clone()),
            volumes: found.volumes.clone(),
            fragmentation: found.fragmentation.clone(),
            leftovers: found.leftovers.clone(),
            lost_files: found.lost_files.clone(),
            artifacts: self.records,
        };
        manifest.write(&mut self.folder)
    }
}

impl ArtifactSink for Store {
    type Error = StoreError;

    fn accept(&mut self, artifact: &Artifact<'_>, bytes: &mut dyn Read) -> Result<(), Self::Error> {
        let extension = artifact.finding.format.extension();
        let name = format!("{:0NAME_DIGITS$}.{extension}", self.records.len());
        self.folder.write_file(&name, |file| {
            copy_exactly(bytes, file, &mut self.copy_buffer, artifact.length)
        })?;
        self.push(ArtifactRecord::new(artifact, Some(name)));
        Ok(())
    }

    fn omit(&mut self, artifact: &Artifact<'_>) -> Result<(), Self::Error> {
        self.push(ArtifactRecord::new(artifact, None));
        Ok(())
    }

    fn preview(&mut self, sha256: Digest, jpeg: &[u8]) -> Result<(), Self::Error> {
        let Some(&index) = self.by_digest.get(&sha256) else {
            return Ok(());
        };
        let name = format!("{sha256}.jpg");
        self.folder
            .subfolder(PREVIEW_DIR)?
            .write_file(&name, |file| file.write_all(jpeg))?;
        self.records[index].preview = Some(format!("{PREVIEW_DIR}/{name}"));
        Ok(())
    }
}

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

fn copy_exactly(
    bytes: &mut dyn Read,
    file: &mut File,
    buffer: &mut [u8],
    length: u64,
) -> io::Result<()> {
    let mut written = 0_u64;
    loop {
        let read = bytes.read(buffer)?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])?;
        written += read as u64;
    }
    if written != length {
        return Err(io::Error::other(format!(
            "short artifact: expected {length} bytes from the source, got {written}"
        )));
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("cannot {verb} {path}: {cause}")]
pub struct StoreError {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    uid: u32,
    gid: Option<u32>,
}

impl Owner {
    #[must_use]
    pub fn new(uid: u32, gid: Option<u32>) -> Self {
        Self { uid, gid }
    }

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

#[derive(Debug)]
pub struct Folder {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    handle: File,
    owner: Option<Owner>,
    refusal: Option<io::Error>,
}

impl Folder {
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
        let handle = File::open(path).map_err(failed)?;
        #[cfg(unix)]
        let refusal = owner.and_then(|owner| transfer_ownership(owner, &handle, path, &new).err());
        #[cfg(not(unix))]
        let refusal = None;
        Ok(Self {
            path: path.to_path_buf(),
            #[cfg(target_os = "linux")]
            handle,
            owner: owner.filter(|_| refusal.is_none()),
            refusal,
        })
    }

    pub fn subfolder(&self, name: &str) -> Result<Self, StoreError> {
        let at = self.system_path(name);
        if fs::symlink_metadata(&at).is_ok_and(|found| !found.is_dir()) {
            self.remove_file(name);
        }
        let mut folder = Self::create(at, self.owner)?;
        folder.path = self.path.join(name);
        Ok(folder)
    }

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

    pub fn write_file<T>(
        &mut self,
        name: &str,
        fill: impl FnOnce(&mut File) -> io::Result<T>,
    ) -> Result<T, StoreError> {
        fill(&mut self.create_file(name)?).map_err(|error| {
            self.remove_file(name);
            StoreError::writing(&self.path.join(name), error)
        })
    }

    pub fn remove_file(&self, name: &str) {
        let _ = fs::remove_file(self.system_path(name));
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn refusal(&self) -> Option<&io::Error> {
        self.refusal.as_ref()
    }

    fn system_path(&self, name: &str) -> PathBuf {
        #[cfg(target_os = "linux")]
        return Path::new("/proc/self/fd")
            .join(self.handle.as_raw_fd().to_string())
            .join(name);
        #[cfg(not(target_os = "linux"))]
        self.path.join(name)
    }
}

#[cfg(unix)]
fn transfer_ownership(owner: Owner, handle: &File, path: &Path, new: &[&Path]) -> io::Result<()> {
    for folder in new {
        let created = File::open(folder)?;
        let (found, named) = (created.metadata()?, fs::symlink_metadata(folder)?);
        if (found.dev(), found.ino()) != (named.dev(), named.ino()) {
            return Err(io::Error::other("a link has taken its place"));
        }
        owner.take_ownership(&created)?;
    }
    if handle.metadata()?.uid() == owner.uid {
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
        owner.take_ownership(handle)?;
    }
    Ok(())
}
