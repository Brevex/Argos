#![cfg(target_os = "linux")]

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use argos_engine::fixture::images::{Disk, noisy_png, photo_jpeg};
use serde_json::Value;
use tempfile::TempDir;

const VOLUME_BYTES: u64 = 128 << 20;
const SECTOR: usize = 512;

const KEPT: &str = "keep this one.jpg";
const SCREENSHOT: &str = "DCIM/screenshot.png";

const PATHS_AND_WIDTHS: [(&str, u16); 10] = [
    (KEPT, 640),
    ("IMG_0042.JPG", 960),
    ("beach.jpg", 640),
    ("childhood birthday party 1998.jpg", 1600),
    ("férias de natal.jpg", 800),
    ("small.jpg", 320),
    (SCREENSHOT, 240),
    ("DCIM/100CANON/IMG_0001.JPG", 640),
    ("DCIM/100CANON/IMG_0002.JPG", 720),
    ("DCIM/100CANON/a long name for a photograph.jpeg", 800),
];

struct System {
    mount_type: &'static str,
    mount_options: &'static str,
    mkfs: &'static [&'static str],
    keeps_names_of_deleted: bool,
}

const SYSTEMS: [System; 8] = [
    System {
        mount_type: "ext4",
        mount_options: "loop",
        mkfs: &["mkfs.ext4", "-q", "-F", "-E", "nodiscard"],
        keeps_names_of_deleted: true,
    },
    System {
        mount_type: "ntfs3",
        mount_options: "loop",
        mkfs: &["mkfs.ntfs", "-Q", "-F", "-q"],
        keeps_names_of_deleted: false,
    },
    System {
        mount_type: "ntfs-3g",
        mount_options: "loop",
        mkfs: &["mkfs.ntfs", "-Q", "-F", "-q"],
        keeps_names_of_deleted: true,
    },
    System {
        mount_type: "vfat",
        mount_options: "loop,utf8",
        mkfs: &["mkfs.vfat", "-F", "32"],
        keeps_names_of_deleted: true,
    },
    System {
        mount_type: "vfat",
        mount_options: "loop,utf8",
        mkfs: &["mkfs.vfat", "-F", "16"],
        keeps_names_of_deleted: true,
    },
    System {
        mount_type: "vfat",
        mount_options: "loop,utf8",
        mkfs: &["mkfs.vfat", "-F", "12"],
        keeps_names_of_deleted: true,
    },
    System {
        mount_type: "exfat",
        mount_options: "loop",
        mkfs: &["mkfs.exfat"],
        keeps_names_of_deleted: true,
    },
    System {
        mount_type: "btrfs",
        mount_options: "loop,nodiscard",
        mkfs: &["mkfs.btrfs", "-q", "-K", "-f"],
        keeps_names_of_deleted: true,
    },
];

impl System {
    fn mounted_as(mount_type: &str) -> &'static Self {
        let system = SYSTEMS
            .iter()
            .find(|system| system.mount_type == mount_type);
        system.expect(mount_type)
    }

    fn description(&self) -> String {
        format!("{} by {}", self.mount_type, self.mkfs.join(" "))
    }
}

fn run(program: &mut Command) {
    let output = program
        .output()
        .unwrap_or_else(|error| panic!("{program:?}: {error}"));
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{program:?}: {said}");
}

fn sync() {
    run(&mut Command::new("sync"));
}

struct Mount(PathBuf);

impl Drop for Mount {
    fn drop(&mut self) {
        let status = Command::new("umount").arg(&self.0).status();
        let is_unmounted = status.is_ok_and(|status| status.success());
        let path = self.0.display();
        assert!(is_unmounted || thread::panicking(), "{path} stays mounted");
    }
}

struct Volume(TempDir);

impl Volume {
    fn of(system: &System) -> Self {
        let volume = Self::blank(VOLUME_BYTES);
        volume.format(system, &[]);
        volume
    }

    fn blank(len: u64) -> Self {
        let volume = Self(tempfile::tempdir().expect("a temporary folder"));
        File::create(volume.image())
            .and_then(|image| image.set_len(len))
            .expect("room for a volume");
        volume
    }

    fn image(&self) -> PathBuf {
        self.0.path().join("volume.img")
    }

    fn format(&self, system: &System, more_options: &[&OsStr]) {
        let [program, options @ ..] = system.mkfs else {
            panic!("{} has no program", system.mount_type)
        };
        let mut mkfs = Command::new(program);
        run(mkfs.args(options).args(more_options).arg(self.image()));
    }

