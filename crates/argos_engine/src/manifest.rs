//! The scan manifest: what a session recovered, in machine-readable form.
//!
//! Anything other than the scan that produced a session reads its recovery from
//! here — the export command, the report command and the engine's IPC surface
//! all parse this rather than keeping a second account of the same facts.
//!
//! Where a fact is one the engine already has a type for, that type is the
//! record: its serialized form is part of this file's format, and sessions
//! written by earlier versions hold it.
//!
//! The manifest is deliberate report output and may carry a recovered file
//! name; log and error messages never do (A-NO-CONTENT-IN-LOGS).

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::carve::reassemble::{Broken, Cost};
use crate::finding::{
    Artifact, ByteOffset, ByteRange, Confidence, Digest, Format, Stage, unix_seconds,
};
use crate::fs::Volume;
use crate::fs::ntfs::{Census, LostFile};
use crate::store::ReportError;
use crate::triage::{Annotation, Decision, Standing, TriageLabel};

/// Name of the manifest file inside the output directory.
pub(crate) const MANIFEST_FILE: &str = "manifest.json";

/// Bytes of write buffer the manifest is serialized through.
///
/// The serializer writes a field at a time, and a scan of a large medium
/// produces hundreds of thousands of records: the default eight kibibytes
/// would turn that file into tens of thousands of writes.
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
    /// How the run ended: `finished`, `cancelled`, or `failed`. A manifest is
    /// written for every outcome, so artifacts already on disk are never left
    /// unattributed (A-PROVENANCE).
    pub scan_state: String,
    /// Signature hits that failed validation and were not recovered.
    pub rejected_candidates: u64,
    /// Byte ranges the medium could not read; their contents are unknown and
    /// were never fabricated.
    pub unreadable: Vec<ByteRange>,
    /// How triage ran over this scan. Absent when the scan failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage: Option<TriageRun>,
    /// What the run reached and what it left behind. Absent when the scan
    /// failed. This is what separates "the medium held nothing more" from "the
    /// run did not look" (A-CONFIDENCE-HONEST).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    /// Volumes the run located, current and residual.
    ///
    /// A medium re-formatted more than once carries the anchors of the
    /// filesystems that came before, and which of them were found is what
    /// decides whether their metadata could be read at all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<Volume>,
    /// The fragmentation points carving localized, whether or not the search
    /// that followed found anything.
    ///
    /// Locating these is what a scan's expensive stages produce. Searching
    /// from them is minutes where the scan was hours, which is what lets a
    /// search be run again with a longer budget or a lower floor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fragmentation: Vec<Broken>,
    /// Files a surviving metadata record names, whose content the run could
    /// not place.
    ///
    /// Held apart from `artifacts` and never counted among them: nothing here
    /// was read from the medium and no extent is claimed. A re-format destroys
    /// the boot sector that says where a volume began, and without it a run
    /// list — which counts clusters of that volume — locates nothing. The
    /// record's own name, size and times survive it, and they are the only
    /// evidence left that a particular file was ever there
    /// (`A-CONFIDENCE-HONEST`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lost_files: Vec<LostFile>,
    /// One record per artifact the run accounted for.
    ///
    /// Includes the ones deliberately not written — see
    /// [`Coverage::omitted_assets`] — so this is the complete account of the
    /// medium rather than a listing of the output directory.
    pub artifacts: Vec<ArtifactRecord>,
}

impl Manifest {
    /// Reads the manifest a session left in the directory `dir`.
    ///
    /// # Errors
    ///
    /// Fails when the manifest is missing, unreadable, or not the JSON this
    /// tool writes.
    pub fn read(dir: impl AsRef<Path>) -> Result<Self, ReportError> {
        let path = dir.as_ref().join(MANIFEST_FILE);
        let bytes = fs::read(&path).map_err(|source| ReportError::reading(&path, source))?;
        serde_json::from_slice(&bytes)
            .map_err(|source| ReportError::reading(&path, io::Error::other(source)))
    }

