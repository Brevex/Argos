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
use std::io::Cursor;
use std::num::NonZeroUsize;
use std::{iter, slice};

use argos_engine::ScanConfig;
use argos_engine::carve::compose::compose;
use argos_engine::carve::entropy::{JpegHeader, ScanSource};
use argos_engine::carve::graft::{self, HeaderDonor, OrphanData};
use argos_engine::carve::join::{self, Photograph, SearchArea};
use argos_engine::carve::png::{self, PieceSearch, SearchLimits};
use argos_engine::carve::rebuild::{self, Leftovers};
use argos_engine::carve::runs::DecodableRuns;
use argos_engine::carve::{
    self, BLOCK_BYTES as BLOCK, BlockMap, BrokenImage, ClusterGrid, ClusterGrids, Detector,
    ExtentReader, Scratch, Verdict, entropy, jpeg, raster,
};
use argos_engine::finding::{ByteOffset, ByteRange, Format, ResumePoint, Spans};
use argos_engine::fixture::images::{
    self, Camera, Disk, Jpeg, TAKEN, exif_capture, exif_payload, fragmented, photo_jpeg,
    photo_jpeg_rgb, photo_jpeg_with_restarts, photo_png,
};
use argos_engine::fixture::volumes::{
    self, ApfsContainer, BtrfsVolume, EXT4_BLOCK, Ext4Volume, FatVolume, FilePlan, NtfsLayout,
    NtfsRecord, NtfsVolume,
};
use argos_engine::fixture::{self, NO_BAD_SECTORS};
use argos_engine::fs::ntfs::{FolderCatalog, IndexEntry};
use argos_engine::fs::{self, Files, KnownFile, Layout, Origin, apfs, btrfs, ext4, fat, ntfs};
use argos_engine::store::{Folder, Manifest};

use damage::{BoundedReader, Checksum, Input, assert_withstands, put};

const START: ByteOffset = ByteOffset::new(0);
const KIB: usize = 1024;

const ORIGINS: [Origin; 2] = [Origin::Current, Origin::Residual];

fn assert_files_fit(files: &Files, medium: &[u8]) {
    const MIN_ENTRY_BYTES: usize = 32;
    const MIN_RUN_BYTES: usize = 512;

    let files = || files.deleted.iter().chain(&files.existing);
    let (count, room) = (files().count(), medium.len() / MIN_ENTRY_BYTES);
    assert!(count <= room, "{count} files where {room} fit");
    for file in files() {
        let (pieces, room) = (file.extents.len(), medium.len() / MIN_RUN_BYTES);
        assert!(pieces <= room, "a file of {pieces} pieces where {room} fit");
        assert_path_ends(file.folder.as_deref());
    }
}

fn assert_known_by_name_alone(files: &[KnownFile]) {
    for file in files {
        assert!(file.name.is_some() && file.extents.is_empty(), "{file:?}");
        assert_path_ends(file.folder.as_deref());
    }
}

fn assert_path_ends(folder: Option<&str>) {
    let names = folder.map_or(0, |folder| folder.split('/').count());
    assert!(names <= 65, "a folder {names} deep");
}

fn blank_file(parts: &[(usize, usize)]) -> FilePlan {
    let bytes = parts.iter().map(|&(_, bytes)| bytes).sum();
    FilePlan::fragmented("seed.jpg", parts).with_content(vec![0; bytes])
}

fn read_partitions(medium: &[u8]) {
    let partitions = fs::partitions(&mut BoundedReader::new(medium), medium.len() as u64);
    assert!(partitions.len() <= 1024, "more slots than are read");
    assert!(partitions.iter().all(|partition| partition.len > 0) || medium.is_empty());
}

#[test]
fn partition_tables() {
    const SECTOR: usize = volumes::SECTOR;

    let gpt = Input {
        bytes: volumes::gpt_image(128 * KIB, &[64..=127, 128..=191]),
        checksums: vec![(SECTOR..34 * SECTOR, volumes::update_gpt_checksums)],
    };
    let [primary, first_logical, second_logical] = [
        [(6, 1, 0x07), (1, 5, 0x05)],
        [(1, 1, 0x83), (2, 2, 0x05)],
        [(1, 1, 0x83), (0, 0, 0)],
    ]
    .map(|table| volumes::mbr(&table));
    let mbr = Disk::zeroed(7 * SECTOR)
        .with(0, &primary)
        .with(SECTOR, &first_logical)
        .with(3 * SECTOR, &second_logical);
    assert_withstands(read_partitions, 1, [gpt, mbr.into_bytes().into()]);
}

fn read_ntfs(medium: &[u8]) {
    let src = &mut BoundedReader::new(medium);
    assert!(ntfs::record_len(medium).is_none_or(|len| len <= medium.len()));
    assert!(ntfs::usn_deletions(medium).len() <= medium.len() / 60);
    let entries = ntfs::index_entries(medium, START);
    assert!(entries.len() <= medium.len() / 8);
    let mut folders = read_ntfs_index(&entries);
    read_ntfs_orphans(src, medium, &mut folders);
    let volume = ntfs::Ntfs::locate(src, START);
    read_ntfs_tables(medium, volume.as_ref(), &mut folders);
    if let Some(volume) = volume {
        read_ntfs_volume(src, medium, volume, &mut folders);
    }
}

fn read_ntfs_index(entries: &[IndexEntry]) -> FolderCatalog<'_> {
    let mut folders = FolderCatalog::from_index_entries(entries);
    for entry in entries {
        assert_path_ends(folders.path_of(entry).as_deref());
    }
    let listed = folders.files_without_record();
    assert!(listed.len() <= entries.len(), "two files of one entry");
    assert_known_by_name_alone(&listed);
    folders
}

fn read_ntfs_orphans(src: &mut BoundedReader<&[u8]>, medium: &[u8], folders: &mut FolderCatalog) {
    const MIN_RUN_BYTES: usize = 3;
    const LAYOUT: Layout = Layout {
        start: START,
        cluster_bytes: 4096,
    };

    let whole = ByteRange::new(START, medium.len() as u64);
    let (mut census, mut described) = (ntfs::Census::default(), 0);
    ntfs::for_each_orphan(src, whole, &mut census, folders, |orphan| {
        described += 1;
        let pieces = orphan.extents_in(LAYOUT);
        let count = pieces.len();
        assert!(MIN_RUN_BYTES * count <= medium.len(), "{count} pieces");
        let layout = pieces
            .first()
            .and_then(|first| orphan.layout_with_content_at(first.start));
        assert!(layout.is_none_or(|layout| layout == LAYOUT), "{layout:?}");
        let ends_before_its_records = orphan.layout_with_content_at(ByteOffset::new(u64::MAX));
        assert_eq!(ends_before_its_records, None);
    });
    assert!(census.valid >= census.in_use.max(described));
    assert!(census.seen >= census.valid);
    assert!(census.seen <= medium.len() as u64 / 512);
}

fn read_ntfs_tables(medium: &[u8], known: Option<&ntfs::Ntfs>, folders: &mut FolderCatalog) {
    let cluster = volumes::NTFS_CLUSTER as u64;
    let mirror = (medium.len() as u64 / cluster).saturating_sub(2);
    let tables = [4, mirror].map(|first| ByteOffset::new(first * cluster));
    for known in [Vec::new(), known.into_iter().collect()] {
        let src = &mut BoundedReader::new(medium);
        for mut volume in ntfs::Ntfs::from_tables(src, &tables, &known) {
            assert_files_fit(&volume.recover_deleted(src, &[], folders), medium);
        }
    }
}