    fn format_without_a_mount<'a>(
        &self,
        system: &System,
        photos: impl IntoIterator<Item = &'a Photo>,
    ) {
        let folder = tempfile::tempdir().expect("a folder for the photographs");
        let photos: Vec<&Photo> = photos.into_iter().collect();
        for photo in &photos {
            photo.write(folder.path());
        }
        let with_the_folder =
            |option: &str| self.format(system, &[option.as_ref(), folder.path().as_ref()]);
        match system.mount_type {
            "ext4" => with_the_folder("-d"),
            "btrfs" => with_the_folder("--rootdir"),
            "ntfs3" => {
                self.format(system, &[]);
                for Photo { path, .. } in photos {
                    let mut copy = Command::new("ntfscp");
                    copy.env("LC_ALL", "C.UTF-8").arg("-q").arg(self.image());
                    run(copy.arg(folder.path().join(path)).arg(path));
                }
            }
            other => panic!("nothing here fills {other}"),
        }
    }

    fn mounted(&self, system: &System, act: impl FnOnce(&Path)) {
        let at = self.0.path().join("mounted");
        fs::create_dir_all(&at).expect("a folder to mount on");
        let mut mount = Command::new("mount");
        mount.args(["-t", system.mount_type, "-o", system.mount_options]);
        run(mount.arg(self.image()).arg(&at));
        let mount = Mount(at);
        act(&mount.0);
        sync();
    }

    fn not_written_over<'a>(&self, photos: &'a [Photo]) -> Vec<&'a Photo> {
        let image = fs::read(self.image()).expect("the volume");
        let sectors: HashSet<_> = image.as_chunks::<SECTOR>().0.iter().collect();
        photos
            .iter()
            .filter(|photo| {
                let (of_the_photo, _) = photo.bytes.as_chunks::<SECTOR>();
                of_the_photo.iter().all(|sector| sectors.contains(sector))
            })
            .collect()
    }

    fn scan(&self, options: &[&str]) -> Vec<Artifact> {
        let session = tempfile::tempdir_in(self.0.path()).expect("a folder for the session");
        let mut scan = Command::new(env!("CARGO_BIN_EXE_argos"));
        scan.arg("scan").arg(self.image());
        scan.arg("--out").arg(session.path());
        run(scan.args(["--min-long-side", "0"]).args(options));

        let manifest = fs::read(session.path().join("manifest.json")).expect("a manifest");
        let manifest: Value = serde_json::from_slice(&manifest).expect("JSON");
        assert_formatted_during_this_test(list(&manifest["volumes"]));
        list(&manifest["artifacts"])
            .iter()
            .map(|record| self.read_artifact(record, session.path()))
            .collect()
    }

    fn read_artifact(&self, record: &Value, session: &Path) -> Artifact {
        let text = |field: &str| record[field].as_str().map(str::to_owned);
        let file = session.join(text("name").expect("a file name"));
        Artifact {
            bytes: fs::read(file).expect("a file of the session"),
            name: text("recovered_name"),
            folder: text("recovered_folder"),
            is_dated: record["modified_unix"].is_i64(),
            is_from_metadata: record["stage"] == "filesystem",
            share: match record["confidence"].as_str().expect("a tier") {
                "partial-or-thumbnail" => Share::UpToWhereItStopsDecoding,
                "rebuilt" | "grafted" => Share::PiecesOnTheVolume(
                    list(&record["extents"])
                        .iter()
                        .map(|extent| self.read_extent(extent))
                        .collect(),
                ),
                _ => Share::Whole,
            },
        }
    }

    fn read_extent(&self, extent: &Value) -> Vec<u8> {
        let number = |field: &str| extent[field].as_u64().expect("a number");
        let mut bytes = vec![0; usize::try_from(number("length")).expect("a length")];
        File::open(self.image())
            .and_then(|image| image.read_exact_at(&mut bytes, number("offset")))
            .expect("an extent inside the volume");
        bytes
    }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().expect("a list")
}

enum Share {
    Whole,
    UpToWhereItStopsDecoding,
    PiecesOnTheVolume(Vec<Vec<u8>>),
}

struct Artifact {
    bytes: Vec<u8>,
    name: Option<String>,
    folder: Option<String>,
    is_dated: bool,
    is_from_metadata: bool,
    share: Share,
}

struct Photo {
    path: String,
    bytes: Vec<u8>,
}

impl Photo {
    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    fn in_the_root(self) -> Self {
        let path = self.name().to_owned();
        Self { path, ..self }
    }

