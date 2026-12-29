//! What comes back from volumes that Linux wrote.
//!
//! The other tests read volumes that `argos_engine::fixture` builds. It follows
//! the same descriptions of the formats as the readers do, so it cannot tell
//! what both have wrong. These format an ordinary file, mount it, and use it as
//! a person does.
//!
//! Only the administrator can mount, so these run when they are asked for:
//!
//! ```sh
//! cargo test --config "target.'cfg(unix)'.runner='sudo'" \
//!     -p argos --test real_volumes -- --ignored
//! ```
//!
//! They need `btrfs-progs`, `dosfstools`, `exfatprogs` and `ntfs-3g`. There is no
//! APFS here, because Linux cannot write it without a driver from elsewhere.
//!
//! The one about Windows mounts nothing, and so runs for anybody:
//!
//! ```sh
//! cargo test -p argos --test real_volumes -- --ignored windows
//! ```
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

/// Bytes of a volume. No system here makes a much smaller one.
const VOLUME_BYTES: u64 = 128 << 20;

const SECTOR: usize = 512;

/// The one photograph that nobody deletes.
const KEPT: &str = "keep this one.jpg";

/// The one that is a PNG.
const SCREENSHOT: &str = "DCIM/screenshot.png";

/// A file system, and the program that writes it.
struct System {
    /// What `mount` calls it.
    kind: &'static str,
    options: &'static str,
    /// Formats the file whose path follows. What the file has stays in it, as
    /// it does on a disk that knows no TRIM.
    format: &'static [&'static str],
    /// Whether the name of a file stays on the volume when it is deleted.
    keeps_names: bool,
}

const SYSTEMS: [System; 8] = [
    System {
        kind: "ext4",
        options: "loop",
        format: &["mkfs.ext4", "-q", "-F", "-E", "nodiscard"],
        keeps_names: true,
    },
    System {
        kind: "ntfs3",
        options: "loop",
        format: &["mkfs.ntfs", "-Q", "-F", "-q"],
        keeps_names: false,
    },
    System {
        kind: "ntfs-3g",
        options: "loop",
        format: &["mkfs.ntfs", "-Q", "-F", "-q"],
        keeps_names: true,
    },
    System {
        kind: "vfat",
        options: "loop,utf8",
        format: &["mkfs.vfat", "-F", "32"],
        keeps_names: true,
    },
    System {
        kind: "vfat",
        options: "loop,utf8",
        format: &["mkfs.vfat", "-F", "16"],
        keeps_names: true,
    },
    System {
        kind: "vfat",
        options: "loop,utf8",
        format: &["mkfs.vfat", "-F", "12"],
        keeps_names: true,
    },
    System {
        kind: "exfat",
        options: "loop",
        format: &["mkfs.exfat"],
        keeps_names: true,
    },
    System {
        kind: "btrfs",
        options: "loop,nodiscard",
        format: &["mkfs.btrfs", "-q", "-K", "-f"],
        keeps_names: true,
    },
];

impl System {
    /// The first of those that `mount` calls `kind`.
    fn of(kind: &str) -> &'static Self {
        let mut systems = SYSTEMS.iter();
        systems.find(|system| system.kind == kind).expect(kind)
    }

    /// What tells it from the others in a message.
    fn name(&self) -> String {
        format!("{} by {}", self.kind, self.format.join(" "))
    }
}

/// Runs what has to succeed.
fn run(program: &mut Command) {
    let output = program.output();
    let output = output.unwrap_or_else(|error| panic!("{program:?}: {error}"));
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{program:?}: {said}");
}

/// Has the systems write what they still hold in memory.
fn sync() {
    run(&mut Command::new("sync"));
}

/// An image file with a volume in it.
struct Volume(TempDir);

impl Volume {
    fn of(system: &System) -> Self {
        let volume = Self::blank(VOLUME_BYTES);
        volume.format(system);
        volume
    }

