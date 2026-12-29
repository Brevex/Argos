//! The manifest: what a session recovered, as a file other programs can read.
//!
//! Exports, reports and the window all read a session from here. A fact the
//! engine has a type for is recorded as that type, so the serialized form of
//! those types is part of this file's format, and sessions written by earlier
//! versions hold it.
//!
//! A manifest may name recovered files. Logs and error messages never do
//! (`A-NO-CONTENT-IN-LOGS`).

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::carve::reassemble::{Broken, Cost};
use crate::finding::{
    Artifact, ByteOffset, ByteRange, Confidence, Digest, Format, LostFile, Rest, Stage,
    unix_seconds,
};
use crate::fs::Volume;
use crate::fs::ntfs::Census;
use crate::store::{Folder, ReportError};
use crate::triage::{Annotation, Decision, Standing, TriageLabel};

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
    pub fragmentation: Vec<Broken>,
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
    pub fn read(dir: impl AsRef<Path>) -> Result<Self, ReportError> {
        let path = dir.as_ref().join(MANIFEST_FILE);
        let bytes = fs::read(&path).map_err(|source| ReportError::reading(&path, source))?;
        serde_json::from_slice(&bytes)
            .map_err(|source| ReportError::reading(&path, io::Error::other(source)))
    }

    /// Writes this manifest into `folder` and returns its path. It is streamed,
    /// because in memory it would take as much again as the records
    /// (`A-BOUNDED-ALLOC`).
    ///
    /// # Errors
    ///
    /// Fails when it cannot be written.
    pub fn write(&self, folder: &mut Folder) -> Result<PathBuf, ReportError> {
        folder.write(MANIFEST_FILE, |file| {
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

impl fmt::Display for Ceiling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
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

impl fmt::Display for TriageStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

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
    pub rests: Box<[Rest]>,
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
    #[serde(default = "stored_by_default")]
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
            rests: finding.rests.clone(),
            missing_rows: missing_rows.into(),
            header_of: finding
                .lent
                .as_ref()
                .and_then(|lent| lent.by)
                .map(ByteOffset::get),
            may_go_on_at: finding
                .may_go_on_at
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
const fn stored_by_default() -> bool {
    true
}
