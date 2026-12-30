//! The output directory a session leaves, and the manifest that describes it.

use std::io::{self, Cursor, Read};
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use argos_engine::finding::{
    Artifact, ArtifactSink, ByteOffset, ByteRange, Capture, Confidence, Digest, Finding, Format,
    LostFile, ResumePoint, Stage, Timestamps,
};
use argos_engine::fs::{FsKind, Origin, Volume};
use argos_engine::manifest::{Ceiling, Coverage, Manifest};
use argos_engine::store::{Folder, Store};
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
        length: finding.length(),
        sha256,
        pixels: None,
        missing_rows: &[],
        capture: &NO_CAPTURE,
        probable_file: None,
    }
}

fn store_in(dir: &Path) -> Store {
    Store::new(Folder::create(dir, None).expect("create the folder"))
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
    png.folder = Some("/Trips/2008".into());
    png.source_object = Some(77);
    png.declared_size = Some(6);
    png.timestamps = Timestamps {
        created: Some(UNIX_EPOCH + Duration::from_secs(1_600_000_000)),
        modified: None,
        deleted: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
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
            allocation_offset: 0,
            formatted: Some(UNIX_EPOCH + Duration::from_secs(1_230_076_805)),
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
    assert_eq!(json["artifacts"][0]["recovered_folder"], "/Trips/2008");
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
    assert_eq!(json["volumes"][0]["formatted_unix"], 1_230_076_805);
    // A short recovery states what is missing rather than reading as whole.
    assert_eq!(json["artifacts"][0]["expected_length"], 6);
    assert_eq!(json["artifacts"][0]["missing_bytes"], 2);
    assert_eq!(json["artifacts"][0]["created_unix"], 1_600_000_000);
    assert_eq!(json["artifacts"][0]["deleted_unix"], 1_700_000_000);
    // Every extent is recorded, so the claim can be replayed against the medium.
    assert_eq!(json["artifacts"][0]["extents"][0]["offset"], 99);
    assert_eq!(json["artifacts"][0]["extents"][1]["offset"], 512);
    assert_eq!(json["artifacts"][0]["extents"][1]["length"], 2);
}

#[test]
fn the_file_that_an_artifact_probably_was_is_told_from_the_one_it_is() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(dir.path());
    let found = finding(&[(1234, 3)]);
    let file = LostFile {
        name: "beach.jpg".into(),
        folder: Some("/Trips/2008".into()),
        size: 3,
        timestamps: Timestamps {
            modified: Some(UNIX_EPOCH + Duration::from_secs(1_215_876_800)),
            ..Timestamps::default()
        },
        source_object: Some(81_920),
    };
    let deduced = Artifact {
        probable_file: Some(&file),
        ..artifact(&found, digest(b"abc"))
    };
    for (artifact, bytes) in [
        (deduced, b"abc"),
        (artifact(&found, digest(b"xyz")), b"xyz"),
    ] {
        let mut bytes = Cursor::new(bytes.to_vec());
        store.accept(&artifact, &mut bytes).expect("save artifact");
    }
    store
        .finish("9.9.9", "fixture.img", None)
        .expect("manifest");

    let text = std::fs::read(dir.path().join("manifest.json")).expect("manifest file");
    let json: serde_json::Value = serde_json::from_slice(&text).expect("valid json");
    let [with, without] = [0, 1].map(|index| &json["artifacts"][index]);
    let expected = serde_json::json!({
        "name": "beach.jpg", "folder": "/Trips/2008", "size": 3,
        "modified_unix": 1_215_876_800, "source_object": 81_920
    });
    assert_eq!(with["probable_file"], expected);
    for field in ["recovered_name", "recovered_folder", "modified_unix"] {
        assert_eq!(with.get(field), None, "{field}");
    }
    assert_eq!(without.get("probable_file"), None);
    let manifest = Manifest::read(dir.path()).expect("read it");
    assert_eq!(manifest.artifacts[0].probable_file, Some(file));
}