    fn blank(len: u64) -> Self {
        let volume = Self(tempfile::tempdir().expect("a temporary folder"));
        let image = File::create(volume.image()).expect("an image file");
        image.set_len(len).expect("room for a volume");
        volume
    }

    fn image(&self) -> PathBuf {
        self.0.path().join("volume.img")
    }

    fn format(&self, system: &System) {
        self.format_with(system, &[]);
    }

    fn format_with(&self, system: &System, more: &[&OsStr]) {
        let [program, options @ ..] = system.format else {
            panic!("{} has no program", system.kind)
        };
        run(Command::new(program)
            .args(options)
            .args(more)
            .arg(self.image()));
    }

    /// Formats the volume with the `photos` on it, which is not mounted for that.
    fn format_holding<'a>(&self, system: &System, photos: impl Iterator<Item = &'a Photo>) {
        let folder = tempfile::tempdir().expect("a folder for the photographs");
        let photos: Vec<_> = photos.inspect(|photo| photo.write(folder.path())).collect();
        let with_folder = |option: &str| {
            self.format_with(system, &[OsStr::new(option), folder.path().as_os_str()]);
        };
        match system.kind {
            "ext4" => with_folder("-d"),
            "btrfs" => with_folder("--rootdir"),
            "ntfs3" => {
                self.format(system);
                for photo in photos {
                    // It makes no folders.
                    let mut copy = Command::new("ntfscp");
                    copy.env("LC_ALL", "C.UTF-8").arg("-q").arg(self.image());
                    run(copy.arg(folder.path().join(photo.path)).arg(photo.path));
                }
            }
            kind => panic!("nothing here fills {kind}"),
        }
    }

    /// Lets `act` use the volume. Afterwards everything is on it.
    fn mounted(&self, system: &System, act: impl FnOnce(&Path)) {
        /// Unmounts also when a test fails.
        struct Mounted(PathBuf);

        impl Drop for Mounted {
            fn drop(&mut self) {
                let ended = Command::new("umount").arg(&self.0).status();
                let is_free = ended.is_ok_and(|status| status.success());
                assert!(
                    is_free || thread::panicking(),
                    "{} stays mounted",
                    self.0.display()
                );
            }
        }

        let at = self.0.path().join("mounted");
        fs::create_dir_all(&at).expect("a folder to mount on");
        let how = ["-t", system.kind, "-o", system.options];
        run(Command::new("mount").args(how).arg(self.image()).arg(&at));
        let mounted = Mounted(at);
        act(&mounted.0);
        sync();
    }

    /// Those of the `photos` that are still in the volume, wherever that is.
    /// What a system writes about itself can take the place of a deleted file.
    fn left<'a>(&self, photos: &'a [Photo]) -> Vec<&'a Photo> {
        let image = fs::read(self.image()).expect("the volume");
        let sectors: HashSet<_> = image.as_chunks::<SECTOR>().0.iter().collect();
        let is_left = |photo: &&Photo| {
            let (whole, _) = photo.bytes.as_chunks::<SECTOR>();
            whole.iter().all(|sector| sectors.contains(sector))
        };
        photos.iter().filter(is_left).collect()
    }

    /// Everything that a scan of the volume brings back.
    fn scan(&self, options: &[&str]) -> Vec<Artifact> {
        let session = tempfile::tempdir_in(self.0.path()).expect("a folder for the session");
        let mut scan = Command::new(env!("CARGO_BIN_EXE_argos"));
        scan.arg("scan").arg(self.image());
        scan.arg("--out").arg(session.path());
        run(scan.args(["--min-long-side", "0"]).args(options));

        let read = |name: &str| fs::read(session.path().join(name)).expect("a file of the session");
        let manifest: Value = serde_json::from_slice(&read("manifest.json")).expect("JSON");
        assert_formatted(manifest["volumes"].as_array().expect("a list"));
        let artifacts = manifest["artifacts"].as_array().expect("a list");
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let image = File::open(self.image()).expect("the volume");
        let on_volume = |extent: &Value| {
            let number = |key: &str| extent[key].as_u64().expect("a number");
            let mut bytes = vec![0; usize::try_from(number("length")).expect("a length")];
            let read = image.read_exact_at(&mut bytes, number("offset"));
            read.expect("an extent inside the volume");
            bytes
        };
        artifacts
            .iter()
            .map(|artifact| Artifact {
                bytes: read(artifact["name"].as_str().expect("a file name")),
                name: text(&artifact["recovered_name"]),
                folder: text(&artifact["recovered_folder"]),
                is_dated: artifact["modified_unix"].is_i64(),
                is_from_metadata: artifact["stage"] == "filesystem",
                share: match artifact["confidence"].as_str().expect("a tier") {
                    "partial-or-thumbnail" => Share::Beginning,
                    "rebuilt" | "grafted" => {
                        let extents = artifact["extents"].as_array().expect("a list");
                        Share::Pieces(extents.iter().map(on_volume).collect())
                    }
                    _ => Share::Whole,
                },
            })
            .collect()
    }
}