    fn is_called(&self, name: &str) -> bool {
        let own = self.name();
        let is_deleted_from_fat =
            own.len() == name.len() && name.starts_with('_') && own[1..] == name[1..];
        let is_short_name_of_fat = own.to_ascii_uppercase() == name;
        own == name || is_deleted_from_fat || is_short_name_of_fat
    }

    fn is_in(&self, folder: &str) -> bool {
        let own = self.path.rsplit_once('/').map_or("", |(own, _)| own);
        let own = format!("/{own}");
        let is_known_from_the_root = folder.starts_with('/');
        own == folder || !is_known_from_the_root && own.ends_with(&format!("/{folder}"))
    }

    fn is_source_of(&self, artifact: &Artifact) -> bool {
        match &artifact.share {
            Share::Whole => self.bytes == artifact.bytes,
            Share::UpToWhereItStopsDecoding => {
                self.bytes.get(..SECTOR) == artifact.bytes.get(..SECTOR)
            }
            Share::PiecesOnTheVolume(pieces) => self.has_in_this_order(pieces),
        }
    }

    fn has_in_this_order(&self, pieces: &[Vec<u8>]) -> bool {
        let mut rest = self.bytes.as_slice();
        pieces.iter().all(|piece| {
            let Some(at) = rest.windows(piece.len()).position(|place| place == piece) else {
                return false;
            };
            rest = &rest[at + piece.len()..];
            true
        })
    }

    fn write(&self, root: &Path) {
        let path = root.join(&self.path);
        let folder = path.parent().expect("a folder");
        fs::create_dir_all(folder).expect("a folder on the volume");
        fs::write(path, &self.bytes).expect("room on the volume");
    }

    fn find_whole<'a>(&self, artifacts: &'a [Artifact], case: &str) -> &'a Artifact {
        let path = &self.path;
        let mut whole = artifacts.iter().filter(|found| found.bytes == self.bytes);
        let first = whole.next();
        assert!(whole.next().is_none(), "{path} came back twice from {case}");
        first.unwrap_or_else(|| panic!("{path} did not come back from {case}"))
    }
}

fn photos(batch: u64) -> Vec<Photo> {
    (batch * 100..)
        .zip(PATHS_AND_WIDTHS)
        .map(|(seed, (path, width))| Photo {
            path: path.to_owned(),
            bytes: if path == SCREENSHOT {
                noisy_png(width.into(), 180, seed)
            } else {
                photo_jpeg(width, width / 4 * 3, seed)
            },
        })
        .collect()
}

fn photos_at(paths: impl IntoIterator<Item = String>, batch: u64) -> Vec<Photo> {
    photos(batch)
        .into_iter()
        .zip(paths)
        .map(|(photo, path)| Photo { path, ..photo })
        .collect()
}

fn assert_nothing_is_invented<'a>(
    artifacts: &[Artifact],
    photos: impl IntoIterator<Item = &'a Photo>,
    case: &str,
) {
    let photos: Vec<&Photo> = photos.into_iter().collect();
    for artifact in artifacts {
        let (name, folder) = (artifact.name.as_deref(), artifact.folder.as_deref());
        let source = photos.iter().find(|photo| photo.is_source_of(artifact));
        let photo = source.unwrap_or_else(|| {
            let len = artifact.bytes.len();
            panic!("{case}: {len} bytes, called {name:?}, are no photograph")
        });
        let path = &photo.path;
        let is_its_name = name.is_none_or(|name| photo.is_called(name));
        assert!(is_its_name, "{case}: {path} is called {name:?}");
        let is_its_folder = folder.is_none_or(|folder| photo.is_in(folder));
        assert!(is_its_folder, "{case}: {path} is in {folder:?}");
    }
}

fn assert_deleted_are_found_by_metadata(
    artifacts: &[Artifact],
    not_written_over: &[&Photo],
    system: &System,
) {
    let system_name = system.description();
    let count = not_written_over.len();
    assert!(count > 7, "{system_name} left {count} of 10");
    for photo in not_written_over.iter().filter(|photo| photo.path != KEPT) {
        let found = photo.find_whole(artifacts, &system_name);
        let case = format!("{} on {system_name}", photo.path);
        assert!(found.is_from_metadata, "{case}");
        assert!(
            found.name.is_some() || !system.keeps_names_of_deleted,
            "{case}"
        );
    }
}

fn assert_formatted_during_this_test(volumes: &[Value]) {
    const LONGER_THAN_A_TEST_TAKES: u64 = 3600;

    let since_1970 = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = since_1970.expect("a clock").as_secs();
    for volume in volumes {
        let kind = volume["kind"].as_str().expect("a kind");
        let has_to_say_when =
            ["ntfs", "ext4", "btrfs"].contains(&kind) && volume["origin"] == "current";
        let is_right = match volume["formatted_unix"].as_u64() {
            Some(formatted) => (now - LONGER_THAN_A_TEST_TAKES..=now).contains(&formatted),
            None => !has_to_say_when,
        };
        assert!(is_right, "at {now}: {volume}");
    }
}

