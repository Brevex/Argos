//! Every reader of untrusted bytes, given damaged input.
//!
//! Each test names one reader, the valid inputs that take it furthest and,
//! where the format has loops or shared blocks to abuse, an input built to
//! abuse them. The damage is the same for every reader and on every run:
//!
//! - the input cut short at every position that holds structure;
//! - every one of those positions set to the values that break arithmetic, one
//!   to eight bytes wide and in both byte orders, with the checksum over it
//!   computed again, so that the reader meets the field and not the checksum;
//! - one stretch of structure copied over another;
//! - several of these at once, drawn from fixed seeds.
//!
//! A reader may refuse and may find less. It may not panic, run on, hold more
//! memory than an input this small can justify, or answer with something its
//! input cannot contain. The readers' own limits are what is on trial, so a
//! new reader of on-disk bytes gets a test here with its first commit
//! (`A-HOSTILE-EVERY-PARSER`).
//!
//! `ARGOS_HOSTILE_ROUNDS` multiplies the work; the CI lane that runs only this
//! file raises it and caps the address space of the process as well.

use std::collections::BTreeSet;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use argos_engine::carve::compose::compose;
use argos_engine::carve::entropy::ScanSource;
use argos_engine::carve::graft::{self, HeaderDonor, OrphanData};
use argos_engine::carve::join::{self, Photograph, SearchArea};
use argos_engine::carve::png::{self, PieceSearch, SearchLimits};
use argos_engine::carve::rebuild::{self, Leftovers, Rebuilt};
use argos_engine::carve::runs::DecodableRuns;
use argos_engine::carve::{
    self, BlockMap, BrokenImage, ClusterGrid, ClusterGrids, Detector, ExtentReader, Scratch,
    Verdict, entropy, jpeg, raster,
};
use argos_engine::finding::{ByteOffset, ByteRange, Format, ResumePoint, Spans};
use argos_engine::fixture::volumes::{
    self, ApfsContainer, BtrfsVolume, Ext4Volume, FatVolume, FilePlan, NtfsLayout, NtfsRecord,
    NtfsVolume,
};
use argos_engine::fixture::{Collector, images};
use argos_engine::fs::ntfs::FolderCatalog;
use argos_engine::fs::{self, Files, KnownFile, Layout, Origin, apfs, btrfs, ext4, fat, ntfs};
use argos_engine::store::{Folder, Manifest};
use argos_engine::{Discard, Medium, ScanConfig, ScanSession};

const START: ByteOffset = ByteOffset::new(0);

// Filesystems

/// ext4, FAT and exFAT are read in a different way when a volume is one of today.
const ORIGINS: [Origin; 2] = [Origin::Current, Origin::Residual];

/// What holds of the files that any filesystem reader reports: a medium has room
/// for so many descriptions, and a file for so many pieces.
fn check_files(files: &Files, medium: &[u8]) {
    /// The shortest description of a file in any of these formats, which is a
    /// FAT directory entry, and the shortest run of bytes any of them allots.
    const ENTRY_BYTES: usize = 32;
    const SECTOR_BYTES: usize = 512;

    let Files {
        deleted, existing, ..
    } = files;
    let count = deleted.len() + existing.len();
    let room = medium.len() / ENTRY_BYTES;
    assert!(count <= room, "{count} files where {room} fit");
    let room = medium.len() / SECTOR_BYTES;
    for file in deleted.iter().chain(existing) {
        let pieces = file.extents.len();
        assert!(pieces <= room, "a file of {pieces} pieces where {room} fit");
        check_folder(file.folder.as_deref());
    }
}

/// What holds of files of which only what mentions them is known: that does not
/// say where they lay.
fn check_mentioned(files: &[KnownFile]) {
    for file in files {
        assert!(file.name.is_some() && file.extents.is_empty(), "{file:?}");
        check_folder(file.folder.as_deref());
    }
}

/// A path has an end, also where folders are in each other.
fn check_folder(folder: Option<&str>) {
    let names = folder.map_or(0, |folder| folder.split('/').count());
    assert!(names <= 65, "a folder {names} deep");
}

fn read_partitions(medium: &[u8]) {
    let src = &mut Metered::new(medium);
    let partitions = fs::partitions(src, medium.len() as u64);
    assert!(partitions.len() <= 1024, "more slots than are read");
    assert!(partitions.iter().all(|partition| partition.len > 0) || medium.is_empty());
}

#[test]
fn partition_tables() {
    let layout = [64..=127, 128..=191];
    let gpt = Input {
        bytes: volumes::gpt_image(128 * 1024, &layout),
        seals: vec![(512..34 * 512, volumes::update_gpt_checksums)],
    };
    // Three partitions, two of them logical ones.
    let tables = [
        [(6, 1, 0x07), (1, 5, 0x05)],
        [(1, 1, 0x83), (2, 2, 0x05)],
        [(1, 1, 0x83), (0, 0, 0)],
    ];
    let mbr = [0, 1, 3].iter().zip(&tables);
    let mbr = mbr.fold(
        images::Disk::zeroed(7 * volumes::SECTOR),
        |disk, (at, table)| disk.with(at * volumes::SECTOR, &volumes::mbr(table)),
    );
    withstands(read_partitions, 1, [gpt, mbr.into_bytes().into()]);
}

fn read_ntfs(medium: &[u8]) {
    let src = &mut Metered::new(medium);
    let whole = ByteRange::new(START, medium.len() as u64);
    assert!(ntfs::record_len(medium).is_none_or(|len| len <= medium.len()));
    let entries = ntfs::index_entries(medium, START);
    assert!(entries.len() <= medium.len() / 8);
    let mut folders = FolderCatalog::from_index_entries(&entries);
    for entry in &entries {
        check_folder(folders.path_of(entry).as_deref());
    }
    let listed = folders.files_without_record();
    assert!(listed.len() <= entries.len(), "two files of one entry");
    check_mentioned(&listed);
    assert!(ntfs::usn_deletions(medium).len() <= medium.len() / 60);

    let (mut census, mut described) = (ntfs::Census::default(), 0);
    ntfs::for_each_orphan(src, whole, &mut census, &mut folders, |orphan| {
        described += 1;
        // A run takes three bytes of a record at least.
        let layout = Layout {
            start: START,
            cluster_bytes: 4096,
        };
        let pieces = orphan.extents_in(layout);
        let count = pieces.len();
        assert!(3 * count <= medium.len(), "a file of {count} pieces");
        // Where it begins by a layout says that it is that layout.
        let first = pieces
            .first()
            .map(|first| orphan.layout_with_content_at(first.start));
        let same = first.flatten();
        assert!(same.is_none_or(|same| same == layout), "{same:?}");
        let last = orphan.layout_with_content_at(ByteOffset::new(u64::MAX));
        assert_eq!(last, None, "a volume has its records in it");
    });
    assert!(census.valid >= census.in_use.max(described));
    assert!(census.seen >= census.valid);
    assert!(census.seen <= medium.len() as u64 / 512);

    // Its table begins in the fifth cluster, and the mirror lies in the last but
    // one.
    let cluster = volumes::NTFS_CLUSTER as u64;
    let mirror = (medium.len() as u64 / cluster).saturating_sub(2);
    let places = [4, mirror].map(|first| ByteOffset::new(first * cluster));
    let volume = ntfs::Ntfs::locate(src, START);
    for known in [Vec::new(), volume.iter().collect()] {
        let src = &mut Metered::new(medium);
        for mut volume in ntfs::Ntfs::from_tables(src, &places, &known) {
            check_files(&volume.recover_deleted(src, &[], &mut folders), medium);
        }
    }

    let Some(mut volume) = volume else {
        return;
    };
    let deletions = volume.change_journal(src);
    let files = volume.recover_deleted(src, &deletions, &mut folders);
    check_files(&files, medium);
    let files = || files.deleted.iter().chain(&files.existing);
    let records: BTreeSet<_> = files().map(|file| file.source_object).collect();
    assert_eq!(records.len(), files().count(), "one record reported twice");
    let _ = volume.creation_time(volumes::NTFS_FIRST_FILE);
    volume.release_shared_table(&volume.clone());
    let files = volume.recover_deleted(src, &deletions, &mut folders);
    assert!(files.deleted.is_empty() && files.existing.is_empty());
    assert!(volume.table_ranges().count() <= 1, "more than the mirror");
}