struct Artifact {
    bytes: Vec<u8>,
    name: Option<String>,
    folder: Option<String>,
    is_dated: bool,
    is_from_metadata: bool,
    share: Share,
}

/// How much of a photograph an artifact is.
enum Share {
    Whole,
    Beginning,
    /// What is left of it around what was written over, as the volume has it. The
    /// artifact has other bytes: grey for what is gone, and perhaps the header of
    /// another photograph.
    Pieces(Vec<Vec<u8>>),
}

/// A photograph, and where it is on a volume.
struct Photo {
    path: &'static str,
    bytes: Vec<u8>,
}

impl Photo {
    fn name(&self) -> &'static str {
        self.path.rsplit('/').next().unwrap_or(self.path)
    }

    /// The same in no folder.
    fn in_the_root(self) -> Self {
        let path = self.name();
        Self { path, ..self }
    }

    /// Whether it was called `name`. FAT writes the mark of a deleted file over
    /// the first letter of a name that has no more than eight and an extension.
    /// Such a name is there in capitals too, which are what is left of it when the
    /// entry before, with the small letters, was written over.
    fn is_called(&self, name: &str) -> bool {
        let own = self.name();
        let is_marked = own.len() == name.len() && name.starts_with('_') && own[1..] == name[1..];
        own == name || is_marked || own.to_ascii_uppercase() == name
    }

    /// Whether it was in `folder`, a path that begins with a slash when all of it
    /// is known.
    fn is_in(&self, folder: &str) -> bool {
        let own = self.path.rsplit_once('/').map_or("", |(own, _)| own);
        let own = format!("/{own}");
        let is_end = || own.ends_with(&format!("/{folder}"));
        own == folder || !folder.starts_with('/') && is_end()
    }

    /// Whether `artifact` is it, or a part of it and of nothing else.
    fn is_source_of(&self, artifact: &Artifact) -> bool {
        match &artifact.share {
            Share::Whole => self.bytes == artifact.bytes,
            // Where a beginning ends is where it no longer decodes, which is not
            // right behind the last byte that is its own.
            Share::Beginning => self.bytes.get(..SECTOR) == artifact.bytes.get(..SECTOR),
            Share::Pieces(pieces) => {
                let mut rest = self.bytes.as_slice();
                pieces.iter().all(|piece| {
                    let mut parts = rest.windows(piece.len());
                    let Some(at) = parts.position(|part| part == piece) else {
                        return false;
                    };
                    rest = &rest[at + piece.len()..];
                    true
                })
            }
        }
    }

    fn write(&self, root: &Path) {
        let path = root.join(self.path);
        let folder = path.parent().expect("a folder");
        fs::create_dir_all(folder).expect("a folder on the volume");
        fs::write(path, &self.bytes).expect("room on the volume");
    }

    /// The artifact that is the whole photograph.
    ///
    /// # Panics
    ///
    /// When there is none, or more than one.
    fn found<'a>(&self, artifacts: &'a [Artifact], case: &str) -> &'a Artifact {
        let mut whole = artifacts.iter().filter(|found| found.bytes == self.bytes);
        let (first, second) = (whole.next(), whole.next());
        assert!(
            second.is_none(),
            "{} came back twice from {case}",
            self.path
        );
        first.unwrap_or_else(|| panic!("{} did not come back from {case}", self.path))
    }
}