/// Its bytes are more than those of its extents, and no others say how.
#[test]
fn a_photograph_with_a_gap_is_recorded_with_all_it_takes_to_make_it_again() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(dir.path());
    let rest = ResumePoint {
        extent: 1,
        mcu_index: 700,
        skipped_bits: 3,
        dc_values: [12, -5, 0, 0],
    };
    let parts = Finding {
        resume_points: [rest].into(),
        ..finding(&[(1234, 2), (9000, 1)])
    };
    let made = Artifact {
        length: 5,
        missing_rows: &[[96, 240]],
        ..artifact(&parts, digest(b"ab--c"))
    };
    for (artifact, bytes) in [
        (made, &b"ab--c"[..]),
        (artifact(&finding(&[(0, 3)]), digest(b"abc")), b"abc"),
    ] {
        let mut bytes = Cursor::new(bytes.to_vec());
        store.accept(&artifact, &mut bytes).expect("save artifact");
    }
    store
        .finish("9.9.9", "fixture.img", None)
        .expect("manifest");

    let written = std::fs::read(dir.path().join("000000.jpg")).expect("artifact file");
    assert_eq!(written, b"ab--c");
    let text = std::fs::read(dir.path().join("manifest.json")).expect("manifest file");
    let json: serde_json::Value = serde_json::from_slice(&text).expect("valid json");
    let [with, without] = [0, 1].map(|index| &json["artifacts"][index]);
    assert_eq!(with["length"], 5);
    let expected = serde_json::json!([
        { "extent": 1, "unit": 700, "skipped_bits": 3, "dc_values": [12, -5, 0, 0] }
    ]);
    assert_eq!(with["rests"], expected);
    assert_eq!(with["missing_rows"], serde_json::json!([[96, 240]]));
    for field in ["rests", "missing_rows"] {
        assert_eq!(without.get(field), None, "{field}");
    }
    let manifest = Manifest::read(dir.path()).expect("read it");
    assert_eq!(*manifest.artifacts[0].rests, [rest]);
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

/// Sessions stay for years, and the medium that one is of may be gone.
#[test]
fn a_session_of_an_earlier_version_still_reads() {
    let dir = tempfile::tempdir().expect("temp dir");
    let coverage = r#"
        "bytes_swept": 4096, "duplicates": 0, "unrecoverable": 0, "dropped_unreadable": 0,
        "omitted_assets": 0, "partial_prefixes": 0, "reassembly_attempted": 0, "reassembled": 0,
        "reassembly_skipped_small": 0, "journal_deletions": 0, "unattributed_residue": 1,
        "residue_census": {
            "seen": 4, "valid": 3, "in_use": 2, "resident": 1, "non_resident": 2,
            "image_named": 2, "runs": [2, 0, 0, 0, 0, 0, 0, 0],
            "distinct_instants": 2, "largest_minute": 1
        }"#;
    let lost = r#"
        {
            "name": "carousel.jpg", "size": 40960, "record_at": 1536,
            "created_unix": 1230076805, "record_number": 40, "first_cluster": 9,
            "clusters": 10, "runs": [{ "lcn": 9, "clusters": 10 }]
        },
        { "size": 700, "record_at": 2560, "clusters": 0 }"#;
    let manifest = format!(
        r#"{{
            "tool_version": "0.1.0", "source": "disk.img", "scan_state": "finished",
            "rejected_candidates": 0, "unreadable": [], "coverage": {{{coverage}}},
            "lost_files": [{lost}], "artifacts": []
        }}"#
    );
    std::fs::write(dir.path().join("manifest.json"), manifest).expect("write a manifest");

    let manifest = Manifest::read(dir.path()).expect("read it");

    let census = manifest.coverage.expect("what it reached").residue_census;
    assert_eq!((census.valid, census.in_use, census.runs[0]), (3, 2, 2));
    let nameless = LostFile {
        name: String::new(),
        folder: None,
        size: 700,
        timestamps: Timestamps::default(),
        source_object: Some(2560),
    };
    let named = LostFile {
        name: "carousel.jpg".into(),
        size: 40960,
        timestamps: Timestamps {
            created: Some(UNIX_EPOCH + Duration::from_secs(1_230_076_805)),
            ..Timestamps::default()
        },
        source_object: Some(1536),
        ..nameless.clone()
    };
    assert_eq!(manifest.lost_files, [named, nameless]);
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
        assert_eq!(store.records(), []);
        // The refused bytes are not left behind for someone to mistake for
        // output.
        assert!(!dir.path().join("000000.jpg").exists());
    }
}

/// What a privileged run may do in a folder that belongs to somebody else.
///
/// Nothing here is privileged. Handing a file to the account that has it
/// already is a real change of owner all the same, and giving one away is
/// refused, which shows that it was tried.
#[cfg(unix)]
mod ownership {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::path::Path;

    use super::{
        ArtifactSink, Cursor, Folder, ScanReport, Store, artifact, digest, finding, store_in,
    };
    use argos_engine::store::Owner;