/// Two names in a directory index, the second of which was taken out, and those of
/// two folders that are in each other.
fn ntfs_index() -> Vec<u8> {
    let name = |name| volumes::ntfs_file_name(name, volumes::NTFS_CREATED, 8192);
    let folder = |within, name| {
        let times = volumes::NTFS_CREATED..volumes::NTFS_WRITTEN;
        volumes::ntfs_folder_name(volumes::ntfs_reference(within, 1), name, times)
    };
    let entries = [
        (40, folder(41, "one")),
        (41, folder(40, "other")),
        (24, name("seed.jpg")),
        (25, name("other.jpg")),
    ];
    volumes::ntfs_index_buffer(&entries, &[25])
}

/// Two deletions in a change journal.
fn ntfs_journal() -> Vec<u8> {
    let entry = |name, record| volumes::usn_deletion(name, record, volumes::NTFS_DELETED);
    [entry("seed.jpg", 24), entry("other.jpg", 25)].concat()
}

/// An NTFS volume with a deleted file split across two records, one held in its
/// record, one that exists and has a cluster of the first, a folder that is in
/// itself and has the last two, a change journal, a directory index, and a table in
/// four pieces.
fn ntfs_volume() -> Vec<u8> {
    let layout = NtfsLayout {
        table: vec![(4, 3), (8, 2), (7, 1), (10, 2)],
        ..NtfsLayout::default()
    };
    let mut volume = NtfsVolume::with_layout(64 * 1024, layout);
    let first = NtfsRecord::deleted("seed.jpg").attribute_list("", &[(0, 24), (1, 25)]);
    volume.add(first.stream("", &[(12, 1)], 8192));
    volume.add(NtfsRecord::extension(24).continued_stream("", 1, &[(13, 1)]));
    let folder = volumes::ntfs_reference(29, 1);
    let small = NtfsRecord::deleted("small.png").in_folder(folder);
    volume.add(small.attribute(0x80, &[7; 600]));
    let kept = NtfsRecord::live("kept.jpg").in_folder(folder);
    volume.add(kept.stream("", &[(13, 1), (3, 1)], 8000));
    let journal = ntfs_journal();
    let runs = [(volumes::NTFS_HOLE, 3), volume.write(1, &journal)];
    let size = 3 * volumes::NTFS_CLUSTER + journal.len();
    volume.add(NtfsRecord::live("$UsnJrnl").stream("$J", &runs, size as u64));
    let folder = NtfsRecord::live("folder").as_folder().in_folder(folder);
    assert_eq!(volume.add(folder), 29);
    volume.write(2, &ntfs_index());
    volume.into_bytes()
}

/// An NTFS volume whose `$MFT` claims the same cluster many times over.
fn ntfs_repeated_table() -> Vec<u8> {
    let mut volume = NtfsVolume::new(64 * 1024);
    let table = NtfsRecord::live("$MFT").stream("", &[(4, 1); 200], 200 * 4096);
    volume.set(0, table);
    volume.into_bytes()
}

/// An NTFS volume where every deleted file names a record of its own, which
/// holds nothing, twenty times over as the next part of its content.
fn ntfs_repeated_parts() -> Vec<u8> {
    let layout = NtfsLayout {
        table: vec![(4, 25)],
        ..NtfsLayout::default()
    };
    let mut volume = NtfsVolume::with_layout(128 * 1024, layout);
    for number in (volumes::NTFS_FIRST_FILE..100).step_by(2) {
        let file = NtfsRecord::deleted("seed.jpg").attribute_list("", &[(0, number + 1); 20]);
        volume.set(number, file);
        let part = NtfsRecord::extension(number).continued_stream("", 0, &[]);
        volume.set(number + 1, part);
    }
    volume.into_bytes()
}

#[test]
fn ntfs_volumes_and_records() {
    let record = NtfsRecord::deleted("seed.jpg").attribute(0x80, &[7; 64]);
    let record = record.into_bytes(42, volumes::NTFS_RECORD);
    withstands(read_ntfs, 3, [ntfs_volume().into()]);
    let parts = [record, ntfs_index(), ntfs_journal()];
    withstands(read_ntfs, 1, parts.map(Input::from));
    let crafted = [ntfs_repeated_table(), ntfs_repeated_parts()];
    withstands(read_ntfs, 0, crafted.map(Input::from));
}

fn read_ext4(medium: &[u8]) {
    let src = &mut Metered::new(medium);
    let Some(volume) = ext4::Ext4::locate(src, ByteOffset::new(1024)) else {
        return;
    };
    for origin in ORIGINS {
        check_files(&volume.recover_deleted(src, origin), medium);
    }
}

/// An ext4 volume whose deleted file has a five-level extent tree in which
/// every entry of a level points at the same block of the next, down to extents
/// of `blocks` blocks each.
fn ext4_shared_tree(blocks: u32) -> Vec<u8> {
    const BLOCK: usize = volumes::EXT4_BLOCK;
    let mut volume = volumes::ext4_volume(64 * BLOCK, &blank(&[(40 * BLOCK, BLOCK)]));
    let node = |entries: u16, depth: u16, child: u32| {
        let mut node = Vec::from([0x0A, 0xF3]);
        node.extend(
            [entries, entries, depth, 0, 0]
                .iter()
                .flat_map(|n| n.to_le_bytes()),
        );
        for _ in 0..entries {
            // An index entry has its block at 4, an extent its length at 4 and
            // its block at 8.
            let (first, second) = if depth > 0 {
                (child, 0)
            } else {
                (blocks, child)
            };
            node.extend([0, first, second].iter().flat_map(|n| n.to_le_bytes()));
        }
        node
    };
    let inode = volumes::EXT4_JOURNALED_CREATION_AT;
    put(&mut volume, inode + 4, &[0xFF; 4]);
    put(&mut volume, inode + 108, &[0xFF; 4]);
    put(&mut volume, inode + 40, &node(4, 5, 20));
    for level in 0..5_u16 {
        let at = 20 + usize::from(level);
        put(
            &mut volume,
            at * BLOCK,
            &node(84, 4 - level, 21 + u32::from(level)),
        );
    }
    volume
}

/// An ext4 volume with files that exist, one of them in more pieces than an
/// inode has room for, and in a folder.
fn ext4_files() -> Vec<u8> {
    const BLOCK: usize = volumes::EXT4_BLOCK;
    let at = |block| volumes::EXT4_DATA_AT + block * BLOCK;
    let mut volume = Ext4Volume::new(at(12));
    let folder = volume.folder(volumes::EXT4_ROOT, "DCIM");
    let scattered = [0, 2, 4, 6, 8].map(|block| (at(block), BLOCK));
    volume.add(folder, &blank(&scattered));
    volume.add(volumes::EXT4_ROOT, &blank(&[(at(10), 2 * BLOCK)]));
    volume.into_bytes()
}

/// The same with the file in two folders that are in each other. Nothing leads to
/// them from the root.
fn ext4_looping_folders() -> Vec<u8> {
    const BLOCK: usize = volumes::EXT4_BLOCK;
    let mut volume = Ext4Volume::new(volumes::EXT4_DATA_AT + BLOCK);
    let one = volume.folder(volumes::EXT4_ROOT, "one");
    let other = volume.folder(one, "other");
    volume.add(other, &blank(&[(volumes::EXT4_DATA_AT, BLOCK)]));
    let mut bytes = volume.into_bytes();
    let directory = |own: usize| {
        let begin = [u32::try_from(own).expect("a small number"), 0x0201_000C];
        let begin: Vec<u8> = begin.iter().flat_map(|n| n.to_le_bytes()).collect();
        let mut blocks = bytes.as_chunks::<BLOCK>().0.iter();
        let block = blocks.position(|block| block.starts_with(&begin));
        block.expect("a directory") * BLOCK
    };
    let [root, other] = [volumes::EXT4_ROOT, other].map(directory);
    bytes[root..root + BLOCK].fill(0);
    // Behind the entry of itself comes that of the one it is in.
    assert_eq!(&bytes[other + 12 + 8..][..2], b"..");
    put(&mut bytes, other + 12 + 8, b"up");
    bytes
}