fn read_ntfs_volume(
    src: &mut BoundedReader<&[u8]>,
    medium: &[u8],
    mut volume: ntfs::Ntfs,
    folders: &mut FolderCatalog,
) {
    let deletions = volume.change_journal(src);
    let files = volume.recover_deleted(src, &deletions, folders);
    assert_files_fit(&files, medium);
    let files = || files.deleted.iter().chain(&files.existing);
    let records: BTreeSet<_> = files().map(|file| file.source_object).collect();
    assert_eq!(records.len(), files().count(), "one record reported twice");
    let _ = volume.creation_time(volumes::NTFS_FIRST_FILE);

    volume.release_shared_table(&volume.clone());
    let files = volume.recover_deleted(src, &deletions, folders);
    assert!(files.deleted.is_empty() && files.existing.is_empty());
    assert!(volume.table_ranges().count() <= 1, "more than the mirror");
}

fn ntfs_index_with_looping_folders() -> Vec<u8> {
    let file = |name| volumes::ntfs_file_name(name, volumes::NTFS_CREATED, 8192);
    let folder = |parent, name| {
        let times = volumes::NTFS_CREATED..volumes::NTFS_WRITTEN;
        volumes::ntfs_folder_name(volumes::ntfs_reference(parent, 1), name, times)
    };
    let entries = [
        (40, folder(41, "one")),
        (41, folder(40, "other")),
        (24, file("seed.jpg")),
        (25, file("other.jpg")),
    ];
    volumes::ntfs_index_buffer(&entries, &[25])
}

fn ntfs_change_journal() -> Vec<u8> {
    let entry = |name, record| volumes::usn_deletion(name, record, volumes::NTFS_DELETED);
    [entry("seed.jpg", 24), entry("other.jpg", 25)].concat()
}

fn ntfs_volume() -> Vec<u8> {
    let layout = NtfsLayout {
        table: vec![(4, 3), (8, 2), (7, 1), (10, 2)],
        ..NtfsLayout::default()
    };
    let mut volume = NtfsVolume::with_layout(64 * KIB, layout);

    let in_two_records = NtfsRecord::deleted("seed.jpg")
        .attribute_list("", &[(0, 24), (1, 25)])
        .stream("", &[(12, 1)], 8192);
    volume.add(in_two_records);
    volume.add(NtfsRecord::extension(24).continued_stream("", 1, &[(13, 1)]));

    let folder_in_itself = volumes::ntfs_reference(29, 1);
    let held_in_its_record = NtfsRecord::deleted("small.png")
        .in_folder(folder_in_itself)
        .attribute(0x80, &[7; 600]);
    volume.add(held_in_its_record);
    let with_a_cluster_of_the_first = NtfsRecord::live("kept.jpg")
        .in_folder(folder_in_itself)
        .stream("", &[(13, 1), (3, 1)], 8000);
    volume.add(with_a_cluster_of_the_first);

    let journal = ntfs_change_journal();
    let runs = [(volumes::NTFS_HOLE, 3), volume.write(1, &journal)];
    let size = 3 * volumes::NTFS_CLUSTER + journal.len();
    volume.add(NtfsRecord::live("$UsnJrnl").stream("$J", &runs, size as u64));
    let folder = NtfsRecord::live("folder").as_folder();
    assert_eq!(volume.add(folder.in_folder(folder_in_itself)), 29);
    volume.write(2, &ntfs_index_with_looping_folders());
    volume.into_bytes()
}

fn ntfs_volume_with_repeated_table() -> Vec<u8> {
    let mut volume = NtfsVolume::new(64 * KIB);
    let table = NtfsRecord::live("$MFT").stream("", &[(4, 1); 200], 200 * 4096);
    volume.set(0, table);
    volume.into_bytes()
}

fn ntfs_volume_with_repeated_extensions() -> Vec<u8> {
    let layout = NtfsLayout {
        table: vec![(4, 25)],
        ..NtfsLayout::default()
    };
    let mut volume = NtfsVolume::with_layout(128 * KIB, layout);
    for number in (volumes::NTFS_FIRST_FILE..100).step_by(2) {
        let file = NtfsRecord::deleted("seed.jpg").attribute_list("", &[(0, number + 1); 20]);
        volume.set(number, file);
        let empty_extension = NtfsRecord::extension(number).continued_stream("", 0, &[]);
        volume.set(number + 1, empty_extension);
    }
    volume.into_bytes()
}

#[test]
fn ntfs_volumes_and_records() {
    assert_withstands(read_ntfs, 3, [ntfs_volume().into()]);
    let record = NtfsRecord::deleted("seed.jpg")
        .attribute(0x80, &[7; 64])
        .into_bytes(42, volumes::NTFS_RECORD);
    let parts = [
        record,
        ntfs_index_with_looping_folders(),
        ntfs_change_journal(),
    ];
    assert_withstands(read_ntfs, 1, parts.map(Input::from));
    let crafted = [
        ntfs_volume_with_repeated_table(),
        ntfs_volume_with_repeated_extensions(),
    ];
    assert_withstands(read_ntfs, 0, crafted.map(Input::from));
}

fn read_ext4(medium: &[u8]) {
    const SUPERBLOCK: ByteOffset = ByteOffset::new(1024);

    let src = &mut BoundedReader::new(medium);
    let Some(volume) = ext4::Ext4::locate(src, SUPERBLOCK) else {
        return;
    };
    for origin in ORIGINS {
        assert_files_fit(&volume.recover_deleted(src, origin), medium);
    }
}

fn ext4_volume_with_shared_tree(extent_blocks: u32) -> Vec<u8> {
    const MAGIC: u16 = 0xF30A;

    let node = |entries: u16, depth: u16, child: u32| -> Vec<u8> {
        let header = [MAGIC, entries, entries, depth, 0, 0];
        let entry = if depth > 0 {
            [0, child, 0]
        } else {
            [0, extent_blocks, child]
        };
        let entries = entry.repeat(entries.into()).into_iter();
        let header = header.into_iter().flat_map(u16::to_le_bytes);
        header.chain(entries.flat_map(u32::to_le_bytes)).collect()
    };
    let file = blank_file(&[(40 * EXT4_BLOCK, EXT4_BLOCK)]);
    let mut volume = volumes::ext4_volume(64 * EXT4_BLOCK, &file);
    let inode = volumes::EXT4_JOURNALED_CREATION_AT;
    let [low_size, high_size, tree] = [4, 108, 40].map(|field| inode + field);
    put(&mut volume, low_size, &[0xFF; 4]);
    put(&mut volume, high_size, &[0xFF; 4]);
    put(&mut volume, tree, &node(4, 5, 20));
    for (depth, block) in (0..5).rev().zip(20..) {
        let at = block as usize * EXT4_BLOCK;
        put(&mut volume, at, &node(84, depth, block + 1));
    }
    volume
}

fn ext4_volume_with_files_in_folders() -> Vec<u8> {
    let at = |block| volumes::EXT4_DATA_AT + block * EXT4_BLOCK;
    let mut volume = Ext4Volume::new(at(12));
    let folder = volume.folder(volumes::EXT4_ROOT, "DCIM");
    let more_pieces_than_an_inode_holds = [0, 2, 4, 6, 8].map(|block| (at(block), EXT4_BLOCK));
    volume.add(folder, &blank_file(&more_pieces_than_an_inode_holds));
    volume.add(volumes::EXT4_ROOT, &blank_file(&[(at(10), 2 * EXT4_BLOCK)]));
    volume.into_bytes()
}

