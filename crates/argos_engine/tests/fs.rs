use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::ops::Range;
use std::{array, slice};

use argos_engine::finding::{ByteOffset, ByteRange, Confidence, LostFile, Timestamps};
use argos_engine::fixture::images::Disk;
use argos_engine::fixture::volumes::{
    APFS_BLOCK, APFS_DATA_AT, BTRFS_CHUNK_TREE_AT, BTRFS_DATA_AT, BTRFS_SECTOR, EXT4_BLOCK,
    FAT_CLUSTER, FatVolume, FilePlan, NTFS_CLUSTER, NTFS_CREATED, NTFS_DELETED, NTFS_FIRST_FILE,
    NTFS_RECORD, NtfsRecord, NtfsVolume, SECTOR, apfs_container, btrfs_volume, ext4_volume,
    ntfs_file_name, ntfs_index_buffer, ntfs_volume, usn_deletion,
};
use argos_engine::fixture::{bytes_in, put, range};
use argos_engine::fs::{self, Files, FsKind, FsStructures, KnownFile, VolumeHeader};

const START: ByteOffset = ByteOffset::new(0);
const NOWHERE: ByteRange = ByteRange::new(START, 0);

fn structures_in(image: &[u8]) -> FsStructures {
    let mut found = FsStructures::default();
    let reached_the_end = fs::scan_window(image, START, &mut found);
    assert!(reached_the_end, "the sweep must reach the end of the image");
    found.normalize();
    found
}

fn assert_recovers_the_planted_bytes(image: &[u8], file: &FilePlan, extents: &[ByteRange]) {
    assert_eq!(extents, file.extents(), "claimed extents");
    assert_eq!(
        bytes_in(image, extents),
        file.content,
        "the claimed extents must hold the planted bytes"
    );
}

fn assert_files(found: &[KnownFile], expected: &[(&str, ByteRange, Confidence)], case: &str) {
    let found: Vec<_> = found
        .iter()
        .map(|file| (file.name.as_deref(), &*file.extents, file.confidence))
        .collect();
    let expected: Vec<_> = expected
        .iter()
        .map(|(name, place, tier)| {
            let extents = slice::from_ref(place);
            let extents = if *place == NOWHERE { &[] } else { extents };
            (Some(*name), extents, *tier)
        })
        .collect();
    assert_eq!(found, expected, "{case}");
}

fn units_in_use(files: &Files, unit: usize, image: &[u8]) -> Vec<usize> {
    let is_used = |index: &usize| files.in_use.contains((index * unit) as u64);
    (0..image.len() / unit).filter(is_used).collect()
}

fn names_of(files: &[KnownFile]) -> Vec<Option<&str>> {
    files.iter().map(|file| file.name.as_deref()).collect()
}

fn find_by_name<'a>(files: &'a [KnownFile], name: &str) -> Option<&'a KnownFile> {
    files.iter().find(|file| file.name.as_deref() == Some(name))
}

fn folder_of<'a>(files: &'a [KnownFile], name: &str) -> Option<&'a str> {
    let file = find_by_name(files, name);
    let file = file.unwrap_or_else(|| panic!("no file is called {name}"));
    file.folder.as_deref()
}

const fn place_in_every_system(cluster: usize) -> usize {
    BTRFS_DATA_AT + cluster * 4096
}

fn file_in_a_folder_and_file_in_the_root() -> [FilePlan; 2] {
    let at = place_in_every_system;
    let parts_in_reverse_order = [(at(12), 8192), (at(6), 5000)];
    [
        FilePlan::new("harbour.jpg", at(0), 9000),
        FilePlan::fragmented("lighthouse.jpg", &parts_in_reverse_order),
    ]
}

fn deleted_file_beside_them() -> FilePlan {
    FilePlan::new("gone.jpg", place_in_every_system(20), 4096)
}

fn assert_lists_both(mut found: Vec<KnownFile>, image: &[u8], files: &[FilePlan], case: &str) {
    found.sort_by(|one, other| one.name.cmp(&other.name));
    let expected: Vec<_> = files.iter().map(|file| Some(file.name.as_str())).collect();
    assert_eq!(names_of(&found), expected, "{case}");
    let folders: Vec<_> = found.iter().map(|file| file.folder.as_deref()).collect();
    assert_eq!(folders, [Some("/Photos/2008"), Some("/")], "{case}");
    for (found, file) in found.iter().zip(files) {
        assert_eq!(found.confidence, Confidence::FsMetadata, "{case}");
        assert_eq!(found.size, file.content.len() as u64, "{case}");
        let times = found.timestamps;
        assert!(times.created.is_some() && times.modified.is_some());
        assert_recovers_the_planted_bytes(image, file, &found.extents);
    }
}

struct UnreadableSector<'a> {
    medium: Cursor<&'a [u8]>,
    sector: Range<u64>,
}

impl<'a> UnreadableSector<'a> {
    fn at(medium: &'a [u8], offset: usize) -> Self {
        let start = offset as u64;
        Self {
            medium: Cursor::new(medium),
            sector: start..start + SECTOR as u64,
        }
    }
}

impl Read for UnreadableSector<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let at = self.medium.position();
        if self.sector.contains(&at) {
            return Err(io::Error::other("the sector does not read"));
        }
        let bytes_before_it = self.sector.start.checked_sub(at).unwrap_or(u64::MAX);
        self.medium.by_ref().take(bytes_before_it).read(buf)
    }
}

impl Seek for UnreadableSector<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.medium.seek(pos)
    }
}

#[test]
fn a_volume_is_still_found_under_a_later_format() {
    type DeletedFiles = fn(&[u8]) -> Vec<KnownFile>;

    let on_ext4 = FilePlan::new("old.jpg", 64 * EXT4_BLOCK, 2 * EXT4_BLOCK);
    let on_btrfs = FilePlan::new("old.jpg", BTRFS_DATA_AT, 2 * BTRFS_SECTOR);
    let on_apfs = FilePlan::new("old.jpg", APFS_DATA_AT, 2 * APFS_BLOCK);
    let ext4 = ext4_volume(512 * EXT4_BLOCK, &on_ext4);
    let btrfs = btrfs_volume(btrfs::VOLUME_BYTES, &on_btrfs);
    let apfs = apfs_container(apfs::CONTAINER_BYTES, &on_apfs);
    let first_two_checkpoints = [2, 4].map(|block| ByteOffset::new(block * APFS_BLOCK as u64));
    for (mut image, file, kind, headers, deleted_files) in [
        (
            ext4,
            on_ext4,
            FsKind::Ext4,
            &[ext4::ANCHOR][..],
            ext4::deleted_files as DeletedFiles,
        ),
        (
            btrfs,
            on_btrfs,
            FsKind::Btrfs,
            &[btrfs::ANCHOR],
            btrfs::deleted_files,
        ),
        (
            apfs,
            on_apfs,
            FsKind::Apfs,
            &first_two_checkpoints,
            apfs::deleted_files,
        ),
    ] {
        let formatted_later = NtfsVolume::new(image.len()).into_bytes();
        put(&mut image, 0, &formatted_later[..SECTOR]);

        let mut expected = vec![VolumeHeader {
            at: START,
            kind: FsKind::Ntfs,
        }];
        expected.extend(headers.iter().map(|&at| VolumeHeader { at, kind }));
        assert_eq!(structures_in(&image).headers, expected);
        let found = deleted_files(&image);
        assert_eq!(found.len(), 1, "{kind:?}");
        assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
    }
}

#[test]
fn a_region_of_records_is_as_long_as_they_say() {
    let record = |len| NtfsRecord::deleted("photo.jpg").into_bytes(NTFS_FIRST_FILE, len);
    let image = Disk::zeroed(64 * 1024)
        .with(8192, &record(1024))
        .with(9216, &record(1024))
        .with(16_384, &record(4096))
        .into_bytes();

    let expected = [range(8192, 2048), range(16_384, 4096)];
    assert_eq!(structures_in(&image).ntfs_records, expected);
}

fn fat_folder(len: usize) -> Vec<u8> {
    const ENTRY_BYTES: usize = 32;

    let mut card = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
    let entry = card.write(FatVolume::ROOT, "OTHER.TXT", &[1]).entries[0];
    card.into_bytes()[entry..][..ENTRY_BYTES].repeat(len / ENTRY_BYTES)
}

fn merge(windows: impl Iterator<Item = FsStructures>) -> FsStructures {
    let mut all = FsStructures::default();
    windows.for_each(|found| all.merge(found));
    all.normalize();
    all
}

#[test]
fn windows_scanned_in_any_order_give_one_sweep() {
    const WINDOW: usize = 32 * 1024;

    let volume = NtfsVolume::new(256 * 1024).into_bytes();
    let file = FilePlan::new("shot.jpg", APFS_DATA_AT, 1);
    let container = apfs_container(apfs::CONTAINER_BYTES, &file);
    let mut image = [volume, container].concat();
    put(&mut image, 80 * 1024, &fat_folder(WINDOW));
    let name = ntfs_file_name("old-name.jpg", NTFS_CREATED, 1);
    let index_with_the_name = ntfs_index_buffer(&[(42, name)], &[]);
    for at in (128 * 1024..256 * 1024).step_by(24 * 1024) {
        put(&mut image, at, &index_with_the_name);
    }
    let whole = structures_in(&image);
    assert!(whole.ntfs_index_entries.len() > 4, "several have the name");
    assert_eq!(whole.fat_folders.len(), 1, "it lies in two windows");
    assert_eq!(whole.apfs_objects.len(), 3, "two checkpoints and the trees");

    let windows: Vec<_> = (0..image.len())
        .step_by(WINDOW - fs::WINDOW_OVERLAP_BYTES)
        .map(|at| {
            let window = &image[at..image.len().min(at + WINDOW)];
            let mut found = FsStructures::default();
            let start = ByteOffset::new(at as u64);
            assert!(fs::scan_window(window, start, &mut found));
            found
        })
        .collect();

    assert_eq!(merge(windows.iter().cloned()), whole);
    assert_eq!(merge(windows.into_iter().rev()), whole);
}

fn list_lengths(found: &FsStructures) -> [usize; 7] {
    [
        found.headers.len(),
        found.ntfs_records.len(),
        found.ntfs_tables.len(),
        found.ntfs_index_entries.len(),
        found.fat_folders.len(),
        found.apfs_objects.len(),
        found.btrfs_blocks.len(),
    ]
}

fn apart_from_the_next(bytes: &[u8]) -> Vec<u8> {
    [bytes, &[0; SECTOR]].concat()
}

fn bytes_for_each_list() -> [Vec<u8>; 7] {
    let ntfs = NtfsVolume::new(256 * 1024).into_bytes();
    let table = structures_in(&ntfs).ntfs_tables[0];
    let first_record_of_the_table = ByteRange::new(table, NTFS_RECORD as u64);
    let record = NtfsRecord::deleted("photo.jpg").into_bytes(NTFS_FIRST_FILE, NTFS_RECORD);
    let entry = |record| (record, ntfs_file_name("old-name.jpg", NTFS_CREATED, 1));
    let as_many_entries_as_fit: Vec<_> = (24..59).map(entry).collect();
    let file = FilePlan::new("shot.jpg", APFS_DATA_AT, 1);
    let apfs = apfs_container(apfs::CONTAINER_BYTES, &file);
    let objects = structures_in(&apfs).apfs_objects;
    let first_object = ByteRange::new(objects[0].start, APFS_BLOCK as u64);
    let file = FilePlan::new("photo.jpg", BTRFS_DATA_AT, 1);
    let btrfs = btrfs_volume(BTRFS_DATA_AT + BTRFS_SECTOR, &file);
    [
        ntfs[..SECTOR].to_vec(),
        apart_from_the_next(&record),
        apart_from_the_next(&bytes_in(&ntfs, &[first_record_of_the_table])),
        ntfs_index_buffer(&as_many_entries_as_fit, &[]),
        apart_from_the_next(&fat_folder(SECTOR)),
        apart_from_the_next(&bytes_in(&apfs, &[first_object])),
        btrfs[BTRFS_CHUNK_TREE_AT..][..SECTOR].to_vec(),
    ]
}

#[test]
fn a_list_of_the_sweep_that_is_full_ends_no_other() {
    const WINDOW: usize = 1 << 20;
    const ENOUGH_FOR_ANY_LIST: u64 = 1 << 36;

    let bytes_for_each_list = bytes_for_each_list();
    let one_of_each: Vec<u8> = bytes_for_each_list
        .iter()
        .flat_map(|bytes| apart_from_the_next(bytes))
        .collect();
    let lengths_of_one = list_lengths(&structures_in(&one_of_each));
    let with_the_first_of_the_table = 2;
    let expected = [1, with_the_first_of_the_table, 1, 35, 1, 1, 1];
    assert_eq!(lengths_of_one, expected);

    for (full, bytes) in bytes_for_each_list.iter().enumerate() {
        let window = bytes.repeat(WINDOW / bytes.len());
        let mut found = FsStructures::default();
        let mut at = 0;
        let mut scan_next = |window: &[u8], found: &mut FsStructures| {
            at += 2 * WINDOW as u64;
            assert!(at < ENOUGH_FOR_ANY_LIST, "there is no end to list {full}");
            fs::scan_window(window, ByteOffset::new(at), found)
        };
        while scan_next(&window, &mut found) {}
        let before = list_lengths(&found);

        let had_room = scan_next(&one_of_each, &mut found);

        assert!(!had_room, "list {full} has one more");
        let mut expected = array::from_fn(|list| before[list] + lengths_of_one[list]);
        expected[full] = before[full];
        assert_eq!(list_lengths(&found), expected, "list {full} is full");
    }
}

#[test]
fn what_no_file_system_wrote_leaves_no_residue() {
    const BYTES: usize = 512 * 1024;

    let zeros = vec![0; BYTES];
    let erased_to_ones_whose_apfs_checksum_is_right = vec![0xFF; BYTES];
    let pattern: Vec<u8> = (0..251_u8).collect();
    let patterned = (0..BYTES)
        .map(|at| pattern[(at * 37 + 11) % pattern.len()])
        .collect();
    for region in [
        zeros,
        erased_to_ones_whose_apfs_checksum_is_right,
        patterned,
    ] {
        let found = structures_in(&region);
        assert_eq!(found, FsStructures::default(), "{}", region[0]);
    }
}

#[test]
fn no_debug_impl_ever_renders_a_name_read_off_the_medium() {
    const NAME: &str = "private-photo.jpg";
    const PART_OF_THE_NAME: &str = "private-photo";

    let on_ntfs = FilePlan::new(NAME, 50 * NTFS_CLUSTER, 2048);
    let ntfs_image = ntfs_volume(ntfs::VOLUME_BYTES, &on_ntfs);
    let on_btrfs = FilePlan::new(NAME, BTRFS_DATA_AT, BTRFS_SECTOR);
    let btrfs_image = btrfs_volume(btrfs::VOLUME_BYTES, &on_btrfs);
    let index = ntfs_index_buffer(&[(1, ntfs_file_name(NAME, NTFS_CREATED, 1))], &[]);
    let journal = usn_deletion(NAME, 1, NTFS_DELETED);
    let lost = LostFile {
        name: NAME.to_owned(),
        folder: Some(NAME.into()),
        size: 2048,
        timestamps: Timestamps::default(),
        source_object: None,
    };
    let (records, _) = ntfs::orphans(&ntfs_image, range(0, ntfs_image.len()));

    let record_that_does_not_say_it_has_a_name = format!("{:?}", records[0]);
    assert!(!record_that_does_not_say_it_has_a_name.contains(PART_OF_THE_NAME));
    for rendered in [
        format!("{:?}", ntfs::deleted_files(&ntfs_image)[0]),
        format!("{lost:?}"),
        format!("{:?}", fs::ntfs::index_entries(&index, START)[0]),
        format!("{:?}", fs::ntfs::usn_deletions(&journal)[0]),
        format!("{:?}", btrfs::deleted_files(&btrfs_image)[0]),
    ] {
        assert!(rendered.contains("redacted"), "{rendered}");
        assert!(!rendered.contains(PART_OF_THE_NAME), "{rendered}");
    }
}

mod partition_tables {
    use std::io::Cursor;
    use std::slice;

    use argos_engine::finding::ByteRange;
    use argos_engine::fixture::images::Disk;
    use argos_engine::fixture::volumes::{
        BTRFS_DATA_AT, EXT4_BLOCK, FAT_CLUSTER, FatVolume, FilePlan, NTFS_CLUSTER, SECTOR,
        ext4_volume, gpt_image, mbr, ntfs_volume, update_gpt_checksums,
    };
    use argos_engine::fixture::{put, range};
    use argos_engine::fs;

    fn partitions(image: &[u8]) -> Vec<ByteRange> {
        fs::partitions(&mut Cursor::new(image), image.len() as u64)
    }

    fn undivided(image: &[u8]) -> [ByteRange; 1] {
        [range(0, image.len())]
    }

    fn sectors(first: usize, count: usize) -> ByteRange {
        range(first * SECTOR, count * SECTOR)
    }

    fn gpt_with_one_partition() -> Vec<u8> {
        gpt_image(4 * 1024 * 1024, slice::from_ref(&(2048..=4095)))
    }

    fn wipe_backup_header(image: &mut [u8]) {
        let backup_header = image.len() - SECTOR;
        image[backup_header..].fill(0);
    }

    #[test]
    fn gpt_partitions_are_read_from_the_primary_header() {
        let mut image = gpt_image(4 * 1024 * 1024, &[2048..=4095, 4096..=6143]);
        wipe_backup_header(&mut image);

        let expected = [sectors(2048, 2048), sectors(4096, 2048)];
        assert_eq!(partitions(&image), expected);
    }

    #[test]
    fn a_wiped_primary_gpt_falls_back_to_the_backup_header() {
        let mut image = gpt_with_one_partition();
        let primary_header = SECTOR..2 * SECTOR;
        image[primary_header].fill(0);

        assert_eq!(
            partitions(&image),
            [sectors(2048, 2048)],
            "the backup header must supply the table when the primary is gone"
        );
    }

    #[test]
    fn a_corrupt_gpt_crc_is_rejected_not_trusted() {
        let mut image = gpt_with_one_partition();
        let primary_entries = 2 * SECTOR;
        let backup_entries = image.len() - SECTOR - 128 * 128;
        image[primary_entries + 40] ^= 0xFF;
        image[backup_entries..][..128].fill(0);

        assert_eq!(
            partitions(&image),
            undivided(&image),
            "an entry array failing its CRC must never be trusted"
        );
    }

    #[test]
    fn a_truncated_gpt_yields_nothing_rather_than_a_partial_table() {
        let image = gpt_with_one_partition();
        for keep in [0, 100, SECTOR, SECTOR + 200, 3 * SECTOR] {
            let cut = &image[..keep];
            assert_eq!(
                partitions(cut),
                undivided(cut),
                "a table truncated at {keep} bytes must not be reported"
            );
        }
    }

    #[test]
    fn an_absurd_gpt_entry_size_is_rejected_before_any_allocation() {
        let mut image = gpt_with_one_partition();
        let two_mib_per_entry = 1_u32 << 21;
        put(&mut image, SECTOR + 84, &two_mib_per_entry.to_le_bytes());
        update_gpt_checksums(&mut image, SECTOR);
        wipe_backup_header(&mut image);

        assert_eq!(
            partitions(&image),
            undivided(&image),
            "an entry size beyond one sector must fail the parse"
        );
    }

    #[test]
    fn plain_mbr_partitions_are_listed() {
        let image = Disk::zeroed(1024 * 1024).with(0, &mbr(&[(2048, 1024, 0x83)]));

        assert_eq!(partitions(&image.into_bytes()), [sectors(2048, 1024)]);
    }

    #[test]
    fn logical_partitions_are_found_through_the_tables_before_them() {
        const FIRST_TABLE: usize = 2048;
        const SECOND_TABLE: usize = FIRST_TABLE + 1000;

        let expected = [
            sectors(64, 100),
            sectors(FIRST_TABLE + 63, 200),
            sectors(SECOND_TABLE + 63, 300),
        ];
        for (extended_kind, link_kind) in [(0x05, 0x05), (0x0F, 0x05), (0x85, 0x85)] {
            let image_with_second_table = |second_table: &[(u32, u32, u8)]| {
                let primary = mbr(&[(64, 100, 0x07), (2048, 6000, extended_kind)]);
                let first_table = mbr(&[(63, 200, 0x07), (1000, 400, link_kind)]);
                Disk::zeroed(4 * 1024 * 1024)
                    .with(0, &primary)
                    .with(FIRST_TABLE * SECTOR, &first_table)
                    .with(SECOND_TABLE * SECTOR, &mbr(second_table))
                    .into_bytes()
            };
            let last = (63, 300, 0x83);
            let link_to_the_first_table = (0, 400, link_kind);

            let found = partitions(&image_with_second_table(&[last]));
            assert_eq!(found, expected);

            let image = image_with_second_table(&[last, link_to_the_first_table]);
            let found = partitions(&image);
            assert!(found.starts_with(&expected));
            assert!(found.len() <= 101, "{} partitions", found.len());
        }
    }

    #[test]
    fn a_medium_without_a_table_is_one_place_for_a_volume() {
        let mut ntfs = ntfs_volume(
            256 * NTFS_CLUSTER,
            &FilePlan::new("photo.jpg", BTRFS_DATA_AT, 4096),
        );
        let place_of_an_mbr_table = 446..510;
        ntfs[place_of_an_mbr_table].fill(0xCC);
        let fat32 = FatVolume::fat32(256 * FAT_CLUSTER, FAT_CLUSTER).into_bytes();
        let deleted = FilePlan::new("deleted.jpg", 64 * EXT4_BLOCK, 3 * EXT4_BLOCK);
        let ext4 = ext4_volume(256 * EXT4_BLOCK, &deleted);
        let empty_mbr = Disk::zeroed(1024 * 1024).with(0, &mbr(&[])).into_bytes();
        for image in [ntfs, fat32, ext4, empty_mbr, Vec::new()] {
            assert_eq!(partitions(&image), undivided(&image));
        }
    }
}

mod ntfs {
    use std::io::{Cursor, Read, Seek};
    use std::ops::Range;
    use std::slice;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use argos_engine::finding::{ByteOffset, ByteRange, Confidence, Spans, Timestamps};
    use argos_engine::fixture::images::Disk;
    use argos_engine::fixture::volumes::{
        BTRFS_DATA_AT, FilePlan, NTFS_CLUSTER, NTFS_CREATED, NTFS_DELETED, NTFS_FIRST_FILE,
        NTFS_FIRST_FILE_AT, NTFS_HOLE, NTFS_RECORD, NTFS_ROOT, NTFS_WRITTEN, NtfsLayout,
        NtfsRecord, NtfsVolume, SECTOR, ntfs_file_name, ntfs_folder_name, ntfs_index_buffer,
        ntfs_reference, ntfs_volume, usn_deletion,
    };
    use argos_engine::fixture::{bytes_in, put, range, with_bytes};
    use argos_engine::fs::ntfs::{
        self, Census, FileRecord, FileReference, FolderCatalog, IndexEntry, Ntfs,
    };
    use argos_engine::fs::{Files, KnownFile, Layout};

    use super::{
        START, UnreadableSector, assert_lists_both, deleted_file_beside_them,
        file_in_a_folder_and_file_in_the_root, folder_of, names_of, structures_in, units_in_use,
    };

    pub const VOLUME_BYTES: usize = 256 * NTFS_CLUSTER;
    const CLUSTER: u64 = NTFS_CLUSTER as u64;
    const VOLUME_AT: usize = 1 << 20;

    fn locate(image: &[u8]) -> Ntfs {
        Ntfs::locate(&mut Cursor::new(image), START).expect("an NTFS volume")
    }

    fn recover(volume: &mut Ntfs, image: &[u8]) -> Files {
        volume.recover_deleted(&mut Cursor::new(image), &[], &mut FolderCatalog::default())
    }

    fn files(image: &[u8]) -> Files {
        let mut src = Cursor::new(image);
        let mut volume = Ntfs::locate(&mut src, START).expect("an NTFS volume");
        let deletions = volume.change_journal(&mut src);
        volume.recover_deleted(&mut src, &deletions, &mut FolderCatalog::default())
    }

    pub fn deleted_files(image: &[u8]) -> Vec<KnownFile> {
        files(image).deleted
    }

    fn volumes_found_by_tables(image: &[u8], known: &[&Ntfs]) -> Vec<Ntfs> {
        let tables = structures_in(image).ntfs_tables;
        Ntfs::from_tables(&mut Cursor::new(image), &tables, known)
    }

    fn starts(volumes: &[Ntfs]) -> Vec<u64> {
        let start = |volume: &Ntfs| volume.volume().range.start.get();
        volumes.iter().map(start).collect()
    }

    pub fn orphans(image: &[u8], range: ByteRange) -> (Vec<FileRecord>, Census) {
        let mut found = Vec::new();
        let mut census = Census::default();
        let folders = &mut FolderCatalog::default();
        ntfs::for_each_orphan(
            &mut Cursor::new(image),
            range,
            &mut census,
            folders,
            |orphan| found.push(orphan),
        );
        (found, census)
    }

    fn files_of_orphans(image: &[u8], range: ByteRange, layout: Option<Layout>) -> Vec<KnownFile> {
        let (found, _) = orphans(image, range);
        let folders = &mut FolderCatalog::default();
        let into_file = |orphan: FileRecord| orphan.into_file(layout, folders);
        found.into_iter().map(into_file).collect()
    }

    fn files_without_a_volume(image: &[u8]) -> Vec<KnownFile> {
        files_of_orphans(image, range(0, image.len()), None)
    }

    fn time(ticks: u64) -> SystemTime {
        const TICKS_PER_SECOND: u64 = 10_000_000;
        const START_OF_1970: u64 = 116_444_736_000_000_000;

        let since_1970 = ticks - START_OF_1970;
        let nanos = u32::try_from(since_1970 % TICKS_PER_SECOND * 100).expect("less than a second");
        UNIX_EPOCH + Duration::new(since_1970 / TICKS_PER_SECOND, nanos)
    }

    const fn hour(hours: u64) -> u64 {
        NTFS_CREATED + hours * 36_000_000_000
    }

    const fn hours(hours: &Range<u64>) -> Range<u64> {
        hour(hours.start)..hour(hours.end)
    }

    fn from_cluster(cluster: usize, len: u64) -> ByteRange {
        ByteRange::new(ByteOffset::new((cluster * NTFS_CLUSTER) as u64), len)
    }

    fn known_file(name: &str, record_at: usize, size: u64, extents: &[ByteRange]) -> KnownFile {
        let is_named = !name.is_empty();
        KnownFile {
            name: is_named.then(|| name.to_owned()),
            folder: is_named.then(|| "/".into()),
            timestamps: Timestamps {
                created: Some(time(NTFS_CREATED)),
                modified: Some(time(NTFS_WRITTEN)),
                deleted: None,
            },
            size,
            extents: extents.to_vec(),
            confidence: Confidence::FsMetadata,
            source_object: Some(record_at as u64),
        }
    }

    fn with_one_cluster(record: NtfsRecord) -> NtfsRecord {
        record.stream("", &[(40, 1)], CLUSTER)
    }

    fn as_dos_alias(mut name: Vec<u8>) -> Vec<u8> {
        const NAMESPACE_AT: usize = 65;
        const DOS: u8 = 2;

        name[NAMESPACE_AT] = DOS;
        name
    }

    struct PlacedVolume {
        layout: NtfsLayout,
        place: Range<usize>,
        image: Vec<u8>,
        file: FilePlan,
        record_at: usize,
    }

    impl PlacedVolume {
        fn of_every_layout() -> [Self; 4] {
            let usual = NtfsLayout::default;
            let with_large_sectors_and_records = NtfsLayout {
                sector: 4096,
                record: 4096,
                table: vec![(4, 32)],
                ..usual()
            };
            let with_more_sectors_in_a_cluster_than_a_byte_counts = NtfsLayout {
                cluster: 128 * 1024,
                table: vec![(4, 1)],
                ..usual()
            };
            let with_the_file_in_the_last_piece_of_the_table = NtfsLayout {
                table: vec![(4, 2), (40, 3), (30, 3)],
                ..usual()
            };
            [
                usual(),
                with_large_sectors_and_records,
                with_more_sectors_in_a_cluster_than_a_byte_counts,
                with_the_file_in_the_last_piece_of_the_table,
            ]
            .map(Self::with_layout)
        }

        fn with_layout(layout: NtfsLayout) -> Self {
            let cluster = layout.cluster;
            let mut volume = NtfsVolume::with_layout(64 * cluster, layout.clone());
            let parts_in_reverse_order = [(50 * cluster, cluster), (45 * cluster, 900)];
            let file = FilePlan::fragmented("evidence.jpg", &parts_in_reverse_order);
            let number = volume.add_file(NtfsRecord::deleted(&file.name), &file);
            let record_at = VOLUME_AT + volume.offset_of(number);
            let volume = volume.into_bytes();
            let medium = Disk::zeroed(2 * VOLUME_AT + volume.len()).with(VOLUME_AT, &volume);
            Self {
                layout,
                place: VOLUME_AT..VOLUME_AT + volume.len(),
                image: medium.into_bytes(),
                file,
                record_at,
            }
        }

        fn deleted_file(&self) -> KnownFile {
            let on_medium = |&(at, len): &(usize, usize)| range(VOLUME_AT + at, len);
            let extents: Vec<_> = self.file.parts.iter().map(on_medium).collect();
            let size = self.file.content.len() as u64;
            known_file(&self.file.name, self.record_at, size, &extents)
        }
    }

    #[test]
    fn a_deleted_ntfs_file_comes_back_from_a_volume_of_any_layout() {
        for volume in PlacedVolume::of_every_layout() {
            let image = &volume.image;
            let place = &volume.place;
            let expected = volume.deleted_file();
            assert_eq!(bytes_in(image, &expected.extents), volume.file.content);
            let copy_of_the_boot_sector = place.end - volume.layout.sector;
            for anchor in [place.start, copy_of_the_boot_sector] {
                let anchor = ByteOffset::new(anchor as u64);
                let mut found = Ntfs::locate(&mut Cursor::new(image), anchor).expect("NTFS");

                let counted = range(place.start, place.len() - volume.layout.sector);
                assert_eq!(found.volume().range, counted);
                let cluster = volume.layout.cluster as u64;
                assert_eq!(found.volume().allocation_bytes, cluster);
                let deleted = recover(&mut found, image).deleted;
                assert_eq!(deleted, slice::from_ref(&expected));
            }
        }
    }

    #[test]
    fn a_volume_that_lost_both_boot_sectors_is_found_by_its_table() {
        for volume in PlacedVolume::of_every_layout() {
            let layout = &volume.layout;
            let place = &volume.place;
            let mut image = volume.image.clone();
            image[place.start..][..SECTOR].fill(0);
            image[place.end - layout.sector..place.end].fill(0);

            let first_records = 4 * layout.record;
            let table_cluster = usize::try_from(layout.table[0].0).expect("a small number");
            let table = table_cluster * layout.cluster;
            let mirror = place.len() - layout.cluster - first_records.max(layout.cluster);
            for gone in [None, Some(table), Some(mirror)] {
                let mut image = image.clone();
                if let Some(at) = gone {
                    image[place.start + at..][..first_records].fill(0);
                }

                let mut found = volumes_found_by_tables(&image, &[]);

                assert_eq!(found.len(), 1, "{layout:?}, without {gone:?}");
                let whole = range(place.start, place.len());
                assert_eq!(found[0].volume().range, whole);
                let cluster = layout.cluster as u64;
                assert_eq!(found[0].volume().allocation_bytes, cluster);
                let deleted = recover(&mut found[0], &image).deleted;
                assert_eq!(deleted, [volume.deleted_file()]);
            }
        }
    }

