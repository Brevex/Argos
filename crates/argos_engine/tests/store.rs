//! The output directory a session leaves, and the manifest that describes it.

use std::io::{self, Cursor, Read};
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use argos_engine::finding::{
    Artifact, ArtifactSink, ByteOffset, ByteRange, Capture, Confidence, Digest, Finding, Format,
    Stage, Timestamps,
};
use argos_engine::fs::{FsKind, Origin, Volume};
use argos_engine::manifest::{Ceiling, Coverage, Manifest};
use argos_engine::store::Store;
use argos_engine::triage::{Annotation, Decision, Standing, TriageLabel, TriageScore};
use argos_engine::{RunState, ScanReport};
use sha2::Digest as _;

fn digest(bytes: &[u8]) -> Digest {
    Digest::new(sha2::Sha256::digest(bytes).into())
}

/// A carved JPEG claiming the bytes of `extents`.
fn finding(extents: &[(u64, u64)]) -> Finding {
    let extents: Vec<ByteRange> = extents
        .iter()
        .map(|&(start, len)| ByteRange::new(ByteOffset::new(start), len))
        .collect();
    Finding::new(
        Format::Jpeg,
        Stage::Carve,
        Confidence::ContiguousCarve,
        extents,
    )
}

/// `finding` as a scan hands it over, once its bytes are hashed to `sha256`.
fn artifact(finding: &Finding, sha256: Digest) -> Artifact<'_> {
    static NO_CAPTURE: std::sync::LazyLock<Capture> = std::sync::LazyLock::new(Capture::default);
    Artifact {
        finding,
        sha256,
        pixels: None,
        capture: &NO_CAPTURE,
    }
}

fn store_in(dir: &Path) -> Store {
    Store::create(dir, None).expect("create store")
}

#[test]
fn saved_artifact_is_written_hashed_and_recorded() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(&dir.path().join("out"));
    let found = finding(&[(1234, 3)]);
    store
        .accept(
            &artifact(&found, digest(b"abc")),
            &mut Cursor::new(b"abc".to_vec()),
        )
        .expect("save artifact");

    let [record] = store.records() else {
        panic!("one record, got {:?}", store.records());
    };
    // The FIPS 180-2 known-answer vector, so the digest is SHA-256's own.
    assert_eq!(
        record.sha256.to_string(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(record.length, 3);
    assert_eq!(record.source_offset, 1234);
    assert_eq!(record.name.as_deref(), Some("000000.jpg"));
    let written = std::fs::read(dir.path().join("out/000000.jpg")).expect("artifact file");
    assert_eq!(written, b"abc");
}

#[test]
fn manifest_carries_every_record_the_rejection_count_and_the_damage() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(&dir.path().join("out"));
    let mut png = finding(&[(99, 2), (512, 2)]);
    png.format = Format::Png;
    png.parent = Some(ByteOffset::new(42));
    png.name = Some("holiday.png".into());
    png.source_object = Some(77);
    png.declared_size = Some(6);
    png.timestamps = Timestamps {
        created: Some(UNIX_EPOCH + Duration::from_secs(1_600_000_000)),
        modified: None,
    };
    store
        .accept(
            &artifact(&png, digest(&[1, 2, 3, 4])),
            &mut Cursor::new(vec![1, 2, 3, 4]),
        )
        .expect("save artifact");

    let report = ScanReport {
        rejected_candidates: 7,
        unreadable: vec![ByteRange::new(ByteOffset::new(4096), 512)],
        // The run's own account of its reach, which is what separates a medium
        // that held nothing more from a run that stopped short of looking.
        coverage: Coverage {
            bytes_swept: 1 << 20,
            dropped_unreadable: 2,
            omitted_assets: 11,
            unattributed_residue: 5,
            ceilings: [Ceiling::ReassemblyBudget].into(),
            ..Coverage::default()
        },
        volumes: vec![Volume {
            kind: FsKind::Ntfs,
            origin: Origin::Residual,
            range: ByteRange::new(ByteOffset::new(1_048_576), 1 << 30),
            allocation_bytes: 4096,
        }],
        state: RunState::Finished,
        ..ScanReport::default()
    };
    let path = store
        .finish("9.9.9", "fixture.img", Some(&report))
        .expect("manifest");
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).expect("manifest file")).expect("valid json");

    assert_eq!(json["tool_version"], "9.9.9");
    assert_eq!(json["source"], "fixture.img");
    assert_eq!(json["rejected_candidates"], 7);
    assert_eq!(json["unreadable"][0]["offset"], 4096);
    assert_eq!(json["artifacts"][0]["name"], "000000.png");
    assert_eq!(json["artifacts"][0]["source_offset"], 99);
    assert_eq!(json["artifacts"][0]["parent_offset"], 42);
    assert_eq!(json["artifacts"][0]["length"], 4);
    assert_eq!(json["artifacts"][0]["recovered_name"], "holiday.png");
    assert_eq!(json["artifacts"][0]["source_object"], 77);
    assert_eq!(json["scan_state"], "finished");
    // The run's reach, so a reader can tell a medium that held nothing from a
    // run that stopped short of looking — from the manifest alone, rather than
    // from a console the window discards.
    assert_eq!(json["coverage"]["omitted_assets"], 11);
    assert_eq!(json["coverage"]["dropped_unreadable"], 2);
    assert_eq!(json["coverage"]["unattributed_residue"], 5);
    assert_eq!(json["coverage"]["ceilings"][0], "reassembly decode budget");
    // And the volumes it found them among: a residual anchor is the trace of a
    // filesystem an earlier format left behind.
    assert_eq!(json["volumes"][0]["kind"], "ntfs");
    assert_eq!(json["volumes"][0]["origin"], "residual");
    assert_eq!(json["volumes"][0]["offset"], 1_048_576);
    // A short recovery states what is missing rather than reading as whole.
    assert_eq!(json["artifacts"][0]["expected_length"], 6);
    assert_eq!(json["artifacts"][0]["missing_bytes"], 2);
    assert_eq!(json["artifacts"][0]["created_unix"], 1_600_000_000);
    // Every extent is recorded, so the claim can be replayed against the medium.
    assert_eq!(json["artifacts"][0]["extents"][0]["offset"], 99);
    assert_eq!(json["artifacts"][0]["extents"][1]["offset"], 512);
    assert_eq!(json["artifacts"][0]["extents"][1]["length"], 2);
}