fn ext4_volume_with_looping_folders() -> Vec<u8> {
    let mut volume = Ext4Volume::new(volumes::EXT4_DATA_AT + EXT4_BLOCK);
    let one = volume.folder(volumes::EXT4_ROOT, "one");
    let other = volume.folder(one, "other");
    volume.add(other, &blank_file(&[(volumes::EXT4_DATA_AT, EXT4_BLOCK)]));
    let mut bytes = volume.into_bytes();
    let directory_at = |inode: usize| {
        let inode = u32::try_from(inode).expect("a small number");
        let entry_of_itself = [inode, 0x0201_000C].map(u32::to_le_bytes).concat();
        let mut blocks = bytes.chunks(EXT4_BLOCK);
        let index = blocks.position(|block| block.starts_with(&entry_of_itself));
        index.expect("a directory") * EXT4_BLOCK
    };
    let [root, other] = [volumes::EXT4_ROOT, other].map(directory_at);
    bytes[root..root + EXT4_BLOCK].fill(0);
    let name_of_parent = other + 12 + 8;
    assert_eq!(&bytes[name_of_parent..][..2], b"..");
    put(&mut bytes, name_of_parent, b"up");
    bytes
}

#[test]
fn ext4_volumes() {
    let in_two_pieces = [(20, 2), (30, 1)].map(|(at, len)| (at * EXT4_BLOCK, len * EXT4_BLOCK));
    let in_five_pieces = [20, 22, 24, 26, 28].map(|at| (at * EXT4_BLOCK, EXT4_BLOCK));
    let inputs = [blank_file(&in_two_pieces), blank_file(&in_five_pieces)].map(|file| {
        let mut volume = volumes::ext4_volume(64 * EXT4_BLOCK, &file);
        volumes::mark_ext4_blocks_used(&mut volume, &[1..20, 21..23]);
        volume.into()
    });
    assert_withstands(read_ext4, 1, inputs);
    assert_withstands(read_ext4, 1, [ext4_volume_with_files_in_folders().into()]);
    let crafted = [
        ext4_volume_with_shared_tree(0),
        ext4_volume_with_shared_tree(1),
        ext4_volume_with_looping_folders(),
    ];
    assert_withstands(read_ext4, 0, crafted.map(Input::from));
}

fn read_fat(medium: &[u8]) {
    let src = &mut BoundedReader::new(medium);
    let Some(volume) = fat::Fat::locate(src, START) else {
        return;
    };
    let every_cluster: Vec<ByteOffset> = (0..medium.len() as u64)
        .step_by(4096)
        .map(ByteOffset::new)
        .collect();
    let mut some_length = |_: &mut BoundedReader<_>, extents: &[ByteRange]| {
        extents.iter().map(|extent| extent.len).reduce(|a, b| a ^ b)
    };
    let whole_medium = [ByteRange::new(START, medium.len() as u64)];
    for origin in ORIGINS {
        let lookup = fat::ImageLookup {
            starts: &every_cluster,
            whole_len: &mut some_length,
        };
        let files = volume.recover_deleted(src, &whole_medium, lookup, origin);
        assert_files_fit(&files, medium);
        for file in files.deleted.iter().chain(&files.existing) {
            assert_each_byte_once(&file.extents);
        }
    }
}

fn read_card_by_its_folders(medium: &[u8]) {
    const FAMILIES: usize = 2;

    let whole = ByteRange::new(START, medium.len() as u64);
    let mut listed = Vec::new();
    let clues = fat::layout_clues(&mut BoundedReader::new(medium), whole, &mut listed);
    let room = medium.len() / 32 * FAMILIES;
    assert!(clues.len() <= room, "{} clues", clues.len());
    assert!(listed.len() <= room, "{} files", listed.len());
    assert_known_by_name_alone(&listed);
    for clue in &clues {
        for at in [START, clue.folder, whole.end_saturating()] {
            let holds_the_folder = |layout: Layout| layout.start <= clue.folder;
            assert!(clue.candidate_layouts(at).all(holds_the_folder));
        }
    }

    let first_clusters = [
        (
            fs::FsKind::Fat32,
            volumes::FAT32_TABLE_AT + 2 * volumes::SECTOR,
        ),
        (fs::FsKind::ExFat, volumes::EXFAT_TABLE_AT + volumes::SECTOR),
    ];
    for (kind, start) in first_clusters {
        let layout = Layout {
            start: ByteOffset::new(start as u64),
            cluster_bytes: volumes::FAT_CLUSTER as u64,
        };
        let src = &mut BoundedReader::new(medium);
        let Some(volume) = fat::Fat::from_layout(src, kind, layout, layout.start) else {
            continue;
        };
        let range = volume.volume().range;
        assert!(range.end_saturating() <= whole.end_saturating(), "{range}");
        let no_images = fat::ImageLookup {
            starts: &[],
            whole_len: |_: &mut BoundedReader<_>, _: &[ByteRange]| None,
        };
        let files = volume.recover_deleted(src, &[whole], no_images, Origin::Residual);
        assert_files_fit(&files, medium);
    }
}

fn card_with_deleted_file(mut volume: FatVolume, content: &[u8]) -> Vec<u8> {
    let folder = volume.folder(FatVolume::ROOT, "DCIM", 1);
    let gap = volume.write(folder, "gap.txt", &[0]);
    volume.write(folder, "between.txt", &[0]);
    volume.delete(&gap);
    let in_two_pieces = volume.write(folder, "seed photo.jpg", content);
    volume.delete(&in_two_pieces);
    volume.into_bytes()
}

fn card_with_looping_directory() -> Vec<u8> {
    const CLUSTER: usize = volumes::FAT_CLUSTER;
    const ENTRY: usize = 32;

    let mut volume = FatVolume::fat32(128 * KIB, CLUSTER);
    let root = volume.offset_of(FatVolume::ROOT);
    let file = volume.write(FatVolume::ROOT, "SEED.JPG", &[0; 512]);
    volume.delete(&file);
    let mut bytes = volume.into_bytes();
    let deleted_file = bytes[root..root + ENTRY].to_vec();
    for slot in 0..2 * CLUSTER / ENTRY {
        let mut entry = deleted_file.clone();
        if slot % 2 == 1 {
            entry[..12].copy_from_slice(b"FOLDER     \x10");
            entry[26] = 2 + u8::from(slot % 4 == 1);
        }
        put(&mut bytes, root + slot * ENTRY, &entry);
    }
    let links_of_both_clusters = volumes::FAT32_TABLE_AT + 2 * 4;
    put(
        &mut bytes,
        links_of_both_clusters,
        &[3, 0, 0, 0, 2, 0, 0, 0],
    );
    bytes
}

fn card_with_looping_folders() -> Vec<u8> {
    let mut volume = FatVolume::fat32(96 * KIB, volumes::FAT_CLUSTER);
    let one = volume.folder(FatVolume::ROOT, "one", 1);
    let other = volume.folder(one, "other", 1);
    volume.write(other, "seed.jpg", &[0; 9000]);
    let name_of_parent = volume.offset_of(other) + 32;
    let mut bytes = volume.reformatted(volumes::FAT_CLUSTER).into_bytes();
    assert_eq!(&bytes[name_of_parent..][..3], b".. ");
    put(&mut bytes, name_of_parent, b"UP ");
    bytes
}

#[test]
fn fat_and_exfat_volumes() {
    let inputs = [FatVolume::fat16, FatVolume::fat32, FatVolume::exfat]
        .map(|empty| card_with_deleted_file(empty(96 * KIB, 4096), &[0; 9000]).into());
    assert_withstands(read_fat, 1, inputs);
    let crafted = [card_with_looping_directory(), card_with_looping_folders()];
    assert_withstands(read_fat, 0, crafted.map(Input::from));

    let enough_clusters_for_fat16 = FatVolume::fat16(4500 * 512, 512);
    let mut cut_short = card_with_deleted_file(enough_clusters_for_fat16, &[0; 1500]);
    cut_short.truncate(48 * KIB);
    assert_withstands(read_fat, 3, [cut_short.into()]);
}

#[test]
fn fat_and_exfat_volumes_without_a_boot_sector() {
    let inputs = [FatVolume::fat32, FatVolume::exfat]
        .map(|empty| card_with_deleted_file(empty(96 * KIB, 4096), &[0; 13_000]).into());
    assert_withstands(read_card_by_its_folders, 1, inputs);
    let crafted = card_with_looping_directory();
    assert_withstands(read_card_by_its_folders, 0, [crafted.into()]);
}