    #[test]
    fn the_size_of_a_cluster_is_known_where_the_table_does_not_say_it() {
        let bytes_of_both_pieces = 8 * CLUSTER;
        let layout = NtfsLayout {
            table: vec![(4, 4), (40, 4)],
            ..NtfsLayout::default()
        };
        let mut volume = NtfsVolume::with_layout(VOLUME_BYTES, layout);
        let record_with_one_of_two_pieces = NtfsRecord::live("$MFT")
            .attribute_list("", &[(0, 0), (4, 15)])
            .stream("", &[(4, 4)], bytes_of_both_pieces);
        volume.set(0, record_with_one_of_two_pieces);
        let second_piece = NtfsRecord::extension(0).continued_stream("", 4, &[(40, 4)]);
        volume.set(15, second_piece);
        let number = volume.add(with_one_cluster(NtfsRecord::live("photo.jpg")));
        let record_at = volume.offset_of(number);
        let mut image = volume.into_bytes();
        let last_sector = image.len() - SECTOR;
        for boot_sector in [0, last_sector] {
            image[boot_sector..][..SECTOR].fill(0);
        }

        let mut found = volumes_found_by_tables(&image, &[]);

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].volume().allocation_bytes, CLUSTER);
        let extents = [from_cluster(40, CLUSTER)];
        assert_eq!(
            recover(&mut found[0], &image).existing,
            [known_file("photo.jpg", record_at, CLUSTER, &extents)]
        );
    }

    #[test]
    fn a_former_copy_of_the_first_records_makes_no_volume() {
        const SNAPSHOT_BLOCK: usize = 16 * NTFS_RECORD;
        const COPY_WITH_A_FILE: usize = 100 * NTFS_CLUSTER;

        let layout = NtfsLayout {
            table: vec![(4, 16)],
            ..NtfsLayout::default()
        };
        let mut volume = NtfsVolume::with_layout(VOLUME_BYTES, layout);
        volume.add(with_one_cluster(NtfsRecord::live("photo.jpg")));
        volume.set(40, with_one_cluster(NtfsRecord::live("other.jpg")));
        let (table, second_file) = (volume.offset_of(0), volume.offset_of(40));
        let mut image = volume.into_bytes();
        for (copy, blocks) in [
            (60 * NTFS_CLUSTER, 1),
            (COPY_WITH_A_FILE, 2),
            (200 * NTFS_CLUSTER, 1),
        ] {
            image.copy_within(table..table + blocks * SNAPSHOT_BLOCK, copy);
        }
        assert_eq!(structures_in(&image).ntfs_tables.len(), 5);

        let known = locate(&image);
        assert_eq!(volumes_found_by_tables(&image, &[&known]), []);
        assert_eq!(starts(&volumes_found_by_tables(&image, &[])), [0]);

        let file_in_the_copy = COPY_WITH_A_FILE + NTFS_FIRST_FILE_AT - table;
        for record_of_a_file in [NTFS_FIRST_FILE_AT, second_file, file_in_the_copy] {
            image[record_of_a_file..][..NTFS_RECORD].fill(0);
        }
        assert_eq!(starts(&volumes_found_by_tables(&image, &[])), [0; 0]);
    }

    #[test]
    fn a_table_that_was_moved_is_of_one_volume_with_the_former() {
        let volume_with_table_at = |cluster, names: &[&str]| {
            let layout = NtfsLayout {
                table: vec![(cluster, 8)],
                ..NtfsLayout::default()
            };
            let mut volume = NtfsVolume::with_layout(VOLUME_BYTES, layout);
            for name in names {
                volume.add(with_one_cluster(NtfsRecord::live(name)));
            }
            volume.into_bytes()
        };
        let before_it_was_moved = volume_with_table_at(4, &["photo.jpg"]);
        let mut image = volume_with_table_at(40, &["photo.jpg", "later.jpg"]);
        let former_table = 4 * NTFS_CLUSTER..12 * NTFS_CLUSTER;
        image[former_table.clone()].copy_from_slice(&before_it_was_moved[former_table]);

        let known = locate(&image);
        assert_eq!(volumes_found_by_tables(&image, &[&known]), []);
        let mut found = volumes_found_by_tables(&image, &[]);

        assert_eq!(starts(&found), [0]);
        let existing = recover(&mut found[0], &image).existing;
        let names = [Some("photo.jpg"), Some("later.jpg")];
        assert_eq!(names_of(&existing), names);
    }

    #[test]
    fn a_table_whose_runs_outgrew_its_record_is_read_to_its_end() {
        let layout = NtfsLayout {
            table: vec![(4, 4), (40, 4), (60, 4)],
            ..NtfsLayout::default()
        };
        let mut volume = NtfsVolume::with_layout(VOLUME_BYTES, layout);
        let first_piece = NtfsRecord::live("$MFT")
            .attribute_list("", &[(0, 0), (4, 15), (8, 26)])
            .stream("", &[(4, 4)], 12 * CLUSTER);
        let second_piece = NtfsRecord::extension(0).continued_stream("", 4, &[(40, 4)]);
        let third_piece = NtfsRecord::extension(0).continued_stream("", 8, &[(60, 4)]);
        let (in_the_first_piece, in_the_second_piece, in_the_third_piece) = (15, 26, 40);
        volume.set(0, first_piece);
        volume.set(in_the_first_piece, second_piece);
        volume.set(in_the_second_piece, third_piece);
        let late = NtfsRecord::deleted("late.jpg").stream("", &[(100, 1)], 4000);
        volume.set(in_the_third_piece, late);
        let record_at = volume.offset_of(in_the_third_piece);

        let found = deleted_files(&volume.into_bytes());

        let extents = [from_cluster(100, 4000)];
        assert_eq!(found, [known_file("late.jpg", record_at, 4000, &extents)]);
    }

    #[test]
    fn a_volume_whose_first_record_is_gone_is_read_through_the_mirror() {
        let file = FilePlan::new("evidence.jpg", 50 * NTFS_CLUSTER, 9000);
        let mut image = ntfs_volume(VOLUME_BYTES, &file);
        let expected = known_file(&file.name, NTFS_FIRST_FILE_AT, 9000, &file.extents());
        let first_record = 4 * NTFS_CLUSTER;
        image[first_record..][..NTFS_RECORD].fill(0);

        assert_eq!(deleted_files(&image), slice::from_ref(&expected));

        let bitmap_record = first_record + 6 * NTFS_RECORD;
        image.copy_within(bitmap_record..bitmap_record + NTFS_RECORD, first_record);
        let mirror = image.len() - 2 * NTFS_CLUSTER;
        image[mirror..][..NTFS_CLUSTER].fill(0);

        let no_record_is_known_to_be_of_its_table = deleted_files(&image);
        assert_eq!(no_record_is_known_to_be_of_its_table, []);
        let layout = locate(&image).volume().layout();
        let from_the_file_on = range(NTFS_FIRST_FILE_AT, image.len() - NTFS_FIRST_FILE_AT);
        let found = files_of_orphans(&image, from_the_file_on, Some(layout));
        assert_eq!(found, [expected]);
    }

    #[test]
    fn a_boot_sector_with_no_volume_behind_it_locates_none() {
        const STRAY_AT: usize = 1 << 20;

        let boot = &NtfsVolume::new(VOLUME_BYTES).into_bytes()[..SECTOR];
        let image = Disk::zeroed(4 << 20).with(STRAY_AT, boot).into_bytes();
        let stray = ByteOffset::new(STRAY_AT as u64);

        assert!(Ntfs::from_boot_sector(boot, stray).is_some());
        assert_eq!(Ntfs::locate(&mut Cursor::new(&image), stray), None);
    }

    #[test]
    fn a_record_that_does_not_read_costs_only_itself() {
        let file = FilePlan::new("kept.jpg", BTRFS_DATA_AT, 4096);
        let image = ntfs_volume(VOLUME_BYTES, &file);
        let mut src = UnreadableSector::at(&image, NTFS_FIRST_FILE_AT - NTFS_RECORD);
        let mut volume = Ntfs::locate(&mut src, START).expect("an NTFS volume");

        let found = volume.recover_deleted(&mut src, &[], &mut FolderCatalog::default());

        assert_eq!(found.deleted.len(), 1);
        assert_eq!(found.deleted[0].extents, file.extents());
    }

    #[test]
    fn an_ntfs_volume_says_when_it_was_formatted() {
        let image = NtfsVolume::new(VOLUME_BYTES).into_bytes();

        assert_eq!(locate(&image).volume().formatted, Some(time(NTFS_CREATED)));
    }

    #[test]
    fn an_ntfs_volume_names_the_files_it_has_and_says_where_they_lie() {
        let files_there = file_in_a_folder_and_file_in_the_root();
        let gone = deleted_file_beside_them();
        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        let photos = volume.add(NtfsRecord::live("Photos").as_folder());
        let year = NtfsRecord::live("2008").as_folder();
        let year = volume.add(year.in_folder(ntfs_reference(photos, 1)));
        for (file, folder) in files_there.iter().zip([year, NTFS_ROOT]) {
            let record = NtfsRecord::live(&file.name).in_folder(ntfs_reference(folder, 1));
            volume.add_file(record, file);
        }
        volume.add_file(NtfsRecord::deleted(&gone.name), &gone);
        let image = volume.into_bytes();

        let found = files(&image);

        assert_eq!(found.deleted.len(), 1);
        assert_lists_both(found.existing, &image, &files_there, "NTFS");
    }

    #[test]
    fn an_ntfs_file_ends_where_its_own_bytes_do() {
        let size = 20 * CLUSTER;
        let photo = |runs: &[(u64, u64)]| NtfsRecord::deleted("photo.jpg").stream("", runs, size);
        let written_in_part = photo(&[(40, 20)]).initialized_to(5000);
        let with_a_hole_after_a_cluster = photo(&[(40, 1), (NTFS_HOLE, 2), (41, 17)]);
        let four_of_twenty_compressed = photo(&[(40, 16), (56, 3), (NTFS_HOLE, 13)]).compressed();
        for (record, readable) in [
            (written_in_part, 5000),
            (with_a_hole_after_a_cluster, CLUSTER),
            (four_of_twenty_compressed, 16 * CLUSTER),
        ] {
            let mut volume = NtfsVolume::new(VOLUME_BYTES);
            volume.add(record);

            let found = deleted_files(&volume.into_bytes());

            let extents = [from_cluster(40, readable)];
            let expected = known_file("photo.jpg", NTFS_FIRST_FILE_AT, size, &extents);
            assert_eq!(found, [expected]);
        }
    }

    #[test]
    fn what_an_ntfs_file_wrote_is_in_use() {
        let live = NtfsRecord::live;
        let without_its_last_cluster = live("half.jpg")
            .stream("", &[(40, 4)], 4 * CLUSTER)
            .initialized_to(3 * CLUSTER);
        let with_a_hole =
            live("holed.jpg").stream("", &[(50, 1), (NTFS_HOLE, 2), (60, 1)], 4 * CLUSTER);
        let compressed_into_three_clusters = live("packed.txt")
            .stream("", &[(70, 3), (NTFS_HOLE, 13)], 16 * CLUSTER)
            .compressed();
        let inside_its_record = live("small.txt").attribute(0x80, &[7; 200]);
        let deleted = NtfsRecord::deleted("gone.jpg").stream("", &[(80, 2)], 2 * CLUSTER);
        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        for record in [
            without_its_last_cluster,
            with_a_hole,
            compressed_into_three_clusters,
            inside_its_record,
            deleted,
        ] {
            volume.add(record);
        }
        let image = volume.into_bytes();

        let used = units_in_use(&files(&image), NTFS_CLUSTER, &image);

        let bitmap = 3;
        let mirror = VOLUME_BYTES / NTFS_CLUSTER - 2;
        let table_clusters_that_begin_with_a_file = [4, 6, 10];
        let content = [40, 41, 42, 50, 60, 70, 71, 72];
        let expected = [
            &[bitmap][..],
            &table_clusters_that_begin_with_a_file,
            &content,
            &[mirror],
        ];
        assert_eq!(used, expected.concat());
    }

    #[test]
    fn content_in_a_record_is_put_together_from_where_its_bytes_are() {
        let content: Vec<u8> = (0..600_u32).map(|i| (i % 251) as u8).collect();
        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        volume.add(NtfsRecord::deleted("small.png").attribute(0x80, &content));
        let image = volume.into_bytes();
        let record = &image[NTFS_FIRST_FILE_AT..][..NTFS_RECORD];
        let content_at = record
            .windows(100)
            .position(|bytes| *bytes == content[..100])
            .expect("the record has the content");
        let attribute = NTFS_FIRST_FILE_AT + content_at - 24;

        let to_the_last_byte_of_the_sector = SECTOR - 1 - content_at;
        for skipped in [0, to_the_last_byte_of_the_sector] {
            let content = &content[skipped..];
            let len = u32::try_from(content.len()).expect("fits a record");
            let content_offset = u16::try_from(24 + skipped).expect("fits a record");
            let image = with_bytes(&image, attribute + 16, &len.to_le_bytes());
            let image = with_bytes(&image, attribute + 20, &content_offset.to_le_bytes());

            let found = deleted_files(&image);

            assert_eq!(found.len(), 1);
            assert_eq!(found[0].size, u64::from(len));
            assert_eq!(bytes_in(&image, &found[0].extents), content);
        }
    }

    #[test]
    fn a_file_is_called_by_its_long_name() {
        let long = ntfs_file_name("holiday at sea.jpg", NTFS_CREATED, 0);
        let alias = as_dos_alias(ntfs_file_name("HOLIDA~1.JPG", NTFS_CREATED, 0));
        for (names, expected) in [
            (vec![&alias, &long], "holiday at sea.jpg"),
            (vec![&long, &alias], "holiday at sea.jpg"),
            (vec![&alias], "HOLIDA~1.JPG"),
        ] {
            let mut record = NtfsRecord::deleted("");
            for name in names {
                record = record.attribute(0x30, name);
            }
            let mut volume = NtfsVolume::new(VOLUME_BYTES);
            volume.add(record);

            let found = deleted_files(&volume.into_bytes());

            assert_eq!(names_of(&found), [Some(expected)]);
        }
    }

    #[test]
    fn a_file_whose_runs_outgrew_its_record_is_read_from_the_others() {
        let size = 4 * CLUSTER;
        let first_run = |record: NtfsRecord| record.stream("", &[(40, 1)], size);
        let second_run = |base, first_cluster| {
            NtfsRecord::extension(base).continued_stream("", first_cluster, &[(60, 2)])
        };
        let third_run = NtfsRecord::extension(NTFS_FIRST_FILE).continued_stream("", 3, &[(50, 1)]);
        let all_runs = [(40, 1), (60, 2), (50, 1)];

        let list = [(0, 24), (1, 25), (3, 26)];
        let list_of_a_record_without_runs = [(0, 27), (1, 25), (3, 26)];
        let of_another_file = second_run(9, 1);
        let of_another_part = second_run(24, 2);
        for (has_first_run, list, second_run, expected) in [
            (true, list, second_run(24, 1), &all_runs[..]),
            (
                false,
                list_of_a_record_without_runs,
                second_run(24, 1),
                &all_runs,
            ),
            (true, list, of_another_file, &all_runs[..1]),
            (true, list, of_another_part, &all_runs[..1]),
        ] {
            let mut volume = NtfsVolume::new(VOLUME_BYTES);
            let base = NtfsRecord::deleted("scattered.jpg").attribute_list("", &list);
            volume.add(if has_first_run { first_run(base) } else { base });
            volume.add(second_run);
            volume.add(third_run.clone());
            volume.add(first_run(NtfsRecord::extension(NTFS_FIRST_FILE)));

            let found = deleted_files(&volume.into_bytes());

            let extents: Vec<_> = expected
                .iter()
                .map(|&(cluster, count)| from_cluster(cluster, count * CLUSTER))
                .collect();
            let expected = known_file("scattered.jpg", NTFS_FIRST_FILE_AT, size, &extents);
            assert_eq!(found, [expected]);
        }
    }

    #[test]
    fn a_record_of_no_deleted_file_is_not_reported() {
        let file_that_exists = with_one_cluster(NtfsRecord::live("live.jpg"));
        let folder = NtfsRecord::deleted("DCIM").as_folder();
        let made_for_a_file_that_never_came = NtfsRecord::extension(0);
        let with_nothing_left = NtfsRecord::deleted("");
        let part_of_another_record = with_one_cluster(NtfsRecord::extension(NTFS_FIRST_FILE));
        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        for record in [
            file_that_exists,
            folder,
            made_for_a_file_that_never_came,
            with_nothing_left,
            part_of_another_record,
        ] {
            volume.add(record);
        }
        let nameless = volume.add(with_one_cluster(NtfsRecord::deleted("")));
        let extents = [from_cluster(40, CLUSTER)];
        let nameless = known_file("", volume.offset_of(nameless), CLUSTER, &extents);
        let mut image = volume.into_bytes();

        assert_eq!(deleted_files(&image), slice::from_ref(&nameless));

        let layout = locate(&image).volume().layout();
        image[..5 * NTFS_CLUSTER].fill(0);
        let mirror = image.len() - 2 * NTFS_CLUSTER;
        let records = range(NTFS_FIRST_FILE_AT, mirror - NTFS_FIRST_FILE_AT);
        let existed = known_file("live.jpg", NTFS_FIRST_FILE_AT, CLUSTER, &extents);
        let found = files_of_orphans(&image, records, Some(layout));
        assert_eq!(found, [existed, nameless]);
        let (_, census) = orphans(&image, records);
        assert_eq!((census.valid, census.in_use), (6, 1));
    }

    const JOURNAL_ENTRIES: u64 = 100;
    const RENAMED: u64 = 50;

    fn name_in_journal(index: u64) -> String {
        format!("file-{index:04}.jpg")
    }

    fn deleted_names(indexes: Range<u64>) -> Vec<String> {
        let is_deletion = |index: &u64| *index != RENAMED;
        indexes.filter(is_deletion).map(name_in_journal).collect()
    }

    fn journal() -> Vec<u8> {
        const RENAMED_AND_CLOSED: u32 = 0x8000_2000;

        let entry = |index| {
            let mut entry = usn_deletion(&name_in_journal(index), index, NTFS_DELETED);
            if index == RENAMED {
                put(&mut entry, 40, &RENAMED_AND_CLOSED.to_le_bytes());
            }
            entry
        };
        let journal: Vec<u8> = (0..JOURNAL_ENTRIES).flat_map(entry).collect();
        assert!(journal.len() > 2 * NTFS_CLUSTER);
        assert_eq!(journal.len() % 100, 0, "all entries are alike");
        journal
    }

    fn add_journal(volume: &mut NtfsVolume, runs: &[(u64, u64)], len: usize) {
        let hole_as_windows_leaves_it = (NTFS_HOLE, 1000);
        let runs = [&[hole_as_windows_leaves_it], runs].concat();
        let size = 1000 * NTFS_CLUSTER + len;
        volume.add(NtfsRecord::live("$UsnJrnl").stream("$J", &runs, size as u64));
    }

    fn volume_with_journal_in_two_pieces(journal: &[u8]) -> Vec<u8> {
        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        let (start, rest) = journal.split_at(NTFS_CLUSTER);
        let runs_in_reverse_order = [volume.write(90, start), volume.write(80, rest)];
        add_journal(&mut volume, &runs_in_reverse_order, journal.len());
        volume.into_bytes()
    }

    fn read_journal<R: Read + Seek>(mut src: R) -> Vec<String> {
        let volume = Ntfs::locate(&mut src, START).expect("an NTFS volume");
        volume
            .change_journal(&mut src)
            .into_iter()
            .map(|deletion| deletion.name)
            .collect()
    }

    #[test]
    fn a_change_journal_is_read_wherever_it_lies() {
        let journal = journal();
        let in_two_pieces = volume_with_journal_in_two_pieces(&journal);
        let found = read_journal(Cursor::new(in_two_pieces));
        assert_eq!(found, deleted_names(0..JOURNAL_ENTRIES));

        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        let (start, rest) = journal.split_at(NTFS_CLUSTER);
        let runs = [volume.write(80, start), volume.write(90, rest)];
        let size = journal.len() as u64;
        let record = NtfsRecord::live("$UsnJrnl").attribute_list("$J", &[(0, 24), (1, 25)]);
        volume.add(record.stream("$J", &runs[..1], size));
        let its_extension = NtfsRecord::extension(24).continued_stream("$J", 1, &runs[1..]);
        volume.add(its_extension);
        let found = read_journal(Cursor::new(volume.into_bytes()));
        assert_eq!(found, deleted_names(0..JOURNAL_ENTRIES));
    }

    #[test]
    fn a_sector_of_a_change_journal_that_does_not_read_costs_the_entries_in_it() {
        let journal = journal();
        let image = volume_with_journal_in_two_pieces(&journal);
        let second_sector = 90 * NTFS_CLUSTER + SECTOR;
        let entry_bytes = (journal.len() / 100) as u64;
        let sector = SECTOR as u64;
        let lost = sector / entry_bytes..(2 * sector).div_ceil(entry_bytes);

        let found = read_journal(UnreadableSector::at(&image, second_sector));

        let kept = [0..lost.start, lost.end..JOURNAL_ENTRIES]
            .map(deleted_names)
            .concat();
        assert_eq!(found, kept);
    }

    #[test]
    fn of_a_very_long_change_journal_the_end_is_read() {
        let journal = journal();
        let first_entry = &journal[..journal.len() / 100];
        let all_that_is_read_of_any = vec![0; 64 << 20];
        let very_long = [first_entry, &all_that_is_read_of_any, &journal].concat();
        let mut volume = NtfsVolume::new(68 << 20);
        let run = volume.write(100, &very_long);
        add_journal(&mut volume, &[run], very_long.len());

        let found = read_journal(Cursor::new(volume.into_bytes()));

        assert_eq!(found, deleted_names(0..JOURNAL_ENTRIES));
    }

    #[test]
    fn a_change_journal_is_read_from_the_middle_of_an_entry_on() {
        let journal = journal();
        let record_in_entry_96 = 96 * journal.len() / 100 + 8;
        let cut = &journal[record_in_entry_96..];
        let number_that_could_be_a_length = 96_u32.to_le_bytes();
        assert_eq!(cut[..4], number_that_could_be_a_length);

        let expected = [97, 98, 99].map(|record| ntfs::UsnDeletion {
            name: name_in_journal(record),
            folder: FileReference::new(5, 1),
            record,
            timestamp: Some(time(NTFS_DELETED)),
        });
        assert_eq!(ntfs::usn_deletions(cut), expected);
    }

    #[test]
    fn a_deletion_is_that_of_the_last_file_a_record_had() {
        const DELETED: u64 = NTFS_DELETED;
        const LATER: u64 = NTFS_DELETED + 1;
        const BEFORE_THE_FILE: u64 = NTFS_CREATED;

        let (photo, other, nameless) = ("photo.jpg", "other.txt", "");
        for (name, journal, expected) in [
            (photo, &[(photo, DELETED)][..], (photo, Some(DELETED))),
            (
                photo,
                &[(photo, DELETED), (photo, LATER)],
                (photo, Some(LATER)),
            ),
            (photo, &[(photo, BEFORE_THE_FILE)], (photo, None)),
            (photo, &[(other, DELETED)], (photo, None)),
            (photo, &[(photo, DELETED), (other, LATER)], (photo, None)),
            (nameless, &[(other, BEFORE_THE_FILE)], (nameless, None)),
            (nameless, &[(photo, DELETED)], (photo, Some(DELETED))),
            (photo, &[], (photo, None)),
        ] {
            let mut volume = NtfsVolume::new(VOLUME_BYTES);
            let number = volume.add(with_one_cluster(NtfsRecord::deleted(name)));
            let journal: Vec<u8> = journal
                .iter()
                .flat_map(|&(name, time)| usn_deletion(name, number, time))
                .collect();
            let run = volume.write(80, &journal);
            add_journal(&mut volume, &[run], journal.len());

            let found = deleted_files(&volume.into_bytes());

            let (name, deleted) = expected;
            let extents = [from_cluster(40, CLUSTER)];
            let mut expected = known_file(name, NTFS_FIRST_FILE_AT, CLUSTER, &extents);
            expected.timestamps.deleted = deleted.map(time);
            assert_eq!(found, [expected]);
        }
    }

    fn index_entries(entries: &[(u64, Vec<u8>)], removed: &[u64]) -> Vec<IndexEntry> {
        ntfs::index_entries(&ntfs_index_buffer(entries, removed), START)
    }

    fn record_numbers(entries: &[IndexEntry]) -> Vec<Option<u64>> {
        let number = |entry: &IndexEntry| entry.record.map(FileReference::number);
        entries.iter().map(number).collect()
    }

    fn three_index_entries() -> Vec<(u64, Vec<u8>)> {
        let names = ["a.jpg", "b.jpg", "c.jpg"];
        let names = names.map(|name| ntfs_file_name(name, NTFS_CREATED, 9000));
        (26..).zip(names).collect()
    }

    #[test]
    fn an_index_still_has_the_names_that_were_taken_out_of_it() {
        const HEADER_BYTES: usize = 16;

        let entries = three_index_entries();
        let at = ByteOffset::new(1 << 20);
        let [a, b, c] = [
            ("a.jpg", Some(26)),
            ("b.jpg", Some(27)),
            ("c.jpg", Some(28)),
        ];
        let c_without_its_header = ("c.jpg", None);
        for (removed, expected) in [
            (&[][..], &[a, b, c][..]),
            (&[28], &[a, b, c_without_its_header]),
            (&[26], &[b, c, c_without_its_header]),
            (&[26, 27], &[c, c_without_its_header, c_without_its_header]),
        ] {
            let index = ntfs_index_buffer(&entries, removed);

            let found = ntfs::index_entries(&index, at);

            let found_names: Vec<_> = found
                .iter()
                .map(|entry| entry.name.name.as_str())
                .zip(record_numbers(&found))
                .collect();
            assert_eq!(found_names, expected, "{removed:?} removed");
            for entry in &found {
                let name = &entry.name;
                assert_eq!(name.timestamps.created, Some(time(NTFS_CREATED)));
                let about_the_file = (name.size, name.is_alias, name.is_folder);
                assert_eq!(about_the_file, (9000, false, false));
                let header = entry.record.map_or(0, |_| HEADER_BYTES);
                let entry_at =
                    usize::try_from(entry.at.get() - at.get()).expect("within the buffer");
                let first_unit = &index[entry_at + header + 66..][..2];
                let first_unit = u16::from_le_bytes([first_unit[0], first_unit[1]]);
                let first_letter = char::from_u32(first_unit.into());
                assert_eq!(first_letter, name.name.chars().next());
            }
        }
    }

    #[test]
    fn an_index_entry_with_lengths_that_do_not_fit_its_name_has_no_record() {
        let mut index = ntfs_index_buffer(&three_index_entries(), &[]);
        let first_entry = 64;
        let entry_bytes = 400_u16;
        let name_bytes = 300_u16;
        put(&mut index, first_entry + 8, &entry_bytes.to_le_bytes());
        put(&mut index, first_entry + 10, &name_bytes.to_le_bytes());

        let found = ntfs::index_entries(&index, START);

        assert_eq!(record_numbers(&found), [None, Some(27), Some(28)]);
    }

    #[test]
    fn a_name_without_a_record_has_to_state_a_time_that_can_be_true() {
        const DAY: u64 = 24 * 60 * 60 * 10_000_000;
        const YEAR_1980: u64 = 138_426 * DAY;
        const YEAR_2100: u64 = 182_256 * DAY;

        for (created, can_be_true) in [
            (YEAR_1980 - 1, false),
            (YEAR_1980, true),
            (YEAR_2100 - 1, true),
            (YEAR_2100, false),
        ] {
            let entries = [(26, ntfs_file_name("a.jpg", created, 9000))];
            let with_a_record = index_entries(&entries, &[]);
            assert_eq!(with_a_record.len(), 1, "{created}");
            let without_a_record = index_entries(&entries, &[26]);
            assert_eq!(
                without_a_record.len(),
                usize::from(can_be_true),
                "{created}"
            );
        }
    }

    #[test]
    fn a_record_of_a_later_table_is_none_of_the_one_it_lies_in() {
        const NUMBER_IN_THE_LATER_TABLE: u64 = 31;

        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        volume.add(with_one_cluster(NtfsRecord::live("first.jpg")));
        let second = volume.add(with_one_cluster(NtfsRecord::live("second.jpg")));
        let second_at = volume.offset_of(second);
        let image = volume.into_bytes();
        let of_a_later_table = || with_one_cluster(NtfsRecord::live("today.jpg"));
        let files_with_second_replaced = |record: NtfsRecord| {
            let record = record.into_bytes(NUMBER_IN_THE_LATER_TABLE, NTFS_RECORD);
            files(&with_bytes(&image, second_at, &record)).existing
        };

        let found = files_with_second_replaced(of_a_later_table());
        assert_eq!(names_of(&found), [Some("first.jpg")]);
        let found = files_with_second_replaced(of_a_later_table().without_record_number());
        assert_eq!(names_of(&found), [Some("first.jpg"), Some("today.jpg")]);
    }

    #[test]
    fn a_volume_that_was_made_smaller_has_its_files_still() {
        const BYTES_BEFORE: usize = 2 * VOLUME_BYTES - SECTOR;

        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        volume.add(with_one_cluster(NtfsRecord::live("photo.jpg")));
        let mut image = volume.into_bytes();
        let sectors_before = (BYTES_BEFORE / SECTOR) as u64;
        let former_copy_of_the_boot_sector =
            with_bytes(&image[..SECTOR], 40, &sectors_before.to_le_bytes());
        image.resize(BYTES_BEFORE, 0);
        image.extend(former_copy_of_the_boot_sector);

        let now = locate(&image);
        let anchor = ByteOffset::new(BYTES_BEFORE as u64);
        let mut before = Ntfs::locate(&mut Cursor::new(&image), anchor).expect("an NTFS volume");
        let volume_before = before.volume();
        assert_eq!(volume_before.range.len, BYTES_BEFORE as u64);
        assert_eq!(recover(&mut before, &image).existing.len(), 1);

        before.release_shared_table(&now);

        let files = recover(&mut before, &image);
        assert_eq!((files.existing, files.deleted), (Vec::new(), Vec::new()));
        let still_resolves_former_records = before.volume() == volume_before;
        assert!(still_resolves_former_records);
    }

    #[test]
    fn a_former_copy_of_a_record_is_told_from_an_orphan() {
        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        let number = volume.add(with_one_cluster(NtfsRecord::live("photo.jpg")));
        let image = volume.into_bytes();
        let mut volume = locate(&image);
        recover(&mut volume, &image);
        let is_former_copy = |record: NtfsRecord, number| {
            let record = record.into_bytes(number, NTFS_RECORD);
            let (found, _) = orphans(&record, range(0, NTFS_RECORD));
            found[0].is_copy_in(&volume)
        };
        let photo = || with_one_cluster(NtfsRecord::deleted("photo.jpg"));

        assert!(is_former_copy(photo(), number));
        let of_another_time = photo().created_at(NTFS_CREATED + 1);
        assert!(!is_former_copy(of_another_time, number));
        assert!(!is_former_copy(photo(), number + 1));
        assert!(!is_former_copy(photo().without_record_number(), number));
    }

    #[test]
    fn an_ntfs_file_is_in_the_folder_that_its_reference_is_of() {
        let made_after_the_file =
            NtfsRecord::deleted("later").with_times(NTFS_DELETED..NTFS_DELETED + 1);
        for (folder, sequence_number, expected) in [
            (NtfsRecord::live("there"), 1, Some("/there")),
            (NtfsRecord::deleted("by Windows"), 2, Some("/by Windows")),
            (NtfsRecord::deleted("by Linux"), 1, Some("/by Linux")),
            (NtfsRecord::live("later"), 2, None),
            (NtfsRecord::deleted("later"), 3, None),
            (made_after_the_file, 2, None),
        ] {
            let mut volume = NtfsVolume::new(VOLUME_BYTES);
            let folder = folder.as_folder().with_sequence_number(sequence_number);
            let number = volume.add(folder);
            let file = NtfsRecord::deleted("photo.jpg").in_folder(ntfs_reference(number, 1));
            volume.add(with_one_cluster(file));

            let found = deleted_files(&volume.into_bytes());

            let folder = folder_of(&found, "photo.jpg");
            assert_eq!(folder, expected, "{sequence_number}");
        }
    }

    fn orphan_folder(folders: &mut FolderCatalog<'_>, was_there: Range<u64>) -> Option<String> {
        let record = NtfsRecord::live("photo.jpg").in_folder(ntfs_reference(30, 1));
        let record = with_one_cluster(record.with_times(hours(&was_there)));
        let (mut found, _) = orphans(&record.into_bytes(40, NTFS_RECORD), range(0, NTFS_RECORD));
        let layout = Layout {
            start: START,
            cluster_bytes: CLUSTER,
        };
        let file = found.remove(0).into_file(Some(layout), folders);
        file.folder.as_deref().map(str::to_owned)
    }

    #[test]
    fn the_table_that_has_an_ntfs_file_knows_its_folder_best() {
        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        volume.set(30, NtfsRecord::live("there").as_folder());
        let photo = NtfsRecord::deleted("photo.jpg").in_folder(ntfs_reference(30, 1));
        volume.add(with_one_cluster(photo));
        let image = volume.into_bytes();
        let src = &mut Cursor::new(&image);
        let mut volume = locate(&image);
        let times = NTFS_CREATED + 1..NTFS_DELETED;
        let another = ntfs_folder_name(ntfs_reference(5, 1), "elsewhere", times);
        let entries = index_entries(&[(30, another)], &[]);

        let mut both_folders = FolderCatalog::from_index_entries(&entries);
        let files = volume.recover_deleted(src, &[], &mut both_folders);
        assert_eq!(folder_of(&files.deleted, "photo.jpg"), Some("/there"));
        assert_eq!(orphan_folder(&mut both_folders, 1..2), None);

        let mut that_of_the_table = FolderCatalog::default();
        volume.recover_deleted(src, &[], &mut that_of_the_table);
        let found = orphan_folder(&mut that_of_the_table, 1..2);
        assert_eq!(found.as_deref(), Some("/there"));
    }

    #[test]
    fn a_sweep_keeps_the_folders_and_the_pictures_that_an_index_names() {
        let file = |name| ntfs_file_name(name, NTFS_CREATED, 9);
        let times = NTFS_CREATED..NTFS_WRITTEN;
        let folder = ntfs_folder_name(ntfs_reference(5, 1), "Pictures.old", times);
        let entries = [
            (30, file("beach.JPG")),
            (31, file("notes.txt")),
            (32, folder),
            (33, file("jpg")),
            (34, file("party.avi")),
        ];

        let found = structures_in(&ntfs_index_buffer(&entries, &[])).ntfs_index_entries;

        let names: Vec<_> = found.iter().map(|entry| entry.name.name.as_str()).collect();
        assert_eq!(names, ["beach.JPG", "Pictures.old", "party.avi"]);
    }

    #[test]
    fn a_folder_known_from_elsewhere_was_there_when_the_file_was() {
        let folder = |parent, name: &str, was_there: Range<u64>| {
            ntfs_folder_name(ntfs_reference(parent, 1), name, hours(&was_there))
        };
        let with_the_same_reference = |second| {
            let of_two_volumes = [folder(5, "Album", 0..10), second];
            of_two_volumes
                .map(|folder| index_entries(&[(30, folder)], &[]))
                .concat()
        };

        let moved_to_the_second = 12..25;
        let from_one_volume_to_the_other = 5..25;
        let between_the_volumes = 12..15;
        let after_both = 31..40;
        let entries = with_the_same_reference(folder(5, "Cache", 20..30));
        for (was_there, expected) in [
            (1..2, Some("/Album")),
            (20..21, Some("/Cache")),
            (moved_to_the_second, Some("/Cache")),
            (from_one_volume_to_the_other.clone(), None),
            (between_the_volumes, None),
            (after_both, None),
        ] {
            let mut folders = FolderCatalog::from_index_entries(&entries);
            let found = orphan_folder(&mut folders, was_there.clone());
            assert_eq!(found.as_deref(), expected, "{was_there:?}");
        }

        let brought_back_from_a_copy = folder(5, "Album", 20..30);
        let another_of_that_name = folder(28, "Album", 20..30);
        for (second, expected) in [
            (brought_back_from_a_copy, Some("/Album")),
            (another_of_that_name, None),
        ] {
            let entries = with_the_same_reference(second);
            let mut folders = FolderCatalog::from_index_entries(&entries);
            let found = orphan_folder(&mut folders, from_one_volume_to_the_other.clone());
            assert_eq!(found.as_deref(), expected);
        }
    }

    #[test]
    fn what_an_index_lists_was_there_when_anything_in_it_changed() {
        let folder = |number, name: &str, last_hour: u64| {
            let times = hours(&(0..last_hour));
            (number, ntfs_folder_name(ntfs_reference(5, 1), name, times))
        };
        let long_name = "a".repeat(70);
        let entries = [
            folder(29, &long_name, 0),
            folder(31, "2009", 20),
            folder(30, "2008", 1),
        ];
        let long_name_that_leaves_room_for_whole_entries = &[29];
        for (removed, copies, expected) in [
            (&[][..], 1, Some("/2008")),
            (
                long_name_that_leaves_room_for_whole_entries,
                2,
                Some("/2008"),
            ),
            (&[29, 30], 1, None),
        ] {
            let entries = index_entries(&entries, removed);
            let is_the_folder = |entry: &&IndexEntry| {
                entry.record == Some(FileReference::new(30, 1)) && entry.name.name == "2008"
            };
            assert_eq!(entries.iter().filter(is_the_folder).count(), copies);
            let mut folders = FolderCatalog::from_index_entries(&entries);
            let by_what_changed_beside_it = orphan_folder(&mut folders, 5..6);
            assert_eq!(by_what_changed_beside_it.as_deref(), expected);
            let by_its_own_times = orphan_folder(&mut folders, 1..1);
            assert_eq!(by_its_own_times.as_deref(), Some("/2008"));
        }
    }

    #[test]
    fn a_folder_is_called_by_its_long_name_and_as_it_was_last() {
        let folder_called = |name, last_hour: u64| {
            ntfs_folder_name(ntfs_reference(5, 1), name, hours(&(0..last_hour)))
        };
        let names = [
            folder_called("Photos", 1),
            as_dos_alias(folder_called("PHOTOS~1", 9)),
            folder_called("Photos of 2008", 5),
        ];
        let mut entries = names.map(|name| index_entries(&[(30, name)], &[]));
        for _ in 0..entries.len() {
            entries.rotate_left(1);
            let entries = entries.concat();
            let mut folders = FolderCatalog::from_index_entries(&entries);
            let found = orphan_folder(&mut folders, 0..1);
            assert_eq!(found.as_deref(), Some("/Photos of 2008"));
        }
    }

    #[test]
    fn the_folders_above_a_file_are_known_from_wherever_they_are_named() {
        let times = NTFS_CREATED..NTFS_WRITTEN;
        let year = ntfs_folder_name(ntfs_reference(28, 1), "2008", times);
        let year_in_an_index = index_entries(&[(30, year)], &[]);
        let photos_in_a_record = |parent, sequence_number| {
            NtfsRecord::live("Photos")
                .in_folder(ntfs_reference(parent, 1))
                .as_folder()
                .with_sequence_number(sequence_number)
                .into_bytes(28, NTFS_RECORD)
        };
        let in_the_root = photos_in_a_record(5, 1);
        let in_a_folder_that_is_gone = photos_in_a_record(27, 1);
        let nothing = vec![0; NTFS_RECORD];
        let next_folder_with_that_record = photos_in_a_record(5, 2);
        for (record, expected) in [
            (in_the_root, "/Photos/2008"),
            (in_a_folder_that_is_gone, "Photos/2008"),
            (nothing, "2008"),
            (next_folder_with_that_record, "2008"),
        ] {
            let mut folders = FolderCatalog::from_index_entries(&year_in_an_index);
            let all = range(0, record.len());
            let census = &mut Census::default();
            ntfs::for_each_orphan(&mut Cursor::new(record), all, census, &mut folders, |_| {
                panic!("a folder is no file")
            });

            let found = orphan_folder(&mut folders, 1..2);

            assert_eq!(found.as_deref(), Some(expected));
        }
    }

    #[test]
    fn an_orphaned_record_is_resolved_against_a_volume() {
        const OUTSIDE_THE_TABLE: usize = VOLUME_AT + 100 * NTFS_CLUSTER;

        let file = FilePlan::new("orphan.jpg", 50 * NTFS_CLUSTER, 9000);
        let volume = ntfs_volume(VOLUME_BYTES, &file);
        let record = &volume[NTFS_FIRST_FILE_AT..][..NTFS_RECORD];
        let image = Disk::zeroed(VOLUME_AT + VOLUME_BYTES)
            .with(VOLUME_AT, &volume)
            .with(OUTSIDE_THE_TABLE, record)
            .into_bytes();
        let start = ByteOffset::new(VOLUME_AT as u64);
        let volume = Ntfs::locate(&mut Cursor::new(&image), start).expect("an NTFS volume");
        let record = range(OUTSIDE_THE_TABLE, NTFS_RECORD);

        let found = files_of_orphans(&image, record, Some(volume.volume().layout()));

        let extents = [range(VOLUME_AT + file.offset(), 9000)];
        assert_eq!(bytes_in(&image, &extents), file.content);
        let expected = known_file(&file.name, OUTSIDE_THE_TABLE, 9000, &extents);
        assert_eq!(found, [expected]);
        let (_, census) = orphans(&image, record);
        assert_eq!(census.seen, 1);

        let tables: Spans = volume.table_ranges().collect();
        let mirror = image.len() - 2 * NTFS_CLUSTER;
        for record in [VOLUME_AT + NTFS_FIRST_FILE_AT, mirror] {
            assert_eq!(&image[record..][..4], b"FILE");
            assert!(tables.contains(record as u64), "{record}");
        }
        assert!(!tables.contains(OUTSIDE_THE_TABLE as u64));
    }

    #[test]
    fn an_orphan_lies_nowhere_by_a_volume_with_other_clusters() {
        let pieces_in_each_layout = |record: NtfsRecord| {
            let record = record.into_bytes(77, NTFS_RECORD);
            let (found, _) = orphans(&record, range(0, NTFS_RECORD));
            [CLUSTER, 2 * CLUSTER].map(|cluster_bytes| {
                let layout = Layout {
                    start: START,
                    cluster_bytes,
                };
                found[0].extents_in(layout).len()
            })
        };
        let runs = [(40, 2), (50, 2)];
        let photo = || NtfsRecord::live("photo.jpg");

        let with_all_of_its_runs = photo().stream("", &runs, 16000);
        assert_eq!(pieces_in_each_layout(with_all_of_its_runs), [2, 0]);
        let with_half_of_its_runs = photo()
            .attribute_list("", &[(0, 77), (4, 78)])
            .stream("", &runs, 32000);
        assert_eq!(pieces_in_each_layout(with_half_of_its_runs), [2, 2]);
    }

    #[test]
    fn an_orphaned_record_says_what_it_can_without_a_volume() {
        let size = 6 * CLUSTER;
        let record = || {
            let attribute_that_reaches_the_update_sequence = [7; 500];
            NtfsRecord::deleted("split.jpg")
                .attribute(0x50, &attribute_that_reaches_the_update_sequence)
                .stream("", &[(4, 2), (64, 3), (9, 1)], size)
        };
        for record in [
            record().into_bytes(77, NTFS_RECORD),
            record().into_bytes(77, 4 * NTFS_RECORD),
            record().without_record_number().into_bytes(77, NTFS_RECORD),
        ] {
            let record_at = 5 * SECTOR;
            let image = Disk::zeroed(64 * 1024).with(record_at, &record);

            let found = files_without_a_volume(&image.into_bytes());

            assert_eq!(found, [known_file("split.jpg", record_at, size, &[])]);
        }
    }

    #[test]
    fn a_record_that_is_not_all_there_is_void() {
        let record = with_one_cluster(NtfsRecord::deleted("photo.jpg"));
        let record = record.into_bytes(24, NTFS_RECORD);
        assert_eq!(files_without_a_volume(&record).len(), 1);

        for keep in (0..NTFS_RECORD - 1).step_by(7) {
            let mut cut = record[..keep].to_vec();
            cut.resize(NTFS_RECORD, 0);
            assert_eq!(files_without_a_volume(&cut), [], "{keep} bytes are left");
        }

        let first_attribute = usize::from(u16::from_le_bytes([record[20], record[21]]));
        let longer_than_the_record = 0xFFFF_u32.to_le_bytes();
        let record = with_bytes(&record, first_attribute + 4, &longer_than_the_record);
        assert_eq!(files_without_a_volume(&record), []);
    }

    #[test]
    fn a_file_that_was_not_deleted_is_lost_with_its_volume() {
        let deleted = NtfsRecord::deleted;
        let photo_in_two_runs = deleted("holiday.JPG").stream("", &[(4, 1), (9, 1)], 4096);
        let photo_that_exists = NtfsRecord::live("live.jpg").stream("", &[(20, 1)], 4096);
        let note = deleted("notes.txt").stream("", &[(30, 1)], 4096);
        let small = deleted("small.txt").attribute(0x80, b"held in the record");
        let mut image = Disk::zeroed(64 * 1024);
        let records = [photo_in_two_runs, photo_that_exists, note, small];
        for (at, record) in (0..).step_by(NTFS_RECORD).zip(records) {
            image = image.with(at, &record.into_bytes(24, NTFS_RECORD));
        }
        let cut_by_a_later_write = b"FILE";
        let image = image
            .with(4 * NTFS_RECORD, cut_by_a_later_write)
            .into_bytes();

        let mut census = Census::default();
        for regions_read in 1..=2 {
            let mut found = Vec::new();
            ntfs::for_each_orphan(
                &mut Cursor::new(&image),
                range(0, image.len()),
                &mut census,
                &mut FolderCatalog::default(),
                |orphan| found.push(orphan),
            );

            let is_picture: Vec<_> = found.iter().map(FileRecord::has_media_name).collect();
            assert_eq!(is_picture, [true, true, false, false]);
            let expected = Census {
                seen: 5 * regions_read,
                valid: 4 * regions_read,
                in_use: regions_read,
                resident: regions_read,
                non_resident: 3 * regions_read,
                image_named: 2 * regions_read,
                runs: [2 * regions_read, regions_read, 0, 0, 0, 0, 0, 0],
            };
            assert_eq!(census, expected);
        }
    }
}