/// Ten photographs as a person keeps them. `batch` tells those of one test from
/// each other.
fn photos(batch: u64) -> Vec<Photo> {
    let paths = [
        KEPT,
        "IMG_0042.JPG",
        "beach.jpg",
        "childhood birthday party 1998.jpg",
        "férias de natal.jpg",
        "small.jpg",
        SCREENSHOT,
        "DCIM/100CANON/IMG_0001.JPG",
        "DCIM/100CANON/IMG_0002.JPG",
        "DCIM/100CANON/a long name for a photograph.jpeg",
    ];
    let sizes = [640, 960, 640, 1600, 800, 320, 240, 640, 720, 800];
    (0..)
        .zip(paths.into_iter().zip(sizes))
        .map(|(index, (path, width))| {
            let seed = batch * 100 + index;
            let bytes = if path == SCREENSHOT {
                noisy_png(width.into(), 180, seed)
            } else {
                photo_jpeg(width, width / 4 * 3, seed)
            };
            Photo { path, bytes }
        })
        .collect()
}

/// The first of a `batch`, with other paths.
fn photos_at<const N: usize>(paths: [&'static str; N], batch: u64) -> Vec<Photo> {
    let photos = photos(batch).into_iter().zip(paths);
    photos
        .map(|(photo, path)| Photo { path, ..photo })
        .collect()
}

/// Asserts that every artifact is one of the `photos`, or what is left of one, and
/// that none has the name or the folder of another.
fn assert_true<'a>(
    artifacts: &[Artifact],
    photos: impl IntoIterator<Item = &'a Photo>,
    case: &str,
) {
    let photos: Vec<_> = photos.into_iter().collect();
    for artifact in artifacts {
        let Artifact {
            bytes,
            name,
            folder,
            ..
        } = artifact;
        let photo = photos.iter().find(|photo| photo.is_source_of(artifact));
        let photo = photo.unwrap_or_else(|| {
            let len = bytes.len();
            panic!("{case}: {len} bytes, called {name:?}, are no photograph")
        });
        let is_right = name.as_deref().is_none_or(|name| photo.is_called(name));
        assert!(is_right, "{case}: {} is called {name:?}", photo.path);
        let is_there = folder.as_deref().is_none_or(|folder| photo.is_in(folder));
        assert!(is_there, "{case}: {} is in {folder:?}", photo.path);
    }
}

/// Asserts that all of the `photos` that were deleted and are `left` were found
/// by what the volume says of them, and that they are most.
fn assert_deleted(artifacts: &[Artifact], left: &[&Photo], system: &System) {
    let name = system.name();
    assert!(left.len() > 7, "{name} left {} of 10", left.len());
    for photo in left.iter().filter(|photo| photo.path != KEPT) {
        let found = photo.found(artifacts, &name);
        let case = format!("{} on {name}", photo.path);
        assert!(found.is_from_metadata, "{case}");
        assert!(found.name.is_some() || !system.keeps_names, "{case}");
    }
}

/// Asserts that no volume says that it was formatted at any time but in this test,
/// and that those of today say it when their system records it.
fn assert_formatted(volumes: &[Value]) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = now.expect("a clock").as_secs();
    for volume in volumes {
        let formatted = volume["formatted_unix"].as_u64();
        let records_it =
            ["ntfs", "ext4", "btrfs"].contains(&volume["kind"].as_str().expect("a kind"));
        let says_it = records_it && volume["origin"] == "current";
        let is_right = formatted.map_or(!says_it, |at| (now - 3600..=now).contains(&at));
        assert!(is_right, "at {now}: {volume}");
    }
}