fn fill_with_numbered_files(folder: &Path, len: usize) -> usize {
    let content = Disk::noisy(len, 0x0005_EED0).into_bytes();
    let mut count = 0;
    while fs::write(folder.join(count.to_string()), &content).is_ok() {
        count += 1;
    }
    count
}

fn leave_room_only_between_files(root: &Path) {
    let others = root.join("others");
    fs::create_dir(&others).expect("a folder on the volume");
    let count = fill_with_numbered_files(&others, 24 * 1024);
    sync();
    for number in (1..count).step_by(2) {
        fs::remove_file(others.join(number.to_string())).expect("a file on the volume");
    }
    sync();
}

fn write(photos: &[Photo], root: &Path) {
    for photo in photos {
        photo.write(root);
    }
}

fn delete_all_but_the_kept(photos: &[Photo], root: &Path) {
    for photo in photos.iter().filter(|photo| photo.path != KEPT) {
        fs::remove_file(root.join(&photo.path)).expect("a file on the volume");
    }
}

#[test]
#[ignore = "mounts image files, which only the administrator can"]
fn deleted_photographs_come_back_with_their_names() {
    let photos = photos(1);
    for system in &SYSTEMS {
        let volume = Volume::of(system);
        volume.mounted(system, |root| {
            let notes = Disk::noisy(1 << 20, 0x0005_EED1).into_bytes();
            for (index, note) in notes.chunks(32_768).enumerate() {
                fs::write(root.join(format!("note {index}.txt")), note).expect("room");
            }
            write(&photos, root);
        });
        volume.mounted(system, |root| {
            delete_all_but_the_kept(&photos, root);
            sync();
            fs::remove_dir_all(root.join("DCIM")).expect("a folder on the volume");
        });

        let artifacts = volume.scan(&[]);

        let case = system.description();
        assert_nothing_is_invented(&artifacts, &photos, &case);
        let not_written_over = volume.not_written_over(&photos);
        assert_deleted_are_found_by_metadata(&artifacts, &not_written_over, system);
        let kept = photos[0].find_whole(&artifacts, &case);
        assert!(!kept.is_from_metadata, "it exists on {case}");
    }
}

#[test]
#[ignore = "mounts image files, which only the administrator can"]
fn photographs_that_lay_in_pieces_come_back_whole() {
    let photos = photos(2);
    for system in &SYSTEMS {
        let volume = Volume::of(system);
        volume.mounted(system, |root| {
            leave_room_only_between_files(root);
            write(&photos, root);
        });
        volume.mounted(system, |root| delete_all_but_the_kept(&photos, root));

        let artifacts = volume.scan(&[]);

        assert_nothing_is_invented(&artifacts, &photos, &system.description());
        let not_written_over = volume.not_written_over(&photos);
        assert_deleted_are_found_by_metadata(&artifacts, &not_written_over, system);
    }
}

#[test]
#[ignore = "mounts image files, which only the administrator can"]
fn a_place_that_two_photographs_had_is_that_of_the_last() {
    let old = photos(3);
    let new = photos_at((0..10).map(|number| format!("new {number}.jpg")), 4);
    let leave_only_the_room_of_the_old = |root: &Path| {
        write(&old, root);
        sync();
        fill_with_numbered_files(root, 1 << 20);
        delete_all_but_the_kept(&old, root);
    };
    let write_and_delete_the_new = |root: &Path| {
        let has_room = |photo: &&Photo| fs::write(root.join(&photo.path), &photo.bytes).is_ok();
        let written: Vec<_> = new.iter().take_while(has_room).collect();
        sync();
        for photo in written {
            fs::remove_file(root.join(&photo.path)).expect("a file on the volume");
        }
    };

    for system in &SYSTEMS {
        let volume = Volume::of(system);
        volume.mounted(system, leave_only_the_room_of_the_old);
        volume.mounted(system, write_and_delete_the_new);

        let artifacts = volume.scan(&["--no-reassemble"]);

        let case = system.description();
        assert_nothing_is_invented(&artifacts, old.iter().chain(&new), &case);
        let not_written_over = volume.not_written_over(&new);
        assert!(!not_written_over.is_empty(), "{case} left none");
        for photo in not_written_over {
            photo.find_whole(&artifacts, &case);
        }
    }
}