mod ext4 {
    use std::io::Cursor;
    use std::ops::Range;
    use std::slice;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use argos_engine::finding::{ByteOffset, Confidence, Timestamps};
    use argos_engine::fixture::images::Disk;
    use argos_engine::fixture::volumes::{
        BTRFS_DATA_AT, EXT4_BLOCK, EXT4_BLOCK_BITMAP, EXT4_BLOCKS_PER_GROUP, EXT4_DELETED_FILE,
        EXT4_DELETED_FILE_AT, EXT4_EXTENT_LEAF, EXT4_FORMATTED, EXT4_JOURNAL, EXT4_JOURNAL_BLOCKS,
        EXT4_JOURNALED_CREATION_AT, EXT4_JOURNALED_DELETION_AT, EXT4_ROOT, Ext4Volume, FilePlan,
        ext4_directory, ext4_superblock, ext4_volume, ext4_volume_with_journal,
        mark_ext4_blocks_used,
    };
    use argos_engine::fixture::{put, range, with_bytes};
    use argos_engine::fs::ext4::Ext4;
    use argos_engine::fs::{self, Files, KnownFile, Origin};

    use super::{
        NOWHERE, UnreadableSector, assert_files, assert_lists_both,
        assert_recovers_the_planted_bytes, file_in_a_folder_and_file_in_the_root, find_by_name,
        names_of, structures_in, units_in_use,
    };

    pub const ANCHOR: ByteOffset = ByteOffset::new(1024);
    const VOLUME_BYTES: usize = 256 * EXT4_BLOCK;
    const DESCRIPTORS_AT: usize = 2 * EXT4_BLOCK;
    const TABLE_AT: usize = 3 * EXT4_BLOCK;
    const JOURNAL_AT: usize = EXT4_JOURNAL * EXT4_BLOCK;
    const INODE_BYTES: usize = 256;

    const CREATION_AT: TransactionOffsets =
        transaction_offsets(EXT4_JOURNAL + 1, EXT4_JOURNALED_CREATION_AT);
    const DELETION_AT: TransactionOffsets =
        transaction_offsets(EXT4_JOURNAL + 5, EXT4_JOURNALED_DELETION_AT);

    struct TransactionOffsets {
        descriptor: usize,
        inode: usize,
        directory: usize,
        commit: usize,
    }

    const fn transaction_offsets(block: usize, inode: usize) -> TransactionOffsets {
        TransactionOffsets {
            descriptor: block * EXT4_BLOCK,
            inode,
            directory: (block + 2) * EXT4_BLOCK,
            commit: (block + 3) * EXT4_BLOCK,
        }
    }

    fn files(image: &[u8], origin: Origin) -> Files {
        let mut src = Cursor::new(image);
        let volume = Ext4::locate(&mut src, ANCHOR).expect("an ext4 volume");
        volume.recover_deleted(&mut src, origin)
    }

    pub fn deleted_files(image: &[u8]) -> Vec<KnownFile> {
        files(image, Origin::Current).deleted
    }

    fn volume_with_a_deleted_file() -> (Vec<u8>, FilePlan) {
        let file = FilePlan::new("deleted.jpg", 64 * EXT4_BLOCK, 3 * EXT4_BLOCK);
        (ext4_volume(VOLUME_BYTES, &file), file)
    }

    fn volume_of_two_groups() -> Vec<u8> {
        let file = FilePlan::new("deleted.jpg", 64 * EXT4_BLOCK, 3 * EXT4_BLOCK);
        ext4_volume((EXT4_BLOCKS_PER_GROUP + 256) * EXT4_BLOCK, &file)
    }

    fn copy_inode_as_created(image: &mut [u8], to: usize) {
        image.copy_within(CREATION_AT.inode..CREATION_AT.inode + INODE_BYTES, to);
    }

    fn leave_a_replay_from(image: &mut [u8], transaction: u32) {
        let first_block_of_the_log = 1_u32;
        put(image, JOURNAL_AT + 24, &transaction.to_be_bytes());
        put(
            image,
            JOURNAL_AT + 28,
            &first_block_of_the_log.to_be_bytes(),
        );
    }

    #[test]
    fn ext4_recovers_a_deleted_file_from_the_journal() {
        let (image, file) = volume_with_a_deleted_file();

        let found = deleted_files(&image);

        let [recovered] = found.as_slice() else {
            panic!("expected the one deleted file, got {}", found.len());
        };
        assert_eq!(recovered.source_object, Some(EXT4_DELETED_FILE as u64));
        assert_eq!(recovered.size, file.content.len() as u64);
        assert_eq!(
            recovered.confidence,
            Confidence::JournalResidue,
            "journal-mined extents are residue, never live metadata"
        );
        assert_recovers_the_planted_bytes(&image, &file, &recovered.extents);
    }

    #[test]
    fn a_journal_is_read_whatever_its_tags_hold() {
        let (image, file) = volume_with_a_deleted_file();
        let expected = deleted_files(&image);
        for (features, tag_bytes) in [(0x1, 8), (0x3, 12), (0x9, 10), (0xB, 14), (0x11, 16)] {
            let image = ext4_volume_with_journal(image.len(), &file, features);
            assert_eq!(deleted_files(&image), expected, "tags of {tag_bytes} bytes");
        }
    }

    #[test]
    fn a_journal_goes_on_at_its_start_when_it_reaches_its_end() {
        let (image, _) = volume_with_a_deleted_file();
        let expected = deleted_files(&image);
        for fast_commit_blocks in [0_u8, 2] {
            let mut image = with_bytes(&image, JOURNAL_AT + 87, &[fast_commit_blocks]);
            let log_blocks = EXT4_JOURNAL_BLOCKS - 1 - usize::from(fast_commit_blocks);
            for turned in 1..log_blocks {
                let log = &mut image[JOURNAL_AT + EXT4_BLOCK..][..log_blocks * EXT4_BLOCK];
                log.rotate_right(EXT4_BLOCK);
                assert_eq!(
                    deleted_files(&image),
                    expected,
                    "turned by {turned}, with {fast_commit_blocks} kept"
                );
            }
        }
    }

    #[test]
    fn a_transaction_that_was_cut_short_proves_nothing() {
        let (image, _) = volume_with_a_deleted_file();
        let number_without_a_commit = 500_u32.to_be_bytes();
        let number_at = CREATION_AT.descriptor + 8;
        let image = with_bytes(&image, number_at, &number_without_a_commit);

        assert_eq!(deleted_files(&image), []);
    }

    #[test]
    fn an_ext4_block_that_does_not_read_costs_only_what_it_held() {
        let file = FilePlan::new("kept.jpg", BTRFS_DATA_AT, 4096);
        let image = ext4_volume(1 << 20, &file);
        let mut src = UnreadableSector::at(&image, 11 * EXT4_BLOCK);
        let volume = Ext4::locate(&mut src, ANCHOR).expect("an ext4 volume");

        let found = volume.recover_deleted(&mut src, Origin::Current).deleted;

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].extents, file.extents());
    }

    #[test]
    fn an_ext4_file_is_deleted_when_the_volume_has_it_no_more() {
        let (image, _) = volume_with_a_deleted_file();
        let deleted = deleted_files(&image);
        assert_eq!(deleted.len(), 1);

        let mut existing = image;
        copy_inode_as_created(&mut existing, EXT4_DELETED_FILE_AT);
        assert_eq!(deleted_files(&existing), []);

        let another_generation = 7_u32.to_le_bytes();
        let given_out_again =
            with_bytes(&existing, EXT4_DELETED_FILE_AT + 100, &another_generation);
        assert_eq!(deleted_files(&given_out_again), deleted);

        let mut with_the_deletion_only_in_its_journal = existing;
        leave_a_replay_from(&mut with_the_deletion_only_in_its_journal, 2);
        let found = deleted_files(&with_the_deletion_only_in_its_journal);
        assert_eq!(found, deleted);
    }

    fn blocks_in_use(image: &[u8]) -> Vec<usize> {
        let files = files(image, Origin::Current);
        let used = units_in_use(&files, EXT4_BLOCK, image);
        let used_to_the_end = (EXT4_BLOCK - 1..image.len())
            .step_by(EXT4_BLOCK)
            .filter(|&at| files.in_use.contains(at as u64))
            .count();
        assert_eq!(used_to_the_end, used.len());
        used
    }

    #[test]
    fn an_ext4_volume_says_which_of_its_blocks_are_in_use() {
        let (mut image, _) = volume_with_a_deleted_file();
        mark_ext4_blocks_used(&mut image, &[20..30, 40..41]);
        let used: Vec<usize> = (20..30).chain([40]).collect();
        assert_eq!(blocks_in_use(&image), used);

        let none: [usize; 0] = [];
        let blocks_that_the_group_does_not_count = 0x5A5A_5A5A_u32.to_le_bytes();
        let bitmap_at = EXT4_BLOCK_BITMAP * EXT4_BLOCK;
        let overwritten = with_bytes(&image, bitmap_at, &blocks_that_the_group_does_not_count);
        assert_eq!(blocks_in_use(&overwritten), none);

        let bitmap_was_never_written = 2_u16.to_le_bytes();
        let unwritten = with_bytes(&image, DESCRIPTORS_AT + 18, &bitmap_was_never_written);
        assert_eq!(blocks_in_use(&unwritten), none);

        let medium_bytes = 2 * image.len();
        image.resize(medium_bytes, 0);
        assert_eq!(blocks_in_use(&image), used, "none behind the volume");
    }

    #[test]
    fn the_part_of_an_ext4_table_that_nobody_wrote_is_not_in_use() {
        let all: Range<usize> = 1..20;
        let (mut image, _) = volume_with_a_deleted_file();
        mark_ext4_blocks_used(&mut image, slice::from_ref(&all));

        let inodes_never_given_out = 5_u16.to_le_bytes();
        let last_block_of_the_table = 6;
        let image = with_bytes(&image, DESCRIPTORS_AT + 28, &inodes_never_given_out);
        let mut used: Vec<usize> = all.clone().collect();
        used.retain(|block| *block != last_block_of_the_table);
        assert_eq!(blocks_in_use(&image), used);

        let table_was_zeroed = 4_u16.to_le_bytes();
        let image = with_bytes(&image, DESCRIPTORS_AT + 18, &table_was_zeroed);
        assert_eq!(blocks_in_use(&image), all.collect::<Vec<_>>());
    }

    #[test]
    fn the_blocks_in_use_are_those_a_replay_would_leave() {
        const SECOND_TAG: usize = 44;

        let (mut image, _) = volume_with_a_deleted_file();
        mark_ext4_blocks_used(&mut image, &[20..21, 40..41]);
        let mut newer = image.clone();
        mark_ext4_blocks_used(&mut newer, &[30..31, 50..51]);
        let journaled_instead_of_the_directory = [
            (CREATION_AT, DESCRIPTORS_AT),
            (DELETION_AT, EXT4_BLOCK_BITMAP * EXT4_BLOCK),
        ];
        for (transaction, block_at) in journaled_instead_of_the_directory {
            let block = u32::try_from(block_at / EXT4_BLOCK).expect("a small volume");
            let tag_at = transaction.descriptor + SECOND_TAG;
            put(&mut image, tag_at, &block.to_be_bytes());
            let newer = &newer[block_at..][..EXT4_BLOCK];
            put(&mut image, transaction.directory, newer);
        }
        assert_eq!(blocks_in_use(&image), [20, 40]);

        leave_a_replay_from(&mut image, 1);

        assert_eq!(blocks_in_use(&image), [30, 50]);
    }

    #[test]
    fn an_ext4_file_comes_back_as_it_was_last() {
        let (mut image, file) = volume_with_a_deleted_file();
        copy_inode_as_created(&mut image, DELETION_AT.inode);
        let shorter = 2053_u32;
        put(&mut image, DELETION_AT.inode + 4, &shorter.to_le_bytes());

        let found = deleted_files(&image);

        assert_eq!(found.len(), 1);
        let kept = usize::try_from(shorter).expect("a small number");
        assert_eq!(found[0].extents, [range(file.offset(), kept)]);
    }

    fn time(seconds: u64) -> Option<SystemTime> {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
    }

    #[test]
    fn an_ext4_file_says_when_it_was_made_written_and_deleted() {
        let times = |image: &[u8]| deleted_files(image)[0].timestamps;
        let (image, _) = volume_with_a_deleted_file();
        let expected = Timestamps {
            created: time(1_600_000_000),
            modified: time(1_650_000_000),
            deleted: time(1_700_000_000),
        };
        assert_eq!(times(&image), expected);

        let created_at = CREATION_AT.inode + 144;
        let past_2038 = (1_u32 << 31).to_le_bytes();
        let its_first_extra_bit = 1_u32.to_le_bytes();
        let late = with_bytes(&image, created_at, &past_2038);
        let late = with_bytes(&late, created_at + 4, &its_first_extra_bit);
        assert_eq!(times(&late).created, time(1 << 31));

        let without_the_field_of_its_creation = 0_u16.to_le_bytes();
        let older_format = with_bytes(
            &image,
            CREATION_AT.inode + 128,
            &without_the_field_of_its_creation,
        );
        assert_eq!(times(&older_format).created, None);

        let next_inode_to_be_freed = 9_u32.to_le_bytes();
        let unfinished = with_bytes(&image, EXT4_DELETED_FILE_AT + 20, &next_inode_to_be_freed);
        assert_eq!(times(&unfinished).deleted, expected.deleted);
    }

    #[test]
    fn an_ext4_volume_says_when_it_was_formatted() {
        let formatted_by = |superblock: &[u8]| {
            let volume = Ext4::from_superblock(superblock, ANCHOR);
            volume.expect("a superblock").volume().formatted
        };
        let formatted = u64::from(EXT4_FORMATTED);
        let superblock = ext4_superblock(256);
        for (high_byte, expected) in [(0, formatted), (1, formatted + (1 << 32))] {
            let superblock = with_bytes(&superblock, 630, &[high_byte]);
            assert_eq!(formatted_by(&superblock), time(expected));
        }

        let field_that_older_programs_left_empty = 0_u32.to_le_bytes();
        let superblock = with_bytes(&superblock, 264, &field_that_older_programs_left_empty);
        assert_eq!(formatted_by(&superblock), None);
    }

    #[test]
    fn an_ext4_volume_names_the_files_it_has_and_says_where_they_lie() {
        let files_there = file_in_a_folder_and_file_in_the_root();
        let mut volume = Ext4Volume::new(1 << 20);
        let photos = volume.folder(EXT4_ROOT, "Photos");
        let year = volume.folder(photos, "2008");
        for (file, folder) in files_there.iter().zip([year, EXT4_ROOT]) {
            volume.add(folder, file);
        }
        let image = volume.into_bytes();
        for origin in [Origin::Current, Origin::Residual] {
            let found = files(&image, origin);
            assert_eq!(found.deleted, []);
            assert_lists_both(found.existing, &image, &files_there, "ext4");
        }
    }

    fn with_name(image: &[u8], directory_at: usize, name: &str) -> Vec<u8> {
        let entries = [
            (EXT4_ROOT, "."),
            (EXT4_ROOT, ".."),
            (EXT4_DELETED_FILE, name),
        ];
        let directory = ext4_directory(&entries, |_| false);
        with_bytes(image, directory_at, &directory)
    }

    fn name_of_the_deleted_file(image: &[u8]) -> Option<String> {
        let mut found = deleted_files(image);
        assert_eq!(found.len(), 1);
        found.remove(0).name
    }

    fn volume_with_inode_and_name_journaled_apart(
        is_named_first: bool,
        second_number: u32,
    ) -> Vec<u8> {
        let (image, _) = volume_with_a_deleted_file();
        let (written, named) = if is_named_first {
            (DELETION_AT, CREATION_AT)
        } else {
            (CREATION_AT, DELETION_AT)
        };
        let mut image = with_name(&image, named.directory, "férias.jpg");
        image[written.directory..][..EXT4_BLOCK].fill(0xEE);
        copy_inode_as_created(&mut image, written.inode);
        let block_without_inodes = 200_u32;
        let first_tag = named.descriptor + 12;
        put(&mut image, first_tag, &block_without_inodes.to_be_bytes());
        for header in [DELETION_AT.descriptor, DELETION_AT.commit] {
            put(&mut image, header + 8, &second_number.to_be_bytes());
        }
        image
    }

    #[test]
    fn an_ext4_file_has_the_last_name_a_directory_gave_it() {
        let (image, file) = volume_with_a_deleted_file();
        assert_eq!(name_of_the_deleted_file(&image), Some(file.name));

        let last_name = Some("férias.jpg".to_owned());
        let mut renamed = with_name(&image, DELETION_AT.directory, "férias.jpg");
        copy_inode_as_created(&mut renamed, DELETION_AT.inode);
        assert_eq!(name_of_the_deleted_file(&renamed), last_name);

        for is_named_first in [true, false] {
            let image = volume_with_inode_and_name_journaled_apart(is_named_first, 2);
            assert_eq!(name_of_the_deleted_file(&image), last_name);
        }
    }

    #[test]
    fn an_ext4_name_is_not_given_to_another_file() {
        let (image, file) = volume_with_a_deleted_file();
        let mut image = with_name(&image, DELETION_AT.directory, "newer.jpg");
        let another_generation = 7_u32.to_le_bytes();
        for inode_at in [DELETION_AT.inode, EXT4_DELETED_FILE_AT] {
            copy_inode_as_created(&mut image, inode_at);
            put(&mut image, inode_at + 100, &another_generation);
        }
        assert_eq!(name_of_the_deleted_file(&image), Some(file.name));

        image[CREATION_AT.directory..][..EXT4_BLOCK].fill(0xEE);
        assert_eq!(name_of_the_deleted_file(&image), None);
    }

    #[test]
    fn an_ext4_name_is_carried_as_far_as_the_log_has_lost_nothing() {
        type MoveSecond = fn(&mut [u8]);
        const TRANSACTION: usize = 4 * EXT4_BLOCK;

        let right_behind_the_first: MoveSecond = |_| {};
        let at_the_start_of_the_log: MoveSecond =
            |log| log[..2 * TRANSACTION].rotate_left(TRANSACTION);
        let a_block_further: MoveSecond =
            |log| log[TRANSACTION..2 * TRANSACTION + EXT4_BLOCK].rotate_right(EXT4_BLOCK);
        let number_after_a_mount = 4;
        let number_after_others = 5;
        for (second_number, move_second, is_carried) in [
            (number_after_a_mount, right_behind_the_first, true),
            (number_after_a_mount, at_the_start_of_the_log, true),
            (number_after_a_mount, a_block_further, false),
            (number_after_others, at_the_start_of_the_log, false),
        ] {
            for is_named_first in [true, false] {
                let mut image =
                    volume_with_inode_and_name_journaled_apart(is_named_first, second_number);
                move_second(&mut image[JOURNAL_AT + EXT4_BLOCK..]);
                let name = name_of_the_deleted_file(&image);
                assert_eq!(name.is_some(), is_carried, "number {second_number}");
            }
        }
    }

    #[test]
    fn a_block_that_is_no_directory_names_no_file() {
        let (image, _) = volume_with_a_deleted_file();
        let image = with_name(&image, CREATION_AT.directory, "a.jpg");
        assert!(name_of_the_deleted_file(&image).is_some());
        let [second_entry, third_entry] = [12, 24].map(|at| CREATION_AT.directory + at);

        for entry_bytes in [0_u16, 7, 12, 987, 992, 1004, 0xFFFF] {
            let image = with_bytes(&image, third_entry + 4, &entry_bytes.to_le_bytes());
            let name = name_of_the_deleted_file(&image);
            assert_eq!(name, None, "an entry of {entry_bytes} bytes");
        }

        let name_bytes_beyond_the_entry = 5;
        let image = with_bytes(&image, second_entry + 6, &[name_bytes_beyond_the_entry]);
        assert_eq!(name_of_the_deleted_file(&image), None);
    }

    #[test]
    fn ext4_recovers_a_fragmented_file_in_extent_order() {
        let file = FilePlan::fragmented(
            "fragmented.jpg",
            &[
                (96 * EXT4_BLOCK, 2 * EXT4_BLOCK),
                (48 * EXT4_BLOCK, EXT4_BLOCK),
                (150 * EXT4_BLOCK, EXT4_BLOCK),
            ],
        );
        let image = ext4_volume(VOLUME_BYTES, &file);

        let found = deleted_files(&image);

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].extents.len(), 3, "one range per extent entry");
        assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
    }

    #[test]
    fn ext4_recovers_a_file_whose_extents_outgrew_its_inode() {
        const EXTENTS_IN_AN_INODE: usize = 4;
        const HEADER_BYTES: usize = 12;
        const TAG_BYTES: usize = 16;
        const UUID_BEHIND_THE_FIRST_TAG: usize = 16;

        let parts = [64, 128, 96, 200, 80].map(|block| (block * EXT4_BLOCK, 3 * EXT4_BLOCK));
        assert!(parts.len() > EXTENTS_IN_AN_INODE);
        let file = FilePlan::fragmented("scattered.jpg", &parts);
        let image = ext4_volume(VOLUME_BYTES, &file);

        let mut only_in_the_journal = image.clone();
        only_in_the_journal[EXT4_EXTENT_LEAF * EXT4_BLOCK..][..EXT4_BLOCK].fill(0xEE);
        let tags_at = CREATION_AT.descriptor + HEADER_BYTES;
        let tag_of_the_leaf = tags_at + 2 * TAG_BYTES + UUID_BEHIND_THE_FIRST_TAG;
        let another_block = 1_u32.to_be_bytes();
        let only_on_the_volume = with_bytes(&image, tag_of_the_leaf, &another_block);

        for (image, leaf_is_in) in [
            (image, "both"),
            (only_in_the_journal, "the journal"),
            (only_on_the_volume, "the volume"),
        ] {
            let found = deleted_files(&image);
            assert_eq!(found.len(), 1, "the leaf is in {leaf_is_in}");
            assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
        }
    }

    #[test]
    fn an_extent_tree_claiming_an_impossible_depth_yields_no_extents() {
        let (image, _) = volume_with_a_deleted_file();
        let nine_levels = 9_u16.to_le_bytes();
        let too_deep = with_bytes(&image, CREATION_AT.inode + 46, &nine_levels);

        assert_eq!(deleted_files(&too_deep), []);
    }

    #[test]
    fn a_superblock_with_no_filesystem_behind_it_locates_nothing() {
        let superblock = ext4_superblock(256);
        let stray = Disk::zeroed(VOLUME_BYTES)
            .with(EXT4_BLOCK, &superblock)
            .into_bytes();

        assert!(
            Ext4::from_superblock(&superblock, ANCHOR).is_some(),
            "the superblock is self-consistent, which is exactly why consistency \
         cannot be the whole test"
        );
        assert_eq!(
            Ext4::locate(&mut Cursor::new(&stray), ANCHOR),
            None,
            "neither a root directory nor a journal is behind this anchor"
        );

        let (real, _) = volume_with_a_deleted_file();
        assert!(
            Ext4::locate(&mut Cursor::new(&real), ANCHOR).is_some(),
            "a real filesystem is confirmed by the same test that rejects the stray"
        );
    }

    #[test]
    fn a_superblock_whose_counts_disagree_is_not_an_anchor() {
        for (field, wrong, what) in [
            (
                0,
                99_u32,
                "an inode count that is not the per-group count times the groups",
            ),
            (
                20,
                0,
                "a first data block that contradicts the 1 KiB block size",
            ),
            (
                32,
                1 << 20,
                "more blocks per group than the block bitmap has bits",
            ),
            (
                40,
                1 << 20,
                "more inodes per group than the inode bitmap has bits",
            ),
            (4, 0, "no blocks at all"),
        ] {
            let superblock = with_bytes(&ext4_superblock(256), field, &wrong.to_le_bytes());
            assert_eq!(
                Ext4::from_superblock(&superblock, ANCHOR),
                None,
                "a superblock with {what} is not a superblock"
            );
        }
    }

    fn directory_that_names(image: &[u8], name: &str) -> usize {
        let holds_the_name = |block: &[u8; EXT4_BLOCK]| {
            block
                .windows(name.len())
                .any(|part| part == name.as_bytes())
        };
        let block = image
            .as_chunks::<EXT4_BLOCK>()
            .0
            .iter()
            .position(holds_the_name);
        block.expect("a directory with the name") * EXT4_BLOCK
    }

    #[test]
    fn the_folders_above_an_ext4_file_are_those_its_directories_still_name() {
        let mut volume = Ext4Volume::new(1 << 20);
        let photos = volume.folder(EXT4_ROOT, "Photos");
        let year = volume.folder(photos, "2008");
        volume.add(year, &FilePlan::new("beach.jpg", 64 * EXT4_BLOCK, 3000));
        let image = volume.into_bytes();
        let entries = [(3, "."), (2, ".."), (photos, "Music"), (12, "song.mp3")];
        let another_directory = ext4_directory(&entries, |number| number == photos);
        let beach = Some("beach.jpg");
        for (lost, name, folder) in [
            ("lost+found", beach, Some("2008")),
            ("2008", beach, None),
            ("beach.jpg", None, None),
        ] {
            let lost_at = directory_that_names(&image, lost);
            for written_since in [&vec![0; EXT4_BLOCK], &another_directory] {
                let image = with_bytes(&image, lost_at, written_since);
                let found = &files(&image, Origin::Residual).existing[0];
                assert_eq!(found.name.as_deref(), name, "without {lost}");
                assert_eq!(found.folder.as_deref(), folder, "without {lost}");
            }
        }
    }

    #[test]
    fn an_ext4_file_is_known_when_its_place_is_not() {
        let mut volume = Ext4Volume::new(1 << 20);
        for (block, name) in [(64, "beach.jpg"), (72, "blank.jpg")] {
            volume.add(EXT4_ROOT, &FilePlan::new(name, block * EXT4_BLOCK, 3000));
        }
        let mut image = volume.into_bytes();
        let existing = files(&image, Origin::Current).existing;
        let inode_of = |name| {
            let file = find_by_name(&existing, name).expect("one of the two");
            let number = file.source_object.expect("the number of its inode");
            let number = usize::try_from(number).expect("a small number");
            EXT4_DELETED_FILE_AT + (number - EXT4_DELETED_FILE) * INODE_BYTES
        };
        let (beach, blank) = (inode_of("beach.jpg"), inode_of("blank.jpg"));
        let blocks_as_ext2_lists_them = [&[64][..], &[0; 59]].concat();
        put(&mut image, beach + 40, &blocks_as_ext2_lists_them);
        let size_of_an_empty_file = [0; 4];
        put(&mut image, blank + 4, &size_of_an_empty_file);

        for origin in [Origin::Current, Origin::Residual] {
            let existing = files(&image, origin).existing;
            let expected = [("beach.jpg", NOWHERE, Confidence::FsMetadata)];
            assert_files(&existing, &expected, "a list of blocks");
            assert_eq!(existing[0].size, 3000);
            assert_eq!(existing[0].folder.as_deref(), Some("/"));
        }
    }

    #[test]
    fn an_ext4_volume_is_found_after_a_format_wrote_over_its_start() {
        let mut image = volume_of_two_groups();
        let deleted = deleted_files(&image);
        assert_eq!(deleted.len(), 1);
        image[..JOURNAL_AT].fill(0);

        let mut src = Cursor::new(&image);
        let superblock_of_the_second_group = (EXT4_BLOCKS_PER_GROUP + 1) * EXT4_BLOCK;
        let anchor = ByteOffset::new(superblock_of_the_second_group as u64);
        let volume = Ext4::locate(&mut src, anchor).expect("an ext4 volume");

        assert_eq!(volume.volume().range, range(0, image.len()));
        assert_eq!(volume.volume().allocation_bytes, EXT4_BLOCK as u64);
        let found = volume.recover_deleted(&mut src, Origin::Current);
        assert_eq!(found.deleted, deleted);
    }

    fn volume_with_a_photo_in_the_second_group() -> (Vec<u8>, FilePlan) {
        const FILES_THAT_FILL_THE_FIRST_GROUP: usize = 5;

        let mut volume = Ext4Volume::new(2 * EXT4_BLOCKS_PER_GROUP * EXT4_BLOCK);
        let folder = volume.folder(EXT4_ROOT, "Pictures");
        for index in 0..FILES_THAT_FILL_THE_FIRST_GROUP {
            let at = (100 + index) * EXT4_BLOCK;
            volume.add(folder, &FilePlan::new("note.txt", at, EXT4_BLOCK));
        }
        let in_second_group = |block| (EXT4_BLOCKS_PER_GROUP + block) * EXT4_BLOCK;
        let parts = [
            (in_second_group(200), 2 * EXT4_BLOCK),
            (in_second_group(100), 700),
        ];
        let photo = FilePlan::fragmented("photo.jpg", &parts);
        volume.add(folder, &photo);
        (volume.into_bytes(), photo)
    }

    #[test]
    fn an_ext4_volume_is_told_by_the_files_of_any_group() {
        let (mut image, photo) = volume_with_a_photo_in_the_second_group();
        let second_group = EXT4_BLOCKS_PER_GROUP * EXT4_BLOCK;
        image[..second_group].fill(0);
        let copy = ByteOffset::new((second_group + EXT4_BLOCK) as u64);
        let mut src = Cursor::new(&image);
        let volume = Ext4::locate(&mut src, copy).expect("an ext4 volume");

        let lost = volume.recover_deleted(&mut src, Origin::Residual).existing;

        assert_eq!(names_of(&lost), [Some("photo.jpg")]);
        assert_recovers_the_planted_bytes(&image, &photo, &lost[0].extents);

        let table_of_the_second_group = second_group + TABLE_AT;
        image[table_of_the_second_group..][..4 * EXT4_BLOCK].fill(0);
        let without_a_file = Ext4::locate(&mut Cursor::new(&image), copy);
        assert_eq!(without_a_file, None);
    }

    #[test]
    fn an_ext4_table_is_found_by_any_copy_of_the_descriptors() {
        let (image, photo) = volume_with_a_photo_in_the_second_group();
        for written in [0, 0xFF] {
            let mut image = image.clone();
            image[DESCRIPTORS_AT..][..EXT4_BLOCK].fill(written);

            let lost = files(&image, Origin::Residual).existing;

            assert_eq!(lost.len(), 6, "{written}");
            let found = find_by_name(&lost, "photo.jpg").expect("the photograph");
            assert_recovers_the_planted_bytes(&image, &photo, &found.extents);
        }
    }

    #[test]
    fn an_ext4_volume_that_was_resized_is_the_same() {
        let volume = |blocks, identity, start: u64| {
            let superblock = with_bytes(&ext4_superblock(blocks), 104, &[identity; 16]);
            let at = ByteOffset::new(start + ANCHOR.get());
            Ext4::from_superblock(&superblock, at).expect("a superblock")
        };
        let now = volume(256, 7, 0);
        assert!(volume(512, 7, 0).is_same_volume(&now));
        assert!(!volume(512, 8, 0).is_same_volume(&now), "another volume");
        assert!(!volume(512, 7, 4096).is_same_volume(&now), "a copy of it");
        let nameless = volume(256, 0, 0);
        assert!(
            !volume(512, 0, 0).is_same_volume(&nameless),
            "nothing says so"
        );
    }

    #[test]
    fn an_ext4_volume_is_as_large_as_its_superblock_says() {
        const INODES: usize = 0;
        const BLOCKS: usize = 4;
        const INODES_PER_GROUP: usize = 40;
        const FEATURES: usize = 96;
        const HIGH_HALF_OF_BLOCKS: usize = 336;
        const GROUPS_OF_THE_HIGH_HALF: u32 = 524_288;

        let blocks_stated = |fields: &[(usize, u32)]| {
            let mut superblock = ext4_superblock(256);
            for (at, value) in fields {
                put(&mut superblock, *at, &value.to_le_bytes());
            }
            let volume = Ext4::from_superblock(&superblock, ANCHOR)?;
            Some(volume.volume().range.len / EXT4_BLOCK as u64)
        };
        let sizes_of = |groups| {
            [
                (BLOCKS, 65_537),
                (INODES_PER_GROUP, 2048),
                (INODES, groups * 2048),
            ]
        };
        assert_eq!(blocks_stated(&sizes_of(8)), Some(65_537));

        let high_half = (HIGH_HALF_OF_BLOCKS, 1);
        let larger = sizes_of(GROUPS_OF_THE_HIGH_HALF + 8);
        let larger = [&larger[..], &[high_half]].concat();
        assert_eq!(blocks_stated(&larger), Some((1 << 32) + 65_537));

        let without_features = [&sizes_of(8)[..], &[high_half, (FEATURES, 0)]].concat();
        assert_eq!(blocks_stated(&without_features), Some(65_537));
    }

    #[test]
    fn an_ext4_inode_is_numbered_through_the_groups_before_its_own() {
        const INODES_PER_GROUP: u64 = 16;

        let (table_of_the_first, table_of_the_second) = (3, 8195);
        let bitmaps_and_exchanged_tables = [
            [40_u32, 41, table_of_the_second],
            [8232, 8233, table_of_the_first],
        ];
        let image = volume_of_two_groups();
        for (features, descriptor_bytes) in [(0_u32, 32), (0x80, 64)] {
            let mut image = with_bytes(&image, EXT4_BLOCK + 96, &features.to_le_bytes());
            for (group, blocks) in bitmaps_and_exchanged_tables.iter().enumerate() {
                let descriptor = DESCRIPTORS_AT + group * descriptor_bytes;
                put(
                    &mut image,
                    descriptor,
                    &blocks.map(u32::to_le_bytes).concat(),
                );
            }

            let found = deleted_files(&image);

            let numbers: Vec<_> = found.iter().map(|file| file.source_object).collect();
            let in_the_second_group = INODES_PER_GROUP + EXT4_DELETED_FILE as u64;
            assert_eq!(numbers, [Some(in_the_second_group)]);
        }
    }

    fn superblock_with_blocks_of(log_of_kib: u32) -> Vec<u8> {
        let fields = [
            (0, 2 * 8192),
            (4, 2 * 32_768),
            (20, 0),
            (24, log_of_kib),
            (32, 32_768),
            (40, 8192),
        ];
        let mut superblock = ext4_superblock(256);
        for (at, value) in fields {
            put(&mut superblock, at, &value.to_le_bytes());
        }
        superblock
    }

    fn superblock_in_front_of(next_block: &[u8]) -> Vec<u8> {
        [&[0; 1024], ext4_superblock(256).as_slice(), next_block].concat()
    }

    fn superblock_in_a_block_of_4_kib_in_front_of(next_block: &[u8]) -> Vec<u8> {
        let superblock = superblock_with_blocks_of(2);
        [&[0; 1024], superblock.as_slice(), &[0; 2048], next_block].concat()
    }

    fn headers_in(medium: &[u8]) -> usize {
        let window = [medium, &[0; fs::WINDOW_OVERLAP_BYTES]].concat();
        structures_in(&window).headers.len()
    }

    #[test]
    fn a_copy_of_a_superblock_in_a_journal_is_no_anchor() {
        let (volume, _) = volume_with_a_deleted_file();
        let block = |index: usize| volume[index * EXT4_BLOCK..][..EXT4_BLOCK].to_vec();
        let folder = ext4_directory(&[(2, "."), (2, ".."), (11, "lost+found")], |_| true);
        for (what, next_in_the_journal) in [
            ("an inode table", block(3)),
            ("a bitmap", block(EXT4_BLOCK_BITMAP)),
            ("a folder", folder),
            ("a block of the journal", block(EXT4_JOURNAL)),
            ("a block of zeros", vec![0; EXT4_BLOCK]),
            ("an erased block", vec![0xFF; EXT4_BLOCK]),
        ] {
            let small = superblock_in_front_of(&next_in_the_journal);
            assert_eq!(headers_in(&small), 0, "{what} is behind it");
            let large = superblock_in_a_block_of_4_kib_in_front_of(&next_in_the_journal);
            assert_eq!(headers_in(&large), 0, "{what} is behind it, in 4 KiB");
        }
    }

    #[test]
    fn a_superblock_in_front_of_its_descriptors_is_an_anchor() {
        let (volume, _) = volume_with_a_deleted_file();
        let descriptors = &volume[DESCRIPTORS_AT..][..EXT4_BLOCK];
        let small = superblock_in_front_of(descriptors);
        assert_eq!(headers_in(&small), 1);
        let cut_before_the_descriptors = structures_in(&small[..DESCRIPTORS_AT]);
        assert_eq!(cut_before_the_descriptors.headers, []);

        let bitmaps_and_table = [1025_u32, 1041, 1057].map(u32::to_le_bytes).concat();
        let descriptors = with_bytes(&[0; EXT4_BLOCK], 0, &bitmaps_and_table);
        let large = superblock_in_a_block_of_4_kib_in_front_of(&descriptors);
        assert_eq!(headers_in(&large), 1);

        let blocks_too_large_for_a_window = superblock_with_blocks_of(3);
        let medium = [&[0; 1024], blocks_too_large_for_a_window.as_slice()].concat();
        assert_eq!(headers_in(&medium), 1);

        let of_another_group = with_bytes(&ext4_superblock(256), 90, &[1]);
        let groups_before = vec![0; (EXT4_BLOCKS_PER_GROUP + 1) * EXT4_BLOCK];
        let medium = [groups_before, of_another_group].concat();
        assert_eq!(headers_in(&medium), 1);
    }
}