/// Writes files of `len` bytes that are no picture until the volume is full, and
/// says how many there was room for. Their names are numbers.
fn fill(folder: &Path, len: usize) -> usize {
    let content = Disk::noisy(len, 0x0005_EED0).into_bytes();
    let mut count = 0;
    while fs::write(folder.join(count.to_string()), &content).is_ok() {
        count += 1;
    }
    count
}

fn write(photos: &[Photo], root: &Path) {
    for photo in photos {
        photo.write(root);
    }
}

/// Deletes the `photos`, but not the one that is kept.
fn delete(photos: &[Photo], root: &Path) {
    for photo in photos.iter().filter(|photo| photo.path != KEPT) {
        fs::remove_file(root.join(photo.path)).expect("a file on the volume");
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
            delete(&photos, root);
            sync();
            fs::remove_dir_all(root.join("DCIM")).expect("a folder on the volume");
        });

        let artifacts = volume.scan(&[]);

        let case = system.name();
        assert_true(&artifacts, &photos, &case);
        assert_deleted(&artifacts, &volume.left(&photos), system);
        let kept = photos[0].found(&artifacts, &case);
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
            // The only room there is lies between files.
            let others = root.join("others");
            fs::create_dir(&others).expect("a folder on the volume");
            let count = fill(&others, 24 * 1024);
            sync();
            for index in (1..count).step_by(2) {
                fs::remove_file(others.join(index.to_string())).expect("a file on the volume");
            }
            sync();
            write(&photos, root);
        });
        volume.mounted(system, |root| delete(&photos, root));

        let artifacts = volume.scan(&[]);

        assert_true(&artifacts, &photos, &system.name());
        assert_deleted(&artifacts, &volume.left(&photos), system);
    }
}

#[test]
#[ignore = "mounts image files, which only the administrator can"]
fn a_place_that_two_photographs_had_is_that_of_the_last() {
    const PATHS: [&str; 10] = [
        "new 0.jpg",
        "new 1.jpg",
        "new 2.jpg",
        "new 3.jpg",
        "new 4.jpg",
        "new 5.jpg",
        "new 6.jpg",
        "new 7.jpg",
        "new 8.jpg",
        "new 9.jpg",
    ];

    let old = photos(3);
    let new = photos_at(PATHS, 4);
    for system in &SYSTEMS {
        let volume = Volume::of(system);
        volume.mounted(system, |root| {
            write(&old, root);
            sync();
            // The new ones only have the room that the old ones leave.
            fill(root, 1 << 20);
            delete(&old, root);
        });
        volume.mounted(system, |root| {
            let is_written =
                |photo: &&Photo| fs::write(root.join(photo.path), &photo.bytes).is_ok();
            let written: Vec<_> = new.iter().take_while(is_written).collect();
            sync();
            for photo in written {
                fs::remove_file(root.join(photo.path)).expect("a file on the volume");
            }
        });

        let artifacts = volume.scan(&["--no-reassemble"]);

        let case = system.name();
        assert_true(&artifacts, old.iter().chain(&new), &case);
        let left = volume.left(&new);
        assert!(!left.is_empty(), "{case} left none");
        for photo in left {
            photo.found(&artifacts, &case);
        }
    }
}

