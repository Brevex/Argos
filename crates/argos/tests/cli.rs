use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use argos_engine::carve::BLOCK_BYTES as BLOCK;
use argos_engine::fixture::images::{
    Camera, Disk, Jpeg, TAKEN, fragmented, icon_png, photo_jpeg, png,
};
use argos_engine::fixture::volumes::{
    NTFS_CREATED, NtfsRecord, NtfsVolume, ntfs_file_name, ntfs_index_buffer,
};
use argos_engine::fixture::with_bytes;
use argos_engine::triage::RULES_VERSION;
use serde_json::{Value, json};
use tempfile::TempDir;

const LARGER_THAN_ANY_PICTURE_HERE: &str = "4000";
const TAKEN_JUST_BEFORE_NTFS_CREATED: &str = "2019:08:11 09:26:35";

#[cfg(unix)]
const LEAVE_NO_ROOM_FOR_A_PICTURE: &str = "trap '' XFSZ && ulimit -f 16";

struct Case(TempDir);

impl Case {
    fn of(medium: Disk) -> Self {
        Self::holding(&medium.into_bytes())
    }

    fn holding(medium: &[u8]) -> Self {
        let case = Self(tempfile::tempdir().expect("a temporary folder"));
        case.write("medium.img", medium);
        case
    }