mod fat {
    use std::collections::HashSet;
    use std::io::{Cursor, Read, Seek};
    use std::iter;
    use std::ops::Range;
    use std::slice;
    use std::time::{Duration, UNIX_EPOCH};

    use argos_engine::finding::{ByteOffset, ByteRange, Confidence, Timestamps};
    use argos_engine::fixture::images::{Disk, photo_jpeg};
    use argos_engine::fixture::volumes::{
        BTRFS_DATA_AT, EXFAT_TABLE_AT, FAT_CLUSTER, FAT32_TABLE_AT, FatFile, FatVolume, FilePlan,
        SECTOR, btrfs_volume, exfat_checksum, ext4_volume, ntfs_volume,
    };
    use argos_engine::fixture::{bytes_in, put, range, with_bytes};
    use argos_engine::fs::fat::{self, Fat, ImageLookup, LayoutClue};
    use argos_engine::fs::{Files, FsKind, KnownFile, Layout, Origin};

    use super::{
        START, UnreadableSector, assert_lists_both, assert_recovers_the_planted_bytes,
        find_by_name, folder_of, names_of, structures_in,
    };

    const ROOT: usize = FatVolume::ROOT;
    const ENTRY_BYTES: usize = 32;
    const HIGH_HALF_OF_CLUSTER: usize = 20;
    const LOW_HALF_OF_CLUSTER: usize = 26;
    const EXFAT_WRITTEN_LEN: usize = 8;
    const EXFAT_LEN: usize = 24;

    fn volumes_of_each_kind(clusters: usize) -> [(FsKind, FatVolume); 3] {
        let len = clusters * FAT_CLUSTER;
        [
            (FsKind::Fat12, FatVolume::fat16(len, FAT_CLUSTER)),
            (FsKind::Fat32, FatVolume::fat32(len, FAT_CLUSTER)),
            (FsKind::ExFat, FatVolume::exfat(len, FAT_CLUSTER)),
        ]
    }

    const fn tier_in_one_piece(kind: FsKind) -> Confidence {
        match kind {
            FsKind::ExFat => Confidence::FsMetadata,
            _ => Confidence::ContiguousCarve,
        }
    }

    const fn tier_in_pieces(kind: FsKind) -> Confidence {
        match kind {
            FsKind::ExFat => Confidence::FsMetadata,
            _ => Confidence::Reassembled,
        }
    }

    fn content(len: usize, mark: u8) -> Vec<u8> {
        let plan = FilePlan::new("", 0, len);
        plan.content
            .iter()
            .map(|byte| byte.wrapping_add(mark))
            .collect()
    }

    fn with_a_deleted_photo(mut volume: FatVolume, len: usize) -> (Vec<u8>, FatFile) {
        let photo = volume.write(ROOT, "photo.jpg", &content(len, 1));
        volume.delete(&photo);
        (volume.into_bytes(), photo)
    }

    fn write_photo_around_a_file(volume: &mut FatVolume, gap: usize, len: usize) -> FatFile {
        let before = volume.write(ROOT, "gap.txt", &content(gap, 1));
        volume.write(ROOT, "between.txt", &content(FAT_CLUSTER, 2));
        volume.delete(&before);
        let photo = volume.write(ROOT, "photo.jpg", &content(len, 3));
        assert_eq!(photo.plan.parts.len(), 2, "the photograph is in two pieces");
        photo
    }

    fn cut_to(mut file: FatFile, len: usize) -> FatFile {
        file.plan.parts = vec![(file.plan.offset(), len)];
        file
    }

    fn short_entry(file: &FatFile) -> usize {
        *file.entries.last().expect("an entry")
    }

    fn clear_high_half_of_cluster(image: &mut [u8], file: &FatFile) {
        put(image, short_entry(file) + HIGH_HALF_OF_CLUSTER, &[0; 2]);
    }

    fn update_exfat_checksum(image: &mut [u8], entries: &[usize]) {
        const IN_USE: u8 = 0x80;

        let set: Vec<[u8; ENTRY_BYTES]> = entries
            .iter()
            .map(|&at| {
                let mut entry = *image[at..].first_chunk().expect("an entry");
                entry[0] |= IN_USE;
                entry
            })
            .collect();
        put(image, entries[0] + 2, &exfat_checksum(&set).to_le_bytes());
    }

    fn set_exfat_lengths(image: &mut [u8], file: &FatFile, fields: &[usize], len: u64) {
        for field in fields {
            put(image, file.entries[1] + field, &len.to_le_bytes());
        }
        update_exfat_checksum(image, &file.entries);
    }

    fn link_exfat_cluster(image: &mut [u8], cluster: usize, next: usize) {
        let next = u32::try_from(next).expect("a cluster number");
        let entry = EXFAT_TABLE_AT + cluster * 4;
        put(image, entry, &next.to_le_bytes());
    }