fn read_apfs(medium: &[u8]) {
    let whole_medium = [ByteRange::new(START, medium.len() as u64)];
    let src = &mut BoundedReader::new(medium);
    let located = apfs::Apfs::locate(src, START);
    let without_superblock = apfs::Apfs::from_objects(src, &whole_medium, &Spans::default());
    for container in located.into_iter().chain(without_superblock) {
        assert_files_fit(&container.recover_deleted(src, &whole_medium), medium);
    }
}

fn apfs_container_and_its_objects() -> (Vec<u8>, Vec<usize>) {
    let at = |block| volumes::APFS_DATA_AT + block * volumes::APFS_BLOCK;
    let mut container = ApfsContainer::new(at(8));
    let block = volumes::APFS_BLOCK;
    let mut gone = container.add(&blank_file(&[(at(0), block), (at(4), block)]));
    let kept = container.add(&blank_file(&[(at(1), block)]));
    let [mut one, mut other] = ["one", "other"].map(|name| container.folder(name));
    (one.parent, other.parent, gone.parent) = (other.number, one.number, one.number);
    let (first, rest) = gone.split(1);
    let leaves: [&[_]; 2] = [&[&first], &[&rest, &kept, &one, &other]];
    container.write(volumes::APFS_VOLUME, &leaves);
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
    let (bytes, objects) = apfs_container_and_its_objects();
    let cyclic = objects.iter().map(|&object| {
        let mut bytes = bytes.clone();
        volumes::make_apfs_node_cyclic(&mut bytes, object);
        Input::from(bytes)
    });
    assert_withstands(read_apfs, 0, cyclic);
    let checksums = objects
        .iter()
        .map(|&object| -> Checksum {
            let covered = object..object + volumes::APFS_BLOCK;
            (covered, volumes::update_apfs_checksum)
        })
        .collect();
    assert_withstands(read_apfs, 5, [Input { bytes, checksums }]);
}

fn read_btrfs(medium: &[u8]) {
    const SUPERBLOCK: ByteOffset = ByteOffset::new(volumes::BTRFS_SUPERBLOCK_AT as u64);

    let blocks = &structures_in(medium).btrfs_blocks;
    let src = &mut BoundedReader::new(medium);
    let located = btrfs::Btrfs::locate(src, SUPERBLOCK, blocks);
    let without_superblock = btrfs::Btrfs::from_blocks(src, blocks, &[], &[]);
    for volume in located.into_iter().chain(without_superblock) {
        assert_files_fit(&volume.recover_deleted(src, blocks), medium);
    }
}

fn structures_in(medium: &[u8]) -> fs::FsStructures {
    let mut found = fs::FsStructures::default();
    fs::scan_window(medium, START, &mut found);
    found.normalize();
    found
}

fn btrfs_volume_and_its_blocks() -> (Vec<u8>, Vec<usize>) {
    let at = |sector| volumes::BTRFS_DATA_AT + sector * volumes::BTRFS_SECTOR;
    let mut volume = BtrfsVolume::new(at(8));
    let sector = volumes::BTRFS_SECTOR;
    let mut gone = volume.add(&blank_file(&[(at(0), sector), (at(4), sector)]));
    let kept = volume.add(&blank_file(&[(at(1), sector)]));
    let [mut one, mut other] = ["one", "other"].map(|name| volume.folder(name));
    (one.parent, other.parent, gone.parent) = (other.number, one.number, one.number);
    let leaves: [&[_]; 2] = [&[&gone], &[&kept, &one, &other]];
    volume.write(volumes::BTRFS_FS_TREE, &leaves);
    volume.snapshot(256, volumes::BTRFS_FS_TREE);
    volume.commit();
    volume.write(volumes::BTRFS_FS_TREE, &[&[&kept]]);
    volume.commit();
    let blocks = volume.tree_block_offsets().to_vec();
    (volume.into_bytes(), blocks)
}

#[test]
fn btrfs_volumes() {
    let (bytes, blocks) = btrfs_volume_and_its_blocks();
    let cyclic = blocks.iter().map(|&block| {
        let mut bytes = bytes.clone();
        volumes::make_btrfs_node_cyclic(&mut bytes, block);
        Input::from(bytes)
    });
    assert_withstands(read_btrfs, 0, cyclic);
    let superblock = volumes::BTRFS_SUPERBLOCK_AT..volumes::BTRFS_SUPERBLOCK_AT + 4096;
    let superblock_alone = bytes[superblock.clone()].to_vec();
    let checksums = blocks
        .iter()
        .map(|&block| block..block + volumes::BTRFS_NODE)
        .chain([superblock])
        .map(|covered| -> Checksum { (covered, volumes::update_btrfs_checksum) })
        .collect();
    let volume = Input { bytes, checksums };
    assert_withstands(read_btrfs, 5, [volume, superblock_alone.into()]);
}

fn read_residue(medium: &[u8]) {
    let found = structures_in(medium);
    let sectors = medium.len() / 512;
    assert!(found.headers.len() <= sectors && found.ntfs_tables.len() <= sectors);
    assert!(found.ntfs_index_entries.len() <= medium.len() / 8);
}

#[test]
fn residue_of_earlier_formats() {
    let file = blank_file(&[(80 * KIB, 4096)]);
    let inputs = [
        volumes::ext4_volume(128 * KIB, &file),
        card_with_deleted_file(FatVolume::fat16(128 * KIB, 4096), &[0; 4096]),
        card_with_deleted_file(FatVolume::fat32(128 * KIB, 4096), &[0; 4096]),
        card_with_deleted_file(FatVolume::exfat(128 * KIB, 4096), &[0; 4096]),
        ntfs_volume(),
        apfs_container_and_its_objects().0,
        btrfs_volume_and_its_blocks().0,
        vec![0; 64 * KIB],
    ];
    assert_withstands(read_residue, 7, inputs.map(Input::from));
}

fn assert_verdict_fits(verdict: &Verdict, start: ByteOffset, end: u64) {
    let fits = match verdict {
        Verdict::Whole(length) => (1..=end - start.get()).contains(length),
        Verdict::Broken(broken) => {
            let offsets = [
                start,
                broken.decoded_end,
                broken.break_at,
                ByteOffset::new(end),
            ];
            broken.start == start
                && broken.decoded_mcus <= broken.required_mcus
                && offsets.is_sorted()
        }
        Verdict::NotAnImage => true,
    };
    assert!(fits, "{verdict:?} at {start:?} in {end} bytes");
}

fn read_jpeg(bytes: &[u8]) {
    let (src, scratch) = (&mut BoundedReader::new(bytes), &mut Scratch::new());
    let end = bytes.len() as u64;
    let verdict = jpeg::validate(src, START, end, scratch).expect(NO_BAD_SECTORS);
    assert_verdict_fits(&verdict, START, end);
    let thumbnail = jpeg::thumbnail(src, START, end, scratch).expect(NO_BAD_SECTORS);
    let is_inside = |range: ByteRange| range.end().is_some_and(|at| at.get() <= end);
    assert!(thumbnail.is_none_or(is_inside), "{thumbnail:?}");
    let appended = jpeg::appended_images(src, START, end, scratch).expect(NO_BAD_SECTORS);
    assert!(appended.len() <= bytes.len() / 16, "{appended:?}");

    let scan = entropy::scan(src, START, end, scratch).expect(NO_BAD_SECTORS);
    assert!(scan.mcus_decoded <= scan.mcus_required, "{scan:?}");
    assert!(scan.last_mcu_end <= scan.end, "{scan:?}");
    assert!(scan.end.get() <= end, "{scan:?}");
    assert_eq!(scan.is_complete(), scan.stop == entropy::ScanStop::Complete);

    let _ = jpeg::metadata(bytes);
    if let Some(donor) = HeaderDonor::from_reference(bytes) {
        assert!(donor.header(scratch).is_some(), "it reads nothing");
    }
}

