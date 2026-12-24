//! What pictures and films were on the medium, and which of them did not come
//! back.
//!
//! File systems remember far more files than they left the bytes of. A name, a
//! size and a date say what is worth looking for elsewhere, and that a medium
//! which gave nothing back had something.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use crate::finding::{Finding, Timestamps};
use crate::fs::{KnownFile, LostFile, is_picture};

/// Most files that are noted, and most of those that are there today
/// (`A-BOUNDED-ALLOC`). A disk that was in use for years has had fewer pictures.
const MAX_NOTED: usize = 1 << 20;

/// The pictures and films that file systems say were on the medium.
///
/// A name and a size are one file here, whatever the folder: several places tell
/// of the same one, and people keep a photograph in several folders.
#[derive(Default)]
pub(super) struct Inventory {
    noted: HashMap<Key, LostFile>,
    /// Those that a volume of today has.
    today: HashSet<Key>,
    /// Whether there were more than there is room for.
    pub(super) is_full: bool,
}

/// What tells one file from the next.
type Key = (Box<str>, u64);

impl Inventory {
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
        let is_full = self.noted.len() >= MAX_NOTED;
        let entry = self.noted.entry(key);
        if is_full && matches!(entry, Entry::Vacant(_)) {
            self.is_full = true;
            return;
        }
        let noted = LostFile {
            name: name.to_owned(),
            folder: file.folder.clone(),
            size: file.size,
            timestamps: file.timestamps,
            source_object: file.source_object,
        };
        match entry {
            Entry::Vacant(free) => {
                free.insert(noted);
            }
            Entry::Occupied(mut held) if rank(held.get()) < rank(&noted) => {
                held.insert(noted);
            }
            Entry::Occupied(_) => {}
        }
    }

    /// Strikes off the file that `finding` is.
    pub(super) fn strike(&mut self, finding: &Finding) {
        if let (Some(name), Some(size)) = (finding.name.as_deref(), finding.declared_size) {
            self.noted.remove(&key(name, size));
        }
    }

    /// What is left, folder by folder. Those of which no folder is known come
    /// last.
    pub(super) fn into_lost_files(self) -> Vec<LostFile> {
        let Self { noted, today, .. } = self;
        let lost = noted.into_iter().filter(|(key, _)| !today.contains(key));
        let mut lost: Vec<LostFile> = lost.map(|(_, file)| file).collect();
        lost.sort_unstable_by(|one, other| place(one).cmp(&place(other)));
        lost
    }
}

/// The name and the key of `file`, when it is a picture or a film with any
/// content.
fn picture(file: &KnownFile) -> Option<(&str, Key)> {
    let name = file.name.as_deref().filter(|name| is_picture(name))?;
    (file.size > 0).then(|| (name, key(name, file.size)))
}

/// Windows does not tell letters by their case, and an old copy of a name can have
/// others.
fn key(name: &str, size: u64) -> Key {
    (name.to_lowercase().into_boxed_str(), size)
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

    use super::{Inventory, MAX_NOTED};
    use crate::finding::{Confidence, Timestamps};
    use crate::fs::KnownFile;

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
