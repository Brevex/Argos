//! Reading a finished session back: which of its pictures come first, which did
//! not come back, and copying the chosen ones out.
//!
//! An export is where recovered evidence leaves the tool, so it verifies
//! instead of trusting: each picture is hashed again while it is copied, and
//! one that no longer reproduces the digest the scan recorded is named and not
//! exported (`A-PROVENANCE`). The names in a manifest are checked too. A
//! manifest is a file anybody can edit, and one naming `../x` must not make an
//! export write outside its destination.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use argos_engine::finding::LostFile;
use argos_engine::store::{ArtifactRecord, Manifest};
use argos_engine::triage::{self, Evidence, Standing};

/// Which of a session's artifacts to list or to export: all that meet every
/// criterion given.
///
/// A scan of a used disk finds hundreds of thousands of pictures, and a hash
/// only helps whoever already knows which one they want. The rest are the
/// questions of someone looking for their own: which camera, what year, how
/// large.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    /// Hashes, or prefixes no two artifacts share.
    pub hashes: Vec<String>,
    /// Smallest long side, in pixels. An artifact nothing measured passes, as
    /// it does during a scan.
    pub min_long_side: Option<u32>,
    /// Weakest standing.
    pub standing: Option<Standing>,
    /// Text the camera's make or model must contain, whatever the case.
    pub camera: Option<String>,
    /// Earliest and latest capture date, compared as the text EXIF stores.
    /// `YYYY:MM:DD HH:MM:SS` sorts by date as it is, so `2009` is that whole
    /// year.
    pub taken_from: Option<String>,
    pub taken_until: Option<String>,
}

impl Filter {
    /// Whether `record` meets every criterion but the hashes.
    pub fn admits(&self, record: &ArtifactRecord) -> bool {
        let long_side = long_side(record);
        let is_large = self
            .min_long_side
            .is_none_or(|floor| long_side == 0 || long_side >= floor);
        let stands = self
            .standing
            .is_none_or(|floor| standing_of(record) >= floor);
        let is_from_camera = self.camera.as_ref().is_none_or(|camera| {
            let wanted = camera.to_lowercase();
            [&record.camera_make, &record.camera_model]
                .into_iter()
                .flatten()
                .any(|name| name.to_lowercase().contains(&wanted))
        });
        let taken = record.taken.as_deref();
        let is_late = self
            .taken_from
            .as_deref()
            .is_none_or(|from| taken.is_some_and(|taken| taken >= from));
        let is_early = self.taken_until.as_deref().is_none_or(|until| {
            taken.is_some_and(|taken| taken <= until || taken.starts_with(until))
        });
        is_large && stands && is_from_camera && is_late && is_early
    }
}

/// The standing of `record`: the one the scan recorded, or the one its other
/// fields imply.
///
/// A session written before standings existed carries none, and the four facts
/// one is made of are beside it in the manifest. So an older session sorts and
/// filters as a new one does, without reading the medium again.
pub fn standing_of(record: &ArtifactRecord) -> Standing {
    record.standing.unwrap_or_else(|| {
        triage::standing(&Evidence {
            pixels: record
                .width
                .or(record.declared_width)
                .zip(record.height.or(record.declared_height)),
            camera_named: record.camera_make.is_some() || record.camera_model.is_some(),
            dated: record.taken.is_some(),
            same_size_neighbours: record.same_size_neighbours,
        })
    })
}

/// Long side of a picture, zero when nothing said what it was.
fn long_side(record: &ArtifactRecord) -> u32 {
    [
        record.width,
        record.height,
        record.declared_width,
        record.declared_height,
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(0)
}

/// A folder with files that did not come back.
pub struct LostFolder<'a> {
    /// What the manifest calls it, unless nothing says which one it was.
    pub path: Option<&'a str>,
    /// The files, in the order of the manifest.
    pub files: Vec<&'a LostFile>,
    /// Bytes of all of them.
    pub bytes: u64,
}