fn camera_jpeg() -> Vec<u8> {
    Jpeg::new()
        .with_capture("Make", "Model", "2016:07:04 11:22:33", (4128, 3096))
        .build()
}

#[test]
fn jpeg_streams() {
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
    assert_withstands(read_jpeg, 2, inputs.map(Input::from));
}

fn read_exif(tiff: &[u8]) {
    let _ = jpeg::exif::metadata(tiff);
    if let Some(found) = jpeg::exif::thumbnail(tiff) {
        assert!(!found.is_empty() && found.end <= tiff.len(), "{found:?}");
    }
}

#[test]
fn exif_blocks() {
    let inputs = [
        exif_payload(&[7; 32], false),
        exif_payload(&[7; 32], true),
        exif_capture("Make", "Model", "2016:07:04 11:22:33", (4128, 3096)),
    ];
    let inputs = inputs.map(|payload| {
        let tiff = payload.strip_prefix(b"Exif\0\0").expect("an EXIF payload");
        tiff.to_vec().into()
    });
    assert_withstands(read_exif, 1, inputs);
}

fn read_png(bytes: &[u8]) {
    let (src, end) = (&mut BoundedReader::new(bytes), bytes.len() as u64);
    let verdict = png::validate(src, START, end, &mut Scratch::new());
    assert_verdict_fits(&verdict.expect(NO_BAD_SECTORS), START, end);
}

fn png_with_checksums(bit_depth: u8) -> Input {
    const UNFILTERED: u8 = 0;
    const BIT_DEPTH_AT: usize = 24;

    let (width, height) = (6, 5);
    let samples = (0..width * 3 * u32::from(bit_depth) / 8).map(|at| (at * 37).to_le_bytes()[0]);
    let scanline: Vec<u8> = iter::once(UNFILTERED).chain(samples).collect();
    let mut bytes = images::png_from_scanlines(width, height, &scanline.repeat(height as usize));
    bytes[BIT_DEPTH_AT] = bit_depth;
    images::update_png_checksums(&mut bytes);
    let update: fn(&mut [u8], usize) = |bytes, _| images::update_png_checksums(bytes);
    Input {
        checksums: vec![(0..bytes.len(), update)],
        bytes,
    }
}

#[test]
fn png_streams() {
    let without_checksums = images::png(24, 16).into();
    let inputs = [
        png_with_checksums(8),
        png_with_checksums(16),
        without_checksums,
    ];
    assert_withstands(read_png, 1, inputs);
}