    /// Writes this manifest into the directory `dir`, returning its path.
    ///
    /// Streamed rather than built in memory first: serialized, the records of
    /// a large medium take as much again as they already hold
    /// (A-BOUNDED-ALLOC).
    ///
    /// # Errors
    ///
    /// Fails when the manifest cannot be serialized or written.
    pub fn write(&self, dir: impl AsRef<Path>) -> Result<PathBuf, ReportError> {
        let path = dir.as_ref().join(MANIFEST_FILE);
        let into_err = |source| ReportError::writing(&path, source);
        let file = File::create(&path).map_err(into_err)?;
        let mut out = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);
        serde_json::to_writer_pretty(&mut out, self)
            .map_err(|source| into_err(io::Error::other(source)))?;
        out.flush().map_err(into_err)?;
        Ok(path)
    }
}

/// What a run reached, and what it stopped short of.
///
/// These counts are what makes the difference between a recovery that failed
/// and one that was never attempted answerable after the fact, from the
/// manifest alone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    /// Bytes of the medium the sweep covered.
    pub bytes_swept: u64,
    /// Findings dropped because an identical content hash was already stored.
    pub duplicates: u64,
    /// Findings whose claimed bytes could not be read back, so they were
    /// dropped rather than reported from whatever was there.
    pub unrecoverable: u64,
    /// Findings dropped because their bytes lie in a range the medium refused.
    ///
    /// Their content is unknown and nothing was fabricated for it, but the
    /// signature that started them was real: a high count here means damage
    /// cost recoveries, not that the medium held nothing.
    pub dropped_unreadable: u64,
    /// Artifacts recognised, recorded and deliberately not written because
    /// they fell under the run's size floor. Each is in `artifacts` with its
    /// extents and dimensions, so a rerun with a lower floor produces them.
    pub omitted_assets: u64,
    /// Images reported as the part of themselves that decodes.
    pub partial_prefixes: u64,
    /// Broken candidates reassembly was offered.
    pub reassembly_attempted: u64,
    /// Images recovered by reassembling fragments.
    pub reassembled: u64,
    /// Broken candidates the search left alone because the frame declares a
    /// picture below the size floor. Not lost — a run with a lower floor
    /// searches them.
    pub reassembly_skipped_small: u64,
    /// Deletion events read from the volumes' change journals.
    ///
    /// Names and moments, never extents. A run of artifacts sharing one
    /// `deleted_unix` is a batch deletion — files removed in one action, which
    /// nothing else on an NTFS volume records.
    pub journal_deletions: u64,
    /// Residual `FILE`-record regions that could not be attributed to a
    /// located volume, so their extents could not be resolved.
    ///
    /// These are run lists — the exact map of a deleted file's fragments —
    /// that survived a re-format and could not be read for want of the volume
    /// geometry they are counted against. They are counted, never guessed at.
    pub unattributed_residue: u64,
    /// Residual `FILE`-record regions a confirmed volume did cover, whose run
    /// lists were resolved against a real geometry.
    #[serde(default)]
    pub attributed_residue: u64,
    /// Metadata claims the medium refused to confirm: the first extent held no
    /// recognisable signature, so nothing was reported for them.
    #[serde(default)]
    pub metadata_unconfirmed: u64,
    /// What the passes over orphaned metadata records counted — the
    /// denominator the recovery counts are read against.
    ///
    /// Three files back from a region holding four records is a different
    /// medium from three back from a region holding forty thousand.
    #[serde(default)]
    pub residue_census: Census,
    /// What the reassembly searches spent, by the kind of work they spent it
    /// on.
    #[serde(default)]
    pub reassembly_cost: Cost,
    /// Ceilings the run reached. Each means it looked at less than it set out
    /// to.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub ceilings: BTreeSet<Ceiling>,
}