    struct Picture<'a> {
        at: usize,
        bytes: &'a [u8],
    }

    impl<'a> Picture<'a> {
        fn whole(file: &'a FatFile) -> Self {
            Self::beginning(file.plan.content.len(), file)
        }

        fn beginning(len: usize, file: &'a FatFile) -> Self {
            Self {
                at: file.plan.offset(),
                bytes: &file.plan.content[..len],
            }
        }
    }

    fn recover<R: Read + Seek>(
        volume: &Fat,
        src: &mut R,
        image: &[u8],
        pictures: &[Picture<'_>],
        origin: Origin,
    ) -> Files {
        let folders = structures_in(image).fat_folders;
        let start = |picture: &Picture| ByteOffset::new(picture.at as u64);
        let starts: Vec<_> = pictures.iter().map(start).collect();
        let whole_len = |_: &mut R, extents: &[ByteRange]| {
            let content = bytes_in(image, extents);
            let whole = pictures
                .iter()
                .map(|picture| picture.bytes)
                .find(|picture| content.starts_with(picture))?;
            Some(whole.len() as u64)
        };
        let images = ImageLookup {
            starts: &starts,
            whole_len,
        };
        volume.recover_deleted(src, &folders, images, origin)
    }

    fn locate(image: &[u8]) -> Fat {
        Fat::locate(&mut Cursor::new(image), START).expect("a FAT volume")
    }

    fn files(image: &[u8], pictures: &[Picture<'_>], origin: Origin) -> Files {
        let src = &mut Cursor::new(image);
        recover(&locate(image), src, image, pictures, origin)
    }

    fn deleted_files_by_pictures(image: &[u8], pictures: &[Picture<'_>]) -> Vec<KnownFile> {
        files(image, pictures, Origin::Current).deleted
    }

    fn deleted_files(image: &[u8], pictures: &[&FatFile]) -> Vec<KnownFile> {
        let pictures: Vec<_> = pictures.iter().map(|file| Picture::whole(file)).collect();
        deleted_files_by_pictures(image, &pictures)
    }

    fn assert_placed(found: &[KnownFile], expected: &[(&FatFile, Confidence)]) {
        let mut placed: Vec<_> = found
            .iter()
            .filter(|file| !file.extents.is_empty())
            .map(|file| (file.name.as_deref(), file.extents.clone(), file.confidence))
            .collect();
        let mut planted: Vec<_> = expected
            .iter()
            .map(|(file, tier)| (Some(&*file.plan.name), file.plan.extents(), *tier))
            .collect();
        placed.sort();
        planted.sort();
        assert_eq!(placed, planted);
    }

    #[test]
    fn a_deleted_fat_file_has_its_name_its_times_and_its_place() {
        const SHORT_NAME: &str = "IMG_0042.JPG";
        const DAY: Duration = Duration::from_hours(24);

        let created = UNIX_EPOCH + 19_358 * DAY + Duration::from_hours(12);
        let modified = created + DAY + Duration::from_mins(8);
        for (kind, mut volume) in volumes_of_each_kind(256) {
            let camera = volume.folder(ROOT, "DCIM", 1);
            let trip = volume.folder(camera, "holidays in Olinda", 1);
            let mut files = Vec::new();
            for folder in [ROOT, camera, trip] {
                for name in [
                    "vacation-photo.jpg",
                    "Ação à beira-mar, número 7.jpeg",
                    SHORT_NAME,
                ] {
                    files.push(volume.write(folder, name, &content(5000, 0)));
                    volume.write(folder, "still here.jpg", &content(100, 0));
                }
            }
            for file in &files {
                volume.delete(file);
            }

            let found = deleted_files(&volume.into_bytes(), &[]);

            assert_eq!(found.len(), files.len(), "{kind:?}");
            for file in &files {
                let is_it = |found: &&KnownFile| found.extents == file.plan.extents();
                let found = found.iter().find(is_it).expect("its content");
                let name = match &*file.plan.name {
                    SHORT_NAME if kind != FsKind::ExFat => "_MG_0042.JPG",
                    name => name,
                };
                assert_eq!(found.name.as_deref(), Some(name), "{kind:?}");
                assert_eq!(found.size, 5000);
                assert_eq!(found.timestamps.created, Some(created));
                assert_eq!(found.timestamps.modified, Some(modified));
                assert_eq!(found.confidence, tier_in_one_piece(kind));
            }
        }
    }

    #[test]
    fn what_is_in_use_in_a_fat_volume_is_what_its_files_have() {
        for (kind, mut volume) in volumes_of_each_kind(64) {
            let camera = volume.folder(ROOT, "DCIM", 1);
            let kept = volume.write(camera, "kept.jpg", &content(9000, 1));
            let gone = volume.write(camera, "gone.jpg", &content(9000, 2));
            volume.delete(&gone);

            let in_use = files(&volume.into_bytes(), &[], Origin::Current).in_use;

            for extent in kept.plan.extents() {
                let used_until = in_use.next_uncovered(extent.start.get());
                assert!(used_until >= extent.end_saturating().get(), "{kind:?}");
            }
            for extent in gone.plan.extents() {
                assert!(!in_use.overlaps(extent), "{kind:?}");
            }
        }
    }

    #[test]
    fn a_fat_volume_names_the_files_it_has_and_says_where_they_lie() {
        for (kind, mut card) in volumes_of_each_kind(64) {
            let photos = card.folder(ROOT, "Photos", 1);
            let year = card.folder(photos, "2008", 1);
            let first = card.write(year, "harbour.jpg", &content(9000, 1));
            let gone = card.write(year, "gone.jpg", &content(FAT_CLUSTER, 2));
            card.write(year, "notes.txt", &content(FAT_CLUSTER, 3));
            card.delete(&gone);
            let around_the_notes = card.write(ROOT, "lighthouse.jpg", &content(9000, 4));
            assert_eq!(around_the_notes.plan.parts.len(), 2);
            let image = card.into_bytes();
            let photos = [first.plan, around_the_notes.plan];
            for origin in [Origin::Current, Origin::Residual] {
                let mut found = files(&image, &[], origin);
                assert_eq!(found.deleted.len(), 1);
                let is_photo = |file: &KnownFile| file.name.as_deref() != Some("notes.txt");
                found.existing.retain(is_photo);
                assert_lists_both(found.existing, &image, &photos, &format!("{kind:?}"));
            }
        }
    }

    fn deleted_files_without_sector(
        image: &[u8],
        sector_at: usize,
        pictures: &[Picture<'_>],
    ) -> Vec<KnownFile> {
        let src = &mut UnreadableSector::at(image, sector_at);
        let volume = Fat::locate(src, START).expect("a FAT volume");
        recover(&volume, src, image, pictures, Origin::Current).deleted
    }

    #[test]
    fn what_one_fat32_table_lost_is_read_from_the_other() {
        let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
        let photo = write_photo_around_a_file(&mut volume, FAT_CLUSTER, 9000);
        volume.delete(&photo);
        let image = volume.into_bytes();

        let found = deleted_files_without_sector(&image, FAT32_TABLE_AT, &[Picture::whole(&photo)]);

        assert_placed(&found, &[(&photo, Confidence::Reassembled)]);
    }

    #[test]
    fn a_sector_of_a_fat_folder_that_does_not_read_costs_only_the_files_in_it() {
        let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
        for _ in 0..6 {
            volume.write(ROOT, "still here.txt", &[1]);
        }
        let last = volume.write(ROOT, "last.jpg", &content(9000, 1));
        volume.delete(&last);
        let folder = volume.offset_of(ROOT);
        assert!(last.entries[0] >= folder + SECTOR);

        let found = deleted_files_without_sector(&volume.into_bytes(), folder, &[]);

        assert_placed(&found, &[(&last, Confidence::FsMetadata)]);
    }

    #[test]
    fn a_lost_fat_file_goes_on_in_the_next_cluster_when_the_table_is_gone() {
        for (kind, mut card) in volumes_of_each_kind(64) {
            let gone = card.write(ROOT, "gone.txt", &content(FAT_CLUSTER, 1));
            let whole = card.write(ROOT, "whole.jpg", &content(9000, 2));
            card.delete(&gone);
            let split = card.write(ROOT, "split.jpg", &content(9000, 3));
            assert_eq!(split.plan.parts.len(), 2);
            let tables = card.tables();
            let mut image = card.into_bytes();
            let entries_of_no_cluster = if kind == FsKind::Fat12 { 3 } else { 8 };
            for table in tables {
                image[table][entries_of_no_cluster..].fill(0);
            }

            let mut lost = files(&image, &[], Origin::Residual).existing;

            lost.sort_by_key(|file| file.name.clone());
            let [split_found, whole_found] = lost.as_slice() else {
                panic!("{} files, {kind:?}", lost.len())
            };
            assert_recovers_the_planted_bytes(&image, &whole.plan, &whole_found.extents);
            assert_eq!(whole_found.confidence, tier_in_one_piece(kind));
            assert_eq!(split_found.extents, [range(split.plan.offset(), 9000)]);
            assert_eq!(split_found.confidence, Confidence::ContiguousCarve);
        }
    }

    #[test]
    fn a_fat32_name_is_that_of_the_file() {
        const LETTER_CASE: usize = 12;

        let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
        let short = volume.write(ROOT, "IMG_0042.JPG", &content(100, 1));
        let long = volume.write(ROOT, "vacation.jpg", &content(100, 2));
        volume.delete(&short);
        volume.delete(&long);
        let mut image = volume.into_bytes();
        let short = short.entries[0];
        for (halves_in_small_letters, expected) in [
            (0x08, "_mg_0042.JPG"),
            (0x10, "_MG_0042.jpg"),
            (0x18, "_mg_0042.jpg"),
        ] {
            let image = with_bytes(&image, short + LETTER_CASE, &[halves_in_small_letters]);
            let found = deleted_files(&image, &[]);
            assert_eq!(names_of(&found), [Some(expected), Some("vacation.jpg")]);
        }

        let behind_the_parts_of_the_long_name = short_entry(&long);
        image.copy_within(
            short..short + ENTRY_BYTES,
            behind_the_parts_of_the_long_name,
        );
        let found = deleted_files(&image, &[]);
        assert_eq!(names_of(&found), [Some("_MG_0042.JPG"); 2]);
    }

    fn times_of_the_photo(image: &[u8]) -> Timestamps {
        deleted_files(image, &[])[0].timestamps
    }

    #[test]
    fn the_time_a_fat_file_was_made_has_its_hundredths() {
        let [fat12, fat32, _] = volumes_of_each_kind(64);
        for (_, volume) in [fat12, fat32] {
            let (image, photo) = with_a_deleted_photo(volume, 100);
            let created = times_of_the_photo(&image).created.expect("a time");

            let image = with_bytes(&image, short_entry(&photo) + 13, &[150]);

            let with_hundredths = created + Duration::from_millis(1500);
            assert_eq!(times_of_the_photo(&image).created, Some(with_hundredths));
        }
    }

    #[test]
    fn exfat_times_have_their_hundredths_and_their_zone() {
        let volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
        let (mut image, photo) = with_a_deleted_photo(volume, 100);
        let times = times_of_the_photo(&image);
        let [created, modified] = [times.created, times.modified].map(|time| time.expect("a time"));

        let hundredths = [150, 0];
        let three_hours_behind = 0xF4;
        let five_and_a_half_ahead = 0x96;
        let zones = [three_hours_behind, five_and_a_half_ahead];
        let entry = photo.entries[0];
        put(&mut image, entry + 20, &[hundredths, zones].concat());
        update_exfat_checksum(&mut image, &photo.entries);

        let times = times_of_the_photo(&image);
        let created = created + Duration::from_hours(3) + Duration::from_millis(1500);
        assert_eq!(times.created, Some(created));
        let modified = modified - Duration::from_mins(5 * 60 + 30);
        assert_eq!(times.modified, Some(modified));
    }

    #[test]
    fn a_fragmented_fat_file_lies_around_the_files_that_were_there_first() {
        for (kind, mut volume) in volumes_of_each_kind(64) {
            let len = 4 * FAT_CLUSTER - 9;
            let photo = write_photo_around_a_file(&mut volume, 2 * FAT_CLUSTER, len);
            volume.delete(&photo);

            let found = deleted_files(&volume.into_bytes(), &[&photo]);

            assert_placed(&found, &[(&photo, tier_in_pieces(kind))]);
        }
    }

    #[test]
    fn a_fragmented_fat32_file_lies_around_files_deleted_after_it() {
        let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
        let clusters = |count: usize, mark: u8| content(count * FAT_CLUSTER, mark);
        let gaps = [0, 1].map(|mark| volume.write(ROOT, "gap.txt", &clusters(1, mark)));
        let in_one_piece = volume.write(ROOT, "inner.jpg", &clusters(4, 3));
        volume.delete(&gaps[1]);
        let around_it = volume.write(ROOT, "middle.jpg", &clusters(3, 4));
        volume.delete(&gaps[0]);
        let around_both = volume.write(ROOT, "outer.jpg", &clusters(2, 5));
        let photos = [&around_both, &around_it, &in_one_piece];
        assert_eq!(photos.map(|photo| photo.plan.parts.len()), [2, 2, 1]);
        for photo in photos {
            volume.delete(photo);
        }

        let found = deleted_files(&volume.into_bytes(), &photos);

        let expected = [
            (&around_both, Confidence::Reassembled),
            (&around_it, Confidence::Reassembled),
            (&in_one_piece, Confidence::ContiguousCarve),
        ];
        assert_placed(&found, &expected);
    }

    #[test]
    fn a_fat_file_that_goes_on_after_its_image_is_still_told() {
        let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
        let gap = volume.write(ROOT, "gap.txt", &content(FAT_CLUSTER, 1));
        let longer_and_older = volume.write(ROOT, "older.mov", &content(9 * FAT_CLUSTER, 2));
        volume.delete(&longer_and_older);
        let with_a_preview_behind = volume.write(ROOT, "camera.jpg", &content(5 * FAT_CLUSTER, 3));
        volume.delete(&gap);
        let around_it = volume.write(ROOT, "around.jpg", &content(3 * FAT_CLUSTER, 4));
        for file in [&with_a_preview_behind, &around_it] {
            volume.delete(file);
        }

        let pictures = [
            Picture::beginning(9000, &with_a_preview_behind),
            Picture::whole(&around_it),
        ];
        let found = deleted_files_by_pictures(&volume.into_bytes(), &pictures);

        let expected = [
            (&with_a_preview_behind, Confidence::ContiguousCarve),
            (&around_it, Confidence::Reassembled),
        ];
        assert_placed(&found, &expected);
    }

    fn with_a_bitmap_in_two_pieces(volume: FatVolume) -> Vec<u8> {
        const CLUSTERS: [usize; 2] = [2, 3];
        const END_OF_CHAIN: usize = u32::MAX as usize;

        let second = volume.offset_of(ROOT) - SECTOR;
        let mut image = volume.into_bytes();
        let elsewhere = image.len() - 2 * SECTOR;
        image.copy_within(second..second + SECTOR, elsewhere);
        image[second..][..SECTOR].fill(0);
        let cluster_elsewhere = CLUSTERS[1] + (elsewhere - second) / SECTOR;
        link_exfat_cluster(&mut image, CLUSTERS[0], cluster_elsewhere);
        link_exfat_cluster(&mut image, cluster_elsewhere, END_OF_CHAIN);
        image
    }

    #[test]
    fn an_exfat_file_ends_where_another_took_its_place() {
        let mut volume = FatVolume::exfat(4 * 1024 * 1024, SECTOR);
        volume.write(ROOT, "large.mov", &vec![1; 5000 * SECTOR]);
        let photo = volume.write(ROOT, "photo.jpg", &content(5 * SECTOR, 1));
        volume.delete(&photo);
        let mut covered = volume.clone();
        covered.overwrite(&photo, 0);
        covered.write(ROOT, "later.txt", &content(4 * SECTOR, 2));
        let mut without_its_fourth_cluster = volume;
        without_its_fourth_cluster.overwrite(&photo, 3);
        let mut without_its_first_as_well = without_its_fourth_cluster.clone();
        without_its_first_as_well.overwrite(&photo, 0);

        let found = |volume| deleted_files(&with_a_bitmap_in_two_pieces(volume), &[&photo]);
        for volume in [without_its_first_as_well, covered] {
            let gone = found(volume);
            assert_placed(&gone, &[]);
            assert_eq!(gone.len(), 1, "it is still known to have existed");
        }
        let found = found(without_its_fourth_cluster);
        let three_clusters = cut_to(photo, 3 * SECTOR);
        assert_placed(&found, &[(&three_clusters, Confidence::FsMetadata)]);
    }

    #[test]
    fn an_exfat_file_ends_where_writing_did() {
        let volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
        let (mut image, photo) = with_a_deleted_photo(volume, 5 * FAT_CLUSTER);
        set_exfat_lengths(&mut image, &photo, &[EXFAT_WRITTEN_LEN], 9000);

        let found = deleted_files(&image, &[]);

        let what_was_written = cut_to(photo, 9000);
        assert_placed(&found, &[(&what_was_written, Confidence::FsMetadata)]);
        assert_eq!(found[0].size, 5 * FAT_CLUSTER as u64);
    }

    #[test]
    fn a_fat_file_whose_deletion_was_cut_short_still_has_its_chain() {
        for (_, mut volume) in volumes_of_each_kind(64) {
            let photo = write_photo_around_a_file(&mut volume, FAT_CLUSTER, 9000);
            volume.mark_entries_deleted(&photo);

            let found = deleted_files(&volume.into_bytes(), &[&photo]);

            assert_placed(&found, &[(&photo, Confidence::FsMetadata)]);
        }
    }

    #[test]
    fn a_fat_file_gets_nothing_of_the_one_that_took_its_place() {
        for (kind, mut volume) in volumes_of_each_kind(64) {
            let files = [1, 2].map(|mark| volume.write(ROOT, "photo.jpg", &content(9000, mark)));
            for file in &files {
                volume.delete(file);
            }
            let later = volume.write(ROOT, "later.mov", &content(6 * FAT_CLUSTER, 3));
            let place = (files[0].plan.offset(), 6 * FAT_CLUSTER);
            assert_eq!(later.plan.parts, [place]);
            let mut image = volume.into_bytes();
            if kind == FsKind::ExFat {
                let few_of_its_clusters_were_written = 1;
                let field = [EXFAT_WRITTEN_LEN];
                set_exfat_lengths(&mut image, &later, &field, few_of_its_clusters_were_written);
            }

            let found = deleted_files(&image, &[]);

            assert_placed(&found, &[]);
            assert_eq!(found.len(), 2, "{kind:?}: they are known to have existed");
        }
    }

    #[test]
    fn a_fat_file_gets_nothing_of_a_folder_that_grew_over_it() {
        for empty in [FatVolume::fat32, FatVolume::exfat] {
            let mut volume = empty(256 * SECTOR, SECTOR);
            let mut files = Vec::new();
            let mut is_folder_full = false;
            while !is_folder_full {
                let file = volume.write(ROOT, "photo.jpg", &content(100, 1));
                is_folder_full = (short_entry(&file) + ENTRY_BYTES).is_multiple_of(SECTOR);
                files.push(file);
            }
            let [.., last_but_one, last] = files.as_slice() else {
                panic!("a sector has several files")
            };
            volume.delete(last);
            volume.delete(last_but_one);
            let later = volume.write(ROOT, "later.txt", &[1]);
            assert_eq!(later.plan.offset(), last_but_one.plan.offset());
            assert_eq!(later.entries[0], last.plan.offset(), "the folder grew");

            let found = deleted_files(&volume.into_bytes(), &[]);

            assert_placed(&found, &[]);
            assert_eq!(found.len(), 2, "they are known to have existed");
        }
    }

    #[test]
    fn a_file_that_exists_is_in_the_way_whatever_the_bitmap_says() {
        let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
        let photo = volume.write(ROOT, "photo.jpg", &content(5 * FAT_CLUSTER, 1));
        volume.delete(&photo);
        let before = volume.write(ROOT, "before.txt", &content(3 * FAT_CLUSTER, 2));
        volume.write(ROOT, "later.txt", &content(FAT_CLUSTER, 3));
        volume.delete(&before);
        let bitmap = volume.offset_of(ROOT) - FAT_CLUSTER;
        let mut image = volume.into_bytes();
        image[bitmap..][..FAT_CLUSTER].fill(0);

        let found = deleted_files(&image, &[]);

        let up_to_the_later_file = cut_to(photo, 3 * FAT_CLUSTER);
        let expected = [&before, &up_to_the_later_file].map(|file| (file, Confidence::FsMetadata));
        assert_placed(&found, &expected);
    }

    #[test]
    fn a_fat_file_has_no_cluster_twice_whatever_its_chain_says() {
        for is_deleted in [true, false] {
            let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
            let [front, gap, _] =
                [("front", 2), ("gap", 1), ("between", 1)].map(|(name, clusters)| {
                    let content = content(clusters * FAT_CLUSTER, 1);
                    volume.write(ROOT, name, &content)
                });
            volume.delete(&gap);
            let photo = volume.write(ROOT, "photo.jpg", &content(9000, 4));
            volume.delete(&front);
            if is_deleted {
                volume.delete(&photo);
            }
            let root = volume.offset_of(ROOT);
            let mut image = volume.into_bytes();
            let more_than_the_volume_has = 1 << 36;
            let fields = [EXFAT_WRITTEN_LEN, EXFAT_LEN];
            set_exfat_lengths(&mut image, &photo, &fields, more_than_the_volume_has);

            let [first, second] = [0, 1].map(|part| photo.plan.parts[part].0);
            let front = front.plan.offset();
            let last = second + FAT_CLUSTER;
            let free = last + FAT_CLUSTER;
            let end = image.len() - (image.len() - first) % FAT_CLUSTER;
            let first_cluster = range(first, FAT_CLUSTER);
            let back_to_its_start = (
                vec![(last, first)],
                vec![first_cluster, range(second, end - second)],
            );
            let to_the_front_and_no_further = (
                vec![(last, front), (front, free)],
                vec![
                    first_cluster,
                    range(second, 2 * FAT_CLUSTER),
                    range(front, 2 * FAT_CLUSTER),
                ],
            );
            for (links, expected) in [back_to_its_start, to_the_front_and_no_further] {
                let mut image = image.clone();
                for link in links {
                    let [cluster, next] =
                        <[usize; 2]>::from(link).map(|at| 3 + (at - root) / FAT_CLUSTER);
                    link_exfat_cluster(&mut image, cluster, next);
                }

                let files = files(&image, &[], Origin::Current);

                let files = [files.deleted, files.existing].concat();
                let photo = find_by_name(&files, "photo.jpg").expect("the photograph");
                assert_eq!(photo.extents, expected);
            }
        }
    }

    #[test]
    fn a_fat_file_that_was_moved_is_not_deleted() {
        for (kind, mut volume) in volumes_of_each_kind(64) {
            let folder = volume.folder(ROOT, "photos", 1);
            let file = volume.write(ROOT, "photo.jpg", &content(9000, 1));
            volume.rename(&file, folder, "renamed photo.jpg");

            let found = deleted_files(&volume.into_bytes(), &[&file]);

            assert_eq!(found, [], "{kind:?}");
        }
    }

    #[test]
    fn a_fat_volume_is_found_by_either_copy_of_its_boot_sector() {
        const VOLUME_AT: usize = 63 * SECTOR;
        const COPY_IN_FAT32: usize = 6 * SECTOR;
        const COPY_IN_EXFAT: usize = 12 * SECTOR;

        let copies = [None, Some(COPY_IN_FAT32), Some(COPY_IN_EXFAT)];
        for ((kind, volume), copy) in volumes_of_each_kind(64).into_iter().zip(copies) {
            let (volume, photo) = with_a_deleted_photo(volume, 9000);
            let whole = [vec![0; VOLUME_AT], volume].concat();
            let mut only_with_the_copy = whole.clone();
            only_with_the_copy[VOLUME_AT..][..SECTOR].fill(0);
            let by_the_copy = copy.map(|copy| [(&whole, copy), (&only_with_the_copy, copy)]);
            for (image, anchor) in iter::once((&whole, 0)).chain(by_the_copy.into_iter().flatten())
            {
                let src = &mut Cursor::new(image);
                let anchor = ByteOffset::new((VOLUME_AT + anchor) as u64);
                let volume = Fat::locate(src, anchor).expect("a FAT volume");
                assert_eq!(volume.kind, kind);
                assert_eq!(volume.volume().range.start.get(), VOLUME_AT as u64);
                let found = recover(&volume, src, image, &[], Origin::Current).deleted;
                let place = range(VOLUME_AT + photo.plan.offset(), 9000);
                assert_eq!(found[0].extents, [place]);
            }
        }
    }

    fn read_fat16_boot_sector_with(changes: &[(usize, &[u8])]) -> Option<Fat> {
        let mut boot = FatVolume::fat16(64 * FAT_CLUSTER, FAT_CLUSTER).into_bytes();
        boot.truncate(SECTOR);
        for (at, bytes) in changes {
            put(&mut boot, *at, bytes);
        }
        Fat::from_boot_sector(&boot, START)
    }

    #[test]
    fn a_volume_with_short_tables_is_fat12_or_fat16_by_how_many_clusters_it_has() {
        const RESERVED_SECTORS: u32 = 1;
        const ROOT_SECTORS: u32 = 32;
        const TABLE_SECTORS: u16 = 256;

        let kind_with = |clusters: u32| {
            let tables = 2 * u32::from(TABLE_SECTORS);
            let sectors = RESERVED_SECTORS + tables + ROOT_SECTORS + clusters;
            let one_sector_per_cluster = (13, &[1][..]);
            let no_short_count_of_sectors = (19, &[0; 2][..]);
            let volume = read_fat16_boot_sector_with(&[
                one_sector_per_cluster,
                no_short_count_of_sectors,
                (22, &TABLE_SECTORS.to_le_bytes()),
                (32, &sectors.to_le_bytes()),
            ]);
            volume.map(|volume| volume.kind)
        };
        let (fat12, fat16) = (Some(FsKind::Fat12), Some(FsKind::Fat16));
        for (clusters, kind) in [
            (0, None),
            (1, fat12),
            (4084, fat12),
            (4085, fat16),
            (65_524, fat16),
            (65_525, None),
        ] {
            assert_eq!(kind_with(clusters), kind, "{clusters} clusters");
        }
    }

    #[test]
    fn the_root_of_a_fat16_volume_takes_whole_sectors() {
        let first_cluster_behind = |entries: u16| {
            let entries = (17, &entries.to_le_bytes()[..]);
            let volume = read_fat16_boot_sector_with(&[entries]).expect("a volume");
            volume.volume().layout().start.get()
        };
        let behind_32_sectors = first_cluster_behind(512);
        assert_eq!(first_cluster_behind(497), behind_32_sectors);
        let behind_31_sectors = behind_32_sectors - SECTOR as u64;
        assert_eq!(first_cluster_behind(496), behind_31_sectors);
    }

    #[test]
    fn a_fat_boot_sector_with_a_value_that_cannot_be_is_none() {
        for (kind_of_medium, is_one) in [
            (0xF0, true),
            (0xF8, true),
            (0xFF, true),
            (0, false),
            (0xEF, false),
            (0xF1, false),
            (0xF7, false),
        ] {
            let volume = read_fat16_boot_sector_with(&[(21, &[kind_of_medium])]);
            assert_eq!(volume.is_some(), is_one, "{kind_of_medium:#x}");
        }
        for (field, at, value) in [
            ("bytes of a sector", 11, &[0, 0][..]),
            ("bytes of a sector", 11, &[0, 1]),
            ("bytes of a sector", 11, &[0, 3]),
            ("sectors of a cluster", 13, &[0]),
            ("sectors of a cluster", 13, &[3]),
            ("sectors before the first table", 14, &[0, 0]),
            ("tables", 16, &[0]),
            ("tables", 16, &[5]),
            ("sectors of a table", 22, &[0, 0]),
        ] {
            let volume = read_fat16_boot_sector_with(&[(at, value)]);
            assert_eq!(volume, None, "{field}: {value:?}");
        }
    }

    #[test]
    fn an_absurd_exfat_cluster_size_is_rejected_before_any_allocation() {
        let mut boot = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER).into_bytes();
        boot.truncate(SECTOR);
        let read = |boot: &[u8]| Fat::from_boot_sector(boot, START);
        assert!(read(&boot).is_some());
        let power_of_two_that_makes_512_tib = 40;
        boot[109] = power_of_two_that_makes_512_tib;
        assert!(read(&boot).is_none());
    }

    #[test]
    fn a_fat16_volume_has_the_files_of_its_root_and_of_its_folders() {
        for (kind, clusters) in [(FsKind::Fat16, 4500), (FsKind::Fat12, 2048)] {
            let mut card = FatVolume::fat16(clusters * SECTOR, SECTOR);
            let camera = card.folder(ROOT, "DCIM", 1);
            let large = card.write(ROOT, "LARGE.MOV", &content(1500 * SECTOR, 1));
            let photo = card.write(ROOT, "photo.jpg", &content(5000, 2));
            let notes = card.write(camera, "notes.txt", &content(5000, 3));
            let end_of_the_root = card.offset_of(camera);
            let mut last = card.write(ROOT, "last", &content(100, 4));
            while short_entry(&last) + ENTRY_BYTES < end_of_the_root {
                last = card.write(ROOT, "last", &content(100, 4));
            }
            let gone = [&photo, &notes, &last];
            for file in gone {
                card.delete(file);
            }
            card.delete_folder(camera);
            let mut image = card.into_bytes();
            let entry_of_the_folder = end_of_the_root;
            let entries = gone.map(short_entry).into_iter();
            for entry in entries.chain([short_entry(&large), entry_of_the_folder]) {
                let not_yet_of_a_cluster = [7, 1];
                put(
                    &mut image,
                    entry + HIGH_HALF_OF_CLUSTER,
                    &not_yet_of_a_cluster,
                );
            }

            assert_eq!(locate(&image).kind, kind);
            for origin in [Origin::Current, Origin::Residual] {
                let found = files(&image, &[], origin);
                let gone = gone.map(|file| (file, Confidence::ContiguousCarve));
                assert_placed(&found.deleted, &gone);
                let there = find_by_name(&found.existing, "LARGE.MOV").expect("the large file");
                assert_eq!(there.extents, large.plan.extents(), "{kind:?}");
            }
        }
    }

    #[test]
    fn two_short_tables_are_as_good_as_what_is_left_of_both() {
        const WITH_AN_ENTRY_IN_TWO_SECTORS: [usize; 2] = [340, 1364];
        const FIRST_CLUSTER: usize = 2;
        const ROOT_SECTORS: usize = 32;

        for (kind, clusters, entry_bits) in [(FsKind::Fat16, 4500, 16), (FsKind::Fat12, 2048, 12)] {
            let mut card = FatVolume::fat16(clusters * SECTOR, SECTOR);
            let gaps = WITH_AN_ENTRY_IN_TWO_SECTORS.map(|cluster| {
                let used = card.write(ROOT, "used", &content(SECTOR, 1)).plan;
                let sectors_behind_the_tables = (used.offset() - card.tables()[1].end) / SECTOR;
                let used = sectors_behind_the_tables - ROOT_SECTORS + FIRST_CLUSTER;
                let up_to_the_gap = vec![1; (cluster - used - 4) * SECTOR];
                card.write(ROOT, "large", &up_to_the_gap);
                card.write(ROOT, "gap", &content(6 * SECTOR, 2))
            });
            for gap in &gaps {
                card.delete(gap);
            }
            let split = card.write(ROOT, "split.jpg", &content(12 * SECTOR, 3));
            let pieces: Vec<_> = split.plan.parts.iter().map(|(at, _)| *at).collect();
            assert_eq!(pieces, gaps.map(|gap| gap.plan.offset()));
            let tables = card.tables();
            let whole = card.into_bytes();
            assert_eq!(locate(&whole).kind, kind);

            for (without_the_first_piece, without_the_second) in [(0, 1), (1, 0)] {
                let mut image = whole.clone();
                for (table, cluster) in [(without_the_first_piece, 338), (without_the_second, 1362)]
                {
                    let sector = cluster * entry_bits / 8 / SECTOR * SECTOR;
                    image[tables[table].start + sector..][..SECTOR].fill(0xAA);
                }
                let mut lost = files(&image, &[Picture::whole(&split)], Origin::Residual).existing;
                lost.retain(|file| file.name.as_deref() == Some("split.jpg"));
                assert_placed(&lost, &[(&split, Confidence::FsMetadata)]);
            }
        }
    }

    fn read_folder(image: &[u8], folder: usize) -> (Vec<LayoutClue>, Vec<KnownFile>) {
        let mut listed = Vec::new();
        let cluster = range(folder, FAT_CLUSTER);
        let clues = fat::layout_clues(&mut Cursor::new(image), cluster, &mut listed);
        (clues, listed)
    }

    struct FolderOfPhotos {
        image: Vec<u8>,
        folder: usize,
        kept: FatFile,
        gone: FatFile,
        written_in_part: FatFile,
    }

    impl FolderOfPhotos {
        fn on(kind: FsKind, mut card: FatVolume) -> Self {
            card.write(ROOT, "first.txt", &content(9000, 1));
            let camera = card.folder(ROOT, "DCIM", 1);
            card.folder(camera, "a folder has no size", 1);
            let kept = card.write(camera, "a photograph.jpg", &content(9000, 2));
            let gone = card.write(camera, "deleted.jpg", &content(5000, 3));
            let written_in_part = card.write(camera, "cut short.jpg", &content(7000, 4));
            card.delete(&gone);
            let folder = card.offset_of(camera);
            let mut image = card.into_bytes();
            if kind == FsKind::ExFat {
                set_exfat_lengths(&mut image, &written_in_part, &[EXFAT_WRITTEN_LEN], 6000);
            }
            Self {
                image,
                folder,
                kept,
                gone,
                written_in_part,
            }
        }
    }

    #[test]
    fn a_fat_folder_says_what_its_files_are_called_and_how_large_they_are() {
        for (kind, card) in volumes_of_each_kind(64) {
            let photos = FolderOfPhotos::on(kind, card);

            let (_, listed) = read_folder(&photos.image, photos.folder);

            let expected = [&photos.kept, &photos.gone, &photos.written_in_part].map(|file| {
                let size = file.plan.content.len() as u64;
                (Some(&*file.plan.name), size, Some(photos.folder as u64))
            });
            let found: Vec<_> = listed
                .iter()
                .map(|file| (file.name.as_deref(), file.size, file.source_object))
                .collect();
            assert_eq!(found, expected, "{kind:?}");
            for file in &listed {
                assert_eq!((&file.folder, &*file.extents), (&None, &[][..]));
                assert!(file.timestamps.modified.is_some());
            }
        }
    }

    #[test]
    fn a_fat_folder_says_which_clusters_its_files_are_in() {
        for (kind, card) in volumes_of_each_kind(64) {
            let photos = FolderOfPhotos::on(kind, card);
            let of = |file: &FatFile| (Some(file.plan.content.len() as u64), file.plan.offset());
            let of_the_folder_itself = (None, photos.folder);
            let (kind, expected) = match kind {
                FsKind::ExFat => (kind, vec![of(&photos.kept), of(&photos.gone)]),
                _ => (
                    FsKind::Fat32,
                    vec![
                        of_the_folder_itself,
                        of(&photos.kept),
                        of(&photos.written_in_part),
                    ],
                ),
            };

            let (clues, _) = read_folder(&photos.image, photos.folder);

            let folder = ByteOffset::new(photos.folder as u64);
            let found: Vec<_> = clues
                .iter()
                .map(|clue| (clue.kind, clue.folder, clue.size))
                .collect();
            let sizes: Vec<_> = expected
                .iter()
                .map(|(size, _)| (kind, folder, *size))
                .collect();
            assert_eq!(found, sizes);
            let layout = locate(&photos.image).volume().layout();
            for (clue, (_, at)) in clues.iter().zip(expected) {
                let first_cluster = ByteOffset::new(at as u64);
                let layouts: Vec<Layout> = clue.candidate_layouts(first_cluster).collect();
                assert!(layouts.contains(&layout), "{kind:?} {clue:?}");
                assert!(layouts.iter().all(|layout| layout.start <= folder));
                let has_smallest_clusters = |layout: &Layout| layout.cluster_bytes == SECTOR as u64;
                let would_begin_behind_the_folder = at > photos.folder;
                assert_eq!(
                    !layouts.iter().any(has_smallest_clusters),
                    would_begin_behind_the_folder,
                    "{clue:?}"
                );
            }
        }
    }

    #[test]
    fn a_fat_folder_lists_a_name_that_two_sectors_have() {
        let name = "a photograph with a long name.jpg";
        for (kind, mut card) in volumes_of_each_kind(64) {
            let camera = card.folder(ROOT, "DCIM", 1);
            let files = [1, 2, 3, 4].map(|size| card.write(camera, name, &content(size, 1)));
            let is_split = |file: &FatFile| {
                let sectors: HashSet<usize> = file.entries.iter().map(|at| at / SECTOR).collect();
                sectors.len() > 1
            };
            assert!(files.iter().any(is_split), "{kind:?}");
            let folder = card.offset_of(camera);

            let (_, listed) = read_folder(&card.into_bytes(), folder);

            assert_eq!(names_of(&listed), [Some(name); 4], "{kind:?}");
        }
    }

    struct Card {
        kind: FsKind,
        image: Vec<u8>,
        whole: FatFile,
        split: FatFile,
        notes: FatFile,
        tables: Vec<Range<usize>>,
        root: Range<usize>,
    }

    impl Card {
        fn of_each_family() -> [Self; 2] {
            const LEN: usize = 2048 * SECTOR;
            const MEDIUM_BEHIND_THE_CARD: usize = 256 * SECTOR;

            let volumes = [
                (FsKind::Fat32, FatVolume::fat32(LEN, SECTOR)),
                (FsKind::ExFat, FatVolume::exfat(LEN, SECTOR)),
            ];
            volumes.map(|(kind, mut card)| {
                let camera = card.folder(ROOT, "DCIM", 1);
                let gap = card.write(ROOT, "gap", &content(10 * SECTOR, 1));
                card.write(ROOT, "large", &content(900 * SECTOR, 2));
                card.delete(&gap);
                let split = card.write(camera, "split.jpg", &content(9000, 3));
                assert_eq!(split.plan.parts.len(), 2);
                let whole = card.write(camera, "whole.jpg", &content(9000, 4));
                let notes = card.write(ROOT, "notes.txt", &content(9000, 5));
                let gone = card.write(camera, "gone.jpg", &content(9000, 6));
                card.delete(&gone);
                let (tables, root) = (card.tables(), card.offset_of(ROOT));
                let mut image = card.into_bytes();
                image.resize(LEN + MEDIUM_BEHIND_THE_CARD, 0xAA);
                Self {
                    kind,
                    image,
                    whole,
                    split,
                    notes,
                    tables,
                    root: root..root + SECTOR,
                }
            })
        }

        fn without_boot_sectors_and(&self, gone: &[Range<usize>]) -> Vec<u8> {
            let mut image = self.image.clone();
            image[..self.tables[0].start].fill(0xAA);
            for gone in gone {
                image[gone.clone()].fill(0xAA);
            }
            image
        }

        fn end_of_tables(&self) -> usize {
            self.tables.last().expect("a table").end
        }

        fn start_and_clusters(volume: &Fat) -> (u64, u64) {
            let volume = volume.volume();
            let data = volume.range.end_saturating().get() - volume.layout().start.get();
            (volume.range.start.get(), data / volume.allocation_bytes)
        }

        fn start_and_clusters_by_its_tables(&self) -> (u64, u64) {
            let table = &self.tables[0];
            let (_, stated) = Self::start_and_clusters(&locate(&self.image));
            let clusters = if self.kind == FsKind::ExFat {
                let bits_of_a_byte = 8;
                stated.next_multiple_of(bits_of_a_byte)
            } else {
                let entries_in_whole_sectors = table.len() / 4;
                entries_in_whole_sectors as u64 - 2
            };
            (table.start as u64, clusters)
        }

        fn table_sectors_of_split(&self) -> [Vec<Range<usize>>; 2] {
            [0, 1].map(|piece| {
                let (at, _) = self.split.plan.parts[piece];
                let cluster = (at - self.end_of_tables()) / SECTOR + 2;
                let sector = cluster * 4 / SECTOR * SECTOR;
                self.tables
                    .iter()
                    .map(|table| table.start + sector..table.start + sector + SECTOR)
                    .collect()
            })
        }

        fn files_in(&self, image: &[u8], volume: Option<Fat>) -> Vec<KnownFile> {
            let volume = volume.expect("a volume");
            let pictures = [&self.whole, &self.split].map(Picture::whole);
            let src = &mut Cursor::new(image);
            let files = recover(&volume, src, image, &pictures, Origin::Residual);
            let mut files = [files.deleted, files.existing].concat();
            files.sort_by_key(|file| file.name.clone());
            files
        }

        fn files_with_boot_sectors(&self) -> Vec<KnownFile> {
            self.files_in(&self.image, Some(locate(&self.image)))
        }

        fn volume_by_layout(&self, image: &[u8]) -> Option<Fat> {
            let layout = locate(&self.image).volume().layout();
            let [last] = self.whole.plan.extents()[..] else {
                panic!("the photograph is in one piece")
            };
            let known_to_reach = last.end_saturating();
            Fat::from_layout(&mut Cursor::new(image), self.kind, layout, known_to_reach)
        }

        fn files_by_layout(&self, image: &[u8]) -> Vec<KnownFile> {
            self.files_in(image, self.volume_by_layout(image))
        }

        fn assert_files_are_known(&self, image: &[u8], case: &str) {
            const COPY_OF_THE_BOOT_SECTOR: usize = 6 * SECTOR;

            let expected = self.files_with_boot_sectors();
            assert_eq!(self.files_by_layout(image), expected, "{case}");
            let boot_sector = &self.image[COPY_OF_THE_BOOT_SECTOR..][..SECTOR];
            let image = with_bytes(image, COPY_OF_THE_BOOT_SECTOR, boot_sector);
            let anchor = ByteOffset::new(COPY_OF_THE_BOOT_SECTOR as u64);
            let volume = Fat::locate(&mut Cursor::new(&image), anchor);
            assert_eq!(self.files_in(&image, volume), expected, "{case}");
        }
    }

    #[test]
    fn a_fat_volume_that_lost_its_boot_sectors_still_has_all_of_its_files() {
        for card in Card::of_each_family() {
            let kind = card.kind;
            let expected = card.files_with_boot_sectors();
            let names = names_of(&expected);
            for name in ["gone.jpg", "large", "notes.txt", "split.jpg", "whole.jpg"] {
                assert!(names.contains(&Some(name)), "{name} of {names:?}");
            }
            let is_split = |file: &&KnownFile| file.size == 9000 && file.extents.len() == 2;
            let split = expected.iter().find(is_split).expect("a file in pieces");
            assert_eq!(split.confidence, Confidence::FsMetadata);

            let image = card.without_boot_sectors_and(&[]);
            let found = card.volume_by_layout(&image);

            assert_eq!(card.files_in(&image, found), expected, "{kind:?}");
            let found = found.expect("a volume");
            let stated = locate(&card.image).volume();
            assert_eq!(found.volume().layout(), stated.layout(), "{kind:?}");
            let size = card.start_and_clusters_by_its_tables();
            assert_eq!(Card::start_and_clusters(&found), size, "{kind:?}");
        }
    }

    #[test]
    fn one_fat32_table_is_enough() {
        let [card, _] = Card::of_each_family();
        let [first, second] = card.tables.as_slice() else {
            panic!("two tables")
        };
        for (gone, lost) in [("the first", first), ("the second", second)] {
            let mut image = card.without_boot_sectors_and(slice::from_ref(lost));
            card.assert_files_are_known(&image, &format!("{gone} is gone"));
            image[lost.clone()].fill(0);
            card.assert_files_are_known(&image, &format!("{gone} is blank"));
        }
    }

    #[test]
    fn two_fat32_tables_are_as_good_as_what_is_left_of_both() {
        let [card, _] = Card::of_each_family();
        let [first_piece, second_piece] = card.table_sectors_of_split();
        assert_ne!(
            first_piece, second_piece,
            "each piece has a sector of its own"
        );
        let without_a_part_of = |first: usize, second: usize| {
            card.without_boot_sectors_and(&[
                first_piece[first].clone(),
                second_piece[second].clone(),
            ])
        };
        let mut with_a_blank_part = without_a_part_of(0, 1);
        with_a_blank_part[second_piece[1].clone()].fill(0);
        let mut with_a_later_table = card.without_boot_sectors_and(&[]);
        let entries = with_a_later_table[first_piece[0].clone()].as_chunks_mut().0;
        for (next, entry) in (1_u32..).zip(entries).skip(2) {
            *entry = next.to_le_bytes();
        }
        for (case, image) in [
            ("a part of the first is gone", without_a_part_of(0, 0)),
            ("a part of the second is gone", without_a_part_of(1, 1)),
            ("a part of each is gone", without_a_part_of(0, 1)),
            ("a blank part says nothing", with_a_blank_part),
            (
                "a later one was in the place of the first",
                with_a_later_table,
            ),
        ] {
            card.assert_files_are_known(&image, case);
            let volume = card.volume_by_layout(&image).expect("a volume");
            let size = card.start_and_clusters_by_its_tables();
            assert_eq!(Card::start_and_clusters(&volume), size, "{case}");
        }
    }

    #[test]
    fn the_table_of_a_fat_volume_is_the_one_that_most_of_its_entries_speak_for() {
        for card in Card::of_each_family() {
            let [first_piece, second_piece] = card.table_sectors_of_split();
            let table = card.tables[0].start;
            let end_of_tables = card.end_of_tables();
            let gone: Vec<_> = (table..end_of_tables)
                .step_by(SECTOR)
                .map(|at| at..at + SECTOR)
                .filter(|sector| ![&first_piece[0], &second_piece[0]].contains(&sector))
                .collect();
            let mut image = card.without_boot_sectors_and(&gone);
            let mut link_to_the_next = |entry: usize, table: usize| {
                let next = u32::try_from((entry + 4 - table) / 4).expect("a small number");
                put(&mut image, entry, &next.to_le_bytes());
            };
            let (sectors, last_sectors) = gone.split_at(gone.len() - 4);
            let without_room_for_every_cluster = last_sectors[0].start;
            for entry in (without_room_for_every_cluster + 8..end_of_tables).step_by(4) {
                link_to_the_next(entry, without_room_for_every_cluster);
            }
            let of_another_volume = table + 2 * SECTOR - 16 * SECTOR;
            for entry in sectors[1..]
                .iter()
                .flat_map(|sector| sector.clone().step_by(8))
            {
                link_to_the_next(entry, of_another_volume);
            }
            let by_two_entries_that_mean_something_else = table - SECTOR;
            for entry in [sectors[0].start, sectors[0].start + 4] {
                link_to_the_next(entry, by_two_entries_that_mean_something_else);
            }

            let found = card.files_by_layout(&image);

            for file in [&card.split, &card.whole] {
                let is_it_by_the_table = |found: &&KnownFile| {
                    found.name.as_ref() == Some(&file.plan.name)
                        && found.confidence == Confidence::FsMetadata
                };
                let found = found
                    .iter()
                    .find(is_it_by_the_table)
                    .expect("the file, by the table");
                assert_eq!(found.extents, file.plan.extents(), "{:?}", card.kind);
            }
        }
    }

    fn extents_of_files_called<'a>(files: &'a [KnownFile], name: &str) -> Vec<&'a [ByteRange]> {
        files
            .iter()
            .filter(|file| file.name.as_deref() == Some(name))
            .map(|file| file.extents.as_slice())
            .collect()
    }

    #[test]
    fn a_fat_volume_without_its_root_has_the_files_of_its_folders() {
        for card in Card::of_each_family() {
            let image = card.without_boot_sectors_and(slice::from_ref(&card.root));

            let found = card.files_by_layout(&image);

            for file in [&card.whole, &card.split] {
                let name = &file.plan.name;
                let extents = file.plan.extents();
                assert_eq!(extents_of_files_called(&found, name), [extents], "{name}");
            }
            let in_the_root = find_by_name(&found, &card.notes.plan.name);
            assert_eq!(in_the_root, None, "{:?}", card.kind);
        }
    }

    #[test]
    fn a_file_of_a_fat_volume_without_tables_is_taken_to_be_in_one_piece() {
        for card in Card::of_each_family() {
            let kind = card.kind;
            let expected = card.files_with_boot_sectors();
            let image = card.without_boot_sectors_and(&card.tables);

            let found = card.files_by_layout(&image);

            for file in [&card.whole, &card.notes] {
                let name = &file.plan.name;
                let [found, expected] = [&found, &expected].map(|files| {
                    let file = find_by_name(files, name).expect("the file");
                    &file.extents
                });
                assert_eq!(found, expected, "{name} {kind:?}");
            }
            let split = find_by_name(&found, "split.jpg").expect("the file");
            assert_eq!(split.confidence, Confidence::ContiguousCarve);
            let in_one_piece = range(card.split.plan.offset(), 9000);
            assert_eq!(split.extents, [in_one_piece], "{kind:?}");
        }
    }

    #[test]
    fn a_folder_that_lies_where_the_root_was_is_not_the_root() {
        let [card, _] = Card::of_each_family();
        let mut later = FatVolume::fat32(card.image.len(), SECTOR);
        let camera = later.folder(ROOT, "DCIM", 1);
        let photo = later.write(camera, "later.jpg", &content(7000, 7));
        let camera = later.offset_of(camera);
        let folder = &later.into_bytes()[camera..][..SECTOR];
        let image = card.without_boot_sectors_and(&[]);
        let image = with_bytes(&image, card.root.start, folder);

        let found = card.files_by_layout(&image);

        let nowhere: &[ByteRange] = &[];
        let places = extents_of_files_called(&found, &photo.plan.name);
        assert_eq!(places, [nowhere]);
    }

    #[test]
    fn a_folder_that_only_the_table_has_is_lost_with_its_volume_and_not_before() {
        for (kind, mut card) in volumes_of_each_kind(64) {
            let above = card.folder(ROOT, "DCIM", 1);
            let camera = card.folder(above, "100ARGOS", 1);
            let photo = card.write(camera, "photo.jpg", &content(9000, 1));
            let overwritten = card.offset_of(above);
            let mut image = card.into_bytes();
            image[overwritten..][..FAT_CLUSTER].fill(0xAA);

            let found = |origin| files(&image, &[Picture::whole(&photo)], origin).deleted;

            assert_eq!(found(Origin::Current), [], "{kind:?}");
            let lost = found(Origin::Residual);
            assert_placed(&lost, &[(&photo, Confidence::FsMetadata)]);
        }
    }

    #[test]
    fn no_fat_volume_has_clusters_of_any_other_size() {
        const MEDIUM_BYTES: usize = 4 << 20;

        let image = vec![0; MEDIUM_BYTES];
        let is_volume = |kind, start: u64, cluster_bytes| {
            let start = ByteOffset::new(start);
            let layout = Layout {
                start,
                cluster_bytes,
            };
            Fat::from_layout(&mut Cursor::new(&image), kind, layout, start).is_some()
        };
        for (kind, largest) in [(FsKind::Fat32, 512 << 10), (FsKind::ExFat, 32 << 20)] {
            for bytes in [512, 4096, largest] {
                assert!(is_volume(kind, 1 << 20, bytes), "{kind:?} {bytes}");
            }
            for bytes in [0, 1, 256, 3000, 2 * largest, u64::MAX] {
                assert!(!is_volume(kind, 1 << 20, bytes), "{kind:?} {bytes}");
            }
            for start in [MEDIUM_BYTES as u64 + 1, u64::MAX] {
                assert!(!is_volume(kind, start, 4096), "behind the medium");
            }
        }
    }

    #[test]
    fn half_a_fat32_cluster_number_is_completed_by_an_image() {
        let mut volume = FatVolume::fat32(40 * 1024 * 1024, SECTOR);
        let kept = volume.write(ROOT, "kept.txt", &[1]);
        volume.rename(&kept, ROOT, "renamed.txt");
        let all_that_differ_in_the_low_half = vec![1; 65_535 * SECTOR];
        volume.write(ROOT, "large.mov", &all_that_differ_in_the_low_half);
        let files = [
            ("first.jpg", 5000, 1),
            ("second.jpg", 7000, 2),
            ("notes.txt", 600, 3),
        ];
        let files = files.map(|(name, len, mark)| volume.write(ROOT, name, &content(len, mark)));
        for file in &files {
            volume.delete(file);
        }
        let image = volume.into_bytes();
        let mut as_windows_leaves_it = image.clone();
        for file in &files {
            clear_high_half_of_cluster(&mut as_windows_leaves_it, file);
        }

        let [first, second, notes] = files
            .each_ref()
            .map(|file| (file, Confidence::ContiguousCarve));
        let pictures = [first.0, second.0];
        let found = deleted_files(&image, &pictures);
        assert_placed(&found, &[first, second, notes]);
        assert_eq!(found.len(), 3, "a new name is no deletion");
        let found = deleted_files(&as_windows_leaves_it, &pictures);
        assert_placed(&found, &[first, second]);
        assert_eq!(found.len(), 3, "the notes are still known to have existed");
    }

    #[test]
    fn a_deleted_fat32_folder_has_whole_numbers_or_halves_of_its_own() {
        let mut volume = FatVolume::fat32(40 * 1024 * 1024, SECTOR);
        let low = volume.folder(ROOT, "low", 1);
        let with_a_low_number = volume.write(low, "before.txt", &content(700, 1));
        volume.write(ROOT, "large.mov", &vec![1; 70_000 * SECTOR]);
        let camera = volume.folder(ROOT, "DCIM", 1);
        let photo = volume.write(camera, "photo.jpg", &content(5000, 2));
        let notes = volume.write(camera, "notes.txt", &content(600, 3));
        let deleted_with_its_whole_number = volume.write(ROOT, "other.txt", &content(600, 4));
        volume.delete(&deleted_with_its_whole_number);
        let formatted = volume.clone().reformatted(SECTOR).into_bytes();
        for file in [&photo, &notes] {
            volume.delete(file);
        }
        volume.delete_folder(camera);
        let mut cleared = volume.into_bytes();
        for file in [&photo, &notes] {
            clear_high_half_of_cluster(&mut cleared, file);
        }

        let found = deleted_files(&cleared, &[&photo]);
        let placed = [&photo, &deleted_with_its_whole_number];
        assert_placed(
            &found,
            &placed.map(|file| (file, Confidence::ContiguousCarve)),
        );
        assert_eq!(found.len(), 3, "the notes are still known to have existed");

        let never_deleted = [&with_a_low_number, &photo, &notes];
        let found = deleted_files(&formatted, &[&photo]);
        assert_placed(
            &found,
            &never_deleted.map(|file| (file, Confidence::ContiguousCarve)),
        );
    }

    #[test]
    fn an_image_is_that_of_the_entry_that_says_most_of_its_place() {
        let mut volume = FatVolume::fat32(40 * 1024 * 1024, SECTOR);
        volume.write(ROOT, "large.mov", &vec![1; 70_000 * SECTOR]);
        let folders = ["first", "second", "third"].map(|name| volume.folder(ROOT, name, 1));
        let files = [(0, 1), (0, 2), (1, 3), (1, 4), (2, 5)].map(|(folder, mark)| {
            let name = format!("photo-{mark}.jpg");
            volume.write(folders[folder], &name, &content(5000, mark))
        });
        for file in &files {
            volume.delete(file);
        }
        for folder in folders {
            volume.delete_folder(folder);
        }
        let mut image = volume.into_bytes();
        let [
            _,
            in_the_first,
            in_the_second,
            also_in_the_second,
            in_the_third,
        ] = &files;
        for (file, says_half_the_place_of) in [
            (in_the_first, in_the_second),
            (in_the_second, in_the_second),
            (also_in_the_second, in_the_third),
        ] {
            clear_high_half_of_cluster(&mut image, file);
            let half = short_entry(says_half_the_place_of) + LOW_HALF_OF_CLUSTER;
            image.copy_within(half..half + 2, short_entry(file) + LOW_HALF_OF_CLUSTER);
        }

        let there = [&files[0], in_the_second, in_the_third];
        let found = deleted_files(&image, &there);

        let placed = there.map(|file| (file, Confidence::ContiguousCarve));
        assert_placed(&found, &placed);
        assert_eq!(found.len(), 5);
    }

    #[test]
    fn the_files_of_a_deleted_folder_have_their_names_and_places() {
        for (kind, mut volume) in volumes_of_each_kind(64) {
            let gap = volume.write(ROOT, "gap.txt", &content(FAT_CLUSTER, 1));
            let camera = volume.folder(ROOT, "DCIM", 1);
            let trip = volume.folder(camera, "holidays in Olinda", 1);
            volume.delete(&gap);
            let around = volume.write(trip, "Ação à beira-mar.jpg", &content(9000, 2));
            assert_eq!(around.plan.parts.len(), 2, "it lies around both folders");
            let next = volume.write(trip, "next.txt", &content(5000, 3));
            for file in [&around, &next] {
                volume.delete(file);
            }
            volume.delete_folder(trip);
            volume.delete_folder(camera);

            let found = deleted_files(&volume.into_bytes(), &[&around]);

            let expected = [
                (&around, tier_in_pieces(kind)),
                (&next, tier_in_one_piece(kind)),
            ];
            assert_placed(&found, &expected);
            assert_eq!(found.len(), 3, "the folders themselves are no files");
            assert!(found.iter().all(|file| file.timestamps.created.is_some()));
        }
    }

    fn folder_after_a_quick_format(mut volume: FatVolume) -> (Vec<u8>, [FatFile; 3]) {
        let camera = volume.folder(ROOT, "DCIM", 1);
        let names = ["vacation-photo.jpg", "IMG_0042.JPG", "à noite.txt"];
        let files = names.map(|name| volume.write(camera, name, &content(5000, 1)));
        (volume.reformatted(FAT_CLUSTER).into_bytes(), files)
    }

    #[test]
    fn a_quick_format_leaves_the_names_of_what_was_in_a_folder() {
        for (kind, volume) in volumes_of_each_kind(64) {
            let (image, files) = folder_after_a_quick_format(volume);

            let found = deleted_files(&image, &[&files[0]]);

            let placed = files.each_ref().map(|file| (file, tier_in_one_piece(kind)));
            assert_placed(&found, &placed);
        }
    }

    #[test]
    fn a_date_of_exfat_that_is_a_long_name_in_fat_ends_no_folder() {
        let volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
        let (mut image, files) = folder_after_a_quick_format(volume);
        let entries = &files[0].entries;
        let second_half_of_2019 = [0x01, 0x4F];
        put(&mut image, entries[0] + 10, &second_half_of_2019);
        update_exfat_checksum(&mut image, entries);

        assert_eq!(deleted_files(&image, &[]).len(), files.len());
    }

    #[test]
    fn a_fat_name_that_begins_as_a_deleted_one_would_begins_with_another_byte() {
        let [fat12, fat32, _] = volumes_of_each_kind(64);
        for (_, volume) in [fat12, fat32] {
            let (image, files) = folder_after_a_quick_format(volume);
            let in_place_of_the_mark = [0x05];
            let image = with_bytes(&image, files[1].entries[0], &in_place_of_the_mark);

            let found = deleted_files(&image, &[]);

            let character_of_an_unknown_language = "\u{FFFD}MG_0042.JPG";
            assert!(find_by_name(&found, character_of_an_unknown_language).is_some());
        }
    }

    struct NestedFolders {
        volume: FatVolume,
        inner: usize,
        photo: FatFile,
        in_the_root: FatFile,
        beside: FatFile,
    }

    impl NestedFolders {
        fn on(mut volume: FatVolume) -> Self {
            let gaps = [1, 5000].map(|len| volume.write(ROOT, "gap", &vec![0; len]));
            let outer = volume.folder(ROOT, "DCIM", 1);
            for gap in &gaps {
                volume.delete(gap);
            }
            let inner = volume.folder(outer, "holidays in Olinda", 1);
            let photo = volume.write(inner, "photo.jpg", &content(5000, 1));
            let in_the_root = volume.write(ROOT, "in the root.jpg", &content(5000, 2));
            let beside = volume.write(outer, "beside.jpg", &content(5000, 3));
            assert!(volume.offset_of(inner) < volume.offset_of(outer));
            assert!(photo.plan.offset() < volume.offset_of(outer));
            Self {
                volume,
                inner,
                photo,
                in_the_root,
                beside,
            }
        }

        fn folder_of_the_photo(volume: FatVolume, pictures: &[&FatFile]) -> Option<String> {
            let found = deleted_files(&volume.into_bytes(), pictures);
            folder_of(&found, "photo.jpg").map(str::to_owned)
        }
    }

    #[test]
    fn a_fat_file_is_in_the_folder_that_lists_it() {
        for (kind, volume) in volumes_of_each_kind(64) {
            let mut folders = NestedFolders::on(volume);
            let volume = &mut folders.volume;
            for file in [&folders.photo, &folders.in_the_root] {
                volume.delete(file);
            }
            let found = deleted_files(&volume.clone().into_bytes(), &[]);
            let photo = folder_of(&found, "photo.jpg");
            assert_eq!(photo, Some("/DCIM/holidays in Olinda"), "{kind:?}");
            let in_the_root = folder_of(&found, "in the root.jpg");
            assert_eq!(in_the_root, Some("/"), "{kind:?}");

            volume.delete_folder(folders.inner);
            let deleted = folders.volume;
            let formatted = deleted.clone().reformatted(FAT_CLUSTER);
            let pictures = [&folders.photo, &folders.beside];
            for (volume, pictures) in [(deleted, &[][..]), (formatted, &pictures)] {
                let folder = NestedFolders::folder_of_the_photo(volume, pictures);
                assert_eq!(folder, None, "{kind:?}: another can have been there");
            }
        }
    }

    #[test]
    fn a_folder_without_the_one_above_it_has_the_name_that_is_left_of_it() {
        for (kind, volume) in volumes_of_each_kind(64) {
            let folders = NestedFolders::on(volume);
            let (photo, beside) = (&folders.photo, &folders.beside);
            let without_the_outer_name = folders.volume.reformatted(FAT_CLUSTER);
            let folder_by = |pictures: &[&FatFile]| {
                NestedFolders::folder_of_the_photo(without_the_outer_name.clone(), pictures)
            };
            let inner = Some("holidays in Olinda");

            assert_eq!(folder_by(&[photo, beside]).as_deref(), inner);
            assert_eq!(folder_by(&[beside]).as_deref(), inner);
            let states_its_own_place = kind != FsKind::ExFat;
            let expected = inner.filter(|_| states_its_own_place);
            assert_eq!(folder_by(&[photo]).as_deref(), expected, "{kind:?}");
        }
    }

    #[test]
    fn a_folder_of_today_is_not_called_as_the_one_before_it() {
        for (kind, volume) in volumes_of_each_kind(64) {
            let folders = NestedFolders::on(volume);
            let former = folders.volume.offset_of(folders.inner);
            let mut volume = folders.volume.reformatted(FAT_CLUSTER);
            let music = volume.folder(ROOT, "Music", 1);
            assert_eq!(volume.offset_of(music), former);
            let song = volume.write(music, "cover.jpg", &content(5000, 4));
            assert_eq!(song.plan.parts, folders.photo.plan.parts);
            volume.delete(&song);

            let found = deleted_files(&volume.into_bytes(), &[&song, &folders.beside]);

            let folder = folder_of(&found, "cover.jpg");
            assert_eq!(folder, Some("/Music"), "{kind:?}");
        }
    }

    #[test]
    fn a_folder_that_lost_its_first_sector_still_has_its_name() {
        for (kind, mut volume) in volumes_of_each_kind(64) {
            let camera = volume.folder(ROOT, "DCIM", 1);
            let trip = volume.folder(camera, "trip", 1);
            for _ in 0..16 {
                volume.write(trip, "OTHER.TXT", &[1]);
            }
            let photo = volume.write(trip, "photo.jpg", &content(5000, 1));
            let beside = volume.write(camera, "beside.jpg", &content(5000, 2));
            let trip = volume.offset_of(trip);
            assert!(photo.entries.iter().all(|&entry| entry >= trip + SECTOR));
            let mut image = volume.reformatted(FAT_CLUSTER).into_bytes();
            image[trip..][..SECTOR].fill(0);

            let found = deleted_files(&image, &[&photo, &beside]);

            assert_eq!(folder_of(&found, "photo.jpg"), Some("trip"), "{kind:?}");
        }
    }

    fn names_without_the_first_cluster_of_a_folder(
        name: &str,
        others: usize,
        is_deleted: bool,
    ) -> Vec<String> {
        let mut volume = FatVolume::fat32(256 * SECTOR, SECTOR);
        let folder = volume.folder(ROOT, "DCIM", 2);
        let mut files: Vec<_> = (0..others)
            .map(|_| volume.write(folder, "OTHER.TXT", &[1]))
            .collect();
        files.push(volume.write(folder, name, &[1]));
        if is_deleted {
            for file in &files {
                volume.delete(file);
            }
        }
        let first_cluster = volume.offset_of(folder);
        let mut image = volume.reformatted(SECTOR).into_bytes();
        image[first_cluster..][..SECTOR].fill(0);
        deleted_files(&image, &[])
            .into_iter()
            .map(|file| file.name.expect("a name"))
            .collect()
    }

    #[test]
    fn a_long_name_that_lost_its_end_gives_way_to_the_short_one() {
        const LINKS: usize = 2;
        const PARTS: usize = 3;
        const OTHERS_BEFORE_THE_END_OF_A_CLUSTER: usize = SECTOR / ENTRY_BYTES - LINKS;

        let long = "A long nnnnnnnnnnnnnnnnnnn.jpg";
        for parts_left in 0..=PARTS {
            let others = OTHERS_BEFORE_THE_END_OF_A_CLUSTER - (PARTS - parts_left);
            let (name, name_if_deleted) = if parts_left == PARTS {
                (long, long)
            } else {
                ("A_LONG~1.JPG", "__LONG~1.JPG")
            };
            let found = names_without_the_first_cluster_of_a_folder(long, others, false);
            assert_eq!(found, [name], "{parts_left} parts");
            let found = names_without_the_first_cluster_of_a_folder(long, others, true);
            assert_eq!(found, [name_if_deleted], "{parts_left} parts");
        }

        let long = "A long nnnnnnnnnnnnnnnnnnnnnnnnnnnn.jpg";
        let characters_of_a_part = 13;
        assert_eq!(long.len(), PARTS * characters_of_a_part);
        let others = OTHERS_BEFORE_THE_END_OF_A_CLUSTER;
        let found = names_without_the_first_cluster_of_a_folder(long, others, false);
        assert_eq!(found, [long]);
        let found = names_without_the_first_cluster_of_a_folder(long, others, true);
        assert_eq!(found, ["__LONG~1.JPG"], "it could go on");
    }

    #[test]
    fn a_folder_nothing_leads_to_is_believed_when_its_pictures_are_there() {
        let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, SECTOR);
        let folder = volume.folder(ROOT, "DCIM", 2);
        let other = volume.folder(ROOT, "one picture", 1);
        let photos = [(1, "1.jpg"), (2, "2.JPEG"), (3, "3.png"), (4, "4.jpg")];
        let photos = photos.map(|(mark, name)| volume.write(folder, name, &content(5000, mark)));
        let notes = [5, 6, 7].map(|mark| volume.write(folder, "notes.txt", &content(5000, mark)));
        let alone = volume.write(other, "alone.jpg", &content(5000, 8));
        let image = volume.reformatted(SECTOR).into_bytes();
        let in_the_folder: Vec<_> = photos
            .iter()
            .chain(&notes)
            .map(|file| (file, Confidence::FsMetadata))
            .collect();

        for (images, image_lens, is_believed) in [
            ("none", [0, 0, 0, 0, 0], false),
            ("one of the very length", [0, 0, 5000, 0, 0], true),
            ("most", [4000, 3000, 0, 2500, 0], true),
            ("half", [4000, 3000, 0, 0, 0], false),
            ("most, but short", [2000, 2000, 2000, 0, 0], false),
            ("the only one of a folder", [0, 0, 0, 0, 4000], false),
        ] {
            let pictures: Vec<_> = image_lens
                .into_iter()
                .zip(photos.iter().chain([&alone]))
                .filter(|(len, _)| *len > 0)
                .map(|(len, file)| Picture::beginning(len, file))
                .collect();

            let found = deleted_files_by_pictures(&image, &pictures);

            assert_eq!(found.len(), 8, "{images}");
            let is_any_placed = found.iter().any(|file| !file.extents.is_empty());
            assert_eq!(is_any_placed, is_believed, "{images}");
            let placed = if is_believed { &*in_the_folder } else { &[] };
            assert_placed(&found, placed);
        }
    }

    #[test]
    fn a_picture_whose_place_was_given_away_says_nothing_of_its_folder() {
        let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, SECTOR);
        let gap = volume.write(ROOT, "gap.txt", &content(5000, 0));
        let folder = volume.folder(ROOT, "DCIM", 2);
        volume.delete(&gap);
        let photos =
            [1, 2, 3, 4].map(|mark| volume.write(folder, "photo.jpg", &content(5000, mark)));
        let mut volume = volume.reformatted(SECTOR);
        let later = volume.write(ROOT, "later.mov", &content(4000, 5));
        let [given_away, others @ ..] = &photos;
        assert_eq!(later.plan.offset(), given_away.plan.offset());

        let most_of_what_can_be_there = [&others[0], &others[1]];
        let pictures = most_of_what_can_be_there.map(|file| Picture::beginning(4000, file));
        let found = deleted_files_by_pictures(&volume.into_bytes(), &pictures);

        let placed = others.each_ref().map(|file| (file, Confidence::FsMetadata));
        assert_placed(&found, &placed);
        assert_eq!(found.len(), photos.len());
    }

    #[test]
    fn entries_that_count_clusters_in_another_way_name_nothing() {
        let mut cases = HashSet::new();
        for clusters_before in [4, 5] {
            for (kind, mut volume) in volumes_of_each_kind(64) {
                let before = content(clusters_before * FAT_CLUSTER, 0);
                volume.write(ROOT, "before.txt", &before);
                let folder = volume.folder(ROOT, "DCIM", 1);
                let folder_at = volume.offset_of(folder) as u64;
                let files =
                    [1, 2].map(|mark| volume.write(folder, "photo.jpg", &content(9000, mark)));
                volume.write(ROOT, "after.mov", &content(30 * FAT_CLUSTER, 3));
                let image = volume.reformatted(2 * FAT_CLUSTER).into_bytes();

                let found = deleted_files(&image, &[]);

                assert_eq!(found.len(), files.len(), "{kind:?}");
                let volume = locate(&image).volume();
                let (clusters_at, cluster) = (volume.allocation_offset, volume.allocation_bytes);
                let begins_with_a_cluster = (folder_at - clusters_at).is_multiple_of(cluster);
                cases.insert((kind, begins_with_a_cluster));

                let first_cluster = found[0].source_object.expect("its first cluster");
                let at = clusters_at + (first_cluster - 2) * cluster;
                let at = usize::try_from(at).expect("a small volume");
                let bytes = &image[at..][..5000];
                let where_the_entry_leads_now = [Picture { at, bytes }];
                let found = deleted_files_by_pictures(&image, &where_the_entry_leads_now);
                assert_placed(&found, &[]);
            }
        }
        let of_each_kind_with_and_without_a_cluster_there = 6;
        assert_eq!(cases.len(), of_each_kind_with_and_without_a_cluster_there);
    }

    #[test]
    fn a_fat_folder_begins_where_a_cluster_does() {
        let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
        let folder = volume.folder(ROOT, "DCIM", 1);
        let notes = volume.write(folder, "notes.txt", &content(9000, 1));
        let folder = volume.offset_of(folder);
        let mut image = volume.reformatted(FAT_CLUSTER).into_bytes();
        let found = deleted_files(&image, &[]);
        assert_placed(&found, &[(&notes, Confidence::ContiguousCarve)]);

        image.copy_within(folder..folder + SECTOR, folder + SECTOR);
        image[folder..][..SECTOR].fill(0);

        let found = deleted_files(&image, &[]);
        assert_placed(&found, &[]);
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn a_folder_is_not_believed_for_the_one_before_it() {
        const LINKS: usize = 2;
        const ENTRIES_OF_A_CLUSTER: usize = SECTOR / ENTRY_BYTES;

        let mut volume = FatVolume::fat32(256 * SECTOR, SECTOR);
        let gap = volume.write(ROOT, "gap.txt", &[1]);
        volume.write(ROOT, "between.txt", &[1]);
        volume.delete(&gap);
        let first = volume.folder(ROOT, "first", 2);
        let second = volume.folder(ROOT, "second", 1);
        let others: Vec<_> = (0..2 * ENTRIES_OF_A_CLUSTER - LINKS)
            .map(|_| volume.write(first, "OTHER.TXT", &content(SECTOR, 1)))
            .collect();
        let notes = volume.write(second, "notes.txt", &content(SECTOR, 2));
        let last_cluster_of_the_first = volume.offset_of(second) - SECTOR;
        let last_entry = short_entry(others.last().expect("other files"));
        assert_eq!(last_entry, last_cluster_of_the_first + SECTOR - ENTRY_BYTES);

        let found = deleted_files(&volume.reformatted(SECTOR).into_bytes(), &[]);

        let in_the_first_cluster = &others[..ENTRIES_OF_A_CLUSTER - LINKS];
        let placed: Vec<_> = in_the_first_cluster
            .iter()
            .chain([&notes])
            .map(|file| (file, Confidence::ContiguousCarve))
            .collect();
        assert_placed(&found, &placed);
        assert_eq!(found.len(), others.len() + 1);
    }

    #[test]
    fn a_file_has_the_cluster_in_which_some_of_a_folder_is_left() {
        let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
        let gap = volume.write(ROOT, "gap.txt", &content(FAT_CLUSTER, 1));
        let older = volume.folder(ROOT, "older", 1);
        for _ in 0..30 {
            let other = volume.write(older, "OTHER.TXT", &[1]);
            volume.delete(&other);
        }
        volume.delete_folder(older);
        volume.delete(&gap);
        let older = volume.offset_of(older);
        let len = FAT_CLUSTER + 100;
        let photo = volume.write(ROOT, "photo.jpg", &content(len, 2));
        assert_eq!(photo.plan.parts, [(older - FAT_CLUSTER, len)]);
        volume.delete(&photo);
        let image = volume.into_bytes();
        let left_behind_the_photo = structures_in(&image[older..]).fat_folders;
        assert_ne!(left_behind_the_photo, []);

        let found = deleted_files(&image, &[&photo]);

        let found = find_by_name(&found, "photo.jpg").expect("the photograph");
        assert_eq!(found.extents, photo.plan.extents());
    }

    #[test]
    fn a_folder_of_the_other_family_lists_nothing() {
        let is_exfat = |kind: FsKind| kind == FsKind::ExFat;
        for (kind, mut volume) in volumes_of_each_kind(64) {
            volume.write(ROOT, "before.txt", &content(4 * FAT_CLUSTER, 0));
            let folder = volume.folder(ROOT, "DCIM", 1);
            volume.write(folder, "a photograph of 2023.jpg", &content(5000, 1));
            let older = volume.into_bytes();
            let other = volumes_of_each_kind(64)
                .into_iter()
                .find(|(other, _)| is_exfat(*other) != is_exfat(kind));
            let (_, later) = other.expect("one of the other family");
            let written = later.offset_of(ROOT) + FAT_CLUSTER;
            let image = [&later.into_bytes()[..written], &older[written..]].concat();
            assert!(!structures_in(&image).fat_folders.is_empty(), "{kind:?}");

            assert_eq!(deleted_files(&image, &[]), [], "{kind:?}");
        }
    }

    #[test]
    fn a_folder_inside_a_file_that_exists_lists_nothing() {
        for (kind, mut volume) in volumes_of_each_kind(64) {
            let folder = volume.folder(ROOT, "DCIM", 1);
            let photo = volume.write(folder, "photo.jpg", &content(5000, 1));
            let folder = volume.offset_of(folder);
            let mut with_the_photo_deleted = volume.clone();
            with_the_photo_deleted.delete(&photo);
            let folder = &with_the_photo_deleted.into_bytes()[folder..][..FAT_CLUSTER];
            let image_of_a_disk = volume.write(ROOT, "disk.img", folder);
            volume.delete(&photo);
            let photos_in = |volume: &FatVolume| {
                let found = deleted_files(&volume.clone().into_bytes(), &[]);
                extents_of_files_called(&found, "photo.jpg").len()
            };

            assert_eq!(photos_in(&volume), 1, "{kind:?}");
            volume.delete(&image_of_a_disk);
            assert_eq!(photos_in(&volume), 2, "{kind:?}");
        }
    }

    #[test]
    fn a_fat_folder_is_read_to_its_end() {
        const CLUSTERS: usize = 256;

        for (kind, mut volume) in volumes_of_each_kind(CLUSTERS) {
            let folder = volume.folder(ROOT, "photos", 3);
            for _ in 0..90 {
                volume.write(folder, "one that is still there.jpg", &[1]);
            }
            let last = volume.write(folder, "last.jpg", &content(100, 1));
            let in_the_third_cluster = volume.offset_of(folder) + 2 * FAT_CLUSTER;
            assert!(last.entries[0] > in_the_third_cluster);
            volume.delete(&last);
            let mut image = volume.into_bytes();
            if kind == FsKind::Fat32 {
                let entries = &mut image[FAT32_TABLE_AT..][..CLUSTERS * 4];
                let bits_that_mean_nothing = 0xF0;
                for entry in entries.as_chunks_mut::<4>().0 {
                    entry[3] |= bits_that_mean_nothing;
                }
            }

            let found = deleted_files(&image, &[]);

            assert_eq!(names_of(&found), [Some("last.jpg")], "{kind:?}");
        }
    }

    #[test]
    fn a_fat_folder_without_a_table_has_the_cluster_it_begins_in() {
        for (kind, mut volume) in volumes_of_each_kind(64) {
            let folder = volume.folder(ROOT, "photos", 1);
            let photo = volume.write(folder, "photo.jpg", &content(9000, 1));
            volume.delete(&photo);
            let tables = volume.tables();
            let mut image = volume.into_bytes();
            for table in tables {
                image[table].fill(0);
            }

            let found = deleted_files(&image, &[]);

            assert_placed(&found, &[(&photo, tier_in_one_piece(kind))]);
        }
    }

    #[test]
    fn a_fat_cluster_may_be_larger_than_anything_that_is_read_at_once() {
        const LARGE_CLUSTER: usize = 16 * 1024 * 1024;

        let volume = FatVolume::exfat(5 * LARGE_CLUSTER, LARGE_CLUSTER);
        let (image, photo) = with_a_deleted_photo(volume, 9000);

        let found = deleted_files(&image, &[&photo]);

        assert_placed(&found, &[(&photo, Confidence::FsMetadata)]);
    }

    #[test]
    fn an_exfat_set_that_does_not_add_up_is_no_file() {
        let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
        let files = [1, 2].map(|mark| {
            let name = format!("photo {mark}.jpg");
            volume.write(ROOT, &name, &content(9000, mark))
        });
        for file in &files {
            volume.delete(file);
        }
        let image = volume.into_bytes();
        assert_eq!(deleted_files(&image, &[]).len(), 2);

        let [damaged, next] = &files;
        let another_length = (damaged.entries[1] + EXFAT_LEN, 77);
        let count_that_reaches_the_next_file = (damaged.entries[0] + 1, 5);
        for (at, value) in [another_length, count_that_reaches_the_next_file] {
            let found = deleted_files(&with_bytes(&image, at, &[value]), &[]);
            assert_placed(&found, &[(next, Confidence::FsMetadata)]);
            assert_eq!(found.len(), 1);
        }
    }

    #[test]
    fn a_fat_size_cannot_claim_more_than_the_volume() {
        for (kind, volume) in volumes_of_each_kind(64) {
            let (mut image, photo) = with_a_deleted_photo(volume, 9000);
            if kind == FsKind::ExFat {
                let fields = [EXFAT_WRITTEN_LEN, EXFAT_LEN];
                set_exfat_lengths(&mut image, &photo, &fields, u64::MAX);
            } else {
                put(&mut image, short_entry(&photo) + 28, &[0xFF; 4]);
            }

            let found = deleted_files(&image, &[]);

            assert_eq!(found.len(), 1, "{kind:?}");
            assert!(!found[0].extents.is_empty(), "{kind:?}");
            let end = ByteOffset::new(image.len() as u64);
            for extent in &found[0].extents {
                assert!(extent.end().is_some_and(|at| at <= end), "{extent:?}");
            }
        }
    }

    #[test]
    fn a_fat_directory_chain_that_loops_terminates() {
        const ROOT_CLUSTER: usize = 2;
        const ENTRIES_OF_A_CLUSTER: usize = FAT_CLUSTER / ENTRY_BYTES;

        let mut volume = FatVolume::fat32(256 * FAT_CLUSTER, FAT_CLUSTER);
        let photo = volume.write(ROOT, "photo.jpg", &content(9000, 1));
        for _ in photo.entries.len()..ENTRIES_OF_A_CLUSTER {
            volume.write(ROOT, "KEPT.TXT", &[1]);
        }
        volume.delete(&photo);
        let root_leads_to_itself = u32::try_from(ROOT_CLUSTER).expect("a cluster number");
        let link_of_the_root = FAT32_TABLE_AT + ROOT_CLUSTER * 4;
        let image = with_bytes(
            &volume.into_bytes(),
            link_of_the_root,
            &root_leads_to_itself.to_le_bytes(),
        );

        let found = deleted_files(&image, &[]);

        assert_placed(&found, &[(&photo, Confidence::ContiguousCarve)]);
        assert_eq!(found.len(), 1, "the directory is read once");
    }

    #[test]
    fn a_sector_of_a_fat_folder_is_told_from_any_other() {
        for (kind, mut volume) in volumes_of_each_kind(64) {
            let folder = volume.folder(ROOT, "DCIM", 2);
            let mut last_entry = 0;
            for name in ["IMG_0042.JPG", "vacation.jpg", "Ação à beira-mar.jpeg"] {
                for _ in 0..12 {
                    let file = volume.write(folder, name, &[1]);
                    last_entry = short_entry(&file);
                    volume.delete(&file);
                }
            }
            let sectors_up_to = |folder: usize, last_entry: usize| {
                let used = last_entry + ENTRY_BYTES - folder;
                range(folder, used.next_multiple_of(SECTOR))
            };
            let (root, folder) = (volume.offset_of(ROOT), volume.offset_of(folder));
            let mut expected = vec![sectors_up_to(root, root), sectors_up_to(folder, last_entry)];
            let root_begins_with_a_file = kind != FsKind::ExFat;
            if !root_begins_with_a_file {
                expected.remove(0);
            }

            let found = structures_in(&volume.into_bytes()).fat_folders;

            assert_eq!(found, expected, "{kind:?}");
        }
    }

    #[test]
    fn nothing_else_is_taken_for_a_sector_of_a_fat_folder() {
        const VOLUME_BYTES: usize = 1 << 20;

        let file = FilePlan::new("kept.jpg", BTRFS_DATA_AT, 4096);
        let text = b"Dear all, the photographs of the trip are on the card.\r\n";
        let end_of_a_file_then_free_then_a_long_file = (0..128_u32).map(|cluster| match cluster {
            2 => 0x0FFF_FFFF,
            3..=26 => 0,
            _ => 0x0B01 + cluster,
        });
        let table = end_of_a_file_then_free_then_a_long_file.flat_map(u32::to_le_bytes);
        for (case, bytes) in [
            ("nothing", vec![0; 1 << 16]),
            ("never written", vec![0xFF; 1 << 16]),
            ("spaces", vec![b' '; 1 << 16]),
            ("one letter", vec![b'A'; 1 << 16]),
            ("text", text.repeat(1 << 10)),
            ("an allocation table", table.collect()),
            ("noise", Disk::noisy(1 << 20, 7).into_bytes()),
            ("a photograph", photo_jpeg(640, 480, 7)),
            ("NTFS", ntfs_volume(VOLUME_BYTES, &file)),
            ("ext4", ext4_volume(VOLUME_BYTES, &file)),
            ("btrfs", btrfs_volume(VOLUME_BYTES, &file)),
        ] {
            assert_eq!(structures_in(&bytes).fat_folders, [], "{case}");
        }
    }

    #[test]
    fn an_entry_that_no_file_can_have_is_none_of_a_folder() {
        type Impossible = (&'static str, usize, usize, u8);
        const IN_FAT: &[Impossible] = &[
            ("number of a part", 0, 0, 21),
            ("cluster of a part", 0, 26, 1),
            ("first character", 2, 0, b' '),
            ("further character", 2, 3, b'a'),
            ("attributes", 2, 11, 0x40),
            ("letter case", 2, 12, 1),
            ("sixty seconds", 2, 14, 30),
            ("24 hours", 2, 15, 24 << 3),
            ("sixty seconds", 2, 22, 30),
            ("day of zero", 2, 16, 0),
            ("day of zero", 2, 24, 0),
        ];
        const IN_EXFAT: &[Impossible] = &[
            ("one entry that follows", 0, 1, 1),
            ("too many entries that follow", 0, 1, 19),
            ("reserved", 0, 6, 1),
            ("reserved", 0, 31, 1),
            ("flags", 1, 1, 4),
            ("no name", 1, 3, 0),
            ("reserved", 1, 2, 1),
            ("reserved", 1, 7, 1),
            ("reserved", 1, 16, 1),
            ("flags of a name", 2, 1, 1),
            ("control character", 2, 2, 0x1F),
        ];

        for (kind, mut volume) in volumes_of_each_kind(64) {
            let folder = volume.folder(ROOT, "DCIM", 1);
            let entries = volume.write(folder, "a photograph.jpg", &[1]).entries;
            let folder = volume.offset_of(folder);
            let sector = &volume.into_bytes()[folder..][..SECTOR];
            let is_folder = |sector: &[u8]| !structures_in(sector).fat_folders.is_empty();
            assert!(is_folder(sector), "{kind:?}");

            let impossible = if kind == FsKind::ExFat {
                IN_EXFAT
            } else {
                IN_FAT
            };
            for &(what, entry, byte, value) in impossible {
                let sector = with_bytes(sector, entries[entry] - folder + byte, &[value]);
                assert!(!is_folder(&sector), "{kind:?}: {what}");
            }
        }
    }
}

mod apfs {
    use std::io::Cursor;
    use std::time::{Duration, UNIX_EPOCH};

    use argos_engine::finding::{ByteOffset, ByteRange, Confidence, Timestamps};
    use argos_engine::fixture::volumes::{
        APFS_BLOCK, APFS_CREATED, APFS_DATA_AT, APFS_VOLUME, APFS_WRITTEN, ApfsContainer,
        ApfsExtent, ApfsFile, BTRFS_DATA_AT, FilePlan, SECTOR, apfs_container,
        make_apfs_node_cyclic, update_apfs_checksum,
    };
    use argos_engine::fixture::{put, range, with_bytes};
    use argos_engine::fs::apfs::Apfs;
    use argos_engine::fs::{Files, FsKind, KnownFile, VolumeHeader};

    use super::{
        NOWHERE, START, UnreadableSector, assert_files, assert_lists_both,
        assert_recovers_the_planted_bytes, deleted_file_beside_them,
        file_in_a_folder_and_file_in_the_root, folder_of, names_of, structures_in, units_in_use,
    };

    pub const CONTAINER_BYTES: usize = 1 << 20;
    const FILE_BYTES: usize = 2 * APFS_BLOCK;
    const ANOTHER_VOLUME: u64 = APFS_VOLUME + 1;

    type Leaves<'a> = &'a [&'a [&'a ApfsFile]];

    fn files(image: &[u8]) -> Files {
        let found = structures_in(image);
        let header = found
            .headers
            .iter()
            .find(|header| header.kind == FsKind::Apfs);
        let mut src = Cursor::new(image);
        let container = header
            .and_then(|header| Apfs::locate(&mut src, header.at))
            .expect("an APFS container");
        container.recover_deleted(&mut src, &found.apfs_objects)
    }

    pub fn deleted_files(image: &[u8]) -> Vec<KnownFile> {
        files(image).deleted
    }

    fn container_for<const N: usize>(names: [&str; N]) -> (ApfsContainer, [ApfsFile; N]) {
        let mut container = ApfsContainer::new(CONTAINER_BYTES);
        let mut at = APFS_DATA_AT;
        let files = names.map(|name| {
            let file = container.add(&FilePlan::new(name, at, FILE_BYTES));
            at += FILE_BYTES;
            file
        });
        (container, files)
    }

    const fn place_of(index: usize) -> ByteRange {
        range(APFS_DATA_AT + index * FILE_BYTES, FILE_BYTES)
    }

    const fn block(index: usize) -> (usize, usize) {
        (APFS_DATA_AT + index * APFS_BLOCK, APFS_BLOCK)
    }

    fn write_versions(container: &mut ApfsContainer, versions: &[Leaves<'_>]) {
        for leaves in versions {
            container.write(APFS_VOLUME, leaves);
            container.commit();
        }
    }

    #[test]
    fn a_deleted_apfs_file_has_its_name_its_times_and_its_place() {
        let (first_block, _) = block(0);
        let in_one_piece = FilePlan::new("shot.jpg", first_block, 3 * APFS_BLOCK);
        let two_blocks = (first_block, 2 * APFS_BLOCK);
        let in_pieces_out_of_order =
            FilePlan::fragmented("holiday.jpg", &[block(4), two_blocks, block(8)]);
        let into_a_block = (first_block, APFS_BLOCK + 1234);
        let ending_inside_a_block =
            FilePlan::fragmented("praia de março.jpg", &[block(4), into_a_block]);
        for file in [in_one_piece, in_pieces_out_of_order, ending_inside_a_block] {
            let image = apfs_container(CONTAINER_BYTES, &file);

            let found = deleted_files(&image);

            let at = |nanoseconds| Some(UNIX_EPOCH + Duration::from_nanos(nanoseconds));
            let expected = KnownFile {
                name: Some(file.name.clone()),
                folder: Some("/".into()),
                timestamps: Timestamps {
                    created: at(APFS_CREATED),
                    modified: at(APFS_WRITTEN),
                    deleted: None,
                },
                size: file.content.len() as u64,
                extents: file.extents(),
                confidence: Confidence::FsMetadata,
                source_object: Some(16),
            };
            assert_eq!(found, [expected]);
            assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
        }
    }

    #[test]
    fn an_apfs_file_comes_back_without_what_its_inode_does_not_say() {
        const BEFORE_1970: u64 = u64::MAX;

        for (name, created) in [("", 0), ("cut\0off.jpg", BEFORE_1970)] {
            let (mut container, [mut file]) = container_for([name]);
            file.created = created;
            write_versions(&mut container, &[&[&[&file]], &[&[]]]);

            let found = deleted_files(&container.into_bytes());

            let [file] = found.as_slice() else {
                panic!("one file, not {found:?}")
            };
            assert_eq!(file.name, None);
            assert_eq!(file.timestamps.created, None);
            assert_eq!(file.extents, [place_of(0)]);
        }
    }

    #[test]
    fn an_apfs_block_that_does_not_read_costs_only_what_it_held() {
        let file = FilePlan::new("kept.jpg", BTRFS_DATA_AT, 4096);
        let image = apfs_container(CONTAINER_BYTES, &file);
        let objects = structures_in(&image).apfs_objects;
        let behind_the_checkpoints = objects.last().expect("the trees").start.get();
        let leaf_with_the_file = usize::try_from(behind_the_checkpoints).expect("within the image");
        let mut src = UnreadableSector::at(&image, leaf_with_the_file + APFS_BLOCK);
        let container = Apfs::locate(&mut src, START).expect("an APFS container");

        let found = container.recover_deleted(&mut src, &objects).deleted;

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].extents, file.extents());
    }

    #[test]
    fn an_apfs_volume_names_the_files_it_has_and_says_where_they_lie() {
        let files_there = file_in_a_folder_and_file_in_the_root();
        let mut container = ApfsContainer::new(CONTAINER_BYTES);
        let photos = container.folder("Photos");
        let mut year = container.folder("2008");
        year.parent = photos.number;
        let [mut first, second] = files_there.each_ref().map(|file| container.add(file));
        let gone = container.add(&deleted_file_beside_them());
        first.parent = year.number;
        let folders = [&photos, &year];
        let before: Leaves<'_> = &[&folders, &[&first, &second, &gone]];
        let after: Leaves<'_> = &[&folders, &[&first, &second]];
        write_versions(&mut container, &[before, after]);
        let image = container.into_bytes();

        let found = files(&image);

        assert_eq!(found.deleted.len(), 1);
        assert_lists_both(found.existing, &image, &files_there, "APFS");
    }

    #[test]
    fn a_deleted_apfs_file_is_found_however_deep_the_trees_are() {
        let (mut container, mut files) = container_for(["kept.jpg"; 12]);
        files[5].name = "gone.jpg".to_owned();
        let files: Vec<&ApfsFile> = files.iter().collect();
        let a_leaf_for_each: Vec<&[&ApfsFile]> = files.chunks(1).collect();
        let without_the_sixth = [&a_leaf_for_each[..5], &a_leaf_for_each[6..]].concat();
        write_versions(&mut container, &[&a_leaf_for_each, &without_the_sixth]);
        let map = container.object_map_offsets(APFS_VOLUME);
        assert!(map.len() > 4, "the map must have more than two levels");

        let found = deleted_files(&container.into_bytes());

        let expected = ("gone.jpg", place_of(5), Confidence::FsMetadata);
        assert_files(&found, &[expected], "the sixth of twelve");
    }

    #[test]
    fn an_apfs_file_is_as_the_last_leaf_with_all_of_it_describes_it() {
        let (mut container, [file, other]) = container_for(["IMG_0042.JPG", "other.jpg"]);
        let half = APFS_BLOCK as u64;
        let mut half_written = file.clone();
        (half_written.size, half_written.allocated) = (half, half);
        half_written.extents[0].len = half;
        let renamed = ApfsFile {
            name: "beach.jpg".to_owned(),
            ..file
        };
        let versions: [Leaves<'_>; 2] = [&[&[&half_written, &other]], &[&[&renamed, &other]]];
        write_versions(&mut container, &versions);

        let without_a_name = ApfsFile {
            links: 0,
            ..renamed
        };
        let mut without_its_first_half = without_a_name.clone();
        let extent = &mut without_its_first_half.extents[0];
        (extent.at, extent.len, extent.block) = (half, half, extent.block + 1);
        let steps_of_its_deletion: [(&str, &[&ApfsFile]); 3] = [
            ("without a name", &[&without_a_name, &other]),
            ("without its first half", &[&without_its_first_half, &other]),
            ("gone", &[&other]),
        ];
        let expected = ("beach.jpg", place_of(0), Confidence::FsMetadata);
        for (step, files) in steps_of_its_deletion {
            write_versions(&mut container, &[&[files]]);
            let found = deleted_files(&container.clone().into_bytes());
            assert_files(&found, &[expected], step);
        }
    }

    #[test]
    fn an_apfs_file_that_grew_is_as_the_last_leaf_with_all_of_it_describes_it() {
        let plan = FilePlan::fragmented("before.jpg", &[block(0), block(2)]);
        for is_in_two_leaves in [false, true] {
            let mut container = ApfsContainer::new(CONTAINER_BYTES);
            let file = container.add(&plan);
            let other = container.add(&FilePlan::fragmented("other.jpg", &[block(4)]));
            let grown_into_a_leaf_that_is_gone = ApfsFile {
                name: "after.jpg".to_owned(),
                size: file.size + 1,
                allocated: file.allocated + APFS_BLOCK as u64,
                ..file.clone()
            };
            let (first, rest) = file.split(1);
            let before: Leaves<'_> = if is_in_two_leaves {
                &[&[&first], &[&rest, &other]]
            } else {
                &[&[&file, &other]]
            };
            let after: Leaves<'_> = &[&[&grown_into_a_leaf_that_is_gone, &other]];
            write_versions(&mut container, &[before, after, &[&[&other]]]);
            let image = container.into_bytes();

            let found = deleted_files(&image);

            assert_eq!(names_of(&found), [Some("before.jpg")]);
            assert_recovers_the_planted_bytes(&image, &plan, &found[0].extents);
        }
    }

    #[test]
    fn an_apfs_file_is_as_the_last_leaf_that_says_where_any_of_it_lies() {
        let mut container = ApfsContainer::new(CONTAINER_BYTES);
        let file = container.add(&FilePlan::fragmented("before.jpg", &[block(0), block(2)]));
        let other = container.add(&FilePlan::fragmented("other.jpg", &[block(4)]));
        let (with_its_first_extent, _) = file.split(1);
        let (mut without_extents, _) = file.split(0);
        without_extents.name = "after.jpg".to_owned();
        let versions: [Leaves<'_>; 3] = [
            &[&[&with_its_first_extent, &other]],
            &[&[&without_extents, &other]],
            &[&[&other]],
        ];
        write_versions(&mut container, &versions);

        let found = deleted_files(&container.into_bytes());

        let first_extent = range(APFS_DATA_AT, APFS_BLOCK);
        let expected = ("before.jpg", first_extent, Confidence::FsMetadata);
        assert_files(&found, &[expected], "the later one says nothing of it");
    }

    #[test]
    fn an_apfs_file_can_go_on_in_the_next_leaf() {
        let mut container = ApfsContainer::new(CONTAINER_BYTES);
        let gone = FilePlan::fragmented("gone.jpg", &[block(3), block(0)]);
        let kept = FilePlan::fragmented("kept.jpg", &[block(11), block(8)]);
        let parts = [&gone, &kept].map(|plan| container.add(plan).split(1));
        let [(gone_first, gone_rest), (first, rest)] = &parts;
        let before: Leaves<'_> = &[&[gone_first], &[gone_rest, first], &[rest]];
        write_versions(&mut container, &[before, &[&[first], &[rest]]]);
        let image = container.into_bytes();

        let found = deleted_files(&image);

        assert_eq!(names_of(&found), [Some("gone.jpg")]);
        assert_recovers_the_planted_bytes(&image, &gone, &found[0].extents);
    }

    #[test]
    fn the_leaves_of_an_apfs_file_are_those_of_one_version() {
        let place = |index| {
            let (at, len) = block(index);
            range(at, len)
        };
        let mut container = ApfsContainer::new(CONTAINER_BYTES);
        let plan = FilePlan::fragmented("old.jpg", &[block(4), block(0)]);
        let (old, old_rest) = container.add(&plan).split(1);
        let other = container.add(&FilePlan::fragmented("other.jpg", &[block(8)]));
        let new = ApfsFile {
            name: "new.jpg".to_owned(),
            ..old.clone()
        };
        let mut rest_written_elsewhere = old_rest.clone();
        rest_written_elsewhere.extents[0].block += 2;
        let versions = [[&old, &old_rest], [&new, &rest_written_elsewhere]];
        let [old_leaves, new_leaves] = versions.map(|[first, rest]| {
            write_versions(&mut container, &[&[&[first], &[rest, &other]]]);
            container.leaf_offsets(APFS_VOLUME)
        });
        write_versions(&mut container, &[&[&[&other]]]);
        let image = container.into_bytes();

        for (lost, name, places) in [
            (vec![], "new.jpg", vec![place(4), place(2)]),
            (vec![new_leaves[0]], "old.jpg", vec![place(4), place(0)]),
            (vec![new_leaves[1]], "new.jpg", vec![place(4), place(0)]),
            (
                vec![new_leaves[1], old_leaves[1]],
                "new.jpg",
                vec![place(4)],
            ),
        ] {
            let mut image = image.clone();
            for at in lost {
                image[at..][..APFS_BLOCK].fill(0);
            }
            let found = deleted_files(&image);
            assert_eq!(names_of(&found), [Some(name)]);
            assert_eq!(found[0].extents, places);
        }
    }

    #[test]
    fn an_apfs_file_does_not_go_on_in_another_volume() {
        let mut container = ApfsContainer::new(CONTAINER_BYTES);
        let long = FilePlan::fragmented("long.jpg", &[block(0), block(2), block(4)]);
        let short = FilePlan::fragmented("short.jpg", &[block(6), block(8)]);
        let long = container.add(&long);
        let short_with_the_same_number = ApfsFile {
            number: long.number,
            stream: long.stream,
            created: long.created + 1,
            ..container.add(&short)
        };
        let volumes = [
            (APFS_VOLUME, long),
            (ANOTHER_VOLUME, short_with_the_same_number),
        ];
        for (volume, file) in &volumes {
            let (first, rest) = file.split(1);
            container.write(*volume, &[&[&first], &[&rest]]);
        }
        container.commit();
        let rest_of_the_long_file = container.leaf_offsets(APFS_VOLUME)[1];
        for (volume, _) in &volumes {
            container.write(*volume, &[&[]]);
        }
        container.commit();
        let mut image = container.into_bytes();
        image[rest_of_the_long_file..][..APFS_BLOCK].fill(0);

        let found = deleted_files(&image);

        assert_eq!(names_of(&found), [Some("long.jpg"), Some("short.jpg")]);
        let extents: Vec<_> = found.iter().map(|file| file.extents.len()).collect();
        assert_eq!(extents, [1, 2]);
    }

    fn container_with_a_file_deleted_from_its_folder() -> (ApfsContainer, ApfsFile) {
        let (mut container, [mut gone]) = container_for(["gone.jpg"]);
        let photos = container.folder("Photos");
        let mut year = container.folder("2008");
        (year.parent, gone.parent) = (photos.number, year.number);
        let renamed = ApfsFile {
            name: "Photos of us".to_owned(),
            ..photos.clone()
        };
        let before: Leaves<'_> = &[&[&gone, &photos, &year]];
        write_versions(&mut container, &[before, &[&[&renamed, &year]]]);
        (container, year)
    }

    #[test]
    fn a_deleted_apfs_file_is_in_the_folders_as_they_were_last() {
        let (mut container, _) = container_with_a_file_deleted_from_its_folder();
        let folder = Some("/Photos of us/2008");
        let found = deleted_files(&container.clone().into_bytes());
        assert_eq!(folder_of(&found, "gone.jpg"), folder, "they are there");

        write_versions(&mut container, &[&[&[]]]);
        let found = deleted_files(&container.into_bytes());
        assert_eq!(folder_of(&found, "gone.jpg"), folder, "they are gone too");
    }

    #[test]
    fn an_apfs_folder_is_not_named_when_two_volumes_have_one_of_its_number() {
        let (mut container, year) = container_with_a_file_deleted_from_its_folder();
        write_versions(&mut container, &[&[&[]]]);
        let of_the_other_volume = ApfsFile {
            created: year.created + 1,
            ..year
        };
        container.write(ANOTHER_VOLUME, &[&[&of_the_other_volume]]);
        container.commit();

        let found = deleted_files(&container.into_bytes());

        assert_eq!(folder_of(&found, "gone.jpg"), None);
    }

    #[test]
    fn a_copy_of_an_apfs_file_has_the_extents_of_the_original() {
        let (container, [original]) = container_for(["original.jpg"]);
        let copy_without_extents_of_its_own = ApfsFile {
            number: original.number + 1,
            name: "copy.jpg".to_owned(),
            extents: Vec::new(),
            ..original.clone()
        };
        let copy_that_is_left_alone = ApfsFile {
            extents: original.extents.clone(),
            ..copy_without_extents_of_its_own.clone()
        };
        let before: Leaves<'_> = &[&[&original, &copy_without_extents_of_its_own]];
        let names = ["original.jpg", "copy.jpg"];
        let both = names.map(|name| (name, place_of(0), Confidence::FsMetadata));
        let cases: [(&[&ApfsFile], _); 3] = [
            (&[&original], &both[1..]),
            (&[&copy_that_is_left_alone], &both[..1]),
            (&[], &both[..]),
        ];
        for (left, gone) in cases {
            let mut container = container.clone();
            write_versions(&mut container, &[before, &[left]]);

            let files = files(&container.into_bytes());

            assert_files(&files.deleted, gone, &format!("{} deleted", gone.len()));
            let is_in_use = files.in_use.overlaps(place_of(0));
            assert_eq!(is_in_use, !left.is_empty(), "the other one has them");
        }
    }

    #[test]
    fn an_apfs_file_ends_before_what_the_medium_does_not_have() {
        type Change = fn(&mut ApfsExtent);

        let extents_whose_bytes_are_not_there: [(&str, Change); 5] = [
            ("a hole", |extent| extent.block = 0),
            ("encrypted", |extent| extent.flags = 1),
            ("encrypted with a key", |extent| extent.key = 5),
            ("not written", |extent| extent.flags = 2),
            ("outside the container", |extent| extent.block = 1 << 40),
        ];
        let plan = FilePlan::fragmented("shot.jpg", &[block(4), (APFS_DATA_AT, FILE_BYTES)]);
        for (what, change) in extents_whose_bytes_are_not_there {
            for (index, place) in [(0, NOWHERE), (1, plan.extents()[0])] {
                let mut container = ApfsContainer::new(CONTAINER_BYTES);
                let mut file = container.add(&plan);
                change(&mut file.extents[index]);
                write_versions(&mut container, &[&[&[&file]], &[&[]]]);

                let found = deleted_files(&container.into_bytes());

                let expected = ("shot.jpg", place, Confidence::FsMetadata);
                assert_files(&found, &[expected], &format!("{what} at {index}"));
            }
        }
    }

    #[test]
    fn a_former_apfs_leaf_is_read_long_after_its_checkpoint() {
        const CHECKPOINTS_IN_THE_RING: usize = 4;

        let (mut container, [file]) = container_for(["gone.jpg"]);
        write_versions(&mut container, &[&[&[&file]]]);
        container.write(APFS_VOLUME, &[&[]]);
        for later in 1..6 {
            container.commit();
            let tier = if later < CHECKPOINTS_IN_THE_RING {
                Confidence::FsMetadata
            } else {
                Confidence::JournalResidue
            };
            let found = deleted_files(&container.clone().into_bytes());
            let expected = ("gone.jpg", place_of(0), tier);
            assert_files(&found, &[expected], &format!("{later} checkpoints later"));
        }
    }

    #[test]
    fn an_apfs_file_that_exists_is_not_deleted() {
        let (container, [one, gone, two]) = container_for(["1.jpg", "gone.jpg", "2.jpg"]);
        let renamed = ApfsFile {
            name: "renamed.jpg".to_owned(),
            ..one.clone()
        };
        let in_one: Leaves<'_> = &[&[&one, &gone, &two]];
        let in_three: Leaves<'_> = &[&[&one], &[&gone], &[&two]];
        let cases: [(&str, Leaves<'_>, Leaves<'_>); 4] = [
            ("in one leaf", in_one, &[&[&one, &two]]),
            ("renamed", in_one, &[&[&renamed, &two]]),
            ("in more leaves", in_one, &[&[&one], &[&two]]),
            ("in fewer leaves", in_three, &[&[&one, &two]]),
        ];
        let expected = ("gone.jpg", place_of(1), Confidence::FsMetadata);
        for (case, before, after) in cases {
            for has_snapshot in [false, true] {
                let mut container = container.clone();
                container.write(APFS_VOLUME, before);
                if has_snapshot {
                    container.snapshot(APFS_VOLUME);
                }
                container.commit();
                write_versions(&mut container, &[after]);

                let found = deleted_files(&container.into_bytes());

                let case = format!("{case}, with a snapshot: {has_snapshot}");
                assert_files(&found, &[expected], &case);
            }
        }
    }

    #[test]
    fn an_apfs_file_that_only_a_snapshot_has_is_deleted() {
        let (mut container, [kept, gone]) = container_for(["kept.jpg", "gone.jpg"]);
        container.write(APFS_VOLUME, &[&[&kept], &[&gone]]);
        container.snapshot(APFS_VOLUME);
        container.commit();
        container.write(APFS_VOLUME, &[&[&kept]]);
        for _ in 0..5 {
            container.commit();
        }

        let files = files(&container.into_bytes());

        let expected = ("gone.jpg", place_of(1), Confidence::FsMetadata);
        assert_files(&files.deleted, &[expected], "in a snapshot");
        let [is_kept_in_use, is_gone_in_use] =
            [0, 1].map(|index| files.in_use.overlaps(place_of(index)));
        assert!(is_kept_in_use);
        assert!(!is_gone_in_use, "only the same file has it in use");
    }

    #[test]
    fn an_apfs_file_that_is_only_open_is_deleted() {
        let (mut container, [mut open, kept]) = container_for(["open.jpg", "kept.jpg"]);
        open.links = 0;
        write_versions(&mut container, &[&[&[&open, &kept]]]);

        let found = files(&container.into_bytes());

        let open = ("open.jpg", place_of(0), Confidence::FsMetadata);
        assert_files(&found.deleted, &[open], "it has no name");
        let kept = ("kept.jpg", place_of(1), Confidence::FsMetadata);
        assert_files(&found.existing, &[kept], "the other one has");
    }

    #[test]
    fn an_apfs_object_counts_where_and_when_it_was_written() {
        const LEAF_TWO_MAPS_THEIR_NODES_AND_THE_VOLUME: usize = 6;
        const NUMBER: usize = 8;
        const TRANSACTION: usize = 16;

        let (mut container, [file]) = container_for(["kept.jpg"]);
        write_versions(&mut container, &[&[&[&file]]]);
        let objects =
            container.object_offsets()[..LEAF_TWO_MAPS_THEIR_NODES_AND_THE_VOLUME].to_vec();
        let image = container.into_bytes();
        assert_files(&deleted_files(&image), &[], "it exists");

        let that_nothing_leads_to = ("kept.jpg", place_of(0), Confidence::JournalResidue);
        for at in objects {
            for stated in [NUMBER, TRANSACTION] {
                let mut image = image.clone();
                image[at + stated] += 1;
                update_apfs_checksum(&mut image, at);
                let case = format!("byte {stated} of the object at {at}");
                assert_files(&deleted_files(&image), &[that_nothing_leads_to], &case);
            }
        }
    }

    #[test]
    fn the_files_under_an_apfs_node_that_does_not_read_come_back() {
        let (mut container, [first, second]) = container_for(["1.jpg", "2.jpg"]);
        write_versions(&mut container, &[&[&[&first], &[&second]]]);
        let root = container.object_offsets()[2];
        let mut image = container.into_bytes();
        assert_files(&deleted_files(&image), &[], "both are there");

        image[root + APFS_BLOCK - 1] ^= 0xFF;

        let expected = [("1.jpg", 0), ("2.jpg", 1)]
            .map(|(name, index)| (name, place_of(index), Confidence::FsMetadata));
        assert_files(&deleted_files(&image), &expected, "nothing leads to them");
    }

    #[test]
    fn the_files_of_an_apfs_volume_are_deleted_with_it() {
        let (mut container, [trip, other]) = container_for(["trip.jpg", "other.jpg"]);
        let other_with_the_same_number = ApfsFile {
            number: trip.number,
            stream: trip.stream,
            created: trip.created + 1,
            ..other
        };
        container.write(APFS_VOLUME, &[&[&other_with_the_same_number]]);
        container.write(ANOTHER_VOLUME, &[&[&trip]]);
        container.commit();
        let found = deleted_files(&container.clone().into_bytes());
        assert_files(&found, &[], "both are there");

        let mut with_an_empty_volume = container.clone();
        with_an_empty_volume.write(ANOTHER_VOLUME, &[&[]]);
        let mut without_the_volume = container;
        without_the_volume.remove(ANOTHER_VOLUME);
        let expected = ("trip.jpg", place_of(0), Confidence::FsMetadata);
        for (mut container, case) in [
            (with_an_empty_volume, "its volume is there"),
            (without_the_volume, "its volume is gone"),
        ] {
            container.commit();
            let found = deleted_files(&container.into_bytes());
            assert_files(&found, &[expected], case);
        }
    }

    #[test]
    fn the_files_of_an_apfs_container_are_deleted_by_a_format() {
        let (mut container, [gone, kept]) = container_for(["gone.jpg", "kept.jpg"]);
        write_versions(&mut container, &[&[&[&gone, &kept]], &[&[&kept]]]);
        let mut container = container.reformatted();
        let plan = FilePlan::new("new.jpg", APFS_DATA_AT + 2 * FILE_BYTES, FILE_BYTES);
        let new = ApfsFile {
            created: gone.created + 1,
            ..container.add(&plan)
        };
        assert_eq!(new.number, gone.number, "it counts from the beginning");
        write_versions(&mut container, &[&[&[&new]]]);

        let found = deleted_files(&container.into_bytes());

        let expected = [("gone.jpg", 0), ("kept.jpg", 1)]
            .map(|(name, index)| (name, place_of(index), Confidence::JournalResidue));
        assert_files(&found, &expected, "after a format");
    }

    fn moved_by(place: ByteRange, bytes: usize) -> ByteRange {
        let start = ByteOffset::new(place.start.get() + bytes as u64);
        ByteRange::new(start, place.len)
    }

    #[test]
    fn an_apfs_container_in_another_is_told_from_it() {
        const KIND_OF_A_TREE: usize = 28;
        const OBJECT_MAP: u8 = 0xB;

        let (mut inner, [file]) = container_for(["inner.jpg"]);
        write_versions(&mut inner, &[&[&[&file]], &[&[]]]);
        let objects = inner.object_offsets().to_vec();
        let inner = inner.into_bytes();
        let mut without_maps = inner.clone();
        for at in objects {
            if without_maps[at + KIND_OF_A_TREE] == OBJECT_MAP {
                without_maps[at..][..APFS_BLOCK].fill(0);
            }
        }

        for (content, is_in_a_file) in [(&inner, false), (&inner, true), (&without_maps, true)] {
            let mut outer = ApfsContainer::new(2 * CONTAINER_BYTES);
            let plan = FilePlan::new("disk.img", CONTAINER_BYTES, inner.len());
            let disk = ApfsFile {
                created: file.created + 1,
                ..outer.add(&plan.with_content(content.clone()))
            };
            let files: &[&ApfsFile] = if is_in_a_file { &[&disk] } else { &[] };
            write_versions(&mut outer, &[&[files]]);
            let found = deleted_files(&outer.into_bytes());
            assert_files(&found, &[], "the outer one");
        }

        let image = [vec![0; CONTAINER_BYTES], inner].concat();
        let place = moved_by(place_of(0), CONTAINER_BYTES);
        let expected = ("inner.jpg", place, Confidence::FsMetadata);
        assert_files(&deleted_files(&image), &[expected], "the inner one");
    }

    #[test]
    fn what_an_apfs_container_has_in_use_are_its_objects_and_its_extents() {
        let names = ["gone.jpg", "kept.jpg", "open.jpg"];
        let (mut container, [gone, kept, mut open]) = container_for(names);
        open.links = 0;
        let files_before: &[&ApfsFile] = &[&gone, &kept, &open];
        write_versions(&mut container, &[&[files_before], &[&files_before[1..]]]);
        let superblocks = container.superblock_offsets();
        let objects = container
            .object_offsets()
            .iter()
            .copied()
            .filter(|at| !superblocks.contains(at));
        let kept_at = APFS_DATA_AT + FILE_BYTES;
        let mut expected: Vec<usize> = objects
            .chain([kept_at, kept_at + APFS_BLOCK])
            .map(|at| at / APFS_BLOCK)
            .collect();
        expected.sort_unstable();
        let image = container.into_bytes();

        let files = files(&image);

        assert_eq!(units_in_use(&files, APFS_BLOCK, &image), expected);
    }

    #[test]
    fn an_apfs_container_is_found_by_any_of_its_superblocks() {
        const CONTAINER_AT: usize = 63 * SECTOR;

        let (mut container, [file]) = container_for(["shot.jpg"]);
        let with_the_file: Leaves<'_> = &[&[&file]];
        let empty: Leaves<'_> = &[&[]];
        let more_than_the_ring_has_room_for = [with_the_file, empty, empty, empty, empty];
        write_versions(&mut container, &more_than_the_ring_has_room_for);
        let superblocks = container.superblock_offsets();
        let mut image = [vec![0; CONTAINER_AT], container.into_bytes()].concat();
        let objects = structures_in(&image).apfs_objects;
        let assert_found_by = |image: &[u8], superblock: usize| {
            let mut src = Cursor::new(image);
            let anchor = ByteOffset::new((CONTAINER_AT + superblock) as u64);
            let container = Apfs::locate(&mut src, anchor).expect("an APFS container");
            let volume = container.volume();
            let expected = range(CONTAINER_AT, CONTAINER_BYTES);
            assert_eq!(volume.range, expected, "{anchor:?}");
            assert_eq!(volume.allocation_bytes, APFS_BLOCK as u64);
            let found = container.recover_deleted(&mut src, &objects).deleted;
            let place = moved_by(place_of(0), CONTAINER_AT);
            assert_eq!(found[0].extents, [place], "{anchor:?}");
        };

        let copy_in_the_first_block = 0;
        assert_found_by(&image, copy_in_the_first_block);
        for &superblock in &superblocks {
            assert_found_by(&image, superblock);
        }
        image[CONTAINER_AT..][..APFS_BLOCK].fill(0);
        for &superblock in &superblocks {
            assert_found_by(&image, superblock);
            image[CONTAINER_AT + superblock..][..APFS_BLOCK / 2].fill(0);
        }
    }

    const LEFT_AT: usize = (32 << 20) + 63 * SECTOR;
    const LEFT_FILES: [&str; 6] = ["1.jpg", "2.jpg", "3.jpg", "4.jpg", "5.jpg", "6.jpg"];

    fn container_without_superblocks() -> Vec<u8> {
        let (mut container, files) = container_for(LEFT_FILES);
        let a_leaf_for_each = files.each_ref().map(|file| [file]);
        let leaves: Vec<_> = a_leaf_for_each.iter().map(<[_; 1]>::as_slice).collect();
        write_versions(&mut container, &[&leaves]);
        let superblocks = container.superblock_offsets();
        let mut container = container.into_bytes();
        let copy_in_the_first_block = 0;
        for at in superblocks.into_iter().chain([copy_in_the_first_block]) {
            container[at..][..APFS_BLOCK].fill(0);
        }
        container
    }

    fn container_left_in(image: &[u8], others: ByteRange) -> Option<(ByteRange, Vec<KnownFile>)> {
        let objects = structures_in(image).apfs_objects;
        let mut src = Cursor::new(image);
        let others = [others].into_iter().collect();
        let container = Apfs::from_objects(&mut src, &objects, &others)?;
        let found = container.recover_deleted(&mut src, &objects).deleted;
        Some((container.volume().range, found))
    }

    fn left_files() -> [(&'static str, ByteRange, Confidence); 6] {
        let mut index = 0;
        LEFT_FILES.map(|name| {
            let place = moved_by(place_of(index), LEFT_AT);
            index += 1;
            (name, place, Confidence::JournalResidue)
        })
    }

    #[test]
    fn an_apfs_container_without_a_superblock_begins_where_its_objects_say() {
        let image = [vec![0; LEFT_AT], container_without_superblocks()].concat();

        let (range, found) = container_left_in(&image, NOWHERE).expect("a container");

        assert_eq!(range.start.get(), LEFT_AT as u64);
        assert!(range.end_saturating().get() >= image.len() as u64);
        assert_files(&found, &left_files(), "without a superblock");
    }

    #[test]
    fn an_apfs_container_without_a_superblock_ends_where_another_begins() {
        let image = [vec![0; LEFT_AT], container_without_superblocks()].concat();
        let next_at = LEFT_AT + APFS_DATA_AT + FILE_BYTES;
        let next = range(next_at, image.len() - next_at);

        let (left, found) = container_left_in(&image, next).expect("a container");

        assert_eq!(left, range(LEFT_AT, next_at - LEFT_AT));
        let mut expected = left_files();
        for (_, place, _) in &mut expected[1..] {
            *place = NOWHERE;
        }
        assert_files(&found, &expected, "in front of another");

        let same_container_made_smaller = range(LEFT_AT, APFS_BLOCK);
        assert!(container_left_in(&image, same_container_made_smaller).is_none());
    }

    #[test]
    fn an_apfs_container_without_a_superblock_begins_in_one_place_only() {
        let container = container_without_superblocks();
        let first = [vec![0; LEFT_AT], container.clone()].concat();
        let both = [first.clone(), container].concat();

        assert!(container_left_in(&both, NOWHERE).is_none());
        let place_of_the_second = range(first.len(), both.len() - first.len());
        let (range, _) = container_left_in(&both, place_of_the_second).expect("the first");
        assert_eq!(range.start.get(), LEFT_AT as u64);
    }

    #[test]
    fn an_apfs_container_is_read_as_its_last_whole_checkpoint_has_it() {
        const OBJECTS_OF_A_CHECKPOINT: usize = 2;
        const TWO_MAPS_THEIR_NODES_AND_THE_VOLUME: usize = 5;

        let (mut container, [old, new]) = container_for(["old.jpg", "new.jpg"]);
        write_versions(&mut container, &[&[&[&old]], &[&[&new]]]);
        let first_superblock = container.superblock_offsets()[0];
        let objects = container.object_offsets().to_vec();
        let image = container.into_bytes();

        let mut first_block_is_old = image.clone();
        first_block_is_old.copy_within(first_superblock..first_superblock + APFS_BLOCK, 0);
        let expected = ("old.jpg", place_of(0), Confidence::FsMetadata);
        let found = deleted_files(&first_block_is_old);
        assert_files(&found, &[expected], "the first block is old");

        let in_a_leaf_that_nothing_leads_to = ("new.jpg", place_of(1), Confidence::JournalResidue);
        let checkpoint = objects.len() - OBJECTS_OF_A_CHECKPOINT;
        let lead_to_the_files = checkpoint - TWO_MAPS_THEIR_NODES_AND_THE_VOLUME..checkpoint;
        for at in &objects[lead_to_the_files] {
            let mut image = image.clone();
            image[at + APFS_BLOCK - 1] ^= 0xFF;
            let found = deleted_files(&image);
            let case = format!("without {at}");
            assert_files(&found, &[in_a_leaf_that_nothing_leads_to], &case);
        }
    }

    #[test]
    fn the_checksum_of_apfs_is_the_one_that_macos_writes() {
        let object_map_from_the_tests_of_dfvfs = [
            (0, 0xFFFD_116F),
            (4, 0x4002_EDD3),
            (8, 0x55),
            (16, 2),
            (24, 0x4000_000B),
            (40, 0x4000_0002),
            (44, 0x4000_0002),
            (48, 0x56),
        ];
        let reaper_from_the_tests_of_dfvfs = [
            (0, 0x7FB3_0311_u32),
            (4, 0x004C_E949),
            (8, 0x401),
            (16, 1),
            (24, 0x8000_0011),
            (32, 1),
            (64, 1),
            (108, 0xF90),
        ];
        for words in [
            object_map_from_the_tests_of_dfvfs,
            reaper_from_the_tests_of_dfvfs,
        ] {
            let mut object = vec![0; APFS_BLOCK];
            for (at, word) in words {
                put(&mut object, at, &word.to_le_bytes());
            }
            let whole = range(0, APFS_BLOCK);
            assert_eq!(structures_in(&object).apfs_objects, [whole]);
            for at in [0, 7, 8, APFS_BLOCK - 1] {
                object[at] ^= 1;
                assert_eq!(structures_in(&object).apfs_objects, [], "{at}");
                object[at] ^= 1;
            }
        }
    }

    fn container_with_a_former_leaf() -> (Vec<u8>, Vec<usize>) {
        let (mut container, [file]) = container_for(["shot.jpg"]);
        write_versions(&mut container, &[&[&[&file]], &[&[]]]);
        let objects_from_the_former_leaf_on = container.object_offsets().to_vec();
        (container.into_bytes(), objects_from_the_former_leaf_on)
    }

    #[test]
    fn an_apfs_object_that_is_damaged_says_nothing() {
        let (mut image, objects) = container_with_a_former_leaf();
        assert_eq!(deleted_files(&image).len(), 1);

        image[objects[0] + APFS_BLOCK - 1] ^= 0xFF;

        assert_files(&deleted_files(&image), &[], "a flipped byte");
    }

    #[test]
    fn an_apfs_node_that_leads_to_itself_has_an_end() {
        let (image, objects) = container_with_a_former_leaf();
        for at in objects {
            let mut image = image.clone();
            make_apfs_node_cyclic(&mut image, at);
            assert!(deleted_files(&image).len() <= 1, "{at}");
        }
    }

    #[test]
    fn an_apfs_node_has_no_more_records_than_fit() {
        let (image, objects) = container_with_a_former_leaf();
        let four_billion_records = u32::MAX.to_le_bytes();
        let mut image = with_bytes(&image, objects[0] + 36, &four_billion_records);
        update_apfs_checksum(&mut image, objects[0]);

        let expected = ("shot.jpg", place_of(0), Confidence::FsMetadata);
        assert_files(&deleted_files(&image), &[expected], "4 billion records");
    }

    #[test]
    fn an_apfs_superblock_that_does_not_add_up_locates_no_container() {
        let (image, _) = container_with_a_former_leaf();
        for keep in [0, 64, 1000, APFS_BLOCK - 1] {
            let container = Apfs::locate(&mut Cursor::new(&image[..keep]), START);
            assert_eq!(container, None, "cut at {keep}");
        }

        let blocks_of_8_kib = (36, 8192_u32);
        let no_block_in_the_ring = (104, 0);
        let ring_in_pieces = (104, 0x8000_0008);
        for (at, value) in [blocks_of_8_kib, no_block_in_the_ring, ring_in_pieces] {
            let mut image = with_bytes(&image, at, &value.to_le_bytes());
            update_apfs_checksum(&mut image, 0);
            let container = Apfs::locate(&mut Cursor::new(&image), START);
            assert_eq!(container, None, "{value:#x} at {at}");
            let headers = structures_in(&image).headers;
            assert!(
                headers
                    .iter()
                    .all(|header: &VolumeHeader| header.at != START)
            );
        }
    }
}

