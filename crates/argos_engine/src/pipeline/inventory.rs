//! What pictures and films were on the medium, and which of them did not come
//! back.
//!
//! File systems remember far more files than they left the bytes of. A name, a
//! size and a date say what is worth looking for elsewhere, and that a medium
//! which gave nothing back had something. They also say which file an image was
//! that came back without a name.

use std::collections::HashSet;
use std::collections::btree_map::{BTreeMap, Entry};
use std::time::SystemTime;

use crate::finding::{
    Capture, Finding, Format, LostFile, Timestamps, days_since_epoch, unix_seconds,
};
use crate::fs::{KnownFile, is_media_name};

/// Most files that are noted, and most of those that are there today
/// (`A-BOUNDED-ALLOC`). A disk that was in use for years has had fewer pictures.
const MAX_NOTED: usize = 1 << 20;

/// Steps between the times that the clock of FAT can state, in seconds. It drops
/// what is less, so a file can seem a little older than its picture.
const CLOCK_STEP: i64 = 2;

/// Longest that a camera takes from a picture to the end of its file, in seconds.
/// The last of a burst waits for all others to be written.
const TO_WRITE: i64 = 60;

/// What the clocks of two places differ by is a whole number of these, in
/// seconds, and it is no more than fourteen hours.
const ZONE_STEP: i64 = 15 * 60;
const FARTHEST_ZONE: i64 = 14 * 60 * 60;

/// The pictures and films that file systems say were on the medium.
///
/// A name and a size are one file here, whatever the folder: several places tell
/// of the same one, and people keep a photograph in several folders.
#[derive(Default)]
pub(super) struct Inventory {
    noted: BTreeMap<Key, Noted>,
    /// Those that a volume of today has.
    today: HashSet<Key>,
    /// Whether there were more than there is room for.
    pub(super) is_full: bool,
}

/// What tells one file from the next: its size, and its name in lower case. Those
/// of one size are side by side.
type Key = (u64, Box<str>);

/// A file that was there.
struct Noted {
    file: LostFile,
    /// Whether some finding is of it.
    is_back: bool,
}

impl Inventory {
    /// What an earlier run had not found, for a search that goes on from it.
    pub(super) fn of(lost: &[LostFile]) -> Self {
        let mut inventory = Self::default();
        for file in lost {
            inventory.hold(key(&file.name, file.size), file.clone());
        }
        inventory
    }

    /// Notes that a volume of today has `file`. Then it is not lost, wherever else
    /// it was.
    pub(super) fn note_today(&mut self, file: &KnownFile) {
        let Some((_, key)) = picture(file) else {
            return;
        };
        if self.today.len() < MAX_NOTED {
            self.today.insert(key);
        } else {
            self.is_full |= !self.today.contains(&key);
        }
    }

    /// Notes that `file` was there, unless it was no picture and no film, or had
    /// no content.
    pub(super) fn note(&mut self, file: &KnownFile) {
        let Some((name, key)) = picture(file) else {
            return;
        };
        let file = LostFile {
            name: name.to_owned(),
            folder: file.folder.clone(),
            size: file.size,
            timestamps: file.timestamps,
            source_object: file.source_object,
        };
        self.hold(key, file);
    }

    fn hold(&mut self, key: Key, file: LostFile) {
        let is_full = self.noted.len() >= MAX_NOTED;
        match self.noted.entry(key) {
            Entry::Vacant(_) if is_full => self.is_full = true,
            Entry::Vacant(free) => {
                let is_back = false;
                free.insert(Noted { file, is_back });
            }
            Entry::Occupied(held) => {
                let held = &mut held.into_mut().file;
                if rank(held) < rank(&file) {
                    *held = file;
                }
            }
        }
    }

    /// Strikes off the file that `finding` is.
    pub(super) fn strike(&mut self, finding: &Finding) {
        if let (Some(name), Some(size)) = (finding.name.as_deref(), finding.declared_size)
            && let Some(noted) = self.noted.get_mut(&key(name, size))
        {
            noted.is_back = true;
        }
    }

