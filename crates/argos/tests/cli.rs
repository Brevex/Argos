//! The program as a person at a terminal uses it: images are scanned, copied,
//! searched again, listed and exported, and what comes out is compared with
//! what was planted.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use argos_engine::carve::BLOCK_BYTES as BLOCK;
use argos_engine::fixture::images::{Camera, Disk, Jpeg, fragmented, icon_png, photo_jpeg, png};
use argos_engine::fixture::volumes::{
    NTFS_CREATED, NtfsRecord, NtfsVolume, ntfs_file_name, ntfs_index_buffer,
};
use argos_engine::triage::RULES_VERSION;
use serde_json::{Value, json};
use tempfile::TempDir;

/// A folder for one test, with the image of a medium in it.
struct Case(TempDir);

impl Case {
    fn of(medium: Disk) -> Self {
        Self::holding(&medium.into_bytes())
    }

    fn holding(medium: &[u8]) -> Self {
        let case = Self(tempfile::tempdir().expect("a temporary folder"));
        std::fs::write(case.image(), medium).expect("room for the medium");
        case
    }

    fn image(&self) -> PathBuf {
        self.at("medium.img")
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// A scan of the medium into the folder `name`, whatever the size of the
    /// pictures. The ones planted here are small.
    fn scan(&self, name: &str) -> Command {
        self.scan_above("0", name)
    }

    /// The same, writing only pictures with a side of `floor` pixels.
    fn scan_above(&self, floor: &str, name: &str) -> Command {
        let mut scan = argos("scan");
        scan.arg(self.image()).arg("--out").arg(self.at(name));
        scan.args(["--min-long-side", floor]);
        scan
    }
}

fn argos(command: &str) -> Command {
    let mut argos = Command::new(env!("CARGO_BIN_EXE_argos"));
    argos.arg(command);
    argos
}

fn export(from: &Path, to: &Path) -> Command {
    let mut export = argos("export");
    export.arg("--from").arg(from).arg("--to").arg(to);
    export
}

fn output(command: &mut Command) -> (bool, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = command.output().expect("the program starts");
    let text = |bytes| String::from_utf8(bytes).expect("text");
    (status.success(), text(stdout), text(stderr))
}

/// Runs what has to succeed: what it printed, and what it said on the way.
fn run(command: &mut Command) -> (String, String) {
    let (succeeded, printed, said) = output(command);
    assert!(succeeded, "{command:?}:\n{said}");
    (printed, said)
}

/// Runs what has to fail: what it printed, and the reason it gave.
fn refusal(command: &mut Command) -> (String, String) {
    let (succeeded, printed, said) = output(command);
    assert!(!succeeded, "{command:?} was accepted:\n{printed}");
    (printed, said)
}

fn read(path: impl AsRef<Path>) -> Vec<u8> {
    let path = path.as_ref();
    std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn manifest_of(session: &Path) -> Value {
    serde_json::from_slice(&read(session.join("manifest.json"))).expect("JSON")
}

fn artifacts(manifest: &Value) -> &[Value] {
    manifest["artifacts"].as_array().expect("a list")
}

/// The name and the contents of every file in `folder`.
fn contents(folder: &Path) -> BTreeMap<OsString, Vec<u8>> {
    std::fs::read_dir(folder)
        .expect("a folder")
        .map(|entry| entry.expect("an entry"))
        .filter(|entry| entry.path().is_file())
        .map(|entry| (entry.file_name(), read(entry.path())))
        .collect()
}

/// A medium with a photograph and a drawing, and the session a scan made of it.
fn scanned(settings: &[&str]) -> (Case, PathBuf) {
    let case = Case::of(
        Disk::filled(1 << 20)
            .with(10_000, &photo_jpeg(320, 240, 0x5EED_0001))
            .with(600_000, &png(32, 24)),
    );
    run(case.scan("session").args(settings));
    let session = case.at("session");
    (case, session)
}

#[test]
fn scan_recovers_all_images_bit_identical_end_to_end() {
    let (first, second) = (Jpeg::new().build(), png(32, 24));
    let case = Case::of(
        Disk::filled(1 << 20)
            .with(10_000, &first)
            .with(600_000, &second),
    );

    let (printed, _) = run(&mut case.scan("out"));

    assert_eq!(read(case.at("out/000000.jpg")), first);
    assert_eq!(read(case.at("out/000001.png")), second);
    // Nothing else writes to an image, so there is nothing to warn about.
    assert!(!printed.contains("warning"), "{printed}");

    let manifest = manifest_of(&case.at("out"));
    assert_eq!(artifacts(&manifest).len(), 2);
    let record = &artifacts(&manifest)[0];
    assert_eq!(record["extents"][0]["offset"], 10_000);
    assert_eq!(record["confidence"], "contiguous-carve");
    assert_eq!(record["stage"], "carve");
    // What the run covered, which tells a medium that held nothing from one
    // that was not looked at.
    assert_eq!(manifest["rejected_candidates"], 0);
    assert_eq!(manifest["unreadable"], serde_json::json!([]));
    let coverage = &manifest["coverage"];
    assert_eq!(coverage["bytes_swept"], 1 << 20);
    for nothing in [
        "omitted_assets",
        "dropped_unreadable",
        "unattributed_residue",
    ] {
        assert_eq!(coverage[nothing], 0, "{nothing}");
    }
}

#[test]
fn a_single_worker_scan_recovers_exactly_what_a_parallel_one_does() {
    let photograph = Jpeg::new().build();
    let case = Case::of(
        Disk::filled(2 << 20)
            .with(70_000, &photograph)
            .with(1_500_000, &png(16, 16)),
    );

    let manifests = ["1", "8"].map(|jobs| {
        run(case.scan(jobs).args(["--jobs", jobs]));
        assert_eq!(read(case.at(jobs).join("000000.jpg")), photograph);
        manifest_of(&case.at(jobs))
    });

    assert_eq!(manifests[0], manifests[1]);
}

/// Files deleted together were written together, so the neighbourhood of a
/// picture that came back is worth a scan of its own.
#[test]
fn a_range_scans_its_neighbourhood_and_reports_only_what_it_covered() {
    let case = Case::of(
        Disk::filled(4 << 20)
            .with(100_000, &Jpeg::new().with_entropy_bytes(4096).build())
            .with(2_000_000, &Jpeg::new().with_entropy_bytes(2048).build()),
    );

    run(case.scan("out").args(["--range", "1_500_000..2_500_000"]));

    let manifest = manifest_of(&case.at("out"));
    assert_eq!(artifacts(&manifest).len(), 1);
    assert_eq!(artifacts(&manifest)[0]["source_offset"], 2_000_000);
    assert_eq!(manifest["coverage"]["bytes_swept"], 1_000_000);
}

#[test]
fn a_scan_that_cannot_be_right_is_refused_before_it_creates_anything() {
    let case = Case::of(Disk::filled(64 * 1024));
    let drawing = case.at("reference.png");
    std::fs::write(&drawing, png(32, 24)).expect("room for a reference");
    let before = contents(case.0.path());

    for settings in [
        &["--range", "2000..1000"][..],
        &["--range", "notarange"],
        &["--range", "10..abc"],
        &["--carve-only", "--metadata-only"],
        // What a reference is for comes after a sweep of hours.
        &["--reference", drawing.to_str().expect("a name in UTF-8")],
    ] {
        refusal(case.scan("out").args(settings));
        assert!(!case.at("out").exists(), "{settings:?} left a folder");
    }
    // Into the folder that holds the medium.
    refusal(&mut case.scan(""));

    assert_eq!(contents(case.0.path()), before);
}

/// A disk that has no more room for a picture. Told to ignore the signal, the
/// program sees a write that fails.
#[cfg(unix)]
#[test]
fn a_scan_that_fails_on_the_way_says_why_and_leaves_a_manifest() {
    let case = Case::of(Disk::filled(1 << 20).with(10_000, &photo_jpeg(640, 480, 7)));
    let scan = case.scan("out");
    let mut limited = Command::new("sh");
    limited.args(["-c", "trap '' XFSZ && ulimit -f 16 && exec \"$0\" \"$@\""]);
    limited.arg(scan.get_program()).args(scan.get_args());

    let (_, reason) = refusal(&mut limited);

    assert!(reason.contains("cannot write"), "{reason}");
    assert!(reason.contains("000000.jpg"), "{reason}");
    assert_eq!(manifest_of(&case.at("out"))["scan_state"], "failed");
    assert!(!case.at("out/000000.jpg").exists(), "a part of a picture");
}

/// Whoever reads that no picture came back would give up a disk that still has
/// one.
#[test]
fn a_scan_that_reaches_a_limit_says_which() {
    // A worker keeps four thousand of them.
    let anchors = NtfsVolume::new(1 << 20).into_bytes()[..512].repeat(5_000);
    let case = Case::of(Disk::filled(4 << 20).with(0, &anchors));

    let (printed, _) = run(case.scan("out").args(["--jobs", "1"]));

    let capped = printed.lines().find(|line| line.starts_with("capped"));
    let says_what = capped.is_some_and(|line| line.contains("records of file systems"));
    assert!(says_what, "{printed}");
    let manifest = manifest_of(&case.at("out"));
    let reached = &manifest["coverage"]["ceilings"];
    assert_eq!(*reached, json!(["metadata cap"]));
}

/// The writing of the manifest is the last stretch of a run of hours, and one
/// that says nothing looks like a run that has stopped.
#[test]
fn the_manifest_stage_announces_itself_after_the_last_artifact_is_written() {
    let case = Case::of(Disk::filled(1 << 20).with(10_000, &photo_jpeg(320, 240, 1)));

    let (_, said) = run(&mut case.scan("out"));

    let done: Vec<&str> = said
        .lines()
        .filter(|line| line.contains("done"))
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert!(done.ends_with(&["report", "manifest"]), "{said}");
}

/// Everything after a copy works from it, so that a failing medium is read
/// once.
#[test]
fn acquire_copies_a_medium_and_the_copy_scans_to_the_same_images() {
    let photograph = Jpeg::new().build();
    let case = Case::of(Disk::filled(512 * 1024).with(20_000, &photograph));
    let copy = case.at("copy.img");
    let acquire = || run(argos("acquire").arg(case.image()).arg("--to").arg(&copy)).0;
    let digest = |printed: &str| {
        let line = printed.lines().find(|line| line.starts_with("sha256"));
        line.expect("the digest of the copy").to_owned()
    };

    let first = acquire();
    assert_eq!(read(&copy), read(case.image()));
    // The same command again goes on with it, and finds nothing left to read.
    let again = acquire();
    assert!(again.contains("read by an earlier copy"), "{again}");
    assert_eq!(digest(&again), digest(&first));
    assert_eq!(read(&copy), read(case.image()));

    let mut scan = argos("scan");
    scan.arg(&copy).arg("--out").arg(case.at("out"));
    let (printed, _) = run(scan.args(["--min-long-side", "0"]));
    assert_eq!(read(case.at("out/000000.jpg")), photograph);
    assert!(!printed.contains("warning"), "{printed}");
}

/// Whatever stands in an image where its medium was not read is no data. The
/// map of the copy is the only thing that says where that is.
#[test]
fn what_a_copy_did_not_read_is_damage_to_a_scan_of_its_image() {
    let photograph = photo_jpeg(320, 240, 0x5EED_0001);
    let case = Case::of(Disk::filled(1 << 20).with(3 << 16, &photograph));
    // The copy ended in front of the last quarter, and a stretch right behind
    // the first sectors of the photograph did not read.
    let map = "# Mapfile. Created by GNU ddrescue version 1.30\n\
               0xC0000 ? 1\n\
               0x00000 0x31000 +\n\
               0x31000 0x01000 -\n\
               0x32000 0x8E000 +\n\
               0xC0000 0x40000 ?\n";
    let named = case.at("saved.txt");
    std::fs::write(&named, map).expect("room for a map");
    let unreadable = |session: &str| {
        let manifest = manifest_of(&case.at(session));
        let ranges = manifest["unreadable"].as_array().expect("a list").clone();
        let is_whole = |artifact: &Value| artifact["confidence"] == "contiguous-carve";
        let whole = artifacts(&manifest)
            .iter()
            .filter(|artifact| is_whole(artifact));
        (whole.count(), ranges)
    };

    // Nothing says of an image by itself that parts of it were never read.
    run(&mut case.scan("trusting"));
    assert_eq!(unreadable("trusting"), (1, vec![]));

    // One that is named, and then the one that lies beside the image.
    let mut scan = case.scan("named");
    let (told, _) = run(scan.arg("--map").arg(&named));
    std::fs::rename(&named, case.at("medium.map")).expect("the map lies beside the image");
    let (beside, _) = run(&mut case.scan("beside"));
    for (session, printed) in [("named", told), ("beside", beside)] {
        let (whole, ranges) = unreadable(session);
        assert_eq!(whole, 0, "{session}: it would hold what nobody read");
        let hole = json!({ "offset": 0x3_1000, "length": 0x1000 });
        let rest = json!({ "offset": 0xC_0000, "length": 0x4_0000 });
        assert_eq!(ranges, [hole, rest], "{session}");
        assert!(
            printed.contains("266240 bytes of this image were never read"),
            "{printed}"
        );
        assert!(
            printed.contains("`argos acquire` goes on with it"),
            "{printed}"
        );
    }

    // The map of another medium says nothing of this one.
    let other = case.at("other.map");
    std::fs::write(&other, "# Mapfile.\n0 + 1\n0 0x200000 +\n").expect("room for a map");
    let mut scan = case.scan("refused");
    let (_, why) = refusal(scan.arg("--map").arg(&other));
    assert!(why.contains("does not go with the image"), "{why}");
}

/// The earlier copy may be all that is left of a medium.
#[test]
fn acquire_refuses_to_overwrite_an_image_that_already_exists() {
    let case = Case::of(Disk::filled(64 * 1024));
    let copy = case.at("copy.img");
    std::fs::write(&copy, "an earlier copy").expect("room for a copy");

    refusal(argos("acquire").arg(case.image()).arg("--to").arg(&copy));

    assert_eq!(read(&copy), b"an earlier copy");
}

/// What the medium refused and what nobody asked it for are different facts,
/// and only one of them is a reason to worry about a disk.
#[test]
fn a_copy_stopped_halfway_does_not_call_the_medium_damaged() {
    let case = Case::of(Disk::filled(1));
    // Holes, and enough of them to still be copying when the stop is read.
    std::fs::File::create(case.image())
        .and_then(|file| file.set_len(4 << 30))
        .expect("a large medium");

    let mut copy = argos("acquire")
        .arg(case.image())
        .arg("--to")
        .arg(case.at("copy.img"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the program starts");
    let mut keys = copy.stdin.take().expect("a pipe to type into");
    keys.write_all(b"q\n").expect("a program that reads keys");
    let output = copy.wait_with_output().expect("the program ends");

    assert!(output.status.success(), "a stop is no failure");
    let printed = String::from_utf8(output.stdout).expect("text");
    assert!(printed.contains("sectors were never tried"), "{printed}");
    assert!(!printed.contains("unreadable"), "{printed}");
}

/// Listing is what a person does before deciding what to scan. A system that
/// tells nothing about its disks still lets them name one.
#[test]
fn listing_devices_needs_no_privileges_and_never_fails() {
    run(&mut argos("devices"));
}

#[test]
fn the_manifest_carries_triage_labels_and_what_decided_them() {
    let photograph = photo_jpeg(320, 240, 0xC0FF_EE01);
    let case = Case::of(Disk::noisy(1 << 20, 0x5EED_0001).with(10_000, &photograph));

    run(&mut case.scan("out"));

    let manifest = manifest_of(&case.at("out"));
    assert_eq!(manifest["triage"]["status"], "scored");
    assert_eq!(manifest["triage"]["model_version"], RULES_VERSION);
    assert_eq!(manifest["triage"]["degraded"], false);
    // Which label a picture gets is for the tests of the rules.
    let record = &artifacts(&manifest)[0];
    let word = |field: &str| record[field].as_str().expect("a word");
    let label = word("triage_label");
    assert!(["photograph", "synthetic-asset", "ambiguous"].contains(&label));
    assert_eq!(
        label == "ambiguous",
        word("triage_decided_by") == "inconclusive"
    );
    let hash = word("perceptual_hash");
    assert_eq!(hash.len(), 16);
    assert!(hash.chars().all(|digit| digit.is_ascii_hexdigit()));
}

/// Labels and previews are made in one pass over the pictures, and each can be
/// had without the other.
#[test]
fn labels_and_previews_come_when_asked_for_and_change_nothing_else() {
    let sessions = [
        (true, false, &[][..]),
        (false, false, &["--no-triage"]),
        (false, true, &["--no-triage", "--previews"]),
    ]
    .map(|(labels, previews, settings)| {
        let (case, session) = scanned(settings);
        let manifest = manifest_of(&session);
        let triage = &manifest["triage"];
        if labels {
            assert_eq!(triage["status"], "scored");
        } else {
            assert_eq!(triage["status"], "disabled");
            assert_eq!(triage["disabled_reason"], "not requested");
        }
        assert_eq!(session.join("previews").exists(), previews);
        assert_eq!(artifacts(&manifest).len(), 2);
        for record in artifacts(&manifest) {
            assert_eq!(record["triage_label"].is_string(), labels);
            assert_eq!(record["preview"].is_string(), previews);
        }
        let recovered = ["000000.jpg", "000001.png"].map(|name| read(session.join(name)));
        let facts: Vec<Value> = artifacts(&manifest)
            .iter()
            .flat_map(|record| {
                ["sha256", "length", "confidence", "stage", "extents"]
                    .map(|field| record[field].clone())
            })
            .collect();
        drop(case);
        (recovered, facts)
    });

    assert_eq!(sessions[0], sessions[1]);
    assert_eq!(sessions[0], sessions[2]);
}

#[test]
fn a_preview_is_written_per_artifact_and_named_by_its_hash() {
    let (_case, session) = scanned(&["--previews"]);

    for record in artifacts(&manifest_of(&session)) {
        let sha256 = record["sha256"].as_str().expect("a hash");
        assert_eq!(record["preview"], format!("previews/{sha256}.jpg"));

        let preview = read(session.join("previews").join(format!("{sha256}.jpg")));
        assert!(preview.starts_with(&[0xFF, 0xD8]), "no JPEG");
        assert!(preview.len() < 64 * 1024, "{} bytes", preview.len());
    }
}

/// Recovered and recorded as it lay there, with nothing to show.
#[test]
fn an_artifact_that_does_not_decode_is_reported_without_a_preview() {
    let photograph = Jpeg::new().without_tables().build();
    let case = Case::of(Disk::filled(512 * 1024).with(10_000, &photograph));

    run(case.scan("out").arg("--previews"));

    let manifest = manifest_of(&case.at("out"));
    assert_eq!(artifacts(&manifest).len(), 1);
    assert_eq!(artifacts(&manifest)[0].get("preview"), None);
    assert_eq!(read(case.at("out/000000.jpg")), photograph);
}

/// A used disk holds mostly small copies of pictures. What is left out is still
/// on record, with all it takes to find it again.
#[test]
fn an_image_below_the_size_floor_is_recorded_and_not_written() {
    let case = Case::of(
        Disk::noisy(4 << 20, 0x5EED_0002)
            .with(20_000, &photo_jpeg(96, 72, 0x5EED_0003))
            .with(600_000, &photo_jpeg(640, 480, 0x5EED_0004)),
    );

    let sessions = ["0", "300"].map(|floor| {
        run(&mut case.scan_above(floor, floor));
        manifest_of(&case.at(floor))
    });

    let [all, some] = sessions.each_ref().map(artifacts);
    assert_eq!((all.len(), some.len()), (2, 2));
    let frame = |record: &Value| (record["width"].as_u64(), record["height"].as_u64());
    for (small, large) in [(&all[0], &all[1]), (&some[0], &some[1])] {
        assert_eq!(frame(small), (Some(96), Some(72)));
        assert_eq!(frame(large), (Some(640), Some(480)));
        assert_eq!(large["written"], true);
    }
    assert_eq!(all[0]["written"], true);

    let left_out = &some[0];
    assert_eq!(left_out["written"], false);
    assert_eq!(left_out["omitted_because"], "below-size-floor");
    assert_eq!(left_out["name"], Value::Null);
    for field in ["sha256", "length", "extents"] {
        assert_eq!(left_out[field], all[0][field], "{field}");
    }
}

#[test]
fn a_search_can_be_run_again_from_a_session_without_reading_the_medium_twice() {
    let photograph = photo_jpeg(320, 240, 0x5E55_1000_0000_0001);
    let pieces = [8 * BLOCK, 40 * BLOCK];
    let layout = fragmented(512 * BLOCK, &photograph, &pieces, BLOCK);
    let case = Case::of(Disk::filled(layout.disk.len()).with(0, &layout.disk));

    // Under this floor nothing here is worth putting together.
    let first = case.at("first");
    run(&mut case.scan_above("4000", "first"));
    let manifest = manifest_of(&first);
    assert_eq!(artifacts(&manifest).len(), 0);
    assert_eq!(manifest["fragmentation"][0]["offset"], 8 * BLOCK as u64);

    let again = |out: &Path| {
        let mut again = argos("reassemble");
        again.arg("--from").arg(&first).arg(case.image());
        again.arg("--out").arg(out).args(["--min-long-side", "0"]);
        again
    };
    refusal(&mut again(&first));

    // An earlier version did not say where the data of photographs is left.
    let old = case.at("old");
    std::fs::create_dir(&old).expect("a folder");
    let mut without = manifest.clone();
    let fields = without.as_object_mut().expect("an object");
    let left = fields.remove("leftovers").expect("where to look");
    assert_ne!(left.as_array().map(Vec::len), Some(0));
    std::fs::write(old.join("manifest.json"), without.to_string()).expect("room");
    let mut from_old = argos("reassemble");
    from_old.arg("--from").arg(&old).arg(case.image());
    from_old.arg("--out").arg(case.at("from-old"));
    run(from_old.args(["--min-long-side", "0"]));
    assert_eq!(read(case.at("from-old/000000.jpg")), photograph);

    let second = case.at("second");
    run(&mut again(&second));
    assert_eq!(read(second.join("000000.jpg")), photograph);

    // What came back is not looked for again.
    let mut third = argos("reassemble");
    third.arg("--from").arg(&second).arg(case.image());
    third.arg("--out").arg(case.at("third"));
    run(third.args(["--min-long-side", "0"]));
    let third = manifest_of(&case.at("third"));
    assert_eq!(artifacts(&third).len(), 0);
    assert_eq!(third["coverage"]["reassembly_attempted"], 0);
    assert_eq!(third["coverage"]["reassembly_skipped_known"], 1);

    let manifest = manifest_of(&second);
    assert_eq!(manifest["coverage"]["bytes_swept"], 0);
    assert_eq!(manifest["coverage"]["balance"], Value::Null);
    let record = &artifacts(&manifest)[0];
    assert_eq!(record["confidence"], "reassembled");
    assert_eq!(record["extents"].as_array().map(Vec::len), Some(2));
}

/// Two shots of a scene that were written in turns lie so that the middle two of
/// their four pieces are an image to every decoder. A scan that searched for
/// nothing has them as that, and says that its pixels are torn.
#[test]
fn a_later_search_takes_two_photographs_apart_that_lay_as_one() {
    let shots = [(0, 0), (2, 0)].map(|moved| {
        Camera::PHONE.picture_moved((1024, 768), "2008:07:12 15:30:00", 0x5C0E_0000, moved)
    });
    let held = 33 * BLOCK;
    let [(first, rest), (second, last)] = shots.each_ref().map(|shot| shot.split_at(held));
    let glued = [second, rest].concat();
    let (begins, at) = (4 * BLOCK, 4 * BLOCK + held);
    let behind = (at + glued.len()).next_multiple_of(BLOCK);
    let alone = Disk::noisy(200 * BLOCK, 0x5EED_0010).with(at, &glued);
    let in_turns = alone.clone().with(begins, first).with(behind, last);

    let found_later = |disk: Disk| {
        let case = Case::of(disk);
        run(case.scan("first").arg("--no-reassemble"));
        let manifest = manifest_of(&case.at("first"));
        let whole = artifacts(&manifest).iter();
        let whole = whole.filter(|found| found["confidence"] == "contiguous-carve");
        let lengths: Vec<_> = whole.map(|found| found["length"].as_u64()).collect();
        assert_eq!(lengths, [Some(glued.len() as u64)]);

        let mut again = argos("reassemble");
        again.arg("--from").arg(case.at("first")).arg(case.image());
        again.arg("--out").arg(case.at("second"));
        run(again.args(["--min-long-side", "0"]));
        let found = manifest_of(&case.at("second"));
        let names = artifacts(&found).iter().map(|found| found["name"].clone());
        let names = names.map(|name| name.as_str().expect("it is written").to_owned());
        let images = names.map(|name| read(case.at("second").join(name)));
        images.collect::<Vec<_>>()
    };
    let mut apart = found_later(in_turns);
    apart.sort_by_key(|image| *image == shots[1]);
    assert!(apart == shots, "both of them and nothing else");
    // Where nothing else goes on, the first session has all there is.
    assert_eq!(found_later(alone).len(), 0);
}

/// The scan knew the name of the photograph and had none for these pieces, and
/// the search that puts them together reads no file system.
#[test]
fn a_photograph_put_together_later_is_probably_one_that_was_lost() {
    // An index has it as written at 12:26:40 in UTC.
    let photograph = Camera::COMPACT.picture((640, 480), "2019:08:11 09:26:35", 0x5E56);
    let listed = ntfs_file_name("beach.jpg", NTFS_CREATED, photograph.len() as u64);
    let pieces = [8 * BLOCK, 60 * BLOCK];
    let layout = fragmented(512 * BLOCK, &photograph, &pieces, BLOCK);
    let case = Case::of(
        Disk::filled(layout.disk.len())
            .with(0, &layout.disk)
            .with(200 * BLOCK, &ntfs_index_buffer(&[(900, listed)], &[])),
    );

    run(&mut case.scan_above("4000", "first"));
    let first = manifest_of(&case.at("first"));
    let lost = first["lost_files"].as_array().expect("a list");
    assert_eq!(lost.len(), 1);
    assert!(
        artifacts(&first)
            .iter()
            .all(|found| found.get("probable_file").is_none())
    );

    let mut again = argos("reassemble");
    again.arg("--from").arg(case.at("first")).arg(case.image());
    again.arg("--out").arg(case.at("second"));
    run(again.args(["--min-long-side", "0"]));

    let second = manifest_of(&case.at("second"));
    let [found] = artifacts(&second) else {
        panic!("one photograph, not {second}");
    };
    assert_eq!(found["probable_file"], lost[0]);
    assert_eq!(found["probable_file"]["name"], "beach.jpg");
    assert_eq!(
        found.get("recovered_name"),
        None,
        "nothing says so for sure"
    );
    assert_eq!(second.get("lost_files"), None);

    let (printed, _) = run(argos("report").arg(case.at("second")));
    assert!(printed.contains("  probably /beach.jpg"), "{printed}");
}

/// During a scan, or later for what one has left without it, and again for what one has
/// shown: that can still be a piece of something. Each says what the picture is and that its
/// header is of no image on the medium.
#[test]
fn a_photograph_lends_its_header_to_a_piece_that_lost_its_own() {
    let [lost, kept] = [0x6E4F, 0x6E50]
        .map(|seed| Camera::UNCOMMON.picture((1024, 768), "2008:07:12 15:30:00", seed));
    let case = Case::of(Disk::noisy(4 << 20, 0x6E51).with(1 << 20, &lost[5 * BLOCK..]));
    let reference = case.at("reference.jpg");
    std::fs::write(&reference, &kept).expect("room for a reference");

    run(&mut case.scan("without"));
    assert_eq!(artifacts(&manifest_of(&case.at("without"))).len(), 0);
    run(case.scan("during").arg("--reference").arg(&reference));
    for (from, to) in [("without", "later"), ("during", "again")] {
        let mut search = argos("reassemble");
        search.arg("--from").arg(case.at(from)).arg(case.image());
        search.arg("--out").arg(case.at(to));
        search.args(["--min-long-side", "0"]);
        let (printed, _) = run(search.arg("--reference").arg(&reference));
        let line = printed.lines().find(|line| line.starts_with("grafted"));
        assert!(line.is_some_and(|line| line.contains(" 1 ")), "{printed}");
    }

    let [during, later, again] = ["during", "later", "again"].map(|name| {
        let manifest = manifest_of(&case.at(name));
        let [piece] = artifacts(&manifest) else {
            panic!("{name}: one picture, not {manifest}");
        };
        assert_eq!(piece["confidence"], "grafted", "{name}");
        assert_eq!(piece["rests"].as_array().map(Vec::len), Some(1), "{name}");
        assert_eq!(piece.get("header_of"), None, "{name}");
        assert_eq!(manifest["coverage"]["grafted"], 1, "{name}");
        read(case.at(name).join("000000.jpg"))
    });
    assert!(later == during && again == during, "one picture each time");
}

#[test]
fn report_reads_back_every_artifact_the_scan_recorded() {
    let (_case, session) = scanned(&["--previews"]);

    let (printed, _) = run(argos("report").arg(&session));

    for line in [
        "recorded  2 artifacts, 2 of them written",
        "000000.jpg",
        "000001.png",
        "+preview",
    ] {
        assert!(printed.contains(line), "no {line:?} in:\n{printed}");
    }
}

/// A disk that was written over would pass for one that never held anything.
#[test]
fn what_did_not_come_back_is_reported_by_folder() {
    let mut volume = NtfsVolume::new(1 << 20);
    volume.add(NtfsRecord::deleted("party.jpg").stream("", &[(40, 3)], 9000));
    let case = Case::of(Disk::filled(2 << 20).with(0, &volume.into_bytes()));

    let (summed_up, _) = run(&mut case.scan("out"));
    let session = case.at("out");
    let (reported, _) = run(argos("report").arg(&session));
    let (listed, _) = run(argos("report").arg(&session).arg("--lost"));
    let (all, _) = run(argos("report").arg(&session).args(["--lost", "--all"]));

    for (printed, says_how) in [
        (&summed_up, "`argos report --lost`"),
        (&reported, "`--lost`"),
    ] {
        let line = printed.lines().find(|line| line.starts_with("lost"));
        let line = line.unwrap_or_else(|| panic!("nothing is lost in:\n{printed}"));
        assert!(line.contains(" 1 pictures and films"), "{line}");
        assert!(line.contains(says_how), "{line}");
    }
    let folder = "       1 file      8.7 KiB  2019-08-11                /";
    assert!(listed.lines().any(|line| line == folder), "{listed}");
    assert!(!listed.contains("party.jpg"), "{listed}");
    assert!(all.lines().any(|line| line == folder), "{all}");
    let file = "                   8.7 KiB  2019-08-11                  party.jpg";
    assert!(all.lines().any(|line| line == file), "{all}");
}

#[test]
fn what_did_not_come_back_is_listed_the_most_bytes_first() {
    let (_case, session) = scanned(&[]);
    let (printed, _) = run(argos("report").arg(&session).arg("--lost"));
    assert!(
        printed.contains("no file system that this run read"),
        "{printed}"
    );

    // One folder more than are shown. The names are as a medium can have them.
    let file = |folder: &str, name: &str, size: u64, modified: i64| json!({ "folder": folder, "name": name, "size": size, "modified_unix": modified });
    let mut lost: Vec<Value> = (0..37)
        .map(|index| file(&format!("/{index}"), "a.jpg", 1000 + index, 0))
        .collect();
    lost.extend([
        file("/", "small.jpg", 1, 0),
        file("2008/Natal", "a.jpg", 5 << 20, 1_230_076_800),
        file("2008/Natal", "b.jpg", 5 << 20, 1_230_336_000),
        file(
            "/\u{1B}[2J",
            "a\u{202E}gpj.exe",
            u64::MAX,
            i64::from(i32::MIN),
        ),
        json!({ "name": "c.jpg", "size": 1 << 20, "created_unix": 0, "deleted_unix": 86_400 }),
        json!({ "size": 1 << 20, "record_at": 512 }),
    ]);
    let mut manifest = manifest_of(&session);
    manifest["lost_files"] = lost.into();
    manifest["coverage"]["ceilings"] = json!(["metadata cap", "detection cap"]);
    std::fs::write(session.join("manifest.json"), manifest.to_string()).expect("write it");
    let listed = |settings: &[&str]| {
        let (printed, _) = run(argos("report").arg(&session).arg("--lost").args(settings));
        assert!(printed.contains("metadata cap reached"), "{printed}");
        assert!(!printed.contains("detection cap"), "{printed}");
        let is_shown = |letter: char| letter == '\n' || !letter.is_control();
        assert!(printed.chars().all(is_shown), "{printed:?}");
        let lines = printed.lines().map(str::trim_start);
        lines.map(str::to_owned).collect::<Vec<_>>()
    };

    let printed = listed(&[]);
    let ceiling = printed.iter().position(|line| line.starts_with("ceiling"));
    let first = ceiling.expect("the limit is said first") + 1;
    let end = printed.len() - 2;
    let folders = &printed[first..end];
    assert_eq!(folders.len(), 40);
    assert_eq!(
        folders[..4],
        [
            "1 file   16777215.9 TiB  1901-12-13                /\u{FFFD}[2J",
            "2 files    10.0 MiB  2008-12-24 to 2008-12-27  …/2008/Natal",
            "2 files     2.0 MiB  1970-01-01                (folder unknown)",
            "1 file      1.0 KiB  1970-01-01                /36",
        ]
    );
    assert_eq!(printed[end], "… and 1 more in 1 other folders");

    let printed = listed(&["--all"]);
    for line in [
        "5.0 MiB  2008-12-27                  b.jpg",
        "16777215.9 TiB  1901-12-13                  a\u{FFFD}gpj.exe",
        "1.0 MiB  1970-01-01                  c.jpg  deleted 1970-01-02",
        "1.0 MiB  undated                     (name unknown)",
        "1 bytes  1970-01-01                  small.jpg",
    ] {
        assert!(
            printed.iter().any(|one| one == line),
            "no {line:?} in {printed:#?}"
        );
    }
}

/// What a disk was formatted with and when says between which two formats a
/// picture was lost.
#[test]
fn report_says_when_each_volume_was_formatted() {
    let (_case, session) = scanned(&[]);
    let mut manifest = manifest_of(&session);
    manifest["volumes"] = json!([
        { "kind": "ext4", "origin": "current", "offset": 1 << 20, "length": 500_000_000_000_u64,
          "allocation_bytes": 4096, "formatted_unix": 1_577_880_000 },
        { "kind": "ntfs", "origin": "residual", "offset": 1 << 20, "length": 400_000_000_000_u64,
          "allocation_bytes": 4096, "formatted_unix": 1_230_076_800 },
        { "kind": "fat32", "origin": "residual", "offset": 1 << 20, "length": 300_000_000_000_u64,
          "allocation_bytes": 32_768 },
    ]);
    std::fs::write(session.join("manifest.json"), manifest.to_string()).expect("write it");

    let (printed, _) = run(argos("report").arg(&session));

    for line in [
        "ext4   current  at 1048576, 500000000000 bytes, 4096 per allocation unit, formatted 2020-01-01",
        "ntfs   residual at 1048576, 400000000000 bytes, 4096 per allocation unit, formatted 2008-12-24",
        "fat32  residual at 1048576, 300000000000 bytes, 32768 per allocation unit",
    ] {
        let is_there = printed.lines().any(|printed| printed.trim() == line);
        assert!(is_there, "no {line:?} in:\n{printed}");
    }
}

/// A photograph is told by the folder it was in and the day it went, long before
/// anybody opens it.
#[test]
fn report_says_what_a_file_was_called_and_when_it_was_deleted() {
    let (_case, session) = scanned(&[]);
    let mut manifest = manifest_of(&session);
    let record = &mut manifest["artifacts"][0];
    record["recovered_folder"] = "/Trips/2008".into();
    record["recovered_name"] = "beach\u{7}.jpg".into();
    record["deleted_unix"] = 1_230_076_800.into();
    record["taken"] = "2008\u{1B}".into();
    std::fs::write(session.join("manifest.json"), manifest.to_string()).expect("write it");

    let (printed, _) = run(argos("report").arg(&session));

    let expected = "taken 2008\u{FFFD}  was /Trips/2008/beach\u{FFFD}.jpg  deleted 2008-12-24";
    assert!(printed.contains(expected), "{printed}");
}

#[test]
fn export_copies_what_was_selected_and_nothing_else() {
    let (case, session) = scanned(&["--previews"]);
    let manifest = manifest_of(&session);
    let wanted = artifacts(&manifest)[0]["sha256"].as_str().expect("a hash");
    let to = case.at("exported");

    // The beginning of a hash names an artifact, when it is long enough.
    refusal(export(&session, &to).args(["--sha256", &wanted[..3]]));
    run(export(&session, &to).args(["--sha256", &wanted[..12]]));

    assert_eq!(
        read(to.join("000000.jpg")),
        read(session.join("000000.jpg"))
    );
    assert!(!to.join("000001.png").exists());
    assert!(to.join("previews").join(format!("{wanted}.jpg")).is_file());
    let exported = manifest_of(&to);
    assert_eq!(artifacts(&exported), &artifacts(&manifest)[..1]);
    assert_eq!(exported["source"], manifest["source"]);
}

/// Which of hundreds of thousands are the ones that were lost: a camera and a
/// year tell, an offset does not.
#[test]
fn a_batch_of_photographs_can_be_exported_by_camera_and_date() {
    let photograph = |bytes, make, model, taken| {
        Jpeg::new()
            .with_capture(make, model, taken, (3872, 2592))
            .with_entropy_bytes(bytes)
            .build()
    };
    let nikon = |bytes, taken| photograph(bytes, "NIKON CORPORATION", "NIKON D80", taken);
    let case = Case::of(
        Disk::filled(1 << 20)
            .with(10_000, &nikon(3000, "2009:07:14 16:22:05"))
            .with(200_000, &nikon(3100, "2009:07:14 16:31:40"))
            .with(400_000, &nikon(3200, "2012:01:01 10:00:00"))
            .with(
                600_000,
                &photograph(3300, "Apple", "iPhone 12", "2009:07:14 11:00:00"),
            ),
    );
    run(&mut case.scan("out"));
    let session = manifest_of(&case.at("out"));
    assert_eq!(artifacts(&session)[0]["camera_model"], "NIKON D80");
    assert_eq!(artifacts(&session)[0]["taken"], "2009:07:14 16:22:05");

    let batch = case.at("batch");
    run(export(&case.at("out"), &batch).args([
        "--camera",
        "nikon",
        "--taken-from",
        "2009",
        "--taken-until",
        "2009",
    ]));

    assert_eq!(artifacts(&manifest_of(&batch)), &artifacts(&session)[..2]);
}

#[test]
fn export_refuses_an_artifact_whose_bytes_changed_since_the_scan() {
    let (case, session) = scanned(&[]);
    let mut altered = read(session.join("000000.jpg"));
    altered[100] ^= 0xFF;
    std::fs::write(session.join("000000.jpg"), &altered).expect("room for the change");
    let to = case.at("exported");

    let (printed, _) = refusal(&mut export(&session, &to));

    assert!(printed.contains("refused   000000.jpg"), "{printed}");
    assert!(!to.join("000000.jpg").exists());
    // One damaged file does not deny the others.
    assert!(to.join("000001.png").is_file());
    assert_eq!(artifacts(&manifest_of(&to)).len(), 1);
}

/// A camera and the days of its pictures lead to those of one year, among hundreds of
/// thousands of others.
#[test]
fn a_report_goes_by_camera_and_by_date() {
    let mut place = 0;
    let mut disk = Disk::filled(1 << 20);
    for (make, model, taken) in [
        ("NIKON CORPORATION", "NIKON D80", "2009:07:14 16:31:40"),
        ("SONY", "DSC-W55", "2008:12:24 21:00:00"),
        ("NIKON CORPORATION", "NIKON D80", "2008:02:01 10:00:00"),
        ("NIKON CORPORATION", "NIKON D80", "2009:07:14 16:22:05"),
    ] {
        place += 200_000;
        let image = Jpeg::new()
            .with_capture(make, model, taken, (3872, 2592))
            .with_entropy_bytes(3000 + place / 1000);
        disk = disk.with(place, &image.build());
    }
    let case = Case::of(disk.with(100_000, &Jpeg::new().build()));
    run(&mut case.scan("out"));
    let report = |settings: &[&str]| {
        let (printed, _) = run(argos("report").arg(case.at("out")).args(settings));
        let first = printed.lines().position(|line| line.starts_with("cameras"));
        let lines = printed
            .lines()
            .skip(first.expect("a line with the cameras"));
        let lines: Vec<String> = lines.map(str::to_owned).collect();
        (printed, lines)
    };

    let (printed, lines) = report(&[]);
    assert!(printed.contains("recorded  5 artifacts"), "{printed}");
    assert!(lines[0].starts_with("cameras   2 took 4 of the pictures"));
    assert_eq!(
        lines[1..3],
        [
            "             3  2008:02:01 to 2009:07:14  NIKON D80",
            "             1  2008:12:24                SONY DSC-W55",
        ]
    );
    let taken = |line: &String| Some(line.split_once("taken ")?.1.get(..19)?.to_owned());
    let listed: Vec<String> = lines[3..].iter().filter_map(taken).collect();
    assert_eq!(
        listed,
        [
            "2008:02:01 10:00:00",
            "2009:07:14 16:22:05",
            "2009:07:14 16:31:40",
            "2008:12:24 21:00:00",
        ]
    );
    assert_eq!(lines.len(), 8, "{printed}");

    let (printed, lines) = report(&["--taken-from", "2008", "--taken-until", "2008"]);
    assert!(
        printed.contains("chosen    2 of the 5 artifacts"),
        "{printed}"
    );
    assert!(!printed.contains("recorded  "), "{printed}");
    assert_eq!(lines.len(), 5, "{printed}");
    let (printed, lines) = report(&["--camera", "sony"]);
    assert_eq!(lines.len(), 3, "{printed}");

    refusal(
        argos("report")
            .arg(case.at("out"))
            .args(["--lost", "--camera", "sony"]),
    );
}

/// Anybody can edit a manifest, and a session can come from somebody else.
#[test]
fn export_writes_nothing_outside_its_destination() {
    let (case, session) = scanned(&["--previews"]);
    let genuine = manifest_of(&session);
    std::fs::create_dir(case.at("kept")).expect("a new folder");
    let (to, neighbour) = (case.at("kept/exported"), case.at("kept/mine.jpg"));

    for field in ["name", "preview"] {
        for outside in ["../mine.jpg", neighbour.to_str().expect("a name in UTF-8")] {
            std::fs::write(case.at("mine.jpg"), "planted").expect("room for a file");
            std::fs::write(&neighbour, "a file of the user").expect("room for a file");
            let mut edited = genuine.clone();
            edited["artifacts"][0][field] = outside.into();
            std::fs::write(session.join("manifest.json"), edited.to_string())
                .expect("room for the manifest");

            refusal(&mut export(&session, &to));

            assert_eq!(read(&neighbour), b"a file of the user", "{field} {outside}");
            assert!(!to.exists(), "a refused export copies nothing");
        }
    }
}

/// The first run may hold the only copy left of a picture, and every run gives
/// its files the same names.
#[test]
fn nothing_writes_over_the_results_of_an_earlier_run() {
    let (case, session) = scanned(&[]);
    // Pictures somebody moved out of a session, without its manifest.
    let sorted = case.at("sorted");
    std::fs::create_dir(&sorted).expect("a new folder");
    std::fs::copy(session.join("000000.jpg"), sorted.join("000123.jpg")).expect("room for it");
    let before = (contents(&session), contents(&sorted));

    for (name, used) in [("session", &session), ("sorted", &sorted)] {
        for mut command in [case.scan(name), export(&session, used)] {
            let (_, reason) = refusal(&mut command);
            assert!(reason.contains("earlier run"), "{reason}");
        }
    }
    assert_eq!((contents(&session), contents(&sorted)), before);

    // A folder that holds something else is as good as an empty one.
    std::fs::create_dir(case.at("mixed")).expect("a new folder");
    std::fs::write(case.at("mixed/20240101.old.txt"), "notes").expect("room for a file");
    run(&mut case.scan("mixed"));
}

/// A medium with every kind of thing a scan can bring back, each at its place.
fn everything() -> Disk {
    let piece = |image: &[u8], pieces: usize| {
        let length = image.len() / pieces / BLOCK * BLOCK;
        assert!(length > 0, "a piece has to fill a block");
        length
    };
    let dated = Jpeg::new()
        .with_entropy_bytes(3072)
        .with_capture("Argos", "Fixture One", "2016:07:04 11:22:33", (1600, 1200))
        .build();
    let with_thumbnail = Jpeg::new()
        .with_entropy_bytes(4096)
        .with_exif_thumbnail(&Jpeg::new().with_entropy_bytes(512).build())
        .build();
    let in_two = photo_jpeg(640, 480, 0x51);
    let two = piece(&in_two, 2);
    let in_three = photo_jpeg(800, 600, 0x77);
    let three = piece(&in_three, 3);

    Disk::noisy(8 << 20, 0x5EED_0005)
        .with(0x01_0000, &Jpeg::new().without_tables().build())
        .with(0x08_0000, &dated)
        .with(0x10_0000, &with_thumbnail)
        .with(0x18_0000, &png(64, 48))
        .with(0x20_0000, &in_two[..two])
        .with(0x28_0000, &in_two[two..])
        .with(0x30_0000, &in_three[..three])
        .with(0x38_0000, &in_three[three..2 * three])
        .with(0x3A_0000, &in_three[2 * three..])
        // The rest of this one was written over.
        .with(0x40_0000, &photo_jpeg(640, 480, 0x93)[..2 * BLOCK])
        .with(0x48_0000, &icon_png(32, 7))
}

/// The whole manifest of one scan, held to a recording.
///
/// Whether a recovery is right is for other tests. This one tells a change of
/// the code from a change of what comes back, and one operating system from
/// another, because all of them are held to the same file.
/// `ARGOS_UPDATE_SNAPSHOT=1 cargo test -p argos --test cli recorded` records it
/// again, when the change is the point: every line of the difference is a
/// statement about what a person gets back.
#[test]
fn a_scan_brings_back_what_was_recorded() {
    let case = Case::of(everything());
    // Neither the number of processors nor a clock has a say in it.
    run(case
        .scan("out")
        .args(["--jobs", "1", "--reassembly-budget", "0", "--previews"]));

    let mut manifest = manifest_of(&case.at("out"));
    let fields = manifest.as_object_mut().expect("an object");
    fields.remove("tool_version").expect("a version");
    fields.remove("source").expect("where the medium was");

    if std::env::var_os("ARGOS_UPDATE_SNAPSHOT").is_some() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/manifest.snapshot.json");
        let text = serde_json::to_string_pretty(&manifest).expect("JSON");
        std::fs::write(path, text + "\n").expect("a file to record into");
        return;
    }
    let recorded: Value =
        serde_json::from_str(include_str!("manifest.snapshot.json")).expect("JSON");
    assert_eq!(manifest, recorded);
}

mod same_as_the_baseline {
    use std::ffi::OsStr;
    use std::fmt::Write as _;
    use std::io::{BufRead, BufReader};
    use std::num::NonZeroUsize;
    use std::ops::Range;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use argos_engine::fixture::images::Noise;
    use argos_engine::fixture::volumes::{
        APFS_BLOCK, APFS_DATA_AT, BTRFS_DATA_AT, BTRFS_NODE, BTRFS_SUPERBLOCK_AT, FatVolume,
        FilePlan, SECTOR, apfs_container, btrfs_volume, exfat_checksum, ext4_volume, gpt_image,
        ntfs_volume, update_apfs_checksum, update_btrfs_checksum,
    };

    use super::*;

    const VOLUME: usize = 3 << 20;
    const IMAGES: usize = 10;
    const IMAGE_SPACING: usize = 0x08_0000;
    const TAKEN: &str = "2008:07:12 15:30:00";

    const RUNS: [&str; 24] = [
        "scan medium.img --out results/scan --jobs 1 --min-long-side 0 --reassembly-budget 0 --previews",
        "scan medium.img --out results/sweep --jobs 1 --min-long-side 320 --no-reassemble --no-triage",
        "scan medium.img --out results/carved --jobs 1 --carve-only --range 0x80000..",
        "scan medium.img --out results/named --jobs 1 --metadata-only --range 4096..0x1800000",
        "scan medium.img --out results/lent --jobs 1 --reassembly-budget 0 --reference kept.jpg",
        "reassemble --from results/sweep medium.img --out results/again --jobs 1 --min-long-side 0 --reassembly-budget 0",
        "report results/scan",
        "report results/scan --all",
        "report results/scan --lost",
        "report results/scan --lost --all",
        "report results/scan --standing camera-named --camera phone --taken-from 2008 --taken-until 2008:07",
        "report results/sweep --all",
        "report results/again --all --min-long-side 640",
        "export --from results/scan --to results/exported",
        "export --from results/scan --to results/dated --standing dated",
        "acquire medium.img --to results/copy.img",
        "acquire medium.img --to results/copy.img --retries 0",
        "scan medium.img --out results/scan",
        "scan medium.img --out results/refused --map kept.jpg",
        "scan medium.img --out results/refused --reference medium.img",
        "scan medium.img --out results/nothing --range 1000000000000..",
        "reassemble --from results/again medium.img --out results/again",
        "reassemble --from results/scan kept.jpg --out results/refused",
        "export --from results/scan --to results/exported",
    ];

    const COMMANDS: [&str; 7] = [
        "scan",
        "acquire",
        "serve",
        "devices",
        "report",
        "reassemble",
        "export",
    ];

    const WITHOUT_A_MEDIUM: [&str; 14] = [
        "",
        "-h",
        "--help",
        "--version",
        "devices",
        "teleport",
        "scan missing.img --out results/refused",
        "scan . --out results/refused",
        "scan kept.jpg --out results/refused --range 9..3",
        "scan kept.jpg --out results/refused --carve-only --metadata-only",
        "acquire missing.img --to results/copy.img",
        "report missing",
        "report . --lost --camera phone",
        "export --from . --to results/refused --sha256 00",
    ];

    const PACED: [&str; 4] = ["progress", "stored", "unreadable", "acquireProgress"];

    const CALLS: [(&str, &str); 9] = [
        (r#"{"jsonrpc":"2.0","id":1,"method":"devices.list"}"#, "1"),
        (
            r#"{"jsonrpc":"2.0","id":2,"method":"handshake","params":{"schema":99}}"#,
            "2",
        ),
        (
            r#"{"jsonrpc":"2.0","id":3,"method":"handshake","params":{"schema":12}}"#,
            "3",
        ),
        (r#"{"jsonrpc":"2.0","id":4,"method":"devices.list"}"#, "4"),
        (r#"{"jsonrpc":"2.0","id":5,"method":"scan.teleport"}"#, "5"),
        (r#"{"jsonrpc":"2.0","id":6,"method":"scan.pause"}"#, "6"),
        (
            r#"{"jsonrpc":"2.0","id":7,"method":"acquire.start","params":{"source":"missing.img","to":"results/copy.img"}}"#,
            "7",
        ),
        (
            r#"{"jsonrpc":"2.0","id":8,"method":"acquire.start","params":{"source":"medium.img","to":"results/copy.img"}}"#,
            "acquired",
        ),
        (
            r#"{"jsonrpc":"2.0","id":9,"method":"scan.start","params":{"source":"medium.img","out":"results/scan","jobs":1,"filesystem":true,"carving":true,"reassembly":true,"triage":true,"minLongSide":0,"previews":true,"reassemblyBudgetSeconds":0}}"#,
            "finished",
        ),
    ];

    type Outcome = Vec<(String, Vec<u8>)>;

    #[test]
    #[ignore = "compares with the program that ARGOS_BASELINE names"]
    fn without_a_medium() {
        let help = COMMANDS
            .iter()
            .flat_map(|command| [format!("{command} -h"), format!("{command} --help")]);
        let lines: Vec<String> = WITHOUT_A_MEDIUM
            .map(str::to_owned)
            .into_iter()
            .chain(help)
            .collect();
        compare(
            &with_a_photograph(Case::of(Disk::filled(BLOCK))),
            |program, folder| answers(program, folder, &lines),
        );
    }

    #[test]
    #[ignore = "compares with the program that ARGOS_BASELINE names"]
    fn over_the_wire() {
        compare(&Case::of(every_image()), conversation);
    }

    #[test]
    #[ignore = "compares with the program that ARGOS_BASELINE names"]
    fn carved_images() {
        compare_runs(Case::of(every_image()));
    }

    #[test]
    #[ignore = "compares with the program that ARGOS_BASELINE names"]
    fn photographs_in_pieces() {
        compare_runs(Case::of(photographs()));
    }

    #[test]
    #[ignore = "compares with the program that ARGOS_BASELINE names"]
    fn deleted_files_of_every_file_system() {
        compare_runs(Case::holding(&partitioned(&volumes_with(photograph))));
    }

    #[test]
    #[ignore = "compares with the program that ARGOS_BASELINE names"]
    fn volumes_without_their_first_blocks() {
        let mut volumes = volumes_with(photograph);
        for volume in &mut volumes {
            volume[..BLOCK].fill(0);
            volume[BTRFS_SUPERBLOCK_AT..][..BLOCK].fill(0);
        }
        let noise = Disk::noisy((volumes.len() + 1) * VOLUME, 0x5EED_0011).into_bytes();
        compare_runs(Case::holding(&one_after_another(noise, &volumes)));
    }

    #[test]
    #[ignore = "compares with the program that ARGOS_BASELINE names"]
    fn a_copy_with_unreadable_sectors() {
        let volumes = volumes_with(photograph);
        let case = Case::holding(&partitioned(&volumes));
        std::fs::write(
            case.at("medium.map"),
            map_with_a_hole_per_volume(volumes.len()),
        )
        .expect("room for a map");
        compare_runs(case);
    }

    #[test]
    #[ignore = "compares with the program that ARGOS_BASELINE names"]
    fn volumes_with_a_changed_byte() {
        let intact = partitioned(&volumes_with(photograph));
        let structures = volumes_with(|seed| vec![0; photograph(seed).len()])
            .each_ref()
            .map(|volume| places_of_structure(volume));
        let longest = structures.iter().map(Vec::len).max().expect("a volume");
        let stages = "--metadata-only --no-triage";
        compare_changed(&intact, longest, stages, |medium, index| {
            let (slots, _) = medium.as_chunks_mut::<VOLUME>();
            for (volume, places) in slots[1..].iter_mut().zip(&structures) {
                change(volume, places, index);
            }
            let [_, _, _, btrfs, apfs, .., exfat] = slots else {
                panic!("a medium with eight volumes");
            };
            let trees = BTRFS_SUPERBLOCK_AT..BTRFS_DATA_AT;
            seal_again(btrfs, trees, BTRFS_NODE, update_btrfs_checksum);
            seal_again(apfs, 0..APFS_DATA_AT, APFS_BLOCK, update_apfs_checksum);
            seal_exfat_entries_again(exfat);
        });
    }

    #[test]
    #[ignore = "compares with the program that ARGOS_BASELINE names"]
    fn images_with_a_changed_byte() {
        let header: Vec<usize> = (0..1024).collect();
        let intact = every_image().into_bytes();
        let stages = "--carve-only --no-reassemble";
        compare_changed(&intact, header.len(), stages, |medium, index| {
            for image in 1..=IMAGES {
                change(&mut medium[image * IMAGE_SPACING..], &header, index);
            }
        });
    }

    fn compare_changed(
        intact: &[u8],
        places: usize,
        stages: &str,
        change_at: impl Fn(&mut [u8], usize) + Sync,
    ) {
        let scan =
            format!("scan medium.img --out results/scan --jobs 1 --min-long-side 0 {stages}");
        let runs = [scan, "report results/scan --lost --all".to_owned()];
        let difference_at = |medium: &mut [u8], index: usize| {
            change_at(medium, index);
            difference(&Case::holding(medium), |program, folder| {
                answers(program, folder, &runs)
            })
            .map(|difference| format!("medium {index}: {difference}"))
        };
        let rounds = std::env::var("ARGOS_HOSTILE_ROUNDS").map_or(1, |rounds| {
            rounds.parse().expect("ARGOS_HOSTILE_ROUNDS is a number")
        });
        let media = places * rounds;
        let started = AtomicUsize::new(0);
        let next = || Some(started.fetch_add(1, Ordering::Relaxed)).filter(|index| *index < media);
        let workers = thread::available_parallelism().map_or(1, NonZeroUsize::get);
        thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    let mut medium = intact.to_vec();
                    while let Some(index) = next() {
                        medium.copy_from_slice(intact);
                        assert_eq!(difference_at(&mut medium, index), None);
                    }
                });
            }
        });
    }

    fn change(bytes: &mut [u8], places: &[usize], index: usize) {
        let flipped = match index / places.len() {
            0 => 0xFF,
            _ => 1 + Noise::new(index as u64).below(255),
        };
        bytes[places[index % places.len()]] ^= u8::try_from(flipped).expect("a byte");
    }

    fn places_of_structure(volume: &[u8]) -> Vec<usize> {
        const FIELD_BYTES: usize = 8;

        let is_written = |bytes: &[u8]| bytes.iter().any(|byte| *byte != 0);
        (0..volume.len())
            .filter(|&at| is_written(&volume[at.saturating_sub(FIELD_BYTES)..=at]))
            .collect()
    }

    fn seal_again(volume: &mut [u8], within: Range<usize>, len: usize, seal: fn(&mut [u8], usize)) {
        for at in within.step_by(len) {
            if volume[at..][..len].iter().any(|&byte| byte != 0) {
                seal(volume, at);
            }
        }
    }

    fn seal_exfat_entries_again(volume: &mut [u8]) {
        const FILE: u8 = 0x05;
        const STREAM: u8 = 0x40;
        const IN_USE: u8 = 0x80;

        let (entries, _) = volume.as_chunks_mut::<32>();
        for first in 0..entries.len() - 1 {
            let kinds = [first, first + 1].map(|index| entries[index][0] & !IN_USE);
            let last = first + usize::from(entries[first][1]);
            if kinds == [FILE, STREAM] && last < entries.len() {
                let mut set = entries[first..=last].to_vec();
                for entry in &mut set {
                    entry[0] |= IN_USE;
                }
                entries[first][2..4].copy_from_slice(&exfat_checksum(&set).to_le_bytes());
            }
        }
    }

    fn photograph(seed: u64) -> Vec<u8> {
        Camera::PHONE.picture((640, 480), TAKEN, seed)
    }

    fn every_image() -> Disk {
        const DATE_TAKEN: [u8; 2] = [0x03, 0x90];
        const DATE_CHANGED: [u8; 2] = [0x32, 0x01];

        let mut edited = Camera::COMPACT.picture((320, 240), "2019:08:11 09:26:35", 0x5E56);
        let (fields, _) = edited.as_chunks_mut::<2>();
        let tag = fields.iter_mut().find(|field| **field == DATE_TAKEN);
        *tag.expect("the field of a date") = DATE_CHANGED;
        let listed = ntfs_file_name("beach.jpg", NTFS_CREATED, edited.len() as u64);
        everything().with(IMAGES * IMAGE_SPACING, &edited).with(
            (IMAGES + 1) * IMAGE_SPACING,
            &ntfs_index_buffer(&[(900, listed)], &[]),
        )
    }

    fn photographs() -> Disk {
        let place = |disk: Disk, at: usize, bytes: &[u8]| disk.with(at * BLOCK, bytes);
        let shots = [(0, 0), (2, 0)]
            .map(|moved| Camera::PHONE.picture_moved((1024, 768), TAKEN, 0x5C0E_0000, moved));
        let [(first, rest), (second, last)] =
            shots.each_ref().map(|shot| shot.split_at(33 * BLOCK));
        let whole = Camera::UNCOMMON.picture((1024, 768), TAKEN, 0x6E50);
        let without_header = Camera::UNCOMMON.picture((1024, 768), TAKEN, 0x6E4F);
        let with_a_hole = Camera::COMPACT.picture((1024, 768), TAKEN, 0x6E52);
        let hole = with_a_hole.len() / 2 / BLOCK;

        let disk = Disk::noisy(10 << 20, 0x5EED_0010);
        let disk = place(disk, 4, first);
        let disk = place(disk, 37, second);
        let disk = place(disk, 37 + second.len().div_ceil(BLOCK), rest);
        let disk = place(disk, 200, last);
        let disk = place(disk, 400, &whole);
        let disk = place(disk, 800, &without_header[5 * BLOCK..]);
        let disk = place(disk, 1200, &with_a_hole[..hole * BLOCK]);
        place(disk, 1200 + hole + 4, &with_a_hole[(hole + 4) * BLOCK..])
    }

    fn volumes_with(picture: impl Fn(u64) -> Vec<u8>) -> [Vec<u8>; 8] {
        let file = |seed| {
            let picture = picture(seed);
            let first = picture.len() / 2 / BLOCK * BLOCK;
            let second_at = BTRFS_DATA_AT + first + 8 * BLOCK;
            let parts = [(BTRFS_DATA_AT, first), (second_at, picture.len() - first)];
            FilePlan::fragmented("beach.jpg", &parts).with_content(picture)
        };
        [
            ntfs_volume(VOLUME, &file(1)),
            ext4_volume(VOLUME, &file(2)),
            btrfs_volume(VOLUME, &file(3)),
            apfs_container(VOLUME, &file(4)),
            card(FatVolume::fat16(VOLUME, 4096), &picture(5)),
            card(FatVolume::fat16(VOLUME, 512), &picture(6)),
            card(FatVolume::fat32(VOLUME, 4096), &picture(7)),
            card(FatVolume::exfat(VOLUME, 4096), &picture(8)),
        ]
    }

    fn card(mut card: FatVolume, picture: &[u8]) -> Vec<u8> {
        let trip = card.folder(FatVolume::ROOT, "trip", 1);
        let overwritten = card.write(trip, "first.jpg", &picture[..3 * BLOCK]);
        card.write(trip, "kept.txt", &[0; 2 * BLOCK]);
        card.delete(&overwritten);
        let in_two_parts = card.write(trip, "second.jpg", picture);
        card.delete(&in_two_parts);
        card.into_bytes()
    }

    fn one_after_another(mut medium: Vec<u8>, volumes: &[Vec<u8>]) -> Vec<u8> {
        let (slots, _) = medium.as_chunks_mut::<VOLUME>();
        for (slot, volume) in slots.iter_mut().skip(1).zip(volumes) {
            slot.copy_from_slice(volume);
        }
        medium
    }

    fn partitioned(volumes: &[Vec<u8>]) -> Vec<u8> {
        let len = (volumes.len() + 1) * VOLUME + (1 << 20);
        let sectors = (VOLUME / SECTOR) as u64;
        let partitions: Vec<_> = (1..=volumes.len() as u64)
            .map(|index| index * sectors..=(index + 1) * sectors - 1)
            .collect();
        one_after_another(gpt_image(len, &partitions), volumes)
    }

    fn map_with_a_hole_per_volume(volumes: usize) -> String {
        let hole = BTRFS_DATA_AT + 5 * BLOCK;
        let mut map = "# Mapfile. Created by GNU ddrescue version 1.30\n0x0 + 1\n".to_owned();
        for at in (0..volumes).map(|index| index * VOLUME) {
            writeln!(map, "{at:#x} {hole:#x} +").expect("room in a text");
            writeln!(map, "{:#x} {BLOCK:#x} -", at + hole).expect("room in a text");
            let rest = at + hole + BLOCK;
            writeln!(map, "{rest:#x} {:#x} +", at + VOLUME - rest).expect("room in a text");
        }
        map + &format!("{:#x} {:#x} +\n", volumes * VOLUME, VOLUME + (1 << 20))
    }

    fn with_a_photograph(case: Case) -> Case {
        let photograph = Camera::UNCOMMON.picture((1024, 768), TAKEN, 0x6E50);
        std::fs::write(case.at("kept.jpg"), photograph).expect("room for a photograph");
        case
    }

    fn compare_runs(case: Case) {
        compare(&with_a_photograph(case), |program, folder| {
            answers(program, folder, &RUNS.map(str::to_owned))
        });
    }

    fn compare(case: &Case, outcome: impl Fn(&OsStr, &Path) -> Outcome) {
        assert_eq!(difference(case, outcome), None);
    }

    fn difference(case: &Case, outcome: impl Fn(&OsStr, &Path) -> Outcome) -> Option<String> {
        let baseline = std::env::var_os("ARGOS_BASELINE").expect("ARGOS_BASELINE names a program");
        let [before, now] = [baseline.as_os_str(), env!("CARGO_BIN_EXE_argos").as_ref()]
            .map(|program| with_the_files(case, program, &outcome));
        let names = |outcome: &Outcome| -> Vec<String> {
            outcome.iter().map(|(name, _)| name.clone()).collect()
        };
        if names(&before) != names(&now) {
            return Some(format!("{:#?} and {:#?}", names(&before), names(&now)));
        }
        let mut pairs = before.iter().zip(&now);
        pairs
            .find(|(before, now)| before != now)
            .map(|((name, before), (_, now))| {
                let [was, is] = [before, now].map(|bytes| String::from_utf8_lossy(bytes));
                let lines = was.lines().zip(is.lines()).find(|(was, is)| was != is);
                format!("{name}: {lines:#?}")
            })
    }

    fn with_the_files(
        case: &Case,
        program: &OsStr,
        outcome: impl Fn(&OsStr, &Path) -> Outcome,
    ) -> Outcome {
        let results = case.at("results");
        std::fs::create_dir(&results).expect("an empty folder");
        let mut outcome = outcome(program, case.0.path());
        let mut folders = vec![results.clone()];
        let mut files = BTreeMap::new();
        while let Some(folder) = folders.pop() {
            for (name, bytes) in contents(&folder) {
                let path = folder.join(name);
                let bytes = if path.ends_with("scan.log") {
                    without_times(&bytes)
                } else {
                    bytes
                };
                files.insert(path.display().to_string(), bytes);
            }
            let entries = std::fs::read_dir(&folder).expect("a folder");
            let paths = entries.map(|entry| entry.expect("an entry").path());
            folders.extend(paths.filter(|path| path.is_dir()));
        }
        outcome.extend(files);
        std::fs::remove_dir_all(results).expect("a folder of this test");
        outcome
    }

    fn without_times(log: &[u8]) -> Vec<u8> {
        let is_count = |text: &str| {
            text.split_once('/')
                .is_some_and(|(done, total)| [done, total].iter().all(|n| n.parse::<u64>().is_ok()))
        };
        String::from_utf8_lossy(log)
            .lines()
            .filter_map(|line| line.split_once("] "))
            .filter(|(_, text)| !text.split_whitespace().nth(1).is_some_and(is_count))
            .flat_map(|(_, text)| [text.as_bytes(), b"\n"].concat())
            .collect()
    }

    fn answers(program: &OsStr, folder: &Path, lines: &[String]) -> Outcome {
        let answer = |line: &String| {
            let mut command = Command::new(program);
            let output = command
                .args(line.split_whitespace())
                .current_dir(folder)
                .output()
                .expect("the program starts");
            let status = output.status.to_string().into_bytes();
            let said = [status, output.stdout, output.stderr].join(&b'\n');
            (line.clone(), said)
        };
        lines.iter().map(answer).collect()
    }

    fn conversation(program: &OsStr, folder: &Path) -> Outcome {
        let mut engine = Command::new(program)
            .arg("serve")
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the program starts");
        let mut calls = engine.stdin.take().expect("a pipe to write to");
        let messages = BufReader::new(engine.stdout.take().expect("a pipe to read from"));
        let mut messages = messages.lines().map(|line| line.expect("text"));
        let mut heard = Vec::new();
        for (call, last) in CALLS {
            writeln!(calls, "{call}").expect("a program that reads calls");
            for line in messages.by_ref() {
                let message: Value = serde_json::from_str(&line).expect("JSON");
                let method = message["method"].as_str();
                let kind = method.map_or_else(|| message["id"].to_string(), str::to_owned);
                if !PACED.contains(&kind.as_str()) {
                    heard.push((format!("{last}: {kind}"), line.into_bytes()));
                }
                if kind == last {
                    break;
                }
            }
        }
        drop(calls);
        assert!(engine.wait().expect("the program ends").success());
        heard.sort_unstable();
        heard
    }
}

/// `argos serve` driven over pipes, as a client drives it.
///
/// A scan through it must recover what `argos scan` does from the same medium,
/// byte for byte and record for record (`A-CLI-FIRST`).
mod serve {
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Write};
    use std::path::Path;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    use argos_engine::fixture::images::{Camera, Disk, icon_png, photo_jpeg, png};

    /// A client of one `argos serve` process.
    struct Engine {
        child: Child,
        input: Option<ChildStdin>,
        output: BufReader<ChildStdout>,
        next_id: u64,
        /// Messages read while waiting for an answer, in their order. Answers and
        /// notifications share one stream, and a later assertion may wait for one
        /// of them.
        pending: VecDeque<serde_json::Value>,
    }

    impl Engine {
        fn spawn() -> Self {
            Self::start(&mut Command::new(env!("CARGO_BIN_EXE_argos")))
        }

        fn start(program: &mut Command) -> Self {
            let mut child = program
                .arg("serve")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn argos serve");
            let input = child.stdin.take();
            let output = BufReader::new(child.stdout.take().expect("stdout"));
            Self {
                child,
                input,
                output,
                next_id: 0,
                pending: VecDeque::new(),
            }
        }

        /// Sends a call and returns its answer. What arrives first is kept.
        fn call(&mut self, method: &str, params: &serde_json::Value) -> serde_json::Value {
            self.next_id += 1;
            let id = self.next_id;
            let request = serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": method, "params": params,
            });
            self.write(&request.to_string());

            // The answer may already be buffered from an earlier wait.
            if let Some(at) = self
                .pending
                .iter()
                .position(|message| message["id"] == serde_json::json!(id))
            {
                return self
                    .pending
                    .remove(at)
                    .expect("a message at a position just found");
            }
            // From the stream and never from what was kept, or this would read the
            // same message for ever.
            loop {
                let message = self.read_line();
                if message["id"] == serde_json::json!(id) {
                    return message;
                }
                self.pending.push_back(message);
            }
        }