mod btrfs {
    use std::collections::HashSet;
    use std::io::Cursor;
    use std::iter;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use argos_engine::finding::{ByteOffset, ByteRange, Confidence, Timestamps};
    use argos_engine::fixture::volumes::{
        BTRFS_CHUNK_TREE_AT, BTRFS_CREATED, BTRFS_DATA, BTRFS_DATA_AT, BTRFS_DUP, BTRFS_FORMATTED,
        BTRFS_FS_TREE, BTRFS_METADATA_AT, BTRFS_NODE, BTRFS_RAID0, BTRFS_RAID1, BTRFS_SECTOR,
        BTRFS_SUPERBLOCK_AT, BTRFS_SYSTEM, BTRFS_WRITTEN, BtrfsExtent, BtrfsFile, BtrfsVolume,
        FilePlan, SECTOR, btrfs_volume, make_btrfs_node_cyclic, update_btrfs_checksum,
    };
    use argos_engine::fixture::{bytes_in, put, range};
    use argos_engine::fs::btrfs::{Btrfs, TreeBlock};
    use argos_engine::fs::{Files, FsKind, KnownFile, Origin, Volume};
    use crc32c::crc32c;

    use super::{
        NOWHERE, UnreadableSector, assert_files, assert_lists_both,
        assert_recovers_the_planted_bytes, deleted_file_beside_them,
        file_in_a_folder_and_file_in_the_root, folder_of, names_of, structures_in, units_in_use,
    };