    /// The file that `finding` probably is, when it has no name and its bytes say
    /// how long that was. It is then struck off, under every name it had.
    ///
    /// It has the same size, to the byte, and it was last written when
    /// the image says that it was taken or changed, by the clock of some place. An
    /// image that states no date gets no name, because the size alone would be too
    /// little on a disk with thousands of both.
    pub(super) fn probable(&mut self, finding: &Finding, capture: &Capture) -> Option<LostFile> {
        if finding.name.is_some() {
            return None;
        }
        let size = finding.file_length()?;
        let stated = [&capture.taken, &capture.modified].into_iter().flatten();
        let stated = stated.filter_map(|text| calendar_seconds(text));
        let own = finding.timestamps.modified.map(unix_seconds);
        let times: Vec<i64> = stated.chain(own).collect();

        let mut best: Option<&LostFile> = None;
        let of_size = self.noted.range_mut((size, Box::default())..);
        for (_, noted) in of_size.take_while(|((held, _), _)| *held == size) {
            let file = &noted.file;
            let is_named_for_it = Format::of_name(&file.name) == Some(finding.format);
            let written = file.timestamps.modified;
            let is_of_its_time = |&time: &i64| written.is_some_and(|at| is_of_time(at, time));
            if is_named_for_it && times.iter().any(is_of_its_time) {
                noted.is_back = true;
                if best.is_none_or(|best| rank(best) < rank(file)) {
                    best = Some(file);
                }
            }
        }
        best.cloned()
    }

    /// What is left, folder by folder. Those of which no folder is known come
    /// last.
    pub(super) fn into_lost_files(self) -> Vec<LostFile> {
        let Self { noted, today, .. } = self;
        let lost = noted
            .into_iter()
            .filter(|(key, noted)| !noted.is_back && !today.contains(key));
        let mut lost: Vec<LostFile> = lost.map(|(_, noted)| noted.file).collect();
        lost.sort_unstable_by(|one, other| place(one).cmp(&place(other)));
        lost
    }
}

/// Whether a file last written at `written` can be of a picture that was taken, or
/// changed, at `time`. That is in seconds from 1970 by the clock of the camera,
/// which may be in any time zone.
fn is_of_time(written: SystemTime, time: i64) -> bool {
    let after = unix_seconds(written).saturating_sub(time);
    let within = -FARTHEST_ZONE - CLOCK_STEP..=FARTHEST_ZONE + TO_WRITE;
    within.contains(&after) && (after + CLOCK_STEP).rem_euclid(ZONE_STEP) <= CLOCK_STEP + TO_WRITE
}

/// The seconds from 1970 to a moment stated as `YYYY:MM:DD HH:MM:SS`, by the clock
/// that states it. `None` for anything else, and for a date before 1970.
fn calendar_seconds(text: &str) -> Option<i64> {
    // Some cameras have a blank where others have a zero.
    let parts = text.split(|letter: char| !letter.is_ascii_digit());
    let mut parts = parts.filter(|part| !part.is_empty());
    // In sixteen bits nothing below can overflow (`A-UNTRUSTED-ONDISK`).
    let mut next = || parts.next()?.parse::<u16>().ok();
    let days = days_since_epoch(next()?, next()?, next()?)?;
    let [hours, minutes, seconds] = [next()?, next()?, next()?].map(i64::from);
    let days = i64::try_from(days).ok()?;
    Some(((days * 24 + hours) * 60 + minutes) * 60 + seconds)
}

/// The name and the key of `file`, when it is a picture or a film with any
/// content.
fn picture(file: &KnownFile) -> Option<(&str, Key)> {
    let name = file.name.as_deref().filter(|name| is_media_name(name))?;
    (file.size > 0).then(|| (name, key(name, file.size)))
}

/// Windows does not tell letters by their case, and an old copy of a name can have
/// others.
fn key(name: &str, size: u64) -> Key {
    (size, name.to_lowercase().into_boxed_str())
}

/// Where a file stands in a list of all.
fn place(file: &LostFile) -> (bool, Option<&str>, &str, u64) {
    let folder = file.folder.as_deref();
    (folder.is_none(), folder, &file.name, file.size)
}