#[test]
fn ext4_volumes() {
    const BLOCK: usize = volumes::EXT4_BLOCK;
    let whole = blank(&[(20 * BLOCK, 2 * BLOCK), (30 * BLOCK, BLOCK)]);
    let scattered = blank(&[20, 22, 24, 26, 28].map(|block| (block * BLOCK, BLOCK)));
    let inputs = [whole, scattered].map(|file| {
        let mut volume = volumes::ext4_volume(64 * BLOCK, &file);
        volumes::mark_ext4_blocks_used(&mut volume, &[1..20, 21..23]);
        volume.into()
    });
    withstands(read_ext4, 1, inputs);
    withstands(read_ext4, 1, [ext4_files().into()]);
    let [none, one] = [0, 1].map(ext4_shared_tree);
    let crafted = [none, one, ext4_looping_folders()];
    withstands(read_ext4, 0, crafted.map(Input::from));
}

fn read_fat(medium: &[u8]) {
    let src = &mut Metered::new(medium);
    let Some(volume) = fat::Fat::locate(src, START) else {
        return;
    };
    // Every place it asks about is said to hold an image, of the length the
    // bytes there give, so that it goes on from each.
    let places = (0..medium.len() as u64).step_by(4096);
    let images: Vec<ByteOffset> = places.map(ByteOffset::new).collect();
    let mut whole = |_: &mut Metered<_>, extents: &[ByteRange]| {
        extents.iter().map(|extent| extent.len).reduce(|a, b| a ^ b)
    };
    // And all of the medium to be folders.
    let folders = [ByteRange::new(START, medium.len() as u64)];
    for origin in ORIGINS {
        let lookup = fat::ImageLookup {
            starts: &images,
            whole_len: &mut whole,
        };
        let files = volume.recover_deleted(src, &folders, lookup, origin);
        check_files(&files, medium);
        for file in files.deleted.iter().chain(&files.existing) {
            let mut seen = Spans::default();
            let is_new = |&extent: &ByteRange| !seen.overlaps(extent) && seen.insert(extent);
            assert!(
                file.extents.iter().all(is_new),
                "a cluster twice in one file"
            );
        }
    }
}

/// Reads a volume of either family by its layout alone, as one that lost its
/// boot sectors is.
fn read_card(medium: &[u8]) {
    let whole = ByteRange::new(START, medium.len() as u64);
    let mut listed = Vec::new();
    let clues = fat::layout_clues(&mut Metered::new(medium), whole, &mut listed);
    // An entry says one thing, and can be one of either family.
    let room = medium.len() / 32 * 2;
    assert!(clues.len() <= room, "{} clues", clues.len());
    assert!(listed.len() <= room, "{} files", listed.len());
    check_mentioned(&listed);
    for clue in &clues {
        for at in [START, clue.folder, whole.end_saturating()] {
            let is_there = |layout: Layout| layout.start <= clue.folder;
            assert!(
                clue.candidate_layouts(at).all(is_there),
                "the folder was in it"
            );
        }
    }

    // Where the clusters begin in a [`fat_volume`] of FAT32, and in one of exFAT.
    let sector = volumes::SECTOR;
    let begins = [
        volumes::FAT32_TABLE_AT + 2 * sector,
        volumes::EXFAT_TABLE_AT + sector,
    ];
    for (kind, start) in [fs::FsKind::Fat32, fs::FsKind::ExFat].iter().zip(begins) {
        let layout = Layout {
            start: ByteOffset::new(start as u64),
            cluster_bytes: volumes::FAT_CLUSTER as u64,
        };
        let src = &mut Metered::new(medium);
        let Some(volume) = fat::Fat::from_layout(src, *kind, layout, layout.start) else {
            continue;
        };
        let range = volume.volume().range;
        assert!(range.end_saturating() <= whole.end_saturating(), "{range}");
        let none = fat::ImageLookup {
            starts: &[],
            whole_len: |_: &mut Metered<_>, _: &[ByteRange]| None,
        };
        let files = volume.recover_deleted(src, &[whole], none, Origin::Residual);
        check_files(&files, medium);
    }
}

/// An empty `volume` of FAT or exFAT, and one deleted file of `content` in two
/// pieces and in a folder.
fn fat_volume(mut volume: FatVolume, content: &[u8]) -> Vec<u8> {
    let folder = volume.folder(FatVolume::ROOT, "DCIM", 1);
    let gap = volume.write(folder, "gap.txt", &[0]);
    volume.write(folder, "between.txt", &[0]);
    volume.delete(&gap);
    let file = volume.write(folder, "seed photo.jpg", content);
    volume.delete(&file);
    volume.into_bytes()
}

/// A FAT32 volume whose root directory is two clusters that each name the
/// other as the next, full of deleted files and of folders that start there.
fn fat_looping_directory() -> Vec<u8> {
    const CLUSTER: usize = volumes::FAT_CLUSTER;
    let mut volume = FatVolume::fat32(128 * 1024, CLUSTER);
    let root = volume.offset_of(FatVolume::ROOT);
    let file = volume.write(FatVolume::ROOT, "SEED.JPG", &[0; 512]);
    volume.delete(&file);
    let mut volume = volume.into_bytes();
    let deleted = volume[root..root + 32].to_vec();
    for slot in 0..2 * CLUSTER / 32 {
        let mut entry = deleted.clone();
        if slot % 2 == 1 {
            entry[..12].copy_from_slice(b"FOLDER     \x10");
            entry[26] = 2 + u8::from(slot % 4 == 1);
        }
        put(&mut volume, root + slot * 32, &entry);
    }
    let links = volumes::FAT32_TABLE_AT + 2 * 4;
    put(&mut volume, links, &[3, 0, 0, 0, 2, 0, 0, 0]);
    volume
}

/// A FAT32 volume with a deleted file in two folders that are in each other.
/// Nothing leads to them since a quick format.
fn fat_looping_folders() -> Vec<u8> {
    let mut volume = FatVolume::fat32(96 * 1024, volumes::FAT_CLUSTER);
    let one = volume.folder(FatVolume::ROOT, "one", 1);
    let other = volume.folder(one, "other", 1);
    volume.write(other, "seed.jpg", &[0; 9000]);
    let up = volume.offset_of(other) + 32;
    let mut bytes = volume.reformatted(volumes::FAT_CLUSTER).into_bytes();
    assert_eq!(&bytes[up..up + 3], b".. ");
    put(&mut bytes, up, b"UP ");
    bytes
}

#[test]
fn fat_and_exfat_volumes() {
    let families = [FatVolume::fat16, FatVolume::fat32, FatVolume::exfat];
    let inputs = families.map(|empty| fat_volume(empty(96 * 1024, 4096), &[0; 9000]).into());
    withstands(read_fat, 1, inputs);
    let crafted = [fat_looping_directory(), fat_looping_folders()];
    withstands(read_fat, 0, crafted.map(Input::from));
    // With so many clusters it is one of FAT16, all but the first of which the
    // medium has lost.
    let mut long = fat_volume(FatVolume::fat16(4500 * 512, 512), &[0; 1500]);
    long.truncate(48 * 1024);
    withstands(read_fat, 3, [long.into()]);
}

#[test]
fn fat_and_exfat_volumes_without_a_boot_sector() {
    let families = [FatVolume::fat32, FatVolume::exfat];
    let inputs = families.map(|empty| fat_volume(empty(96 * 1024, 4096), &[0; 13_000]).into());
    withstands(read_card, 1, inputs);
    withstands(read_card, 0, [fat_looping_directory().into()]);
}

fn read_apfs(medium: &[u8]) {
    // All of the medium is said to be objects.
    let objects = [ByteRange::new(START, medium.len() as u64)];
    let src = &mut Metered::new(medium);
    let located = apfs::Apfs::locate(src, START);
    let without = apfs::Apfs::from_objects(src, &objects, &Spans::default());
    for container in [located, without].into_iter().flatten() {
        check_files(&container.recover_deleted(src, &objects), medium);
    }
}