    pub const ANCHOR: ByteOffset = ByteOffset::new(BTRFS_SUPERBLOCK_AT as u64);
    pub const VOLUME_BYTES: usize = 1 << 20;
    const FILE_BYTES: usize = 2 * BTRFS_SECTOR;
    const SUBVOLUME: u64 = 256;
    const SNAPSHOT: u64 = 257;

    const FSID: usize = 32;
    const ADDRESS: usize = 48;
    const ITEM_COUNT: usize = 96;
    const ITEMS: usize = 101;

    type Leaves<'a> = &'a [&'a [&'a BtrfsFile]];

    fn files_among(image: &[u8], blocks: &[TreeBlock]) -> Files {
        let mut src = Cursor::new(image);
        let volume = Btrfs::locate(&mut src, ANCHOR, blocks).expect("a btrfs volume");
        volume.recover_deleted(&mut src, blocks)
    }

    fn files(image: &[u8]) -> Files {
        let files = files_among(image, &structures_in(image).btrfs_blocks);
        let by_its_own_trees = files_among(image, &[]);
        assert_eq!(files.deleted, by_its_own_trees.deleted);
        assert_eq!(files.existing, by_its_own_trees.existing);
        assert_eq!(files.in_use, by_its_own_trees.in_use);
        files
    }

    pub fn deleted_files(image: &[u8]) -> Vec<KnownFile> {
        files(image).deleted
    }

    fn volumes_without_superblocks(
        image: &[u8],
        partitions: &[ByteOffset],
    ) -> Vec<(Volume, Files)> {
        let blocks = structures_in(image).btrfs_blocks;
        let mut src = Cursor::new(image);
        let volumes = Btrfs::from_blocks(&mut src, &blocks, &[], partitions);
        volumes
            .into_iter()
            .map(|found| {
                let files = found.recover_deleted(&mut src, &blocks);
                (found.volume(), files)
            })
            .collect()
    }

    fn wipe_superblock(image: &mut [u8]) {
        image[BTRFS_SUPERBLOCK_AT..][..BTRFS_SECTOR].fill(0);
    }

    fn volume_for<const N: usize>(names: [&str; N]) -> (BtrfsVolume, [BtrfsFile; N]) {
        let mut volume = BtrfsVolume::new(VOLUME_BYTES);
        let files = add_files(&mut volume, names);
        (volume, files)
    }

    fn add_files<const N: usize>(volume: &mut BtrfsVolume, names: [&str; N]) -> [BtrfsFile; N] {
        let mut at = BTRFS_DATA_AT;
        names.map(|name| {
            let file = volume.add(&FilePlan::new(name, at, FILE_BYTES));
            at += FILE_BYTES;
            file
        })
    }

    const fn place_of(index: usize) -> ByteRange {
        range(BTRFS_DATA_AT + index * FILE_BYTES, FILE_BYTES)
    }

    const fn sector(index: usize) -> (usize, usize) {
        (BTRFS_DATA_AT + index * BTRFS_SECTOR, BTRFS_SECTOR)
    }

    fn write_versions(volume: &mut BtrfsVolume, versions: &[Leaves<'_>]) {
        for leaves in versions {
            volume.write(BTRFS_FS_TREE, leaves);
            volume.commit();
        }
    }

    fn time(seconds: u64) -> Option<SystemTime> {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
    }

    #[test]
    fn a_deleted_btrfs_file_has_its_name_its_times_and_its_place() {
        let (first_sector, _) = sector(0);
        let in_one_piece = FilePlan::new("shot.jpg", first_sector, 3 * BTRFS_SECTOR);
        let two_sectors = (first_sector, 2 * BTRFS_SECTOR);
        let in_pieces_out_of_order =
            FilePlan::fragmented("holiday.jpg", &[sector(4), two_sectors, sector(8)]);
        let into_a_sector = (first_sector, BTRFS_SECTOR + 1234);
        let ending_inside_a_sector =
            FilePlan::fragmented("praia de março.jpg", &[sector(4), into_a_sector]);
        for file in [in_one_piece, in_pieces_out_of_order, ending_inside_a_sector] {
            let image = btrfs_volume(VOLUME_BYTES, &file);

            let found = deleted_files(&image);

            let expected = KnownFile {
                name: Some(file.name.clone()),
                folder: Some("/".into()),
                timestamps: Timestamps {
                    created: time(BTRFS_CREATED),
                    modified: time(BTRFS_WRITTEN),
                    deleted: None,
                },
                size: file.content.len() as u64,
                extents: file.extents(),
                confidence: Confidence::FsMetadata,
                source_object: Some(257),
            };
            assert_eq!(found, [expected]);
            assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
        }
    }

    #[test]
    fn a_btrfs_block_that_does_not_read_costs_only_what_it_held() {
        let file = FilePlan::new("kept.jpg", BTRFS_DATA_AT, 4096);
        let image = btrfs_volume(VOLUME_BYTES, &file);
        let behind_the_leaf_with_the_file = BTRFS_METADATA_AT + BTRFS_NODE;
        let mut src = UnreadableSector::at(&image, behind_the_leaf_with_the_file);
        let volume = Btrfs::locate(&mut src, ANCHOR, &[]).expect("a btrfs volume");

        let found = volume.recover_deleted(&mut src, &[]).deleted;

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].extents, file.extents());
    }

    #[test]
    fn a_btrfs_volume_says_when_it_was_formatted() {
        let (mut volume, [file]) = volume_for(["shot.jpg"]);
        let more_than_a_leaf_of_the_tree_of_roots_tells_of = 256..267;
        let trees = more_than_a_leaf_of_the_tree_of_roots_tells_of;
        for tree in iter::once(BTRFS_FS_TREE).chain(trees) {
            volume.write(tree, &[&[&file]]);
        }
        volume.commit();
        volume.commit();
        let blocks = volume.tree_block_offsets();
        let last_tree_of_roots = *blocks.last().expect("a tree of roots");
        let mut image = volume.into_bytes();
        let formatted = |image: &[u8]| {
            let volume = Btrfs::locate(&mut Cursor::new(image), ANCHOR, &[]);
            volume.expect("a btrfs volume").volume().formatted
        };

        assert_eq!(formatted(&image), time(BTRFS_FORMATTED));
        image[last_tree_of_roots..][..BTRFS_NODE].fill(0);
        assert_eq!(formatted(&image), time(BTRFS_FORMATTED), "by an older one");
        image[BTRFS_METADATA_AT..BTRFS_DATA_AT].fill(0);
        assert_eq!(formatted(&image), None, "no tree of roots is left");
    }

    #[test]
    fn a_btrfs_volume_names_the_files_it_has_and_says_where_they_lie() {
        let files_there = file_in_a_folder_and_file_in_the_root();
        let mut volume = BtrfsVolume::new(VOLUME_BYTES);
        let photos = volume.folder("Photos");
        let mut year = volume.folder("2008");
        year.parent = photos.number;
        let [mut first, second] = files_there.each_ref().map(|file| volume.add(file));
        let gone = volume.add(&deleted_file_beside_them());
        first.parent = year.number;
        let folders = [&photos, &year];
        let before: Leaves<'_> = &[&folders, &[&first, &second, &gone]];
        let after: Leaves<'_> = &[&folders, &[&first, &second]];
        write_versions(&mut volume, &[before, after]);
        let image = volume.into_bytes();

        let found = files(&image);

        assert_eq!(found.deleted.len(), 1);
        assert_lists_both(found.existing, &image, &files_there, "btrfs");
    }

    #[test]
    fn a_btrfs_file_has_its_part_of_an_extent() {
        let (mut volume, [mut file]) = volume_for(["shot.jpg"]);
        let half = BTRFS_SECTOR as u64;
        (file.extents[0].skip, file.extents[0].len) = (half, half);
        file.size = half;
        write_versions(&mut volume, &[&[&[&file]], &[&[]]]);

        let found = deleted_files(&volume.into_bytes());

        let second_half = range(BTRFS_DATA_AT + BTRFS_SECTOR, BTRFS_SECTOR);
        let expected = ("shot.jpg", second_half, Confidence::FsMetadata);
        assert_files(&found, &[expected], "the second half");
    }

    #[test]
    fn the_content_of_a_small_btrfs_file_is_in_its_leaf() {
        let mut volume = BtrfsVolume::new(VOLUME_BYTES);
        let content = FilePlan::new("", 0, 700).content;
        let file = volume.add_inline("icon.png", &content);
        volume.write(BTRFS_FS_TREE, &[&[&file]]);
        let leaf = volume.leaf_offsets(BTRFS_FS_TREE)[0];
        volume.commit();
        write_versions(&mut volume, &[&[&[]]]);
        let image = volume.into_bytes();

        let files = files(&image);

        let [file] = files.deleted.as_slice() else {
            panic!("one file, not {:?}", files.deleted)
        };
        assert_eq!(bytes_in(&image, &file.extents), content);
        let place = file.extents[0].start.get();
        assert!((leaf as u64..(leaf + BTRFS_NODE) as u64).contains(&place));
        assert!(!files.in_use.contains(place), "no other file can have it");
    }

    #[test]
    fn a_btrfs_file_ends_before_what_the_medium_does_not_have() {
        type Change = fn(&mut BtrfsExtent);

        let part_of_a_hole_that_was_split: Change = |extent| {
            (extent.address, extent.skip) = (0, extent.address);
        };
        let extents_whose_bytes_are_not_there: [(&str, Change); 4] = [
            ("compressed", |extent| extent.compression = 1),
            ("encrypted", |extent| extent.encryption = 1),
            ("a hole", part_of_a_hole_that_was_split),
            ("not written", |extent| extent.is_unwritten = true),
        ];
        let plan = FilePlan::fragmented("shot.jpg", &[sector(4), (BTRFS_DATA_AT, FILE_BYTES)]);
        for (what, change) in extents_whose_bytes_are_not_there {
            for (index, place) in [(0, NOWHERE), (1, plan.extents()[0])] {
                let mut volume = BtrfsVolume::new(VOLUME_BYTES);
                let with_bytes_that_it_has_no_more = volume.add(&plan);
                let mut file = with_bytes_that_it_has_no_more.clone();
                change(&mut file.extents[index]);
                let versions: [Leaves<'_>; 3] =
                    [&[&[&with_bytes_that_it_has_no_more]], &[&[&file]], &[&[]]];
                write_versions(&mut volume, &versions);

                let found = deleted_files(&volume.into_bytes());

                let expected = ("shot.jpg", place, Confidence::FsMetadata);
                assert_files(&found, &[expected], &format!("{what} at {index}"));
            }
        }
    }

    #[test]
    fn a_btrfs_file_has_a_place_when_all_of_it_is_on_this_device() {
        for (profile, place) in [(BTRFS_RAID1, place_of(0)), (BTRFS_RAID0, NOWHERE)] {
            let mut volume = BtrfsVolume::with_profiles(VOLUME_BYTES, 0, profile);
            let [file] = add_files(&mut volume, ["shot.jpg"]);
            write_versions(&mut volume, &[&[&[&file]], &[&[]]]);

            let found = deleted_files(&volume.into_bytes());

            let expected = ("shot.jpg", place, Confidence::FsMetadata);
            assert_files(&found, &[expected], &format!("{profile:#x}"));
        }
    }

    #[test]
    fn a_btrfs_file_is_as_its_last_leaf_describes_it() {
        let (mut volume, [file, other]) = volume_for(["IMG_0042.JPG", "other.jpg"]);
        let half = FILE_BYTES as u64 / 2;
        let mut half_written = file.clone();
        (half_written.size, half_written.extents[0].len) = (half, half);
        let renamed = BtrfsFile {
            name: "beach.jpg".to_owned(),
            ..half_written.clone()
        };
        let versions: [Leaves<'_>; 2] = [&[&[&half_written, &other]], &[&[&renamed, &other]]];
        write_versions(&mut volume, &versions);

        let written_to_without_a_name = BtrfsFile { links: 0, ..file };
        let emptied = BtrfsFile {
            size: 0,
            extents: Vec::new(),
            ..written_to_without_a_name.clone()
        };
        let steps_of_its_deletion: [(&str, &[&BtrfsFile]); 3] = [
            ("without a name", &[&written_to_without_a_name, &other]),
            ("emptied", &[&emptied, &other]),
            ("gone", &[&other]),
        ];
        let expected = ("beach.jpg", place_of(0), Confidence::FsMetadata);
        let other = ("other.jpg", place_of(1), Confidence::FsMetadata);
        for (step, leaf) in steps_of_its_deletion {
            write_versions(&mut volume, &[&[leaf]]);
            let found = files(&volume.clone().into_bytes());
            assert_files(&found.deleted, &[expected], step);
            assert_files(&found.existing, &[other], step);
        }
    }

    #[test]
    fn a_btrfs_file_without_content_is_neither_there_nor_deleted() {
        let (mut volume, files_with_content) = volume_for(["gone.jpg", "kept.jpg"]);
        let [gone, kept] = files_with_content.map(|file| BtrfsFile {
            size: 0,
            extents: Vec::new(),
            ..file
        });
        write_versions(&mut volume, &[&[&[&gone, &kept]], &[&[&kept]]]);

        let found = files(&volume.into_bytes());

        assert_eq!(found.deleted, []);
        assert_eq!(found.existing, []);
    }

    #[test]
    fn a_btrfs_file_can_go_on_in_the_next_leaf() {
        let mut volume = BtrfsVolume::new(VOLUME_BYTES);
        let gone = FilePlan::fragmented("gone.jpg", &[sector(3), sector(0)]);
        let kept = FilePlan::fragmented("kept.jpg", &[sector(11), sector(8)]);
        let parts = [&gone, &kept].map(|plan| volume.add(plan).split(1));
        let [(gone_first, gone_rest), (first, rest)] = &parts;
        let before: Leaves<'_> = &[&[gone_first], &[gone_rest, first], &[rest]];
        let after: Leaves<'_> = &[&[first], &[rest]];
        volume.write(SUBVOLUME, before);
        volume.snapshot(SNAPSHOT, SUBVOLUME);
        volume.write(BTRFS_FS_TREE, before);
        volume.commit();
        volume.write(BTRFS_FS_TREE, after);
        volume.write(SNAPSHOT, after);
        volume.remove(SUBVOLUME);
        volume.commit();
        let image = volume.into_bytes();

        let found = deleted_files(&image);

        let once_for_each_tree_that_had_it = [Some("gone.jpg"); 2];
        assert_eq!(names_of(&found), once_for_each_tree_that_had_it);
        for file in found {
            assert_recovers_the_planted_bytes(&image, &gone, &file.extents);
        }
    }

    #[test]
    fn a_former_btrfs_leaf_is_read_long_after_its_generation() {
        const GENERATIONS_IN_THE_SUPERBLOCK: usize = 4;

        let (mut volume, [file]) = volume_for(["gone.jpg"]);
        write_versions(&mut volume, &[&[&[&file]]]);
        volume.write(BTRFS_FS_TREE, &[&[]]);
        for later in 1..6 {
            volume.commit();
            let tier = if later < GENERATIONS_IN_THE_SUPERBLOCK {
                Confidence::FsMetadata
            } else {
                Confidence::JournalResidue
            };
            let found = deleted_files(&volume.clone().into_bytes());
            let expected = ("gone.jpg", place_of(0), tier);
            assert_files(&found, &[expected], &format!("{later} generations later"));
        }
    }

    #[test]
    fn a_btrfs_file_that_exists_is_not_deleted_whatever_became_of_a_snapshot() {
        const SNAPSHOT_OF_THE_SUBVOLUME: u64 = 257;

        let names = ["1.jpg", "gone.jpg", "2.jpg", "3.jpg", "4.jpg"];
        let (volume, [one, gone, two, three, four]) = volume_for(names);
        let in_one_leaf: [Leaves<'_>; 2] = [
            &[&[&one, &gone, &two, &three, &four]],
            &[&[&one, &two, &three, &four]],
        ];
        let in_several_leaves: [Leaves<'_>; 2] = [
            &[&[&one, &gone], &[&two], &[&three], &[&four]],
            &[&[&one], &[&two], &[&three], &[&four]],
        ];
        let deleted_from_any_tree = |volume: BtrfsVolume| -> HashSet<_> {
            deleted_files(&volume.into_bytes())
                .into_iter()
                .map(|file| (file.name, file.extents))
                .collect()
        };
        let expected = HashSet::from([(Some("gone.jpg".to_owned()), vec![place_of(1)])]);
        for (leaves, [before, after]) in [
            ("in one leaf", in_one_leaf),
            ("in several leaves", in_several_leaves),
        ] {
            let mut with_a_snapshot_made_and_deleted = volume.clone();
            let made_and_deleted = &mut with_a_snapshot_made_and_deleted;
            write_versions(made_and_deleted, &[before]);
            made_and_deleted.snapshot(SUBVOLUME, BTRFS_FS_TREE);
            made_and_deleted.commit();
            made_and_deleted.write(BTRFS_FS_TREE, after);
            made_and_deleted.remove(SUBVOLUME);
            made_and_deleted.commit();
            let found = deleted_from_any_tree(with_a_snapshot_made_and_deleted);
            assert_eq!(found, expected, "{leaves}, made and deleted again");

            let mut with_a_snapshot_in_its_place = volume.clone();
            let in_its_place = &mut with_a_snapshot_in_its_place;
            in_its_place.write(BTRFS_FS_TREE, &[&[]]);
            in_its_place.write(SUBVOLUME, before);
            in_its_place.commit();
            in_its_place.snapshot(SNAPSHOT_OF_THE_SUBVOLUME, SUBVOLUME);
            in_its_place.commit();
            in_its_place.remove(SUBVOLUME);
            in_its_place.commit();
            let found = deleted_files(&in_its_place.clone().into_bytes());
            assert_files(&found, &[], &format!("{leaves}, in its place"));
            in_its_place.write(SNAPSHOT_OF_THE_SUBVOLUME, after);
            in_its_place.commit();
            let found = deleted_from_any_tree(with_a_snapshot_in_its_place);
            assert_eq!(found, expected, "{leaves}, in its place");
        }
    }

    #[test]
    fn a_btrfs_file_that_only_a_snapshot_has_is_deleted() {
        let (mut volume, [kept, gone]) = volume_for(["kept.jpg", "gone.jpg"]);
        volume.write(BTRFS_FS_TREE, &[&[&kept], &[&gone]]);
        volume.snapshot(256, BTRFS_FS_TREE);
        volume.commit();
        volume.write(BTRFS_FS_TREE, &[&[&kept]]);
        for _ in 0..5 {
            volume.commit();
        }

        let files = files(&volume.into_bytes());

        let in_a_tree_of_today = ("gone.jpg", place_of(1), Confidence::FsMetadata);
        assert_files(&files.deleted, &[in_a_tree_of_today], "in a snapshot");
        let [is_kept_in_use, is_gone_in_use] =
            [0, 1].map(|index| files.in_use.overlaps(place_of(index)));
        assert!(is_kept_in_use);
        assert!(!is_gone_in_use, "only the same file has it in use");
    }

    #[test]
    fn the_files_of_a_btrfs_subvolume_are_deleted_with_it() {
        let (mut volume, [file, other]) = volume_for(["trip.jpg", "kept.jpg"]);
        volume.write(BTRFS_FS_TREE, &[&[&other]]);
        volume.write(SUBVOLUME, &[&[&file]]);
        volume.commit();
        let expected = ("trip.jpg", place_of(0), Confidence::FsMetadata);

        volume.drop_references(SUBVOLUME);
        volume.commit();
        let found = deleted_files(&volume.clone().into_bytes());
        assert_files(&found, &[expected], "it has no name any more");

        volume.remove(SUBVOLUME);
        volume.commit();
        let found = deleted_files(&volume.into_bytes());
        assert_files(&found, &[expected], "it is taken apart");
    }

    #[test]
    fn a_deleted_btrfs_file_is_in_the_folders_as_they_were_last() {
        let named = |file: &BtrfsFile, name: &str| BtrfsFile {
            name: name.to_owned(),
            ..file.clone()
        };
        let (mut volume, [mut gone]) = volume_for(["gone.jpg"]);
        let photos = volume.folder("Photos");
        let mut year = volume.folder("2008");
        (year.parent, gone.parent) = (photos.number, year.number);
        let music_with_the_number_of_the_year = named(&year, "Music");
        let song = named(&gone, "song.jpg");
        volume.write(BTRFS_FS_TREE, &[&[&gone, &photos, &year]]);
        let folder_above_it_unknown = &music_with_the_number_of_the_year;
        volume.write(SUBVOLUME, &[&[&song, folder_above_it_unknown]]);
        volume.commit();
        assert_eq!(deleted_files(&volume.clone().into_bytes()), []);

        let renamed = named(&photos, "Photos of us");
        let name_that_begins_a_leaf = BtrfsFile {
            is_continuation: true,
            ..named(&photos, "Photos of 2008")
        };
        let steps: [(&str, Leaves<'_>, &str); 3] = [
            (
                "the folders are there",
                &[&[&renamed, &year]],
                "/Photos of us/2008",
            ),
            (
                "the name begins a leaf",
                &[&[], &[&name_that_begins_a_leaf, &year]],
                "/Photos of 2008/2008",
            ),
            ("all are gone", &[&[]], "/Photos of 2008/2008"),
        ];
        for (step, leaves, expected) in steps {
            volume.write(BTRFS_FS_TREE, leaves);
            volume.write(SUBVOLUME, &[&[folder_above_it_unknown]]);
            volume.commit();
            let found = deleted_files(&volume.clone().into_bytes());
            assert_eq!(folder_of(&found, "gone.jpg"), Some(expected), "{step}");
            assert_eq!(folder_of(&found, "song.jpg"), Some("Music"), "{step}");
        }
    }

    #[test]
    fn what_a_btrfs_volume_has_in_use_are_its_trees_and_its_extents() {
        let (mut volume, [gone, kept]) = volume_for(["gone.jpg", "kept.jpg"]);
        write_versions(&mut volume, &[&[&[&gone, &kept]], &[&[&kept]]]);
        let mut with_half_the_place_given_away = volume.clone();
        let first_half = FilePlan::fragmented("now.jpg", &[sector(0)]);
        let now = with_half_the_place_given_away.add(&first_half);
        write_versions(&mut with_half_the_place_given_away, &[&[&[&kept, &now]]]);

        let sectors = |from: usize, len: usize| from / BTRFS_SECTOR..(from + len) / BTRFS_SECTOR;
        let place_of_the_kept = sectors(BTRFS_DATA_AT + FILE_BYTES, FILE_BYTES);
        let given_away = sectors(BTRFS_DATA_AT, BTRFS_SECTOR);
        let nothing = 0..0;
        for (volume, given_away) in [
            (volume, nothing),
            (with_half_the_place_given_away, given_away),
        ] {
            let mut expected: Vec<usize> = volume
                .tree_block_offsets()
                .iter()
                .flat_map(|&at| sectors(at, BTRFS_NODE))
                .chain(place_of_the_kept.clone())
                .chain(given_away)
                .collect();
            expected.sort_unstable();
            let image = volume.into_bytes();

            let files = files(&image);

            assert_eq!(units_in_use(&files, BTRFS_SECTOR, &image), expected);
            let with_what_it_lost_since = [place_of(0)];
            assert_eq!(files.deleted[0].extents, with_what_it_lost_since);
        }
    }

    const ANOTHER_CHUNK_AT: usize = BTRFS_DATA_AT + 32 * BTRFS_SECTOR;

    fn volume_with_a_chunk_given_up() -> (BtrfsVolume, BtrfsFile) {
        let (mut volume, [gone]) = volume_for(["gone.jpg"]);
        write_versions(&mut volume, &[&[&[&gone]], &[&[]]]);
        volume.remove_chunk(BTRFS_DATA_AT);
        volume.commit();
        (volume, gone)
    }

    fn write_later_file_at_the_addresses_of(
        gone: &BtrfsFile,
        volume: &mut BtrfsVolume,
    ) -> ByteRange {
        volume.add_chunk(BTRFS_DATA, ANOTHER_CHUNK_AT, 32 * BTRFS_SECTOR);
        let plan = FilePlan::new("later.jpg", ANOTHER_CHUNK_AT, FILE_BYTES);
        let later = volume.add(&plan);
        assert_eq!(later.extents[0].address, gone.extents[0].address);
        write_versions(volume, &[&[&[&later]]]);
        plan.extents()[0]
    }

    #[test]
    fn a_btrfs_file_is_where_its_chunk_was() {
        let (mut volume, gone) = volume_with_a_chunk_given_up();
        let expected = ("gone.jpg", place_of(0), Confidence::FsMetadata);
        let found = deleted_files(&volume.clone().into_bytes());
        assert_files(&found, &[expected], "the chunk was given up");

        let place_of_the_later = write_later_file_at_the_addresses_of(&gone, &mut volume);
        let found = files(&volume.clone().into_bytes());
        assert_files(&found.deleted, &[expected], "the addresses are used again");
        assert!(!found.in_use.overlaps(place_of(0)));
        assert!(found.in_use.overlaps(place_of_the_later));

        let one_more_chunk_to_write_the_chunk_tree_again = ANOTHER_CHUNK_AT + 32 * BTRFS_SECTOR;
        let at = one_more_chunk_to_write_the_chunk_tree_again;
        volume.add_chunk(BTRFS_DATA, at, BTRFS_SECTOR);
        write_versions(&mut volume, &[&[&[]]]);
        let found = deleted_files(&volume.into_bytes());
        let expected = [
            ("gone.jpg", place_of(0), Confidence::JournalResidue),
            ("later.jpg", place_of_the_later, Confidence::FsMetadata),
        ];
        assert_files(&found, &expected, "both are deleted");
    }

    #[test]
    fn a_btrfs_file_is_found_after_its_trees_were_moved() {
        let mut volume = BtrfsVolume::new(2 * VOLUME_BYTES);
        let [gone, kept] = add_files(&mut volume, ["gone.jpg", "kept.jpg"]);
        write_versions(&mut volume, &[&[&[&gone, &kept]], &[&[&kept]]]);
        volume.relocate_trees(3 * VOLUME_BYTES / 2, VOLUME_BYTES / 2);
        for generations in 1..6 {
            volume.commit();
            let tier = if generations <= 2 {
                Confidence::FsMetadata
            } else {
                Confidence::JournalResidue
            };
            let found = deleted_files(&volume.clone().into_bytes());
            let expected = ("gone.jpg", place_of(0), tier);
            assert_files(&found, &[expected], &format!("{generations} generations"));
        }

        volume.add_chunk(BTRFS_SYSTEM, VOLUME_BYTES, 8 * BTRFS_NODE);
        volume.commit();
        volume.remove_chunk(BTRFS_CHUNK_TREE_AT);
        volume.commit();
        let found = deleted_files(&volume.into_bytes());
        let by_a_former_leaf = ("gone.jpg", place_of(0), Confidence::JournalResidue);
        assert_files(&found, &[by_a_former_leaf], "the chunk tree is moved");
    }

    #[test]
    fn a_btrfs_block_is_read_from_its_other_copy() {
        let mut volume = BtrfsVolume::with_profiles(VOLUME_BYTES, BTRFS_DUP, 0);
        let [gone, kept] = add_files(&mut volume, ["gone.jpg", "kept.jpg"]);
        write_versions(&mut volume, &[&[&[&gone, &kept]], &[&[&kept]]]);
        let image = volume.into_bytes();
        let half = (BTRFS_DATA_AT - BTRFS_METADATA_AT) / 2;
        for lost in [0, half] {
            let mut image = image.clone();
            image[BTRFS_METADATA_AT + lost..][..half].fill(0);

            let found = deleted_files(&image);

            let expected = ("gone.jpg", place_of(0), Confidence::FsMetadata);
            assert_files(&found, &[expected], &format!("lost from {lost}"));
        }
    }

    #[test]
    fn a_btrfs_address_that_was_written_again_is_not_followed() {
        let (mut volume, [gone, first, second]) = volume_for(["gone.jpg", "a.jpg", "b.jpg"]);
        volume.write(BTRFS_FS_TREE, &[&[&gone]]);
        volume.write(SUBVOLUME, &[&[&first]]);
        let leaf_an_earlier_generation_leads_to = volume.leaf_offsets(BTRFS_FS_TREE)[0];
        volume.commit();
        write_versions(&mut volume, &[&[&[]]]);
        volume.place_next_block_at(leaf_an_earlier_generation_leads_to);
        volume.write(SUBVOLUME, &[&[&first, &second]]);
        volume.commit();

        let found = deleted_files(&volume.into_bytes());

        assert_files(&found, &[], "the files in it now are of another tree");
    }

    #[test]
    fn a_btrfs_volume_keeps_its_blocks_when_it_gets_another_identity() {
        let (mut volume, [gone, kept]) = volume_for(["gone.jpg", "kept.jpg"]);
        write_versions(&mut volume, &[&[&[&gone, &kept]], &[&[&kept]]]);
        volume.change_fsid();

        let found = deleted_files(&volume.into_bytes());

        let expected = ("gone.jpg", place_of(0), Confidence::FsMetadata);
        assert_files(&found, &[expected], "another identity");
    }

    #[test]
    fn the_checksum_of_btrfs_is_crc_32c() {
        let counting: [u8; 32] = std::array::from_fn(|at| u8::try_from(at).expect("small"));
        let check_value = (&b"123456789"[..], 0xE306_9283);
        let vectors_of_rfc_3720: [(&[u8], u32); 3] = [
            (&[0; 32], 0x8A91_36AA),
            (&[0xFF; 32], 0x62A8_AB43),
            (&counting, 0x46DD_794E),
        ];
        for (bytes, checksum) in iter::once(check_value).chain(vectors_of_rfc_3720) {
            assert_eq!(crc32c(bytes), checksum, "{bytes:02X?}");
        }
    }

    fn volume_with_a_former_leaf() -> (Vec<u8>, usize) {
        let (mut volume, [file]) = volume_for(["shot.jpg"]);
        volume.write(BTRFS_FS_TREE, &[&[&file]]);
        let leaf = volume.leaf_offsets(BTRFS_FS_TREE)[0];
        volume.commit();
        write_versions(&mut volume, &[&[&[]]]);
        (volume.into_bytes(), leaf)
    }

    #[test]
    fn a_btrfs_block_that_is_damaged_says_nothing() {
        let (image, leaf) = volume_with_a_former_leaf();
        assert_eq!(deleted_files(&image).len(), 1);

        let mut damaged = image.clone();
        damaged[leaf + BTRFS_NODE - 1] ^= 0xFF;
        assert_files(&deleted_files(&damaged), &[], "a flipped byte");

        let mut of_another_volume = image;
        of_another_volume[leaf + FSID] ^= 0xFF;
        update_btrfs_checksum(&mut of_another_volume, leaf);
        let found = deleted_files(&of_another_volume);
        assert_files(&found, &[], "another volume");
    }

    #[test]
    fn a_btrfs_node_that_leads_to_itself_has_an_end() {
        let (image, leaf) = volume_with_a_former_leaf();
        let blocks = (leaf..BTRFS_DATA_AT).step_by(BTRFS_NODE);
        for at in blocks.filter(|&at| image[at + FSID] != 0) {
            let mut image = image.clone();
            make_btrfs_node_cyclic(&mut image, at);
            assert!(deleted_files(&image).len() <= 1, "{at}");
        }
    }

    #[test]
    fn a_btrfs_leaf_has_no_more_items_than_fit() {
        let (mut image, leaf) = volume_with_a_former_leaf();
        put(&mut image, leaf + ITEM_COUNT, &u32::MAX.to_le_bytes());
        update_btrfs_checksum(&mut image, leaf);

        let found = deleted_files(&image);

        let expected = ("shot.jpg", place_of(0), Confidence::FsMetadata);
        assert_files(&found, &[expected], "4 billion items");
    }

    #[test]
    fn a_btrfs_superblock_that_is_not_all_there_locates_no_volume() {
        let (mut image, _) = volume_with_a_former_leaf();
        for keep in [0, 64, 100, BTRFS_SUPERBLOCK_AT, BTRFS_SUPERBLOCK_AT + 2048] {
            let volume = Btrfs::locate(&mut Cursor::new(&image[..keep]), ANCHOR, &[]);
            assert_eq!(volume, None, "cut at {keep}");
        }

        image[BTRFS_SUPERBLOCK_AT + 100] ^= 0xFF;
        let volume = Btrfs::locate(&mut Cursor::new(&image), ANCHOR, &[]);
        assert_eq!(volume, None);
        assert_eq!(structures_in(&image).headers, []);
    }

    const SUPERBLOCK_COPY_AT: usize = 64 << 20;

    #[test]
    fn a_btrfs_volume_is_found_by_the_copy_of_its_superblock() {
        let file = FilePlan::fragmented("shot.jpg", &[sector(0)]);
        let mut image = btrfs_volume(SUPERBLOCK_COPY_AT + BTRFS_SECTOR, &file);
        wipe_superblock(&mut image);

        let mut src = Cursor::new(&image);
        let copy = ByteOffset::new(SUPERBLOCK_COPY_AT as u64);
        let found = Btrfs::locate(&mut src, copy, &[]).expect("a btrfs volume");

        let volume = found.volume();
        assert_eq!(volume.range, range(0, image.len()));
        assert_eq!(volume.allocation_bytes, BTRFS_SECTOR as u64);
        let files = found.recover_deleted(&mut src, &[]).deleted;
        assert_eq!(files.len(), 1);
        assert_recovers_the_planted_bytes(&image, &file, &files[0].extents);
    }

    #[test]
    fn a_btrfs_volume_is_read_as_its_newest_superblock_has_it() {
        let mut volume = BtrfsVolume::new(SUPERBLOCK_COPY_AT + BTRFS_SECTOR);
        let file = volume.add(&FilePlan::fragmented("shot.jpg", &[sector(0)]));
        write_versions(&mut volume, &[&[&[&file]]]);
        let before = volume.clone().into_bytes();
        write_versions(&mut volume, &[&[&[]]]);
        let mut image = volume.into_bytes();
        for outdated in [BTRFS_SUPERBLOCK_AT, SUPERBLOCK_COPY_AT] {
            let superblock = outdated..outdated + BTRFS_SECTOR;
            let newest = image[superblock.clone()].to_vec();
            image[superblock.clone()].copy_from_slice(&before[superblock.clone()]);
            let mut src = Cursor::new(&image);
            let anchor = ByteOffset::new(outdated as u64);
            let volume = Btrfs::locate(&mut src, anchor, &[]).expect("a btrfs volume");
            let found = volume.recover_deleted(&mut src, &[]).deleted;
            assert_eq!(found.len(), 1, "{outdated}");
            image[superblock].copy_from_slice(&newest);
        }
    }

    const END_OF_CHUNKS: usize = BTRFS_DATA_AT + 16 * FILE_BYTES;

    fn volume_beyond_its_chunks(trees_profile: u64, data_profile: u64) -> BtrfsVolume {
        let mut volume = BtrfsVolume::with_profiles(VOLUME_BYTES, trees_profile, data_profile);
        volume.remove_chunk(BTRFS_DATA_AT);
        let len = END_OF_CHUNKS - BTRFS_DATA_AT;
        volume.add_chunk(BTRFS_DATA | data_profile, BTRFS_DATA_AT, len);
        let [gone, kept] = add_files(&mut volume, ["gone.jpg", "kept.jpg"]);
        write_versions(&mut volume, &[&[&[&gone, &kept]], &[&[&kept]]]);
        volume
    }

    #[test]
    fn a_btrfs_block_is_told_by_its_header() {
        let volume = volume_beyond_its_chunks(0, 0);
        let blocks = volume.tree_block_offsets().to_vec();
        let mut image = volume.into_bytes();
        assert_eq!(structures_in(&image).btrfs_blocks.len(), blocks.len());
        for (changed, at, bits, is_block) in [
            ("a flag of a relocation", 56, 0x02, true),
            ("the flag of a written block", 56, 0x01, false),
            ("another flag", 57, 0x01, false),
            ("references as they were before 2009", 63, 0x01, false),
            ("the first byte behind the checksum", 4, 0x80, false),
            ("the last byte of a longer checksum", 31, 0x01, false),
        ] {
            image[blocks[1] + at] ^= bits;
            let others = blocks.len() - 1;
            let found = structures_in(&image).btrfs_blocks.len();
            assert_eq!(found, others + usize::from(is_block), "{changed}");
            image[blocks[1] + at] ^= bits;
        }
    }

    fn files_nowhere() -> [(&'static str, ByteRange, Confidence); 2] {
        ["gone.jpg", "kept.jpg"].map(|name| (name, NOWHERE, Confidence::JournalResidue))
    }

    #[test]
    fn the_tree_of_devices_says_where_a_btrfs_volume_has_its_addresses_as_well() {
        let gone_in_its_place = [("gone.jpg", place_of(0), Confidence::FsMetadata)];
        let nowhere = files_nowhere();
        for (data_profile, expected) in [
            (0, &gone_in_its_place[..]),
            (BTRFS_DUP, &gone_in_its_place),
            (BTRFS_RAID1, &nowhere),
            (BTRFS_RAID0, &nowhere),
        ] {
            let mut image = volume_beyond_its_chunks(0, data_profile).into_bytes();
            image[BTRFS_CHUNK_TREE_AT..BTRFS_METADATA_AT].fill(0);
            let blocks = structures_in(&image).btrfs_blocks;

            let files = files_among(&image, &blocks);

            assert_files(&files.deleted, expected, &format!("{data_profile:#x}"));
            assert!(!files.in_use.overlaps(place_of(0)));
            let is_place_known = files.in_use.overlaps(place_of(1));
            assert_eq!(is_place_known, expected == gone_in_its_place);
        }
    }

    #[test]
    fn a_btrfs_chunk_that_was_given_up_is_in_a_former_leaf_of_the_tree_of_devices() {
        let (mut volume, gone) = volume_with_a_chunk_given_up();
        let place_of_the_later = write_later_file_at_the_addresses_of(&gone, &mut volume);
        write_versions(&mut volume, &[&[&[]]]);
        let mut image = volume.into_bytes();
        image[BTRFS_CHUNK_TREE_AT..BTRFS_METADATA_AT].fill(0);
        let blocks = structures_in(&image).btrfs_blocks;
        let before_any_generation_of_the_superblock = Confidence::JournalResidue;
        let expected = [
            (
                "gone.jpg",
                place_of(0),
                before_any_generation_of_the_superblock,
            ),
            ("later.jpg", place_of_the_later, Confidence::FsMetadata),
        ];

        let files = files_among(&image, &blocks);
        assert_files(&files.deleted, &expected, "in both chunks");

        wipe_superblock(&mut image);
        let volumes = volumes_without_superblocks(&image, &[]);
        assert_eq!(volumes.len(), 1);
        let (_, files) = &volumes[0];
        assert_files(&files.deleted, &expected, "without a superblock");
    }

    #[test]
    fn a_btrfs_volume_without_a_superblock_is_put_together_from_its_tree_blocks() {
        const VOLUME_AT: usize = (2 << 20) + 63 * SECTOR;

        let volume = volume_beyond_its_chunks(0, 0);
        let tree_of_devices = volume.tree_block_offsets()[3];
        let tree_of_devices = tree_of_devices..tree_of_devices + BTRFS_NODE;
        let chunk_tree = BTRFS_CHUNK_TREE_AT..BTRFS_METADATA_AT;
        let mut volume = volume.into_bytes();
        wipe_superblock(&mut volume);
        let image_of = |volume: &[u8]| {
            let in_front = vec![0; VOLUME_AT];
            [in_front.as_slice(), volume, &[0; SECTOR]].concat()
        };
        assert_eq!(structures_in(&image_of(&volume)).headers, []);
        let place_of = |index| {
            let place = place_of(index);
            let start = ByteOffset::new(place.start.get() + VOLUME_AT as u64);
            ByteRange::new(start, place.len)
        };
        for (lost, len) in [
            (0..0, VOLUME_BYTES),
            (tree_of_devices.clone(), VOLUME_BYTES),
            (chunk_tree.clone(), END_OF_CHUNKS),
        ] {
            let mut volume = volume.clone();
            volume[lost.clone()].fill(0);

            let found = volumes_without_superblocks(&image_of(&volume), &[]);

            let case = format!("without {lost:?}");
            let [(volume, files)] = found.as_slice() else {
                panic!("{} volumes {case}", found.len());
            };
            let expected = Volume {
                kind: FsKind::Btrfs,
                origin: Origin::Residual,
                range: range(VOLUME_AT, len),
                allocation_bytes: BTRFS_SECTOR as u64,
                allocation_offset: 0,
                formatted: time(BTRFS_FORMATTED),
            };
            assert_eq!(*volume, expected, "{case}");
            let gone = ("gone.jpg", place_of(0), Confidence::FsMetadata);
            assert_files(&files.deleted, &[gone], &case);
            let kept = ("kept.jpg", place_of(1), Confidence::FsMetadata);
            assert_files(&files.existing, &[kept], &case);
            assert!(files.in_use.overlaps(place_of(1)));
            assert!(!files.in_use.overlaps(place_of(0)));
        }

        for all_that_says_where_its_addresses_lie in [chunk_tree, tree_of_devices] {
            volume[all_that_says_where_its_addresses_lie].fill(0);
        }
        let found = volumes_without_superblocks(&image_of(&volume), &[]);
        assert!(found.is_empty());
    }

    #[test]
    fn a_btrfs_volume_begins_where_its_blocks_show_it() {
        const BETWEEN_THE_COPIES: usize = (BTRFS_DATA_AT - BTRFS_METADATA_AT) / 2;
        const VOLUME_AT: usize = 1 << 20;
        const FIRST_COPY: usize = VOLUME_AT + BTRFS_METADATA_AT;
        const LAST_BLOCK: usize = FIRST_COPY + BETWEEN_THE_COPIES - BTRFS_NODE;
        const BY_THE_FIRST_COPY: usize = VOLUME_AT + BETWEEN_THE_COPIES;
        const BY_THE_SECOND_COPY: usize = VOLUME_AT - BETWEEN_THE_COPIES;

        let volume = volume_beyond_its_chunks(BTRFS_DUP, 0);
        let mut image = [vec![0; VOLUME_AT], volume.into_bytes()].concat();
        image[VOLUME_AT + BTRFS_SUPERBLOCK_AT..FIRST_COPY].fill(0);
        let start = |image: &[u8], partitions: &[usize]| {
            let partitions: Vec<_> = partitions
                .iter()
                .map(|at| ByteOffset::new(*at as u64))
                .collect();
            let found = volumes_without_superblocks(image, &partitions);
            assert_eq!(found.len(), 1);
            let (volume, _) = &found[0];
            usize::try_from(volume.range.start.get()).expect("within the image")
        };
        assert_eq!(start(&image, &[]), VOLUME_AT);
        let partitions = [BY_THE_SECOND_COPY, BY_THE_FIRST_COPY];
        assert_eq!(start(&image, &partitions), VOLUME_AT);

        let leaf = image[FIRST_COPY..][..BTRFS_NODE].to_vec();
        let mut without_most_of_the_first = image.clone();
        without_most_of_the_first[FIRST_COPY..LAST_BLOCK].fill(0);
        put(&mut without_most_of_the_first, LAST_BLOCK, &leaf);
        let with_a_block_out_of_place = without_most_of_the_first;
        let partitions = [BY_THE_FIRST_COPY];
        let found = start(&with_a_block_out_of_place, &partitions);
        assert_eq!(found, BY_THE_FIRST_COPY);

        let mut with_one_block_of_the_first = with_a_block_out_of_place;
        with_one_block_of_the_first[LAST_BLOCK..][..BTRFS_NODE].fill(0);
        put(&mut with_one_block_of_the_first, FIRST_COPY, &leaf);
        assert_eq!(start(&with_one_block_of_the_first, &partitions), VOLUME_AT);

        let mut without_the_first = with_one_block_of_the_first;
        without_the_first[FIRST_COPY..][..BETWEEN_THE_COPIES].fill(0);
        assert_eq!(start(&without_the_first, &[]), VOLUME_AT);
        let mut without_the_second = image;
        without_the_second[FIRST_COPY + BETWEEN_THE_COPIES..][..BETWEEN_THE_COPIES].fill(0);
        assert_eq!(start(&without_the_second, &[]), BY_THE_SECOND_COPY);
        assert_eq!(start(&without_the_second, &[VOLUME_AT]), VOLUME_AT);
    }

    struct LeavesOfTwoDevices {
        chunks: usize,
        device_extents: usize,
    }

    impl LeavesOfTwoDevices {
        fn of(volume: &BtrfsVolume) -> Self {
            let blocks = volume.tree_block_offsets();
            Self {
                chunks: blocks[2],
                device_extents: blocks[3],
            }
        }

        fn remove_chunk_for_content(&self, image: &mut [u8]) {
            Self::remove_last_items(image, self.chunks, 1);
        }

        fn remove_extents_of_the_second_device(&self, image: &mut [u8], count: u8) {
            Self::remove_last_items(image, self.device_extents, count);
        }

        fn remove_last_items(image: &mut [u8], leaf: usize, count: u8) {
            image[leaf + ITEM_COUNT] -= count;
            update_btrfs_checksum(image, leaf);
        }

        fn remove_device(&self, image: &mut [u8], index: usize) {
            const ITEM_BYTES: usize = 25;
            const KIND: usize = 8;

            image[self.chunks + ITEMS + index * ITEM_BYTES + KIND] = 0;
            update_btrfs_checksum(image, self.chunks);
        }
    }

    fn volume_without_a_superblock(image: &[u8]) -> (u64, Vec<KnownFile>) {
        let mut image = image.to_vec();
        wipe_superblock(&mut image);
        let mut found = volumes_without_superblocks(&image, &[]);
        assert_eq!(found.len(), 1);
        let (volume, files) = found.remove(0);
        (volume.range.len, files.deleted)
    }

    #[test]
    fn a_btrfs_volume_of_two_devices_is_put_together_from_its_chunks_alone() {
        let volume = volume_beyond_its_chunks(BTRFS_RAID1, BTRFS_RAID1);
        let leaves = LeavesOfTwoDevices::of(&volume);
        let mut image = volume.into_bytes();
        let (len, deleted) = volume_without_a_superblock(&image);
        let expected = ("gone.jpg", place_of(0), Confidence::FsMetadata);
        assert_files(&deleted, &[expected], "by its chunk");
        assert_eq!(len, VOLUME_BYTES as u64);

        leaves.remove_device(&mut image, 0);
        leaves.remove_device(&mut image, 1);

        let (len, _) = volume_without_a_superblock(&image);
        assert_eq!(len, END_OF_CHUNKS as u64, "as far as its chunks reach");
    }

    #[test]
    fn a_btrfs_extent_has_no_place_when_it_can_be_a_stripe_of_two_devices() {
        let nowhere = ("gone.jpg", NOWHERE, Confidence::FsMetadata);
        let volume = volume_beyond_its_chunks(BTRFS_RAID1, BTRFS_RAID1);
        let leaves = LeavesOfTwoDevices::of(&volume);
        let whole = volume.into_bytes();

        let mut known_by_its_device = volume_beyond_its_chunks(0, BTRFS_RAID1).into_bytes();
        leaves.remove_chunk_for_content(&mut known_by_its_device);
        leaves.remove_extents_of_the_second_device(&mut known_by_its_device, 1);
        let (_, deleted) = volume_without_a_superblock(&known_by_its_device);
        assert_files(&deleted, &[nowhere], "a device");

        let mut known_by_another_chunk = whole.clone();
        leaves.remove_chunk_for_content(&mut known_by_another_chunk);
        leaves.remove_extents_of_the_second_device(&mut known_by_another_chunk, 2);
        leaves.remove_device(&mut known_by_another_chunk, 1);
        let (_, deleted) = volume_without_a_superblock(&known_by_another_chunk);
        assert_files(&deleted, &[nowhere], "a chunk");

        let mut known_by_the_superblock = whole;
        known_by_the_superblock[BTRFS_CHUNK_TREE_AT..BTRFS_METADATA_AT].fill(0);
        let mut known_by_its_extents = known_by_the_superblock.clone();
        wipe_superblock(&mut known_by_its_extents);
        assert!(volumes_without_superblocks(&known_by_its_extents, &[]).is_empty());
        leaves.remove_extents_of_the_second_device(&mut known_by_the_superblock, 2);
        let blocks = structures_in(&known_by_the_superblock).btrfs_blocks;
        let files = files_among(&known_by_the_superblock, &blocks);
        assert_files(&files.deleted, &files_nowhere(), "a superblock");
    }

    fn exchange_root_with_its_second_leaf(image: &mut [u8], root: usize, leaf: usize) {
        const POINTER_BYTES: usize = 33;
        const KEY_BYTES: usize = 17;

        let address_of = |image: &[u8], at: usize| image[at + ADDRESS..][..8].to_vec();
        let blocks = [leaf, root].map(|at| image[at..][..BTRFS_NODE].to_vec());
        for (at, mut block) in [root, leaf].into_iter().zip(blocks) {
            put(&mut block, ADDRESS, &address_of(image, at));
            put(image, at, &block);
        }
        let (root, leaf) = (leaf, root);
        let pointer_to_the_second_leaf = root + ITEMS + POINTER_BYTES + KEY_BYTES;
        let address = address_of(image, leaf);
        put(image, pointer_to_the_second_leaf, &address);
        for at in [root, leaf] {
            update_btrfs_checksum(image, at);
        }
    }

    #[test]
    fn a_btrfs_volume_can_have_more_trees_than_one_leaf_tells_of() {
        let mut volume = BtrfsVolume::new(VOLUME_BYTES);
        let names: Vec<String> = (0..12).map(|index| format!("{index:02}.jpg")).collect();
        let files_by_name: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let at = BTRFS_DATA_AT + index * FILE_BYTES;
                volume.add(&FilePlan::new(name, at, FILE_BYTES))
            })
            .collect();
        let [first, second, third, others @ ..] = files_by_name.as_slice() else {
            panic!("twelve files")
        };
        let with_more_levels_than_the_tree_of_roots: Leaves<'_> = &[&[first], &[second], &[third]];
        volume.write(BTRFS_FS_TREE, with_more_levels_than_the_tree_of_roots);
        for (tree, file) in (SUBVOLUME..).zip(others) {
            volume.write(tree, &[&[file]]);
        }
        volume.commit();
        let &[.., second_leaf, root] = volume.tree_block_offsets() else {
            panic!("a tree of roots")
        };
        let mut image = volume.into_bytes();
        let names: Vec<_> = names.iter().map(|name| Some(name.as_str())).collect();
        assert_eq!(names_of(&files(&image).existing), names);

        wipe_superblock(&mut image);
        let assert_has_them_all = |image: &[u8]| {
            let found = volumes_without_superblocks(image, &[]);
            assert_eq!(found.len(), 1);
            let (_, files) = &found[0];
            assert_eq!(names_of(&files.existing), names);
        };
        assert_has_them_all(&image);

        exchange_root_with_its_second_leaf(&mut image, root, second_leaf);
        assert_has_them_all(&image);
    }

    #[test]
    fn a_copy_of_a_btrfs_volume_says_nothing_of_the_first() {
        let write_and_delete = |volume: &mut BtrfsVolume, name: &str, at: usize| {
            volume.add_chunk(BTRFS_DATA, at, 2 * FILE_BYTES);
            let plan = FilePlan::new(name, at, FILE_BYTES);
            let file = volume.add(&plan);
            write_versions(volume, &[&[&[&file]], &[&[]]]);
            plan.extents()[0]
        };
        let mut first = volume_beyond_its_chunks(0, 0);
        let mut copy = first.clone();
        let ours = write_and_delete(&mut first, "ours.jpg", END_OF_CHUNKS);
        let elsewhere = END_OF_CHUNKS + 2 * FILE_BYTES;
        write_and_delete(&mut copy, "theirs.jpg", elsewhere);
        let image = [first.into_bytes(), copy.into_bytes()].concat();

        let files = files_among(&image, &structures_in(&image).btrfs_blocks);

        let expected = [
            ("gone.jpg", place_of(0), Confidence::FsMetadata),
            ("kept.jpg", place_of(1), Confidence::FsMetadata),
            ("ours.jpg", ours, Confidence::FsMetadata),
        ];
        assert_files(&files.deleted, &expected, "of the first");
    }

    #[test]
    fn btrfs_volumes_are_told_apart_by_their_identity() {
        let mut image = Vec::new();
        for (name, identity) in [("one.jpg", [1; 16]), ("two.jpg", [2; 16])] {
            let mut volume = BtrfsVolume::new(VOLUME_BYTES).with_fsid(identity);
            let [file] = add_files(&mut volume, [name]);
            write_versions(&mut volume, &[&[&[&file]]]);
            image.extend(volume.into_bytes());
        }
        let second_at = VOLUME_BYTES as u64;

        let mut found = volumes_without_superblocks(&image, &[]);

        found.sort_by_key(|(volume, _)| volume.range.start);
        let found: Vec<_> = found
            .iter()
            .map(|(volume, files)| (volume.range.start.get(), names_of(&files.existing)))
            .collect();
        let expected = [
            (0, vec![Some("one.jpg")]),
            (second_at, vec![Some("two.jpg")]),
        ];
        assert_eq!(found, expected);

        let blocks = structures_in(&image).btrfs_blocks;
        let mut src = Cursor::new(&image);
        let first = Btrfs::locate(&mut src, ANCHOR, &blocks).expect("the first");
        let others = Btrfs::from_blocks(&mut src, &blocks, &[&first], &[]);
        let starts: Vec<_> = others
            .iter()
            .map(|volume| volume.volume().range.start.get())
            .collect();
        assert_eq!(starts, [second_at]);
    }
}