#[test]
fn a_failed_scan_still_describes_what_it_had_stored() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(dir.path());
    let found = finding(&[(0, 3)]);
    store
        .accept(
            &artifact(&found, digest(b"abc")),
            &mut Cursor::new(b"abc".to_vec()),
        )
        .expect("save artifact");
    store
        .finish("9.9.9", "fixture.img", None)
        .expect("manifest");

    let manifest = Manifest::read(dir.path()).expect("read back");
    assert_eq!(manifest.scan_state, "failed");
    assert_eq!(manifest.artifacts.len(), 1);
    assert!(manifest.coverage.is_none() && manifest.triage.is_none());
}

#[test]
fn an_artifact_that_cannot_be_read_whole_leaves_no_file_and_no_record() {
    /// Two bytes, then a medium that refuses.
    struct Fails(bool);
    impl Read for Fails {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if std::mem::replace(&mut self.0, true) {
                return Err(io::Error::other("refused"));
            }
            buf[..2].copy_from_slice(b"ab");
            Ok(2)
        }
    }

    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(dir.path());
    let found = finding(&[(0, 3)]);
    // Two bytes where three were validated, and then a read that fails.
    let short: &mut dyn Read = &mut Cursor::new(b"ab".to_vec());
    for (bytes, reason) in [(short, "expected 3 bytes"), (&mut Fails(false), "refused")] {
        let err = store
            .accept(&artifact(&found, digest(b"abc")), bytes)
            .expect_err("a truncated artifact must never be recorded as recovered");
        assert!(err.to_string().contains(reason), "{err}");
        assert!(store.records().is_empty());
        // The refused bytes are not left behind for someone to mistake for
        // output.
        assert!(!dir.path().join("000000.jpg").exists());
    }
}

