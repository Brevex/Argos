//! What triage may and may not do to a scan's output.
//!
//! The central property of this stage is negative: whatever a label says, the
//! set of artifacts a scan produces must be exactly the set it would produce
//! with no labels at all (A-TRIAGE-NOT-VERDICT). These tests prove it by
//! running the same medium twice, without triage and with it, over a medium
//! that holds pictures it calls synthetic, and comparing what reached the sink
//! byte for byte.

use std::io::Cursor;
use std::num::NonZeroUsize;

use argos_engine::fixture::images::{Disk, icon_png, photo_jpeg, photo_jpeg_quality};
use argos_engine::fixture::{Collected, Collector};
use argos_engine::triage::{RULES_VERSION, TriageLabel};
use argos_engine::{Discard, MIN_CHUNK_BYTES, Medium, ScanConfig, ScanReport, ScanSession};

const CHUNK: usize = MIN_CHUNK_BYTES;

/// A medium holding `images`, a chunk apart, over unrelated bytes.
fn disk_with(images: &[Vec<u8>]) -> Vec<u8> {
    let mut disk = Disk::noisy(CHUNK * (images.len() + 1), 0x7A1D_0001);
    for (index, image) in images.iter().enumerate() {
        disk = disk.with(CHUNK / 2 + index * CHUNK, image);
    }
    disk.into_bytes()
}

/// Two photographs with an icon between them.
fn mixed_disk() -> Vec<u8> {
    disk_with(&[
        photo_jpeg(160, 120, 0xBEEF),
        icon_png(96, 7),
        photo_jpeg(160, 120, 0xBEF0),
    ])
}

fn scan(disk: &[u8], triage: bool, min_long_side: u32) -> (Vec<Collected>, ScanReport) {
    let config = ScanConfig::builder()
        .workers(NonZeroUsize::new(2).expect("two workers"))
        .chunk_bytes(CHUNK)
        .triage(triage)
        .previews(true)
        // The generated fixtures are a few dozen pixels across; these tests
        // are about labels, not about which sizes reach a directory.
        .min_long_side(min_long_side)
        .build()
        .expect("valid configuration");
    let views = (0..2).map(|_| Cursor::new(disk.to_vec())).collect();
    let medium = Medium::new(views, disk.len() as u64).expect("medium");
    let mut sink = Collector::new();
    let report = ScanSession::new(config)
        .start(medium, &mut sink, &Discard)
        .expect("scan");
    (sink.artifacts().to_vec(), report)
}

#[test]
fn labelling_an_artifact_synthetic_removes_none_of_them() {
    let disk = mixed_disk();
    let (without, plain) = scan(&disk, false, 0);
    let (with, triaged) = scan(&disk, true, 0);

    assert_eq!(without.len(), 3, "the fixture must recover all it holds");
    assert_eq!(
        without, with,
        "triage changed the recovered artifacts: the set a scan produces must not \
         depend on what a label says about it"
    );
    assert_eq!(plain.artifacts, triaged.artifacts);
    // One of them was condemned, so the equality above is not vacuous.
    let labels: Vec<_> = triaged
        .annotations
        .iter()
        .map(|row| row.score.map(|score| score.label))
        .collect();
    assert_eq!(labels[1], Some(TriageLabel::SyntheticAsset), "{labels:?}");
    assert!(plain.annotations.iter().all(|row| row.score.is_none()));
}

#[test]
fn every_persisted_artifact_gets_an_annotation_keyed_by_its_hash() {
    let (artifacts, report) = scan(&mixed_disk(), true, 0);

    let stored: Vec<_> = artifacts.iter().map(|artifact| artifact.sha256).collect();
    let annotated: Vec<_> = report.annotations.iter().map(|row| row.sha256).collect();
    assert_eq!(annotated, stored, "one annotation per artifact, in order");
    assert_eq!((report.triage.scored, report.triage.unscored), (3, 0));
    // A label is only reproducible against the procedure that produced it, and
    // with no model file there is no hash to pin, so what a scan records is
    // the version of the rules (A-MODEL-PINNED).
    assert_eq!(report.triage.model_version.as_deref(), Some(RULES_VERSION));
}

#[test]
fn near_duplicates_stay_two_artifacts_and_share_one_label() {
    // The same photograph planted twice at different offsets. Content-hash
    // dedup drops the second copy before triage, so plant a re-encoded
    // near-duplicate instead: same picture, different bytes.
    let photo = photo_jpeg(160, 120, 0xD00D);
    let similar = photo_jpeg_quality(160, 120, 0xD00D, 70);
    assert_ne!(photo, similar, "the two encodings must differ in bytes");

    let (artifacts, report) = scan(&disk_with(&[photo, similar]), true, 0);

    assert_eq!(artifacts.len(), 2, "both encodings are separate artifacts");
    let [first, second] = report.annotations.as_slice() else {
        panic!("one annotation each, got {:?}", report.annotations);
    };
    assert_eq!(first.near_duplicate_of, None);
    assert_eq!(second.near_duplicate_of, Some(first.sha256));
    assert_eq!(
        second.score, first.score,
        "a near-duplicate takes the label of the artifact that speaks for it"
    );
    assert_eq!(report.triage.scored, 2);
}

#[test]
fn an_artifact_the_floor_kept_out_is_never_looked_at() {
    // Triage is reached from one place: after the sink has taken the artifact
    // and recorded its digest. So an artifact the run decided not to store is
    // not one it gets an opinion about: there is nothing for an opinion to be
    // attached to, and offering one would be the first half of a path from a
    // score to a disposal (`A-TRIAGE-NOT-VERDICT`).
    //
    // The floor is far above the fixtures, so every one of them is recorded
    // and none is written.
    let (artifacts, report) = scan(&mixed_disk(), true, 4096);

    assert_eq!(report.coverage.omitted_assets, 3, "the floor kept all out");
    assert!(artifacts.is_empty(), "and stored nothing");
    assert_eq!(report.artifacts, 0);
    assert!(
        report.annotations.is_empty(),
        "nothing stored, nothing said"
    );
    assert_eq!((report.triage.scored, report.triage.unscored), (0, 0));
    assert_eq!(report.previews_written, 0);
}
