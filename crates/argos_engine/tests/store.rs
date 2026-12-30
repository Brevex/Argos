//! The output directory a session leaves, and the manifest that describes it.

use std::io::{self, Cursor, Read};
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use argos_engine::finding::{
    Artifact, ArtifactSink, ByteOffset, ByteRange, Capture, Confidence, Digest, Finding, Format,
    LostFile, ResumePoint, Stage, Timestamps,
};
use argos_engine::fs::{FsKind, Origin, Volume};
use argos_engine::store::{Ceiling, Coverage, Folder, Manifest, Store};
use argos_engine::triage::{Annotation, Decision, Standing, TriageLabel, TriageScore};
use argos_engine::{RunState, ScanReport};
use serde_json::{Value, json};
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

fn save(store: &mut Store, artifact: &Artifact<'_>, bytes: &[u8]) {
    store
        .accept(artifact, &mut Cursor::new(bytes))
        .expect("save the artifact");
}

fn manifest_json(dir: &Path) -> Value {
    let text = std::fs::read(dir.join("manifest.json")).expect("a manifest");
    serde_json::from_slice(&text).expect("valid JSON")
}

#[test]
fn saved_artifact_is_written_hashed_and_recorded() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(&dir.path().join("out"));
    let found = finding(&[(1234, 3)]);
    save(&mut store, &artifact(&found, digest(b"abc")), b"abc");

    let [record] = store.records() else {
        panic!("one record, got {:?}", store.records());
    };
    let answer_of_fips_180_2 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(record.sha256.to_string(), answer_of_fips_180_2);
    assert_eq!(record.length, 3);
    assert_eq!(record.source_offset, 1234);
    assert_eq!(record.name.as_deref(), Some("000000.jpg"));
    let written = std::fs::read(dir.path().join("out/000000.jpg")).expect("artifact file");
    assert_eq!(written, b"abc");
}

fn finding_of_a_deleted_file() -> Finding {
    Finding {
        format: Format::Png,
        parent: Some(ByteOffset::new(42)),
        name: Some("holiday.png".into()),
        folder: Some("/Trips/2008".into()),
        source_object: Some(77),
        declared_size: Some(6),
        timestamps: Timestamps {
            created: Some(UNIX_EPOCH + Duration::from_secs(1_600_000_000)),
            modified: None,
            deleted: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
        },
        ..finding(&[(99, 2), (512, 2)])
    }
}

fn report_of_a_damaged_medium() -> ScanReport {
    ScanReport {
        rejected_candidates: 7,
        unreadable: vec![ByteRange::new(ByteOffset::new(4096), 512)],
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
    }
}