        /// Writes one line to the engine.
        fn write(&mut self, line: &str) {
            let input = self.input.as_mut().expect("the connection is open");
            writeln!(input, "{line}").expect("write request");
            input.flush().expect("flush");
        }

        /// Closes the engine's input, which is how a client asks it to stop.
        fn close_input(&mut self) {
            self.input = None;
        }

        /// Closes the connection and returns everything still said on it. The
        /// engine finishes what it is doing first, so this ends even when the
        /// message a test waits for never comes.
        #[cfg(unix)]
        fn read_to_end(&mut self) -> Vec<serde_json::Value> {
            self.close_input();
            let rest = (&mut self.output)
                .lines()
                .map(|line| line.expect("read a message"))
                .map(|line| serde_json::from_str(&line).expect("a message"));
            self.pending.drain(..).chain(rest).collect()
        }

        /// Reads one message, oldest buffered first.
        fn read(&mut self) -> serde_json::Value {
            self.pending.pop_front().unwrap_or_else(|| self.read_line())
        }

        /// Reads one message straight off the stream.
        fn read_line(&mut self) -> serde_json::Value {
            let mut line = String::new();
            let read = self.output.read_line(&mut line).expect("read a message");
            assert!(read > 0, "the engine closed the stream unexpectedly");
            serde_json::from_str(&line).unwrap_or_else(|err| panic!("not a message: {line}: {err}"))
        }