/// Of what is known of one file, the greatest says most: a path from the root,
/// then the longest, then one with times. The rest only makes two runs choose the
/// same.
fn rank(file: &LostFile) -> (bool, usize, &str, Timestamps, Option<u64>, &str) {
    let folder = file.folder.as_deref().unwrap_or_default();
    (
        folder.starts_with('/'),
        folder.len(),
        folder,
        file.timestamps,
        file.source_object,
        &file.name,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    use super::{Inventory, MAX_NOTED};
    use crate::finding::{
        ByteOffset, ByteRange, Capture, Confidence, Finding, Format, ResumePoint, Stage, Timestamps,
    };
    use crate::fs::KnownFile;

    /// 2008-07-12 15:33:20 in UTC.
    const WRITTEN: Duration = Duration::from_secs(1_215_876_800);

    fn file(name: &str, size: u64) -> KnownFile {
        KnownFile {
            name: Some(name.to_owned()),
            folder: None,
            timestamps: Timestamps::default(),
            size,
            extents: Vec::new(),
            confidence: Confidence::FsMetadata,
            source_object: None,
        }
    }

    /// One that was last written at that time.
    fn written(name: &str, size: u64) -> KnownFile {
        let modified = Some(UNIX_EPOCH + WRITTEN);
        KnownFile {
            timestamps: Timestamps {
                modified,
                ..Timestamps::default()
            },
            ..file(name, size)
        }
    }

    /// A whole JPEG of 900 bytes of which nothing else is known.
    fn image() -> Finding {
        let extent = ByteRange::new(ByteOffset::new(4096), 900);
        let confidence = Confidence::ContiguousCarve;
        Finding::new(Format::Jpeg, Stage::Carve, confidence, [extent])
    }

    fn taken(text: &str) -> Capture {
        Capture {
            taken: Some(text.to_owned()),
            ..Capture::default()
        }
    }

    fn lost(inventory: Inventory) -> Vec<String> {
        let lost = inventory.into_lost_files().into_iter();
        lost.map(|file| file.name).collect()
    }

    #[test]
    fn an_image_is_the_file_written_when_it_was_taken_by_the_clock_of_some_place() {
        for (text, is_its) in [
            ("2008:07:12 15:33:20", true),
            // The clock of FAT leaves out one second in two.
            ("2008:07:12 15:33:22", true),
            ("2008:07:12 15:33:23", false),
            // The end of a burst.
            ("2008:07:12 15:32:20", true),
            ("2008:07:12 15:32:19", false),
            // Three hours behind, as in São Paulo, and then not quite.
            ("2008:07:12 12:33:15", true),
            ("2008:07:12 12:40:15", false),
            // Nepal is five hours and three quarters ahead.
            ("2008:07:12 21:18:15", true),
            // No place is farther ahead than fourteen hours.
            ("2008:07:13 05:33:22", true),
            ("2008:07:13 05:48:20", false),
            ("2008:07:12 01:32:20", true),
            ("2008:07:12 01:18:20", false),
            ("2007:07:12 15:33:20", false),
            // Not every program knows how a date is stated.
            ("2008-07-12T15:33:20Z", true),
            ("2008: 7:12 15:33:20", true),
            ("2008:07:12 15:33", false),
            ("2008:07:12", false),
            ("0000:00:00 00:00:00", false),
            ("1601:01:01 00:00:00", false),
            ("65535:12:31 65535:65535:65535", false),
            ("4294967296:07:12 15:33:20", false),
            ("", false),
        ] {
            let mut inventory = Inventory::default();
            inventory.note(&written("beach.jpg", 900));

            let file = inventory.probable(&image(), &taken(text));

            let expected = is_its.then_some("beach.jpg");
            assert_eq!(file.as_ref().map(|file| &*file.name), expected, "{text}");
            assert_eq!(lost(inventory).is_empty(), is_its, "{text}");
        }
    }

    #[test]
    fn only_a_whole_image_without_a_name_is_probably_a_file() {
        let text = "2008:07:12 12:33:15";
        let changed = Capture {
            modified: Some(text.to_owned()),
            ..Capture::default()
        };
        let modified = Some(UNIX_EPOCH + WRITTEN);
        let with = |change: fn(&mut Finding)| {
            let mut finding = image();
            change(&mut finding);
            finding
        };
        for (case, finding, capture, name, is_its) in [
            ("taken", image(), taken(text), "beach.jpg", true),
            ("changed then", image(), changed, "beach.jpg", true),
            ("undated", image(), Capture::default(), "beach.jpg", false),
            ("a film", image(), taken(text), "beach.mov", false),
            (
                "named",
                with(|finding| finding.name = Some("other.jpg".into())),
                taken(text),
                "beach.jpg",
                false,
            ),
            (
                "a part",
                with(|finding| finding.confidence = Confidence::PartialOrThumbnail),
                taken(text),
                "beach.jpg",
                false,
            ),
            (
                "of another format",
                with(|finding| finding.format = Format::Png),
                taken(text),
                "beach.jpg",
                false,
            ),
            // The record of a file that lost its name still has its times.
            (
                "with times of its own",
                Finding {
                    timestamps: Timestamps {
                        modified,
                        ..Timestamps::default()
                    },
                    ..image()
                },
                Capture::default(),
                "beach.jpg",
                true,
            ),
        ] {
            let mut inventory = Inventory::default();
            inventory.note(&written(name, 900));
            for size in [899, 901] {
                inventory.note(&written("near.jpg", size));
            }

            let file = inventory.probable(&finding, &capture);

            assert_eq!(file.is_some(), is_its, "{case}");
            let expected = if is_its { 2 } else { 3 };
            assert_eq!(lost(inventory).len(), expected, "{case}");
        }
    }

    /// Its file has the bytes that are gone as well, and lay in one piece.
    #[test]
    fn a_photograph_with_a_gap_is_as_long_as_its_file() {
        for (case, end, declared_size, is_its) in [
            ("400 bytes are gone", (4_796, 200), None, true),
            ("401 bytes are gone", (4_797, 200), None, false),
            ("the end lies in front", (100, 200), None, false),
            ("damage cut the end", (4_796, 150), Some(900), true),
        ] {
            let mut inventory = Inventory::default();
            inventory.note(&written("beach.jpg", 900));
            let parts = [(4_096, 300), end];
            let extents = parts.map(|(at, len)| ByteRange::new(ByteOffset::new(at), len));
            let rest = ResumePoint {
                extent: 1,
                mcu_index: 70,
                skipped_bits: 0,
                dc_values: [0; 4],
            };
            let finding = Finding {
                declared_size,
                resume_points: Box::new([rest]),
                ..Finding::new(
                    Format::Jpeg,
                    Stage::Reassembly,
                    Confidence::Rebuilt,
                    extents,
                )
            };

            let file = inventory.probable(&finding, &taken("2008:07:12 12:33:15"));

            assert_eq!(file.is_some(), is_its, "{case}");
        }
    }

    #[test]
    fn an_image_that_had_several_names_is_struck_off_under_each() {
        let mut inventory = Inventory::default();
        for (folder, name) in [
            (None, "a.jpg"),
            (Some("/Photos/2008"), "beach.jpg"),
            (Some("/"), "copy of beach.jpg"),
        ] {
            inventory.note(&KnownFile {
                folder: folder.map(Arc::from),
                ..written(name, 900)
            });
        }
        inventory.note(&KnownFile {
            timestamps: Timestamps {
                modified: Some(UNIX_EPOCH + 2 * WRITTEN),
                ..Timestamps::default()
            },
            ..file("another.jpg", 900)
        });

        // And again, for one with the same date and other bytes.
        for _ in 0..2 {
            let file = inventory.probable(&image(), &taken("2008:07:12 12:33:15"));
            let file = file.expect("one of them");
            assert_eq!(file.name, "beach.jpg");
            assert_eq!(file.folder.as_deref(), Some("/Photos/2008"));
        }
        assert_eq!(lost(inventory), ["another.jpg"]);
    }

    #[test]
    fn an_inventory_that_is_full_says_so_and_keeps_what_it_has() {
        let mut inventory = Inventory::default();
        for size in 1..=MAX_NOTED as u64 {
            inventory.note(&file("a.jpg", size));
        }
        inventory.note(&file("A.JPG", 1));
        assert!(!inventory.is_full, "it has that one");
        inventory.note(&file("b.jpg", 1));
        assert!(inventory.is_full);
        assert_eq!(inventory.into_lost_files().len(), MAX_NOTED);
    }

    #[test]
    fn one_that_is_full_of_what_is_there_today_says_so_as_well() {
        let mut inventory = Inventory::default();
        for size in 1..=MAX_NOTED as u64 {
            inventory.note_today(&file("a.jpg", size));
        }
        inventory.note_today(&file("A.JPG", 1));
        assert!(!inventory.is_full, "it has that one");
        inventory.note_today(&file("b.jpg", 1));
        assert!(inventory.is_full);
    }

    #[test]
    fn of_several_folders_the_path_that_says_most_is_listed() {
        let mut inventory = Inventory::default();
        for (folder, name) in [
            (None, "a.jpg"),
            (Some("somewhere/below/the root"), "b.jpg"),
            (Some("/DCIM"), "b.jpg"),
            (Some("/"), "b.jpg"),
            (Some("trip"), "c.jpg"),
            (None, "c.jpg"),
        ] {
            inventory.note(&KnownFile {
                folder: folder.map(Arc::from),
                ..file(name, 1)
            });
        }
        let lost = inventory.into_lost_files();
        let lost: Vec<_> = lost
            .iter()
            .map(|file| (file.folder.as_deref(), &*file.name))
            .collect();
        let expected = [
            (Some("/DCIM"), "b.jpg"),
            (Some("trip"), "c.jpg"),
            (None, "a.jpg"),
        ];
        assert_eq!(lost, expected);
    }
}