    /// Whoever runs the tests, and whether they may give files away.
    fn me(dir: &Path) -> (u32, u32, bool) {
        let mine = fs::metadata(dir).expect("a directory just created");
        (mine.uid(), mine.gid(), mine.uid() == 0)
    }

    /// Saves one artifact with a preview, and the manifest.
    fn fill(mut store: Store) {
        let found = finding(&[(0, 3)]);
        let bytes = &mut Cursor::new(b"abc".to_vec());
        let sha256 = digest(b"abc");
        store
            .accept(&artifact(&found, sha256), bytes)
            .expect("save");
        store.preview(sha256, b"preview").expect("save the preview");
        store
            .finish("test", "fixture", Some(&ScanReport::default()))
            .expect("write the manifest");
    }

    #[test]
    fn recovered_files_are_given_to_the_account_that_asked() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (uid, gid, _) = me(dir.path());
        let out = dir.path().join("a").join("b");
        let folder = Folder::create(&out, Some(Owner::new(uid, Some(gid)))).expect("create it");
        assert!(folder.refusal().is_none());
        fill(Store::new(folder));
        for name in ["", "000000.jpg", "previews", "manifest.json"] {
            let written = fs::metadata(out.join(name)).expect("what was written");
            assert_eq!((written.uid(), written.gid()), (uid, gid), "{name:?}");
        }
    }

    #[test]
    fn a_folder_somebody_already_uses_keeps_its_owner() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (uid, _, may_give_away) = me(dir.path());
        let stranger = Some(Owner::new(uid ^ 1, None));
        let open = |name| Folder::create(dir.path().join(name), stranger).expect("open it");

        // One made for this run is given away, by whoever it was made.
        fs::create_dir(dir.path().join("empty")).expect("create a directory");
        assert_eq!(open("empty").refusal().is_none(), may_give_away);
        assert_eq!(open("new").refusal().is_none(), may_give_away);

        // What the run writes into any other is, and the folder itself is not.
        let used = dir.path().join("used");
        fs::create_dir(&used).expect("create a directory");
        fs::write(used.join("letter"), b"theirs").expect("put a file in it");
        let mut folder = open("used");
        assert!(folder.refusal().is_none(), "nobody asked for the folder");
        folder.file("scan.log").expect("create a file");
        assert_eq!(folder.refusal().is_none(), may_give_away);
        assert_eq!(fs::metadata(&used).expect("still there").uid(), uid);
    }

    #[test]
    fn a_link_in_the_folder_is_replaced_and_never_followed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (letter, drawer) = (dir.path().join("letter"), dir.path().join("drawer"));
        fs::write(&letter, b"somebody else's").expect("write a file");
        fs::create_dir(&drawer).expect("create a directory");
        let out = dir.path().join("out");
        fs::create_dir(&out).expect("create the output");
        for (target, name) in [
            (&letter, "000000.jpg"),
            (&letter, "manifest.json"),
            (&drawer, "previews"),
        ] {
            symlink(target, out.join(name)).expect("leave a link");
        }

        fill(store_in(&out));
        assert_eq!(fs::read(&letter).expect("still there"), b"somebody else's");
        assert_eq!(fs::read_dir(&drawer).expect("still there").count(), 0);
        assert_eq!(fs::read(out.join("000000.jpg")).expect("saved"), b"abc");
    }

    #[test]
    fn a_link_to_another_accounts_folder_gives_nothing_away() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (uid, _, is_administrator) = me(dir.path());
        fs::create_dir(dir.path().join("system")).expect("create a directory");
        let out = dir.path().join("out");
        symlink(dir.path().join("system"), &out).expect("leave a link");
        let folder = Folder::create(&out, Some(Owner::new(uid ^ 1, None))).expect("open it");
        // A link of the administrator's own is part of the system.
        assert_eq!(folder.refusal().is_none(), is_administrator);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_that_takes_the_place_of_the_output_receives_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let [out, aside, other] = ["out", "aside", "other"].map(|name| dir.path().join(name));
        fs::create_dir(&other).expect("create a directory");
        let mut folder = Folder::create(&out, None).expect("create the output");
        fs::rename(&out, &aside).expect("move it");
        symlink(&other, &out).expect("leave a link in its place");
        folder
            .write("000000.jpg", |file| std::io::Write::write_all(file, b"abc"))
            .expect("save a file");
        assert_eq!(fs::read(aside.join("000000.jpg")).expect("saved"), b"abc");
        assert_eq!(fs::read_dir(&other).expect("still there").count(), 0);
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