#[cfg(unix)]
#[test]
fn recovered_files_are_given_to_the_account_that_asked() {
    use std::os::unix::fs::MetadataExt;

    use argos_engine::store::{Handback, Owner};

    // A scan of a raw device runs elevated, so everything it writes is created
    // by the administrator. Nothing here is elevated, so the account that asks
    // is this one — which still exercises the whole path, because handing a
    // file to the account that already owns it is a real `chown` that a
    // filesystem without ownership still refuses.
    let dir = tempfile::tempdir().expect("temp dir");
    let me = std::fs::metadata(dir.path()).expect("stat the temporary directory");
    let owner = Owner::new(me.uid(), Some(me.gid()));

    let out = dir.path().join("out");
    let mut store = Store::create(&out, Some(owner)).expect("create store");
    assert_eq!(
        store.handback(),
        &Handback::Done,
        "a temporary directory belongs to this account already"
    );

    let found = finding(&[(0, 3)]);
    store
        .accept(
            &artifact(&found, digest(b"abc")),
            &mut Cursor::new(b"abc".to_vec()),
        )
        .expect("save the artifact");
    let manifest = store
        .finish("test", "fixture", Some(&ScanReport::default()))
        .expect("write the manifest");

    for path in [out.join("000000.jpg"), manifest] {
        let meta = std::fs::metadata(&path).expect("stat what was written");
        assert_eq!(
            (meta.uid(), meta.gid()),
            (me.uid(), me.gid()),
            "{} was left belonging to someone else",
            path.display()
        );
    }
}

/// Distinct digests, from a counter rather than from real content: the test
/// below is about how a join scales, and hashing a quarter of a million
/// payloads to find out would measure the hasher.
fn nth_digest(index: u32) -> Digest {
    let mut bytes = [0_u8; Digest::LEN];
    bytes[..4].copy_from_slice(&index.to_be_bytes());
    Digest::new(bytes)
}

#[test]
fn annotating_scales_with_the_artifacts_rather_than_their_square() {
    // Annotations are joined to records by content hash. A scan of a 1 TB disk
    // writes hundreds of thousands of artifacts and annotates each of them, so
    // a join that walks the records is the difference between a manifest
    // written in a moment and one written in hours.
    let time = |count: u32| {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut store = store_in(dir.path());
        let found = finding(&[(0, 3)]);
        for index in 0..count {
            // Recorded exactly as a stored artifact is, except for the file:
            // the measurement is not about the filesystem.
            store
                .omit(&artifact(&found, nth_digest(index)))
                .expect("record an omitted artifact");
        }
        let report = ScanReport {
            // The order that costs a linear scan the most: annotation `k`
            // belongs to record `k`, so a walk from the front never stops
            // early.
            annotations: (0..count)
                .map(|index| Annotation {
                    sha256: nth_digest(index),
                    standing: Standing::Dated,
                    same_size_neighbours: Some(8),
                    score: Some(TriageScore {
                        label: TriageLabel::Photograph,
                        decided_by: Decision::SensorTexture,
                    }),
                    perceptual_hash: None,
                    near_duplicate_of: None,
                })
                .collect(),
            ..ScanReport::default()
        };

        let at = Instant::now();
        store
            .finish("test", "fixture", Some(&report))
            .expect("write the manifest");
        let took = at.elapsed();

        // A join that found nothing would be the fastest of all. Every record
        // must actually carry what it was told.
        let records = Manifest::read(dir.path()).expect("read back").artifacts;
        assert_eq!(records.len(), count as usize);
        assert!(
            records.iter().all(
                |record| record.triage_label == Some(TriageLabel::Photograph)
                    && record.same_size_neighbours == Some(8)
                    && record.standing == Some(Standing::Dated)
            ),
            "an annotation did not reach the record it names"
        );
        took.as_secs_f64()
    };

    // The fastest of five, because a busy machine slows one run and the
    // comparison is about the join.
    let fastest = |count: u32| {
        [(); 5]
            .map(|()| time(count))
            .into_iter()
            .fold(f64::INFINITY, f64::min)
    };
    let small = fastest(1_000).max(f64::MIN_POSITIVE);
    let large = fastest(32_000);

    // Thirty-two times the artifacts. Linear predicts 32x and quadratic 1024x,
    // so a ceiling between them leaves a busy machine five times the time.
    let growth = large / small;
    assert!(
        growth < 180.0,
        "32 times the artifacts cost {growth:.0} times the work, which is the \
         shape of a join that walks every record it has already written"
    );
}