    fn with_a_medium_that_takes_long_to_copy() -> Self {
        let case = Self::holding(&[]);
        File::create(case.image())
            .and_then(|file| file.set_len(4 << 30))
            .expect("a file with holes");
        case
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn image(&self) -> PathBuf {
        self.at("medium.img")
    }

    fn write(&self, name: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.at(name);
        let folder = path.parent().expect("a folder");
        fs::create_dir_all(folder).expect("a folder for the file");
        fs::write(&path, content).expect("room for the file");
        path
    }

    fn scan(&self, session: &str) -> Command {
        self.scan_above("0", session)
    }

    fn scan_above(&self, min_long_side: &str, session: &str) -> Command {
        let mut scan = argos("scan");
        scan.arg(self.image()).arg("--out").arg(self.at(session));
        scan.args(["--min-long-side", min_long_side]);
        scan
    }

    fn reassemble(&self, from: &str, session: &str) -> Command {
        let mut search = argos("reassemble");
        search.arg("--from").arg(self.at(from)).arg(self.image());
        search.arg("--out").arg(self.at(session));
        search.args(["--min-long-side", "0"]);
        search
    }

    fn acquire(&self, copy: &str) -> Command {
        let mut acquire = argos("acquire");
        acquire.arg(self.image()).arg("--to").arg(self.at(copy));
        acquire
    }

    fn export(&self, session: &str, to: &str) -> Command {
        let mut export = argos("export");
        export.arg("--from").arg(self.at(session));
        export.arg("--to").arg(self.at(to));
        export
    }

    fn report(&self, session: &str, settings: &[&str]) -> String {
        run(argos("report").arg(self.at(session)).args(settings)).0
    }

    fn manifest(&self, session: &str) -> Value {
        serde_json::from_slice(&read(self.at(session).join("manifest.json"))).expect("JSON")
    }

    fn edit_manifest(&self, session: &str, edit: impl FnOnce(&mut Value)) {
        let mut manifest = self.manifest(session);
        edit(&mut manifest);
        self.write(&format!("{session}/manifest.json"), manifest.to_string());
    }
}

fn argos(command: &str) -> Command {
    let mut argos = Command::new(env!("CARGO_BIN_EXE_argos"));
    argos.arg(command);
    argos
}

#[cfg(unix)]
fn in_a_shell_after(setup: &str, program: &Command) -> Command {
    let mut shell = Command::new("sh");
    shell.args(["-c", &format!("{setup} && exec \"$0\" \"$@\"")]);
    shell.arg(program.get_program()).args(program.get_args());
    shell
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

fn run(command: &mut Command) -> (String, String) {
    let (succeeded, printed, said) = output(command);
    assert!(succeeded, "{command:?}:\n{said}");
    (printed, said)
}

fn refusal(command: &mut Command) -> (String, String) {
    let (succeeded, printed, reason) = output(command);
    assert!(!succeeded, "{command:?} was accepted:\n{printed}");
    (printed, reason)
}

fn read(path: impl AsRef<Path>) -> Vec<u8> {
    let path = path.as_ref();
    fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn contents(folder: &Path) -> BTreeMap<OsString, Vec<u8>> {
    fs::read_dir(folder)
        .expect("a folder")
        .map(|entry| entry.expect("an entry"))
        .filter(|entry| entry.path().is_file())
        .map(|entry| (entry.file_name(), read(entry.path())))
        .collect()
}

fn artifacts(manifest: &Value) -> &[Value] {
    manifest["artifacts"].as_array().expect("a list")
}

fn only_artifact(manifest: &Value) -> &Value {
    let [only] = artifacts(manifest) else {
        panic!("one picture, not {manifest}");
    };
    only
}

fn line_of<'a>(printed: &'a str, label: &str) -> &'a str {
    let line = printed.lines().find(|line| line.starts_with(label));
    line.unwrap_or_else(|| panic!("no {label:?} in:\n{printed}"))
}

fn assert_has_lines(printed: &str, lines: &[&str]) {
    for line in lines {
        let is_there = printed.lines().any(|printed| printed == *line);
        assert!(is_there, "no {line:?} in:\n{printed}");
    }
}

fn photograph_and_drawing() -> Disk {
    Disk::filled(1 << 20)
        .with(10_000, &photo_jpeg(320, 240, 0x5EED_0001))
        .with(600_000, &png(32, 24))
}

fn scanned(settings: &[&str]) -> Case {
    let case = Case::of(photograph_and_drawing());
    run(case.scan("out").args(settings));
    case
}

#[test]
fn scan_recovers_all_images_bit_identical_end_to_end() {
    let (first, second) = (Jpeg::new().build(), png(32, 24));
    let medium = Disk::filled(1 << 20)
        .with(10_000, &first)
        .with(600_000, &second);
    let case = Case::of(medium);

    let (printed, _) = run(&mut case.scan("out"));

    assert_eq!(read(case.at("out/000000.jpg")), first);
    assert_eq!(read(case.at("out/000001.png")), second);
    assert!(!printed.contains("warning"), "{printed}");

    let manifest = case.manifest("out");
    assert_eq!(artifacts(&manifest).len(), 2);
    let record = &artifacts(&manifest)[0];
    assert_eq!(record["extents"][0]["offset"], 10_000);
    assert_eq!(record["confidence"], "contiguous-carve");
    assert_eq!(record["stage"], "carve");
    assert_eq!(manifest["rejected_candidates"], 0);
    assert_eq!(manifest["unreadable"], json!([]));
    let coverage = &manifest["coverage"];
    assert_eq!(coverage["bytes_swept"], 1 << 20);
    for left_out in [
        "omitted_assets",
        "dropped_unreadable",
        "unattributed_residue",
    ] {
        assert_eq!(coverage[left_out], 0, "{left_out}");
    }
}

#[test]
fn a_single_worker_scan_recovers_exactly_what_a_parallel_one_does() {
    let photograph = Jpeg::new().build();
    let medium = Disk::filled(2 << 20)
        .with(70_000, &photograph)
        .with(1_500_000, &png(16, 16));
    let case = Case::of(medium);

    let [by_one, by_eight] = ["1", "8"].map(|jobs| {
        run(case.scan(jobs).args(["--jobs", jobs]));
        assert_eq!(read(case.at(jobs).join("000000.jpg")), photograph);
        case.manifest(jobs)
    });

    assert_eq!(by_one, by_eight);
}

#[test]
fn a_range_scans_its_neighbourhood_and_reports_only_what_it_covered() {
    let image = |entropy_bytes| Jpeg::new().with_entropy_bytes(entropy_bytes).build();
    let medium = Disk::filled(4 << 20)
        .with(100_000, &image(4096))
        .with(2_000_000, &image(2048));
    let case = Case::of(medium);

    run(case.scan("out").args(["--range", "1_500_000..2_500_000"]));

    let manifest = case.manifest("out");
    assert_eq!(only_artifact(&manifest)["source_offset"], 2_000_000);
    assert_eq!(manifest["coverage"]["bytes_swept"], 1_000_000);
}

#[test]
fn a_scan_that_cannot_be_right_is_refused_before_it_creates_anything() {
    let case = Case::of(Disk::filled(64 * 1024));
    let no_photograph = case.write("reference.png", png(32, 24));
    let before = contents(case.0.path());

    for settings in [
        &["--range", "2000..1000"][..],
        &["--range", "notarange"],
        &["--range", "10..abc"],
        &["--carve-only", "--metadata-only"],
        &["--reference", no_photograph.to_str().expect("UTF-8")],
    ] {
        refusal(case.scan("out").args(settings));
        assert!(!case.at("out").exists(), "{settings:?} left a folder");
    }
    let folder_of_the_medium = "";
    refusal(&mut case.scan(folder_of_the_medium));

    assert_eq!(contents(case.0.path()), before);
}

#[cfg(unix)]
#[test]
fn a_scan_that_fails_on_the_way_says_why_and_leaves_a_manifest() {
    let case = Case::of(Disk::filled(1 << 20).with(10_000, &photo_jpeg(640, 480, 7)));
    let mut scan = in_a_shell_after(LEAVE_NO_ROOM_FOR_A_PICTURE, &case.scan("out"));

    let (_, reason) = refusal(&mut scan);

    assert!(reason.contains("cannot write"), "{reason}");
    assert!(reason.contains("000000.jpg"), "{reason}");
    assert_eq!(case.manifest("out")["scan_state"], "failed");
    assert!(!case.at("out/000000.jpg").exists(), "a part of a picture");
}

#[test]
fn a_scan_that_reaches_a_limit_says_which() {
    const MORE_THAN_A_WORKER_KEEPS: usize = 5_000;

    let boot_sector = &NtfsVolume::new(1 << 20).into_bytes()[..512];
    let boot_sectors = boot_sector.repeat(MORE_THAN_A_WORKER_KEEPS);
    let case = Case::of(Disk::filled(4 << 20).with(0, &boot_sectors));

    let (printed, _) = run(case.scan("out").args(["--jobs", "1"]));

    let capped = line_of(&printed, "capped");
    assert!(capped.contains("records of file systems"), "{printed}");
    let ceilings = &case.manifest("out")["coverage"]["ceilings"];
    assert_eq!(*ceilings, json!(["metadata cap"]));
}

#[test]
fn the_manifest_stage_announces_itself_after_the_last_artifact_is_written() {
    let case = Case::of(Disk::filled(1 << 20).with(10_000, &photo_jpeg(320, 240, 1)));

    let (_, said) = run(&mut case.scan("out"));

    let stages_done: Vec<&str> = said
        .lines()
        .filter(|line| line.contains("done"))
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert!(stages_done.ends_with(&["report", "manifest"]), "{said}");
}

#[test]
fn acquire_copies_a_medium_and_the_copy_scans_to_the_same_images() {
    let photograph = Jpeg::new().build();
    let case = Case::of(Disk::filled(512 * 1024).with(20_000, &photograph));
    let copy = case.at("copy.img");

    let (first, _) = run(&mut case.acquire("copy.img"));
    assert_eq!(read(&copy), read(case.image()));
    let (again, _) = run(&mut case.acquire("copy.img"));
    assert!(again.contains("read by an earlier copy"), "{again}");
    assert_eq!(line_of(&again, "sha256"), line_of(&first, "sha256"));
    assert_eq!(read(&copy), read(case.image()));

    let mut scan = argos("scan");
    scan.arg(&copy).arg("--out").arg(case.at("out"));
    let (printed, _) = run(scan.args(["--min-long-side", "0"]));
    assert_eq!(read(case.at("out/000000.jpg")), photograph);
    assert!(!printed.contains("warning"), "{printed}");
}

#[test]
fn what_a_copy_did_not_read_is_damage_to_a_scan_of_its_image() {
    const PHOTOGRAPH_AT: usize = 0x3_0000;
    const MAP: &str = "# Mapfile. Created by GNU ddrescue version 1.30\n\
                       0xC0000 ? 1\n\
                       0x00000 0x31000 +\n\
                       0x31000 0x01000 -\n\
                       0x32000 0x8E000 +\n\
                       0xC0000 0x40000 ?\n";

    let bad_in_the_photograph = json!({ "offset": 0x3_1000, "length": 0x1000 });
    let never_tried = json!({ "offset": 0xC_0000, "length": 0x4_0000 });
    let photograph = photo_jpeg(320, 240, 0x5EED_0001);
    let case = Case::of(Disk::filled(1 << 20).with(PHOTOGRAPH_AT, &photograph));
    let whole_and_unreadable = |session: &str| {
        let manifest = case.manifest(session);
        let is_whole = |artifact: &&Value| artifact["confidence"] == "contiguous-carve";
        let whole = artifacts(&manifest).iter().filter(is_whole).count();
        (whole, manifest["unreadable"].clone())
    };

    run(&mut case.scan("without"));
    assert_eq!(whole_and_unreadable("without"), (1, json!([])));

    let map = case.write("saved.txt", MAP);
    let (named, _) = run(case.scan("named").arg("--map").arg(&map));
    fs::rename(&map, case.at("medium.map")).expect("the map lies beside the image");
    let (beside, _) = run(&mut case.scan("beside"));
    for (session, printed) in [("named", named), ("beside", beside)] {
        let (whole, unreadable) = whole_and_unreadable(session);
        assert_eq!(whole, 0, "{session}: it would hold what nobody read");
        let both = json!([bad_in_the_photograph, never_tried]);
        assert_eq!(unreadable, both, "{session}");
        for said in [
            "266240 bytes of this image were never read",
            "`argos acquire` goes on with it",
        ] {
            assert!(printed.contains(said), "{printed}");
        }
    }
}

#[test]
fn the_map_of_another_medium_is_refused() {
    let case = Case::of(Disk::filled(1 << 20));
    let map = case.write("other.map", "# Mapfile.\n0 + 1\n0 0x200000 +\n");

    let (_, reason) = refusal(case.scan("out").arg("--map").arg(&map));

    assert!(reason.contains("does not go with the image"), "{reason}");
}

#[test]
fn acquire_refuses_to_overwrite_an_image_that_already_exists() {
    let case = Case::of(Disk::filled(64 * 1024));
    let copy = case.write("copy.img", "an earlier copy");

    refusal(&mut case.acquire("copy.img"));

    assert_eq!(read(&copy), b"an earlier copy");
}

#[test]
fn a_copy_stopped_halfway_does_not_call_the_medium_damaged() {
    let case = Case::with_a_medium_that_takes_long_to_copy();
    let mut copy = case
        .acquire("copy.img")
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

#[test]
fn listing_devices_needs_no_privileges_and_never_fails() {
    run(&mut argos("devices"));
}

#[test]
fn the_manifest_carries_triage_labels_and_what_decided_them() {
    let photograph = photo_jpeg(320, 240, 0xC0FF_EE01);
    let case = Case::of(Disk::noisy(1 << 20, 0x5EED_0001).with(10_000, &photograph));

    run(&mut case.scan("out"));

    let manifest = case.manifest("out");
    assert_eq!(manifest["triage"]["status"], "scored");
    assert_eq!(manifest["triage"]["model_version"], RULES_VERSION);
    assert_eq!(manifest["triage"]["degraded"], false);
    let record = only_artifact(&manifest);
    let word = |field: &str| record[field].as_str().expect("a word");
    let (label, decided_by) = (word("triage_label"), word("triage_decided_by"));
    assert!(["photograph", "synthetic-asset", "ambiguous"].contains(&label));
    assert_eq!(label == "ambiguous", decided_by == "inconclusive");
    let hash = word("perceptual_hash");
    assert_eq!(hash.len(), 16);
    assert!(hash.chars().all(|digit| digit.is_ascii_hexdigit()));
}

#[test]
fn labels_and_previews_come_when_asked_for_and_change_nothing_else() {
    let [with_labels, with_neither, with_previews] = [
        (&[][..], true, false),
        (&["--no-triage"], false, false),
        (&["--no-triage", "--previews"], false, true),
    ]
    .map(|(settings, has_labels, has_previews)| {
        let case = scanned(settings);
        let manifest = case.manifest("out");
        let triage = &manifest["triage"];
        if has_labels {
            assert_eq!(triage["status"], "scored");
        } else {
            assert_eq!(triage["status"], "disabled");
            assert_eq!(triage["disabled_reason"], "not requested");
        }
        assert_eq!(case.at("out/previews").exists(), has_previews);
        assert_eq!(artifacts(&manifest).len(), 2);
        for record in artifacts(&manifest) {
            assert_eq!(record["triage_label"].is_string(), has_labels);
            assert_eq!(record["preview"].is_string(), has_previews);
        }
        let facts = |record: &Value| {
            ["sha256", "length", "confidence", "stage", "extents"]
                .map(|field| record[field].clone())
        };
        let facts: Vec<_> = artifacts(&manifest).iter().map(facts).collect();
        let recovered = ["out/000000.jpg", "out/000001.png"].map(|name| read(case.at(name)));
        (recovered, facts)
    });

    assert_eq!(with_labels, with_neither);
    assert_eq!(with_labels, with_previews);
}

#[test]
fn a_preview_is_written_per_artifact_and_named_by_its_hash() {
    let case = scanned(&["--previews"]);

    for record in artifacts(&case.manifest("out")) {
        let sha256 = record["sha256"].as_str().expect("a hash");
        assert_eq!(record["preview"], format!("previews/{sha256}.jpg"));

        let preview = read(case.at("out/previews").join(format!("{sha256}.jpg")));
        assert!(preview.starts_with(&[0xFF, 0xD8]), "no JPEG");
        assert!(preview.len() < 64 * 1024, "{} bytes", preview.len());
    }
}

#[test]
fn an_artifact_that_does_not_decode_is_reported_without_a_preview() {
    let photograph = Jpeg::new().without_tables().build();
    let case = Case::of(Disk::filled(512 * 1024).with(10_000, &photograph));

    run(case.scan("out").arg("--previews"));

    assert_eq!(only_artifact(&case.manifest("out")).get("preview"), None);
    assert_eq!(read(case.at("out/000000.jpg")), photograph);
}

#[test]
fn an_image_below_the_size_floor_is_recorded_and_not_written() {
    let medium = Disk::noisy(4 << 20, 0x5EED_0002)
        .with(20_000, &photo_jpeg(96, 72, 0x5EED_0003))
        .with(600_000, &photo_jpeg(640, 480, 0x5EED_0004));
    let case = Case::of(medium);
    let frame = |record: &Value| (record["width"].as_u64(), record["height"].as_u64());

    let [written, left_out] = ["0", "300"].map(|min_long_side| {
        run(&mut case.scan_above(min_long_side, min_long_side));
        let manifest = case.manifest(min_long_side);
        let [small, large] = artifacts(&manifest) else {
            panic!("two pictures, not {manifest}");
        };
        assert_eq!(frame(small), (Some(96), Some(72)));
        assert_eq!(frame(large), (Some(640), Some(480)));
        assert_eq!(large["written"], true);
        small.clone()
    });

    assert_eq!(written["written"], true);
    assert_eq!(left_out["written"], false);
    assert_eq!(left_out["omitted_because"], "below-size-floor");
    assert_eq!(left_out["name"], Value::Null);
    for field in ["sha256", "length", "extents"] {
        assert_eq!(left_out[field], written[field], "{field}");
    }
}

fn scanned_without_joining_the_pieces_of_a_photograph() -> (Case, Vec<u8>) {
    let photograph = photo_jpeg(320, 240, 0x5E55_1000_0000_0001);
    let pieces = [8 * BLOCK, 40 * BLOCK];
    let layout = fragmented(512 * BLOCK, &photograph, &pieces, BLOCK);
    let case = Case::holding(&layout.disk);
    run(&mut case.scan_above(LARGER_THAN_ANY_PICTURE_HERE, "first"));
    let manifest = case.manifest("first");
    assert_eq!(artifacts(&manifest).len(), 0);
    assert_eq!(manifest["fragmentation"][0]["offset"], pieces[0] as u64);
    (case, photograph)
}

#[test]
fn a_search_can_be_run_again_from_a_session_without_reading_the_medium_twice() {
    let (case, photograph) = scanned_without_joining_the_pieces_of_a_photograph();

    refusal(&mut case.reassemble("first", "first"));
    run(&mut case.reassemble("first", "second"));

    assert_eq!(read(case.at("second/000000.jpg")), photograph);
    let manifest = case.manifest("second");
    assert_eq!(manifest["coverage"]["bytes_swept"], 0);
    assert_eq!(manifest["coverage"]["balance"], Value::Null);
    let record = only_artifact(&manifest);
    assert_eq!(record["confidence"], "reassembled");
    assert_eq!(record["extents"].as_array().map(Vec::len), Some(2));
}

#[test]
fn a_session_that_does_not_say_where_data_is_left_can_be_searched_as_well() {
    let (case, photograph) = scanned_without_joining_the_pieces_of_a_photograph();
    case.edit_manifest("first", |manifest| {
        let fields = manifest.as_object_mut().expect("an object");
        let leftovers = fields.remove("leftovers").expect("where to look");
        assert_ne!(leftovers.as_array().map(Vec::len), Some(0));
    });

    run(&mut case.reassemble("first", "second"));

    assert_eq!(read(case.at("second/000000.jpg")), photograph);
}

#[test]
fn what_a_later_search_joined_is_not_looked_for_again() {
    let (case, _) = scanned_without_joining_the_pieces_of_a_photograph();
    run(&mut case.reassemble("first", "second"));

    run(&mut case.reassemble("second", "third"));

    let manifest = case.manifest("third");
    assert_eq!(artifacts(&manifest).len(), 0);
    assert_eq!(manifest["coverage"]["reassembly_attempted"], 0);
    assert_eq!(manifest["coverage"]["reassembly_skipped_known"], 1);
}

#[test]
fn a_later_search_takes_two_photographs_apart_that_lay_as_one() {
    const FIRST_PIECE_BYTES: usize = 33 * BLOCK;
    const AT: usize = 4 * BLOCK;
    const SEEMS_ONE_AT: usize = AT + FIRST_PIECE_BYTES;

    let shots = [(0, 0), (2, 0)]
        .map(|moved| Camera::PHONE.picture_moved((1024, 768), TAKEN, 0x5C0E_0000, moved));
    let [(first, rest), (second, last)] = shots
        .each_ref()
        .map(|shot| shot.split_at(FIRST_PIECE_BYTES));
    let seems_one = [second, rest].concat();
    let behind = (SEEMS_ONE_AT + seems_one.len()).next_multiple_of(BLOCK);
    let without_the_other_pieces =
        Disk::noisy(200 * BLOCK, 0x5EED_0010).with(SEEMS_ONE_AT, &seems_one);
    let in_turns = without_the_other_pieces
        .clone()
        .with(AT, first)
        .with(behind, last);

    let found_later = |medium: Disk| -> Vec<Vec<u8>> {
        let case = Case::of(medium);
        run(case.scan("first").arg("--no-reassemble"));
        let whole_lengths: Vec<_> = artifacts(&case.manifest("first"))
            .iter()
            .filter(|found| found["confidence"] == "contiguous-carve")
            .map(|found| found["length"].as_u64())
            .collect();
        assert_eq!(whole_lengths, [Some(seems_one.len() as u64)]);

        run(&mut case.reassemble("first", "second"));
        artifacts(&case.manifest("second"))
            .iter()
            .map(|found| found["name"].as_str().expect("it is written"))
            .map(|name| read(case.at("second").join(name)))
            .collect()
    };
    let mut apart = found_later(in_turns);
    apart.sort_by_key(|image| *image == shots[1]);
    assert!(apart == shots, "both of them and nothing else");
    assert_eq!(found_later(without_the_other_pieces).len(), 0);
}

#[test]
fn a_photograph_put_together_later_is_probably_one_that_was_lost() {
    let photograph = Camera::COMPACT.picture((640, 480), TAKEN_JUST_BEFORE_NTFS_CREATED, 0x5E56);
    let listed = ntfs_file_name("beach.jpg", NTFS_CREATED, photograph.len() as u64);
    let index = ntfs_index_buffer(&[(900, listed)], &[]);
    let pieces = [8 * BLOCK, 60 * BLOCK];
    let layout = fragmented(512 * BLOCK, &photograph, &pieces, BLOCK);
    let case = Case::holding(&with_bytes(&layout.disk, 200 * BLOCK, &index));

    run(&mut case.scan_above(LARGER_THAN_ANY_PICTURE_HERE, "first"));
    run(&mut case.reassemble("first", "second"));

    let [first, second] = ["first", "second"].map(|session| case.manifest(session));
    let lost = first["lost_files"].as_array().expect("a list");
    assert_eq!(lost.len(), 1);
    let has_a_guess = |found: &Value| found.get("probable_file").is_some();
    assert!(!artifacts(&first).iter().any(has_a_guess));

    let found = only_artifact(&second);
    assert_eq!(found["probable_file"], lost[0]);
    assert_eq!(found["probable_file"]["name"], "beach.jpg");
    assert_eq!(
        found.get("recovered_name"),
        None,
        "nothing says so for sure"
    );
    assert_eq!(second.get("lost_files"), None);
    let printed = case.report("second", &[]);
    assert!(printed.contains("  probably /beach.jpg"), "{printed}");
}

#[test]
fn a_photograph_lends_its_header_to_a_piece_that_lost_its_own() {
    let [lost, kept] =
        [0x6E4F, 0x6E50].map(|seed| Camera::UNCOMMON.picture((1024, 768), TAKEN, seed));
    let without_its_header = &lost[5 * BLOCK..];
    let case = Case::of(Disk::noisy(4 << 20, 0x6E51).with(1 << 20, without_its_header));
    let reference = case.write("reference.jpg", kept);

    run(&mut case.scan("without"));
    assert_eq!(artifacts(&case.manifest("without")).len(), 0);
    run(case.scan("during").arg("--reference").arg(&reference));
    for (from, to) in [("without", "later"), ("during", "again")] {
        let mut search = case.reassemble(from, to);
        let (printed, _) = run(search.arg("--reference").arg(&reference));
        assert!(line_of(&printed, "grafted").contains(" 1 "), "{printed}");
    }

    let [during, later, again] = ["during", "later", "again"].map(|session| {
        let manifest = case.manifest(session);
        let piece = only_artifact(&manifest);
        assert_eq!(piece["confidence"], "grafted", "{session}");
        assert_eq!(piece["rests"].as_array().map(Vec::len), Some(1));
        assert_eq!(piece.get("header_of"), None, "{session}");
        assert_eq!(manifest["coverage"]["grafted"], 1, "{session}");
        read(case.at(session).join("000000.jpg"))
    });
    assert!(later == during && again == during, "one picture each time");
}

#[test]
fn report_reads_back_every_artifact_the_scan_recorded() {
    let case = scanned(&["--previews"]);

    let printed = case.report("out", &[]);

    for said in [
        "recorded  2 artifacts, 2 of them written",
        "000000.jpg",
        "000001.png",
        "+preview",
    ] {
        assert!(printed.contains(said), "no {said:?} in:\n{printed}");
    }
}

#[test]
fn what_did_not_come_back_is_reported_by_folder() {
    let mut volume = NtfsVolume::new(1 << 20);
    volume.add(NtfsRecord::deleted("party.jpg").stream("", &[(40, 3)], 9000));
    let case = Case::of(Disk::filled(2 << 20).with(0, &volume.into_bytes()));

    let (after_the_scan, _) = run(&mut case.scan("out"));
    let summary = case.report("out", &[]);
    let folders = case.report("out", &["--lost"]);
    let files = case.report("out", &["--lost", "--all"]);

    for (printed, how_to_list_them) in [
        (&after_the_scan, "`argos report --lost`"),
        (&summary, "`--lost`"),
    ] {
        let line = line_of(printed, "lost");
        assert!(line.contains(" 1 pictures and films"), "{line}");
        assert!(line.contains(how_to_list_them), "{line}");
    }
    let folder = "       1 file      8.7 KiB  2019-08-11                /";
    let file = "                   8.7 KiB  2019-08-11                  party.jpg";
    assert_has_lines(&folders, &[folder]);
    assert!(!folders.contains("party.jpg"), "{folders}");
    assert_has_lines(&files, &[folder, file]);
}

#[test]
fn nothing_is_lost_where_no_file_system_was_read() {
    let printed = scanned(&[]).report("out", &["--lost"]);
    let reason = "no file system that this run read";
    assert!(printed.contains(reason), "{printed}");
}

fn with_lost_files_in_41_folders() -> Case {
    let file = |folder: &str, name: &str, size: u64, modified: i64| {
        json!({
            "folder": folder, "name": name, "size": size, "modified_unix": modified,
        })
    };
    let in_37_folders = (0..37).map(|index| file(&format!("/{index}"), "a.jpg", 1000 + index, 0));
    let in_4_folders = [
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
    ];
    let case = scanned(&[]);
    case.edit_manifest("out", |manifest| {
        manifest["lost_files"] = in_37_folders.chain(in_4_folders).collect();
        manifest["coverage"]["ceilings"] = json!(["metadata cap", "detection cap"]);
    });
    case
}

fn list_lost_files(settings: &[&str]) -> Vec<String> {
    let printed = with_lost_files_in_41_folders().report("out", settings);
    assert!(printed.contains("metadata cap reached"), "{printed}");
    assert!(!printed.contains("detection cap"), "{printed}");
    let does_nothing_to_a_terminal = |letter: char| letter == '\n' || !letter.is_control();
    assert!(
        printed.chars().all(does_nothing_to_a_terminal),
        "{printed:?}"
    );
    printed
        .lines()
        .map(|line| line.trim_start().to_owned())
        .collect()
}

#[test]
fn what_did_not_come_back_is_listed_the_most_bytes_first() {
    let printed = list_lost_files(&["--lost"]);

    let limit = printed.iter().position(|line| line.starts_with("ceiling"));
    let behind_the_limit = &printed[limit.expect("it is said first") + 1..];
    let [folders @ .., not_shown, _] = behind_the_limit else {
        panic!("no folders in {printed:#?}");
    };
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
    assert_eq!(not_shown, "… and 1 more in 1 other folders");
}

#[test]
fn every_file_that_did_not_come_back_is_listed_when_asked_for() {
    let printed = list_lost_files(&["--lost", "--all"]).join("\n");
    assert_has_lines(
        &printed,
        &[
            "5.0 MiB  2008-12-27                  b.jpg",
            "16777215.9 TiB  1901-12-13                  a\u{FFFD}gpj.exe",
            "1.0 MiB  1970-01-01                  c.jpg  deleted 1970-01-02",
            "1.0 MiB  undated                     (name unknown)",
            "1 bytes  1970-01-01                  small.jpg",
        ],
    );
}

#[test]
fn report_says_when_each_volume_was_formatted() {
    let case = scanned(&[]);
    case.edit_manifest("out", |manifest| {
        manifest["volumes"] = json!([
            { "kind": "ext4", "origin": "current", "offset": 1 << 20, "length": 500_000_000_000_u64,
              "allocation_bytes": 4096, "formatted_unix": 1_577_880_000 },
            { "kind": "ntfs", "origin": "residual", "offset": 1 << 20, "length": 400_000_000_000_u64,
              "allocation_bytes": 4096, "formatted_unix": 1_230_076_800 },
            { "kind": "fat32", "origin": "residual", "offset": 1 << 20, "length": 300_000_000_000_u64,
              "allocation_bytes": 32_768 },
        ]);
    });

    let printed = case.report("out", &[]);

    let unindented: Vec<&str> = printed.lines().map(str::trim).collect();
    assert_has_lines(
        &unindented.join("\n"),
        &[
            "ext4   current  at 1048576, 500000000000 bytes, 4096 per allocation unit, formatted 2020-01-01",
            "ntfs   residual at 1048576, 400000000000 bytes, 4096 per allocation unit, formatted 2008-12-24",
            "fat32  residual at 1048576, 300000000000 bytes, 32768 per allocation unit",
        ],
    );
}

#[test]
fn report_says_what_a_file_was_called_and_when_it_was_deleted() {
    let case = scanned(&[]);
    case.edit_manifest("out", |manifest| {
        let record = &mut manifest["artifacts"][0];
        record["recovered_folder"] = "/Trips/2008".into();
        record["recovered_name"] = "beach\u{7}.jpg".into();
        record["deleted_unix"] = 1_230_076_800.into();
        record["taken"] = "2008\u{1B}".into();
    });

    let printed = case.report("out", &[]);

    let said = "taken 2008\u{FFFD}  was /Trips/2008/beach\u{FFFD}.jpg  deleted 2008-12-24";
    assert!(printed.contains(said), "{printed}");
}

type Model = (&'static str, &'static str);

const NIKON: Model = ("NIKON CORPORATION", "NIKON D80");
const SONY: Model = ("SONY", "DSC-W55");
const APPLE: Model = ("Apple", "iPhone 12");

fn taken_by((make, model): Model, taken: &str, entropy_bytes: usize) -> Vec<u8> {
    Jpeg::new()
        .with_capture(make, model, taken, (3872, 2592))
        .with_entropy_bytes(entropy_bytes)
        .build()
}

fn scanned_photographs_of_two_cameras() -> Case {
    let medium = Disk::filled(1 << 20)
        .with(100_000, &Jpeg::new().build())
        .with(200_000, &taken_by(NIKON, "2009:07:14 16:31:40", 3200))
        .with(400_000, &taken_by(SONY, "2008:12:24 21:00:00", 3400))
        .with(600_000, &taken_by(NIKON, "2008:02:01 10:00:00", 3600))
        .with(800_000, &taken_by(NIKON, "2009:07:14 16:22:05", 3800));
    let case = Case::of(medium);
    run(&mut case.scan("out"));
    case
}

fn lines_from_the_cameras_on(printed: &str) -> Vec<&str> {
    let lines = printed.lines();
    lines
        .skip_while(|line| !line.starts_with("cameras"))
        .collect()
}

#[test]
fn a_report_goes_by_camera_and_by_date() {
    let printed = scanned_photographs_of_two_cameras().report("out", &[]);

    assert!(printed.contains("recorded  5 artifacts"), "{printed}");
    let lines = lines_from_the_cameras_on(&printed);
    assert!(lines[0].starts_with("cameras   2 took 4 of the pictures"));
    assert_eq!(
        lines[1..3],
        [
            "             3  2008:02:01 to 2009:07:14  NIKON D80",
            "             1  2008:12:24                SONY DSC-W55",
        ]
    );
    let taken = |line: &&'_ str| Some(line.split_once("taken ")?.1.get(..19)?.to_owned());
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
}

#[test]
fn a_report_can_be_of_one_year_or_of_one_camera() {
    let case = scanned_photographs_of_two_cameras();

    let of_2008 = case.report("out", &["--taken-from", "2008", "--taken-until", "2008"]);
    assert!(
        of_2008.contains("chosen    2 of the 5 artifacts"),
        "{of_2008}"
    );
    assert!(!of_2008.contains("recorded  "), "{of_2008}");
    assert_eq!(lines_from_the_cameras_on(&of_2008).len(), 5, "{of_2008}");

    let of_sony = case.report("out", &["--camera", "sony"]);
    assert_eq!(lines_from_the_cameras_on(&of_sony).len(), 3, "{of_sony}");

    let mut lost_of_a_camera = argos("report");
    lost_of_a_camera.arg(case.at("out"));
    refusal(lost_of_a_camera.args(["--lost", "--camera", "sony"]));
}

#[test]
fn a_batch_of_photographs_can_be_exported_by_camera_and_date() {
    let medium = Disk::filled(1 << 20)
        .with(10_000, &taken_by(NIKON, "2009:07:14 16:22:05", 3000))
        .with(200_000, &taken_by(NIKON, "2009:07:14 16:31:40", 3100))
        .with(400_000, &taken_by(NIKON, "2012:01:01 10:00:00", 3200))
        .with(600_000, &taken_by(APPLE, "2009:07:14 11:00:00", 3300));
    let case = Case::of(medium);
    run(&mut case.scan("out"));
    let session = case.manifest("out");
    let first = &artifacts(&session)[0];
    assert_eq!(first["camera_model"], "NIKON D80");
    assert_eq!(first["taken"], "2009:07:14 16:22:05");

    let of_2009 = ["--taken-from", "2009", "--taken-until", "2009"];
    let mut export = case.export("out", "batch");
    run(export.args(["--camera", "nikon"]).args(of_2009));

    let batch = case.manifest("batch");
    assert_eq!(artifacts(&batch), &artifacts(&session)[..2]);
}

#[test]
fn export_copies_what_was_selected_and_nothing_else() {
    let case = scanned(&["--previews"]);
    let session = case.manifest("out");
    let photograph = &artifacts(&session)[0];
    let sha256 = photograph["sha256"].as_str().expect("a hash");
    let (too_short, prefix) = (&sha256[..3], &sha256[..12]);

    refusal(case.export("out", "exported").args(["--sha256", too_short]));
    run(case.export("out", "exported").args(["--sha256", prefix]));

    let to = case.at("exported");
    assert_eq!(read(to.join("000000.jpg")), read(case.at("out/000000.jpg")));
    assert!(!to.join("000001.png").exists());
    assert!(to.join("previews").join(format!("{sha256}.jpg")).is_file());
    let exported = case.manifest("exported");
    assert_eq!(only_artifact(&exported), photograph);
    assert_eq!(exported["source"], session["source"]);
}

#[test]
fn export_refuses_an_artifact_whose_bytes_changed_since_the_scan() {
    let case = scanned(&[]);
    let mut altered = read(case.at("out/000000.jpg"));
    altered[100] ^= 0xFF;
    case.write("out/000000.jpg", altered);

    let (printed, _) = refusal(&mut case.export("out", "exported"));

    assert!(printed.contains("refused   000000.jpg"), "{printed}");
    assert!(!case.at("exported/000000.jpg").exists());
    assert!(case.at("exported/000001.png").is_file());
    assert_eq!(artifacts(&case.manifest("exported")).len(), 1);
}

#[test]
fn export_writes_nothing_outside_its_destination() {
    let case = scanned(&["--previews"]);
    let genuine = case.manifest("out");
    let neighbour = case.at("kept/mine.jpg");

    for field in ["name", "preview"] {
        for outside in ["../mine.jpg", neighbour.to_str().expect("UTF-8")] {
            case.write("mine.jpg", "planted");
            case.write("kept/mine.jpg", "a file of the user");
            let mut edited = genuine.clone();
            edited["artifacts"][0][field] = outside.into();
            case.write("out/manifest.json", edited.to_string());

            refusal(&mut case.export("out", "kept/exported"));

            assert_eq!(read(&neighbour), b"a file of the user", "{field} {outside}");
            assert!(!case.at("kept/exported").exists(), "{field} {outside}");
        }
    }
}

#[test]
fn nothing_writes_over_the_results_of_an_earlier_run() {
    let case = scanned(&[]);
    case.write("sorted/000123.jpg", read(case.at("out/000000.jpg")));
    let with_results = ["out", "sorted"];
    let before = with_results.map(|folder| contents(&case.at(folder)));

    for folder in with_results {
        for mut command in [case.scan(folder), case.export("out", folder)] {
            let (_, reason) = refusal(&mut command);
            assert!(reason.contains("earlier run"), "{reason}");
        }
    }
    assert_eq!(
        with_results.map(|folder| contents(&case.at(folder))),
        before
    );

    case.write("with other files/20240101.old.txt", "notes");
    run(&mut case.scan("with other files"));
}

fn everything_a_scan_can_bring_back() -> Disk {
    let piece_bytes = |image: &[u8], pieces: usize| {
        let len = image.len() / pieces / BLOCK * BLOCK;
        assert!(len > 0, "a piece has to fill a block");
        len
    };
    let dated = Jpeg::new()
        .with_entropy_bytes(3072)
        .with_capture("Argos", "Fixture One", "2016:07:04 11:22:33", (1600, 1200))
        .build();
    let thumbnail = Jpeg::new().with_entropy_bytes(512).build();
    let with_thumbnail = Jpeg::new()
        .with_entropy_bytes(4096)
        .with_exif_thumbnail(&thumbnail)
        .build();
    let in_two = photo_jpeg(640, 480, 0x51);
    let (first, second) = in_two.split_at(piece_bytes(&in_two, 2));
    let in_three = photo_jpeg(800, 600, 0x77);
    let third = piece_bytes(&in_three, 3);
    let without_its_rest = &photo_jpeg(640, 480, 0x93)[..2 * BLOCK];

    Disk::noisy(8 << 20, 0x5EED_0005)
        .with(0x01_0000, &Jpeg::new().without_tables().build())
        .with(0x08_0000, &dated)
        .with(0x10_0000, &with_thumbnail)
        .with(0x18_0000, &png(64, 48))
        .with(0x20_0000, first)
        .with(0x28_0000, second)
        .with(0x30_0000, &in_three[..third])
        .with(0x38_0000, &in_three[third..2 * third])
        .with(0x3A_0000, &in_three[2 * third..])
        .with(0x40_0000, without_its_rest)
        .with(0x48_0000, &icon_png(32, 7))
}

#[test]
fn a_scan_brings_back_what_was_recorded() {
    const RECORDING: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/manifest.snapshot.json");

    let without_a_say_of_processors_or_clocks = ["--jobs", "1", "--reassembly-budget", "0"];
    let case = Case::of(everything_a_scan_can_bring_back());
    run(case
        .scan("out")
        .args(without_a_say_of_processors_or_clocks)
        .arg("--previews"));

    let mut manifest = case.manifest("out");
    let fields = manifest.as_object_mut().expect("an object");
    fields.remove("tool_version").expect("a version");
    fields.remove("source").expect("where the medium was");

    if std::env::var_os("ARGOS_UPDATE_SNAPSHOT").is_some() {
        let text = serde_json::to_string_pretty(&manifest).expect("JSON");
        fs::write(RECORDING, text + "\n").expect("a file to record into");
        return;
    }
    let recorded: Value = serde_json::from_slice(&read(RECORDING)).expect("JSON");
    assert_eq!(manifest, recorded);
}

mod serve {
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    use argos_engine::fixture::images::{Camera, Disk, TAKEN, icon_png, photo_jpeg, png};
    use argos_ipc::SCHEMA_VERSION;
    use serde_json::{Value, json};

    use super::{Case, argos, artifacts, photograph_and_drawing, read, run};

    #[cfg(unix)]
    use super::{LEAVE_NO_ROOM_FOR_A_PICTURE, in_a_shell_after};

    const NOT_JSON: i32 = -32700;
    const OTHER_SCHEMA: i32 = -32000;
    const NO_HANDSHAKE: i32 = -32001;
    const CANNOT_BEGIN: i32 = -32002;
    const BUSY: i32 = -32003;

    struct Engine {
        process: Child,
        input: Option<ChildStdin>,
        output: BufReader<ChildStdout>,
        last_id: u64,
        heard_before_an_answer: VecDeque<Value>,
    }

    impl Engine {
        fn after_the_handshake() -> Self {
            let mut engine = Self::start(&mut argos("serve"));
            engine.handshake(SCHEMA_VERSION);
            engine
        }

        fn start(serve: &mut Command) -> Self {
            let mut process = serve
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("the program starts");
            Self {
                input: process.stdin.take(),
                output: BufReader::new(process.stdout.take().expect("a pipe to read from")),
                process,
                last_id: 0,
                heard_before_an_answer: VecDeque::new(),
            }
        }

        fn write(&mut self, line: &str) {
            let input = self.input.as_mut().expect("the connection is open");
            writeln!(input, "{line}").expect("a program that reads calls");
        }

        fn read_from_the_pipe(&mut self) -> Value {
            let mut line = String::new();
            let read = self.output.read_line(&mut line).expect("a line of text");
            assert!(read > 0, "the engine closed its output");
            serde_json::from_str(&line).unwrap_or_else(|error| panic!("{line}: {error}"))
        }

        fn read(&mut self) -> Value {
            let earlier = self.heard_before_an_answer.pop_front();
            earlier.unwrap_or_else(|| self.read_from_the_pipe())
        }

        fn call(&mut self, method: &str, params: &Value) -> Value {
            self.last_id += 1;
            let id = self.last_id;
            let call = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            self.write(&call.to_string());
            loop {
                let message = self.read_from_the_pipe();
                if message["id"] == id {
                    return message;
                }
                self.heard_before_an_answer.push_back(message);
            }
        }

        fn handshake(&mut self, schema: u32) -> Value {
            self.call("handshake", &json!({ "schema": schema }))
        }

        fn list_devices(&mut self) -> Value {
            self.call("devices.list", &Value::Null)
        }

        fn assert_answers(&mut self) {
            let answer = self.list_devices();
            assert!(answer["result"]["devices"].is_array(), "{answer}");
        }

        fn scan(&mut self, case: &Case) -> Value {
            self.scan_with(case, [])
        }

        fn scan_with<const N: usize>(&mut self, case: &Case, other: [(&str, Value); N]) -> Value {
            let mut settings = json!({
                "source": case.image(), "out": case.at("session"),
                "filesystem": true, "carving": true, "reassembly": true,
                "triage": false, "minLongSide": 0, "previews": false,
            });
            for (name, value) in other {
                settings[name] = value;
            }
            self.call("scan.start", &settings)
        }

        fn acquire(&mut self, case: &Case) -> Value {
            let ends = json!({ "source": case.image(), "to": case.at("copy.img") });
            self.call("acquire.start", &ends)
        }

        fn cancel(&mut self) -> Value {
            self.call("scan.cancel", &Value::Null)
        }

        fn wait_for(&mut self, method: &str) -> Value {
            loop {
                let mut message = self.read();
                if message["method"] == method {
                    return message["params"].take();
                }
            }
        }

        fn read_until_finished(&mut self) -> (Vec<String>, Value) {
            let mut methods = Vec::new();
            loop {
                let mut message = self.read();
                let Some(method) = message["method"].as_str() else {
                    continue;
                };
                methods.push(method.to_owned());
                if method == "finished" {
                    return (methods, message["params"].take());
                }
            }
        }

        fn close_input(&mut self) {
            self.input = None;
        }

        #[cfg(unix)]
        fn read_to_the_end(&mut self) -> Vec<Value> {
            self.close_input();
            let rest = (&mut self.output)
                .lines()
                .map(|line| line.expect("a line of text"))
                .map(|line| serde_json::from_str(&line).expect("a message"));
            self.heard_before_an_answer.drain(..).chain(rest).collect()
        }
    }

    impl Drop for Engine {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    #[test]
    fn the_handshake_agrees_on_the_schema_before_anything_else_is_allowed() {
        let mut engine = Engine::start(&mut argos("serve"));

        let too_early = engine.list_devices();
        assert_eq!(too_early["error"]["code"], NO_HANDSHAKE, "{too_early}");

        let hello = engine.handshake(SCHEMA_VERSION);
        assert_eq!(hello["result"]["schema"], SCHEMA_VERSION);
        assert!(hello["result"]["toolVersion"].is_string());
        engine.assert_answers();
    }

    #[test]
    fn a_client_speaking_another_schema_is_turned_away_at_the_door() {
        let mut engine = Engine::start(&mut argos("serve"));

        let refused = engine.handshake(99);
        assert_eq!(refused["error"]["code"], OTHER_SCHEMA, "{refused}");
        let reason = refused["error"]["message"].as_str().expect("a message");
        let what_it_speaks = format!("speaks schema {SCHEMA_VERSION}");
        assert!(reason.contains(&what_it_speaks), "{reason}");

        let after = engine.list_devices();
        assert_eq!(after["error"]["code"], NO_HANDSHAKE, "{after}");
    }

    #[test]
    fn a_malformed_line_is_answered_rather_than_killing_the_connection() {
        let mut engine = Engine::after_the_handshake();

        engine.write("{not json at all");

        let answer = engine.read();
        assert_eq!(answer["error"]["code"], NOT_JSON, "{answer}");
        engine.assert_answers();
    }

    #[test]
    fn an_unknown_method_is_refused_without_touching_a_medium() {
        let mut engine = Engine::after_the_handshake();
        let refused = engine.call("scan.teleport", &json!({}));
        assert!(refused["error"].is_object(), "{refused}");
    }

    #[test]
    fn a_scan_over_the_wire_recovers_exactly_what_the_command_line_does() {
        let case = Case::of(photograph_and_drawing());
        run(case.scan("terminal").arg("--previews"));

        let mut engine = Engine::after_the_handshake();
        let started = engine.scan_with(&case, [("triage", true.into()), ("previews", true.into())]);
        assert!(started["result"]["source"].is_string(), "{started}");
        let (methods, account) = engine.read_until_finished();
        for unasked in ["progress", "stageBegan"] {
            assert!(methods.iter().any(|method| method == unasked), "{unasked}");
        }
        assert_eq!(account["artifacts"], 2);
        assert!(account["bytes"].as_u64().is_some_and(|bytes| bytes > 0));

        let manifests = ["terminal", "session"].map(|session| case.manifest(session));
        let [by_terminal, by_wire] = &manifests;
        for part in [
            "artifacts",
            "volumes",
            "unreadable",
            "rejected_candidates",
            "triage",
        ] {
            assert_eq!(by_terminal[part], by_wire[part], "{part}");
        }
        assert_eq!(artifacts(by_terminal).len(), 2);
        let is_labelled = |artifact: &Value| artifact["triage_label"].is_string();
        assert!(artifacts(by_terminal).iter().any(is_labelled));
        for name in ["000000.jpg", "000001.png"] {
            let [by_terminal, by_wire] =
                ["terminal", "session"].map(|session| read(case.at(session).join(name)));
            assert!(by_terminal == by_wire, "{name} differs");
        }
    }

    #[test]
    fn an_acquisition_over_the_wire_copies_the_medium_and_says_what_it_read() {
        let case = Case::of(photograph_and_drawing());
        let medium = read(case.image());
        let sectors = medium.len() / 512;
        let mut engine = Engine::after_the_handshake();

        let started = engine.acquire(&case);
        assert_eq!(started["result"]["sectors"], sectors, "{started}");
        let account = engine.wait_for("acquired");
        assert_eq!(account["recovered"], sectors);
        assert_eq!(account["unreadableRegions"], 0);
        assert_eq!(account["complete"], true);
        let copy = case.at("copy.img");
        assert!(read(&copy) == medium, "the copy is not the medium");

        engine.scan_with(&case, [("source", json!(copy))]);
        let (_, account) = engine.read_until_finished();
        assert_eq!(account["artifacts"], 2, "{account}");
    }

    #[test]
    fn one_medium_is_read_at_a_time_whichever_kind_of_read_asks() {
        let case = Case::with_a_medium_that_takes_long_to_copy();
        let mut engine = Engine::after_the_handshake();

        engine.acquire(&case);
        let refused = engine.scan(&case);
        engine.cancel();
        assert_eq!(refused["error"]["code"], BUSY, "{refused}");
        assert!(!case.at("session").exists(), "a refused scan has no folder");

        engine.wait_for("acquired");
        let started = engine.scan(&case);
        assert!(started["result"]["source"].is_string(), "{started}");
        engine.cancel();
        engine.read_until_finished();
    }

    #[cfg(unix)]
    #[test]
    fn a_scan_whose_manifest_cannot_be_read_back_still_ends() {
        const NOBODY_MAY_READ_WHAT_IT_CREATES: &str = "umask 777";

        let case = Case::of(photograph_and_drawing());
        std::fs::create_dir(case.at("session")).expect("a folder that can be read");
        let mut serve = in_a_shell_after(NOBODY_MAY_READ_WHAT_IT_CREATES, &argos("serve"));
        let mut engine = Engine::start(&mut serve);
        engine.handshake(SCHEMA_VERSION);

        engine.scan(&case);
        let heard = engine.read_to_the_end();

        let is_administrator = std::fs::read(case.at("session/manifest.json")).is_ok();
        if is_administrator {
            return;
        }
        let of_method = |method| {
            heard
                .iter()
                .filter(move |message| message["method"] == method)
        };
        let last_state = of_method("state").next_back().expect("a state");
        assert_eq!(last_state["params"]["state"], "failed", "{heard:?}");
        assert_eq!(of_method("finished").count(), 0, "{heard:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_scan_that_fails_on_the_way_says_why_and_what_it_left() {
        let photograph = photo_jpeg(640, 480, 0x5E44_0002);
        let case = Case::of(Disk::filled(1 << 20).with(10_000, &photograph));
        let mut serve = in_a_shell_after(LEAVE_NO_ROOM_FOR_A_PICTURE, &argos("serve"));
        let mut engine = Engine::start(&mut serve);
        engine.handshake(SCHEMA_VERSION);

        engine.scan(&case);

        let reason = engine.wait_for("warning")["text"].to_string();
        assert!(reason.contains("cannot write"), "{reason}");
        assert!(reason.contains("000000.jpg"), "{reason}");
        assert_eq!(engine.read()["params"]["state"], "failed");
        let account = engine.read();
        assert_eq!(account["method"], "finished", "{account}");
        assert_eq!(account["params"]["state"], "failed", "{account}");
    }

    #[test]
    fn a_reference_over_the_wire_lends_its_header() {
        let [lost, kept] =
            [2, 3].map(|seed| Camera::UNCOMMON.picture((1024, 768), TAKEN, 0x0A0F_0000 + seed));
        let second_half = &lost[lost.len() / 2..];
        let medium = Disk::noisy(4 << 20, 0x0A0F_0000_0000_0001).with(1 << 20, second_half);
        let case = Case::of(medium);
        let reference = case.write("reference.jpg", kept);
        let mut engine = Engine::after_the_handshake();

        engine.scan_with(
            &case,
            [
                ("reference", json!(reference)),
                ("filesystem", false.into()),
            ],
        );

        let (_, account) = engine.read_until_finished();
        assert_eq!(account["state"], "finished", "{account}");
        assert!(case.at("session/000000.jpg").exists(), "{account}");
    }

    #[test]
    fn a_cancelled_acquisition_reports_what_it_never_reached_as_untried_not_as_damage() {
        let case = Case::of(photograph_and_drawing());
        let mut engine = Engine::after_the_handshake();

        engine.acquire(&case);
        engine.cancel();

        let account = engine.wait_for("acquired");
        let ended_before_it_was_told_to_stop = account["complete"] == true;
        if ended_before_it_was_told_to_stop {
            assert_eq!(account["notAttempted"], 0);
            assert_eq!(account["stoppedEarly"], false);
        } else {
            assert_eq!(account["stoppedEarly"], true, "{account}");
            let not_attempted = account["notAttempted"].as_u64();
            assert!(not_attempted.is_some_and(|count| count > 0), "{account}");
            assert_eq!(account["unreadableRegions"], 0, "{account}");
        }
    }

    #[test]
    fn acquiring_onto_a_path_that_already_exists_is_refused_by_the_call() {
        let case = Case::of(photograph_and_drawing());
        let earlier = case.write("copy.img", "an earlier copy");
        let mut engine = Engine::after_the_handshake();

        let refused = engine.acquire(&case);

        assert!(refused["error"].is_object(), "{refused}");
        assert_eq!(read(&earlier), b"an earlier copy");
    }

    #[test]
    fn a_scan_that_cannot_open_its_source_fails_the_call_rather_than_the_process() {
        let case = Case::holding(&[]);
        let mut engine = Engine::after_the_handshake();

        let refused = engine.scan_with(&case, [("source", json!(case.at("missing.img")))]);

        assert_eq!(refused["error"]["code"], CANNOT_BEGIN, "{refused}");
        engine.assert_answers();
    }

    #[test]
    fn cancelling_over_the_wire_still_leaves_a_manifest_behind() {
        let case = Case::of(photograph_and_drawing());
        let mut engine = Engine::after_the_handshake();

        engine.scan(&case);
        let cancelled = engine.cancel();
        assert_eq!(cancelled["result"]["done"], true, "{cancelled}");

        let (_, account) = engine.read_until_finished();
        let state = account["state"].as_str().expect("a state");
        assert!(["cancelled", "finished"].contains(&state), "{state}");
        assert!(case.at("session/manifest.json").is_file());
    }

    #[test]
    fn a_client_that_disappears_mid_scan_still_leaves_a_manifest() {
        let case = Case::of(photograph_and_drawing());
        let mut engine = Engine::after_the_handshake();

        engine.scan(&case);
        engine.close_input();

        let status = engine.process.wait().expect("the program ends");
        assert!(status.success(), "{status}");
        assert!(case.at("session/manifest.json").is_file());
    }

    const SMALL_IMAGES: usize = 2000;

    fn many_small_images() -> Disk {
        const SPACING: usize = 4096;

        let medium = Disk::filled(SMALL_IMAGES * SPACING + 512 * 1024);
        (0..SMALL_IMAGES).fold(medium, |disk, index| {
            let sides_that_no_other_has = [8 + index % 200, 8 + index % 13];
            let [width, height] =
                sides_that_no_other_has.map(|side| u32::try_from(side).expect("a small side"));
            disk.with(64 * 1024 + index * SPACING, &png(width, height))
        })
    }

    #[test]
    fn a_client_is_never_asked_to_keep_up_with_the_report_stage() {
        let case = Case::of(many_small_images());
        let mut engine = Engine::after_the_handshake();

        engine.scan(&case);

        let (methods, account) = engine.read_until_finished();
        let artifacts = account["artifacts"].as_u64().expect("a count");
        let artifacts = usize::try_from(artifacts).expect("a small count");
        assert!(artifacts > SMALL_IMAGES / 2, "{artifacts}");
        let count = |method: &str| methods.iter().filter(|other| *other == method).count();
        let figures = count("progress") + count("stored");
        assert!(figures < artifacts / 4, "{figures} for {artifacts}");
        assert!(count("stored") > 0, "{methods:?}");
    }

    #[test]
    fn a_paused_scan_says_so_and_goes_on_when_told() {
        let case = Case::of(many_small_images());
        let mut engine = Engine::after_the_handshake();

        engine.scan(&case);
        let asked = engine.call("scan.pause", &Value::Null);
        assert_eq!(asked["result"]["done"], true, "{asked}");
        for state in ["running", "paused"] {
            assert_eq!(engine.wait_for("state")["state"], state);
        }
        engine.call("scan.resume", &Value::Null);
        assert_eq!(engine.wait_for("state")["state"], "running");

        let (_, account) = engine.read_until_finished();
        assert_eq!(account["state"], "finished", "{account}");
        let artifacts = account["artifacts"].as_u64().expect("a count");
        assert!(artifacts > SMALL_IMAGES as u64 / 2, "{account}");
    }

    #[test]
    fn the_final_account_never_reports_an_unwritten_artifact_as_recovered() {
        let icons = (0..8).map(|seed| icon_png(96, seed));
        let medium = icons
            .chain([photo_jpeg(96, 96, 0x1234)])
            .enumerate()
            .fold(Disk::noisy(2 << 20, 0x5EED_0F0F), |disk, (index, image)| {
                disk.with(64 * 1024 + index * 96 * 1024, &image)
            });
        let case = Case::of(medium);
        let mut engine = Engine::after_the_handshake();

        engine.scan_with(
            &case,
            [("triage", true.into()), ("minLongSide", 300.into())],
        );

        let (_, account) = engine.read_until_finished();
        let manifest = case.manifest("session");
        let (written, omitted): (Vec<_>, Vec<_>) = artifacts(&manifest)
            .iter()
            .partition(|record| record["written"] == true);
        assert!(!omitted.is_empty(), "{manifest}");
        assert_eq!(account["artifacts"], written.len(), "{account}");
        assert_eq!(account["omitted"], omitted.len(), "{account}");
        let lengths = written.iter().map(|record| record["length"].as_u64());
        let stored: Option<u64> = lengths.sum();
        assert_eq!(account["bytes"].as_u64(), stored, "{account}");
    }
}

mod same_as_the_baseline {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::fmt::Write as _;
    use std::fs;
    use std::io::{BufRead, BufReader, Write as _};
    use std::num::NonZeroUsize;
    use std::ops::Range;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use argos_engine::carve::BLOCK_BYTES as BLOCK;
    use argos_engine::fixture::images::{Camera, Disk, Noise, TAKEN};
    use argos_engine::fixture::volumes::{
        APFS_BLOCK, APFS_DATA_AT, BTRFS_DATA_AT, BTRFS_NODE, BTRFS_SUPERBLOCK_AT, FatVolume,
        FilePlan, NTFS_CREATED, SECTOR, apfs_container, btrfs_volume, exfat_checksum, ext4_volume,
        gpt_image, ntfs_file_name, ntfs_index_buffer, ntfs_volume, update_apfs_checksum,
        update_btrfs_checksum,
    };
    use serde_json::Value;

    use super::{Case, TAKEN_JUST_BEFORE_NTFS_CREATED, contents, everything_a_scan_can_bring_back};

    const VOLUME: usize = 3 << 20;
    const IMAGES: usize = 10;
    const IMAGE_SPACING: usize = 0x08_0000;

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
        case.write("medium.map", map_with_a_hole_per_volume(volumes.len()));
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

        let mut edited =
            Camera::COMPACT.picture((320, 240), TAKEN_JUST_BEFORE_NTFS_CREATED, 0x5E56);
        let (fields, _) = edited.as_chunks_mut::<2>();
        let tag = fields.iter_mut().find(|field| **field == DATE_TAKEN);
        *tag.expect("the field of a date") = DATE_CHANGED;
        let listed = ntfs_file_name("beach.jpg", NTFS_CREATED, edited.len() as u64);
        let index = ntfs_index_buffer(&[(900, listed)], &[]);
        everything_a_scan_can_bring_back()
            .with(IMAGES * IMAGE_SPACING, &edited)
            .with((IMAGES + 1) * IMAGE_SPACING, &index)
    }

    fn photographs() -> Disk {
        let shots = [(0, 0), (2, 0)]
            .map(|moved| Camera::PHONE.picture_moved((1024, 768), TAKEN, 0x5C0E_0000, moved));
        let [(first, rest), (second, last)] =
            shots.each_ref().map(|shot| shot.split_at(33 * BLOCK));
        let whole = Camera::UNCOMMON.picture((1024, 768), TAKEN, 0x6E50);
        let without_header = Camera::UNCOMMON.picture((1024, 768), TAKEN, 0x6E4F);
        let with_a_hole = Camera::COMPACT.picture((1024, 768), TAKEN, 0x6E52);
        let hole = with_a_hole.len() / 2 / BLOCK;

        let pieces: [(usize, &[u8]); 8] = [
            (4, first),
            (37, second),
            (37 + second.len().div_ceil(BLOCK), rest),
            (200, last),
            (400, &whole),
            (800, &without_header[5 * BLOCK..]),
            (1200, &with_a_hole[..hole * BLOCK]),
            (1200 + hole + 4, &with_a_hole[(hole + 4) * BLOCK..]),
        ];
        let noise = Disk::noisy(10 << 20, 0x5EED_0010);
        pieces.into_iter().fold(noise, |disk, (block, piece)| {
            disk.with(block * BLOCK, piece)
        })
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
        case.write("kept.jpg", photograph);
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
        fs::create_dir(&results).expect("an empty folder");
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
            let entries = fs::read_dir(&folder).expect("a folder");
            let paths = entries.map(|entry| entry.expect("an entry").path());
            folders.extend(paths.filter(|path| path.is_dir()));
        }
        outcome.extend(files);
        fs::remove_dir_all(results).expect("a folder of this test");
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
        let output = engine.stdout.take().expect("a pipe to read from");
        let mut messages = BufReader::new(output)
            .lines()
            .map(|line| line.expect("text"));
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