/// A bound on a run that, once reached, made it look at less than it set out
/// to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Ceiling {
    /// The time fragment reassembly was given ran out with candidates left.
    #[serde(rename = "reassembly decode budget")]
    ReassemblyBudget,
    /// The sweep met more signatures than it keeps candidates for.
    #[serde(rename = "detection cap")]
    Detection,
}

impl fmt::Display for Ceiling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// How triage ran over a scan.
///
/// Recorded whatever happened: a triage that did not run is stated with its
/// reason, never silently absent, so the absence of labels is attributable
/// (A-MODEL-PINNED).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageRun {
    /// Whether triage ran.
    pub status: TriageStatus,
    /// Why triage did not run, when it did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// Version of the decision procedure that labelled the scan, which is what
    /// makes a label reproducible (A-MODEL-PINNED).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_version: Option<String>,
    /// Artifacts that received a label.
    pub scored: u64,
    /// Artifacts triage saw but could not label, because they do not decode.
    pub unscored: u64,
    /// Always false. Sessions recorded by versions whose triage could fail
    /// partway state it here, and readers of the format expect the field.
    pub degraded: bool,
}

impl TriageRun {
    /// A run in which the procedure `version` names labelled `scored`
    /// artifacts, and `unscored` more did not decode.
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
    /// File name of the artifact inside the output directory, when its bytes
    /// were stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Recovery stage that produced the artifact.
    pub stage: Stage,
    /// Image format the artifact validated as.
    pub format: Format,
    /// Absolute byte offset of the artifact's first byte in the source.
    pub source_offset: u64,
    /// Artifact length in bytes: what was actually recovered and stored.
    pub length: u64,
    /// Width of the picture in pixels, as its own frame header declares it.
    ///
    /// The property that separates a photograph from the derived images a
    /// used medium is full of, and the one a byte count cannot stand in for.
    /// Read from the header rather than from decoded pixels, so an artifact
    /// whose frame is intact and whose scan data is damaged still states the
    /// size it was.
    ///
    /// Absent means no frame header this tool reads was there, or the frame it
    /// declares is past the bounds this tool will work within — a statement
    /// about the header, not about the bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Height of the picture, on the same terms as [`width`].
    ///
    /// [`width`]: ArtifactRecord::width
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Camera manufacturer the picture records about itself.
    ///
    /// This and the three fields below are how a person finds their own
    /// photographs among a used disk's hundreds of thousands of recovered
    /// images: an offset and a byte count separate nothing, while a camera and
    /// a date separate one afternoon from ten years of everything else. They
    /// survive a picture that does not, because they sit ahead of its data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    /// Camera model the picture records about itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    /// When the picture was taken, as stored: `YYYY:MM:DD HH:MM:SS`. Verbatim,
    /// because it carries no zone and turning it into an instant would be
    /// inventing one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken: Option<String>,
    /// Pixel width the picture's own metadata claims, which may differ from
    /// the decoded [`width`] and survives when the picture does not.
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
    /// Bytes the metadata expected that were not recovered. Absent when the
    /// recovery is whole; present and non-zero states the truncation plainly
    /// (A-CONFIDENCE-HONEST).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_bytes: Option<u64>,
    /// Evidence tier.
    pub confidence: Confidence,
    /// Every source extent the artifact was assembled from, in file order.
    pub extents: Box<[ByteRange]>,
    /// Creation time recovered from metadata, in seconds since the Unix
    /// epoch. Never inferred; absent when the filesystem did not record one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_unix: Option<i64>,
    /// Last modification time recovered from metadata, in seconds since the
    /// Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_unix: Option<i64>,
    /// When a change journal recorded this file being deleted, in seconds
    /// since the Unix epoch. Absent when no journal named it.
    ///
    /// The only timestamp about the *removal* rather than about the file. A
    /// run of artifacts sharing this moment is a batch deletion — files
    /// removed in one action, which nothing else on a volume records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_unix: Option<i64>,
    /// File name recovered from filesystem metadata, when one survived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_name: Option<String>,
    /// Filesystem object the metadata came from — MFT record number, inode
    /// number or first cluster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_object: Option<u64>,
    /// For embedded thumbnails, the source offset of the parent candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_offset: Option<u64>,
    /// SHA-256 of the artifact's bytes.
    pub sha256: Digest,
    /// Triage label, when the artifact was scored. A label orders and groups;
    /// every artifact stays in this manifest whatever it says
    /// (A-TRIAGE-NOT-VERDICT).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_label: Option<TriageLabel>,
    /// The property that settled the label, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_decided_by: Option<Decision>,
    /// Whether the artifact's bytes were stored in the output directory.
    ///
    /// False when the artifact did not clear the run's size floor. The record
    /// still describes it completely — extents, digest, dimensions — so the
    /// account of what the medium held stays whole either way, and the extents
    /// locate the bytes exactly for a rerun with a lower floor.
    ///
    /// `argos export` reads the session directory, so it cannot produce these:
    /// they have no file there. Getting them is a rerun of the scan.
    #[serde(default = "stored_by_default")]
    pub written: bool,
    /// Why the bytes were not stored, when they were not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_because: Option<String>,
    /// How many artifacts of identical dimensions this one was found among,
    /// consecutively, when it was found among any.
    ///
    /// The signature of a thumbnail cache: a cache writes one size and writes
    /// it in one place, so its entries share dimensions to the pixel. A large
    /// number here says the artifact is a preview of a picture, which may or
    /// may not itself have survived — and saying that is what stops a report
    /// presenting the preview as the picture (A-CONFIDENCE-HONEST). It is a
    /// count of neighbours, never a verdict about this artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_size_neighbours: Option<u32>,
    /// Where this artifact stands in a list, named by the strongest fact that
    /// put it there.
    ///
    /// A sort key, and only that. A recovery of a used disk writes hundreds of
    /// thousands of artifacts and a few hundred photographs; without an order
    /// the photographs are present and unreachable. Every stored artifact
    /// carries one, the weakest is still one, and nothing is removed or hidden
    /// by it (A-TRIAGE-NOT-VERDICT).
    ///
    /// Derived from fields recorded beside it — dimensions, camera, capture
    /// date, same-size neighbours — so it can be recomputed from this record
    /// alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standing: Option<Standing>,
    /// Perceptual hash of the decoded image, 16 hex digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perceptual_hash: Option<String>,
    /// SHA-256 of the artifact this one is a near-duplicate of; both stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub near_duplicate_of: Option<Digest>,
    /// Path of this artifact's preview, relative to the output directory.
    ///
    /// Derived presentation, reproducible from the artifact at any time.
    /// Absent when previews were not requested, or when this artifact did not
    /// decode into one — which says nothing about the recovery itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

impl ArtifactRecord {
    /// The record of `artifact`, stored under `name` — or, without one, left
    /// on the medium for being below the run's size floor.
    pub(crate) fn new(artifact: &Artifact<'_>, name: Option<String>) -> Self {
        let Artifact {
            finding,
            sha256,
            pixels,
            capture,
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
            length: finding.length(),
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
            created_unix: finding.timestamps.created.map(unix_seconds),
            modified_unix: finding.timestamps.modified.map(unix_seconds),
            deleted_unix: finding.deleted.map(unix_seconds),
            recovered_name: finding.name.as_deref().map(str::to_owned),
            source_object: finding.source_object,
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

    /// Adds what triage found out about the artifact.
    ///
    /// Strictly an annotation: it fills fields that order and group, and can
    /// neither remove nor reorder a record (A-TRIAGE-NOT-VERDICT).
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

/// A manifest written before this field existed described stored artifacts
/// only, so an absent flag means the bytes are there.
const fn stored_by_default() -> bool {
    true
}