/// An APFS container with a snapshot and a second volume, from which a file in
/// two leaves is deleted. It was in two folders that are in each other. And where
/// its objects lie.
fn apfs_container() -> (Vec<u8>, Vec<usize>) {
    const BLOCK: usize = volumes::APFS_BLOCK;
    let at = volumes::APFS_DATA_AT;
    let mut container = ApfsContainer::new(at + 8 * BLOCK);
    let mut gone = container.add(&blank(&[(at, BLOCK), (at + 4 * BLOCK, BLOCK)]));
    let kept = container.add(&blank(&[(at + BLOCK, BLOCK)]));
    let [mut one, mut other] = ["one", "other"].map(|name| container.folder(name));
    (one.parent, other.parent, gone.parent) = (other.number, one.number, one.number);
    let (first, rest) = gone.split(1);
    let leaf = [&rest, &kept, &one, &other];
    container.write(volumes::APFS_VOLUME, &[&[&first], &leaf]);
    container.write(volumes::APFS_VOLUME + 1, &[&[&kept]]);
    container.snapshot(volumes::APFS_VOLUME);
    container.commit();
    container.write(volumes::APFS_VOLUME, &[&[&kept]]);
    container.commit();
    let mut objects = container.object_offsets().to_vec();
    objects.push(0);
    (container.into_bytes(), objects)
}

#[test]
fn apfs_containers() {
    let (bytes, objects) = apfs_container();
    let cyclic = objects.iter().map(|&at| {
        let mut bytes = bytes.clone();
        volumes::make_apfs_node_cyclic(&mut bytes, at);
        Input::from(bytes)
    });
    withstands(read_apfs, 0, cyclic);
    let seal = |&at| -> Seal { (at..at + volumes::APFS_BLOCK, volumes::update_apfs_checksum) };
    let seals = objects.iter().map(seal).collect();
    withstands(read_apfs, 5, [Input { bytes, seals }]);
}

fn read_btrfs(medium: &[u8]) {
    let mut found = fs::FsStructures::default();
    fs::scan_window(medium, START, &mut found);
    found.normalize();
    let blocks = &found.btrfs_blocks;
    let src = &mut Metered::new(medium);
    let anchor = ByteOffset::new(volumes::BTRFS_SUPERBLOCK_AT as u64);
    let located = btrfs::Btrfs::locate(src, anchor, blocks);
    let without = btrfs::Btrfs::from_blocks(src, blocks, &[], &[]);
    for volume in located.into_iter().chain(without) {
        check_files(&volume.recover_deleted(src, blocks), medium);
    }
}

/// A btrfs volume with a snapshot, from which a file in two pieces is deleted. It
/// was in two folders that are in each other. And where its tree blocks lie.
fn btrfs_volume() -> (Vec<u8>, Vec<usize>) {
    let at = volumes::BTRFS_DATA_AT;
    let mut volume = BtrfsVolume::new(at + 32 * 1024);
    let mut gone = volume.add(&blank(&[(at, 4096), (at + 16 * 1024, 4096)]));
    let kept = volume.add(&blank(&[(at + 4096, 4096)]));
    let [mut one, mut other] = ["one", "other"].map(|name| volume.folder(name));
    (one.parent, other.parent, gone.parent) = (other.number, one.number, one.number);
    volume.write(volumes::BTRFS_FS_TREE, &[&[&gone], &[&kept, &one, &other]]);
    volume.snapshot(256, volumes::BTRFS_FS_TREE);
    volume.commit();
    volume.write(volumes::BTRFS_FS_TREE, &[&[&kept]]);
    volume.commit();
    let blocks = volume.tree_block_offsets().to_vec();
    (volume.into_bytes(), blocks)
}

#[test]
fn btrfs_volumes() {
    let superblock = volumes::BTRFS_SUPERBLOCK_AT;
    let mut seals: Vec<Seal> = vec![(
        superblock..superblock + 4096,
        volumes::update_btrfs_checksum,
    )];
    let (bytes, blocks) = btrfs_volume();
    for &block in &blocks {
        seals.push((
            block..block + volumes::BTRFS_NODE,
            volumes::update_btrfs_checksum,
        ));
    }
    let bare = bytes[superblock..superblock + 4096].to_vec();
    let cyclic = blocks.iter().map(|&block| {
        let mut bytes = bytes.clone();
        volumes::make_btrfs_node_cyclic(&mut bytes, block);
        Input::from(bytes)
    });
    withstands(read_btrfs, 0, cyclic);
    withstands(read_btrfs, 5, [Input { bytes, seals }, bare.into()]);
}

fn read_residue(medium: &[u8]) {
    let mut found = fs::FsStructures::default();
    fs::scan_window(medium, START, &mut found);
    found.normalize();
    let sectors = medium.len() / 512;
    assert!(found.headers.len() <= sectors && found.ntfs_tables.len() <= sectors);
    assert!(found.ntfs_index_entries.len() <= medium.len() / 8);
}

#[test]
fn residue_of_earlier_formats() {
    let file = blank(&[(80 * 1024, 4096)]);
    let inputs = [
        volumes::ext4_volume(128 * 1024, &file),
        fat_volume(FatVolume::fat16(128 * 1024, 4096), &[0; 4096]),
        fat_volume(FatVolume::fat32(128 * 1024, 4096), &[0; 4096]),
        fat_volume(FatVolume::exfat(128 * 1024, 4096), &[0; 4096]),
        ntfs_volume(),
        apfs_container().0,
        btrfs_volume().0,
        vec![0; 64 * 1024],
    ];
    withstands(read_residue, 7, inputs.map(Input::from));
}

// Images

fn read_jpeg(bytes: &[u8]) {
    let (src, scratch) = (&mut Metered::new(bytes), &mut Scratch::new());
    let end = bytes.len() as u64;
    let verdict = jpeg::validate(src, START, end, scratch).expect("read");
    check_verdict(&verdict, START, end);
    if let Some(found) = jpeg::thumbnail(src, START, end, scratch).expect("read") {
        assert!(found.end().is_some_and(|at| at.get() <= end), "{found:?}");
    }
    let listed = jpeg::appended_images(src, START, end, scratch).expect("read");
    assert!(listed.len() <= bytes.len() / 16, "{listed:?}");

    let scan = entropy::scan(src, START, end, scratch).expect("read");
    assert!(scan.mcus_decoded <= scan.mcus_required, "{scan:?}");
    assert!(
        scan.last_mcu_end <= scan.end && scan.end.get() <= end,
        "{scan:?}"
    );
    assert_eq!(scan.is_complete(), scan.stop == entropy::ScanStop::Complete);

    let _ = jpeg::metadata(bytes);
    if let Some(lender) = HeaderDonor::from_reference(bytes) {
        assert!(lender.header(scratch).is_some(), "it reads nothing");
    }
}

/// An image lies between where it was looked for and the end of the medium, and
/// so does the beginning of one.
fn check_verdict(verdict: &Verdict, start: ByteOffset, end: u64) {
    let is_right = match verdict {
        Verdict::Whole(length) => (1..=end - start.get()).contains(length),
        Verdict::Broken(broken) => {
            let ends = [
                start,
                broken.decoded_end,
                broken.break_at,
                ByteOffset::new(end),
            ];
            broken.start == start && broken.decoded_mcus <= broken.required_mcus && ends.is_sorted()
        }
        Verdict::NotAnImage => true,
    };
    assert!(is_right, "{verdict:?} at {start:?} in {end} bytes");
}

fn camera_jpeg() -> Vec<u8> {
    images::Jpeg::new()
        .with_capture("Make", "Model", "2016:07:04 11:22:33", (4128, 3096))
        .build()
}

#[test]
fn jpeg_streams() {
    use argos_engine::fixture::images::{
        Jpeg, photo_jpeg, photo_jpeg_rgb, photo_jpeg_with_restarts,
    };
    let thumbnail = Jpeg::new().with_entropy_bytes(128).build();
    let inputs = [
        Jpeg::new().with_restart_interval(4).build(),
        Jpeg::new().with_exif_thumbnail(&thumbnail).build(),
        images::with_appended_images(&thumbnail, &[&thumbnail; 2], 512),
        camera_jpeg(),
        photo_jpeg(32, 24, 0x51ED_2A11),
        photo_jpeg_rgb(32, 24, 0x0F1E_2D3C),
        photo_jpeg_with_restarts(32, 24, 0x4B5A_6978, 1),
    ];
    withstands(read_jpeg, 2, inputs.map(Input::from));
}

fn read_exif(tiff: &[u8]) {
    let _ = jpeg::exif::metadata(tiff);
    if let Some(found) = jpeg::exif::thumbnail(tiff) {
        assert!(!found.is_empty() && found.end <= tiff.len(), "{found:?}");
    }
}