        /// Reads until the notification named `method` arrives, and returns it.
        /// What comes before is dropped.
        fn wait_for(&mut self, method: &str) -> serde_json::Value {
            loop {
                let message = self.read();
                if message["method"].as_str() == Some(method) {
                    return message;
                }
            }
        }

        /// Reads until the scan says that it finished, and returns the names of the
        /// messages before that.
        fn drain_until_finished(&mut self) -> (Vec<String>, serde_json::Value) {
            let mut seen = Vec::new();
            loop {
                let message = self.read();
                let Some(method) = message["method"].as_str() else {
                    continue;
                };
                seen.push(method.to_owned());
                if method == "finished" {
                    return (seen, message["params"].clone());
                }
            }
        }

        fn handshake(&mut self) -> serde_json::Value {
            self.call(
                "handshake",
                &serde_json::json!({ "schema": argos_ipc::SCHEMA_VERSION }),
            )
        }
    }

    impl Drop for Engine {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// The program, in a shell that has run `setup`.
    #[cfg(unix)]
    fn argos_after(setup: &str) -> Command {
        let mut shell = Command::new("sh");
        shell
            .arg("-c")
            .arg(format!("{setup} && exec \"$0\" \"$@\""));
        shell.arg(env!("CARGO_BIN_EXE_argos"));
        shell
    }

    /// A fixture disk with one photograph and one PNG.
    fn fixture(at: &Path) -> Vec<u8> {
        let disk = Disk::filled(1024 * 1024)
            .with(10_000, &photo_jpeg(256, 192, 0x5E44_0001))
            .with(600_000, &png(48, 32))
            .into_bytes();
        std::fs::write(at, &disk).expect("write fixture disk");
        disk
    }

    #[test]
    fn the_handshake_agrees_on_the_schema_before_anything_else_is_allowed() {
        let mut engine = Engine::spawn();

        // Refused with a code, which a client can read without understanding the
        // message.
        let early = engine.call("devices.list", &serde_json::json!(null));
        assert_eq!(early["error"]["code"], -32001, "{early}");

        let hello = engine.handshake();
        assert_eq!(hello["result"]["schema"], argos_ipc::SCHEMA_VERSION);
        assert!(hello["result"]["toolVersion"].is_string());

        // And now it works.
        let devices = engine.call("devices.list", &serde_json::json!(null));
        assert!(devices["result"]["devices"].is_array(), "{devices}");
    }

    #[test]
    fn a_client_speaking_another_schema_is_turned_away_at_the_door() {
        let mut engine = Engine::spawn();
        let refused = engine.call("handshake", &serde_json::json!({ "schema": 99 }));
        assert_eq!(refused["error"]["code"], -32000, "{refused}");
        // The engine says what it speaks, so the mismatch is actionable.
        let message = refused["error"]["message"].as_str().expect("a message");
        assert!(
            message.contains(&format!("speaks schema {}", argos_ipc::SCHEMA_VERSION)),
            "{message}"
        );

        // Nothing is unlocked by a failed handshake.
        let after = engine.call("devices.list", &serde_json::json!(null));
        assert_eq!(after["error"]["code"], -32001, "{after}");
    }

    #[test]
    fn a_malformed_line_is_answered_rather_than_killing_the_connection() {
        let mut engine = Engine::spawn();
        engine.handshake();

        engine.write("{not json at all");
        let failure = engine.read();
        assert_eq!(failure["error"]["code"], -32700, "{failure}");

        // The connection outlives a broken line.
        let devices = engine.call("devices.list", &serde_json::json!(null));
        assert!(devices["result"]["devices"].is_array(), "{devices}");
    }

    #[test]
    fn an_unknown_method_is_refused_without_touching_a_medium() {
        let mut engine = Engine::spawn();
        engine.handshake();
        let refused = engine.call("scan.teleport", &serde_json::json!({}));
        // An unknown method does not parse into a call, so it is a bad request.
        assert!(refused["error"].is_object(), "{refused}");
    }

    #[test]
    fn a_scan_over_the_wire_recovers_exactly_what_the_command_line_does() {
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("fixture.img");
        fixture(&image);

        // The command line, first.
        let cli_out = dir.path().join("cli");
        let status = Command::new(env!("CARGO_BIN_EXE_argos"))
            .arg("scan")
            .arg(&image)
            .arg("--out")
            .arg(&cli_out)
            .arg("--previews")
            // The settings of the scan over the wire.
            .args(["--min-long-side", "0"])
            .output()
            .expect("run argos scan");
        assert!(
            status.status.success(),
            "cli scan failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );

        // Then the same scan through the engine process.
        let rpc_out = dir.path().join("rpc");
        let mut engine = Engine::spawn();
        engine.handshake();
        let started = engine.call(
            "scan.start",
            &serde_json::json!({
                "source": image, "out": rpc_out,
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": true, "minLongSide": 0, "previews": true,
            }),
        );
        assert!(started["result"]["source"].is_string(), "{started}");

        let (methods, summary) = engine.drain_until_finished();
        assert!(
            methods.iter().any(|method| method == "progress"),
            "a client must be able to show progress without asking for it: {methods:?}"
        );
        // Every stage, also one that reports no progress: a client that hears
        // nothing cannot tell a long pass from an engine that stopped.
        assert!(
            methods.iter().any(|method| method == "stageBegan"),
            "no stage announced itself to the client: {methods:?}"
        );

        // Figures and not records, which are in the manifest.
        assert_eq!(summary["artifacts"], 2);
        assert!(summary["bytes"].as_u64().expect("a byte total") > 0);
        assert!(
            summary["artifacts"].is_u64(),
            "the account of a finished run is a count, not every record: a client that \
             shows figures would otherwise parse megabytes of them to derive one number: \
             {summary}"
        );

        // The two session directories describe the same recovery, record for record.
        let manifest = |session: &Path| -> serde_json::Value {
            let text = std::fs::read(session.join("manifest.json")).expect("manifest");
            serde_json::from_slice(&text).expect("json")
        };
        let (cli_manifest, rpc_manifest) = (manifest(&cli_out), manifest(&rpc_out));
        for part in [
            "artifacts",
            "volumes",
            "unreadable",
            "rejected_candidates",
            "triage",
        ] {
            assert_eq!(
                cli_manifest[part], rpc_manifest[part],
                "{part} differ between the command line and the wire"
            );
        }
        let cli_artifacts = cli_manifest["artifacts"].as_array().expect("artifacts");
        assert_eq!(cli_artifacts.len(), 2);
        // Two manifests without labels would be equal as well.
        assert!(
            cli_artifacts
                .iter()
                .any(|artifact| artifact["triage_label"].is_string()),
            "the fixture photograph should have been scored"
        );

        for name in ["000000.jpg", "000001.png"] {
            assert_eq!(
                std::fs::read(cli_out.join(name)).expect("cli artifact"),
                std::fs::read(rpc_out.join(name)).expect("rpc artifact"),
                "{name} differs between the two paths"
            );
        }
    }

    #[test]
    fn an_acquisition_over_the_wire_copies_the_medium_and_says_what_it_read() {
        // The copy has to be exact, and its figures the engine's own: a client that
        // counted sectors would describe a read it did not do.
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("fixture.img");
        let planted = fixture(&image);
        let copy = dir.path().join("copy.img");

        let mut engine = Engine::spawn();
        engine.handshake();
        let started = engine.call(
            "acquire.start",
            &serde_json::json!({ "source": image, "to": copy }),
        );
        let sectors = started["result"]["sectors"]
            .as_u64()
            .unwrap_or_else(|| panic!("the reply must name the medium's size: {started}"));
        assert_eq!(
            sectors,
            planted.len() as u64 / 512,
            "the size reported must be the medium's"
        );

        let acquired = engine.wait_for("acquired");
        assert_eq!(acquired["params"]["recovered"], sectors);
        assert_eq!(acquired["params"]["unreadableRegions"], 0);
        assert_eq!(acquired["params"]["complete"], true);

        assert_eq!(
            std::fs::read(&copy).expect("the acquired image"),
            planted,
            "an acquisition that is not bit-identical is not evidence"
        );

        // A scan of the image has to find what a scan of the original does.
        let session = dir.path().join("session");
        engine.call(
            "scan.start",
            &serde_json::json!({
                "source": copy, "out": session,
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": false, "minLongSide": 0, "previews": false,
            }),
        );
        let (_, summary) = engine.drain_until_finished();
        assert_eq!(
            summary["artifacts"], 2,
            "the copy must recover what the original does: {summary}"
        );
    }

    #[test]
    fn one_medium_is_read_at_a_time_whichever_kind_of_read_asks() {
        // A copy is what somebody starts on a disk that may be failing. A scan
        // beside it would double the wear.
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("large.img");
        // Sparse, and large enough to still be copying when the scan is asked for.
        std::fs::File::create(&source)
            .and_then(|file| file.set_len(4 << 30))
            .expect("create a large medium");
        let scan = serde_json::json!({
            "source": source, "out": dir.path().join("session"),
            "filesystem": true, "carving": true, "reassembly": true,
            "triage": false, "minLongSide": 0, "previews": false,
        });

        let mut engine = Engine::spawn();
        engine.handshake();
        engine.call(
            "acquire.start",
            &serde_json::json!({ "source": source, "to": dir.path().join("copy.img") }),
        );
        let refused = engine.call("scan.start", &scan);
        engine.call("scan.cancel", &serde_json::json!(null));
        assert_eq!(refused["error"]["code"], -32003, "{refused}");
        assert!(
            !dir.path().join("session").exists(),
            "a refused scan must not prepare a session"
        );

        // Once the client is told the copy ended, the next read is accepted.
        engine.wait_for("acquired");
        let started = engine.call("scan.start", &scan);
        assert!(started["result"]["source"].is_string(), "{started}");
        engine.call("scan.cancel", &serde_json::json!(null));
        engine.drain_until_finished();
    }

    #[cfg(unix)]
    #[test]
    fn a_scan_whose_manifest_cannot_be_read_back_still_ends() {
        // A window that is not told shows a run that is over.
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("fixture.img");
        fixture(&image);
        let session = dir.path().join("session");
        std::fs::create_dir(&session).expect("create the session directory");

        // Nobody may open what this engine creates, itself included: it writes its
        // manifest and cannot read it, as on a disk that fails in between.
        let mut engine = Engine::start(&mut argos_after("umask 777"));
        engine.handshake();
        engine.call(
            "scan.start",
            &serde_json::json!({
                "source": image, "out": session,
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": false, "minLongSide": 0, "previews": false,
            }),
        );
        let said = engine.read_to_end();
        if std::fs::read(session.join("manifest.json")).is_ok() {
            return; // The administrator, to whom nothing is closed.
        }
        let states: Vec<_> = said
            .iter()
            .filter(|message| message["method"] == "state")
            .map(|message| message["params"]["state"].clone())
            .collect();
        assert_eq!(
            states.last(),
            Some(&serde_json::json!("failed")),
            "{states:?}"
        );
        assert!(
            said.iter().all(|message| message["method"] != "finished"),
            "there is no account to give: {said:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_scan_that_fails_on_the_way_says_why_and_what_it_left() {
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("fixture.img");
        let disk = Disk::filled(1024 * 1024).with(10_000, &photo_jpeg(640, 480, 0x5E44_0002));
        std::fs::write(&image, disk.into_bytes()).expect("write fixture disk");
        let session = dir.path().join("session");

        // A disk with no more room for a picture. Told to ignore the signal, the
        // engine sees a write that fails.
        let mut engine = Engine::start(&mut argos_after("trap '' XFSZ && ulimit -f 16"));
        engine.handshake();
        engine.call(
            "scan.start",
            &serde_json::json!({
                "source": image, "out": session,
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": false, "minLongSide": 0, "previews": false,
            }),
        );
        let reason = engine.wait_for("warning")["params"]["text"].to_string();
        assert!(
            reason.contains("cannot write") && reason.contains("000000.jpg"),
            "{reason}"
        );
        assert_eq!(engine.read()["params"]["state"], "failed");
        let account = engine.read();
        assert_eq!(account["method"], "finished", "{account}");
        assert_eq!(account["params"]["state"], "failed", "{account}");
    }

    #[test]
    fn a_reference_over_the_wire_lends_its_header() {
        let dir = tempfile::tempdir().expect("temp dir");
        let [lost, kept] = [2, 3].map(|seed| {
            Camera::UNCOMMON.picture((1024, 768), "2008:07:12 15:30:00", 0x0A0F_0000 + seed)
        });
        let reference = dir.path().join("reference.jpg");
        std::fs::write(&reference, &kept).expect("write the reference");
        // The second half of a photograph, whose header is nowhere on the medium. Nothing but
        // the reference reads it.
        let orphan = &lost[lost.len() / 2..];
        let image = dir.path().join("fixture.img");
        let disk = Disk::noisy(4 << 20, 0x0A0F_0000_0000_0001).with(1 << 20, orphan);
        std::fs::write(&image, disk.into_bytes()).expect("write fixture disk");
        let session = dir.path().join("session");

        let mut engine = Engine::spawn();
        engine.handshake();
        engine.call(
            "scan.start",
            &serde_json::json!({
                "source": image, "out": session, "reference": reference,
                "filesystem": false, "carving": true, "reassembly": true,
                "triage": false, "minLongSide": 0, "previews": false,
            }),
        );
        let (_, finished) = engine.drain_until_finished();
        assert_eq!(finished["state"], "finished", "{finished}");
        assert!(session.join("000000.jpg").exists(), "{finished}");
    }

    #[test]
    fn a_cancelled_acquisition_reports_what_it_never_reached_as_untried_not_as_damage() {
        // Sectors that were never tried say nothing about the medium. Counted as
        // unreadable, a copy that was stopped would look like a failing disk.
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("fixture.img");
        fixture(&image);
        let copy = dir.path().join("copy.img");

        let mut engine = Engine::spawn();
        engine.handshake();
        engine.call(
            "acquire.start",
            &serde_json::json!({ "source": image, "to": copy }),
        );
        engine.call("scan.cancel", &serde_json::json!(null));

        let acquired = engine.wait_for("acquired");
        let params = &acquired["params"];
        // The copy may have ended before the request arrived, and has to say so
        // then.
        if params["complete"] == true {
            assert_eq!(params["notAttempted"], 0);
            assert_eq!(params["stoppedEarly"], false);
        } else {
            assert_eq!(
                params["stoppedEarly"], true,
                "an incomplete copy of a healthy fixture can only be a stopped one: {acquired}"
            );
            assert!(
                params["notAttempted"].as_u64().is_some_and(|n| n > 0),
                "a stopped copy has sectors it never reached: {acquired}"
            );
            assert_eq!(
                params["unreadableRegions"], 0,
                "stopping is not damage: the fixture refused nothing"
            );
        }
    }

    #[test]
    fn acquiring_onto_a_path_that_already_exists_is_refused_by_the_call() {
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("fixture.img");
        fixture(&image);
        let copy = dir.path().join("copy.img");
        std::fs::write(&copy, b"an earlier acquisition").expect("write the existing image");

        let mut engine = Engine::spawn();
        engine.handshake();
        let refused = engine.call(
            "acquire.start",
            &serde_json::json!({ "source": image, "to": copy }),
        );
        assert!(
            refused["error"].is_object(),
            "an existing destination must fail the call, not a notification: {refused}"
        );
        assert_eq!(
            std::fs::read(&copy).expect("the earlier image"),
            b"an earlier acquisition",
            "the earlier acquisition must survive untouched"
        );
    }

    #[test]
    fn a_scan_that_cannot_open_its_source_fails_the_call_rather_than_the_process() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut engine = Engine::spawn();
        engine.handshake();

        let refused = engine.call(
            "scan.start",
            &serde_json::json!({
                "source": dir.path().join("there-is-no-such-image.img"),
                "out": dir.path().join("out"),
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": false, "minLongSide": 0, "previews": false,
            }),
        );
        assert_eq!(refused["error"]["code"], -32002, "{refused}");

        // The engine is still there and still usable.
        let devices = engine.call("devices.list", &serde_json::json!(null));
        assert!(devices["result"]["devices"].is_array(), "{devices}");
    }

    #[test]
    fn cancelling_over_the_wire_still_leaves_a_manifest_behind() {
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("fixture.img");
        fixture(&image);
        let session = dir.path().join("session");

        let mut engine = Engine::spawn();
        engine.handshake();
        engine.call(
            "scan.start",
            &serde_json::json!({
                "source": image, "out": session,
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": false, "minLongSide": 0, "previews": false,
            }),
        );
        let cancelled = engine.call("scan.cancel", &serde_json::json!(null));
        assert_eq!(cancelled["result"]["done"], true, "{cancelled}");

        // Files without a manifest could not be traced to a sector, however the
        // scan ended.
        let (_, summary) = engine.drain_until_finished();
        let state = summary["state"].as_str().expect("a state");
        assert!(
            state == "cancelled" || state == "finished",
            "unexpected state {state}"
        );
        assert!(session.join("manifest.json").is_file());
    }

    #[test]
    fn a_client_that_disappears_mid_scan_still_leaves_a_manifest() {
        // Closing the window closes the engine's input. The engine then stops the
        // run and writes the manifest (`A-PROVENANCE`).
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("fixture.img");
        fixture(&image);
        let session = dir.path().join("session");

        let mut engine = Engine::spawn();
        engine.handshake();
        engine.call(
            "scan.start",
            &serde_json::json!({
                "source": image, "out": session,
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": false, "minLongSide": 0, "previews": false,
            }),
        );

        // Close stdin and nothing else — no kill, no cancel call.
        engine.close_input();

        let status = engine.child.wait().expect("wait for the engine");
        assert!(
            status.success(),
            "the engine should exit cleanly on end of input"
        );
        assert!(
            session.join("manifest.json").is_file(),
            "a scan interrupted by its client losing interest still has to be attributable"
        );
    }

    /// A disk like a system disk: many small images and few large ones. How many
    /// there are, and not how large they are, decides how much the engine has to
    /// say.
    fn many_small_images(at: &Path, count: usize) -> usize {
        let mut disk = Disk::filled(count * 4096 + 512 * 1024);
        for index in 0..count {
            // Each index gives another picture, because equal ones are stored once.
            let width = u32::try_from(index % 200).expect("a modulus of 200");
            let height = u32::try_from(index % 13).expect("a modulus of 13");
            let image = png(8 + width, 8 + height);
            disk = disk.with(64 * 1024 + index * 4096, &image);
        }
        let bytes = disk.into_bytes();
        std::fs::write(at, &bytes).expect("write fixture disk");
        count
    }

    #[test]
    fn a_client_is_never_asked_to_keep_up_with_the_report_stage() {
        // Storing small pictures makes two events each. A window that got them all,
        // tens of thousands a second, would stop drawing.
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("many.img");
        let planted = many_small_images(&image, 2000);
        let session = dir.path().join("session");

        let mut engine = Engine::spawn();
        engine.handshake();
        engine.call(
            "scan.start",
            &serde_json::json!({
                "source": image, "out": session,
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": false, "minLongSide": 0, "previews": false,
            }),
        );

        let (methods, summary) = engine.drain_until_finished();
        let artifacts = usize::try_from(summary["artifacts"].as_u64().expect("a count"))
            .expect("a count that fits");
        assert!(
            artifacts > planted / 2,
            "the fixture must actually recover: {artifacts} of {planted}"
        );

        // One message for each event would be twice the artifacts.
        let progress = methods
            .iter()
            .filter(|method| *method == "progress" || *method == "stored")
            .count();
        assert!(
            progress < artifacts / 4,
            "the wire carried {progress} cumulative notifications for {artifacts} artifacts; \
             a client is being asked to keep up with the pipeline"
        );

        // What was waiting when a stage ended is still sent.
        assert!(
            methods.iter().any(|method| method == "stored"),
            "a paced client still has to be told what was recovered: {methods:?}"
        );
    }

    #[test]
    fn a_paused_scan_says_so_and_goes_on_when_told() {
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("many.img");
        let planted = many_small_images(&image, 2000);

        let mut engine = Engine::spawn();
        engine.handshake();
        engine.call(
            "scan.start",
            &serde_json::json!({
                "source": image, "out": dir.path().join("session"),
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": false, "minLongSide": 0, "previews": false,
            }),
        );

        // A client offers to resume only what it was told is paused.
        let asked = engine.call("scan.pause", &serde_json::json!(null));
        assert_eq!(asked["result"]["done"], true, "{asked}");
        assert_eq!(engine.wait_for("state")["params"]["state"], "running");
        assert_eq!(engine.wait_for("state")["params"]["state"], "paused");

        engine.call("scan.resume", &serde_json::json!(null));
        assert_eq!(engine.wait_for("state")["params"]["state"], "running");
        let (_, summary) = engine.drain_until_finished();
        assert_eq!(summary["state"], "finished", "{summary}");
        assert!(
            summary["artifacts"].as_u64() > u64::try_from(planted / 2).ok(),
            "the pause cost the scan some of what it finds: {summary}"
        );
    }

    #[test]
    fn the_final_account_never_reports_an_unwritten_artifact_as_recovered() {
        // The manifest records what the scan was told not to write as well, so its
        // length is not what the folder holds. The two are counted apart
        // (`A-CONFIDENCE-HONEST`).
        let dir = tempfile::tempdir().expect("temp dir");
        let image = dir.path().join("assets.img");
        let mut disk = Disk::noisy(2 * 1024 * 1024, 0x5EED_0F0F);
        for index in 0..8_usize {
            let seed = u32::try_from(index).expect("eight of them");
            disk = disk.with(64 * 1024 + index * 96 * 1024, &icon_png(96, seed));
        }
        disk = disk.with(64 * 1024 + 8 * 96 * 1024, &photo_jpeg(96, 96, 0x1234));
        std::fs::write(&image, disk.into_bytes()).expect("write fixture disk");
        let session = dir.path().join("session");

        let mut engine = Engine::spawn();
        engine.handshake();
        engine.call(
            "scan.start",
            &serde_json::json!({
                "source": image, "out": session,
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": true, "minLongSide": 300, "previews": false,
            }),
        );
        let (_, summary) = engine.drain_until_finished();

        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(session.join("manifest.json")).expect("manifest"),
        )
        .expect("valid json");
        let records = manifest["artifacts"].as_array().expect("artifacts");
        let written = records
            .iter()
            .filter(|record| record["written"] == serde_json::json!(true))
            .count();
        let omitted = records.len() - written;

        assert!(omitted > 0, "the fixture must produce an omission");
        assert_eq!(
            summary["artifacts"].as_u64().expect("a count"),
            written as u64,
            "the account of what was recovered must count only what was written: {summary}"
        );
        assert_eq!(
            summary["omitted"].as_u64().expect("a count"),
            omitted as u64,
            "and must say how many were recorded without being written: {summary}"
        );

        // The two together are the whole manifest, so nothing falls between them.
        let counted = summary["artifacts"].as_u64().expect("a count")
            + summary["omitted"].as_u64().expect("a count");
        assert_eq!(counted, records.len() as u64);

        // And the byte total describes the directory, not the medium.
        let stored: u64 = records
            .iter()
            .filter(|record| record["written"] == serde_json::json!(true))
            .map(|record| record["length"].as_u64().expect("a length"))
            .sum();
        assert_eq!(summary["bytes"].as_u64().expect("a byte total"), stored);
    }
}