#[test]
fn manifest_carries_every_record_the_rejection_count_and_the_damage() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(dir.path());
    let found = finding_of_a_deleted_file();
    let bytes = [1, 2, 3, 4];
    save(&mut store, &artifact(&found, digest(&bytes)), &bytes);
    store
        .finish("9.9.9", "fixture.img", Some(&report_of_a_damaged_medium()))
        .expect("manifest");

    let manifest = manifest_json(dir.path());
    for (field, expected) in [
        ("/tool_version", json!("9.9.9")),
        ("/source", json!("fixture.img")),
        ("/scan_state", json!("finished")),
        ("/rejected_candidates", json!(7)),
        ("/unreadable/0/offset", json!(4096)),
        ("/artifacts/0/name", json!("000000.png")),
        ("/artifacts/0/source_offset", json!(99)),
        ("/artifacts/0/parent_offset", json!(42)),
        ("/artifacts/0/length", json!(4)),
        ("/artifacts/0/expected_length", json!(6)),
        ("/artifacts/0/missing_bytes", json!(2)),
        ("/artifacts/0/recovered_name", json!("holiday.png")),
        ("/artifacts/0/recovered_folder", json!("/Trips/2008")),
        ("/artifacts/0/source_object", json!(77)),
        ("/artifacts/0/created_unix", json!(1_600_000_000)),
        ("/artifacts/0/deleted_unix", json!(1_700_000_000)),
        ("/artifacts/0/extents/0/offset", json!(99)),
        ("/artifacts/0/extents/1/offset", json!(512)),
        ("/artifacts/0/extents/1/length", json!(2)),
        ("/coverage/omitted_assets", json!(11)),
        ("/coverage/dropped_unreadable", json!(2)),
        ("/coverage/unattributed_residue", json!(5)),
        ("/coverage/ceilings/0", json!("reassembly decode budget")),
        ("/volumes/0/kind", json!("ntfs")),
        ("/volumes/0/origin", json!("residual")),
        ("/volumes/0/offset", json!(1_048_576)),
        ("/volumes/0/formatted_unix", json!(1_230_076_805)),
    ] {
        assert_eq!(manifest.pointer(field), Some(&expected), "{field}");
    }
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
    save(&mut store, &deduced, b"abc");
    save(&mut store, &artifact(&found, digest(b"xyz")), b"xyz");
    store
        .finish("9.9.9", "fixture.img", None)
        .expect("manifest");

    let json = manifest_json(dir.path());
    let [with, without] = [0, 1].map(|index| &json["artifacts"][index]);
    let expected = json!({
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
    let behind_the_gap = ResumePoint {
        extent: 1,
        mcu_index: 700,
        skipped_bits: 3,
        dc_values: [12, -5, 0, 0],
    };
    let parts = Finding {
        resume_points: [behind_the_gap].into(),
        ..finding(&[(1234, 2), (9000, 1)])
    };
    let made = Artifact {
        length: 5,
        missing_rows: &[[96, 240]],
        ..artifact(&parts, digest(b"ab--c"))
    };
    let whole = finding(&[(0, 3)]);
    save(&mut store, &made, b"ab--c");
    save(&mut store, &artifact(&whole, digest(b"abc")), b"abc");
    store
        .finish("9.9.9", "fixture.img", None)
        .expect("manifest");

    let written = std::fs::read(dir.path().join("000000.jpg")).expect("artifact file");
    assert_eq!(written, b"ab--c");
    let json = manifest_json(dir.path());
    let [with, without] = [0, 1].map(|index| &json["artifacts"][index]);
    assert_eq!(with["length"], 5);
    let expected = json!([
        { "extent": 1, "unit": 700, "skipped_bits": 3, "dc_values": [12, -5, 0, 0] }
    ]);
    assert_eq!(with["rests"], expected);
    assert_eq!(with["missing_rows"], json!([[96, 240]]));
    for field in ["rests", "missing_rows"] {
        assert_eq!(without.get(field), None, "{field}");
    }
    let manifest = Manifest::read(dir.path()).expect("read it");
    assert_eq!(*manifest.artifacts[0].rests, [behind_the_gap]);
}

#[test]
fn a_failed_scan_still_describes_what_it_had_stored() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(dir.path());
    let found = finding(&[(0, 3)]);
    save(&mut store, &artifact(&found, digest(b"abc")), b"abc");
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
    struct Refusing;
    impl Read for Refusing {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("refused"))
        }
    }

    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(dir.path());
    let found = finding(&[(0, 3)]);
    let two_of_three: &mut dyn Read = &mut &b"ab"[..];
    let two_and_an_error = &mut b"ab".chain(Refusing);
    for (bytes, reason) in [
        (two_of_three, "expected 3 bytes"),
        (two_and_an_error, "refused"),
    ] {
        let err = store
            .accept(&artifact(&found, digest(b"abc")), bytes)
            .expect_err("a truncated artifact must never be recorded as recovered");
        assert!(err.to_string().contains(reason), "{err}");
        assert_eq!(store.records(), []);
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

    use argos_engine::store::Owner;

    use super::{
        ArtifactSink, Folder, ScanReport, Store, artifact, digest, finding, save, store_in,
    };

    fn current_account(dir: &Path) -> (u32, u32, bool) {
        let created = fs::metadata(dir).expect("a directory just created");
        let is_administrator = created.uid() == 0;
        (created.uid(), created.gid(), is_administrator)
    }

    fn fill(mut store: Store) {
        let (found, sha256) = (finding(&[(0, 3)]), digest(b"abc"));
        save(&mut store, &artifact(&found, sha256), b"abc");
        store.preview(sha256, b"preview").expect("save the preview");
        store
            .finish("test", "fixture", Some(&ScanReport::default()))
            .expect("write the manifest");
    }

    #[test]
    fn recovered_files_are_given_to_the_account_that_asked() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (uid, gid, _) = current_account(dir.path());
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
        let (uid, _, may_give_away) = current_account(dir.path());
        let stranger = Some(Owner::new(uid ^ 1, None));
        let open = |name| Folder::create(dir.path().join(name), stranger).expect("open it");

        fs::create_dir(dir.path().join("empty")).expect("create a directory");
        assert_eq!(open("empty").refusal().is_none(), may_give_away);
        assert_eq!(open("new").refusal().is_none(), may_give_away);

        let used = dir.path().join("used");
        fs::create_dir(&used).expect("create a directory");
        fs::write(used.join("letter"), b"theirs").expect("put a file in it");
        let mut folder = open("used");
        assert!(folder.refusal().is_none(), "nobody asked for the folder");
        folder.create_file("scan.log").expect("create a file");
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
        let (uid, _, is_administrator) = current_account(dir.path());
        fs::create_dir(dir.path().join("system")).expect("create a directory");
        let out = dir.path().join("out");
        symlink(dir.path().join("system"), &out).expect("leave a link");
        let folder = Folder::create(&out, Some(Owner::new(uid ^ 1, None))).expect("open it");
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
            .write_file("000000.jpg", |file| std::io::Write::write_all(file, b"abc"))
            .expect("save a file");
        assert_eq!(fs::read(aside.join("000000.jpg")).expect("saved"), b"abc");
        assert_eq!(fs::read_dir(&other).expect("still there").count(), 0);
    }
}