#[test]
fn exif_blocks() {
    use argos_engine::fixture::images::{exif_capture, exif_payload};
    // What the reader takes begins after the `Exif\0\0` prefix.
    let inputs = [
        exif_payload(&[7; 32], false),
        exif_payload(&[7; 32], true),
        exif_capture("Make", "Model", "2016:07:04 11:22:33", (4128, 3096)),
    ];
    withstands(
        read_exif,
        1,
        inputs.map(|payload| payload[6..].to_vec().into()),
    );
}

fn read_png(bytes: &[u8]) {
    let (src, end) = (&mut Metered::new(bytes), bytes.len() as u64);
    let verdict = png::validate(src, START, end, &mut Scratch::new());
    check_verdict(&verdict.expect("read"), START, end);
}

/// A PNG with the checksums of its chunks, at the bit depth `depth`.
fn png_input(depth: u8) -> Input {
    let (width, height) = (6, 5);
    // A row is the filter it was stored under, which is none, and its samples.
    let mut row = vec![0];
    row.extend((0..width * 3 * u32::from(depth) / 8).map(|at| (at * 37).to_le_bytes()[0]));
    let raw = row.repeat(height as usize);
    let mut bytes = images::png_from_scanlines(width, height, &raw);
    bytes[24] = depth;
    images::update_png_checksums(&mut bytes);
    let seal: Seal = (0..bytes.len(), |bytes, _| {
        images::update_png_checksums(bytes);
    });
    Input {
        bytes,
        seals: vec![seal],
    }
}

#[test]
fn png_streams() {
    let unsealed = images::png(24, 16);
    withstands(read_png, 1, [png_input(8), png_input(16), unsealed.into()]);
}

/// The format is what the first bytes say, as it is for the engine.
///
/// Images from [`LARGE`] to the most the decoder takes are left out. One may
/// rightly hold 640 MiB, which would hide what another reader should not hold.
fn read_pixels(bytes: &[u8]) {
    const LARGE: u64 = 4 * 1024 * 1024;
    let format = carve::identify(bytes).unwrap_or(Format::Jpeg);
    let declared = raster::dimensions(format, bytes);
    let (width, height) = declared.unwrap_or_default();
    let pixels = u64::from(width) * u64::from(height);
    if (LARGE..=raster::MAX_RGBA_PIXELS).contains(&pixels) {
        return;
    }
    if let Some(image) = raster::decode_rgba(format, bytes) {
        assert_eq!(declared, Some((image.width(), image.height())));
        assert_eq!(image.rgba().len() as u64, pixels * 4);
        assert!((1..LARGE).contains(&pixels), "{pixels} pixels");
    }
}

#[test]
fn pixels_of_damaged_images() {
    use argos_engine::fixture::images::{photo_jpeg, photo_jpeg_rgb};
    let inputs = [
        photo_jpeg(16, 16, 0x51ED_2A11).into(),
        photo_jpeg_rgb(16, 16, 0x0F1E_2D3C).into(),
        png_input(8),
        png_input(16),
    ];
    withstands(read_pixels, 1, inputs);
}

/// The only decoder with `unsafe` in it is the PNG one, in what it does with
/// sixteen-bit samples. CI runs this one test under Miri.
#[test]
fn a_sixteen_bit_png_decodes() {
    let image = raster::decode_rgba(Format::Png, &png_input(16).bytes).expect("a valid image");
    assert_eq!((image.width(), image.height()), (6, 5));
}

/// What a medium looks like is the same however it was read. A block of it is
/// what a look at that block alone says, or could be a smooth part of the
/// picture beside it.
fn read_surface(medium: &[u8]) {
    const BLOCK: usize = carve::BLOCK_BYTES;
    // The medium goes on in front of what is given, and not by whole blocks.
    let start = 5 * BLOCK - 700;
    let mut whole = BlockMap::default();
    whole.add_window(medium, ByteOffset::new(start as u64));
    whole.normalize();
    let mut parts = BlockMap::default();
    for from in (0..medium.len()).step_by(3 * BLOCK + 512).rev() {
        let end = medium.len().min(from + 4 * BLOCK + 512);
        let mut part = BlockMap::default();
        part.add_window(&medium[from..end], ByteOffset::new((start + from) as u64));
        parts.merge(part);
    }
    parts.normalize();
    assert_eq!(parts, whole);

    let has = |runs: &[ByteRange], at: usize| {
        let block = ByteRange::new(ByteOffset::new((start + at) as u64), BLOCK as u64);
        runs.iter().any(|run| run.contains(block))
    };
    let blocks = medium.get(700..).unwrap_or_default().as_chunks::<BLOCK>().0;
    for (index, block) in blocks.iter().enumerate() {
        let at = 700 + index * BLOCK;
        let mut alone = BlockMap::default();
        alone.add_window(block, START);
        if has(&whole.jpeg, at) {
            assert!(!alone.jpeg.is_empty() || !block.contains(&0xFF), "{at}");
        } else {
            assert_eq!(alone.jpeg, [], "{at}");
        }
        let is_blank = block.iter().all(|byte| *byte == block[0]);
        assert_eq!(has(&whole.blank, at), is_blank, "{at}");
    }
}

#[test]
fn surfaces_of_anything() {
    use argos_engine::fixture::images::{Disk, photo_jpeg, photo_jpeg_with_restarts};
    // Blocks of a scan, which begin 700 bytes in.
    let photograph = photo_jpeg(320, 240, 0x51ED_2A11);
    let restarted = photo_jpeg_with_restarts(320, 240, 0x51ED_2A12, 8);
    let inputs = [
        photograph[1000..10_000].to_vec(),
        restarted[2000..7000].to_vec(),
        Disk::noisy(5000, 0x2468_ACE0).into_bytes(),
        [[0; 5000], [0xFF; 5000]].concat(),
    ];
    withstands(read_surface, 31, inputs.map(Input::from));
}

/// Looks for every signature, then for the rest of whatever breaks.
fn read_fragments(medium: &[u8]) {
    let (src, scratch) = (&mut Metered::new(medium), &mut Scratch::new());
    let len = medium.len() as u64;
    let limits = SearchLimits {
        max_hypotheses: 64,
        max_fragments: 4,
        ..SearchLimits::default()
    };
    let mut hits = Vec::new();
    Detector::new().find_signatures(medium, START, 8, &mut hits);
    let mut broken = Vec::new();
    for hit in hits {
        let verdict = carve::validate(hit.format, src, hit.offset, len, scratch);
        let verdict = verdict.expect("read");
        check_verdict(&verdict, hit.offset, len);
        if let Verdict::Broken(found) = verdict {
            broken.push(found);
        }
    }
    // A saved session names the images to finish, and a manifest may name any
    // place at all: here, one its first bytes choose.
    if let Some(&[low, high, after, format]) = medium.first_chunk() {
        let header = ByteOffset::new(u64::from(u16::from_le_bytes([low, high])));
        let break_at = ByteOffset::new(header.get() + 64 * u64::from(after));
        broken.push(BrokenImage {
            start: header,
            break_at,
            format: [Format::Jpeg, Format::Png][usize::from(format % 2)],
            declared_size: None,
            decoded_mcus: 0,
            required_mcus: 0,
            decoded_end: break_at,
        });
    }
    for header in &broken {
        let search = PieceSearch {
            src: &mut Metered::new(medium),
            medium_len: len,
            taken: &Spans::default(),
            limits,
            must_stop: || false,
            scratch,
        };
        let Ok(found) = search.run(*header) else {
            assert!(header.break_at.get() > len, "{header:?} is on the medium");
            continue;
        };
        if let Some(found) = found.reassembly {
            check_whole(&found.extents, Format::Png, medium);
        }
    }
    let headers = broken.iter().map(|broken| broken.start).collect();
    read_photographs(medium, &headers);
}