#[test]
#[ignore = "mounts image files, which only the administrator can"]
fn photographs_come_back_after_another_system_was_formatted_over_them() {
    let photos = photos(5);
    for system in &SYSTEMS {
        let volume = Volume::of(system);
        volume.mounted(system, |root| {
            // The first blocks of a volume are those that a format takes. The
            // journal of ext4 has up to 16 MiB of them. NTFS and btrfs keep copies
            // in the middle, and this ends before it also with the gaps that FAT
            // leaves in a long file, which can be as long as the file.
            fs::write(root.join("first"), vec![0; 30 << 20]).expect("room on the volume");
            sync();
            write(&photos, root);
        });
        let used = fs::read(volume.image()).expect("the volume");
        for other in SYSTEMS.iter().filter(|other| other.format != system.format) {
            fs::write(volume.image(), &used).expect("room for the volume");
            volume.format(other);

            let artifacts = volume.scan(&["--no-reassemble"]);

            let case = format!("{} under {}", system.name(), other.name());
            assert_true(&artifacts, &photos, &case);
            let left = volume.left(&photos);
            assert!(left.len() > 5, "{case} left {} of 10", left.len());
            for photo in left {
                photo.found(&artifacts, &case);
            }
        }
    }
}

#[test]
#[ignore = "mounts image files, which only the administrator can"]
fn btrfs_photographs_come_back_after_a_snapshot_and_a_balance() {
    let system = System::of("btrfs");
    let btrfs = |command: &[&str], path: &Path| {
        run(Command::new("btrfs").args(command).arg(path));
    };
    let photos = photos(6);
    let volume = Volume::of(system);
    volume.mounted(system, |root| {
        let [home, snapshot] = ["home", "snapshot"].map(|name| root.join(name));
        btrfs(&["subvolume", "create"], &home);
        write(&photos, &home);
        sync();
        let mut take = Command::new("btrfs");
        run(take
            .args(["subvolume", "snapshot"])
            .args([&home, &snapshot]));
        delete(&photos, &home);
        sync();
        btrfs(&["subvolume", "delete"], &snapshot);
        btrfs(&["subvolume", "sync"], root);
        btrfs(&["balance", "start", "-f", "-m"], root);
    });

    let artifacts = volume.scan(&[]);

    assert_true(&artifacts, &photos, system.kind);
    assert_deleted(&artifacts, &volume.left(&photos), system);
    let kept = photos[0].found(&artifacts, system.kind);
    assert!(!kept.is_from_metadata, "it exists in a subvolume");
}

/// The format of Windows marks nothing as deleted, and writes over little.
#[test]
#[ignore = "needs the programs that make file systems"]
fn windows_leaves_the_names_of_what_a_disk_had() {
    // Those that come first are where the ones of today are, and so are the
    // records that said so.
    let first = photos_at(["1.jpg", "2.jpg", "3.jpg", "4.jpg", "5.jpg"], 7);
    let today = photos_at(["today.jpg", "and another.jpg"], 9);
    let windows = System::of("ntfs3");
    for before in ["ntfs3", "ext4", "btrfs"].map(System::of) {
        let old = photos(8).into_iter();
        let old: Vec<_> = match before.kind {
            "ntfs3" => old.map(Photo::in_the_root).collect(),
            _ => old.collect(),
        };
        // The mirror of an NTFS volume of half the size would be where btrfs
        // has the only copy of its superblock.
        let volume = Volume::blank(2 * VOLUME_BYTES);
        volume.format_holding(before, first.iter().chain(&old));
        volume.format_holding(windows, today.iter());

        let artifacts = volume.scan(&[]);

        let all = first.iter().chain(&old).chain(&today);
        assert_true(&artifacts, all, before.kind);
        let left = volume.left(&old);
        let count = left.len();
        assert!(count > 5, "{} left {count} of 10", before.kind);
        for photo in left {
            let found = photo.found(&artifacts, before.kind);
            let case = format!("{} on {}", photo.path, before.kind);
            assert!(found.name.is_some() && found.is_dated, "{case}");
            let folder = found.folder.as_deref();
            assert!(
                folder.is_some_and(|folder| folder.starts_with('/')),
                "{case}"
            );
        }
        for photo in &today {
            let found = photo.found(&artifacts, before.kind);
            assert_eq!(found.name, None, "it exists on {}", before.kind);
        }
    }
}