#[test]
#[ignore = "mounts image files, which only the administrator can"]
fn photographs_come_back_after_another_system_was_formatted_over_them() {
    const MORE_THAN_A_FORMAT_WRITES_BEFORE_THE_MIDDLE: usize = 30 << 20;

    let photos = photos(5);
    for system in &SYSTEMS {
        let volume = Volume::of(system);
        volume.mounted(system, |root| {
            let zeros = vec![0; MORE_THAN_A_FORMAT_WRITES_BEFORE_THE_MIDDLE];
            fs::write(root.join("first"), zeros).expect("room on the volume");
            sync();
            write(&photos, root);
        });
        let used = fs::read(volume.image()).expect("the volume");
        for other in SYSTEMS.iter().filter(|other| other.mkfs != system.mkfs) {
            fs::write(volume.image(), &used).expect("room for the volume");
            volume.format(other, &[]);

            let artifacts = volume.scan(&["--no-reassemble"]);

            let case = format!("{} under {}", system.description(), other.description());
            assert_nothing_is_invented(&artifacts, &photos, &case);
            let not_written_over = volume.not_written_over(&photos);
            let count = not_written_over.len();
            assert!(count > 5, "{case} left {count} of 10");
            for photo in not_written_over {
                photo.find_whole(&artifacts, &case);
            }
        }
    }
}

#[test]
#[ignore = "mounts image files, which only the administrator can"]
fn btrfs_photographs_come_back_after_a_snapshot_and_a_balance() {
    let system = System::mounted_as("btrfs");
    let btrfs = |command: &[&str], paths: &[&Path]| {
        run(Command::new("btrfs").args(command).args(paths));
    };
    let photos = photos(6);
    let volume = Volume::of(system);
    volume.mounted(system, |root| {
        let [home, snapshot] = &["home", "snapshot"].map(|name| root.join(name));
        btrfs(&["subvolume", "create"], &[home]);
        write(&photos, home);
        sync();
        btrfs(&["subvolume", "snapshot"], &[home, snapshot]);
        delete_all_but_the_kept(&photos, home);
        sync();
        btrfs(&["subvolume", "delete"], &[snapshot]);
        btrfs(&["subvolume", "sync"], &[root]);
        btrfs(&["balance", "start", "-f", "-m"], &[root]);
    });

    let artifacts = volume.scan(&[]);

    assert_nothing_is_invented(&artifacts, &photos, "btrfs");
    let not_written_over = volume.not_written_over(&photos);
    assert_deleted_are_found_by_metadata(&artifacts, &not_written_over, system);
    let kept = photos[0].find_whole(&artifacts, "btrfs");
    assert!(!kept.is_from_metadata, "it exists in a subvolume");
}

#[test]
#[ignore = "needs the programs that make file systems"]
fn windows_leaves_the_names_of_what_a_disk_had() {
    const BTRFS_SUPERBLOCK_COPY_IS_NOT_IN_THE_MIDDLE: u64 = 2 * VOLUME_BYTES;

    let under_those_of_today = photos_at((1..=5).map(|number| format!("{number}.jpg")), 7);
    let today = photos_at(["today.jpg", "and another.jpg"].map(str::to_owned), 9);
    for before in ["ntfs3", "ext4", "btrfs"] {
        let mut old = photos(8);
        if before == "ntfs3" {
            old = old.into_iter().map(Photo::in_the_root).collect();
        }
        let first_life = || under_those_of_today.iter().chain(&old);
        let volume = Volume::blank(BTRFS_SUPERBLOCK_COPY_IS_NOT_IN_THE_MIDDLE);
        volume.format_without_a_mount(System::mounted_as(before), first_life());
        volume.format_without_a_mount(System::mounted_as("ntfs3"), &today);

        let artifacts = volume.scan(&[]);

        assert_nothing_is_invented(&artifacts, first_life().chain(&today), before);
        let not_written_over = volume.not_written_over(&old);
        let count = not_written_over.len();
        assert!(count > 5, "{before} left {count} of 10");
        for photo in not_written_over {
            let found = photo.find_whole(&artifacts, before);
            let case = format!("{} on {before}", photo.path);
            assert!(found.name.is_some() && found.is_dated, "{case}");
            let is_from_the_root = |folder: &str| folder.starts_with('/');
            assert!(
                found.folder.as_deref().is_some_and(is_from_the_root),
                "{case}"
            );
        }
        for photo in &today {
            let found = photo.find_whole(&artifacts, before);
            assert_eq!(found.name, None, "it exists on {before}");
        }
    }
}