/// Puts every photograph together that begins at one of `headers`.
fn read_photographs(medium: &[u8], headers: &BTreeSet<ByteOffset>) {
    let (len, scratch) = (medium.len() as u64, &mut Scratch::new());
    let nobody = Spans::default();
    for &header in headers {
        let src = &mut Metered::new(medium);
        let photograph = Photograph::read(src, header, len, ClusterGrid::default(), scratch);
        let Some(photograph) = photograph.expect("read") else {
            continue;
        };
        let (beginning, _) = join::follow_first_piece(src, &photograph, &nobody, len, scratch);
        check_once(&[beginning.range], medium);
        let src = &mut Metered::new(medium);
        if let Some(broken) = join::find_break(src, &photograph, len, scratch) {
            check_verdict(&Verdict::Broken(broken), header, len);
        }
        let mut strands = DecodableRuns::default();
        let src = &mut Metered::new(medium);
        let source = ScanSource {
            src,
            header: photograph.header(),
            limit: len,
            scratch,
        };
        strands.read(source, 0..len).expect("read");
        let ground = SearchArea {
            runs: &strands,
            taken: &nobody,
            medium_len: len,
        };
        // It goes back to a few places again and again, for each of its joins.
        let src = &mut Cursor::new(medium);
        let (path, _) = join::assemble(src, &photograph, ground, scratch, &|| false);
        let path = path.expect("nothing stopped it");
        if path.is_whole {
            check_whole(&path.extents, Format::Jpeg, medium);
        } else {
            check_once(&path.extents, medium);
        }
    }
}

/// Pieces lie on the medium, and no byte of it is in two of them.
fn check_once(extents: &[ByteRange], medium: &[u8]) {
    let mut held = vec![false; medium.len()];
    for extent in extents {
        let start = usize::try_from(extent.start.get()).expect("an offset");
        let len = usize::try_from(extent.len).expect("a length");
        for held in &mut held[start..][..len] {
            assert!(!std::mem::replace(held, true), "{extents:?}");
        }
    }
}

/// The same, and they are a whole image.
fn check_whole(extents: &[ByteRange], format: Format, medium: &[u8]) {
    check_once(extents, medium);
    let total: u64 = extents.iter().map(|extent| extent.len).sum();
    let mut src = Cursor::new(medium);
    let mut joined = ExtentReader::new(&mut src, extents);
    let verdict = carve::validate(format, &mut joined, START, total, &mut Scratch::new());
    assert!(
        matches!(verdict, Ok(Verdict::Whole(length)) if length == total),
        "{extents:?} is not a whole {format}"
    );
}

#[test]
fn fragmented_images() {
    use argos_engine::fixture::images::{Disk, fragmented, photo_jpeg, photo_png};
    const BLOCK: usize = carve::BLOCK_BYTES;
    let split = [
        photo_jpeg(320, 240, 0x2468_ACE0),
        photo_png(120, 90, 0x2468_ACE1, 8 << 10),
    ]
    .map(|image| fragmented(12 * BLOCK, &image, &[BLOCK, 6 * BLOCK], BLOCK).disk);
    let whole = Disk::filled(8 * BLOCK)
        .with(1_000, &camera_jpeg())
        .with(3 * BLOCK, &images::png(8, 8));
    let inputs = split.into_iter().chain([whole.into_bytes()]);
    withstands(read_fragments, 1_999, inputs.map(Input::from));
}

/// Puts the photograph that begins on `medium` together around what is gone of it. This gives
/// back how many parts it goes on with.
fn put_around_gaps(medium: &[u8]) -> usize {
    let (len, scratch) = (medium.len() as u64, &mut Scratch::new());
    let src = &mut Metered::new(medium);
    let photograph = Photograph::read(src, START, len, ClusterGrid::default(), scratch);
    let Some(photograph) = photograph.expect("read") else {
        return 0;
    };
    let (beginning, _) =
        join::follow_first_piece(src, &photograph, &Spans::default(), len, scratch);
    let mut strands = DecodableRuns::default();
    let source = ScanSource {
        src,
        header: photograph.header(),
        limit: len,
        scratch,
    };
    strands.read(source, 0..len).expect("read");
    let (src, head) = (&mut Metered::new(medium), [beginning.range]);
    let taken: Spans = head.into_iter().collect();
    let leftovers = Leftovers {
        image_ends: &strands.image_ends(),
        orphans: &strands.orphans(&taken),
        taken: &taken,
    };
    let (rebuilt, _) = rebuild::find_remaining_parts(src, &photograph, &head, leftovers, scratch);
    let Some(Rebuilt {
        first_piece_len: beginning,
        parts,
        ..
    }) = &rebuilt
    else {
        return 0;
    };
    assert!(*beginning <= head[0].len, "{rebuilt:?}");
    let own = [ByteRange::new(START, *beginning)].into_iter();
    let extents: Vec<ByteRange> = own.chain(parts.iter().map(|part| part.range)).collect();
    check_once(&extents, medium);
    let data = bytes_in(&extents, medium);
    let rests: Vec<ResumePoint> = parts.iter().map(|part| part.resume_point).collect();
    let is_one = is_image_of(None, &data, &extents, &rests);
    assert!(is_one, "{rebuilt:?} is no photograph");

    // The same as somebody could have written it into a manifest.
    let (&rest, before) = rests.split_last().expect("a part");
    let units = [0, 1, rest.mcu_index - 1, rest.mcu_index + 1, u32::MAX];
    let units = units.map(|mcu_index| ResumePoint { mcu_index, ..rest });
    let skipped = (0..=9).chain([u8::MAX]);
    let skipped = skipped.map(|skipped_bits| ResumePoint {
        skipped_bits,
        ..rest
    });
    let values = [i32::MIN, -2048, 2047, i32::MAX];
    let values = values.map(|value| ResumePoint {
        dc_values: [value; 4],
        ..rest
    });
    let extent = [0, 2, 3, u32::MAX].map(|extent| ResumePoint { extent, ..rest });
    let changed = units.into_iter().chain(skipped).chain(values).chain(extent);
    for rest in changed {
        is_image_of(None, &data, &extents, &[before, &[rest]].concat());
    }
    parts.len()
}

fn read_around_gaps(medium: &[u8]) {
    put_around_gaps(medium);
}

/// Whether `extents`, which hold `data`, can be one photograph that goes on with
/// `rests` behind what is gone, when its header is the first of them or was `lent`. What is
/// made of them is a whole image then.
fn is_image_of(
    lent: Option<&[u8]>,
    data: &[u8],
    extents: &[ByteRange],
    rests: &[ResumePoint],
) -> bool {
    let scratch = &mut Scratch::new();
    let Some(made) = compose(lent, data, extents, rests, scratch) else {
        return false;
    };
    let (bytes, len) = (&mut Cursor::new(&made.bytes), made.bytes.len() as u64);
    let verdict = carve::validate(Format::Jpeg, bytes, START, len, scratch);
    assert!(
        matches!(verdict, Ok(Verdict::Whole(length)) if length == len),
        "{rests:?} make no whole image: {verdict:?}"
    );
    let (_, height) = raster::dimensions(Format::Jpeg, &made.bytes).expect("a size");
    for [first, behind] in made.missing_rows {
        let is_inside = first < behind && behind <= height;
        assert!(is_inside, "rows {first} to {behind} of {height}");
    }
    true
}

#[test]
fn photographs_with_gaps() {
    use argos_engine::fixture::images::Camera;
    let inputs = [
        (Camera::COMPACT, (320, 240), 0x0D0A_0003, &[3][..], 1),
        (Camera::MARKED, (320, 240), 0x0D0A_0008, &[3], 1),
        (Camera::COMPACT, (400, 300), 0x0D0A_0001, &[3, 7], 2),
        // Less than a row of it is gone.
        (Camera::COMPACT, (3072, 96), 0x0D0A_000E, &[5, 10], 2),
    ];
    let inputs = inputs.map(|(camera, size, seed, gone, parts)| {
        let input = with_gaps(camera, size, seed, gone);
        assert_eq!(put_around_gaps(&input), parts, "{} {gone:?}", camera.model);
        input
    });
    withstands(read_around_gaps, 99_991, inputs.map(Input::from));
}

/// A small photograph with something else in place of the blocks that are `gone`.
fn with_gaps(camera: images::Camera, size: (u16, u16), seed: u64, gone: &[usize]) -> Vec<u8> {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let image = camera.picture(size.0, size.1, "2008:07:12 15:30:00", seed);
    let noise = images::Disk::noisy(image.len(), 0x9A11_0000_0000_0001).into_bytes();
    let mut disk = images::Disk::filled(image.len()).with(0, &image);
    for block in gone {
        let of_it = block * BLOCK..(block + 1) * BLOCK;
        disk = disk.with(of_it.start, &noise[of_it]);
    }
    disk.into_bytes()
}