fn read_pixels(bytes: &[u8]) {
    const LARGE: u64 = 4 * 1024 * 1024;

    let format = carve::identify(bytes).unwrap_or(Format::Jpeg);
    let declared = raster::dimensions(format, bytes);
    let (width, height) = declared.unwrap_or_default();
    let pixels = u64::from(width) * u64::from(height);
    let rightly_holds_much_memory = (LARGE..=raster::MAX_RGBA_PIXELS).contains(&pixels);
    if rightly_holds_much_memory {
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
    let inputs = [
        photo_jpeg(16, 16, 0x51ED_2A11).into(),
        photo_jpeg_rgb(16, 16, 0x0F1E_2D3C).into(),
        png_with_checksums(8),
        png_with_checksums(16),
    ];
    assert_withstands(read_pixels, 1, inputs);
}

/// The only decoder with `unsafe` in it is the PNG one, in what it does with
/// sixteen-bit samples. CI runs this one test under Miri.
#[test]
fn a_sixteen_bit_png_decodes() {
    let image = raster::decode_rgba(Format::Png, &png_with_checksums(16).bytes);
    let image = image.expect("a valid image");
    assert_eq!((image.width(), image.height()), (6, 5));
}

fn read_surface(medium: &[u8]) {
    const BEFORE_FIRST_BLOCK: usize = 700;

    let start = 5 * BLOCK - BEFORE_FIRST_BLOCK;
    let offset = |at: usize| ByteOffset::new((start + at) as u64);
    let mut whole = BlockMap::default();
    whole.add_window(medium, offset(0));
    whole.normalize();
    let mut in_windows = BlockMap::default();
    for from in (0..medium.len()).step_by(3 * BLOCK + 512).rev() {
        let end = medium.len().min(from + 4 * BLOCK + 512);
        let mut window = BlockMap::default();
        window.add_window(&medium[from..end], offset(from));
        in_windows.merge(window);
    }
    in_windows.normalize();
    assert_eq!(in_windows, whole);

    let blocks = medium.get(BEFORE_FIRST_BLOCK..).unwrap_or_default();
    for (index, block) in blocks.as_chunks::<BLOCK>().0.iter().enumerate() {
        let at = BEFORE_FIRST_BLOCK + index * BLOCK;
        let range = ByteRange::new(offset(at), BLOCK as u64);
        let is_in = |runs: &[ByteRange]| runs.iter().any(|run| run.contains(range));
        let mut alone = BlockMap::default();
        alone.add_window(block, START);
        if is_in(&whole.jpeg) {
            let may_be_a_smooth_part = !block.contains(&0xFF);
            assert!(!alone.jpeg.is_empty() || may_be_a_smooth_part, "{at}");
        } else {
            assert_eq!(alone.jpeg, [], "{at}");
        }
        let is_blank = block.iter().all(|byte| *byte == block[0]);
        assert_eq!(is_in(&whole.blank), is_blank, "{at}");
    }
}

#[test]
fn surfaces_of_anything() {
    let photograph = photo_jpeg(320, 240, 0x51ED_2A11);
    let with_restarts = photo_jpeg_with_restarts(320, 240, 0x51ED_2A12, 8);
    let inputs = [
        photograph[1000..10_000].to_vec(),
        with_restarts[2000..7000].to_vec(),
        Disk::noisy(5000, 0x2468_ACE0).into_bytes(),
        [[0; 5000], [0xFF; 5000]].concat(),
    ];
    assert_withstands(read_surface, 31, inputs.map(Input::from));
}

fn assert_each_byte_once(extents: &[ByteRange]) {
    let mut seen = Spans::default();
    for &extent in extents {
        assert!(!seen.overlaps(extent) && seen.insert(extent), "{extents:?}");
    }
}

fn assert_on_medium_once(extents: &[ByteRange], medium: &[u8]) {
    let end = ByteOffset::new(medium.len() as u64);
    let is_inside = |extent: &ByteRange| extent.end_saturating() <= end;
    assert!(extents.iter().all(is_inside), "{extents:?}");
    assert_each_byte_once(extents);
}

fn assert_whole_image(extents: &[ByteRange], format: Format, medium: &[u8]) {
    assert_on_medium_once(extents, medium);
    let len: u64 = extents.iter().map(|extent| extent.len).sum();
    let mut src = Cursor::new(medium);
    let mut joined = ExtentReader::new(&mut src, extents);
    let verdict = carve::validate(format, &mut joined, START, len, &mut Scratch::new());
    assert!(
        matches!(verdict, Ok(Verdict::Whole(length)) if length == len),
        "{extents:?} is not a whole {format}"
    );
}

fn bytes_in(extents: &[ByteRange], medium: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for extent in extents {
        let start = usize::try_from(extent.start.get()).expect("an offset");
        let len = usize::try_from(extent.len).expect("a length");
        bytes.extend_from_slice(&medium[start..][..len]);
    }
    bytes
}

fn decodable_runs(
    src: &mut BoundedReader<&[u8]>,
    medium_len: u64,
    header: &JpegHeader,
    scratch: &mut Scratch,
) -> DecodableRuns {
    let mut runs = DecodableRuns::default();
    let source = ScanSource {
        src,
        header,
        limit: medium_len,
        scratch,
    };
    runs.read(source, 0..medium_len).expect(NO_BAD_SECTORS);
    runs
}

fn read_fragments(medium: &[u8]) {
    let (src, scratch) = (&mut BoundedReader::new(medium), &mut Scratch::new());
    let len = medium.len() as u64;
    let mut hits = Vec::new();
    Detector::new().find_signatures(medium, START, 8, &mut hits);
    let mut broken = Vec::new();
    for hit in hits {
        let verdict = carve::validate(hit.format, src, hit.offset, len, scratch);
        let verdict = verdict.expect(NO_BAD_SECTORS);
        assert_verdict_fits(&verdict, hit.offset, len);
        if let Verdict::Broken(image) = verdict {
            broken.push(image);
        }
    }
    broken.extend(broken_image_of_a_forged_manifest(medium));
    for image in &broken {
        search_pieces(medium, *image, scratch);
    }
    let starts: BTreeSet<ByteOffset> = broken.iter().map(|image| image.start).collect();
    for start in starts {
        reassemble_photograph(medium, start, scratch);
    }
}

fn broken_image_of_a_forged_manifest(medium: &[u8]) -> Option<BrokenImage> {
    let &[low, high, blocks_after, format] = medium.first_chunk()?;
    let start = ByteOffset::new(u64::from(u16::from_le_bytes([low, high])));
    let break_at = ByteOffset::new(start.get() + 64 * u64::from(blocks_after));
    Some(BrokenImage {
        start,
        break_at,
        format: [Format::Jpeg, Format::Png][usize::from(format % 2)],
        declared_size: None,
        decoded_mcus: 0,
        required_mcus: 0,
        decoded_end: break_at,
    })
}

fn search_pieces(medium: &[u8], image: BrokenImage, scratch: &mut Scratch) {
    let medium_len = medium.len() as u64;
    let search = PieceSearch {
        src: &mut BoundedReader::new(medium),
        medium_len,
        taken: &Spans::default(),
        limits: SearchLimits {
            max_hypotheses: 64,
            max_fragments: 4,
            ..SearchLimits::default()
        },
        must_stop: || false,
        scratch,
    };
    let Ok(attempt) = search.run(image) else {
        let is_on_the_medium = image.break_at.get() <= medium_len;
        return assert!(!is_on_the_medium, "{image:?}");
    };
    if let Some(found) = attempt.reassembly {
        assert_whole_image(&found.extents, Format::Png, medium);
    }
}

fn reassemble_photograph(medium: &[u8], start: ByteOffset, scratch: &mut Scratch) {
    let (len, nothing) = (medium.len() as u64, Spans::default());
    let src = &mut BoundedReader::new(medium);
    let photograph = Photograph::read(src, start, len, ClusterGrid::default(), scratch);
    let Some(photograph) = photograph.expect(NO_BAD_SECTORS) else {
        return;
    };
    let (first_piece, _) = join::follow_first_piece(src, &photograph, &nothing, len, scratch);
    assert_on_medium_once(&[first_piece.range], medium);
    let src = &mut BoundedReader::new(medium);
    if let Some(broken) = join::find_break(src, &photograph, len, scratch) {
        assert_verdict_fits(&Verdict::Broken(broken), start, len);
    }
    let src = &mut BoundedReader::new(medium);
    let area = SearchArea {
        runs: &decodable_runs(src, len, photograph.header(), scratch),
        taken: &nothing,
        medium_len: len,
    };
    let read_again_for_each_join = &mut Cursor::new(medium);
    let (assembly, _) = join::assemble(
        read_again_for_each_join,
        &photograph,
        area,
        scratch,
        &|| false,
    );
    let assembly = assembly.expect("nothing stopped it");
    if assembly.is_whole {
        assert_whole_image(&assembly.extents, Format::Jpeg, medium);
    } else {
        assert_on_medium_once(&assembly.extents, medium);
    }
}

#[test]
fn fragmented_images() {
    let [jpeg, png] = [
        photo_jpeg(320, 240, 0x2468_ACE0),
        photo_png(120, 90, 0x2468_ACE1, 8 << 10),
    ]
    .map(|image| fragmented(12 * BLOCK, &image, &[BLOCK, 6 * BLOCK], BLOCK).disk);
    let whole = Disk::filled(8 * BLOCK)
        .with(1_000, &camera_jpeg())
        .with(3 * BLOCK, &images::png(8, 8))
        .into_bytes();
    assert_withstands(read_fragments, 1_999, [jpeg, png, whole].map(Input::from));
}

fn is_one_photograph(
    donated_header: Option<&[u8]>,
    data: &[u8],
    extents: &[ByteRange],
    resume_points: &[ResumePoint],
) -> bool {
    let scratch = &mut Scratch::new();
    let Some(composed) = compose(donated_header, data, extents, resume_points, scratch) else {
        return false;
    };
    let (bytes, len) = (&composed.bytes, composed.bytes.len() as u64);
    let verdict = carve::validate(Format::Jpeg, &mut Cursor::new(bytes), START, len, scratch);
    assert!(
        matches!(verdict, Ok(Verdict::Whole(length)) if length == len),
        "{resume_points:?} make no whole image: {verdict:?}"
    );
    let (_, height) = raster::dimensions(Format::Jpeg, bytes).expect("a size");
    for [first, behind] in composed.missing_rows {
        let is_inside = first < behind && behind <= height;
        assert!(is_inside, "rows {first} to {behind} of {height}");
    }
    true
}

fn forged_resume_points(point: ResumePoint) -> Vec<ResumePoint> {
    let mcus = [0, 1, point.mcu_index - 1, point.mcu_index + 1, u32::MAX]
        .map(|mcu_index| ResumePoint { mcu_index, ..point });
    let bits = (0..=9).chain([u8::MAX]).map(|skipped_bits| ResumePoint {
        skipped_bits,
        ..point
    });
    let values = [i32::MIN, -2048, 2047, i32::MAX].map(|value| ResumePoint {
        dc_values: [value; 4],
        ..point
    });
    let extents = [0, 2, 3, u32::MAX].map(|extent| ResumePoint { extent, ..point });
    let forged = mcus.into_iter().chain(bits).chain(values).chain(extents);
    forged.collect()
}

fn rebuild_around_gaps(medium: &[u8]) -> usize {
    let (len, scratch) = (medium.len() as u64, &mut Scratch::new());
    let src = &mut BoundedReader::new(medium);
    let photograph = Photograph::read(src, START, len, ClusterGrid::default(), scratch);
    let Some(photograph) = photograph.expect(NO_BAD_SECTORS) else {
        return 0;
    };
    let nothing = Spans::default();
    let (first_piece, _) = join::follow_first_piece(src, &photograph, &nothing, len, scratch);
    let known = [first_piece.range];
    let taken: Spans = known.into_iter().collect();
    let runs = decodable_runs(src, len, photograph.header(), scratch);
    let leftovers = Leftovers {
        image_ends: &runs.image_ends(),
        orphans: &runs.orphans(&taken),
        taken: &taken,
    };
    let src = &mut BoundedReader::new(medium);
    let (rebuilt, _) = rebuild::find_remaining_parts(src, &photograph, &known, leftovers, scratch);
    let Some(rebuilt) = rebuilt else {
        return 0;
    };

    assert!(rebuilt.first_piece_len <= known[0].len, "{rebuilt:?}");
    let first_piece = ByteRange::new(START, rebuilt.first_piece_len);
    let parts = rebuilt.parts.iter();
    let extents: Vec<_> = iter::once(first_piece)
        .chain(parts.clone().map(|part| part.range))
        .collect();
    let resume_points: Vec<_> = parts.map(|part| part.resume_point).collect();
    assert_on_medium_once(&extents, medium);
    let data = bytes_in(&extents, medium);
    let is_one = is_one_photograph(None, &data, &extents, &resume_points);
    assert!(is_one, "{rebuilt:?} is no photograph");
    let (last, others) = resume_points.split_last().expect("a part");
    for forged in forged_resume_points(*last) {
        let resume_points = [others, &[forged]].concat();
        is_one_photograph(None, &data, &extents, &resume_points);
    }
    rebuilt.parts.len()
}

fn photograph_with_gaps(
    camera: Camera,
    size: (usize, usize),
    seed: u64,
    gone_blocks: &[usize],
) -> Vec<u8> {
    let mut image = camera.picture(size, TAKEN, seed);
    let noise = Disk::noisy(image.len(), 0x9A11_0000_0000_0001).into_bytes();
    for block in gone_blocks {
        let gap = block * BLOCK..(block + 1) * BLOCK;
        image[gap.clone()].copy_from_slice(&noise[gap]);
    }
    image
}

#[test]
fn photographs_with_gaps() {
    let gaps_shorter_than_a_row = (Camera::COMPACT, (3072, 96), 0x0D0A_000E, &[5, 10][..], 2);
    let inputs = [
        (Camera::COMPACT, (320, 240), 0x0D0A_0003, &[3][..], 1),
        (Camera::MARKED, (320, 240), 0x0D0A_0008, &[3], 1),
        (Camera::COMPACT, (400, 300), 0x0D0A_0001, &[3, 7], 2),
        gaps_shorter_than_a_row,
    ]
    .map(|(camera, size, seed, gone_blocks, parts)| {
        let input = photograph_with_gaps(camera, size, seed, gone_blocks);
        assert_eq!(rebuild_around_gaps(&input), parts, "{gone_blocks:?}");
        input
    });
    let read = |medium: &[u8]| {
        rebuild_around_gaps(medium);
    };
    assert_withstands(read, 99_991, inputs.map(Input::from));
}

fn graft_orphans(medium: &[u8]) -> usize {
    let (len, scratch) = (medium.len() as u64, &mut Scratch::new());
    let own = HeaderDonor::read(&mut BoundedReader::new(medium), START, len, scratch);
    let typical = HeaderDonor::typical().swap_remove(0);
    let grids = ClusterGrids::from(ClusterGrid::of_blocks(0));
    let mut count = 0;
    for donor in own.expect(NO_BAD_SECTORS).into_iter().chain([typical]) {
        let header = donor.header(scratch).expect("it reads nothing");
        let src = &mut BoundedReader::new(medium);
        let runs = decodable_runs(src, len, &header, scratch);
        for run in runs.orphans(&Spans::default()) {
            let src = &mut BoundedReader::new(medium);
            let (donors, grids) = (slice::from_ref(&donor), &grids);
            let orphan = OrphanData { run, grids };
            let (grafts, _) = graft::find_pieces(src, orphan, donors, scratch, &|| false);
            let ranges: Vec<ByteRange> = grafts.iter().map(|graft| graft.range).collect();
            assert_on_medium_once(&ranges, medium);
            for graft in &grafts {
                let header = Some(&*graft.donated_header.bytes);
                let (extents, resume_points) = ([graft.range], [graft.resume_point]);
                let data = bytes_in(&extents, medium);
                let is_one = is_one_photograph(header, &data, &extents, &resume_points);
                assert!(is_one, "{graft:?}");
            }
            count += grafts.len();
        }
    }
    count
}

#[test]
fn pieces_of_photographs() {
    let block_of_its_data = 3 * BLOCK..4 * BLOCK;
    let front_of_its_header = 0..1024;
    let inputs = [
        (Camera::COMPACT, block_of_its_data.clone()),
        (Camera::MARKED, block_of_its_data),
        (Camera::TURNED, front_of_its_header),
    ]
    .map(|(camera, gone)| {
        let image = camera.picture((656, 160), TAKEN, 0x0D0A_0003);
        let input = Disk::noisy(image.len(), 0x9A11_0000_0000_0001)
            .with(0, &image[..gone.start])
            .with(gone.end, &image[gone.end..])
            .into_bytes();
        assert!(graft_orphans(&input) > 0, "nothing goes that far");
        input
    });
    let read = |medium: &[u8]| {
        graft_orphans(medium);
    };
    assert_withstands(read, 19_997, inputs.map(Input::from));
}

fn scan(medium: &[u8]) {
    let config = ScanConfig::builder()
        .workers(NonZeroUsize::MIN)
        .min_long_side(0)
        .build()
        .expect("a valid configuration");
    let view = BoundedReader::new(medium);
    let (artifacts, _) = fixture::scan(&view, medium.len() as u64, config);
    for artifact in artifacts {
        let content = bytes_in(&artifact.finding.extents, medium);
        let composed = artifact.composed_from(&content);
        let composed = composed.expect("the parts of one image");
        assert_eq!(
            composed, artifact.bytes,
            "reported bytes are not on the medium"
        );
    }
}

#[test]
fn whole_scans() {
    const APFS_AT: usize = volumes::APFS_DATA_AT;
    const BTRFS_AT: usize = volumes::BTRFS_DATA_AT;

    let photo = photo_jpeg(64, 48, 0x51ED_2A11);
    let file = |at| FilePlan::new("seed.jpg", at, photo.len()).with_content(photo.clone());
    let inputs = [
        volumes::ntfs_volume(128 * KIB, &file(80 * KIB)),
        volumes::ext4_volume(128 * KIB, &file(80 * KIB)),
        card_with_deleted_file(FatVolume::fat16(128 * KIB, 512), &photo),
        card_with_deleted_file(FatVolume::fat32(128 * KIB, 512), &photo),
        card_with_deleted_file(FatVolume::exfat(128 * KIB, 512), &photo),
        volumes::apfs_container(APFS_AT + 64 * KIB, &file(APFS_AT)),
        volumes::btrfs_volume(BTRFS_AT + 64 * KIB, &file(BTRFS_AT)),
        photograph_with_gaps(Camera::COMPACT, (400, 300), 0x0D0A_0001, &[3, 7]),
    ];
    assert_withstands(scan, 9_973, inputs.map(Input::from));
}

fn rewrite_manifest(json: &[u8]) {
    let session = tempfile::tempdir().expect("a directory");
    let path = session.path().join("manifest.json");
    std::fs::write(&path, json).expect("a manifest");
    let Ok(manifest) = Manifest::read(session.path()) else {
        return;
    };
    let mut folder = Folder::create(session.path(), None).expect("the directory");
    let mut rewrite = |manifest: &Manifest| {
        manifest.write(&mut folder).expect("a manifest");
        std::fs::read(&path).expect("what was just written")
    };
    let written = rewrite(&manifest);
    let again = Manifest::read(session.path()).expect("what was just written");
    assert_eq!(
        rewrite(&again),
        written,
        "a manifest changes when written again"
    );
}

#[test]
fn manifests() {
    let json = include_str!("../../argos/tests/manifest.snapshot.json");
    let bytes = json.as_bytes().to_vec();
    assert_withstands(rewrite_manifest, 97, [bytes.into()]);
    let extremes = [
        "-1",
        "18446744073709551615",
        "18446744073709551616",
        "1e999",
        "null",
    ];
    let changed = json.match_indices(": ").flat_map(|(at, colon)| {
        let (before, value) = json.split_at(at + colon.len());
        let end = value.find([',', '\n']).unwrap_or(value.len());
        extremes.map(|extreme| {
            let changed = [before, extreme, &value[end..]].concat();
            changed.into_bytes().into()
        })
    });
    assert_withstands(rewrite_manifest, 0, changed);
}

mod damage {
    use std::io::{self, Cursor, Read, Seek, SeekFrom};
    use std::ops::Range;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};
    use std::{env, fs, thread};

    use ByteOrder::{Big, Little};

    const MAX_PASSES_OVER_THE_INPUT: u64 = 8;
    const MAX_BYTES_IN_READS_OF_FIXED_SIZE: u64 = 64 * 1024;
    const MAX_READING_TIME: Duration = Duration::from_secs(20);
    const MAX_MEMORY_KIB: u64 = 128 * 1024;
    const COMBINATIONS_PER_ROUND: u64 = 4_000;

    const FIELDS: [(usize, ByteOrder); 7] = [
        (1, Little),
        (2, Little),
        (2, Big),
        (4, Little),
        (4, Big),
        (8, Little),
        (8, Big),
    ];

    #[derive(Clone)]
    pub struct BoundedReader<B> {
        bytes: Cursor<B>,
        left: u64,
    }

    impl<B: AsRef<[u8]>> BoundedReader<B> {
        pub fn new(bytes: B) -> Self {
            let len = bytes.as_ref().len() as u64;
            Self {
                bytes: Cursor::new(bytes),
                left: len * MAX_PASSES_OVER_THE_INPUT + MAX_BYTES_IN_READS_OF_FIXED_SIZE,
            }
        }
    }

    impl<B: AsRef<[u8]>> Read for BoundedReader<B> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.bytes.read(buf)?;
            let left = self.left.checked_sub(read as u64);
            self.left = left.expect("no reader goes over its input this many times");
            Ok(read)
        }
    }

    impl<B: AsRef<[u8]>> Seek for BoundedReader<B> {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.bytes.seek(pos)
        }
    }

    pub type Checksum = (Range<usize>, fn(&mut [u8], usize));

    pub struct Input {
        pub bytes: Vec<u8>,
        pub checksums: Vec<Checksum>,
    }

    impl From<Vec<u8>> for Input {
        fn from(bytes: Vec<u8>) -> Self {
            Self {
                bytes,
                checksums: Vec::new(),
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum ByteOrder {
        Little,
        Big,
    }

    #[derive(Clone, Copy, Debug)]
    enum Damage {
        Nothing,
        CutAt(usize),
        Field {
            at: usize,
            width: usize,
            value: u64,
            order: ByteOrder,
        },
        Copied {
            from: usize,
            to: usize,
            bytes: usize,
        },
        Several {
            seed: u64,
        },
    }

    impl Input {
        fn offsets_near_structure(&self) -> Vec<usize> {
            const NEAR: usize = 8;

            let near = |at: usize| at.saturating_sub(NEAR)..(at + NEAR).min(self.bytes.len());
            (0..self.bytes.len())
                .filter(|&at| self.bytes[near(at)].iter().any(|&byte| byte != 0))
                .collect()
        }

        fn apply(&self, damage: Damage, offsets: &[usize], bytes: &mut Vec<u8>) {
            let at = match damage {
                Damage::Nothing => return,
                Damage::CutAt(at) => return bytes.truncate(at),
                Damage::Field {
                    at,
                    width,
                    value,
                    order,
                } => {
                    let mut field = value.to_le_bytes();
                    if matches!(order, Big) {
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
                Damage::Several { seed } => {
                    let mut state = seed;
                    for _ in 0..=draw(&mut state) % 8 {
                        let one = draw_damage(&mut state, offsets);
                        self.apply(one, offsets, bytes);
                    }
                    return;
                }
            };
            for (covered, update) in &self.checksums {
                if covered.contains(&at) && covered.end <= bytes.len() {
                    update(bytes, covered.start);
                }
            }
        }
    }

    pub fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
        let room = bytes.len().saturating_sub(at).min(value.len());
        bytes[at..][..room].copy_from_slice(&value[..room]);
    }

    fn single_damages(offsets: &[usize]) -> impl Iterator<Item = Damage> {
        let cuts = offsets.iter().copied().map(Damage::CutAt);
        let fields = offsets.iter().flat_map(|&at| {
            FIELDS.into_iter().flat_map(move |(width, order)| {
                let top_bit = 1_u64 << (width * 8 - 1);
                [0, 1, top_bit - 1, top_bit, u64::MAX].map(|value| Damage::Field {
                    at,
                    width,
                    value,
                    order,
                })
            })
        });
        cuts.chain(fields).chain(copies_of_stretches(offsets))
    }

    fn copies_of_stretches(offsets: &[usize]) -> Vec<Damage> {
        let mut stretches: Vec<Range<usize>> = offsets
            .chunk_by(|at, next| at + 1 == *next)
            .map(|stretch| stretch[0]..stretch[0] + stretch.len())
            .collect();
        if let [only] = stretches.as_slice() {
            let eighth = only.len().div_ceil(8);
            let starts = only.clone().step_by(eighth);
            stretches = starts.map(|at| at..at + eighth).collect();
        }
        let copies = stretches.iter().flat_map(|from| {
            stretches.iter().map(|to| Damage::Copied {
                from: from.start,
                to: to.start,
                bytes: from.len(),
            })
        });
        copies.collect()
    }

    fn draw(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut word = *state;
        word = (word ^ (word >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        word = (word ^ (word >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        word ^ (word >> 31)
    }

    fn draw_damage(state: &mut u64, offsets: &[usize]) -> Damage {
        let mut offset = || {
            let index = draw(state) % offsets.len() as u64;
            offsets[usize::try_from(index).expect("below a length")]
        };
        let (at, from) = (offset(), offset());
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
        let order = if draw(state).is_multiple_of(2) {
            Big
        } else {
            Little
        };
        Damage::Field {
            at,
            width,
            value,
            order,
        }
    }

    pub fn assert_withstands(
        read: fn(&[u8]),
        stride: usize,
        inputs: impl IntoIterator<Item = Input>,
    ) {
        let inputs: Vec<Input> = inputs.into_iter().collect();
        let rounds = rounds();
        let current = Arc::new(Mutex::new((0, Damage::Nothing, Instant::now())));
        let (running, finished) = mpsc::channel::<()>();
        let reader = thread::spawn({
            let current = Arc::clone(&current);
            move || {
                let _closed_when_this_thread_ends = running;
                for (index, input) in inputs.iter().enumerate() {
                    let offsets = input.offsets_near_structure();
                    let mut bytes = input.bytes.clone();
                    let mut offer = |damage| {
                        *lock(&current) = (index, damage, Instant::now());
                        input.apply(damage, &offsets, &mut bytes);
                        read(&bytes);
                        bytes.clone_from(&input.bytes);
                    };
                    offer(Damage::Nothing);
                    if stride == 0 || offsets.is_empty() {
                        continue;
                    }
                    let combinations = 0..COMBINATIONS_PER_ROUND * rounds as u64;
                    single_damages(&offsets)
                        .chain(combinations.map(|seed| Damage::Several { seed }))
                        .step_by(stride.div_ceil(rounds))
                        .for_each(offer);
                }
            }
        });
        while finished.recv_timeout(Duration::from_millis(50)) == Err(RecvTimeoutError::Timeout) {
            let (index, damage, since) = *lock(&current);
            let elapsed = since.elapsed();
            assert!(
                elapsed < MAX_READING_TIME,
                "input {index}, {damage:?}: still reading after {elapsed:?}"
            );
            let held = peak_memory_kib().unwrap_or(0);
            assert!(
                held < MAX_MEMORY_KIB,
                "input {index}, {damage:?}: {held} KiB held"
            );
        }
        if reader.join().is_err() {
            let (index, damage, _) = *lock(&current);
            panic!("input {index}, {damage:?}: refused to survive");
        }
    }

    fn rounds() -> usize {
        let rounds = env::var("ARGOS_HOSTILE_ROUNDS").ok();
        let rounds = rounds.and_then(|rounds| rounds.parse().ok());
        rounds.unwrap_or(1).max(1)
    }

    fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
        shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn peak_memory_kib() -> Option<u64> {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        let peak = status
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))?;
        peak.split_whitespace().next()?.parse().ok()
    }
}