/// The folders with files that did not come back, those with the most bytes
/// first.
pub fn lost_folders(manifest: &Manifest) -> Vec<LostFolder<'_>> {
    let mut folders: BTreeMap<Option<&str>, Vec<&LostFile>> = BTreeMap::new();
    for file in &manifest.lost_files {
        folders
            .entry(file.folder.as_deref())
            .or_default()
            .push(file);
    }
    let folders = folders.into_iter().map(|(path, files)| LostFolder {
        path,
        bytes: files
            .iter()
            .fold(0, |sum: u64, file| sum.saturating_add(file.size)),
        files,
    });
    let mut folders: Vec<LostFolder<'_>> = folders.collect();
    folders.sort_by_key(|folder| Reverse(folder.bytes));
    folders
}

/// The artifacts of a session that `filter` admits, whatever hashes it has, the
/// strongest evidence first.
///
/// They go by standing. Those that name a camera then go by that, as [`cameras`] has
/// them, and by when they were taken, as do those that only say when. The others go by
/// the size of the picture and by length. The hash comes last, so that no two are ever
/// equal and the same session always lists the same way.
pub fn ordered<'a>(manifest: &'a Manifest, filter: &Filter) -> Vec<&'a ArtifactRecord> {
    let records = manifest.artifacts.iter();
    let mut records: Vec<&ArtifactRecord> = records.filter(|one| filter.admits(one)).collect();
    let places = cameras(&records).into_iter().map(|camera| camera.name);
    let places: HashMap<String, usize> = places.zip(0..).collect();
    records.sort_by_cached_key(|record| {
        let camera = camera_of(record).and_then(|name| places.get(&name).copied());
        let taken = record.taken.as_ref();
        (
            Reverse(standing_of(record)),
            camera.unwrap_or(usize::MAX),
            (taken.is_none(), taken.cloned()),
            Reverse((long_side(record), record.length)),
            record.sha256,
        )
    });
    records
}

/// A camera, and what it took of some pictures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Camera {
    /// What it is called in them.
    pub name: String,
    /// How many of them it took.
    pub pictures: usize,
    /// When it took the first and the last of those that say it, as EXIF stores it.
    pub taken: Option<(String, String)>,
}

/// The cameras that the written ones of `records` name, those with the most pictures
/// first. What was not written nobody can look at.
pub fn cameras(records: &[&ArtifactRecord]) -> Vec<Camera> {
    let mut cameras: BTreeMap<String, Camera> = BTreeMap::new();
    for record in records.iter().filter(|record| record.written) {
        let Some(name) = camera_of(record) else {
            continue;
        };
        let camera = cameras.entry(name.clone()).or_insert(Camera {
            name,
            pictures: 0,
            taken: None,
        });
        camera.pictures += 1;
        if let Some(taken) = &record.taken {
            let (first, last) = camera
                .taken
                .get_or_insert_with(|| (taken.clone(), taken.clone()));
            if taken < first {
                first.clone_from(taken);
            }
            if taken > last {
                last.clone_from(taken);
            }
        }
    }
    let mut cameras: Vec<Camera> = cameras.into_values().collect();
    cameras.sort_by_key(|camera| Reverse(camera.pictures));
    cameras
}

/// What the camera is called that took `record`, when that names one.
///
/// Most models have the name of the company in front, and that says it well enough:
/// `NIKON D80`, of the `NIKON CORPORATION`.
fn camera_of(record: &ArtifactRecord) -> Option<String> {
    let name = |text: &Option<String>| {
        let text = text.as_deref()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let (make, model) = (name(&record.camera_make), name(&record.camera_model));
    let Some((make, model)) = make.as_deref().zip(model.as_deref()) else {
        return make.or(model);
    };
    let first = model.split_whitespace().next().unwrap_or_default();
    let mut words = make.split_whitespace();
    if words.any(|word| word.eq_ignore_ascii_case(first)) {
        Some(model.to_owned())
    } else {
        Some(format!("{make} {model}"))
    }
}