/// Shows the pieces of photographs that `medium` has, by the header that it begins with and
/// by one that no photograph lends. This gives back how many.
fn show_pieces(medium: &[u8]) -> usize {
    let (len, scratch) = (medium.len() as u64, &mut Scratch::new());
    let mut shown = 0;
    let own = HeaderDonor::read(&mut Metered::new(medium), START, len, scratch);
    let typical = HeaderDonor::typical().swap_remove(0);
    let grids = ClusterGrids::from(ClusterGrid::of_blocks(0));
    for lender in own.expect("read").into_iter().chain([typical]) {
        let src = &mut Metered::new(medium);
        let header = lender.header(scratch).expect("it reads nothing");
        let mut strands = DecodableRuns::default();
        let source = ScanSource {
            src,
            header: &header,
            limit: len,
            scratch,
        };
        strands.read(source, 0..len).expect("read");
        for stray in strands.orphans(&Spans::default()) {
            let src = &mut Metered::new(medium);
            let lenders = std::slice::from_ref(&lender);
            let orphan = OrphanData {
                run: stray,
                grids: &grids,
            };
            let (grafts, _) = graft::find_pieces(src, orphan, lenders, scratch, &|| false);
            let ranges: Vec<ByteRange> = grafts.iter().map(|graft| graft.range).collect();
            check_once(&ranges, medium);
            for graft in &grafts {
                let extents = [graft.range];
                let data = bytes_in(&extents, medium);
                let lent = Some(&*graft.donated_header.bytes);
                assert!(
                    is_image_of(lent, &data, &extents, &[graft.resume_point]),
                    "{graft:?}"
                );
            }
            shown += grafts.len();
        }
    }
    shown
}

fn read_pieces(medium: &[u8]) {
    show_pieces(medium);
}

#[test]
fn pieces_of_photographs() {
    use argos_engine::fixture::images::{Camera, Disk};
    const BLOCK: usize = carve::BLOCK_BYTES;
    // Of its data some is gone, or the front of its header.
    let inputs = [
        (Camera::COMPACT, 3 * BLOCK..4 * BLOCK),
        (Camera::MARKED, 3 * BLOCK..4 * BLOCK),
        (Camera::TURNED, 0..1024),
    ];
    let inputs = inputs.map(|(camera, gone)| {
        let image = camera.picture(656, 160, "2008:07:12 15:30:00", 0x0D0A_0003);
        let disk = Disk::noisy(image.len(), 0x9A11_0000_0000_0001);
        let disk = disk.with(0, &image[..gone.start]);
        disk.with(gone.end, &image[gone.end..]).into_bytes()
    });
    for input in &inputs {
        assert!(show_pieces(input) > 0, "nothing goes that far");
    }
    withstands(read_pieces, 19_997, inputs.map(Input::from));
}

// What surrounds the readers

/// A whole scan: what it reports is what the medium holds where it says.
fn read_everything(medium: &[u8]) {
    let config = ScanConfig::builder()
        .workers(NonZeroUsize::MIN)
        .min_long_side(0)
        .build()
        .expect("a valid configuration");
    let mut sink = Collector::new();
    let views = vec![Metered::new(medium.to_vec())];
    let source = Medium::new(views, medium.len() as u64);
    ScanSession::new(config)
        .start(source.expect("a medium"), &mut sink, &Discard)
        .expect("a scan that ends");
    for artifact in sink.artifacts() {
        let (extents, rests) = (&artifact.finding.extents, &artifact.finding.resume_points);
        let mut held = bytes_in(extents, medium);
        if !rests.is_empty() {
            let lent = artifact
                .finding
                .donated_header
                .as_ref()
                .map(|lent| &*lent.bytes);
            let made = compose(lent, &held, extents, rests, &mut Scratch::new());
            held = made.expect("the parts of one image").bytes;
        }
        assert_eq!(held, artifact.bytes, "reported bytes are not on the medium");
    }
}

/// The bytes of `medium` in `extents`, one behind the other.
fn bytes_in(extents: &[ByteRange], medium: &[u8]) -> Vec<u8> {
    let mut held = Vec::new();
    for extent in extents {
        let start = usize::try_from(extent.start.get()).expect("an offset");
        let len = usize::try_from(extent.len).expect("a length");
        held.extend_from_slice(&medium[start..][..len]);
    }
    held
}

#[test]
fn whole_scans() {
    let photo = images::photo_jpeg(64, 48, 0x51ED_2A11);
    let at = 80 * 1024;
    let file = FilePlan::new("seed.jpg", at, photo.len()).with_content(photo.clone());
    let btrfs_at = volumes::BTRFS_DATA_AT;
    let apfs_at = volumes::APFS_DATA_AT;
    let [on_btrfs, on_apfs] = [btrfs_at, apfs_at]
        .map(|at| FilePlan::new("seed.jpg", at, photo.len()).with_content(photo.clone()));
    let inputs = [
        volumes::ntfs_volume(128 * 1024, &file),
        volumes::ext4_volume(128 * 1024, &file),
        fat_volume(FatVolume::fat16(128 * 1024, 512), &photo),
        fat_volume(FatVolume::fat32(128 * 1024, 512), &photo),
        fat_volume(FatVolume::exfat(128 * 1024, 512), &photo),
        volumes::apfs_container(apfs_at + 64 * 1024, &on_apfs),
        volumes::btrfs_volume(btrfs_at + 64 * 1024, &on_btrfs),
        with_gaps(images::Camera::COMPACT, (400, 300), 0x0D0A_0001, &[3, 7]),
    ];
    withstands(read_everything, 9_973, inputs.map(Input::from));
}

/// A manifest is a file somebody else may have written.
fn read_manifest(json: &[u8]) {
    let session = tempfile::tempdir().expect("a directory");
    let path = session.path().join("manifest.json");
    std::fs::write(&path, json).expect("write");
    let Ok(manifest) = Manifest::read(session.path()) else {
        return;
    };
    let mut folder = Folder::create(session.path(), None).expect("the directory");
    manifest.write(&mut folder).expect("write");
    let written = std::fs::read(&path).expect("what was just written");
    let again = Manifest::read(session.path()).expect("what was just written");
    again.write(&mut folder).expect("write");
    let rewritten = std::fs::read(&path).expect("what was just written");
    assert_eq!(rewritten, written, "a manifest changes when written again");
}

#[test]
fn manifests() {
    let json = include_bytes!("../../argos/tests/manifest.snapshot.json");
    withstands(read_manifest, 97, [json.to_vec().into()]);
    let text = String::from_utf8_lossy(json);
    let numbers = [
        "-1",
        "18446744073709551615",
        "18446744073709551616",
        "1e999",
        "null",
    ];
    let changed = text.match_indices(": ").flat_map(|(at, _)| {
        let (before, after) = text.split_at(at + 2);
        let end = after.find([',', '\n']).unwrap_or(after.len());
        numbers.map(|number| {
            format!("{before}{number}{}", &after[end..])
                .into_bytes()
                .into()
        })
    });
    withstands(read_manifest, 0, changed.collect::<Vec<Input>>());
}

// The damage

/// A medium that may be read only [`TIMES`] over.
///
/// This is what finds a loop, a structure many others name, or a search with
/// no end: on any machine, and at the read that goes too far.
struct Metered<B> {
    bytes: Cursor<B>,
    left: u64,
}

/// How many times over a reader may go through its input. The most any of them
/// needs is five, for the readers that look at one NTFS volume in turn.
const TIMES: u64 = 8;

/// What a reader may read besides, which is what the fixed-size reads of an
/// almost empty input come to.
const SPARE_BYTES: u64 = 64 * 1024;

impl<B: AsRef<[u8]>> Metered<B> {
    fn new(bytes: B) -> Self {
        Self {
            left: bytes.as_ref().len() as u64 * TIMES + SPARE_BYTES,
            bytes: Cursor::new(bytes),
        }
    }
}

impl<B: AsRef<[u8]>> Read for Metered<B> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.bytes.read(buf)?;
        let left = self.left.checked_sub(read as u64);
        self.left = left.expect("no reader goes over its input this many times");
        Ok(read)
    }
}

impl<B: AsRef<[u8]>> Seek for Metered<B> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.bytes.seek(pos)
    }
}

/// Combinations of damage tried on each input.
const COMBINATIONS: u64 = 4_000;