fn nth_digest(index: u32) -> Digest {
    let mut bytes = [0; Digest::LEN];
    bytes[..4].copy_from_slice(&index.to_be_bytes());
    Digest::new(bytes)
}

fn time_to_annotate(count: u32) -> Duration {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = store_in(dir.path());
    let found = finding(&[(0, 3)]);
    for index in 0..count {
        store
            .omit(&artifact(&found, nth_digest(index)))
            .expect("record an omitted artifact");
    }
    let annotations = (0..count)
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
        .collect();
    let report = ScanReport {
        annotations,
        ..ScanReport::default()
    };

    let began = Instant::now();
    store
        .finish("test", "fixture", Some(&report))
        .expect("write the manifest");
    let took = began.elapsed();

    let records = Manifest::read(dir.path()).expect("read back").artifacts;
    assert_eq!(records.len(), count as usize);
    assert!(
        records.iter().all(|record| {
            record.triage_label == Some(TriageLabel::Photograph)
                && record.same_size_neighbours == Some(8)
                && record.standing == Some(Standing::Dated)
        }),
        "an annotation did not reach the record it names"
    );
    took
}

#[test]
fn annotating_scales_with_the_artifacts_rather_than_their_square() {
    let fastest_of_five = |count| {
        let runs = [(); 5].map(|()| time_to_annotate(count));
        runs.into_iter().min().expect("five runs")
    };
    let small = fastest_of_five(1_000);
    let large = fastest_of_five(32_000);
    assert!(
        large < small * 180,
        "{small:?} for 1,000 artifacts and {large:?} for 32,000: a linear join takes 32 times as \
         long and a quadratic one 1,024 times"
    );
}