/// Longest one input may hold a reader. The slowest takes a quarter of a
/// second on a desktop; the rest is room for a machine that is busy with
/// others, or slow.
const PATIENCE: Duration = Duration::from_secs(20);

/// Most memory the process may ever have held, in KiB. All the readers here
/// together, on inputs of a few hundred kilobytes, hold a third of it.
const MEMORY_KIB: u64 = 128 * 1024;

/// Bytes in a field, and whether the highest comes first.
const FIELDS: [(usize, bool); 7] = [
    (1, false),
    (2, false),
    (2, true),
    (4, false),
    (4, true),
    (8, false),
    (8, true),
];

/// A stretch of an input under one checksum, and what computes it again given
/// the input and where the stretch begins.
type Seal = (Range<usize>, fn(&mut [u8], usize));

/// A valid input.
struct Input {
    bytes: Vec<u8>,
    seals: Vec<Seal>,
}

impl From<Vec<u8>> for Input {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            seals: Vec::new(),
        }
    }
}

/// One way of damaging an input. The same value always does the same thing, so
/// a failure is repeated by the value it prints.
#[derive(Clone, Copy, Debug)]
enum Damage {
    Nothing,
    CutAt(usize),
    /// The low `width` bytes of `value`, in one byte order or the other.
    Field {
        at: usize,
        width: usize,
        value: u64,
        big_endian: bool,
    },
    Copied {
        from: usize,
        to: usize,
        bytes: usize,
    },
    /// Up to eight of the others, drawn from this seed.
    Several(u64),
}

impl Input {
    /// Positions that hold structure: those within eight bytes of something
    /// other than zero.
    fn structure(&self) -> Vec<usize> {
        let near = |at: usize| at.saturating_sub(8)..(at + 8).min(self.bytes.len());
        (0..self.bytes.len())
            .filter(|&at| self.bytes[near(at)].iter().any(|&byte| byte != 0))
            .collect()
    }

    /// Damages `bytes`, a copy of this input.
    fn apply(&self, damage: Damage, structure: &[usize], bytes: &mut Vec<u8>) {
        let at = match damage {
            Damage::Nothing => return,
            Damage::CutAt(at) => return bytes.truncate(at),
            Damage::Field {
                at,
                width,
                value,
                big_endian,
            } => {
                let mut field = value.to_le_bytes();
                if big_endian {
                    field[..width].reverse();
                }
                put(bytes, at, &field[..width]);
                at
            }
            Damage::Copied {
                from,
                to,
                bytes: count,
            } => {
                let end = (from + count).min(bytes.len());
                let stretch = bytes[from.min(end)..end].to_vec();
                put(bytes, to, &stretch);
                to
            }
            Damage::Several(seed) => {
                let mut state = seed;
                for _ in 0..=draw(&mut state) % 8 {
                    let one = draw_damage(&mut state, structure);
                    self.apply(one, structure, bytes);
                }
                return;
            }
        };
        for (covered, renew) in &self.seals {
            if covered.contains(&at) && covered.end <= bytes.len() {
                renew(bytes, covered.start);
            }
        }
    }
}

/// An input with structure at these positions cut or changed in one place, every
/// way there is.
fn single(structure: &[usize]) -> impl Iterator<Item = Damage> {
    let cuts = structure.iter().copied().map(Damage::CutAt);
    let fields = structure.iter().flat_map(|&at| {
        FIELDS.into_iter().flat_map(move |(width, big_endian)| {
            let top = 1_u64 << (width * 8 - 1);
            [0, 1, top - 1, top, u64::MAX].map(|value| Damage::Field {
                at,
                width,
                value,
                big_endian,
            })
        })
    });
    // Neighbouring positions are one stretch; an input that is all one
    // stretch is taken in eighths.
    let mut stretches: Vec<Range<usize>> = Vec::new();
    for &at in structure {
        match stretches.last_mut() {
            Some(last) if last.end == at => last.end = at + 1,
            _ => stretches.push(at..at + 1),
        }
    }
    if let [only] = stretches.as_slice() {
        let eighth = only.len().div_ceil(8);
        stretches = only
            .clone()
            .step_by(eighth)
            .map(|at| at..at + eighth)
            .collect();
    }
    let copies: Vec<Damage> = stretches
        .iter()
        .flat_map(|from| {
            stretches.iter().map(|to| Damage::Copied {
                from: from.start,
                to: to.start,
                bytes: from.len(),
            })
        })
        .collect();
    cuts.chain(fields).chain(copies)
}

/// Writes as much of `value` at `at` as fits.
fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    let room = bytes.len().saturating_sub(at).min(value.len());
    bytes[at..][..room].copy_from_slice(&value[..room]);
}

/// The next number of a fixed sequence (`splitmix64`).
fn draw(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut word = *state;
    word = (word ^ (word >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    word = (word ^ (word >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    word ^ (word >> 31)
}

/// A field with an extreme, a small or a random value, or a field copied from
/// elsewhere, which is what makes one pointer into another.
fn draw_damage(state: &mut u64, structure: &[usize]) -> Damage {
    let mut position = || {
        let index = draw(state) % structure.len() as u64;
        structure[usize::try_from(index).expect("below a length")]
    };
    let (at, from) = (position(), position());
    let width = 1 << (draw(state) % 4);
    let value = match draw(state) % 4 {
        0 => {
            return Damage::Copied {
                from,
                to: at,
                bytes: width,
            };
        }
        1 => draw(state) % 64,
        2 => u64::MAX >> (draw(state) % 64),
        _ => draw(state),
    };
    Damage::Field {
        at,
        width,
        value,
        big_endian: draw(state).is_multiple_of(2),
    }
}

/// Offers `read` every input as it is, then every `stride`-th of its damaged
/// forms. A stride is for a reader too slow to be offered all of them, and
/// zero offers none.
///
/// The reader runs on a thread of its own, so one that never returns is a
/// failure and not a test run that hangs.
fn withstands(read: fn(&[u8]), stride: usize, inputs: impl IntoIterator<Item = Input>) {
    let inputs: Vec<Input> = inputs.into_iter().collect();
    let effort = std::env::var("ARGOS_HOSTILE_ROUNDS")
        .ok()
        .and_then(|rounds| rounds.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    let now = Arc::new(Mutex::new((0, Damage::Nothing, Instant::now())));
    let (running, finished) = mpsc::channel::<()>();
    let reader = thread::spawn({
        let now = Arc::clone(&now);
        move || {
            // Dropped when this thread ends, whichever way it ends.
            let _running = running;
            for (index, input) in inputs.iter().enumerate() {
                let structure = input.structure();
                let mut bytes = input.bytes.clone();
                let mut offer = |damage| {
                    *lock(&now) = (index, damage, Instant::now());
                    input.apply(damage, &structure, &mut bytes);
                    read(&bytes);
                    bytes.clone_from(&input.bytes);
                };
                offer(Damage::Nothing);
                if stride == 0 || structure.is_empty() {
                    continue;
                }
                let combinations = COMBINATIONS * effort as u64;
                single(&structure)
                    .chain((0..combinations).map(Damage::Several))
                    .step_by(stride.div_ceil(effort))
                    .for_each(offer);
            }
        }
    });
    while finished.recv_timeout(Duration::from_millis(50)) == Err(RecvTimeoutError::Timeout) {
        let (index, damage, since) = *lock(&now);
        let elapsed = since.elapsed();
        assert!(
            elapsed < PATIENCE,
            "input {index}, {damage:?}: still reading after {elapsed:?}"
        );
        let held = most_memory_kib();
        assert!(
            held < MEMORY_KIB,
            "input {index}, {damage:?}: {held} KiB held"
        );
    }
    if reader.join().is_err() {
        let (index, damage, _) = *lock(&now);
        panic!("input {index}, {damage:?}: refused to survive");
    }
}

fn lock<T>(shared: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The most memory this process has held at once, where the system says.
fn most_memory_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let line = status
                .lines()
                .find_map(|line| line.strip_prefix("VmHWM:"))?;
            line.split_whitespace().next()?.parse().ok()
        })
        .unwrap_or(0)
}

/// A deleted file whose content is all zeros, so that the damage falls on what
/// describes it.
fn blank(parts: &[(usize, usize)]) -> FilePlan {
    let bytes = parts.iter().map(|&(_, bytes)| bytes).sum();
    FilePlan::fragmented("seed.jpg", parts).with_content(vec![0; bytes])
}
