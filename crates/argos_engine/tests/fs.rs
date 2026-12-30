//! The file systems: deleted files come back with their names, times and the
//! extents that hold their bytes, also from a volume a later format left
//! behind. Damaged metadata, and metadata that points at itself, is refused or
//! bounded and never misread.

use std::collections::HashSet;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::iter;
use std::ops::Range;
use std::slice;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use argos_engine::finding::{ByteOffset, ByteRange, Confidence, LostFile, Spans, Timestamps};
use argos_engine::fixture::images::{Disk, photo_jpeg};
use argos_engine::fixture::volumes::{
    APFS_BLOCK, APFS_CREATED, APFS_DATA_AT, APFS_VOLUME, APFS_WRITTEN, ApfsContainer, ApfsExtent,
    ApfsFile, BTRFS_CHUNK_TREE_AT, BTRFS_CREATED, BTRFS_DATA, BTRFS_DATA_AT, BTRFS_DUP,
    BTRFS_FORMATTED, BTRFS_FS_TREE, BTRFS_METADATA_AT, BTRFS_NODE, BTRFS_RAID0, BTRFS_RAID1,
    BTRFS_SECTOR, BTRFS_SUPERBLOCK_AT, BTRFS_SYSTEM, BTRFS_WRITTEN, BtrfsExtent, BtrfsFile,
    BtrfsVolume, EXFAT_TABLE_AT, EXT4_BLOCK, EXT4_BLOCK_BITMAP, EXT4_BLOCKS_PER_GROUP,
    EXT4_DELETED_FILE, EXT4_DELETED_FILE_AT, EXT4_EXTENT_LEAF, EXT4_FORMATTED, EXT4_JOURNAL,
    EXT4_JOURNAL_BLOCKS, EXT4_JOURNALED_CREATION_AT, EXT4_JOURNALED_DELETION_AT, EXT4_ROOT,
    Ext4Volume, FAT_CLUSTER, FAT32_TABLE_AT, FatFile, FatVolume, FilePlan, NTFS_CLUSTER,
    NTFS_CREATED, NTFS_DELETED, NTFS_FIRST_FILE, NTFS_FIRST_FILE_AT, NTFS_HOLE, NTFS_RECORD,
    NTFS_WRITTEN, NtfsLayout, NtfsRecord, NtfsVolume, SECTOR, apfs_container, btrfs_volume,
    exfat_checksum, ext4_directory, ext4_superblock, ext4_volume, ext4_volume_with_journal,
    gpt_image, make_apfs_node_cyclic, make_btrfs_node_cyclic, mark_ext4_blocks_used, mbr,
    ntfs_file_name, ntfs_folder_name, ntfs_index_buffer, ntfs_reference, ntfs_volume,
    update_apfs_checksum, update_btrfs_checksum, usn_deletion,
};
use argos_engine::fixture::with_bytes;
use argos_engine::fs::apfs::Apfs;
use argos_engine::fs::btrfs::{Btrfs, TreeBlock};
use argos_engine::fs::ext4::Ext4;
use argos_engine::fs::fat::{self, Fat, ImageLookup, LayoutClue};
use argos_engine::fs::ntfs::{self, FileRecord, FileReference, FolderCatalog, Ntfs};
use argos_engine::fs::{
    self, Files, FsKind, FsStructures, KnownFile, Layout, Origin, Volume, VolumeHeader,
};
use crc32c::crc32c;

/// The extents a recovered file must claim, given its plan.
fn expect_extents(file: &FilePlan) -> Vec<ByteRange> {
    file.parts
        .iter()
        .map(|&(offset, len)| ByteRange::new(ByteOffset::new(offset as u64), len as u64))
        .collect()
}

/// What `extents` hold, in their order.
fn held(image: &[u8], extents: &[ByteRange]) -> Vec<u8> {
    let bytes = extents.iter().flat_map(|extent| {
        let start = usize::try_from(extent.start.get()).expect("test offsets fit usize");
        let len = usize::try_from(extent.len).expect("test lengths fit usize");
        &image[start..start + len]
    });
    bytes.copied().collect()
}

/// Asserts that the claimed extents hold, in the order of the file, the bytes
/// that were planted. Offsets alone would also match a recovery that points at
/// the wrong bytes.
fn assert_recovers_the_planted_bytes(image: &[u8], file: &FilePlan, extents: &[ByteRange]) {
    assert_eq!(extents, expect_extents(file), "claimed extents");
    assert_eq!(
        held(image, extents),
        file.content,
        "the claimed extents must hold the planted bytes"
    );
}

/// What the volume at the start of `image` says about its files.
fn ntfs_files(image: &[u8]) -> Files {
    let mut src = Cursor::new(image);
    let mut fs = Ntfs::locate(&mut src, ByteOffset::new(0)).expect("an NTFS volume");
    let deletions = fs.change_journal(&mut src);
    fs.recover_deleted(&mut src, &deletions, &mut FolderCatalog::default())
}

fn ext4_files(image: &[u8], origin: Origin) -> Files {
    let mut src = Cursor::new(image);
    let fs = Ext4::locate(&mut src, EXT4_ANCHOR).expect("an ext4 volume");
    fs.recover_deleted(&mut src, origin)
}

fn apfs_files(image: &[u8]) -> Files {
    let found = residue(image);
    let mut anchors = found.headers.iter();
    let anchor = anchors.find(|anchor| anchor.kind == FsKind::Apfs);
    let mut src = Cursor::new(image);
    let fs = anchor.and_then(|anchor| Apfs::locate(&mut src, anchor.at));
    let fs = fs.expect("an APFS container");
    fs.recover_deleted(&mut src, &found.apfs_objects)
}

/// The files of the btrfs volume at the start of `image`. While its chunk tree is
/// there, what a sweep of the medium found adds nothing: it can have been one of
/// another part.
fn btrfs_files(image: &[u8]) -> Files {
    let blocks = residue(image).btrfs_blocks;
    let files = btrfs_files_among(image, &blocks);
    let alone = btrfs_files_among(image, &[]);
    assert_eq!(files.deleted, alone.deleted);
    assert_eq!(files.existing, alone.existing);
    assert_eq!(files.in_use, alone.in_use);
    files
}

/// The same, when these are the tree blocks that a sweep found.
fn btrfs_files_among(image: &[u8], blocks: &[TreeBlock]) -> Files {
    let mut src = Cursor::new(image);
    let fs = Btrfs::locate(&mut src, BTRFS_ANCHOR, blocks).expect("a btrfs volume");
    fs.recover_deleted(&mut src, blocks)
}

/// The btrfs volumes in `image` whose superblocks are not known, and what each of
/// them has lost. Partitions begin at `starts`.
fn btrfs_volumes_left(image: &[u8], starts: &[ByteOffset]) -> Vec<(Volume, Files)> {
    let blocks = residue(image).btrfs_blocks;
    let mut src = Cursor::new(image);
    let left = Btrfs::from_blocks(&mut src, &blocks, &[], starts);
    left.into_iter()
        .map(|fs| {
            let files = fs.recover_deleted(&mut src, &blocks);
            (fs.volume(), files)
        })
        .collect()
}

/// What each reader finds deleted in the volume at the start of `image`.
fn from_ntfs(image: &[u8]) -> Vec<KnownFile> {
    ntfs_files(image).deleted
}

fn from_ext4(image: &[u8]) -> Vec<KnownFile> {
    ext4_files(image, Origin::Current).deleted
}

fn from_apfs(image: &[u8]) -> Vec<KnownFile> {
    apfs_files(image).deleted
}

fn from_btrfs(image: &[u8]) -> Vec<KnownFile> {
    btrfs_files(image).deleted
}

/// The units of `unit` bytes, clusters or blocks, that `files` says are in use.
fn units_in_use(files: &Files, unit: usize, image: &[u8]) -> Vec<usize> {
    let is_used = |index: &usize| files.in_use.contains((index * unit) as u64);
    (0..image.len() / unit).filter(is_used).collect()
}

/// The place of a file that is only known by what it was called.
const NOWHERE: ByteRange = ByteRange::new(ByteOffset::new(0), 0);

/// Asserts that `found` are `files`: each by its name, its one extent and its
/// tier.
fn assert_deleted(found: &[KnownFile], files: &[(&str, ByteRange, Confidence)], case: &str) {
    let found: Vec<_> = found
        .iter()
        .map(|file| (file.name.as_deref(), &*file.extents, file.confidence))
        .collect();
    let expected = files.iter().map(|(name, place, tier)| {
        let extents = slice::from_ref(place);
        let extents = if *place == NOWHERE { &[] } else { extents };
        (Some(*name), extents, *tier)
    });
    assert_eq!(found, expected.collect::<Vec<_>>(), "{case}");
}

/// The folder of the one of `files` that has this name.
fn folder_of<'a>(files: &'a [KnownFile], name: &str) -> Option<&'a str> {
    let mut files = files
        .iter()
        .filter(|file| file.name.as_deref() == Some(name));
    let file = files
        .next()
        .unwrap_or_else(|| panic!("no file is called {name}"));
    file.folder.as_deref()
}

/// Where a volume at the start of a medium has its first superblock.
const EXT4_ANCHOR: ByteOffset = ByteOffset::new(1024);
const BTRFS_ANCHOR: ByteOffset = ByteOffset::new(BTRFS_SUPERBLOCK_AT as u64);

/// The places of `image` that can hold a volume of today.
fn partitions(image: &[u8]) -> Vec<ByteRange> {
    fs::partitions(&mut Cursor::new(image), image.len() as u64)
}

/// All of `image`, which is what a medium is that lists no partitions.
fn undivided(image: &[u8]) -> [ByteRange; 1] {
    [ByteRange::new(ByteOffset::new(0), image.len() as u64)]
}

/// What a sweep of `image` finds, read as one window.
fn residue(image: &[u8]) -> FsStructures {
    let mut found = FsStructures::default();
    let whole = fs::scan_window(image, ByteOffset::new(0), &mut found);
    assert!(whole, "the sweep must reach the end of the image");
    found.normalize();
    found
}

/// A medium that refuses to read one of its sectors.
struct Damaged<'a> {
    medium: Cursor<&'a [u8]>,
    bad: Range<u64>,
}

impl<'a> Damaged<'a> {
    fn at(medium: &'a [u8], sector: usize) -> Self {
        let start = sector as u64;
        Self {
            medium: Cursor::new(medium),
            bad: start..start + SECTOR as u64,
        }
    }
}

impl Read for Damaged<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let at = self.medium.position();
        let end = at + buf.len() as u64;
        if self.bad.contains(&at) {
            return Err(io::Error::other("the sector does not read"));
        }
        let good = if at < self.bad.start && end > self.bad.start {
            usize::try_from(self.bad.start - at).expect("within the buffer")
        } else {
            buf.len()
        };
        self.medium.read(&mut buf[..good])
    }
}

impl Seek for Damaged<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.medium.seek(pos)
    }
}

#[test]
fn a_sector_that_does_not_read_costs_only_what_it_held() {
    let (start, today) = (ByteOffset::new(0), Origin::Current);
    let file = FilePlan::new("kept.jpg", BTRFS_DATA_AT, 4096);

    let image = ntfs_volume(BTRFS_VOLUME, &file);
    let mut src = Damaged::at(&image, NTFS_FIRST_FILE_AT - NTFS_RECORD);
    let mut ntfs = Ntfs::locate(&mut src, start).expect("NTFS");
    let folders = &mut FolderCatalog::default();
    let from_ntfs = ntfs.recover_deleted(&mut src, &[], folders).deleted;

    let image = ext4_volume(BTRFS_VOLUME, &file);
    let mut src = Damaged::at(&image, 11 * EXT4_BLOCK);
    let ext4 = Ext4::locate(&mut src, EXT4_ANCHOR).expect("ext4");
    let from_ext4 = ext4.recover_deleted(&mut src, today).deleted;

    let image = btrfs_volume(BTRFS_VOLUME, &file);
    // The block behind the leaf that has the file.
    let mut src = Damaged::at(&image, BTRFS_METADATA_AT + BTRFS_NODE);
    let btrfs = Btrfs::locate(&mut src, BTRFS_ANCHOR, &[]).expect("btrfs");
    let from_btrfs = btrfs.recover_deleted(&mut src, &[]).deleted;

    let image = apfs_container(BTRFS_VOLUME, &file);
    let objects = residue(&image).apfs_objects;
    // Behind the checkpoints, the leaf that has the file comes first.
    let trees = objects.last().expect("the trees").start.get();
    let leaf = usize::try_from(trees).expect("within the image");
    let mut src = Damaged::at(&image, leaf + APFS_BLOCK);
    let apfs = Apfs::locate(&mut src, start).expect("APFS");
    let from_apfs = apfs.recover_deleted(&mut src, &objects).deleted;

    for (system, found) in [
        ("NTFS", from_ntfs),
        ("ext4", from_ext4),
        ("btrfs", from_btrfs),
        ("APFS", from_apfs),
    ] {
        assert_eq!(found.len(), 1, "{system}");
        assert_eq!(found[0].extents, expect_extents(&file), "{system}");
    }

    // FAT32 has two tables, so what one of them held is not even missing.
    let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
    let first = volume.write(FatVolume::ROOT, "first.txt", &content(FAT_CLUSTER, 1));
    volume.write(FatVolume::ROOT, "between.txt", &content(FAT_CLUSTER, 2));
    volume.delete(&first);
    let photo = volume.write(FatVolume::ROOT, "photo.jpg", &content(9000, 3));
    volume.delete(&photo);
    let image = volume.into_bytes();
    let mut src = Damaged::at(&image, FAT32_TABLE_AT);
    let found = from_fat(&mut src, &image, 0, &[Picture::of(&photo)]);
    assert_placed(&found, &[(&photo, Confidence::Reassembled)]);

    // A folder misses the files of that sector, and no others.
    let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
    for _ in 0..6 {
        volume.write(FatVolume::ROOT, "still here.txt", &[1]);
    }
    let last = volume.write(FatVolume::ROOT, "last.jpg", &content(9000, 1));
    volume.delete(&last);
    let folder = volume.offset_of(FatVolume::ROOT);
    assert!(last.entries[0] >= folder + SECTOR);
    let image = volume.into_bytes();
    let found = from_fat(&mut Damaged::at(&image, folder), &image, 0, &[]);
    assert_placed(&found, &[(&last, Confidence::FsMetadata)]);
}

// partition tables

#[test]
fn gpt_partitions_are_read_from_the_primary_header() {
    let mut image = gpt_image(4 * 1024 * 1024, &[2048..=4095, 4096..=6143]);
    // With no copy to fall back to, only the primary can have answered.
    let copy = image.len() - SECTOR;
    image[copy..].fill(0);

    let sectors = 2048 * SECTOR as u64;
    assert_eq!(
        partitions(&image),
        [
            ByteRange::new(ByteOffset::new(sectors), sectors),
            ByteRange::new(ByteOffset::new(2 * sectors), sectors),
        ]
    );
}

#[test]
fn a_wiped_primary_gpt_falls_back_to_the_backup_header() {
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "one range is one partition extent, not a mistyped length"
    )]
    let mut image = gpt_image(4 * 1024 * 1024, &[2048..=4095]);
    // Destroy LBA 1 — exactly what a quick re-partition does.
    image[SECTOR..2 * SECTOR].fill(0);

    let sectors = 2048 * SECTOR as u64;
    assert_eq!(
        partitions(&image),
        [ByteRange::new(ByteOffset::new(sectors), sectors)],
        "the backup header must supply the table when the primary is gone"
    );
}

#[test]
fn a_corrupt_gpt_crc_is_rejected_not_trusted() {
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "one range is one partition extent, not a mistyped length"
    )]
    let mut image = gpt_image(4 * 1024 * 1024, &[2048..=4095]);
    // Flip a byte inside the primary entry array; its CRC no longer matches.
    image[2 * SECTOR + 40] ^= 0xFF;
    // And wipe the backup array so no fallback can rescue it.
    let backup_array = image.len() - SECTOR - 128 * 128;
    image[backup_array..backup_array + 128].fill(0);

    assert_eq!(
        partitions(&image),
        undivided(&image),
        "an entry array failing its CRC must never be trusted"
    );
}

#[test]
fn a_truncated_gpt_yields_nothing_rather_than_a_partial_table() {
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "one range is one partition extent, not a mistyped length"
    )]
    let image = gpt_image(4 * 1024 * 1024, &[2048..=4095]);
    for keep in [0_usize, 100, SECTOR, SECTOR + 200, 3 * SECTOR] {
        let cut = image[..keep].to_vec();
        assert_eq!(
            partitions(&cut),
            undivided(&cut),
            "a table truncated at {keep} bytes must not be reported"
        );
    }
}

/// The bytes of `count` sectors from `first` on.
fn sectors(first: u64, count: u64) -> ByteRange {
    let sector = SECTOR as u64;
    ByteRange::new(ByteOffset::new(first * sector), count * sector)
}

#[test]
fn plain_mbr_partitions_are_listed() {
    let image = Disk::zeroed(1024 * 1024)
        .with(0, &mbr(&[(2048, 1024, 0x83)]))
        .into_bytes();

    assert_eq!(partitions(&image), [sectors(2048, 1024)]);
}

#[test]
fn logical_partitions_are_found_through_the_tables_before_them() {
    // A table counts its partition from itself, and the next table from the
    // first one. The extended partition is not one that holds a volume.
    let (extended, second) = (2048_u32, 1000_u32);
    let lba = |at: u32| at as usize * SECTOR;
    for (extended_kind, link_kind) in [(0x05, 0x05), (0x0F, 0x05), (0x85, 0x85)] {
        let image = |last: &[(u32, u32, u8)]| {
            let first = mbr(&[(63, 200, 0x07), (second, 400, link_kind)]);
            Disk::zeroed(4 * 1024 * 1024)
                .with(0, &mbr(&[(64, 100, 0x07), (extended, 6000, extended_kind)]))
                .with(lba(extended), &first)
                .with(lba(extended + second), &mbr(last))
                .into_bytes()
        };
        let primary = sectors(64, 100);
        let logical = [sectors(2048 + 63, 200), sectors(3048 + 63, 300)];

        let found = partitions(&image(&[(63, 300, 0x83)]));
        assert_eq!(found, [&[primary][..], &logical].concat());

        // The last one leads back to the first, over and over.
        let found = partitions(&image(&[(63, 300, 0x83), (0, 400, link_kind)]));
        assert!(found.starts_with(&[&[primary][..], &logical].concat()));
        assert!(found.len() <= 101, "{} partitions", found.len());
    }
}

#[test]
fn a_medium_without_a_table_is_one_place_for_a_volume() {
    let file = FilePlan::new("photo.jpg", BTRFS_DATA_AT, 4096);
    let card = FatVolume::fat32(256 * FAT_CLUSTER, FAT_CLUSTER);
    let mut ntfs = ntfs_volume(NTFS_VOLUME, &file);
    // Code, where an MBR has its table.
    ntfs[446..510].fill(0xCC);
    for image in [
        ntfs,
        card.into_bytes(),
        ext4_with_a_deleted_file().0,
        Disk::zeroed(1024 * 1024).with(0, &mbr(&[])).into_bytes(),
        Vec::new(),
    ] {
        assert_eq!(partitions(&image), undivided(&image));
    }
}

// NTFS

/// Bytes of a volume with room for every case here.
const NTFS_VOLUME: usize = 256 * NTFS_CLUSTER;

/// A time of an NTFS fixture.
fn windows_time(ticks: u64) -> SystemTime {
    /// 1970-01-01, in hundreds of nanoseconds since 1601.
    const EPOCH: u64 = 116_444_736_000_000_000;
    let since = ticks - EPOCH;
    let nanos = u32::try_from(since % 10_000_000 * 100).expect("less than a second");
    UNIX_EPOCH + Duration::new(since / 10_000_000, nanos)
}

/// What a deleted file called `name` comes back as, when its record lies at
/// `record_at` and says that its `size` bytes are in `extents`.
fn ntfs_file(name: &str, record_at: usize, size: u64, extents: Vec<ByteRange>) -> KnownFile {
    let name = Some(name.to_owned()).filter(|name| !name.is_empty());
    KnownFile {
        folder: name.as_ref().map(|_| "/".into()),
        name,
        timestamps: Timestamps {
            created: Some(windows_time(NTFS_CREATED)),
            modified: Some(windows_time(NTFS_WRITTEN)),
            deleted: None,
        },
        size,
        extents,
        confidence: Confidence::FsMetadata,
        source_object: Some(record_at as u64),
    }
}

/// `len` bytes from the start of `cluster` on, in the default layout.
fn from_cluster(cluster: u64, len: u64) -> ByteRange {
    ByteRange::new(ByteOffset::new(cluster * NTFS_CLUSTER as u64), len)
}

/// Where a volume begins in the tests that must tell a place in it from one on
/// the medium.
const VOLUME_AT: usize = 1 << 20;

/// Volumes laid out in every way that differs to a reader, each on a medium with
/// room around it. They have one deleted file, whose record lies where the last
/// of these says.
fn ntfs_layouts() -> impl Iterator<Item = (NtfsLayout, Range<usize>, Vec<u8>, FilePlan, usize)> {
    let usual = NtfsLayout::default;
    let layouts = [
        usual(),
        NtfsLayout {
            sector: 4096,
            record: 4096,
            table: vec![(4, 32)],
            ..usual()
        },
        // More sectors in a cluster than one byte counts.
        NtfsLayout {
            cluster: 128 * 1024,
            table: vec![(4, 1)],
            ..usual()
        },
        // The file is in the last piece.
        NtfsLayout {
            table: vec![(4, 2), (40, 3), (30, 3)],
            ..usual()
        },
    ];
    layouts.into_iter().map(|layout| {
        let cluster = layout.cluster;
        let mut volume = NtfsVolume::with_layout(64 * cluster, layout.clone());
        // Not in the order of the medium: joined by address, the bytes would
        // differ.
        let parts = [(50 * cluster, cluster), (45 * cluster, 900)];
        let file = FilePlan::fragmented("evidence.jpg", &parts);
        let record = volume.store_content(NtfsRecord::deleted(&file.name), &file);
        let number = volume.add(record);
        let record_at = VOLUME_AT + volume.offset_of(number);
        let volume = volume.into_bytes();
        let image = Disk::zeroed(2 * VOLUME_AT + volume.len()).with(VOLUME_AT, &volume);
        let place = VOLUME_AT..VOLUME_AT + volume.len();
        (layout, place, image.into_bytes(), file, record_at)
    })
}

/// What the deleted file of a volume that begins at [`VOLUME_AT`] comes back as.
fn on_medium(file: &FilePlan, record_at: usize) -> KnownFile {
    let extents = file.parts.iter().map(|&(at, len)| {
        let at = ByteOffset::new((VOLUME_AT + at) as u64);
        ByteRange::new(at, len as u64)
    });
    let size = file.content.len() as u64;
    ntfs_file(&file.name, record_at, size, extents.collect())
}

#[test]
fn a_deleted_ntfs_file_comes_back_from_a_volume_of_any_layout() {
    for (layout, place, image, file, record_at) in ntfs_layouts() {
        let mut src = Cursor::new(&image);
        // The copy of the boot sector is as good as the first.
        for anchor in [place.start, place.end - layout.sector] {
            let anchor = ByteOffset::new(anchor as u64);
            let mut fs = Ntfs::locate(&mut src, anchor).expect("an NTFS volume");

            let start = ByteOffset::new(place.start as u64);
            let counted = (place.len() - layout.sector) as u64;
            assert_eq!(fs.volume().range, ByteRange::new(start, counted));
            assert_eq!(fs.volume().allocation_bytes, layout.cluster as u64);
            let expected = on_medium(&file, record_at);
            assert_eq!(held(&image, &expected.extents), file.content);
            let folders = &mut FolderCatalog::default();
            let found = fs.recover_deleted(&mut src, &[], folders);
            assert_eq!(found.deleted, [expected]);
        }
    }
}

/// The volumes in `image` that are found by their tables, but for those that are
/// `known`.
fn by_tables(image: &[u8], known: &[&Ntfs]) -> Vec<Ntfs> {
    Ntfs::from_tables(&mut Cursor::new(image), &residue(image).ntfs_tables, known)
}

#[test]
fn a_volume_that_lost_both_boot_sectors_is_found_by_its_table() {
    for (layout, place, image, file, record_at) in ntfs_layouts() {
        let mut image = image;
        image[place.start..place.start + SECTOR].fill(0);
        image[place.end - layout.sector..place.end].fill(0);
        let first = usize::try_from(layout.table[0].0).expect("a small number") * layout.cluster;
        let mirror = place.len() - layout.cluster - (4 * layout.record).max(layout.cluster);
        // The first records are in two places, and either can be gone too.
        for gone in [None, Some(first), Some(mirror)] {
            let mut image = image.clone();
            if let Some(at) = gone {
                image[place.start + at..][..4 * layout.record].fill(0);
            }

            let mut found = by_tables(&image, &[]);

            assert_eq!(found.len(), 1, "{layout:?}, without {gone:?}");
            let volume = found[0].volume();
            let start = ByteOffset::new(place.start as u64);
            assert_eq!(volume.range, ByteRange::new(start, place.len() as u64));
            assert_eq!(volume.allocation_bytes, layout.cluster as u64);
            let (src, folders) = (&mut Cursor::new(&image), &mut FolderCatalog::default());
            let files = found[0].recover_deleted(src, &[], folders);
            assert_eq!(files.deleted, [on_medium(&file, record_at)]);
        }
    }
}

#[test]
fn the_size_of_a_cluster_is_known_where_the_table_does_not_say_it() {
    // The first record of the table has the bytes of all of its clusters, and
    // the list of half of them. Divided, these give twice what a cluster has.
    let layout = NtfsLayout {
        table: vec![(4, 4), (40, 4)],
        ..NtfsLayout::default()
    };
    let size = 8 * NTFS_CLUSTER as u64;
    let mut volume = NtfsVolume::with_layout(NTFS_VOLUME, layout);
    let first = NtfsRecord::live("$MFT")
        .attribute_list("", &[(0, 0), (4, 15)])
        .stream("", &[(4, 4)], size);
    volume.set(0, first);
    volume.set(
        15,
        NtfsRecord::extension(0).continued_stream("", 4, &[(40, 4)]),
    );
    let file = with_content(NtfsRecord::live("photo.jpg"));
    let number = volume.add(file);
    let mut image = volume.into_bytes();
    image[..SECTOR].fill(0);
    let end = image.len() - SECTOR;
    image[end..].fill(0);

    let mut found = by_tables(&image, &[]);

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].volume().allocation_bytes, NTFS_CLUSTER as u64);
    let (src, folders) = (&mut Cursor::new(&image), &mut FolderCatalog::default());
    let files = found[0].recover_deleted(src, &[], folders);
    let extents = vec![from_cluster(40, NTFS_CLUSTER as u64)];
    let record_at = usize::try_from(number).expect("a small number") * NTFS_RECORD;
    let record_at = 40 * NTFS_CLUSTER + record_at - 4 * NTFS_CLUSTER;
    let size = NTFS_CLUSTER as u64;
    assert_eq!(
        files.existing,
        [ntfs_file("photo.jpg", record_at, size, extents)]
    );
}

/// Where each of `volumes` begins.
fn starts(volumes: &[Ntfs]) -> Vec<u64> {
    let volumes = volumes.iter().map(Ntfs::volume);
    volumes.map(|volume| volume.range.start.get()).collect()
}

#[test]
fn a_former_copy_of_the_first_records_makes_no_volume() {
    // The snapshots of a volume keep what a block of 16 KiB held, and two that
    // follow each other have the record of a file.
    const BLOCK: usize = 16 * NTFS_RECORD;

    let layout = NtfsLayout {
        table: vec![(4, 16)],
        ..NtfsLayout::default()
    };
    let mut volume = NtfsVolume::with_layout(NTFS_VOLUME, layout);
    volume.add(with_content(NtfsRecord::live("photo.jpg")));
    volume.set(40, with_content(NtfsRecord::live("other.jpg")));
    let (table, other) = (volume.offset_of(0), volume.offset_of(40));
    let mut image = volume.into_bytes();
    for (cluster, len) in [(60, BLOCK), (100, 2 * BLOCK), (200, BLOCK)] {
        image.copy_within(table..table + len, cluster * NTFS_CLUSTER);
    }
    let src = &mut Cursor::new(&image);
    let boot = Ntfs::locate(src, ByteOffset::new(0)).expect("an NTFS volume");
    assert_eq!(residue(&image).ntfs_tables.len(), 5);

    // By its boot sector the volume is known, and by the table that has most
    // of the files.
    assert_eq!(by_tables(&image, &[&boot]), []);
    assert_eq!(starts(&by_tables(&image, &[])), [0]);

    // What is left of another table has no file, wherever its volume was.
    for file in [
        NTFS_FIRST_FILE_AT,
        other,
        100 * NTFS_CLUSTER + NTFS_FIRST_FILE_AT - table,
    ] {
        image[file..][..NTFS_RECORD].fill(0);
    }
    assert_eq!(starts(&by_tables(&image, &[])), [0; 0]);
}

#[test]
fn a_table_that_was_moved_is_of_one_volume_with_the_former() {
    let with_table = |cluster, files: &[&str]| {
        let table = vec![(cluster, 8)];
        let layout = NtfsLayout {
            table,
            ..NtfsLayout::default()
        };
        let mut volume = NtfsVolume::with_layout(NTFS_VOLUME, layout);
        for name in files {
            volume.add(with_content(NtfsRecord::live(name)));
        }
        volume.into_bytes()
    };
    let mut image = with_table(40, &["photo.jpg", "later.jpg"]);
    let former = 4 * NTFS_CLUSTER..12 * NTFS_CLUSTER;
    image[former.clone()].copy_from_slice(&with_table(4, &["photo.jpg"])[former]);
    let src = &mut Cursor::new(&image);
    let boot = Ntfs::locate(src, ByteOffset::new(0)).expect("an NTFS volume");

    assert_eq!(by_tables(&image, &[&boot]), []);
    let mut found = by_tables(&image, &[]);

    assert_eq!(starts(&found), [0]);
    let folders = &mut FolderCatalog::default();
    let files = found[0].recover_deleted(src, &[], folders);
    let names = files.existing.iter().map(|file| file.name.as_deref());
    let names: Vec<_> = names.collect();
    assert_eq!(names, [Some("photo.jpg"), Some("later.jpg")]);
}

#[test]
fn a_table_whose_runs_outgrew_its_record_is_read_to_its_end() {
    // The rest of the runs is in two other records, the second of which lies in
    // the piece that the first one gives.
    let layout = NtfsLayout {
        table: vec![(4, 4), (40, 4), (60, 4)],
        ..NtfsLayout::default()
    };
    let size = 12 * NTFS_CLUSTER as u64;
    let mut volume = NtfsVolume::with_layout(NTFS_VOLUME, layout);
    let first = NtfsRecord::live("$MFT")
        .attribute_list("", &[(0, 0), (4, 15), (8, 26)])
        .stream("", &[(4, 4)], size);
    volume.set(0, first);
    volume.set(
        15,
        NtfsRecord::extension(0).continued_stream("", 4, &[(40, 4)]),
    );
    volume.set(
        26,
        NtfsRecord::extension(0).continued_stream("", 8, &[(60, 4)]),
    );
    volume.set(
        40,
        NtfsRecord::deleted("late.jpg").stream("", &[(100, 1)], 4000),
    );
    let record_at = volume.offset_of(40);

    let found = from_ntfs(&volume.into_bytes());

    let extents = vec![from_cluster(100, 4000)];
    assert_eq!(found, [ntfs_file("late.jpg", record_at, 4000, extents)]);
}

#[test]
fn a_volume_whose_first_record_is_gone_is_read_through_the_mirror() {
    let file = FilePlan::new("evidence.jpg", 50 * NTFS_CLUSTER, 9000);
    let mut image = ntfs_volume(NTFS_VOLUME, &file);
    let expected = ntfs_file(&file.name, NTFS_FIRST_FILE_AT, 9000, expect_extents(&file));
    let table = 4 * NTFS_CLUSTER..4 * NTFS_CLUSTER + NTFS_RECORD;
    image[table.clone()].fill(0);
    assert_eq!(from_ntfs(&image), slice::from_ref(&expected));

    // With neither, a record that is there still shows that the volume is one.
    // Nothing says which records are its own, and all are resolved against it.
    let bitmap = table.start + 6 * NTFS_RECORD;
    image.copy_within(bitmap..bitmap + NTFS_RECORD, table.start);
    let mirror = image.len() - 2 * NTFS_CLUSTER;
    image[mirror..mirror + NTFS_CLUSTER].fill(0);
    assert_eq!(from_ntfs(&image), []);
    let start = ByteOffset::new(0);
    let fs = Ntfs::locate(&mut Cursor::new(&image), start).expect("an NTFS volume");
    let (found, _) = orphans(&image, NTFS_FIRST_FILE_AT..image.len());
    let (found, layout) = (found.into_iter(), fs.volume().layout());
    let found: Vec<_> = found
        .map(|orphan| orphan.into_file(Some(layout), &mut FolderCatalog::default()))
        .collect();
    assert_eq!(found, [expected]);
}

#[test]
fn a_boot_sector_with_no_volume_behind_it_locates_none() {
    // A terabyte holds many sectors that look like a boot sector and describe
    // no volume. Kept, one costs the walk of an `$MFT` of noise, and orphaned
    // records would be placed by it.
    let boot = &NtfsVolume::new(NTFS_VOLUME).into_bytes()[..SECTOR];
    let stray = ByteOffset::new(1 << 20);
    let image = Disk::zeroed(4 << 20).with(1 << 20, boot).into_bytes();

    assert!(Ntfs::from_boot_sector(boot, stray).is_some());
    assert_eq!(Ntfs::locate(&mut Cursor::new(&image), stray), None);
}

#[test]
fn an_ntfs_file_ends_where_its_own_bytes_do() {
    let cluster = NTFS_CLUSTER as u64;
    let size = 20 * cluster;
    let deleted = || NtfsRecord::deleted("photo.jpg");
    for (record, len) in [
        // Room was made for all of it, and a part was written.
        (
            deleted().stream("", &[(40, 20)], size).initialized_to(5000),
            5000,
        ),
        // What the last run holds is three clusters into the file, not one.
        (
            deleted().stream("", &[(40, 1), (NTFS_HOLE, 2), (41, 17)], size),
            cluster,
        ),
        // Sixteen clusters are as they are, and four compressed to three.
        (
            deleted()
                .stream("", &[(40, 16), (56, 3), (NTFS_HOLE, 13)], size)
                .compressed(),
            16 * cluster,
        ),
    ] {
        let mut volume = NtfsVolume::new(NTFS_VOLUME);
        volume.add(record);

        let found = from_ntfs(&volume.into_bytes());

        // The size says that more is missing.
        let extents = vec![from_cluster(40, len)];
        assert_eq!(
            found,
            [ntfs_file("photo.jpg", NTFS_FIRST_FILE_AT, size, extents)]
        );
    }
}

#[test]
fn what_an_ntfs_file_wrote_is_in_use() {
    let cluster = NTFS_CLUSTER as u64;
    let live = NtfsRecord::live;
    let mut volume = NtfsVolume::new(NTFS_VOLUME);
    for record in [
        // Nothing was written yet to the last of these.
        live("half.jpg")
            .stream("", &[(40, 4)], 4 * cluster)
            .initialized_to(3 * cluster),
        live("holed.jpg").stream("", &[(50, 1), (NTFS_HOLE, 2), (60, 1)], 4 * cluster),
        // Three clusters hold what sixteen would.
        live("packed.txt")
            .stream("", &[(70, 3), (NTFS_HOLE, 13)], 16 * cluster)
            .compressed(),
        // Its own record holds it.
        live("small.txt").attribute(0x80, &[7; 200]),
        NtfsRecord::deleted("gone.jpg").stream("", &[(80, 2)], 2 * cluster),
    ] {
        volume.add(record);
    }
    let image = volume.into_bytes();

    let used = units_in_use(&ntfs_files(&image), NTFS_CLUSTER, &image);

    // The third is `$Bitmap`, and `$MFTMirr` is the last but one. Three clusters
    // of the `$MFT` begin with the record of a file.
    let mirror = NTFS_VOLUME / NTFS_CLUSTER - 2;
    assert_eq!(used, [3, 4, 6, 10, 40, 41, 42, 50, 60, 70, 71, 72, mirror]);
}

#[test]
fn content_in_a_record_is_put_together_from_where_its_bytes_are() {
    // A small file lies in its record, whose update sequence has the last two
    // bytes of every sector.
    let content: Vec<u8> = (0..600_u32).map(|i| (i % 251) as u8).collect();
    let mut volume = NtfsVolume::new(NTFS_VOLUME);
    volume.add(NtfsRecord::deleted("small.png").attribute(0x80, &content));
    let image = volume.into_bytes();
    let record = &image[NTFS_FIRST_FILE_AT..NTFS_FIRST_FILE_AT + NTFS_RECORD];
    let mut windows = record.windows(100);
    let begins = windows.position(|bytes| *bytes == content[..100]);
    let begins = begins.expect("the record has the content");

    // From where it was put, and from the last byte of a sector on.
    for skip in [0, SECTOR - 1 - begins] {
        let content = &content[skip..];
        let len = u32::try_from(content.len()).expect("fits a record");
        let at = u16::try_from(24 + skip).expect("fits a record");
        let attribute = NTFS_FIRST_FILE_AT + begins - 24;
        let image = with_bytes(&image, attribute + 16, &len.to_le_bytes());
        let image = with_bytes(&image, attribute + 20, &at.to_le_bytes());

        let found = from_ntfs(&image);

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].size, u64::from(len));
        assert_eq!(held(&image, &found[0].extents), content);
    }
}

#[test]
fn a_file_is_called_by_its_long_name() {
    // Windows makes an alias for programs that know no long names. Which of the
    // two comes first in the record differs.
    let long = ntfs_file_name("holiday at sea.jpg", NTFS_CREATED, 0);
    let mut alias = ntfs_file_name("HOLIDA~1.JPG", NTFS_CREATED, 0);
    alias[65] = 2;
    for (names, expected) in [
        (vec![&alias, &long], "holiday at sea.jpg"),
        (vec![&long, &alias], "holiday at sea.jpg"),
        (vec![&alias], "HOLIDA~1.JPG"),
    ] {
        let mut record = NtfsRecord::deleted("");
        for name in names {
            record = record.attribute(0x30, name);
        }
        let mut volume = NtfsVolume::new(NTFS_VOLUME);
        volume.add(record);

        let found = from_ntfs(&volume.into_bytes());

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name.as_deref(), Some(expected));
    }
}

#[test]
fn a_file_whose_runs_outgrew_its_record_is_read_from_the_others() {
    let cluster = NTFS_CLUSTER as u64;
    let size = 4 * cluster;
    let deleted = || NtfsRecord::deleted("scattered.jpg");
    let first = |record: NtfsRecord| record.stream("", &[(40, 1)], size);
    let part = |base, from| NtfsRecord::extension(base).continued_stream("", from, &[(60, 2)]);
    let last = NtfsRecord::extension(NTFS_FIRST_FILE).continued_stream("", 3, &[(50, 1)]);
    let whole = [(40, 1), (60, 2), (50, 1)];

    for (own, list, second, expected) in [
        (true, [(0, 24), (1, 25), (3, 26)], part(24, 1), &whole[..]),
        // The record of the file has the list alone.
        (false, [(0, 27), (1, 25), (3, 26)], part(24, 1), &whole),
        // Another file has the second record by now, or it has another part.
        (true, [(0, 24), (1, 25), (3, 26)], part(9, 1), &whole[..1]),
        (true, [(0, 24), (1, 25), (3, 26)], part(24, 2), &whole[..1]),
    ] {
        let mut volume = NtfsVolume::new(NTFS_VOLUME);
        let base = deleted().attribute_list("", &list);
        volume.add(if own { first(base) } else { base });
        volume.add(second);
        volume.add(last.clone());
        volume.add(first(NtfsRecord::extension(NTFS_FIRST_FILE)));

        let found = from_ntfs(&volume.into_bytes());

        let extents = expected.iter();
        let extents = extents.map(|&(at, count)| from_cluster(at, count * cluster));
        let expected = ntfs_file("scattered.jpg", NTFS_FIRST_FILE_AT, size, extents.collect());
        assert_eq!(found, [expected]);
    }
}

#[test]
fn a_record_of_no_deleted_file_is_not_reported() {
    let stream = |record: NtfsRecord| record.stream("", &[(40, 1)], 4096);
    let mut volume = NtfsVolume::new(NTFS_VOLUME);
    // A file that exists, a folder, a record made for a file that never came,
    // one of a file that nothing is left of, and a part of another record.
    volume.add(stream(NtfsRecord::live("live.jpg")));
    volume.add(NtfsRecord::deleted("DCIM").as_folder());
    volume.add(NtfsRecord::extension(0));
    volume.add(NtfsRecord::deleted(""));
    volume.add(stream(NtfsRecord::extension(NTFS_FIRST_FILE)));
    // This one lost no more than its name.
    let number = volume.add(stream(NtfsRecord::deleted("")));
    let record_at = volume.offset_of(number);
    let mut image = volume.into_bytes();

    let expected = ntfs_file("", record_at, 4096, vec![from_cluster(40, 4096)]);
    assert_eq!(from_ntfs(&image), slice::from_ref(&expected));

    // The same holds of the records of a volume that is gone, and with it went
    // the file that existed.
    let boot = image[..SECTOR].to_vec();
    image[..5 * NTFS_CLUSTER].fill(0);
    let fs = Ntfs::from_boot_sector(&boot, ByteOffset::new(0)).expect("a boot sector");
    let mirror = image.len() - 2 * NTFS_CLUSTER;
    let (found, census) = orphans(&image, NTFS_FIRST_FILE_AT..mirror);
    let (found, layout) = (found.into_iter(), fs.volume().layout());
    let found: Vec<_> = found
        .map(|orphan| orphan.into_file(Some(layout), &mut FolderCatalog::default()))
        .collect();
    let existed = ntfs_file(
        "live.jpg",
        NTFS_FIRST_FILE_AT,
        4096,
        expected.extents.clone(),
    );
    assert_eq!(found, [existed, expected]);
    assert_eq!((census.valid, census.in_use), (6, 1));
}

/// Adds the file of a change journal, which begins with a hole as those of
/// Windows do, and whose entries lie in `runs`.
fn add_journal(volume: &mut NtfsVolume, runs: &[(u64, u64)], len: usize) {
    let hole = (NTFS_HOLE, 1000);
    let runs: Vec<_> = [&[hole], runs].concat();
    let size = 1000 * NTFS_CLUSTER + len;
    volume.add(NtfsRecord::live("$UsnJrnl").stream("$J", &runs, size as u64));
}

/// The names of deleted files that the change journal in `src` has.
fn journaled<R: Read + Seek>(mut src: R) -> Vec<String> {
    let fs = Ntfs::locate(&mut src, ByteOffset::new(0)).expect("an NTFS volume");
    let deletions = fs.change_journal(&mut src).into_iter();
    deletions.map(|deletion| deletion.name).collect()
}

#[test]
fn a_change_journal_is_read_wherever_it_lies() {
    // The entry of a file that got a new name, which is no deletion.
    const RENAMED: u64 = 50;
    let name = |index: u64| format!("file-{index:04}.jpg");
    let entry = |index: u64| {
        let mut entry = usn_deletion(&name(index), index, NTFS_DELETED);
        if index == RENAMED {
            entry[40..44].copy_from_slice(&0x8000_2000_u32.to_le_bytes());
        }
        entry
    };
    let names = |indexes: Range<u64>| -> Vec<String> {
        indexes.filter(|&i| i != RENAMED).map(name).collect()
    };
    let journal: Vec<u8> = (0..100).flat_map(entry).collect();
    assert!(journal.len() > 2 * NTFS_CLUSTER);
    assert_eq!(journal.len() % 100, 0, "all entries are alike");

    // In two pieces, not in the order of the medium.
    let mut volume = NtfsVolume::new(NTFS_VOLUME);
    let (start, rest) = journal.split_at(NTFS_CLUSTER);
    let runs = [volume.write(90, start), volume.write(80, rest)];
    add_journal(&mut volume, &runs, journal.len());
    let image = volume.into_bytes();
    assert_eq!(journaled(Cursor::new(&image)), names(0..100));

    // A sector that does not read costs the entries it holds a part of.
    let bad = 90 * NTFS_CLUSTER + SECTOR;
    let len = (journal.len() / 100) as u64;
    let lost = SECTOR as u64 / len..(2 * SECTOR as u64).div_ceil(len);
    let kept = [names(0..lost.start), names(lost.end..100)].concat();
    assert_eq!(journaled(Damaged::at(&image, bad)), kept);

    // More than is read of any, which is the end of it.
    let mut volume = NtfsVolume::new(68 << 20);
    let filled = [entry(0), vec![0; 64 << 20], journal.clone()].concat();
    let run = volume.write(100, &filled);
    add_journal(&mut volume, &[run], filled.len());
    assert_eq!(journaled(Cursor::new(volume.into_bytes())), names(0..100));

    // Its runs go on in another record.
    let mut volume = NtfsVolume::new(NTFS_VOLUME);
    let runs = [volume.write(80, start), volume.write(90, rest)];
    let size = journal.len() as u64;
    let record = NtfsRecord::live("$UsnJrnl").attribute_list("$J", &[(0, 24), (1, 25)]);
    volume.add(record.stream("$J", &runs[..1], size));
    volume.add(NtfsRecord::extension(24).continued_stream("$J", 1, &runs[1..]));
    assert_eq!(journaled(Cursor::new(volume.into_bytes())), names(0..100));

    // From the middle of an entry on, which is where a long one is cut. What
    // comes first there is the number 96, which could be the length of one.
    let found = ntfs::usn_deletions(&journal[96 * journal.len() / 100 + 8..]);
    let expected = [97, 98, 99].map(|record| ntfs::UsnDeletion {
        name: name(record),
        folder: FileReference::new(5, 1),
        record,
        timestamp: Some(windows_time(NTFS_DELETED)),
    });
    assert_eq!(found, expected);
}

#[test]
fn a_deletion_is_that_of_the_last_file_a_record_had() {
    let photo = "photo.jpg";
    let later = NTFS_DELETED + 1;
    for (own, entries, name, deleted) in [
        (
            photo,
            vec![(photo, NTFS_DELETED)],
            photo,
            Some(NTFS_DELETED),
        ),
        (
            photo,
            vec![(photo, NTFS_DELETED), (photo, later)],
            photo,
            Some(later),
        ),
        // Of files that had the record before.
        (photo, vec![(photo, NTFS_CREATED)], photo, None),
        (photo, vec![("other.txt", NTFS_DELETED)], photo, None),
        (
            photo,
            vec![(photo, NTFS_DELETED), ("other.txt", later)],
            photo,
            None,
        ),
        ("", vec![("other.txt", NTFS_CREATED)], "", None),
        // A record can lose its name.
        ("", vec![(photo, NTFS_DELETED)], photo, Some(NTFS_DELETED)),
        (photo, vec![], photo, None),
    ] {
        let mut volume = NtfsVolume::new(NTFS_VOLUME);
        let number = volume.add(NtfsRecord::deleted(own).stream("", &[(40, 1)], 4096));
        let entries = entries.iter();
        let journal: Vec<u8> = entries
            .flat_map(|&(name, time)| usn_deletion(name, number, time))
            .collect();
        let run = volume.write(80, &journal);
        add_journal(&mut volume, &[run], journal.len());

        let found = from_ntfs(&volume.into_bytes());

        let extents = vec![from_cluster(40, 4096)];
        let mut expected = ntfs_file(name, NTFS_FIRST_FILE_AT, 4096, extents);
        expected.timestamps.deleted = deleted.map(windows_time);
        assert_eq!(found, [expected]);
    }
}

#[test]
fn an_index_still_has_the_names_that_were_taken_out_of_it() {
    let entries = ["a.jpg", "b.jpg", "c.jpg"].map(|name| ntfs_file_name(name, NTFS_CREATED, 9000));
    let entries: Vec<_> = (26..).zip(entries).collect();
    let at = ByteOffset::new(1 << 20);
    for (removed, expected) in [
        (
            &[][..],
            &[
                ("a.jpg", Some(26)),
                ("b.jpg", Some(27)),
                ("c.jpg", Some(28)),
            ][..],
        ),
        // The mark of the end took the header of the last one, and its number.
        (
            &[28],
            &[("a.jpg", Some(26)), ("b.jpg", Some(27)), ("c.jpg", None)],
        ),
        // What was behind the one removed moved, and is there twice.
        (
            &[26],
            &[("b.jpg", Some(27)), ("c.jpg", Some(28)), ("c.jpg", None)],
        ),
        (
            &[26, 27],
            &[("c.jpg", Some(28)), ("c.jpg", None), ("c.jpg", None)],
        ),
    ] {
        let index = ntfs_index_buffer(&entries, removed);
        let found = ntfs::index_entries(&index, at);

        let names: Vec<_> = found
            .iter()
            .map(|entry| {
                (
                    entry.name.name.as_str(),
                    entry.record.map(FileReference::number),
                )
            })
            .collect();
        assert_eq!(names, expected, "{removed:?} removed");
        for entry in &found {
            let name = &entry.name;
            assert_eq!(name.timestamps.created, Some(windows_time(NTFS_CREATED)));
            assert_eq!(
                (name.size, name.is_alias, name.is_folder),
                (9000, false, false)
            );
            // The header is 16 bytes, unless it is not of this entry any more.
            let header = if entry.record.is_some() { 16 } else { 0 };
            let skip = usize::try_from(entry.at.get() - at.get()).expect("within the buffer");
            let units = &index[skip + header + 66..];
            let first = u16::from_le_bytes([units[0], units[1]]);
            assert_eq!(char::from_u32(first.into()), name.name.chars().next());
        }
    }

    // Lengths that do not fit its name are something else's, and so is the
    // number beside them. The next entry is not where they say.
    let first = 64;
    let index = with_bytes(
        &ntfs_index_buffer(&entries, &[]),
        first + 8,
        &400_u16.to_le_bytes(),
    );
    let index = with_bytes(&index, first + 10, &300_u16.to_le_bytes());
    let found = ntfs::index_entries(&index, at).into_iter();
    let records: Vec<_> = found
        .map(|entry| entry.record.map(FileReference::number))
        .collect();
    assert_eq!(records, [None, Some(27), Some(28)]);
}

#[test]
fn a_name_without_a_record_has_to_state_a_time_that_can_be_true() {
    // Text reads as names of files as well, and as times of long ago.
    const DAY: u64 = 24 * 60 * 60 * 10_000_000;
    let (year_1980, year_2100) = (138_426 * DAY, 182_256 * DAY);
    for (created, is_one) in [
        (year_1980 - 1, false),
        (year_1980, true),
        (year_2100 - 1, true),
        (year_2100, false),
    ] {
        let entries = [(26, ntfs_file_name("a.jpg", created, 9000))];
        for (removed, expected) in [(&[][..], true), (&[26], is_one)] {
            let index = ntfs_index_buffer(&entries, removed);
            let found = ntfs::index_entries(&index, ByteOffset::new(0));
            assert_eq!(found.len(), usize::from(expected), "{created}, {removed:?}");
        }
    }
}

/// A record with a cluster of content.
fn with_content(record: NtfsRecord) -> NtfsRecord {
    record.stream("", &[(40, 1)], NTFS_CLUSTER as u64)
}

#[test]
fn a_record_of_a_later_table_is_none_of_the_one_it_lies_in() {
    // A later volume put its table where this one had the end of its own.
    let mut volume = NtfsVolume::new(NTFS_VOLUME);
    volume.add(with_content(NtfsRecord::live("first.jpg")));
    let second = volume.add(with_content(NtfsRecord::live("second.jpg")));
    let at = volume.offset_of(second);
    let image = volume.into_bytes();
    let of_today = || with_content(NtfsRecord::live("today.jpg"));
    let names = |record: NtfsRecord, number| {
        let mut image = image.clone();
        let record = record.into_bytes(number, NTFS_RECORD);
        image[at..at + NTFS_RECORD].copy_from_slice(&record);
        let lost = ntfs_files(&image).existing.into_iter();
        lost.filter_map(|file| file.name).collect::<Vec<_>>()
    };

    assert_eq!(names(of_today(), 31), ["first.jpg"]);
    // Many a record states no number, and then it is the one of its place.
    let unnumbered = names(of_today().without_record_number(), 31);
    assert_eq!(unnumbered, ["first.jpg", "today.jpg"]);
}

#[test]
fn a_volume_that_was_made_smaller_has_its_files_still() {
    // Where it ended before is a copy of its boot sector, which says so and
    // leads to the table that it has now.
    let mut volume = NtfsVolume::new(NTFS_VOLUME);
    volume.add(with_content(NtfsRecord::live("photo.jpg")));
    let mut image = volume.into_bytes();
    let counted = 2 * NTFS_VOLUME - SECTOR;
    let mut boot = image[..SECTOR].to_vec();
    boot[40..48].copy_from_slice(&((counted / SECTOR) as u64).to_le_bytes());
    image.resize(counted, 0);
    image.extend(boot);
    let src = &mut Cursor::new(&image);
    let [now, mut before] = [0, counted].map(|anchor| {
        let anchor = ByteOffset::new(anchor as u64);
        Ntfs::locate(src, anchor).expect("an NTFS volume")
    });
    let layout = before.volume();
    assert_eq!(layout.range.len, counted as u64);
    let folders = &mut FolderCatalog::default();
    let files = before.recover_deleted(src, &[], folders);
    assert_eq!(files.existing.len(), 1);

    before.release_shared_table(&now);

    let files = before.recover_deleted(src, &[], folders);
    assert_eq!((files.existing, files.deleted), (Vec::new(), Vec::new()));
    // Records of before can still be resolved by it.
    assert_eq!(before.volume(), layout);
}

#[test]
fn a_former_copy_of_a_record_is_told_from_an_orphan() {
    let mut volume = NtfsVolume::new(NTFS_VOLUME);
    let number = volume.add(with_content(NtfsRecord::live("photo.jpg")));
    let image = volume.into_bytes();
    let src = &mut Cursor::new(&image);
    let mut fs = Ntfs::locate(src, ByteOffset::new(0)).expect("an NTFS volume");
    fs.recover_deleted(src, &[], &mut FolderCatalog::default());
    let is_copy = |record: NtfsRecord, number| {
        let record = record.into_bytes(number, NTFS_RECORD);
        let (found, _) = orphans(&record, 0..NTFS_RECORD);
        found[0].is_copy_in(&fs)
    };
    // It was deleted since, or the copy is of a time when it was.
    let photo = || with_content(NtfsRecord::deleted("photo.jpg"));

    assert!(is_copy(photo(), number));
    assert!(!is_copy(photo().created_at(NTFS_CREATED + 1), number));
    assert!(!is_copy(photo(), number + 1));
    assert!(!is_copy(photo().without_record_number(), number));
}

#[test]
fn an_ntfs_file_is_in_the_folder_that_its_reference_is_of() {
    let after = NTFS_DELETED..NTFS_DELETED + 1;
    for (folder, count, expected) in [
        (NtfsRecord::live("there"), 1, Some("/there")),
        // Windows counts a file when it is deleted, and one driver of Linux when
        // another gets the record.
        (NtfsRecord::deleted("by Windows"), 2, Some("/by Windows")),
        (NtfsRecord::deleted("by Linux"), 1, Some("/by Linux")),
        // Another folder has had the record since.
        (NtfsRecord::live("later"), 2, None),
        (NtfsRecord::deleted("later"), 3, None),
        (NtfsRecord::deleted("later").with_times(after), 2, None),
    ] {
        let mut volume = NtfsVolume::new(NTFS_VOLUME);
        let number = volume.add(folder.as_folder().with_sequence_number(count));
        let file = NtfsRecord::deleted("photo.jpg").in_folder(ntfs_reference(number, 1));
        volume.add(with_content(file));
        let found = from_ntfs(&volume.into_bytes());
        assert_eq!(folder_of(&found, "photo.jpg"), expected, "{count} files");
    }
}

#[test]
fn the_table_that_has_an_ntfs_file_knows_its_folder_best() {
    let mut volume = NtfsVolume::new(NTFS_VOLUME);
    volume.set(30, NtfsRecord::live("there").as_folder());
    let photo = NtfsRecord::deleted("photo.jpg").in_folder(ntfs_reference(30, 1));
    volume.add(with_content(photo));
    let image = volume.into_bytes();
    let src = &mut Cursor::new(&image);
    let mut fs = Ntfs::locate(src, ByteOffset::new(0)).expect("an NTFS volume");
    let times = NTFS_CREATED + 1..NTFS_DELETED;
    let other = ntfs_folder_name(ntfs_reference(5, 1), "elsewhere", times);
    let entries = index_of(&[(30, other)], &[]);
    let mut folders = FolderCatalog::from_index_entries(&entries);

    let files = fs.recover_deleted(src, &[], &mut folders);

    assert_eq!(folder_of(&files.deleted, "photo.jpg"), Some("/there"));
    // A file outside of the table can have been in it as well. Now there are two
    // that it can have been in.
    assert_eq!(orphan_folder(&mut folders, 1..2), None);
    let folders = &mut FolderCatalog::default();
    fs.recover_deleted(src, &[], folders);
    assert_eq!(orphan_folder(folders, 1..2).as_deref(), Some("/there"));
}

/// The entries of a directory index with these records and names.
fn index_of(entries: &[(u64, Vec<u8>)], removed: &[u64]) -> Vec<ntfs::IndexEntry> {
    ntfs::index_entries(&ntfs_index_buffer(entries, removed), ByteOffset::new(0))
}

/// `hours` after the files of the NTFS fixtures were made.
const fn ntfs_hour(hours: u64) -> u64 {
    NTFS_CREATED + hours * 36_000_000_000
}

/// Which of `folders` had a file that was in the first with the record 30, and was
/// there at these hours.
fn orphan_folder(folders: &mut FolderCatalog<'_>, hours: Range<u64>) -> Option<String> {
    let times = ntfs_hour(hours.start)..ntfs_hour(hours.end);
    let record = NtfsRecord::live("photo.jpg").in_folder(ntfs_reference(30, 1));
    let record = with_content(record.with_times(times)).into_bytes(40, NTFS_RECORD);
    let (mut found, _) = orphans(&record, 0..NTFS_RECORD);
    let layout = Layout {
        start: ByteOffset::new(0),
        cluster_bytes: NTFS_CLUSTER as u64,
    };
    let file = found.remove(0).into_file(Some(layout), folders);
    file.folder.as_deref().map(str::to_owned)
}

#[test]
fn a_sweep_keeps_the_folders_and_the_pictures_that_an_index_names() {
    let file = |name| ntfs_file_name(name, NTFS_CREATED, 9);
    let folder = ntfs_folder_name(
        ntfs_reference(5, 1),
        "Pictures.old",
        NTFS_CREATED..NTFS_WRITTEN,
    );
    let entries = [
        (30, file("beach.JPG")),
        (31, file("notes.txt")),
        (32, folder),
        (33, file("jpg")),
        (34, file("party.avi")),
    ];
    let found = residue(&ntfs_index_buffer(&entries, &[])).ntfs_index_entries;
    let names = found.iter().map(|entry| entry.name.name.as_str());
    let expected = ["beach.JPG", "Pictures.old", "party.avi"];
    assert_eq!(names.collect::<Vec<_>>(), expected);
}

#[test]
fn a_folder_known_from_elsewhere_was_there_when_the_file_was() {
    // Every volume that a disk had gave the same references. Here two of them had
    // one after the other, and each a folder with the same.
    let folder = |within, name: &str, hours: Range<u64>| {
        let times = ntfs_hour(hours.start)..ntfs_hour(hours.end);
        ntfs_folder_name(ntfs_reference(within, 1), name, times)
    };
    let entries = |second| {
        let volumes = [folder(5, "Album", 0..10), second];
        let entries = volumes.map(|folder| index_of(&[(30, folder)], &[]));
        entries.concat()
    };
    for (hours, expected) in [
        (1..2, Some("/Album")),
        (20..21, Some("/Cache")),
        // A file can be moved there long after it was made, but not from one
        // volume to another.
        (12..25, Some("/Cache")),
        (5..25, None),
        // Neither was there.
        (12..15, None),
        (31..40, None),
    ] {
        let entries = entries(folder(5, "Cache", 20..30));
        let found = orphan_folder(
            &mut FolderCatalog::from_index_entries(&entries),
            hours.clone(),
        );
        assert_eq!(found.as_deref(), expected, "{hours:?}");
    }
    // The same folder, which a backup brought back, and one that only has the
    // same name.
    for (within, expected) in [(5, Some("/Album")), (28, None)] {
        let entries = entries(folder(within, "Album", 20..30));
        let found = orphan_folder(&mut FolderCatalog::from_index_entries(&entries), 5..25);
        assert_eq!(found.as_deref(), expected, "in {within}");
    }
}

#[test]
fn what_an_index_lists_was_there_when_anything_in_it_changed() {
    // An index has the times of a folder from the last time that they were
    // written there.
    let entry = |number, name: &str, hours: u64| {
        let times = ntfs_hour(0)..ntfs_hour(hours);
        (number, ntfs_folder_name(ntfs_reference(5, 1), name, times))
    };
    let long = "a".repeat(70);
    let entries = [
        entry(29, &long, 0),
        entry(31, "2009", 20),
        entry(30, "2008", 1),
    ];
    for (removed, expected) in [
        (&[][..], Some("/2008")),
        // What moves over a long name leaves whole entries behind it.
        (&[29], Some("/2008")),
        (&[29, 30], None),
    ] {
        let entries = index_of(&entries, removed);
        let numbered = entries.iter().filter(|entry| {
            entry.record == Some(FileReference::new(30, 1)) && entry.name.name == "2008"
        });
        assert_eq!(numbered.count(), 1 + usize::from(removed.len() == 1));
        let mut folders = FolderCatalog::from_index_entries(&entries);
        let found = orphan_folder(&mut folders, 5..6);
        assert_eq!(found.as_deref(), expected, "{removed:?} removed");
        // By its own times alone.
        let found = orphan_folder(&mut folders, 1..1);
        assert_eq!(found.as_deref(), Some("/2008"), "{removed:?} removed");
    }
}

#[test]
fn a_folder_is_called_by_its_long_name_and_as_it_was_last() {
    let entry = |name, hours: u64| {
        let times = ntfs_hour(0)..ntfs_hour(hours);
        ntfs_folder_name(ntfs_reference(5, 1), name, times)
    };
    let mut alias = entry("PHOTOS~1", 9);
    alias[65] = 2;
    let index = |name| index_of(&[(30, name)], &[]);
    let names = [entry("Photos", 1), alias, entry("Photos of 2008", 5)];
    let mut names = names.map(index);
    for _ in 0..names.len() {
        names.rotate_left(1);
        let entries = names.concat();
        let found = orphan_folder(&mut FolderCatalog::from_index_entries(&entries), 0..1);
        assert_eq!(found.as_deref(), Some("/Photos of 2008"));
    }
}

#[test]
fn the_folders_above_a_file_are_known_from_wherever_they_are_named() {
    // Its folder is in an index, and the one of that in a record that no table
    // has. That one is in the root, or in another of which nothing is left.
    let year = ntfs_folder_name(ntfs_reference(28, 1), "2008", NTFS_CREATED..NTFS_WRITTEN);
    let year = index_of(&[(30, year)], &[]);
    let photos = |within, count| {
        let record = NtfsRecord::live("Photos").in_folder(ntfs_reference(within, 1));
        record
            .as_folder()
            .with_sequence_number(count)
            .into_bytes(28, NTFS_RECORD)
    };
    for (record, expected) in [
        (photos(5, 1), "/Photos/2008"),
        (photos(27, 1), "Photos/2008"),
        (vec![0; NTFS_RECORD], "2008"),
        // The next folder with that record.
        (photos(5, 2), "2008"),
    ] {
        let mut folders = FolderCatalog::from_index_entries(&year);
        let all = ByteRange::new(ByteOffset::new(0), record.len() as u64);
        let census = &mut ntfs::Census::default();
        ntfs::for_each_orphan(&mut Cursor::new(record), all, census, &mut folders, |_| {
            panic!("a folder is no file")
        });
        let found = orphan_folder(&mut folders, 1..2);
        assert_eq!(found.as_deref(), Some(expected));
    }
}

/// The records in `range` of `image` that describe a file, read as if no table
/// had them, and what the pass counted.
fn orphans(image: &[u8], range: Range<usize>) -> (Vec<FileRecord>, ntfs::Census) {
    let start = ByteOffset::new(range.start as u64);
    let range = ByteRange::new(start, range.len() as u64);
    let (mut found, mut census) = (Vec::new(), ntfs::Census::default());
    let (src, folders) = (&mut Cursor::new(image), &mut FolderCatalog::default());
    ntfs::for_each_orphan(src, range, &mut census, folders, |orphan| {
        found.push(orphan);
    });
    (found, census)
}

/// What the records in `image` say of their files, with no volume to resolve
/// them against.
fn without_a_volume(image: &[u8]) -> Vec<KnownFile> {
    let (found, _) = orphans(image, 0..image.len());
    let folders = &mut FolderCatalog::default();
    let found = found.into_iter();
    found
        .map(|orphan| orphan.into_file(None, folders))
        .collect()
}

#[test]
fn an_orphaned_record_is_resolved_against_a_volume() {
    let file = FilePlan::new("orphan.jpg", 50 * NTFS_CLUSTER, 9000);
    let volume = ntfs_volume(NTFS_VOLUME, &file);
    // Written again where no table is.
    let record = &volume[NTFS_FIRST_FILE_AT..NTFS_FIRST_FILE_AT + NTFS_RECORD];
    let record_at = VOLUME_AT + 100 * NTFS_CLUSTER;
    let image = Disk::zeroed(VOLUME_AT + NTFS_VOLUME)
        .with(VOLUME_AT, &volume)
        .with(record_at, record)
        .into_bytes();
    let start = ByteOffset::new(VOLUME_AT as u64);
    let fs = Ntfs::locate(&mut Cursor::new(&image), start).expect("an NTFS volume");

    let (mut found, census) = orphans(&image, record_at..record_at + NTFS_RECORD);

    let start = ByteOffset::new((VOLUME_AT + file.offset()) as u64);
    let extents = vec![ByteRange::new(start, 9000)];
    assert_eq!(held(&image, &extents), file.content);
    let found = found.pop().expect("the record");
    assert_eq!(
        found.into_file(Some(fs.volume().layout()), &mut FolderCatalog::default()),
        ntfs_file(&file.name, record_at, 9000, extents)
    );
    assert_eq!(census.seen, 1);
    // Those that its table and the mirror of that have are no orphans.
    let tables: Spans = fs.table_ranges().collect();
    let mirror = image.len() - 2 * NTFS_CLUSTER;
    for record in [VOLUME_AT + NTFS_FIRST_FILE_AT, mirror] {
        assert_eq!(&image[record..record + 4], b"FILE");
        assert!(tables.contains(record as u64), "{record}");
    }
    assert!(!tables.contains(record_at as u64));
}

#[test]
fn an_orphan_lies_nowhere_by_a_volume_with_other_clusters() {
    let pieces = |record: NtfsRecord| {
        let record = record.into_bytes(77, NTFS_RECORD);
        let (found, _) = orphans(&record, 0..NTFS_RECORD);
        [NTFS_CLUSTER, 2 * NTFS_CLUSTER].map(|cluster| {
            let layout = Layout {
                start: ByteOffset::new(0),
                cluster_bytes: cluster as u64,
            };
            found[0].extents_in(layout).len()
        })
    };
    let runs = [(40, 2), (50, 2)];
    let photo = || NtfsRecord::live("photo.jpg");

    assert_eq!(pieces(photo().stream("", &runs, 16000)), [2, 0]);
    // The bytes of all clusters are no such size for those of the first part.
    let listed = photo().attribute_list("", &[(0, 77), (4, 78)]);
    assert_eq!(pieces(listed.stream("", &runs, 32000)), [2, 2]);
}

#[test]
fn an_orphaned_record_says_what_it_can_without_a_volume() {
    // A format left the record, and nothing that says where its volume began.
    let size = 6 * NTFS_CLUSTER as u64;
    let record = || {
        // So long that the update sequence has something of it.
        let record = NtfsRecord::deleted("split.jpg").attribute(0x50, &[7; 500]);
        record.stream("", &[(4, 2), (64, 3), (9, 1)], size)
    };
    for record in [
        record().into_bytes(77, NTFS_RECORD),
        record().into_bytes(77, 4 * NTFS_RECORD),
        record().without_record_number().into_bytes(77, NTFS_RECORD),
    ] {
        let record_at = 5 * SECTOR;
        let image = Disk::zeroed(64 * 1024)
            .with(record_at, &record)
            .into_bytes();

        let expected = ntfs_file("split.jpg", record_at, size, Vec::new());
        assert_eq!(without_a_volume(&image), [expected]);
    }
}

#[test]
fn a_record_that_is_not_all_there_is_void() {
    let record = NtfsRecord::deleted("photo.jpg").stream("", &[(4, 1)], 4096);
    let record = record.into_bytes(24, NTFS_RECORD);
    assert_eq!(without_a_volume(&record).len(), 1);

    // Written over from somewhere in it on.
    for keep in (0..NTFS_RECORD - 1).step_by(7) {
        let mut cut = record[..keep].to_vec();
        cut.resize(NTFS_RECORD, 0);
        assert_eq!(without_a_volume(&cut), [], "{keep} bytes are left");
    }
    // Its first attribute says that it is longer than the record.
    let first = usize::from(u16::from_le_bytes([record[20], record[21]]));
    let too_long = with_bytes(&record, first + 4, &0xFFFF_u32.to_le_bytes());
    assert_eq!(without_a_volume(&too_long), []);
}

#[test]
fn a_file_that_was_not_deleted_is_lost_with_its_volume() {
    let record = |record: NtfsRecord, runs| record.stream("", runs, 4096);
    let deleted = record(NtfsRecord::deleted("holiday.JPG"), &[(4, 1), (9, 1)]);
    let live = record(NtfsRecord::live("live.jpg"), &[(20, 1)]);
    let note = record(NtfsRecord::deleted("notes.txt"), &[(30, 1)]);
    let small = NtfsRecord::deleted("small.txt").attribute(0x80, b"held in the record");
    let mut image = Disk::zeroed(64 * 1024);
    let records = [deleted, live, note, small];
    for (at, record) in (0..).step_by(NTFS_RECORD).zip(records) {
        image = image.with(at, &record.into_bytes(24, NTFS_RECORD));
    }
    // One that a later write cut in two.
    let image = image.with(4 * NTFS_RECORD, b"FILE").into_bytes();

    let whole = ByteRange::new(ByteOffset::new(0), image.len() as u64);
    let mut census = ntfs::Census::default();
    // The counts of a second region add to those of the first.
    for pass in 1..=2 {
        let mut found = Vec::new();
        let (src, folders) = (&mut Cursor::new(&image), &mut FolderCatalog::default());
        ntfs::for_each_orphan(src, whole, &mut census, folders, |orphan| {
            found.push(orphan);
        });

        let named = found.iter().map(FileRecord::has_media_name);
        assert_eq!(named.collect::<Vec<_>>(), [true, true, false, false]);
        let expected = ntfs::Census {
            seen: 5 * pass,
            valid: 4 * pass,
            in_use: pass,
            resident: pass,
            non_resident: 3 * pass,
            image_named: 2 * pass,
            runs: [2 * pass, pass, 0, 0, 0, 0, 0, 0],
        };
        assert_eq!(census, expected);
    }
}

#[test]
fn no_debug_impl_ever_renders_a_name_read_off_the_medium() {
    let name = "private-photo.jpg";
    let image = ntfs_volume(NTFS_VOLUME, &FilePlan::new(name, 50 * NTFS_CLUSTER, 2048));
    let planted = FilePlan::new(name, BTRFS_DATA_AT, BTRFS_SECTOR);
    let index = ntfs_index_buffer(&[(1, ntfs_file_name(name, NTFS_CREATED, 1))], &[]);
    let journal = usn_deletion(name, 1, NTFS_DELETED);
    let (orphans, _) = orphans(&image, 0..image.len());
    let lost = LostFile {
        name: name.to_owned(),
        folder: Some(name.into()),
        size: 2048,
        timestamps: Timestamps::default(),
        source_object: None,
    };

    // An orphan says where its record lay, and not even that it has a name.
    let orphan = format!("{:?}", orphans[0]);
    assert!(!orphan.contains("private-photo"), "{orphan}");
    let rendered = [
        format!("{:?}", from_ntfs(&image)[0]),
        format!("{lost:?}"),
        format!("{:?}", ntfs::index_entries(&index, ByteOffset::new(0))[0]),
        format!("{:?}", ntfs::usn_deletions(&journal)[0]),
        format!("{:?}", from_btrfs(&btrfs_volume(BTRFS_VOLUME, &planted))[0]),
    ];
    for output in rendered {
        assert!(output.contains("redacted"), "{output}");
        assert!(!output.contains("private-photo"), "{output}");
    }
}

// ext4

/// An ext4 volume with a deleted file of three blocks.
fn ext4_with_a_deleted_file() -> (Vec<u8>, FilePlan) {
    let file = FilePlan::new("deleted.jpg", 64 * EXT4_BLOCK, 3 * EXT4_BLOCK);
    (ext4_volume(256 * EXT4_BLOCK, &file), file)
}

#[test]
fn ext4_recovers_a_deleted_file_from_the_journal() {
    let (image, file) = ext4_with_a_deleted_file();
    let found = from_ext4(&image);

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
    // Tags of 8, 12, 10, 14 and 16 bytes.
    let (image, file) = ext4_with_a_deleted_file();
    let expected = from_ext4(&image);
    for features in [0x1, 0x3, 0x9, 0xB, 0x11] {
        let image = ext4_volume_with_journal(image.len(), &file, features);
        assert_eq!(from_ext4(&image), expected, "features {features:#x}");
    }
}

#[test]
fn a_journal_goes_on_at_its_start_when_it_reaches_its_end() {
    let (image, _) = ext4_with_a_deleted_file();
    let expected = from_ext4(&image);
    let superblock = EXT4_JOURNAL * EXT4_BLOCK;
    // The last blocks may be kept for fast commits, and are not in the log.
    for kept in [0_u8, 2] {
        let mut image = image.clone();
        image[superblock + 87] = kept;
        let log_blocks = EXT4_JOURNAL_BLOCKS - 1 - usize::from(kept);
        for turned in 1..log_blocks {
            image[superblock + EXT4_BLOCK..][..log_blocks * EXT4_BLOCK].rotate_right(EXT4_BLOCK);
            let found = from_ext4(&image);
            assert_eq!(found, expected, "turned by {turned}, with {kept} kept");
        }
    }
}

#[test]
fn a_transaction_that_was_cut_short_proves_nothing() {
    // The blocks behind its descriptor may be what an earlier transaction left
    // there, and no copies of what the descriptor lists.
    let (image, _) = ext4_with_a_deleted_file();
    let number_at = (EXT4_JOURNAL + 1) * EXT4_BLOCK + 8;
    let cut_short = with_bytes(&image, number_at, &500_u32.to_be_bytes());
    assert_eq!(from_ext4(&cut_short), []);
}

#[test]
fn an_ext4_file_is_deleted_when_the_volume_has_it_no_more() {
    let (image, _) = ext4_with_a_deleted_file();
    let deleted = from_ext4(&image);
    assert_eq!(deleted.len(), 1);

    // The file as it was, in its place.
    let mut existing = image.clone();
    existing.copy_within(
        EXT4_JOURNALED_CREATION_AT..EXT4_JOURNALED_CREATION_AT + 256,
        EXT4_DELETED_FILE_AT,
    );
    assert_eq!(from_ext4(&existing), []);

    // The same inode given out again, which its generation shows.
    let reused = with_bytes(&existing, EXT4_DELETED_FILE_AT + 100, &7_u32.to_le_bytes());
    assert_eq!(from_ext4(&reused), deleted);

    // A volume that was not unmounted: its journal has a deletion that did not
    // get into place yet.
    let superblock = EXT4_JOURNAL * EXT4_BLOCK;
    let first_not_in_place = with_bytes(&existing, superblock + 24, &2_u32.to_be_bytes());
    let dirty = with_bytes(&first_not_in_place, superblock + 28, &1_u32.to_be_bytes());
    assert_eq!(from_ext4(&dirty), deleted);
}

/// The blocks that the ext4 volume in `image` says are in use, each as a whole.
fn ext4_blocks_in_use(image: &[u8]) -> Vec<usize> {
    let files = ext4_files(image, Origin::Current);
    let ends = (EXT4_BLOCK - 1..image.len()).step_by(EXT4_BLOCK);
    let to_the_end = ends.map(|end| files.in_use.contains(end as u64));
    let used = units_in_use(&files, EXT4_BLOCK, image);
    assert_eq!(to_the_end.filter(|is_used| *is_used).count(), used.len());
    used
}

/// The block of the group descriptors.
const EXT4_DESCRIPTORS: usize = 2;

#[test]
fn an_ext4_volume_says_which_of_its_blocks_are_in_use() {
    let (mut image, _) = ext4_with_a_deleted_file();
    mark_ext4_blocks_used(&mut image, &[20..30, 40..41]);
    let used: Vec<usize> = (20..30).chain([40]).collect();
    assert_eq!(ext4_blocks_in_use(&image), used);

    let none: [usize; 0] = [];
    // The descriptor counts other blocks than the bitmap has: one of the two
    // was written over, or is older.
    let bitmap_at = EXT4_BLOCK_BITMAP * EXT4_BLOCK;
    let overwritten = with_bytes(&image, bitmap_at, &0x5A5A_5A5A_u32.to_le_bytes());
    assert_eq!(ext4_blocks_in_use(&overwritten), none);

    // The group says that nobody has written its bitmap.
    let flags_at = EXT4_DESCRIPTORS * EXT4_BLOCK + 18;
    let unwritten = with_bytes(&image, flags_at, &2_u16.to_le_bytes());
    assert_eq!(ext4_blocks_in_use(&unwritten), none);

    // The bitmap has room for a whole group, and marks the blocks behind the end
    // of the volume. They are another's.
    image.resize(2 * image.len(), 0);
    assert_eq!(ext4_blocks_in_use(&image), used);
}

/// A format reserves the tables of every group and writes as much of them as it
/// needs. The rest still has what was there before.
#[test]
fn the_part_of_an_ext4_table_that_nobody_wrote_is_not_in_use() {
    let (mut image, _) = ext4_with_a_deleted_file();
    mark_ext4_blocks_used(&mut image, slice::from_ref(&(1..20)));
    // Of the sixteen inodes, in the blocks from the third on, five were never
    // given out.
    let descriptor = EXT4_DESCRIPTORS * EXT4_BLOCK;
    let image = with_bytes(&image, descriptor + 28, &5_u16.to_le_bytes());
    let used: Vec<usize> = (1..6).chain(7..20).collect();
    assert_eq!(ext4_blocks_in_use(&image), used);

    // The first mount writes zeros there, and says so.
    let zeroed = with_bytes(&image, descriptor + 18, &4_u16.to_le_bytes());
    assert_eq!(ext4_blocks_in_use(&zeroed), (1..20).collect::<Vec<_>>());
}

#[test]
fn the_blocks_in_use_are_those_a_replay_would_leave() {
    let (mut image, _) = ext4_with_a_deleted_file();
    mark_ext4_blocks_used(&mut image, &[20..21, 40..41]);
    let mut newer = image.clone();
    mark_ext4_blocks_used(&mut newer, &[30..31, 50..51]);

    // Of the two copies of the root directory, which each transaction lists
    // second, one becomes the descriptors' and the other the bitmap's.
    for (block, listed_at, copy) in [(EXT4_DESCRIPTORS, 1, 3), (EXT4_BLOCK_BITMAP, 5, 7)] {
        let tag = u32::try_from(block).expect("a small volume");
        let tag_at = (EXT4_JOURNAL + listed_at) * EXT4_BLOCK + 44;
        image = with_bytes(&image, tag_at, &tag.to_be_bytes());
        let newer = &newer[block * EXT4_BLOCK..][..EXT4_BLOCK];
        image[(EXT4_JOURNAL + copy) * EXT4_BLOCK..][..EXT4_BLOCK].copy_from_slice(newer);
    }
    assert_eq!(ext4_blocks_in_use(&image), [20, 40]);

    // The volume was not unmounted, and both transactions wait for a replay.
    for field in [24, 28] {
        let at = EXT4_JOURNAL * EXT4_BLOCK + field;
        image = with_bytes(&image, at, &1_u32.to_be_bytes());
    }
    assert_eq!(ext4_blocks_in_use(&image), [30, 50]);
}

#[test]
fn an_ext4_file_comes_back_as_it_was_last() {
    // The second transaction made the file shorter instead of deleting it.
    let (mut image, file) = ext4_with_a_deleted_file();
    image.copy_within(
        EXT4_JOURNALED_CREATION_AT..EXT4_JOURNALED_CREATION_AT + 256,
        EXT4_JOURNALED_DELETION_AT,
    );
    let shorter: u32 = 2053;
    let size_at = EXT4_JOURNALED_DELETION_AT + 4;
    let found = from_ext4(&with_bytes(&image, size_at, &shorter.to_le_bytes()));

    let [recovered] = found.as_slice() else {
        panic!("expected one file, got {}", found.len());
    };
    let start = ByteOffset::new(file.offset() as u64);
    assert_eq!(recovered.extents, [ByteRange::new(start, shorter.into())]);
}

#[test]
fn an_ext4_file_says_when_it_was_made_written_and_deleted() {
    let at = |seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds));
    let times = |image: &[u8]| from_ext4(image)[0].timestamps;
    let (image, _) = ext4_with_a_deleted_file();
    let expected = Timestamps {
        created: at(1_600_000_000),
        modified: at(1_650_000_000),
        deleted: at(1_700_000_000),
    };
    assert_eq!(times(&image), expected);

    // Two bits of the next field carry a time past 2038.
    let late = with_bytes(
        &image,
        EXT4_JOURNALED_CREATION_AT + 144,
        &(1_u32 << 31).to_le_bytes(),
    );
    let late = with_bytes(
        &late,
        EXT4_JOURNALED_CREATION_AT + 148,
        &1_u32.to_le_bytes(),
    );
    assert_eq!(times(&late).created, at(1 << 31));

    // The inodes of an older file system have no time of creation.
    let older = with_bytes(
        &image,
        EXT4_JOURNALED_CREATION_AT + 128,
        &0_u16.to_le_bytes(),
    );
    assert_eq!(times(&older).created, None);

    // Until the space of the file is free, the field for the time of its
    // deletion holds the number of another inode.
    let unfinished = with_bytes(&image, EXT4_DELETED_FILE_AT + 20, &9_u32.to_le_bytes());
    assert_eq!(times(&unfinished).deleted, expected.deleted);
}

/// Where the journal of an ext4 fixture has the root directory, as the
/// transaction that wrote the file and the one that deleted it left it.
const EXT4_DIRECTORY_AT: [usize; 2] = [
    (EXT4_JOURNAL + 3) * EXT4_BLOCK,
    (EXT4_JOURNAL + 7) * EXT4_BLOCK,
];

/// `image` with a directory in the block at `at` that calls the deleted file
/// `name`.
fn with_ext4_name(image: &[u8], at: usize, name: &str) -> Vec<u8> {
    let mut image = image.to_vec();
    let directory = ext4_directory(&[(2, "."), (2, ".."), (EXT4_DELETED_FILE, name)], |_| false);
    image[at..at + EXT4_BLOCK].copy_from_slice(&directory);
    image
}

/// The name of the only file deleted from the ext4 volume `image`.
fn name_from_ext4(image: &[u8]) -> Option<String> {
    let mut found = from_ext4(image);
    assert_eq!(found.len(), 1);
    found.remove(0).name
}

/// An ext4 volume with a deleted file that one transaction of the journal wrote
/// and another named, the first of them when `named_first`. The second has this
/// `number`.
fn ext4_written_and_named(named_first: bool, number: u32) -> Vec<u8> {
    let (image, _) = ext4_with_a_deleted_file();
    let [first, second] = EXT4_DIRECTORY_AT;
    let ((written, inode_at), named) = if named_first {
        ((second, EXT4_JOURNALED_DELETION_AT), first)
    } else {
        ((first, EXT4_JOURNALED_CREATION_AT), second)
    };

    let mut image = with_ext4_name(&image, named, "férias.jpg");
    image[written..written + EXT4_BLOCK].fill(0xEE);
    image.copy_within(
        EXT4_JOURNALED_CREATION_AT..EXT4_JOURNALED_CREATION_AT + 256,
        inode_at,
    );
    // The first tag was for the inode, and now is for a block of no interest.
    let first_tag = named - 2 * EXT4_BLOCK + 12;
    image = with_bytes(&image, first_tag, &200_u32.to_be_bytes());
    for header in [second - 2 * EXT4_BLOCK, second + EXT4_BLOCK] {
        image = with_bytes(&image, header + 8, &number.to_be_bytes());
    }
    image
}

#[test]
fn an_ext4_file_has_the_last_name_a_directory_gave_it() {
    let (image, file) = ext4_with_a_deleted_file();
    assert_eq!(name_from_ext4(&image), Some(file.name));

    // The second transaction renamed the file, which is gone since.
    let renamed = Some("férias.jpg".to_owned());
    let mut image = with_ext4_name(&image, EXT4_DIRECTORY_AT[1], "férias.jpg");
    image.copy_within(
        EXT4_JOURNALED_CREATION_AT..EXT4_JOURNALED_CREATION_AT + 256,
        EXT4_JOURNALED_DELETION_AT,
    );
    assert_eq!(name_from_ext4(&image), renamed);

    // The inode and the directory changed at different times.
    for named_first in [true, false] {
        let image = ext4_written_and_named(named_first, 2);
        assert_eq!(name_from_ext4(&image), renamed);
    }
}

#[test]
fn an_ext4_name_is_not_given_to_another_file() {
    // The second transaction gave the number to a file that still exists.
    let (image, file) = ext4_with_a_deleted_file();
    let mut image = with_ext4_name(&image, EXT4_DIRECTORY_AT[1], "newer.jpg");
    for at in [EXT4_JOURNALED_DELETION_AT, EXT4_DELETED_FILE_AT] {
        image.copy_within(
            EXT4_JOURNALED_CREATION_AT..EXT4_JOURNALED_CREATION_AT + 256,
            at,
        );
        image = with_bytes(&image, at + 100, &7_u32.to_le_bytes());
    }
    assert_eq!(name_from_ext4(&image), Some(file.name));
    image[EXT4_DIRECTORY_AT[0]..][..EXT4_BLOCK].fill(0xEE);
    assert_eq!(name_from_ext4(&image), None);
}

#[test]
fn an_ext4_name_is_carried_as_far_as_the_log_has_lost_nothing() {
    // Between the first transaction, with the number 1, and the second, the
    // number of the inode may have changed hands.
    let log = (EXT4_JOURNAL + 1) * EXT4_BLOCK;
    for (number, place, carried) in [
        // A mount leaves out two numbers, and goes on behind or at the start.
        (4, 4, true),
        (4, 0, true),
        // Here the log had others in between.
        (4, 5, false),
        (5, 0, false),
    ] {
        for named_first in [true, false] {
            let mut image = ext4_written_and_named(named_first, number);
            match place {
                0 => image[log..log + 8 * EXT4_BLOCK].rotate_left(4 * EXT4_BLOCK),
                5 => image[log + 4 * EXT4_BLOCK..][..5 * EXT4_BLOCK].rotate_right(EXT4_BLOCK),
                _ => {}
            }
            let name = name_from_ext4(&image);
            assert_eq!(name.is_some(), carried, "number {number} at block {place}");
        }
    }
}

#[test]
fn a_block_that_is_no_directory_names_no_file() {
    // The entries of a directory cover its block, one right behind the other.
    // The third is that of the file, behind two of 12 bytes.
    let (image, _) = ext4_with_a_deleted_file();
    let length_at = EXT4_DIRECTORY_AT[0] + 24 + 4;
    let image = with_ext4_name(&image, EXT4_DIRECTORY_AT[0], "a.jpg");
    assert!(name_from_ext4(&image).is_some());
    for wrong in [0_u16, 7, 12, 987, 992, 1004, 0xFFFF] {
        let image = with_bytes(&image, length_at, &wrong.to_le_bytes());
        assert_eq!(name_from_ext4(&image), None, "an entry of {wrong} bytes");
    }

    // The name of the second is longer than the entry.
    let mut image = image;
    image[length_at - 12 + 2] = 5;
    assert_eq!(name_from_ext4(&image), None);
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
    let image = ext4_volume(256 * EXT4_BLOCK, &file);
    let found = from_ext4(&image);

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].extents.len(), 3, "one range per extent entry");
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn ext4_recovers_a_file_whose_extents_outgrew_its_inode() {
    // An inode has room for four extents. A more fragmented file keeps them in
    // a block of its own, which is freed with it. That block is on the volume
    // until something else is written there, and in the journal until the log
    // comes round.
    let parts = [64, 128, 96, 200, 80].map(|block| (block * EXT4_BLOCK, 3 * EXT4_BLOCK));
    let file = FilePlan::fragmented("scattered.jpg", &parts);
    let image = ext4_volume(256 * EXT4_BLOCK, &file);

    let mut only_in_journal = image.clone();
    only_in_journal[EXT4_EXTENT_LEAF * EXT4_BLOCK..][..EXT4_BLOCK].fill(0xEE);
    // The third tag, after two of 16 bytes and the identity behind the first.
    let third_tag = (EXT4_JOURNAL + 1) * EXT4_BLOCK + 12 + 2 * 16 + 16;
    let only_in_place = with_bytes(&image, third_tag, &1_u32.to_be_bytes());

    for (image, held) in [
        (image, "both"),
        (only_in_journal, "the journal"),
        (only_in_place, "the volume"),
    ] {
        let found = from_ext4(&image);
        assert_eq!(found.len(), 1, "the block is in {held}");
        assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
    }
}

#[test]
fn a_superblock_with_no_filesystem_behind_it_locates_nothing() {
    // The magic of ext has sixteen bits, so a terabyte holds it everywhere.
    // What settles an anchor is whether the root directory or the journal it
    // implies is there.
    let sb = ext4_superblock(256);
    let stray = Disk::zeroed(256 * EXT4_BLOCK)
        .with(EXT4_BLOCK, &sb)
        .into_bytes();

    assert!(
        Ext4::from_superblock(&sb, EXT4_ANCHOR).is_some(),
        "the superblock is self-consistent, which is exactly why consistency \
         cannot be the whole test"
    );
    assert_eq!(
        Ext4::locate(&mut Cursor::new(&stray), EXT4_ANCHOR),
        None,
        "neither is behind this anchor, so it names no filesystem"
    );

    // The same anchor, with a filesystem behind it, does locate.
    let file = FilePlan::new("kept.jpg", 64 * EXT4_BLOCK, 4096);
    let real = ext4_volume(256 * EXT4_BLOCK, &file);
    assert!(
        Ext4::locate(&mut Cursor::new(&real), EXT4_ANCHOR).is_some(),
        "a real filesystem is confirmed by the same test that rejects the stray"
    );
}

#[test]
fn a_superblock_whose_counts_disagree_is_not_an_anchor() {
    // Relations `mke2fs` always keeps and arbitrary bytes keep by accident.
    // Without them a sweep reported 15,157 ext4 volumes on one disk.
    for (at, wrong, what) in [
        (
            0_usize,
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
        let mut sb = ext4_superblock(256);
        sb[at..at + 4].copy_from_slice(&wrong.to_le_bytes());
        assert_eq!(
            Ext4::from_superblock(&sb, EXT4_ANCHOR),
            None,
            "a superblock with {what} is not a superblock"
        );
    }
}

/// Where the ext4 volume `image` has the directory that calls something `name`.
fn ext4_directory_with(image: &[u8], name: &str) -> usize {
    let mut blocks = image.as_chunks::<EXT4_BLOCK>().0.iter();
    let block = blocks.position(|block| {
        let mut parts = block.windows(name.len());
        parts.any(|part| part == name.as_bytes())
    });
    block.expect("a directory with the name") * EXT4_BLOCK
}

#[test]
fn the_folders_above_an_ext4_file_are_those_its_directories_still_name() {
    let mut volume = Ext4Volume::new(1 << 20);
    let photos = volume.folder(EXT4_ROOT, "Photos");
    let year = volume.folder(photos, "2008");
    volume.add(year, &FilePlan::new("beach.jpg", 64 * EXT4_BLOCK, 3000));
    let whole = volume.into_bytes();
    let beach = Some("beach.jpg");
    for (lost, name, folder) in [
        ("lost+found", beach, Some("2008")),
        ("2008", beach, None),
        ("beach.jpg", None, None),
    ] {
        let at = ext4_directory_with(&whole, lost);
        let mut erased = whole.clone();
        erased[at..at + EXT4_BLOCK].fill(0);
        // Another directory was written there since, and says which one it is.
        let entries = [(3, "."), (2, ".."), (photos, "Music"), (12, "song.mp3")];
        let mut another = whole.clone();
        let directory = ext4_directory(&entries, |number| number == photos);
        another[at..at + EXT4_BLOCK].copy_from_slice(&directory);
        for image in [erased, another] {
            let found = ext4_files(&image, Origin::Residual).existing.remove(0);
            assert_eq!(found.name.as_deref(), name, "without {lost}");
            assert_eq!(found.folder.as_deref(), folder, "without {lost}");
        }
    }
}

/// The files of ext2 and ext3 list their blocks one by one, which nothing here
/// reads.
#[test]
fn an_ext4_file_is_known_when_its_place_is_not() {
    let mut volume = Ext4Volume::new(1 << 20);
    for (index, name) in ["beach.jpg", "blank.jpg"].iter().enumerate() {
        let at = (64 + index * 8) * EXT4_BLOCK;
        volume.add(EXT4_ROOT, &FilePlan::new(name, at, 3000));
    }
    let mut image = volume.into_bytes();
    let there = ext4_files(&image, Origin::Current).existing;
    let inodes = there.iter().map(|file| {
        let number = file.source_object.expect("the number of its inode");
        EXT4_DELETED_FILE_AT
            + (usize::try_from(number).expect("a small number") - EXT4_DELETED_FILE) * 256
    });
    let [beach, blank] = *inodes.collect::<Vec<_>>() else {
        panic!("two files")
    };
    image[beach + 40..beach + 100].fill(0);
    image[beach + 40] = 64;
    // This one is empty.
    image[blank + 4..blank + 8].fill(0);

    for origin in [Origin::Current, Origin::Residual] {
        let there = ext4_files(&image, origin).existing;
        let expected = [("beach.jpg", NOWHERE, Confidence::FsMetadata)];
        assert_deleted(&there, &expected, "a list of blocks");
        assert_eq!(there[0].size, 3000);
        assert_eq!(there[0].folder.as_deref(), Some("/"));
    }
}

/// An ext4 volume of two groups with a deleted file in the first.
fn ext4_of_two_groups() -> Vec<u8> {
    let file = FilePlan::new("deleted.jpg", 64 * EXT4_BLOCK, 3 * EXT4_BLOCK);
    ext4_volume((EXT4_BLOCKS_PER_GROUP + 256) * EXT4_BLOCK, &file)
}

#[test]
fn an_ext4_volume_is_found_after_a_format_wrote_over_its_start() {
    // The first superblock is gone, and with it the descriptors of the groups,
    // the inode table and the root directory. The second group has a copy of
    // the first two, which says where the journal is.
    let mut image = ext4_of_two_groups();
    let deleted = from_ext4(&image);
    assert_eq!(deleted.len(), 1);
    image[..EXT4_JOURNAL * EXT4_BLOCK].fill(0);

    let mut src = Cursor::new(&image);
    let copy = ByteOffset::new(((EXT4_BLOCKS_PER_GROUP + 1) * EXT4_BLOCK) as u64);
    let fs = Ext4::locate(&mut src, copy).expect("an ext4 volume");
    let volume = fs.volume();
    let whole = ByteRange::new(ByteOffset::new(0), image.len() as u64);
    assert_eq!(volume.range, whole);
    assert_eq!(volume.allocation_bytes, EXT4_BLOCK as u64);
    let found = fs.recover_deleted(&mut src, Origin::Current);
    assert_eq!(found.deleted, deleted);
}

/// An ext4 volume of two groups, and a photograph in it that needs nothing of
/// the first: its inode, its content and its folder are in the second.
fn ext4_with_a_photo_in_the_second_group() -> (Vec<u8>, FilePlan) {
    let mut volume = Ext4Volume::new(2 * EXT4_BLOCKS_PER_GROUP * EXT4_BLOCK);
    let folder = volume.folder(EXT4_ROOT, "Pictures");
    // The first has five inodes for files.
    for index in 0..5 {
        let at = (100 + index) * EXT4_BLOCK;
        volume.add(folder, &FilePlan::new("note.txt", at, EXT4_BLOCK));
    }
    let at = |block| (EXT4_BLOCKS_PER_GROUP + block) * EXT4_BLOCK;
    let parts = [(at(200), 2 * EXT4_BLOCK), (at(100), 700)];
    let photo = FilePlan::fragmented("photo.jpg", &parts);
    volume.add(folder, &photo);
    (volume.into_bytes(), photo)
}

#[test]
fn an_ext4_volume_is_told_by_the_files_of_any_group() {
    // A later format wrote over the root directory and the journal.
    let (mut image, photo) = ext4_with_a_photo_in_the_second_group();
    let group = EXT4_BLOCKS_PER_GROUP * EXT4_BLOCK;
    image[..group].fill(0);
    let copy = ByteOffset::new((group + EXT4_BLOCK) as u64);

    let mut src = Cursor::new(&image);
    let fs = Ext4::locate(&mut src, copy).expect("an ext4 volume");
    let lost = fs.recover_deleted(&mut src, Origin::Residual).existing;

    assert_eq!(lost.len(), 1);
    assert_eq!(lost[0].name.as_deref(), Some("photo.jpg"));
    assert_recovers_the_planted_bytes(&image, &photo, &lost[0].extents);

    // With no file left, nothing says that the superblock is one.
    let table = group + 3 * EXT4_BLOCK;
    image[table..table + 4 * EXT4_BLOCK].fill(0);
    assert_eq!(Ext4::locate(&mut Cursor::new(&image), copy), None);
}

#[test]
fn an_ext4_table_is_found_by_any_copy_of_the_descriptors() {
    let (image, photo) = ext4_with_a_photo_in_the_second_group();
    for written in [0, 0xFF] {
        let mut image = image.clone();
        image[EXT4_DESCRIPTORS * EXT4_BLOCK..][..EXT4_BLOCK].fill(written);

        let lost = ext4_files(&image, Origin::Residual).existing;

        assert_eq!(lost.len(), 6, "{written}");
        let photo_at = lost
            .iter()
            .position(|file| file.name == Some(photo.name.clone()));
        let found = &lost[photo_at.expect("the photograph")];
        assert_recovers_the_planted_bytes(&image, &photo, &found.extents);
    }
}

#[test]
fn an_ext4_volume_that_was_resized_is_the_same() {
    let volume = |blocks, identity, start: u64| {
        let mut superblock = ext4_superblock(blocks);
        superblock[104..120].fill(identity);
        let at = ByteOffset::new(start + EXT4_ANCHOR.get());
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
    let blocks = |fields: &[(usize, u32)]| {
        let superblock = fields
            .iter()
            .fold(ext4_superblock(256), |raw, &(at, value)| {
                with_bytes(&raw, at, &value.to_le_bytes())
            });
        let fs = Ext4::from_superblock(&superblock, EXT4_ANCHOR)?;
        Some(fs.volume().range.len / EXT4_BLOCK as u64)
    };
    // What `mke2fs` writes for 65,537 blocks: eight groups of 2,048 inodes. The
    // first block is in none of them.
    let one_past = [(4, 65_537), (40, 2048), (0, 8 * 2048)];
    assert_eq!(blocks(&one_past), Some(65_537));

    // The count goes on in another field, but only when a feature says so. The
    // 2^32 blocks it adds here are 524,288 groups.
    let high_half = (336, 1);
    let larger = [(4, 65_537), (40, 2048), (0, 524_296 * 2048), high_half];
    assert_eq!(blocks(&larger), Some((1 << 32) + 65_537));
    let without_the_feature = [(4, 65_537), (40, 2048), (0, 8 * 2048), high_half, (96, 0)];
    assert_eq!(blocks(&without_the_feature), Some(65_537));
}

#[test]
fn an_ext4_inode_is_numbered_through_the_groups_before_its_own() {
    // The tables of the two groups, in blocks 3 and 8195, trade places. So the
    // file is in the second. Their bitmaps are where they were.
    let groups = [[40_u32, 41, 8195], [8232, 8233, 3]];
    let image = ext4_of_two_groups();
    for (features, descriptor_bytes) in [(0_u32, 32), (0x80, 64)] {
        let mut image = with_bytes(&image, EXT4_BLOCK + 96, &features.to_le_bytes());
        for (group, places) in groups.iter().enumerate() {
            let descriptor = EXT4_DESCRIPTORS * EXT4_BLOCK + group * descriptor_bytes;
            for (at, &block) in (descriptor..).step_by(4).zip(places) {
                image = with_bytes(&image, at, &block.to_le_bytes());
            }
        }
        let numbers: Vec<_> = from_ext4(&image)
            .iter()
            .map(|file| file.source_object)
            .collect();
        assert_eq!(numbers, [Some(16 + EXT4_DELETED_FILE as u64)]);
    }
}

#[test]
fn an_extent_tree_claiming_an_impossible_depth_yields_no_extents() {
    // Nine levels, where the format stops at five.
    let (image, _) = ext4_with_a_deleted_file();
    let too_deep = with_bytes(
        &image,
        EXT4_JOURNALED_CREATION_AT + 46,
        &9_u16.to_le_bytes(),
    );
    assert_eq!(from_ext4(&too_deep), []);
}

// FAT / exFAT

/// An empty volume of each kind that can be so small. FAT16 only differs from
/// FAT12 in the length of what its table has for a cluster.
fn fat_volumes(clusters: usize) -> [(FsKind, FatVolume); 3] {
    let len = clusters * FAT_CLUSTER;
    [
        (FsKind::Fat12, FatVolume::fat16(len, FAT_CLUSTER)),
        (FsKind::Fat32, FatVolume::fat32(len, FAT_CLUSTER)),
        (FsKind::ExFat, FatVolume::exfat(len, FAT_CLUSTER)),
    ]
}

/// Content of `len` bytes that differs from that of any other `mark`.
fn content(len: usize, mark: u8) -> Vec<u8> {
    let plan = FilePlan::new("", 0, len);
    let bytes = plan.content.iter().map(|byte| byte.wrapping_add(mark));
    bytes.collect()
}

/// What stands for an image in these volumes: where it begins, and its bytes.
struct Picture<'a> {
    at: usize,
    bytes: &'a [u8],
}

impl<'a> Picture<'a> {
    fn of(file: &'a FatFile) -> Self {
        Self::first(file.plan.content.len(), file)
    }

    /// One that ends before `file` does, after `len` bytes.
    fn first(len: usize, file: &'a FatFile) -> Self {
        Self {
            at: file.plan.offset(),
            bytes: &file.plan.content[..len],
        }
    }
}

fn no_image<R>(_: &mut R, _: &[ByteRange]) -> Option<u64> {
    None
}

/// What the FAT volume whose boot sector, or the copy of it, lies at `anchor`
/// in `image` says about its files, as one of `origin`. Of the files there, it
/// can tell the `pictures` by their bytes.
fn fat_volume_files<R: Read + Seek>(
    src: &mut R,
    image: &[u8],
    anchor: usize,
    pictures: &[Picture<'_>],
    origin: Origin,
) -> Files {
    let anchor = ByteOffset::new(anchor as u64);
    let volume = Fat::locate(src, anchor).expect("a FAT volume");
    let begin = pictures.iter().map(|picture| picture.at as u64);
    let images: Vec<ByteOffset> = begin.map(ByteOffset::new).collect();
    let folders = residue(image).fat_folders;
    let whole_len = |_: &mut R, extents: &[ByteRange]| {
        let held = held(image, extents);
        let mut bytes = pictures.iter().map(|picture| picture.bytes);
        let whole = bytes.find(|bytes| held.starts_with(bytes))?;
        Some(whole.len() as u64)
    };
    let starts = &images;
    volume.recover_deleted(src, &folders, ImageLookup { starts, whole_len }, origin)
}

/// What it finds deleted in a volume of today.
fn from_fat<R: Read + Seek>(
    src: &mut R,
    image: &[u8],
    anchor: usize,
    pictures: &[Picture<'_>],
) -> Vec<KnownFile> {
    fat_volume_files(src, image, anchor, pictures, Origin::Current).deleted
}

/// What it finds in the volume at the start of `image`.
fn fat_files(image: &[u8], pictures: &[&FatFile]) -> Vec<KnownFile> {
    let pictures: Vec<Picture<'_>> = pictures.iter().map(|file| Picture::of(file)).collect();
    from_fat(&mut Cursor::new(image), image, 0, &pictures)
}

/// Asserts that of the files `found`, exactly the `expected` ones come with
/// content, each with its own and at this tier.
fn assert_placed(found: &[KnownFile], expected: &[(&FatFile, Confidence)]) {
    let placed = found.iter().filter(|file| !file.extents.is_empty());
    let mut placed: Vec<_> = placed
        .map(|file| (file.name.as_deref(), file.extents.clone(), file.confidence))
        .collect();
    let mut planted: Vec<_> = expected
        .iter()
        .map(|(file, tier)| {
            let name = Some(file.plan.name.as_str());
            (name, expect_extents(&file.plan), *tier)
        })
        .collect();
    placed.sort();
    planted.sort();
    assert_eq!(placed, planted);
}

#[test]
fn a_deleted_fat_file_has_its_name_its_times_and_its_place() {
    let names = [
        "vacation-photo.jpg",
        "Ação à beira-mar, número 7.jpeg",
        "IMG_0042.JPG",
    ];
    for (kind, mut volume) in fat_volumes(256) {
        let camera = volume.folder(FatVolume::ROOT, "DCIM", 1);
        let trip = volume.folder(camera, "holidays in Olinda", 1);
        let mut files = Vec::new();
        for folder in [FatVolume::ROOT, camera, trip] {
            for name in names {
                files.push(volume.write(folder, name, &content(5000, 0)));
                volume.write(folder, "still here.jpg", &content(100, 0));
            }
        }
        for file in &files {
            volume.delete(file);
        }

        let found = fat_files(&volume.into_bytes(), &[]);

        assert_eq!(found.len(), files.len(), "{kind:?}");
        for file in &files {
            let is_it = |found: &&KnownFile| found.extents == expect_extents(&file.plan);
            let found = found.iter().find(is_it).expect("its content");
            // The mark of a deleted entry replaces the first character of a
            // name that FAT holds nowhere else.
            let name = match (kind, file.plan.name.as_str()) {
                (FsKind::ExFat, name) => name,
                (_, "IMG_0042.JPG") => "_MG_0042.JPG",
                (_, name) => name,
            };
            assert_eq!(found.name.as_deref(), Some(name), "{kind:?}");
            assert_eq!(found.size, 5000);
            let days = |days: u64| Duration::from_secs(days * 86_400);
            let noon = UNIX_EPOCH + days(19_358) + Duration::from_hours(12);
            assert_eq!(found.timestamps.created, Some(noon));
            let modified = noon + days(1) + Duration::from_mins(8);
            assert_eq!(found.timestamps.modified, Some(modified));
            // exFAT states that the file was in one piece. FAT does not.
            let tier = match kind {
                FsKind::ExFat => Confidence::FsMetadata,
                _ => Confidence::ContiguousCarve,
            };
            assert_eq!(found.confidence, tier);
        }
    }
}

#[test]
fn what_is_in_use_in_a_fat_volume_is_what_its_files_have() {
    for (kind, mut volume) in fat_volumes(64) {
        let camera = volume.folder(FatVolume::ROOT, "DCIM", 1);
        let kept = volume.write(camera, "kept.jpg", &content(9000, 1));
        let gone = volume.write(camera, "gone.jpg", &content(9000, 2));
        volume.delete(&gone);
        let image = volume.into_bytes();

        let mut src = Cursor::new(&image);
        let volume = Fat::locate(&mut src, ByteOffset::new(0)).expect("a FAT volume");
        let images = ImageLookup {
            starts: &[],
            whole_len: no_image,
        };
        let files = volume.recover_deleted(&mut src, &[], images, Origin::Current);

        for extent in expect_extents(&kept.plan) {
            let end = extent.end_saturating().get();
            assert!(
                files.in_use.next_uncovered(extent.start.get()) >= end,
                "{kind:?}"
            );
        }
        for extent in expect_extents(&gone.plan) {
            assert!(!files.in_use.overlaps(extent), "{kind:?}");
        }
    }
}

#[test]
fn a_lost_fat_file_goes_on_in_the_next_cluster_when_the_table_is_gone() {
    // What a later format wrote over the table says nothing of any file.
    for (kind, mut card) in fat_volumes(64) {
        let gone = card.write(FatVolume::ROOT, "gone.txt", &content(FAT_CLUSTER, 1));
        let whole = card.write(FatVolume::ROOT, "whole.jpg", &content(9000, 2));
        card.delete(&gone);
        let split = card.write(FatVolume::ROOT, "split.jpg", &content(9000, 3));
        assert_eq!(split.plan.parts.len(), 2);
        let tables = card.tables();
        let mut image = card.into_bytes();
        // The first two entries are about no cluster.
        let of_none = if kind == FsKind::Fat12 { 3 } else { 8 };
        for table in tables {
            image[table].iter_mut().skip(of_none).for_each(|byte| {
                *byte = 0;
            });
        }

        let src = &mut Cursor::new(&image);
        let mut lost = fat_volume_files(src, &image, 0, &[], Origin::Residual).existing;

        lost.sort_by_key(|file| file.name.clone());
        let [split_found, whole_found] = lost.as_slice() else {
            panic!("{} files, {kind:?}", lost.len())
        };
        assert_recovers_the_planted_bytes(&image, &whole.plan, &whole_found.extents);
        // exFAT says of most files that they are in one piece.
        let tier = match kind {
            FsKind::ExFat => Confidence::FsMetadata,
            _ => Confidence::ContiguousCarve,
        };
        assert_eq!(whole_found.confidence, tier);
        let start = ByteOffset::new(split.plan.offset() as u64);
        assert_eq!(split_found.extents, [ByteRange::new(start, 9000)]);
        assert_eq!(split_found.confidence, Confidence::ContiguousCarve);
    }
}

#[test]
fn a_fat32_name_is_that_of_the_file() {
    let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
    let short = volume.write(FatVolume::ROOT, "IMG_0042.JPG", &content(100, 1));
    let long = volume.write(FatVolume::ROOT, "vacation.jpg", &content(100, 2));
    volume.delete(&short);
    volume.delete(&long);
    let image = volume.into_bytes();
    let names = |image: &[u8]| -> Vec<Option<String>> {
        let found = fat_files(image, &[]);
        found.into_iter().map(|file| file.name).collect()
    };

    // Two bits of a short name say which of its halves was in small letters.
    let (short, long) = (short.entries[0], *long.entries.last().expect("an entry"));
    for (case, expected) in [
        (0x08, "_mg_0042.JPG"),
        (0x10, "_MG_0042.jpg"),
        (0x18, "_mg_0042.jpg"),
    ] {
        let mut image = image.clone();
        image[short + 12] = case;
        let expected = Some(expected.to_owned());
        assert_eq!(names(&image), [expected, Some("vacation.jpg".to_owned())]);
    }

    // The entry behind the parts of a long name was used again.
    let mut image = image;
    image.copy_within(short..short + 32, long);
    let expected = Some("_MG_0042.JPG".to_owned());
    assert_eq!(names(&image), [expected.clone(), expected]);
}

#[test]
fn fat_times_have_their_hundredths_and_exfat_ones_their_zone() {
    for (kind, mut volume) in fat_volumes(64) {
        let file = volume.write(FatVolume::ROOT, "photo.jpg", &content(100, 1));
        volume.delete(&file);
        let mut image = volume.into_bytes();
        let times = |image: &[u8]| fat_files(image, &[])[0].timestamps;
        let (plain, entry) = (times(&image), &file.entries);
        let [created, modified] = [plain.created, plain.modified].map(|time| time.expect("a time"));
        let after = |millis| created + Duration::from_millis(millis);

        if kind != FsKind::ExFat {
            image[entry[entry.len() - 1] + 13] = 150;
            assert_eq!(times(&image).created, Some(after(1500)));
            continue;
        }
        // The two hundredths, and by how many quarters of an hour the clock of
        // each was ahead: 12 behind, and 22 ahead.
        image[entry[0] + 20..entry[0] + 24].copy_from_slice(&[150, 0, 0xF4, 0x96]);
        reseal_exfat(&mut image, entry);
        let zoned = times(&image);
        assert_eq!(zoned.created, Some(after(3 * 3_600_000 + 1500)));
        let ahead = Duration::from_mins(5 * 60 + 30);
        assert_eq!(zoned.modified, Some(modified - ahead));
    }
}

/// Writes the checksum of the exFAT set whose entries lie at `entries`. It is
/// the one they had before the file was deleted.
fn reseal_exfat(image: &mut [u8], entries: &[usize]) {
    let mut set = Vec::new();
    for &at in entries {
        let mut entry: [u8; 32] = image[at..at + 32].try_into().expect("32 bytes");
        entry[0] |= 0x80;
        set.push(entry);
    }
    image[entries[0] + 2..entries[0] + 4].copy_from_slice(&exfat_checksum(&set).to_le_bytes());
}

#[test]
fn a_fragmented_fat_file_lies_around_the_files_that_were_there_first() {
    for (kind, mut volume) in fat_volumes(64) {
        let older = volume.write(FatVolume::ROOT, "older.txt", &content(2 * FAT_CLUSTER, 1));
        volume.write(FatVolume::ROOT, "between.txt", &content(FAT_CLUSTER, 2));
        volume.delete(&older);
        let photo = volume.write(
            FatVolume::ROOT,
            "photo.jpg",
            &content(4 * FAT_CLUSTER - 9, 3),
        );
        assert_eq!(photo.plan.parts.len(), 2, "the photograph is in two pieces");
        volume.delete(&photo);

        let found = fat_files(&volume.into_bytes(), &[&photo]);

        // exFAT left the chain in its table. In FAT the pieces follow from where
        // the other file lies. What was there before is gone.
        let tier = match kind {
            FsKind::ExFat => Confidence::FsMetadata,
            _ => Confidence::Reassembled,
        };
        assert_placed(&found, &[(&photo, tier)]);
    }
}

#[test]
fn a_fragmented_fat32_file_lies_around_files_deleted_after_it() {
    let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
    let clusters = |count: usize, mark: u8| content(count * FAT_CLUSTER, mark);
    let gaps: Vec<FatFile> = (0..2)
        .map(|mark| volume.write(FatVolume::ROOT, "gap.txt", &clusters(1, mark)))
        .collect();
    // One file in one piece, one around it, and one around both. The largest is
    // the first that can be told, so each takes another look at the volume.
    let inner = volume.write(FatVolume::ROOT, "inner.jpg", &clusters(4, 3));
    volume.delete(&gaps[1]);
    let middle = volume.write(FatVolume::ROOT, "middle.jpg", &clusters(3, 4));
    volume.delete(&gaps[0]);
    let outer = volume.write(FatVolume::ROOT, "outer.jpg", &clusters(2, 5));
    let photos = [&outer, &middle, &inner];
    assert_eq!(photos.map(|photo| photo.plan.parts.len()), [2, 2, 1]);
    for photo in photos {
        volume.delete(photo);
    }

    let found = fat_files(&volume.into_bytes(), &photos);

    let expected = [
        (&outer, Confidence::Reassembled),
        (&middle, Confidence::Reassembled),
        (&inner, Confidence::ContiguousCarve),
    ];
    assert_placed(&found, &expected);
}

#[test]
fn a_fat_file_that_goes_on_after_its_image_is_still_told() {
    // Many cameras append a preview, so the image is shorter than the file.
    let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
    let gap = volume.write(FatVolume::ROOT, "gap.txt", &content(FAT_CLUSTER, 1));
    let older = volume.write(FatVolume::ROOT, "older.mov", &content(9 * FAT_CLUSTER, 2));
    volume.delete(&older);
    let camera = volume.write(FatVolume::ROOT, "camera.jpg", &content(5 * FAT_CLUSTER, 3));
    volume.delete(&gap);
    let around = volume.write(FatVolume::ROOT, "around.jpg", &content(3 * FAT_CLUSTER, 4));
    for file in [&camera, &around] {
        volume.delete(file);
    }
    let image = volume.into_bytes();

    let pictures = [Picture::first(9000, &camera), Picture::of(&around)];
    let found = from_fat(&mut Cursor::new(&image), &image, 0, &pictures);

    // The older file began in the same cluster, and was longer still.
    let expected = [
        (&camera, Confidence::ContiguousCarve),
        (&around, Confidence::Reassembled),
    ];
    assert_placed(&found, &expected);
}

#[test]
fn an_exfat_file_ends_where_another_took_its_place() {
    let mut volume = FatVolume::exfat(4 * 1024 * 1024, SECTOR);
    volume.write(FatVolume::ROOT, "large.mov", &vec![1; 5000 * SECTOR]);
    let mut photo = volume.write(FatVolume::ROOT, "photo.jpg", &content(5 * SECTOR, 1));
    volume.delete(&photo);
    // Of this one a file has all but the first cluster, and that is in use too.
    let mut covered = volume.clone();
    covered.overwrite(&photo, 0);
    covered.write(FatVolume::ROOT, "later.txt", &content(4 * SECTOR, 2));
    volume.overwrite(&photo, 3);
    let mut without_start = volume.clone();
    without_start.overwrite(&photo, 0);

    let found = |volume: FatVolume| {
        // The bitmap that says what is in use takes the two clusters before the
        // root. The second knows about these, so it goes where nothing else is.
        let second = volume.offset_of(FatVolume::ROOT) - SECTOR;
        let mut image = volume.into_bytes();
        let elsewhere = image.len() - 2 * SECTOR;
        image.copy_within(second..second + SECTOR, elsewhere);
        image[second..second + SECTOR].fill(0);
        let cluster = 3 + (elsewhere - second) / SECTOR;
        let next = u32::try_from(cluster).expect("a cluster number");
        for (cluster, next) in [(2, next), (cluster, u32::MAX)] {
            let link = EXFAT_TABLE_AT + cluster * 4;
            image[link..link + 4].copy_from_slice(&next.to_le_bytes());
        }
        fat_files(&image, &[&photo])
    };
    let cut = found(volume);

    for gone in [without_start, covered].map(found) {
        assert_placed(&gone, &[]);
        assert_eq!(gone.len(), 1, "it is still known to have existed");
    }
    photo.plan.parts[0].1 = 3 * SECTOR;
    assert_placed(&cut, &[(&photo, Confidence::FsMetadata)]);
}

#[test]
fn an_exfat_file_ends_where_writing_did() {
    let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
    let mut file = volume.write(FatVolume::ROOT, "photo.jpg", &content(5 * FAT_CLUSTER, 1));
    volume.delete(&file);
    let mut image = volume.into_bytes();
    let written = file.entries[1] + 8;
    image[written..written + 8].copy_from_slice(&9000_u64.to_le_bytes());
    reseal_exfat(&mut image, &file.entries);

    let found = fat_files(&image, &[]);

    file.plan.parts[0].1 = 9000;
    assert_placed(&found, &[(&file, Confidence::FsMetadata)]);
    assert_eq!(found[0].size, 5 * FAT_CLUSTER as u64);
}

#[test]
fn a_fat_file_whose_deletion_was_cut_short_still_has_its_chain() {
    for (kind, mut volume) in fat_volumes(64) {
        let gap = volume.write(FatVolume::ROOT, "gap.txt", &content(FAT_CLUSTER, 1));
        volume.write(FatVolume::ROOT, "between.txt", &content(FAT_CLUSTER, 2));
        volume.delete(&gap);
        let photo = volume.write(FatVolume::ROOT, "photo.jpg", &content(9000, 3));
        assert_eq!(photo.plan.parts.len(), 2, "{kind:?}");
        // The entry is marked first. The power fails before anything is freed.
        volume.mark_entries_deleted(&photo);

        let found = fat_files(&volume.into_bytes(), &[&photo]);

        assert_placed(&found, &[(&photo, Confidence::FsMetadata)]);
    }
}

#[test]
fn a_fat_file_gets_nothing_of_the_one_that_took_its_place() {
    for (kind, mut volume) in fat_volumes(64) {
        let files =
            [1, 2].map(|mark| volume.write(FatVolume::ROOT, "photo.jpg", &content(9000, mark)));
        for file in &files {
            volume.delete(file);
        }
        let later = volume.write(FatVolume::ROOT, "later.mov", &content(6 * FAT_CLUSTER, 3));
        let place = (files[0].plan.offset(), 6 * FAT_CLUSTER);
        assert_eq!(later.plan.parts, [place]);
        let mut image = volume.into_bytes();
        if kind == FsKind::ExFat {
            // It has all of its clusters, however few it has written to.
            let written = later.entries[1] + 8;
            image[written..written + 8].copy_from_slice(&1_u64.to_le_bytes());
            reseal_exfat(&mut image, &later.entries);
        }

        let found = fat_files(&image, &[]);

        assert_placed(&found, &[]);
        assert_eq!(found.len(), 2, "{kind:?}: they are known to have existed");
    }
}

#[test]
fn a_fat_file_gets_nothing_of_a_folder_that_grew_over_it() {
    for empty in [FatVolume::fat32, FatVolume::exfat] {
        let mut volume = empty(256 * SECTOR, SECTOR);
        let mut files = Vec::new();
        let mut is_full = false;
        while !is_full {
            let file = volume.write(FatVolume::ROOT, "photo.jpg", &content(100, 1));
            is_full = (file.entries.last().expect("an entry") + 32).is_multiple_of(SECTOR);
            files.push(file);
        }
        // The next file takes the place of the first of these, and the root
        // that of the second to list it.
        for file in files.iter().rev().take(2) {
            volume.delete(file);
        }
        volume.write(FatVolume::ROOT, "later.txt", &[1]);

        let found = fat_files(&volume.into_bytes(), &[]);

        assert_placed(&found, &[]);
        assert_eq!(found.len(), 2, "they are known to have existed");
    }
}

#[test]
fn a_file_that_exists_is_in_the_way_whatever_the_bitmap_says() {
    let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
    let mut photo = volume.write(FatVolume::ROOT, "photo.jpg", &content(5 * FAT_CLUSTER, 1));
    volume.delete(&photo);
    let before = volume.write(FatVolume::ROOT, "before.txt", &content(3 * FAT_CLUSTER, 2));
    volume.write(FatVolume::ROOT, "later.txt", &content(FAT_CLUSTER, 3));
    volume.delete(&before);
    let bitmap = volume.offset_of(FatVolume::ROOT) - FAT_CLUSTER;
    let mut image = volume.into_bytes();
    image[bitmap..bitmap + FAT_CLUSTER].fill(0);

    let found = fat_files(&image, &[]);

    photo.plan.parts[0].1 = 3 * FAT_CLUSTER;
    assert_placed(
        &found,
        &[&before, &photo].map(|file| (file, Confidence::FsMetadata)),
    );
}

#[test]
fn a_fat_file_has_no_cluster_twice_whatever_its_chain_says() {
    for is_deleted in [true, false] {
        let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
        let mut write = |name, clusters| {
            let content = content(clusters * FAT_CLUSTER, 1);
            volume.write(FatVolume::ROOT, name, &content)
        };
        let [front, gap, _] =
            [("front", 2), ("gap", 1), ("between", 1)].map(|(name, len)| write(name, len));
        volume.delete(&gap);
        let photo = volume.write(FatVolume::ROOT, "photo.jpg", &content(9000, 4));
        volume.delete(&front);
        if is_deleted {
            volume.delete(&photo);
        }
        let root = volume.offset_of(FatVolume::ROOT);
        let mut image = volume.into_bytes();
        let stream = photo.entries[1];
        for size in [stream + 8, stream + 24] {
            image[size..size + 8].copy_from_slice(&(1_u64 << 36).to_le_bytes());
        }
        reseal_exfat(&mut image, &photo.entries);
        // The root is cluster 3, behind the bitmap.
        let number = |at: usize| 3 + (at - root) / FAT_CLUSTER;
        let (first, second) = (photo.plan.parts[0].0, photo.plan.parts[1].0);
        let (front, last) = (front.plan.offset(), second + FAT_CLUSTER);
        let end = image.len() - (image.len() - first) % FAT_CLUSTER;
        let pieces = |second, more| [Some((first, FAT_CLUSTER)), Some(second), more];

        // A chain that comes back to the first cluster does not say what comes
        // behind the last. Another goes on two clusters in front of the first and
        // breaks off, so the file goes on in the next, and then it is back.
        let loops = (vec![(last, first)], pieces((second, end - second), None));
        let breaks = (
            vec![(last, front), (front, last + FAT_CLUSTER)],
            pieces((second, 2 * FAT_CLUSTER), Some((front, 2 * FAT_CLUSTER))),
        );
        for (links, pieces) in [loops, breaks] {
            let mut image = image.clone();
            for (at, next) in links {
                let link = EXFAT_TABLE_AT + number(at) * 4;
                let next = u32::try_from(number(next)).expect("a cluster number");
                image[link..link + 4].copy_from_slice(&next.to_le_bytes());
            }
            let src = &mut Cursor::new(&image);
            let files = fat_volume_files(src, &image, 0, &[], Origin::Current);
            let mut files = files.deleted.into_iter().chain(files.existing);

            let file = files.find(|file| file.name.as_deref() == Some("photo.jpg"));

            let pieces = pieces.into_iter().flatten();
            let pieces =
                pieces.map(|(at, len)| ByteRange::new(ByteOffset::new(at as u64), len as u64));
            assert_eq!(
                file.expect("the photograph").extents,
                pieces.collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn a_fat_file_that_was_moved_is_not_deleted() {
    for (kind, mut volume) in fat_volumes(64) {
        let folder = volume.folder(FatVolume::ROOT, "photos", 1);
        let file = volume.write(FatVolume::ROOT, "photo.jpg", &content(9000, 1));
        volume.rename(&file, folder, "renamed photo.jpg");
        assert_eq!(fat_files(&volume.into_bytes(), &[&file]), [], "{kind:?}");
    }
}

#[test]
fn a_fat_volume_is_found_by_either_copy_of_its_boot_sector() {
    // FAT12 and FAT16 have one only.
    let copies = [0, 6 * SECTOR, 12 * SECTOR];
    for ((kind, mut volume), copy) in fat_volumes(64).into_iter().zip(copies) {
        let file = volume.write(FatVolume::ROOT, "photo.jpg", &content(9000, 1));
        volume.delete(&file);
        // It begins at sector 63, which is no multiple of anything.
        let at = 63 * SECTOR;
        let image = [vec![0; at], volume.into_bytes()].concat();
        let mut wiped = image.clone();
        if copy > 0 {
            wiped[at..at + SECTOR].fill(0);
        }

        for (image, anchor) in [(&image, at), (&image, at + copy), (&wiped, at + copy)] {
            let mut src = Cursor::new(image);
            let anchor = ByteOffset::new(anchor as u64);
            let volume = Fat::locate(&mut src, anchor).expect("a FAT volume");
            assert_eq!(volume.kind, kind);
            assert_eq!(volume.volume().range.start.get(), at as u64);
            let images = ImageLookup {
                starts: &[],
                whole_len: no_image,
            };
            let files = volume.recover_deleted(&mut src, &[], images, Origin::Current);
            let place = ByteOffset::new((at + file.plan.offset()) as u64);
            assert_eq!(files.deleted[0].extents, [ByteRange::new(place, 9000)]);
        }
    }
}

#[test]
fn a_volume_with_short_tables_is_fat12_or_fat16_by_how_many_clusters_it_has() {
    let boot = FatVolume::fat16(64 * FAT_CLUSTER, FAT_CLUSTER).into_bytes();
    let read = |changes: &[(usize, &[u8])]| {
        let mut boot = boot[..SECTOR].to_vec();
        for (at, bytes) in changes {
            boot[*at..at + bytes.len()].copy_from_slice(bytes);
        }
        Fat::from_boot_sector(&boot, ByteOffset::new(0))
    };
    let kind = |clusters: u32| {
        // One sector in each, and room for an entry of 16 bits for all of them.
        // The field that has the length when it is short is empty.
        let table = 256_u16;
        let sectors = u32::from(1 + 2 * table + 32) + clusters;
        let volume = read(&[
            (13, &[1]),
            (19, &[0; 2]),
            (22, &table.to_le_bytes()),
            (32, &sectors.to_le_bytes()),
        ]);
        volume.map(|volume| volume.kind)
    };
    let (short, long) = (Some(FsKind::Fat12), Some(FsKind::Fat16));
    assert_eq!(
        [0, 1, 4084, 4085, 65_524, 65_525].map(kind),
        [None, short, short, long, long, None]
    );

    // The root takes whole sectors.
    let whole = read(&[]).expect("a volume").volume().layout();
    for (entries, start) in [(497_u16, 0), (496, SECTOR as u64)] {
        let volume = read(&[(17, &entries.to_le_bytes())]).expect("a volume");
        assert_eq!(
            volume.volume().layout().start.get() + start,
            whole.start.get()
        );
    }
    // A byte that says what kind of medium this is.
    let is_one = |medium: u8| read(&[(21, &[medium])]).is_some();
    assert!([0xF0, 0xF8, 0xFF].into_iter().all(is_one));
    assert!(![0, 0xEF, 0xF1, 0xF7].into_iter().any(is_one));
    // The bytes of a sector, the sectors of a cluster, those before the first
    // table, how many tables there are, and the sectors of each.
    let none: [(usize, &[u8]); 9] = [
        (11, &[0, 0]),
        (11, &[0, 1]),
        (11, &[0, 3]),
        (13, &[0]),
        (13, &[3]),
        (14, &[0, 0]),
        (16, &[0]),
        (16, &[5]),
        (22, &[0, 0]),
    ];
    for change in none {
        assert_eq!(read(&[change]), None, "{change:?}");
    }
}

#[test]
fn a_fat16_volume_has_the_files_of_its_root_and_of_its_folders() {
    // A table with 16 bits for each cluster, and one with 12.
    for (kind, clusters) in [(FsKind::Fat16, 4500), (FsKind::Fat12, 2048)] {
        let mut card = FatVolume::fat16(clusters * SECTOR, SECTOR);
        let camera = card.folder(FatVolume::ROOT, "DCIM", 1);
        // What the table has for it is in several sectors.
        let large = card.write(FatVolume::ROOT, "LARGE.MOV", &content(1500 * SECTOR, 1));
        let photo = card.write(FatVolume::ROOT, "photo.jpg", &content(5000, 2));
        let notes = card.write(camera, "notes.txt", &content(5000, 3));
        // The root has room for this one, and the folder begins right behind it.
        let begins = card.offset_of(camera);
        let mut last = card.write(FatVolume::ROOT, "last", &content(100, 4));
        while last.entries[last.entries.len() - 1] + 32 < begins {
            last = card.write(FatVolume::ROOT, "last", &content(100, 4));
        }
        for file in [&photo, &notes, &last] {
            card.delete(file);
        }
        card.delete_folder(camera);
        let mut image = card.into_bytes();
        // Where FAT32 has the upper half of a cluster number, the systems before
        // it had something else.
        let entries = [&photo, &notes, &last, &large].map(|file| file.entries.last());
        for &entry in entries.into_iter().flatten().chain([&begins]) {
            image[entry + 20..entry + 22].copy_from_slice(&[7, 1]);
        }

        assert_eq!(fat_volume(&image).kind, kind);
        let gone = [&photo, &notes, &last].map(|file| (file, Confidence::ContiguousCarve));
        for origin in [Origin::Current, Origin::Residual] {
            let src = &mut Cursor::new(&image);
            let found = fat_volume_files(src, &image, 0, &[], origin);
            assert_placed(&found.deleted, &gone);
            let there = found.existing.iter().find(|file| file.size > 5000);
            let extents = there.map(|file| file.extents.clone());
            assert_eq!(extents, Some(expect_extents(&large.plan)), "{kind:?}");
        }
    }
}

/// An entry of FAT12 takes a byte and a half, so one in three goes on in the
/// next sector.
#[test]
fn two_short_tables_are_as_good_as_what_is_left_of_both() {
    for (kind, clusters, bits) in [(FsKind::Fat16, 4500, 16), (FsKind::Fat12, 2048, 12)] {
        let mut card = FatVolume::fat16(clusters * SECTOR, SECTOR);
        // The two pieces lie around the entries that are in two sectors.
        let ends = [340, 1364].map(|cluster: usize| {
            let used = card
                .write(FatVolume::ROOT, "used", &content(SECTOR, 1))
                .plan;
            let next = (used.offset() - card.tables()[1].end) / SECTOR - 32 + 2;
            card.write(
                FatVolume::ROOT,
                "large",
                &vec![1; (cluster - next - 4) * SECTOR],
            );
            card.write(FatVolume::ROOT, "gap", &content(6 * SECTOR, 2))
        });
        for gap in &ends {
            card.delete(gap);
        }
        let split = card.write(FatVolume::ROOT, "split.jpg", &content(12 * SECTOR, 3));
        let pieces = split.plan.parts.iter().map(|(at, _)| *at);
        assert_eq!(
            pieces.collect::<Vec<_>>(),
            ends.map(|gap| gap.plan.offset())
        );
        let tables = card.tables();
        let whole = card.into_bytes();
        assert_eq!(fat_volume(&whole).kind, kind);

        let sector_of = |cluster: usize| cluster * bits / 8 / SECTOR * SECTOR;
        for (first, second) in [(0, 1), (1, 0)] {
            let mut image = whole.clone();
            for (table, cluster) in [(first, 338), (second, 1362)] {
                let at = tables[table].start + sector_of(cluster);
                image[at..at + SECTOR].fill(0xAA);
            }
            let src = &mut Cursor::new(&image);
            let pictures = [Picture::of(&split)];
            let mut lost = fat_volume_files(src, &image, 0, &pictures, Origin::Residual).existing;
            lost.retain(|file| file.name.as_deref() == Some("split.jpg"));
            assert_placed(&lost, &[(&split, Confidence::FsMetadata)]);
        }
    }
}

/// The volume of a card, as its own boot sector describes it.
fn fat_volume(image: &[u8]) -> Fat {
    let start = ByteOffset::new(0);
    Fat::locate(&mut Cursor::new(image), start).expect("a FAT volume")
}

#[test]
fn a_fat_folder_says_which_clusters_its_files_are_in() {
    for (kind, mut card) in fat_volumes(64) {
        card.write(FatVolume::ROOT, "first.txt", &content(9000, 1));
        let camera = card.folder(FatVolume::ROOT, "DCIM", 1);
        card.folder(camera, "a folder has no size", 1);
        let kept = card.write(camera, "a photograph.jpg", &content(9000, 2));
        let gone = card.write(camera, "deleted.jpg", &content(5000, 3));
        let reserved = card.write(camera, "cut short.jpg", &content(7000, 4));
        card.delete(&gone);
        let folder = ByteOffset::new(card.offset_of(camera) as u64);
        let mut image = card.into_bytes();
        if kind == FsKind::ExFat {
            // Of this one, less was written than it has room for.
            image[reserved.entries[1] + 8..][..4].copy_from_slice(&6000_u32.to_le_bytes());
            reseal_exfat(&mut image, &reserved.entries);
        }
        let sectors = ByteRange::new(folder, FAT_CLUSTER as u64);

        let mut listed = Vec::new();
        let clues = fat::layout_clues(&mut Cursor::new(&image), sectors, &mut listed);

        let pictures = [&kept, &gone, &reserved].map(|file| {
            let size = file.plan.content.len() as u64;
            (Some(&*file.plan.name), size, Some(folder.get()))
        });
        let named = listed
            .iter()
            .map(|file| (file.name.as_deref(), file.size, file.source_object));
        assert_eq!(named.collect::<Vec<_>>(), pictures, "{kind:?}");
        for file in &listed {
            assert_eq!((&file.folder, &*file.extents), (&None, &[][..]));
            assert!(file.timestamps.modified.is_some());
        }

        let of = |file: &FatFile| (Some(file.plan.content.len()), file.plan.offset() as u64);
        // Windows clears half of the number of what it deletes from FAT32. There
        // a folder says which cluster it is in itself. One of FAT12 is no
        // different.
        let (kind, expected) = match kind {
            FsKind::ExFat => (kind, vec![of(&kept), of(&gone)]),
            _ => (
                FsKind::Fat32,
                vec![(None, folder.get()), of(&kept), of(&reserved)],
            ),
        };
        let said = |clue: &LayoutClue| (clue.kind, clue.folder, clue.size);
        let of_size = |size: Option<usize>| (kind, folder, size.map(|size| size as u64));
        assert_eq!(
            clues.iter().map(said).collect::<Vec<_>>(),
            expected
                .iter()
                .map(|(size, _)| of_size(*size))
                .collect::<Vec<_>>(),
        );
        let layout = fat_volume(&image).volume().layout();
        for (clue, (_, at)) in clues.iter().zip(expected) {
            let layouts: Vec<Layout> = clue.candidate_layouts(ByteOffset::new(at)).collect();
            assert!(layouts.contains(&layout), "{kind:?} {clue:?}");
            assert!(layouts.iter().all(|layout| layout.start <= folder));
            // With clusters so small that the first lies behind the folder, the
            // folder would not be in the volume.
            let is_behind = |bytes: u64| !layouts.iter().any(|one| one.cluster_bytes == bytes);
            assert_eq!(is_behind(SECTOR as u64), at > folder.get(), "{clue:?}");
        }
    }
}

#[test]
fn a_fat_folder_lists_a_name_that_two_sectors_have() {
    let name = "a photograph with a long name.jpg";
    for (kind, mut card) in fat_volumes(64) {
        let camera = card.folder(FatVolume::ROOT, "DCIM", 1);
        let files = [1, 2, 3, 4].map(|size| card.write(camera, name, &content(size, 1)));
        let is_split = |file: &FatFile| {
            let sectors: HashSet<usize> = file.entries.iter().map(|at| at / SECTOR).collect();
            sectors.len() > 1
        };
        assert!(files.iter().any(is_split), "{kind:?}");
        let folder = ByteOffset::new(card.offset_of(camera) as u64);
        let sectors = ByteRange::new(folder, FAT_CLUSTER as u64);

        let mut listed = Vec::new();
        fat::layout_clues(&mut Cursor::new(card.into_bytes()), sectors, &mut listed);

        let names: Vec<_> = listed.iter().map(|file| file.name.as_deref()).collect();
        assert_eq!(names, [Some(name); 4], "{kind:?}");
    }
}

/// A card with a photograph in one piece and one in two in its folder, notes in
/// its root, and a photograph that was deleted.
struct Card {
    kind: FsKind,
    /// The medium, which goes on behind the card.
    image: Vec<u8>,
    whole: FatFile,
    split: FatFile,
    notes: FatFile,
    /// Where the allocation tables lie, and the first cluster of the root.
    tables: Vec<Range<usize>>,
    root: Range<usize>,
}

impl Card {
    /// One of each kind that is found without its boot sectors. The clusters are
    /// so small that a table has several sectors, and those of the photograph in
    /// two pieces are in two of them.
    fn of_each_family() -> [Self; 2] {
        let len = 2048 * SECTOR;
        let volumes = [
            (FsKind::Fat32, FatVolume::fat32(len, SECTOR)),
            (FsKind::ExFat, FatVolume::exfat(len, SECTOR)),
        ];
        volumes.map(|(kind, mut card)| {
            let camera = card.folder(FatVolume::ROOT, "DCIM", 1);
            let gap = card.write(FatVolume::ROOT, "gap", &content(10 * SECTOR, 1));
            card.write(FatVolume::ROOT, "large", &content(900 * SECTOR, 2));
            card.delete(&gap);
            let split = card.write(camera, "split.jpg", &content(9000, 3));
            assert_eq!(split.plan.parts.len(), 2);
            let whole = card.write(camera, "whole.jpg", &content(9000, 4));
            let notes = card.write(FatVolume::ROOT, "notes.txt", &content(9000, 5));
            let gone = card.write(camera, "gone.jpg", &content(9000, 6));
            card.delete(&gone);
            let (tables, root) = (card.tables(), card.offset_of(FatVolume::ROOT));
            let mut image = card.into_bytes();
            image.resize(len + 256 * SECTOR, 0xAA);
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

    /// The card with something else in the place of its boot sectors and of
    /// `gone`.
    fn without(&self, gone: impl IntoIterator<Item = Range<usize>>) -> Vec<u8> {
        let mut image = self.image.clone();
        let boot = 0..self.tables[0].start;
        for gone in iter::once(boot).chain(gone) {
            image[gone].fill(0xAA);
        }
        image
    }

    /// Where `volume` begins, and how many clusters it has.
    fn size_of(volume: &Fat) -> (u64, u64) {
        let volume = volume.volume();
        let data = volume.range.end_saturating().get() - volume.layout().start.get();
        (volume.range.start.get(), data / volume.allocation_bytes)
    }

    /// The same of the volume of this card, as far as anything but its boot
    /// sectors says it. A table has whole sectors, and a bitmap whole bytes.
    fn size(&self) -> (u64, u64) {
        let (_, clusters) = Self::size_of(&fat_volume(&self.image));
        let table = &self.tables[0];
        let clusters = match self.kind {
            FsKind::Fat32 => (table.len() / 4 - 2) as u64,
            _ => clusters.next_multiple_of(8),
        };
        (table.start as u64, clusters)
    }

    /// The sectors of both tables that have the clusters of the photograph in
    /// two pieces: those of the first, and those of the second.
    fn links_of_split(&self) -> [Vec<Range<usize>>; 2] {
        let data = self.tables.last().expect("a table").end;
        let mut pieces = self.split.plan.parts.iter().map(|&(at, _)| {
            let sector = ((at - data) / SECTOR + 2) * 4 / SECTOR * SECTOR;
            let tables = self.tables.iter();
            let sectors = tables.map(|table| table.start + sector..table.start + sector + SECTOR);
            sectors.collect()
        });
        [pieces.next(), pieces.next()].map(|piece| piece.expect("two pieces"))
    }

    /// What `volume`, a residual one, says of the files in `image`, by name.
    fn files_in(&self, image: &[u8], volume: Option<Fat>) -> Vec<KnownFile> {
        let volume = volume.expect("a volume");
        let folders = residue(image).fat_folders;
        let there = [&self.whole, &self.split].map(|file| file.plan.content.as_slice());
        let whole_len = |_: &mut Cursor<&[u8]>, extents: &[ByteRange]| {
            let held = held(image, extents);
            let whole = there.iter().find(|bytes| held.starts_with(bytes))?;
            Some(whole.len() as u64)
        };
        let starts = [&self.whole, &self.split].map(|file| file.plan.offset() as u64);
        let starts = &starts.map(ByteOffset::new);
        let src = &mut Cursor::new(image);
        let images = ImageLookup { starts, whole_len };
        let files = volume.recover_deleted(src, &folders, images, Origin::Residual);
        let mut files = [files.deleted, files.existing].concat();
        files.sort_by_key(|file| file.name.clone());
        files
    }

    /// The volume in `image` as it is put together from its layout, when it is
    /// known to go as far as the photograph in one piece.
    fn by_layout(&self, image: &[u8]) -> Option<Fat> {
        let layout = fat_volume(&self.image).volume().layout();
        let [last] = expect_extents(&self.whole.plan)[..] else {
            panic!("the photograph is in one piece")
        };
        let end = last.end_saturating();
        Fat::from_layout(&mut Cursor::new(image), self.kind, layout, end)
    }
}

#[test]
fn a_fat_volume_that_lost_its_boot_sectors_still_has_all_of_its_files() {
    for card in Card::of_each_family() {
        let kind = card.kind;
        let expected = card.files_in(&card.image, Some(fat_volume(&card.image)));
        let names = expected.iter().filter_map(|file| file.name.as_deref());
        let names: Vec<_> = names.collect();
        let there = ["gone.jpg", "large", "notes.txt", "split.jpg", "whole.jpg"];
        assert!(there.iter().all(|name| names.contains(name)), "{names:?}");
        let split = expected
            .iter()
            .find(|file| file.size == 9000 && file.extents.len() == 2);
        assert_eq!(
            split.expect("a file in pieces").confidence,
            Confidence::FsMetadata
        );

        let image = card.without([]);
        let volume = card.by_layout(&image);

        assert_eq!(card.files_in(&image, volume), expected, "{kind:?}");
        // It goes as far as it has clusters, from the first table on.
        let stated = fat_volume(&card.image).volume();
        let found = volume.expect("a volume");
        assert_eq!(found.volume().layout(), stated.layout(), "{kind:?}");
        assert_eq!(Card::size_of(&found), card.size(), "{kind:?}");
    }
}

/// What a later format writes to the front of a volume falls on the first table,
/// and what lies behind it on either.
#[test]
fn two_fat32_tables_are_as_good_as_what_is_left_of_both() {
    let [card, _] = Card::of_each_family();
    let expected = card.files_in(&card.image, Some(fat_volume(&card.image)));
    let [begin, end] = card.links_of_split();
    assert_ne!(begin, end, "each piece has a sector of its own");
    let blank = |mut image: Vec<u8>, gone: &Range<usize>| {
        image[gone.clone()].fill(0);
        image
    };

    let whole = |table: usize| card.without([card.tables[table].clone()]);
    let parts = |begin_in: usize, end_in: usize| {
        card.without([begin[begin_in].clone(), end[end_in].clone()])
    };
    // The table of a later volume, in which each cluster leads to the next.
    let mut later = card.without([]);
    let entries = later[begin[0].clone()].as_chunks_mut().0;
    for (next, entry) in (1_u32..).zip(entries).skip(2) {
        *entry = next.to_le_bytes();
    }
    for (case, image, of_both) in [
        ("the first is gone", whole(0), false),
        ("the second is gone", whole(1), false),
        ("a part of the first is", parts(0, 0), true),
        ("a part of the second is", parts(1, 1), true),
        ("a part of each is", parts(0, 1), true),
        (
            "a blank one says nothing",
            blank(whole(0), &card.tables[0]),
            false,
        ),
        ("nor does a blank part", blank(parts(0, 1), &end[1]), true),
        ("a later one was in the place of the first", later, true),
    ] {
        let volume = card.by_layout(&image);
        assert_eq!(card.files_in(&image, volume), expected, "{case}");
        if of_both {
            // How far one lies from the other is what each takes.
            let size = volume.as_ref().map(Card::size_of);
            assert_eq!(size, Some(card.size()), "{case}");
        }
        // The same goes for a volume that the copy of its boot sector shows.
        let mut image = image;
        let copy = 6 * SECTOR..7 * SECTOR;
        image[copy.clone()].copy_from_slice(&card.image[copy.clone()]);
        let anchor = ByteOffset::new(copy.start as u64);
        let volume = Fat::locate(&mut Cursor::new(&image), anchor);
        assert_eq!(card.files_in(&image, volume), expected, "{case}");
    }
}

/// What lies before the first cluster can look like other tables as well: bytes
/// that mean something else, and the table of a volume that began further on.
#[test]
fn the_table_of_a_fat_volume_is_the_one_that_most_of_its_entries_speak_for() {
    for card in Card::of_each_family() {
        let [first, second] = card.links_of_split();
        let (table, data) = (&card.tables[0], card.tables.last().expect("a table").end);
        let kept = [&first[0], &second[0]];
        let gone = (table.start..data).step_by(SECTOR);
        let gone = gone.map(|at| at..at + SECTOR);
        let gone: Vec<_> = gone.filter(|sector| !kept.contains(&sector)).collect();
        let mut image = card.without(gone.clone());
        let (near, far) = gone.split_at(gone.len() - 4);
        // Leads the cluster of the entry at `at` to the next, by a table that
        // begins elsewhere.
        let mut link = |at: usize, table: usize| {
            let next = u32::try_from((at + 4 - table) / 4).expect("a small number");
            image[at..at + 4].copy_from_slice(&next.to_le_bytes());
        };
        // Where the first of these begins, there would be no room for an entry of
        // each cluster.
        let behind = far[0].start;
        for at in (behind + 8..data).step_by(4) {
            link(at, behind);
        }
        for sector in &near[1..] {
            for at in sector.clone().step_by(8) {
                link(at, table.start + 2 * SECTOR - 16 * SECTOR);
            }
        }
        for at in [near[0].start, near[0].start + 4] {
            link(at, table.start - SECTOR);
        }

        let found = card.files_in(&image, card.by_layout(&image));

        for file in [&card.split, &card.whole] {
            let name = Some(file.plan.name.as_str());
            let mut files = found.iter().filter(|file| file.name.as_deref() == name);
            let one = files.find(|file| file.confidence == Confidence::FsMetadata);
            let one = one.expect("the file, by the table");
            assert_eq!(one.extents, expect_extents(&file.plan), "{:?}", card.kind);
        }
    }
}

#[test]
fn a_fat_volume_without_its_tables_or_its_root_has_the_files_of_its_folders() {
    for card in Card::of_each_family() {
        let kind = card.kind;
        let expected = card.files_in(&card.image, Some(fat_volume(&card.image)));
        let of = |files: &[KnownFile], name: &str| {
            let mut found = files
                .iter()
                .filter(|file| file.name.as_deref() == Some(name));
            (found.next().cloned(), found.count())
        };

        // The files of the root are gone with it.
        let image = card.without([card.root.clone()]);
        let found = card.files_in(&image, card.by_layout(&image));
        for file in [&card.whole, &card.split] {
            let name = &file.plan.name;
            let (one, others) = of(&found, name);
            let one = one.expect("a file of the folder");
            assert_eq!(
                (one.extents, others),
                (expect_extents(&file.plan), 0),
                "{name}"
            );
        }
        assert_eq!(of(&found, &card.notes.plan.name), (None, 0), "{kind:?}");

        // Without a table, a file is taken to be in one piece.
        let image = card.without(card.tables.clone());
        let found = card.files_in(&image, card.by_layout(&image));
        for file in [&card.whole, &card.notes] {
            let name = &file.plan.name;
            let of_name = |files| of(files, name).0.expect("the file").extents;
            assert_eq!(of_name(&found), of_name(&expected), "{name} {kind:?}");
        }
        let (split, _) = of(&found, "split.jpg");
        let split = split.expect("the file");
        assert_eq!(split.confidence, Confidence::ContiguousCarve);
        let start = ByteOffset::new(card.split.plan.offset() as u64);
        assert_eq!(split.extents, [ByteRange::new(start, 9000)], "{kind:?}");
    }
}

/// The first cluster of a FAT32 volume can have a folder of the one behind it.
/// That says which cluster it lay in itself, and the root does not.
#[test]
fn a_folder_that_lies_where_the_root_was_is_not_the_root() {
    let [card, _] = Card::of_each_family();
    let mut later = FatVolume::fat32(card.image.len(), SECTOR);
    let camera = later.folder(FatVolume::ROOT, "DCIM", 1);
    let photo = later.write(camera, "later.jpg", &content(7000, 7));
    let at = later.offset_of(camera);
    let mut image = card.without([]);
    image[card.root.clone()].copy_from_slice(&later.into_bytes()[at..at + SECTOR]);

    let found = card.files_in(&image, card.by_layout(&image));

    let name = Some(photo.plan.name.as_str());
    let later = found.iter().filter(|file| file.name.as_deref() == name);
    let places: Vec<_> = later.map(|file| file.extents.as_slice()).collect();
    let nowhere: &[ByteRange] = &[];
    assert_eq!(places, [nowhere]);
}

/// The table still has the clusters of a folder that nothing leads to when
/// something was written over the one above it.
#[test]
fn a_folder_that_only_the_table_has_is_lost_with_its_volume_and_not_before() {
    for (kind, mut card) in fat_volumes(64) {
        let above = card.folder(FatVolume::ROOT, "DCIM", 1);
        let camera = card.folder(above, "100ARGOS", 1);
        let photo = card.write(camera, "photo.jpg", &content(9000, 1));
        let gone = card.offset_of(above);
        let mut image = card.into_bytes();
        image[gone..gone + FAT_CLUSTER].fill(0xAA);
        let found = |origin| {
            let src = &mut Cursor::new(&image);
            fat_volume_files(src, &image, 0, &[Picture::of(&photo)], origin).deleted
        };

        assert_eq!(found(Origin::Current), [], "{kind:?}");
        let tier = Confidence::FsMetadata;
        assert_placed(&found(Origin::Residual), &[(&photo, tier)]);
    }
}

#[test]
fn no_fat_volume_has_clusters_of_any_other_size() {
    let image = vec![0; 4 << 20];
    let is_one = |kind, start: u64, cluster_bytes| {
        let start = ByteOffset::new(start);
        let layout = Layout {
            start,
            cluster_bytes,
        };
        Fat::from_layout(&mut Cursor::new(&image), kind, layout, start).is_some()
    };
    let largest = [(FsKind::Fat32, 512 << 10), (FsKind::ExFat, 32 << 20)];
    for (kind, largest) in largest {
        for bytes in [512, 4096, largest] {
            assert!(is_one(kind, 1 << 20, bytes), "{kind:?} {bytes}");
        }
        for bytes in [0, 1, 256, 3000, 2 * largest, u64::MAX] {
            assert!(!is_one(kind, 1 << 20, bytes), "{kind:?} {bytes}");
        }
        for start in [(4 << 20) + 1, u64::MAX] {
            assert!(!is_one(kind, start, 4096), "behind the medium");
        }
    }
}

#[test]
fn half_a_fat32_cluster_number_is_completed_by_an_image() {
    // Windows clears the upper half when it deletes a file. The first of these
    // lies 65,536 clusters behind a file that still exists.
    let mut volume = FatVolume::fat32(40 * 1024 * 1024, SECTOR);
    let kept = volume.write(FatVolume::ROOT, "kept.txt", &[1]);
    volume.rename(&kept, FatVolume::ROOT, "renamed.txt");
    volume.write(FatVolume::ROOT, "large.mov", &vec![1; 65_535 * SECTOR]);
    let names = ["first.jpg", "second.jpg", "notes.txt"];
    let files = [(1, 5000), (2, 7000), (3, 600)].map(|(mark, len)| content(len, mark));
    let files = [0, 1, 2].map(|at| volume.write(FatVolume::ROOT, names[at], &files[at]));
    for file in &files {
        volume.delete(file);
    }
    let [first, second, notes] = &files;
    let whole = volume.into_bytes();
    let mut cleared = whole.clone();
    for file in &files {
        let entry = *file.entries.last().expect("an entry");
        cleared[entry + 20..entry + 22].fill(0);
    }

    let tier = Confidence::ContiguousCarve;
    let found = fat_files(&whole, &[first, second]);
    assert_placed(&found, &[(first, tier), (second, tier), (notes, tier)]);
    assert_eq!(found.len(), 3, "a new name is no deletion");
    // Nothing shows where the notes were, and half a number is no place.
    let found = fat_files(&cleared, &[first, second]);
    assert_placed(&found, &[(first, tier), (second, tier)]);
    assert_eq!(found.len(), 3, "the notes are still known to have existed");
}

#[test]
fn a_deleted_fat32_folder_has_whole_numbers_or_halves_of_its_own() {
    let mut volume = FatVolume::fat32(40 * 1024 * 1024, SECTOR);
    let low = volume.folder(FatVolume::ROOT, "low", 1);
    let before = volume.write(low, "before.txt", &content(700, 1));
    volume.write(FatVolume::ROOT, "large.mov", &vec![1; 70_000 * SECTOR]);
    let camera = volume.folder(FatVolume::ROOT, "DCIM", 1);
    let photo = volume.write(camera, "photo.jpg", &content(5000, 2));
    let notes = volume.write(camera, "notes.txt", &content(600, 3));
    // Something that does not clear them deleted one file of the root.
    let other = volume.write(FatVolume::ROOT, "other.txt", &content(600, 4));
    volume.delete(&other);
    let formatted = volume.clone().reformatted(SECTOR).into_bytes();
    for file in [&photo, &notes] {
        volume.delete(file);
    }
    volume.delete_folder(camera);
    let mut cleared = volume.into_bytes();
    for file in [&photo, &notes] {
        let entry = *file.entries.last().expect("an entry");
        cleared[entry + 20..entry + 22].fill(0);
    }

    let tier = Confidence::ContiguousCarve;
    let found = fat_files(&cleared, &[&photo]);
    assert_placed(&found, &[(&photo, tier), (&other, tier)]);
    assert_eq!(found.len(), 3, "the notes are still known to have existed");
    // What was never deleted has its whole number, however low that is.
    let found = fat_files(&formatted, &[&photo]);
    assert_placed(&found, &[&before, &photo, &notes].map(|file| (file, tier)));
}

#[test]
fn an_image_is_that_of_the_entry_that_says_most_of_its_place() {
    let mut volume = FatVolume::fat32(40 * 1024 * 1024, SECTOR);
    volume.write(FatVolume::ROOT, "large.mov", &vec![1; 70_000 * SECTOR]);
    let folders = ["first", "second", "third"];
    let folders = folders.map(|name| volume.folder(FatVolume::ROOT, name, 1));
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

    // What deleted the second folder cleared the upper halves. Two entries state
    // the lower half of where another file lies, one as its whole number.
    let mut image = volume.into_bytes();
    for (at, other) in [(1, 2), (2, 2), (3, 4)] {
        let [entry, other] = [at, other].map(|at| *files[at].entries.last().expect("an entry"));
        image[entry + 20..entry + 22].fill(0);
        image.copy_within(other + 26..other + 28, entry + 26);
    }
    let there = [&files[0], &files[2], &files[4]];
    let found = fat_files(&image, &there);

    assert_placed(
        &found,
        &there.map(|file| (file, Confidence::ContiguousCarve)),
    );
    assert_eq!(found.len(), 5);
}

#[test]
fn the_files_of_a_deleted_folder_have_their_names_and_places() {
    for (kind, mut volume) in fat_volumes(64) {
        let gap = volume.write(FatVolume::ROOT, "gap.txt", &content(FAT_CLUSTER, 1));
        let camera = volume.folder(FatVolume::ROOT, "DCIM", 1);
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

        let found = fat_files(&volume.into_bytes(), &[&around]);

        let tiers = match kind {
            FsKind::ExFat => [Confidence::FsMetadata; 2],
            _ => [Confidence::Reassembled, Confidence::ContiguousCarve],
        };
        assert_placed(&found, &[(&around, tiers[0]), (&next, tiers[1])]);
        assert_eq!(found.len(), 3, "the folders themselves are no files");
        assert!(found.iter().all(|file| file.timestamps.created.is_some()));
    }
}

#[test]
fn a_quick_format_leaves_the_names_of_what_was_in_a_folder() {
    let names = ["vacation-photo.jpg", "IMG_0042.JPG", "à noite.txt"];
    for (kind, mut volume) in fat_volumes(64) {
        let camera = volume.folder(FatVolume::ROOT, "DCIM", 1);
        let files = names.map(|name| volume.write(camera, name, &content(5000, 1)));
        let short = files[1].entries[0];
        let mut image = volume.reformatted(FAT_CLUSTER).into_bytes();

        let tier = match kind {
            FsKind::ExFat => Confidence::FsMetadata,
            _ => Confidence::ContiguousCarve,
        };
        let found = fat_files(&image, &[&files[0]]);
        assert_placed(&found, &files.each_ref().map(|file| (file, tier)));

        if kind == FsKind::ExFat {
            // In the second half of 2019, a date has a byte that in FAT says the
            // entry is part of a long name.
            let entries = &files[0].entries;
            image[entries[0] + 10..entries[0] + 12].copy_from_slice(&[0x01, 0x4F]);
            reseal_exfat(&mut image, entries);
            assert_eq!(fat_files(&image, &[]).len(), files.len());
        } else {
            // No name begins with the mark of a deleted entry, so another byte
            // is there instead. Which character it is depends on the language.
            image[short] = 0x05;
            let found = fat_files(&image, &[]);
            let name = Some("\u{FFFD}MG_0042.JPG");
            assert!(found.iter().any(|file| file.name.as_deref() == name));
        }
    }
}

#[test]
fn a_fat_file_is_in_the_folder_that_lists_it() {
    let names = ["photo.jpg", "in the root.jpg"];
    for (kind, mut volume) in fat_volumes(64) {
        // The inner folder and its picture are in front of the outer one.
        let gaps = [1, 5000].map(|len| volume.write(FatVolume::ROOT, "gap", &vec![0; len]));
        let camera = volume.folder(FatVolume::ROOT, "DCIM", 1);
        for gap in &gaps {
            volume.delete(gap);
        }
        let trip = volume.folder(camera, "holidays in Olinda", 1);
        let photo = volume.write(trip, names[0], &content(5000, 1));
        let other = volume.write(FatVolume::ROOT, names[1], &content(5000, 2));
        let beside = volume.write(camera, "beside.jpg", &content(5000, 3));

        // Both files are deleted, and then the folder as well. Another can have
        // been where it was.
        let mut deleted = volume.clone();
        for file in [&photo, &other] {
            deleted.delete(file);
        }
        let found = fat_files(&deleted.clone().into_bytes(), &[]);
        let folders = names.map(|name| folder_of(&found, name));
        let expected = [Some("/DCIM/holidays in Olinda"), Some("/")];
        assert_eq!(folders, expected, "{kind:?}");
        deleted.delete_folder(trip);
        let after = deleted.clone().reformatted(FAT_CLUSTER);
        for (volume, shown) in [(deleted, &[][..]), (after, &[&photo, &beside])] {
            let found = fat_files(&volume.into_bytes(), shown);
            assert_eq!(folder_of(&found, names[0]), None, "{kind:?}");
        }

        // A quick format took the name of the outer folder, and what the root
        // listed. One of exFAT does not state where it lies, so only a picture
        // shows that it is of a volume laid out like this one.
        let inner = volume.offset_of(trip);
        let mut volume = volume.reformatted(FAT_CLUSTER);
        let image = volume.clone().into_bytes();
        let shown = fat_files(&image, &[&photo, &beside]);
        assert_eq!(folder_of(&shown, names[0]), Some("holidays in Olinda"));
        let shown = fat_files(&image, &[&beside]);
        assert_eq!(folder_of(&shown, names[0]), Some("holidays in Olinda"));
        let found = fat_files(&image, &[&photo]);
        let expected = (kind != FsKind::ExFat).then_some("holidays in Olinda");
        assert_eq!(folder_of(&found, names[0]), expected, "{kind:?}");

        // A folder of today is where the inner one was. The outer one, to which
        // nothing leads, still has a name for that place.
        let music = volume.folder(FatVolume::ROOT, "Music", 1);
        assert_eq!(volume.offset_of(music), inner);
        let song = volume.write(music, "cover.jpg", &content(5000, 4));
        assert_eq!(song.plan.parts, photo.plan.parts);
        volume.delete(&song);
        let found = fat_files(&volume.into_bytes(), &[&song, &beside]);
        assert_eq!(folder_of(&found, "cover.jpg"), Some("/Music"), "{kind:?}");
    }
}

#[test]
fn a_folder_that_lost_its_first_sector_still_has_its_name() {
    for (kind, mut volume) in fat_volumes(64) {
        let camera = volume.folder(FatVolume::ROOT, "DCIM", 1);
        let trip = volume.folder(camera, "trip", 1);
        for _ in 0..16 {
            volume.write(trip, "OTHER.TXT", &[1]);
        }
        let photo = volume.write(trip, "photo.jpg", &content(5000, 1));
        let beside = volume.write(camera, "beside.jpg", &content(5000, 2));
        let at = volume.offset_of(trip);
        assert!(photo.entries.iter().all(|&entry| entry >= at + SECTOR));
        let mut image = volume.reformatted(FAT_CLUSTER).into_bytes();
        image[at..at + SECTOR].fill(0);
        let found = fat_files(&image, &[&photo, &beside]);
        assert_eq!(folder_of(&found, "photo.jpg"), Some("trip"), "{kind:?}");
    }
}

#[test]
fn a_long_name_that_lost_its_end_gives_way_to_the_short_one() {
    // A cluster has 16 entries, and the first one of the folder is lost. The
    // last part of a name comes first, and the short name behind all of them.
    let names = |others: usize, len: usize, is_deleted: bool| -> Vec<String> {
        let mut volume = FatVolume::fat32(256 * SECTOR, SECTOR);
        let folder = volume.folder(FatVolume::ROOT, "DCIM", 2);
        let mut files: Vec<FatFile> = (0..others)
            .map(|_| volume.write(folder, "OTHER.TXT", &[1]))
            .collect();
        let name = format!("{:n<1$}.jpg", "A long ", len - 4);
        files.push(volume.write(folder, &name, &[1]));
        for file in files.iter().filter(|_| is_deleted) {
            volume.delete(file);
        }
        let at = volume.offset_of(folder);
        let mut image = volume.reformatted(SECTOR).into_bytes();
        image[at..at + SECTOR].fill(0);
        let found = fat_files(&image, &[]).into_iter();
        found.map(|file| file.name.expect("a name")).collect()
    };
    let whole = "A long nnnnnnnnnnnnnnnnnnn.jpg";
    // Three parts, of which so many are still there. The first two entries of a
    // folder are links.
    for (others, parts) in [(11, 0), (12, 1), (13, 2), (14, 3)] {
        let (short, deleted) = match parts {
            3 => (whole, whole),
            _ => ("A_LONG~1.JPG", "__LONG~1.JPG"),
        };
        assert_eq!(names(others, whole.len(), false), [short], "{parts} parts");
        assert_eq!(names(others, whole.len(), true), [deleted], "{parts} parts");
    }
    // A name that fills all its parts looks the same as one that goes on.
    let full = format!("{:n<35}.jpg", "A long ");
    assert_eq!(names(14, full.len(), false), [full.as_str()]);
    assert_eq!(names(14, full.len(), true), ["__LONG~1.JPG"]);
}

#[test]
fn a_folder_nothing_leads_to_is_believed_when_its_pictures_are_there() {
    // Of these a folder of exFAT says nothing itself.
    let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, SECTOR);
    let folder = volume.folder(FatVolume::ROOT, "DCIM", 2);
    let other = volume.folder(FatVolume::ROOT, "one picture", 1);
    let photos = [(1, "1.jpg"), (2, "2.JPEG"), (3, "3.png"), (4, "4.jpg")];
    let photos = photos.map(|(mark, name)| volume.write(folder, name, &content(5000, mark)));
    let notes = [5, 6, 7].map(|mark| volume.write(folder, "notes.txt", &content(5000, mark)));
    let alone = volume.write(other, "alone.jpg", &content(5000, 8));
    let image = volume.reformatted(SECTOR).into_bytes();

    let [a, b, c, d] = &photos;
    let shown = [a, b, c, d, &alone];
    let folder = photos.iter().chain(&notes);
    let folder: Vec<_> = folder.map(|file| (file, Confidence::FsMetadata)).collect();
    // How long the image is that each of the pictures begins with.
    for (case, lens, is_believed) in [
        ("none", [0, 0, 0, 0, 0], false),
        ("one of the very length", [0, 0, 5000, 0, 0], true),
        ("most", [4000, 3000, 0, 2500, 0], true),
        ("half", [4000, 3000, 0, 0, 0], false),
        ("most, but short", [2000, 2000, 2000, 0, 0], false),
        ("the only one of a folder", [0, 0, 0, 0, 4000], false),
    ] {
        let pictures = lens.iter().zip(shown).filter(|(len, _)| **len > 0);
        let pictures = pictures.map(|(len, file)| Picture::first(*len, file));
        let pictures: Vec<Picture<'_>> = pictures.collect();
        let found = from_fat(&mut Cursor::new(&image), &image, 0, &pictures);
        assert_eq!(found.len(), 8, "{case}");
        let is_placed = found.iter().any(|file| !file.extents.is_empty());
        assert_eq!(is_placed, is_believed, "{case}");
        assert_placed(&found, if is_believed { &folder } else { &[] });
    }
}

#[test]
fn a_picture_whose_place_was_given_away_says_nothing_of_its_folder() {
    let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, SECTOR);
    let gap = volume.write(FatVolume::ROOT, "gap.txt", &content(5000, 0));
    let folder = volume.folder(FatVolume::ROOT, "DCIM", 2);
    volume.delete(&gap);
    let photos = [1, 2, 3, 4];
    let photos = photos.map(|mark| volume.write(folder, "photo.jpg", &content(5000, mark)));
    let mut volume = volume.reformatted(SECTOR);
    let later = volume.write(FatVolume::ROOT, "later.mov", &content(4000, 5));
    let [first, second, third, _] = &photos;
    assert_eq!(later.plan.offset(), first.plan.offset());
    let image = volume.into_bytes();

    // Two are half of what the folder lists, and most of what can be there.
    let pictures = [second, third].map(|file| Picture::first(4000, file));
    let found = from_fat(&mut Cursor::new(&image), &image, 0, &pictures);

    let placed = photos[1..]
        .iter()
        .map(|file| (file, Confidence::FsMetadata));
    assert_placed(&found, &placed.collect::<Vec<_>>());
    assert_eq!(found.len(), photos.len());
}

#[test]
fn entries_that_count_clusters_in_another_way_name_nothing() {
    let volumes = [4, 5].map(|before| fat_volumes(64).map(|(kind, volume)| (kind, before, volume)));
    let mut seen = HashSet::new();
    for (kind, before, mut volume) in volumes.into_iter().flatten() {
        volume.write(
            FatVolume::ROOT,
            "before.txt",
            &content(before * FAT_CLUSTER, 0),
        );
        let folder = volume.folder(FatVolume::ROOT, "DCIM", 1);
        let lies_at = volume.offset_of(folder) as u64;
        let files = [1, 2].map(|mark| volume.write(folder, "photo.jpg", &content(9000, mark)));
        volume.write(FatVolume::ROOT, "after.mov", &content(30 * FAT_CLUSTER, 3));
        let image = volume.reformatted(2 * FAT_CLUSTER).into_bytes();

        // By chance another picture begins where the first entry leads now.
        let found = fat_files(&image, &[]);
        assert_eq!(found.len(), files.len(), "{kind:?}");
        let volume = Fat::locate(&mut Cursor::new(&image), ByteOffset::new(0));
        let volume = volume.expect("a FAT volume").volume();
        let within = lies_at - volume.allocation_offset;
        seen.insert((kind, within.is_multiple_of(volume.allocation_bytes)));
        let first = found[0].source_object.expect("its first cluster");
        let at = volume.allocation_offset + (first - 2) * volume.allocation_bytes;
        let at = usize::try_from(at).expect("a small volume");
        let bytes = &image[at..at + 5000];
        let found = from_fat(
            &mut Cursor::new(&image),
            &image,
            0,
            &[Picture { at, bytes }],
        );

        assert_placed(&found, &[]);
    }
    assert_eq!(seen.len(), 6, "a cluster still begins there, or none does");

    // The number is right here. But a folder begins where a cluster does.
    let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
    let folder = volume.folder(FatVolume::ROOT, "DCIM", 1);
    let file = volume.write(folder, "notes.txt", &content(9000, 1));
    let at = volume.offset_of(folder);
    let mut image = volume.reformatted(FAT_CLUSTER).into_bytes();
    assert_placed(
        &fat_files(&image, &[]),
        &[(&file, Confidence::ContiguousCarve)],
    );
    image.copy_within(at..at + SECTOR, at + SECTOR);
    image[at..at + SECTOR].fill(0);
    let found = fat_files(&image, &[]);
    assert_placed(&found, &[]);
    assert_eq!(found.len(), 1);
}

#[test]
fn a_folder_is_not_believed_for_the_one_before_it() {
    // The first has a second cluster, which is full, says nothing of its place
    // and lies right before the other.
    let mut volume = FatVolume::fat32(256 * SECTOR, SECTOR);
    let gap = volume.write(FatVolume::ROOT, "gap.txt", &[1]);
    volume.write(FatVolume::ROOT, "between.txt", &[1]);
    volume.delete(&gap);
    let first = volume.folder(FatVolume::ROOT, "first", 2);
    let second = volume.folder(FatVolume::ROOT, "second", 1);
    let others: Vec<FatFile> = (0..30)
        .map(|_| volume.write(first, "OTHER.TXT", &content(SECTOR, 1)))
        .collect();
    let notes = volume.write(second, "notes.txt", &content(SECTOR, 2));
    let next = volume.offset_of(second) - SECTOR;
    assert!((next..next + SECTOR).contains(&others[29].entries[0]));

    let found = fat_files(&volume.reformatted(SECTOR).into_bytes(), &[]);

    // Two entries of the first cluster are links.
    let known = others[..14].iter().chain([&notes]);
    let known = known.map(|file| (file, Confidence::ContiguousCarve));
    assert_placed(&found, &known.collect::<Vec<_>>());
    assert_eq!(found.len(), 31);
}

#[test]
fn a_file_has_the_cluster_in_which_some_of_a_folder_is_left() {
    // A system writes no more of the last cluster than it has to.
    let mut volume = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
    let gap = volume.write(FatVolume::ROOT, "gap.txt", &content(FAT_CLUSTER, 1));
    let folder = volume.folder(FatVolume::ROOT, "older", 1);
    for _ in 0..30 {
        let other = volume.write(folder, "OTHER.TXT", &[1]);
        volume.delete(&other);
    }
    volume.delete_folder(folder);
    volume.delete(&gap);
    let last = volume.offset_of(folder);
    let photo = volume.write(FatVolume::ROOT, "photo.jpg", &content(FAT_CLUSTER + 100, 2));
    assert_eq!(photo.plan.parts, [(last - FAT_CLUSTER, FAT_CLUSTER + 100)]);
    volume.delete(&photo);
    let image = volume.into_bytes();
    assert_ne!(residue(&image[last..]).fat_folders, []);

    let found = fat_files(&image, &[&photo]);

    let is_it = |file: &&KnownFile| file.name.as_deref() == Some("photo.jpg");
    let photo = expect_extents(&photo.plan);
    assert_eq!(found.iter().find(is_it).expect("it").extents, photo);
}

#[test]
fn a_folder_of_the_other_family_lists_nothing() {
    for (kind, mut volume) in fat_volumes(64) {
        volume.write(FatVolume::ROOT, "before.txt", &content(4 * FAT_CLUSTER, 0));
        let folder = volume.folder(FatVolume::ROOT, "DCIM", 1);
        volume.write(folder, "a photograph of 2023.jpg", &content(5000, 1));
        let older = volume.into_bytes();
        let is_exfat = |kind: FsKind| kind == FsKind::ExFat;
        let mut volumes = fat_volumes(64).into_iter();
        let other = volumes.find(|(other, _)| is_exfat(*other) != is_exfat(kind));
        let (_, volume) = other.expect("one of the other family");
        let end = volume.offset_of(FatVolume::ROOT) + FAT_CLUSTER;
        let image = [&volume.into_bytes()[..end], &older[end..]].concat();
        assert!(!residue(&image).fat_folders.is_empty(), "{kind:?}");
        assert_eq!(fat_files(&image, &[]), [], "{kind:?}");
    }
}

#[test]
fn a_folder_inside_a_file_that_exists_lists_nothing() {
    for (kind, mut volume) in fat_volumes(64) {
        let folder = volume.folder(FatVolume::ROOT, "DCIM", 1);
        let photo = volume.write(folder, "photo.jpg", &content(5000, 1));
        let mut later = volume.clone();
        later.delete(&photo);
        let at = volume.offset_of(folder);
        let folder = later.into_bytes()[at..at + FAT_CLUSTER].to_vec();
        // The image of a disk, say. Until it is deleted as well.
        let copy = volume.write(FatVolume::ROOT, "disk.img", &folder);
        volume.delete(&photo);
        let known = |volume: &FatVolume| {
            let found = fat_files(&volume.clone().into_bytes(), &[]);
            let is_it = |file: &&KnownFile| file.name.as_deref() == Some("photo.jpg");
            found.iter().filter(is_it).count()
        };
        assert_eq!(known(&volume), 1, "{kind:?}");
        volume.delete(&copy);
        assert_eq!(known(&volume), 2, "{kind:?}");
    }
}

#[test]
fn a_fat_folder_is_read_to_its_end() {
    // Three clusters of entries. exFAT writes no chain for a folder in one
    // piece, and says so in its entry.
    for (kind, mut volume) in fat_volumes(256) {
        let folder = volume.folder(FatVolume::ROOT, "photos", 3);
        for _ in 0..90 {
            volume.write(folder, "one that is still there.jpg", &[1]);
        }
        let last = volume.write(folder, "last.jpg", &content(100, 1));
        assert!(last.entries[0] - volume.offset_of(folder) > 2 * FAT_CLUSTER);
        volume.delete(&last);
        let mut image = volume.into_bytes();
        if kind == FsKind::Fat32 {
            // The top four bits of a table entry mean nothing.
            for link in image[FAT32_TABLE_AT..][..256 * 4].as_chunks_mut::<4>().0 {
                link[3] |= 0xF0;
            }
        }
        let found = fat_files(&image, &[]);
        assert_eq!(found.len(), 1, "{kind:?}");
        assert_eq!(found[0].name.as_deref(), Some("last.jpg"), "{kind:?}");
    }

    // Without the table, a folder still has the cluster it begins in.
    for (kind, mut volume) in fat_volumes(64) {
        let folder = volume.folder(FatVolume::ROOT, "photos", 1);
        let file = volume.write(folder, "photo.jpg", &content(9000, 1));
        volume.delete(&file);
        let tables = volume.tables();
        let mut image = volume.into_bytes();
        for table in tables {
            image[table].fill(0);
        }
        let tier = match kind {
            FsKind::ExFat => Confidence::FsMetadata,
            _ => Confidence::ContiguousCarve,
        };
        assert_placed(&fat_files(&image, &[]), &[(&file, tier)]);
    }

    // A cluster may be larger than anything that is read at once.
    let cluster = 16 * 1024 * 1024;
    let mut volume = FatVolume::exfat(5 * cluster, cluster);
    let file = volume.write(FatVolume::ROOT, "photo.jpg", &content(9000, 1));
    volume.delete(&file);
    let found = fat_files(&volume.into_bytes(), &[&file]);
    assert_placed(&found, &[(&file, Confidence::FsMetadata)]);
}

#[test]
fn an_exfat_set_that_does_not_add_up_is_no_file() {
    let mut volume = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER);
    let files = [1, 2].map(|mark| {
        let name = format!("photo {mark}.jpg");
        volume.write(FatVolume::ROOT, &name, &content(9000, mark))
    });
    for file in &files {
        volume.delete(file);
    }
    let image = volume.into_bytes();
    assert_eq!(fat_files(&image, &[]).len(), 2);

    // A wrong size, and a count that takes in the entries of the next file.
    let head = files[0].entries[0];
    for (at, value) in [(files[0].entries[1] + 24, 77), (head + 1, 5)] {
        let mut image = image.clone();
        image[at] = value;
        let found = fat_files(&image, &[]);
        assert_placed(&found, &[(&files[1], Confidence::FsMetadata)]);
        assert_eq!(found.len(), 1);
    }
}

// APFS

/// Size of the container in every APFS case: the trees, and room for content.
const APFS_CONTAINER: usize = 1 << 20;

/// Bytes of each file of [`apfs_with`].
const APFS_FILE: usize = 2 * APFS_BLOCK;

/// What the leaves of an APFS volume have.
type ApfsLeaves<'a> = &'a [&'a [&'a ApfsFile]];

/// An APFS container in which the content of files of [`APFS_FILE`] bytes lies
/// one after another. No volume has them yet.
fn apfs_with<const N: usize>(names: [&str; N]) -> (ApfsContainer, [ApfsFile; N]) {
    let mut container = ApfsContainer::new(APFS_CONTAINER);
    let mut at = APFS_DATA_AT;
    let files = names.map(|name| {
        let file = container.add(&FilePlan::new(name, at, APFS_FILE));
        at += APFS_FILE;
        file
    });
    (container, files)
}

/// The place that [`apfs_with`] gives the file with this index.
fn apfs_place(index: usize) -> ByteRange {
    let at = APFS_DATA_AT + index * APFS_FILE;
    ByteRange::new(ByteOffset::new(at as u64), APFS_FILE as u64)
}

/// Makes each of `versions` all that the first volume has, in a transaction of
/// its own.
fn apfs_write(container: &mut ApfsContainer, versions: &[ApfsLeaves<'_>]) {
    for leaves in versions {
        container.write(APFS_VOLUME, leaves);
        container.commit();
    }
}

#[test]
fn a_deleted_apfs_file_has_its_name_its_times_and_its_place() {
    let (block, data) = (APFS_BLOCK, APFS_DATA_AT);
    for file in [
        FilePlan::new("shot.jpg", data, 3 * block),
        // In the order of the file, which is not that of the medium.
        FilePlan::fragmented(
            "holiday.jpg",
            &[
                (data + 4 * block, block),
                (data, 2 * block),
                (data + 8 * block, block),
            ],
        ),
        // Whole blocks are allocated, and the file ends inside the last.
        FilePlan::fragmented(
            "praia de março.jpg",
            &[(data + 4 * block, block), (data, block + 1234)],
        ),
    ] {
        let image = apfs_container(APFS_CONTAINER, &file);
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
            extents: expect_extents(&file),
            confidence: Confidence::FsMetadata,
            source_object: Some(16),
        };
        let found = from_apfs(&image);
        assert_eq!(found, [expected]);
        assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
    }
}

#[test]
fn an_apfs_file_comes_back_without_what_its_inode_does_not_say() {
    const BEFORE_1970: u64 = u64::MAX;
    for (name, made) in [("", 0), ("cut\0off.jpg", BEFORE_1970)] {
        let (mut container, [mut file]) = apfs_with([name]);
        file.created = made;
        apfs_write(&mut container, &[&[&[&file]], &[&[]]]);

        let found = from_apfs(&container.into_bytes());

        let [file] = found.as_slice() else {
            panic!("one file, not {found:?}")
        };
        assert_eq!(file.name, None);
        assert_eq!(file.timestamps.created, None);
        assert_eq!(file.extents, [apfs_place(0)]);
    }
}

#[test]
fn a_deleted_apfs_file_is_found_however_deep_the_trees_are() {
    let (mut container, mut files) = apfs_with(["kept.jpg"; 12]);
    files[5].name = "gone.jpg".to_owned();
    let files: Vec<&ApfsFile> = files.iter().collect();
    // A leaf for each, and three children to a node.
    let before: Vec<&[&ApfsFile]> = files.chunks(1).collect();
    let after = [&before[..5], &before[6..]].concat();
    apfs_write(&mut container, &[&before, &after]);
    let map = container.object_map_offsets(APFS_VOLUME);
    assert!(map.len() > 4, "the map must have more than two levels");

    let expected = ("gone.jpg", apfs_place(5), Confidence::FsMetadata);
    let found = from_apfs(&container.into_bytes());
    assert_deleted(&found, &[expected], "the sixth of twelve");
}

#[test]
fn an_apfs_file_is_as_the_last_leaf_with_all_of_it_describes_it() {
    let (mut container, [file, other]) = apfs_with(["IMG_0042.JPG", "other.jpg"]);
    let half = APFS_BLOCK as u64;
    let mut begun = file.clone();
    (begun.size, begun.allocated, begun.extents[0].len) = (half, half, half);
    let renamed = ApfsFile {
        name: "beach.jpg".to_owned(),
        ..file
    };
    apfs_write(
        &mut container,
        &[&[&[&begun, &other]], &[&[&renamed, &other]]],
    );

    // Its deletion takes the name first. When nothing has it open any more, its
    // extents go, from the front on.
    let open = ApfsFile {
        links: 0,
        ..renamed
    };
    let mut emptied = open.clone();
    let extent = &mut emptied.extents[0];
    (extent.at, extent.len, extent.block) = (half, half, extent.block + 1);
    let steps: [(&str, &[&ApfsFile]); 3] = [
        ("open", &[&open, &other]),
        ("emptied", &[&emptied, &other]),
        ("gone", &[&other]),
    ];
    let expected = [("beach.jpg", apfs_place(0), Confidence::FsMetadata)];
    for (step, files) in steps {
        apfs_write(&mut container, &[&[files]]);
        let found = from_apfs(&container.clone().into_bytes());
        assert_deleted(&found, &expected, step);
    }
}

#[test]
fn an_apfs_file_that_grew_is_as_the_last_leaf_with_all_of_it_describes_it() {
    let block = |index| (APFS_DATA_AT + index * APFS_BLOCK, APFS_BLOCK);
    let plan = FilePlan::fragmented("before.jpg", &[block(0), block(2)]);
    for is_in_two_leaves in [false, true] {
        let mut container = ApfsContainer::new(APFS_CONTAINER);
        let file = container.add(&plan);
        let other = container.add(&FilePlan::new("other.jpg", block(4).0, APFS_BLOCK));
        // It goes on in a leaf that is gone.
        let grown = ApfsFile {
            name: "after.jpg".to_owned(),
            size: file.size + 1,
            allocated: file.allocated + APFS_BLOCK as u64,
            ..file.clone()
        };
        let (first, rest) = file.split(1);
        let before: ApfsLeaves<'_> = if is_in_two_leaves {
            &[&[&first], &[&rest, &other]]
        } else {
            &[&[&file, &other]]
        };
        let versions = [before, &[&[&grown, &other]], &[&[&other]]];
        apfs_write(&mut container, &versions);
        let image = container.into_bytes();

        let found = from_apfs(&image);

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name.as_deref(), Some("before.jpg"));
        assert_recovers_the_planted_bytes(&image, &plan, &found[0].extents);
    }
}

#[test]
fn an_apfs_file_is_as_the_last_leaf_that_says_where_any_of_it_lies() {
    let block = |index| (APFS_DATA_AT + index * APFS_BLOCK, APFS_BLOCK);
    let mut container = ApfsContainer::new(APFS_CONTAINER);
    let file = container.add(&FilePlan::fragmented("before.jpg", &[block(0), block(2)]));
    let other = container.add(&FilePlan::new("other.jpg", block(4).0, APFS_BLOCK));
    // Both go on in leaves that are gone.
    let (before, _) = file.split(1);
    let (mut after, _) = file.split(0);
    after.name = "after.jpg".to_owned();
    let versions: [ApfsLeaves<'_>; 3] = [&[&[&before, &other]], &[&[&after, &other]], &[&[&other]]];
    apfs_write(&mut container, &versions);

    let first = ByteRange::new(ByteOffset::new(APFS_DATA_AT as u64), APFS_BLOCK as u64);
    let expected = ("before.jpg", first, Confidence::FsMetadata);
    let found = from_apfs(&container.into_bytes());
    assert_deleted(&found, &[expected], "the later one says nothing of it");
}

#[test]
fn an_apfs_file_can_go_on_in_the_next_leaf() {
    let mut container = ApfsContainer::new(APFS_CONTAINER);
    let plan = |name, at| {
        let first = (APFS_DATA_AT + (at + 3) * APFS_BLOCK, APFS_BLOCK);
        let second = (APFS_DATA_AT + at * APFS_BLOCK, APFS_BLOCK);
        FilePlan::fragmented(name, &[first, second])
    };
    let [gone, kept] = [plan("gone.jpg", 0), plan("kept.jpg", 8)];
    let parts = [&gone, &kept].map(|plan| container.add(plan).split(1));
    let [(gone_first, gone_rest), (first, rest)] = &parts;
    let before: ApfsLeaves<'_> = &[&[gone_first], &[gone_rest, first], &[rest]];
    apfs_write(&mut container, &[before, &[&[first], &[rest]]]);
    let image = container.into_bytes();

    let found = from_apfs(&image);

    let [file] = found.as_slice() else {
        panic!("one file, not {found:?}")
    };
    assert_eq!(file.name.as_deref(), Some("gone.jpg"));
    assert_recovers_the_planted_bytes(&image, &gone, &file.extents);
}

#[test]
fn the_leaves_of_an_apfs_file_are_those_of_one_version() {
    let block = |index| APFS_DATA_AT + index * APFS_BLOCK;
    let place = |index| ByteRange::new(ByteOffset::new(block(index) as u64), APFS_BLOCK as u64);
    let mut container = ApfsContainer::new(APFS_CONTAINER);
    let parts = [(block(4), APFS_BLOCK), (block(0), APFS_BLOCK)];
    let plan = FilePlan::fragmented("old.jpg", &parts);
    let (old, old_rest) = container.add(&plan).split(1);
    let other = container.add(&FilePlan::new("other.jpg", block(8), APFS_BLOCK));
    // Its second block was written again, which puts it elsewhere.
    let new = ApfsFile {
        name: "new.jpg".to_owned(),
        ..old.clone()
    };
    let mut new_rest = old_rest.clone();
    new_rest.extents[0].block += 2;
    let [old_leaves, new_leaves] = [[&old, &old_rest], [&new, &new_rest]].map(|[first, rest]| {
        apfs_write(&mut container, &[&[&[first], &[rest, &other]]]);
        container.leaf_offsets(APFS_VOLUME)
    });
    apfs_write(&mut container, &[&[&[&other]]]);
    let image = container.into_bytes();

    // What was written over since, and what is left of the file.
    for (lost, expected) in [
        (vec![], ("new.jpg", vec![place(4), place(2)])),
        (vec![new_leaves[0]], ("old.jpg", vec![place(4), place(0)])),
        // The last that is known of where it goes on.
        (vec![new_leaves[1]], ("new.jpg", vec![place(4), place(0)])),
        // Its leaf says that it was allocated more.
        (
            vec![new_leaves[1], old_leaves[1]],
            ("new.jpg", vec![place(4)]),
        ),
    ] {
        let mut image = image.clone();
        for at in lost {
            image[at..at + APFS_BLOCK].fill(0);
        }
        let found = from_apfs(&image);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name.as_deref(), Some(expected.0));
        assert_eq!(found[0].extents, expected.1);
    }
}

#[test]
fn an_apfs_file_does_not_go_on_in_another_volume() {
    // Both volumes give the same number to a file. One of them has lost the
    // leaf in which its file goes on.
    let mut container = ApfsContainer::new(APFS_CONTAINER);
    let block = |index| (APFS_DATA_AT + index * APFS_BLOCK, APFS_BLOCK);
    let long = FilePlan::fragmented("long.jpg", &[block(0), block(2), block(4)]);
    let short = FilePlan::fragmented("short.jpg", &[block(6), block(8)]);
    let long = container.add(&long);
    let short = ApfsFile {
        number: long.number,
        stream: long.stream,
        created: long.created + 1,
        ..container.add(&short)
    };
    let volumes = [(APFS_VOLUME, long), (APFS_VOLUME + 1, short)];
    for (volume, file) in &volumes {
        let (first, rest) = file.split(1);
        container.write(*volume, &[&[&first], &[&rest]]);
    }
    container.commit();
    let lost = container.leaf_offsets(APFS_VOLUME)[1];
    for (volume, _) in &volumes {
        container.write(*volume, &[&[]]);
    }
    container.commit();
    let mut image = container.into_bytes();
    image[lost..lost + APFS_BLOCK].fill(0);

    let found = from_apfs(&image);

    let blocks: Vec<_> = found
        .iter()
        .map(|file| (file.name.as_deref(), file.extents.len()))
        .collect();
    assert_eq!(blocks, [(Some("long.jpg"), 1), (Some("short.jpg"), 2)]);
}

#[test]
fn a_deleted_apfs_file_is_in_the_folders_as_they_were_last() {
    let (mut container, [mut gone]) = apfs_with(["gone.jpg"]);
    let (photos, mut year) = (container.folder("Photos"), container.folder("2008"));
    (year.parent, gone.parent) = (photos.number, year.number);
    let renamed = ApfsFile {
        name: "Photos of us".to_owned(),
        ..photos.clone()
    };
    let before = [&gone, &photos, &year];
    apfs_write(&mut container, &[&[&before], &[&[&renamed, &year]]]);
    let folder = Some("/Photos of us/2008");
    let found = from_apfs(&container.clone().into_bytes());
    assert_eq!(folder_of(&found, "gone.jpg"), folder, "they are there");
    apfs_write(&mut container, &[&[&[]]]);
    let found = from_apfs(&container.clone().into_bytes());
    assert_eq!(folder_of(&found, "gone.jpg"), folder, "they are gone too");

    // Another volume has a folder with the same number, and nothing says which
    // of them a leaf is of.
    let theirs = ApfsFile {
        created: year.created + 1,
        ..year
    };
    container.write(APFS_VOLUME + 1, &[&[&theirs]]);
    container.commit();
    let found = from_apfs(&container.into_bytes());
    assert_eq!(folder_of(&found, "gone.jpg"), None);
}

#[test]
fn a_copy_of_an_apfs_file_has_the_extents_of_the_original() {
    let (container, [original]) = apfs_with(["original.jpg"]);
    // They are listed once, under the number of the original.
    let copy = ApfsFile {
        number: original.number + 1,
        name: "copy.jpg".to_owned(),
        extents: Vec::new(),
        ..original.clone()
    };
    let alone = ApfsFile {
        extents: original.extents.clone(),
        ..copy.clone()
    };
    let names = ["original.jpg", "copy.jpg"];
    let both = names.map(|name| (name, apfs_place(0), Confidence::FsMetadata));
    let cases: [(&[&ApfsFile], _); 3] = [
        (&[&original], &both[1..]),
        (&[&alone], &both[..1]),
        (&[], &both[..]),
    ];
    for (left, gone) in cases {
        let mut container = container.clone();
        apfs_write(&mut container, &[&[&[&original, &copy]], &[left]]);
        let files = apfs_files(&container.into_bytes());
        assert_deleted(&files.deleted, gone, &format!("{} deleted", gone.len()));
        let is_in_use = files.in_use.overlaps(apfs_place(0));
        assert_eq!(is_in_use, !left.is_empty(), "the other one has them");
    }
}

#[test]
fn an_apfs_file_ends_before_what_the_medium_does_not_have() {
    type Make = fn(&mut ApfsExtent);
    // The bytes of such an extent are not on the medium as they are in the file.
    let gaps: [(&str, Make); 5] = [
        ("a hole", |extent| extent.block = 0),
        ("encrypted", |extent| extent.flags = 1),
        ("encrypted with a key", |extent| extent.key = 5),
        ("not written", |extent| extent.flags = 2),
        ("outside the container", |extent| extent.block = 1 << 40),
    ];
    let first = (APFS_DATA_AT + 4 * APFS_BLOCK, APFS_BLOCK);
    let plan = FilePlan::fragmented("shot.jpg", &[first, (APFS_DATA_AT, APFS_FILE)]);
    for (gap, make) in gaps {
        for index in [0, 1] {
            let mut container = ApfsContainer::new(APFS_CONTAINER);
            let mut file = container.add(&plan);
            make(&mut file.extents[index]);
            apfs_write(&mut container, &[&[&[&file]], &[&[]]]);

            let place = [NOWHERE, expect_extents(&plan)[0]][index];
            let expected = [("shot.jpg", place, Confidence::FsMetadata)];
            let found = from_apfs(&container.into_bytes());
            assert_deleted(&found, &expected, &format!("{gap} at {index}"));
        }
    }
}

#[test]
fn a_former_apfs_leaf_is_read_long_after_its_checkpoint() {
    let (mut container, [file]) = apfs_with(["gone.jpg"]);
    apfs_write(&mut container, &[&[&[&file]]]);
    container.write(APFS_VOLUME, &[&[]]);
    for later in 1..6 {
        container.commit();
        // The ring has room for four checkpoints, today's included.
        let tier = if later < 4 {
            Confidence::FsMetadata
        } else {
            Confidence::JournalResidue
        };
        let found = from_apfs(&container.clone().into_bytes());
        let expected = ("gone.jpg", apfs_place(0), tier);
        assert_deleted(&found, &[expected], &format!("{later} checkpoints later"));
    }
}

#[test]
fn an_apfs_file_that_exists_is_not_deleted() {
    let (container, [one, gone, two]) = apfs_with(["1.jpg", "gone.jpg", "2.jpg"]);
    let renamed = ApfsFile {
        name: "renamed.jpg".to_owned(),
        ..one.clone()
    };
    let in_one: ApfsLeaves<'_> = &[&[&one, &gone, &two]];
    let cases: [(&str, ApfsLeaves<'_>, ApfsLeaves<'_>); 4] = [
        ("in one leaf", in_one, &[&[&one, &two]]),
        ("renamed", in_one, &[&[&renamed, &two]]),
        ("in more leaves", in_one, &[&[&one], &[&two]]),
        (
            "in fewer leaves",
            &[&[&one], &[&gone], &[&two]],
            &[&[&one, &two]],
        ),
    ];
    let expected = [("gone.jpg", apfs_place(1), Confidence::FsMetadata)];
    for (case, before, after) in cases {
        // The map keeps what a snapshot has beside what is there today.
        for has_snapshot in [false, true] {
            let mut container = container.clone();
            container.write(APFS_VOLUME, before);
            if has_snapshot {
                container.snapshot(APFS_VOLUME);
            }
            container.commit();
            apfs_write(&mut container, &[after]);
            let found = from_apfs(&container.into_bytes());
            assert_deleted(&found, &expected, &format!("{case}, {has_snapshot}"));
        }
    }
}

#[test]
fn an_apfs_file_that_only_a_snapshot_has_is_deleted() {
    let (mut container, [kept, gone]) = apfs_with(["kept.jpg", "gone.jpg"]);
    container.write(APFS_VOLUME, &[&[&kept], &[&gone]]);
    container.snapshot(APFS_VOLUME);
    container.commit();
    container.write(APFS_VOLUME, &[&[&kept]]);
    for _ in 0..5 {
        container.commit();
    }
    let files = apfs_files(&container.into_bytes());

    // The map of today still has its leaf, to which no tree leads.
    let expected = ("gone.jpg", apfs_place(1), Confidence::FsMetadata);
    assert_deleted(&files.deleted, &[expected], "in a snapshot");
    // Its extents are in use, but by the same file.
    assert!(!files.in_use.overlaps(apfs_place(1)));
    assert!(files.in_use.overlaps(apfs_place(0)));
}

#[test]
fn an_apfs_file_that_is_only_open_is_deleted() {
    let (mut container, [mut open, kept]) = apfs_with(["open.jpg", "kept.jpg"]);
    open.links = 0;
    apfs_write(&mut container, &[&[&[&open, &kept]]]);
    let found = apfs_files(&container.into_bytes());
    let [open, kept] = [("open.jpg", 0), ("kept.jpg", 1)]
        .map(|(name, index)| (name, apfs_place(index), Confidence::FsMetadata));
    assert_deleted(&found.deleted, &[open], "it has no name");
    assert_deleted(&found.existing, &[kept], "the other one has");
}

#[test]
fn an_apfs_object_counts_where_and_when_it_was_written() {
    let (mut container, [file]) = apfs_with(["kept.jpg"]);
    apfs_write(&mut container, &[&[&[&file]]]);
    // The leaf, the map of its volume, the volume and the map of volumes. A map
    // has a node.
    let objects = container.object_offsets()[..6].to_vec();
    let image = container.into_bytes();
    assert_deleted(&from_apfs(&image), &[], "it exists");

    let expected = ("kept.jpg", apfs_place(0), Confidence::JournalResidue);
    for at in objects {
        // Its number and its transaction. When either is another, something
        // else took the place, and nothing leads to the file.
        for stated in [8, 16] {
            let mut image = image.clone();
            image[at + stated] += 1;
            update_apfs_checksum(&mut image, at);
            let case = format!("byte {stated} of the object at {at}");
            assert_deleted(&from_apfs(&image), &[expected], &case);
        }
    }
}

#[test]
fn the_files_under_an_apfs_node_that_does_not_read_come_back() {
    let (mut container, [first, second]) = apfs_with(["1.jpg", "2.jpg"]);
    apfs_write(&mut container, &[&[&[&first], &[&second]]]);
    let root = container.object_offsets()[2];
    let mut image = container.into_bytes();
    assert_deleted(&from_apfs(&image), &[], "both are there");

    image[root + APFS_BLOCK - 1] ^= 0xFF;
    let names = [("1.jpg", 0), ("2.jpg", 1)];
    let expected = names.map(|(name, index)| (name, apfs_place(index), Confidence::FsMetadata));
    assert_deleted(&from_apfs(&image), &expected, "nothing leads to them");
}

#[test]
fn the_files_of_an_apfs_volume_are_deleted_with_it() {
    // Each volume counts its files from the same number on.
    let (mut container, [trip, other]) = apfs_with(["trip.jpg", "other.jpg"]);
    let other = ApfsFile {
        number: trip.number,
        stream: trip.stream,
        created: trip.created + 1,
        ..other
    };
    container.write(APFS_VOLUME, &[&[&other]]);
    container.write(APFS_VOLUME + 1, &[&[&trip]]);
    container.commit();
    let found = from_apfs(&container.clone().into_bytes());
    assert_deleted(&found, &[], "both are there");

    let mut emptied = container.clone();
    emptied.write(APFS_VOLUME + 1, &[&[]]);
    container.remove(APFS_VOLUME + 1);
    let expected = ("trip.jpg", apfs_place(0), Confidence::FsMetadata);
    for (mut container, case) in [(emptied, "its volume is there"), (container, "or not")] {
        container.commit();
        let found = from_apfs(&container.into_bytes());
        assert_deleted(&found, &[expected], case);
    }
}

#[test]
fn the_files_of_an_apfs_container_are_deleted_by_a_format() {
    let (mut container, [gone, kept]) = apfs_with(["gone.jpg", "kept.jpg"]);
    apfs_write(&mut container, &[&[&[&gone, &kept]], &[&[&kept]]]);
    // The next one counts its transactions and its files from the beginning. Of
    // the superblocks before it, the last is still there.
    let mut container = container.reformatted();
    let plan = FilePlan::new("new.jpg", APFS_DATA_AT + 2 * APFS_FILE, APFS_FILE);
    let new = ApfsFile {
        created: gone.created + 1,
        ..container.add(&plan)
    };
    assert_eq!(new.number, gone.number);
    apfs_write(&mut container, &[&[&[&new]]]);

    let names = [("gone.jpg", 0), ("kept.jpg", 1)];
    let expected = names.map(|(name, index)| (name, apfs_place(index), Confidence::JournalResidue));
    let found = from_apfs(&container.into_bytes());
    assert_deleted(&found, &expected, "after a format");
}

#[test]
fn an_apfs_container_in_another_is_told_from_it() {
    // It counts its blocks from its own beginning, so each of its numbers is
    // that of another block of the one around it.
    let (mut inner, [file]) = apfs_with(["inner.jpg"]);
    apfs_write(&mut inner, &[&[&[&file]], &[&[]]]);
    let objects = inner.object_offsets().to_vec();
    let inner = inner.into_bytes();
    let mut without_maps = inner.clone();
    for at in objects {
        if without_maps[at + 28] == 0xB {
            without_maps[at..at + APFS_BLOCK].fill(0);
        }
    }

    // One that was there before says so in its maps. In a file, it is part of
    // that.
    let at = APFS_CONTAINER;
    for (content, is_in_a_file) in [(&inner, false), (&inner, true), (&without_maps, true)] {
        let mut outer = ApfsContainer::new(2 * APFS_CONTAINER);
        let plan = FilePlan::new("disk.img", at, inner.len());
        let disk = ApfsFile {
            created: file.created + 1,
            ..outer.add(&plan.with_content(content.clone()))
        };
        let files: &[&ApfsFile] = if is_in_a_file { &[&disk] } else { &[] };
        apfs_write(&mut outer, &[&[files]]);
        let image = outer.into_bytes();
        assert_deleted(&from_apfs(&image), &[], "the outer one");
    }

    let mut image = vec![0; at];
    image.extend(&inner);
    let mut expected = apfs_place(0);
    expected.start = ByteOffset::new(expected.start.get() + at as u64);
    let expected = ("inner.jpg", expected, Confidence::FsMetadata);
    assert_deleted(&from_apfs(&image), &[expected], "the inner one");
}

#[test]
fn what_an_apfs_container_has_in_use_are_its_objects_and_its_extents() {
    let names = ["gone.jpg", "kept.jpg", "open.jpg"];
    let (mut container, [gone, kept, mut open]) = apfs_with(names);
    // It has no name any more, and is there until nothing has it open.
    open.links = 0;
    let files: &[&ApfsFile] = &[&gone, &kept, &open];
    apfs_write(&mut container, &[&[files], &[&files[1..]]]);

    // No file ever was where the superblocks are.
    let superblocks = container.superblock_offsets();
    let objects = container.object_offsets().iter();
    let objects = objects.filter(|at| !superblocks.contains(at));
    let second = APFS_DATA_AT + APFS_FILE;
    let places = objects.copied().chain([second, second + APFS_BLOCK]);
    let mut expected: Vec<usize> = places.map(|at| at / APFS_BLOCK).collect();
    expected.sort_unstable();
    let image = container.into_bytes();
    let files = apfs_files(&image);
    assert_eq!(units_in_use(&files, APFS_BLOCK, &image), expected);
}

#[test]
fn an_apfs_container_is_found_by_any_of_its_superblocks() {
    const AT: usize = 63 * SECTOR;
    let (mut container, [file]) = apfs_with(["shot.jpg"]);
    // More transactions than the ring has room for.
    let after: ApfsLeaves<'_> = &[&[]];
    apfs_write(&mut container, &[&[&[&file]], after, after, after, after]);
    let superblocks = container.superblock_offsets();
    let mut image = vec![0; AT];
    image.extend(container.into_bytes());
    let objects = residue(&image).apfs_objects;

    let expected = ByteRange::new(ByteOffset::new(AT as u64), APFS_CONTAINER as u64);
    let mut place = apfs_place(0);
    place.start = ByteOffset::new(place.start.get() + AT as u64);
    let found_by = |image: &[u8], anchor: usize| {
        let mut src = Cursor::new(image);
        let anchor = ByteOffset::new((AT + anchor) as u64);
        let fs = Apfs::locate(&mut src, anchor).expect("an APFS container");
        assert_eq!(fs.volume().range, expected, "{anchor:?}");
        assert_eq!(fs.volume().allocation_bytes, APFS_BLOCK as u64);
        let found = fs.recover_deleted(&mut src, &objects).deleted;
        assert_eq!(found[0].extents, [place], "{anchor:?}");
    };
    found_by(&image, 0);
    for &anchor in &superblocks {
        found_by(&image, anchor);
    }
    // A later format writes the first block, and leaves some of the others.
    image[AT..AT + APFS_BLOCK].fill(0);
    for &anchor in &superblocks {
        found_by(&image, anchor);
        image[AT + anchor..][..APFS_BLOCK / 2].fill(0);
    }
}

#[test]
fn an_apfs_container_without_a_superblock_begins_where_its_objects_say() {
    // Far enough in for the numbers of nodes to pass for blocks. There are more
    // of them than of the objects that are where their number says.
    const AT: usize = (32 << 20) + 63 * SECTOR;
    let names = ["1.jpg", "2.jpg", "3.jpg", "4.jpg", "5.jpg", "6.jpg"];
    let (mut container, files) = apfs_with(names);
    let leaves = files.each_ref().map(slice::from_ref);
    let leaves = leaves.map(|leaf| leaf.iter().collect::<Vec<_>>());
    let leaves: Vec<_> = leaves.iter().map(Vec::as_slice).collect();
    apfs_write(&mut container, &[&leaves]);
    let superblocks = container.superblock_offsets();
    let mut container = container.into_bytes();
    for at in superblocks.into_iter().chain([0]) {
        container[at..at + APFS_BLOCK].fill(0);
    }
    let from = |image: &[u8], other: Range<usize>| {
        let start = ByteOffset::new(other.start as u64);
        let others = [ByteRange::new(start, other.len() as u64)];
        let objects = residue(image).apfs_objects;
        let mut src = Cursor::new(image);
        let fs = Apfs::from_objects(&mut src, &objects, &others.into_iter().collect())?;
        let found = fs.recover_deleted(&mut src, &objects).deleted;
        Some((fs.volume().range, found))
    };
    let image = [vec![0; AT], container.clone()].concat();
    let start = ByteOffset::new(AT as u64);
    let mut expected = names.map(|name| (name, apfs_place(0), Confidence::JournalResidue));
    for (index, (_, place, _)) in expected.iter_mut().enumerate() {
        *place = apfs_place(index);
        place.start = ByteOffset::new(place.start.get() + AT as u64);
    }

    let (range, found) = from(&image, 0..0).expect("a container");
    assert_eq!(range.start, start);
    assert!(range.end_saturating().get() >= image.len() as u64);
    assert_deleted(&found, &expected, "without a superblock");

    // It ends where another begins that has one.
    let next = AT + APFS_DATA_AT + APFS_FILE;
    let (range, found) = from(&image, next..image.len()).expect("a container");
    assert_eq!(range, ByteRange::new(start, (next - AT) as u64));
    for (_, place, _) in &mut expected[1..] {
        *place = NOWHERE;
    }
    assert_deleted(&found, &expected, "in front of another");

    // What is left of the space that one had before it was made smaller.
    assert!(from(&image, AT..AT + APFS_BLOCK).is_none());

    // Two parts of one file do not agree on where the container begins. What
    // lies in another container has no say.
    let both = [image.clone(), container].concat();
    assert!(from(&both, 0..0).is_none());
    let (range, _) = from(&both, image.len()..both.len()).expect("the first");
    assert_eq!(range.start, start);
}

#[test]
fn an_apfs_container_is_read_as_its_last_whole_checkpoint_has_it() {
    let (mut container, [old, new]) = apfs_with(["old.jpg", "new.jpg"]);
    apfs_write(&mut container, &[&[&[&old]], &[&[&new]]]);
    let first = container.superblock_offsets()[0];
    let objects = container.object_offsets().to_vec();
    let image = container.into_bytes();

    // Nothing copied the last superblock to the first block.
    let mut pulled = image.clone();
    pulled.copy_within(first..first + APFS_BLOCK, 0);
    let expected = ("old.jpg", apfs_place(0), Confidence::FsMetadata);
    assert_deleted(&from_apfs(&pulled), &[expected], "the first block is old");

    // The last five objects before the checkpoint are the maps of the volume
    // and of the container, and the superblock of the volume. Without one of
    // them the file made last is only in a leaf that nothing leads to.
    let expected = ("new.jpg", apfs_place(1), Confidence::JournalResidue);
    let maps = objects.len() - 7..objects.len() - 2;
    for at in &objects[maps] {
        let mut broken = image.clone();
        broken[at + APFS_BLOCK - 1] ^= 0xFF;
        assert_deleted(&from_apfs(&broken), &[expected], &format!("without {at}"));
    }
}

#[test]
fn the_checksum_of_apfs_is_the_one_that_macos_writes() {
    // Two objects of the container that dfVFS has for its tests: a map, and a
    // list of what waits to be deleted. All words but these are zero.
    let map = [
        (0, 0xFFFD_116F),
        (4, 0x4002_EDD3),
        (8, 0x55),
        (16, 2),
        (24, 0x4000_000B),
        (40, 0x4000_0002),
        (44, 0x4000_0002),
        (48, 0x56),
    ];
    let reaper = [
        (0, 0x7FB3_0311_u32),
        (4, 0x004C_E949),
        (8, 0x401),
        (16, 1),
        (24, 0x8000_0011),
        (32, 1),
        (64, 1),
        (108, 0xF90),
    ];
    for words in [map, reaper] {
        let mut object = vec![0; APFS_BLOCK];
        for (at, word) in words {
            object = with_bytes(&object, at, &word.to_le_bytes());
        }
        let whole = ByteRange::new(ByteOffset::new(0), APFS_BLOCK as u64);
        assert_eq!(residue(&object).apfs_objects, [whole]);
        for at in [0, 7, 8, APFS_BLOCK - 1] {
            object[at] ^= 1;
            assert_eq!(residue(&object).apfs_objects, [], "{at}");
            object[at] ^= 1;
        }
    }
}

/// An APFS container with a deleted file, and where its objects lie: first of
/// all the leaf that has the file.
fn apfs_with_a_former_leaf() -> (Vec<u8>, Vec<usize>) {
    let (mut container, [file]) = apfs_with(["shot.jpg"]);
    apfs_write(&mut container, &[&[&[&file]], &[&[]]]);
    let objects = container.object_offsets().to_vec();
    (container.into_bytes(), objects)
}

#[test]
fn an_apfs_object_that_is_damaged_says_nothing() {
    let (mut image, objects) = apfs_with_a_former_leaf();
    assert_eq!(from_apfs(&image).len(), 1);
    // A byte the checksum covers.
    image[objects[0] + APFS_BLOCK - 1] ^= 0xFF;
    assert_deleted(&from_apfs(&image), &[], "a flipped byte");
}

#[test]
fn an_apfs_node_that_leads_to_itself_has_an_end() {
    let (image, objects) = apfs_with_a_former_leaf();
    for at in objects {
        let mut image = image.clone();
        make_apfs_node_cyclic(&mut image, at);
        // That this returns is what counts.
        assert!(from_apfs(&image).len() <= 1, "{at}");
    }
}

#[test]
fn an_apfs_node_has_no_more_records_than_fit() {
    let (image, objects) = apfs_with_a_former_leaf();
    let mut image = with_bytes(&image, objects[0] + 36, &u32::MAX.to_le_bytes());
    update_apfs_checksum(&mut image, objects[0]);

    let expected = ("shot.jpg", apfs_place(0), Confidence::FsMetadata);
    assert_deleted(&from_apfs(&image), &[expected], "4 billion records");
}

#[test]
fn an_apfs_superblock_that_does_not_add_up_locates_no_container() {
    let (image, _) = apfs_with_a_former_leaf();
    let start = ByteOffset::new(0);
    for keep in [0, 64, 1000, APFS_BLOCK - 1] {
        let cut = image[..keep].to_vec();
        let container = Apfs::locate(&mut Cursor::new(&cut), start);
        assert_eq!(container, None, "cut at {keep}");
    }

    // Blocks of 8 KiB, a ring without any blocks, and one in pieces.
    for (at, value) in [(36, 8192_u32), (104, 0), (104, 0x8000_0008)] {
        let mut image = with_bytes(&image, at, &value.to_le_bytes());
        update_apfs_checksum(&mut image, 0);
        let container = Apfs::locate(&mut Cursor::new(&image), start);
        assert_eq!(container, None, "{value:#x} at {at}");
        assert!(
            residue(&image)
                .headers
                .iter()
                .all(|anchor| anchor.at != start)
        );
    }
}

// btrfs

/// Size of the volume in every btrfs case: the trees, and room for content.
const BTRFS_VOLUME: usize = 1 << 20;

/// Bytes of each file of [`btrfs_with`].
const BTRFS_FILE: usize = 2 * BTRFS_SECTOR;

/// A btrfs volume in which the content of files of [`BTRFS_FILE`] bytes lies one
/// after another. No tree has them yet.
fn btrfs_with<const N: usize>(names: [&str; N]) -> (BtrfsVolume, [BtrfsFile; N]) {
    let mut volume = BtrfsVolume::new(BTRFS_VOLUME);
    let mut at = BTRFS_DATA_AT;
    let files = names.map(|name| {
        let file = volume.add(&FilePlan::new(name, at, BTRFS_FILE));
        at += BTRFS_FILE;
        file
    });
    (volume, files)
}

/// The place that [`btrfs_with`] gives the file with this index.
fn btrfs_place(index: usize) -> ByteRange {
    let at = BTRFS_DATA_AT + index * BTRFS_FILE;
    ByteRange::new(ByteOffset::new(at as u64), BTRFS_FILE as u64)
}

#[test]
fn a_deleted_btrfs_file_has_its_name_its_times_and_its_place() {
    let (sector, data) = (BTRFS_SECTOR, BTRFS_DATA_AT);
    for file in [
        FilePlan::new("shot.jpg", data, 3 * sector),
        // In the order of the file, which is not that of the medium.
        FilePlan::fragmented(
            "holiday.jpg",
            &[
                (data + 4 * sector, sector),
                (data, 2 * sector),
                (data + 8 * sector, sector),
            ],
        ),
        // Whole sectors are allocated, and the file ends inside the last.
        FilePlan::fragmented(
            "praia de março.jpg",
            &[(data + 4 * sector, sector), (data, sector + 1234)],
        ),
    ] {
        let image = btrfs_volume(BTRFS_VOLUME, &file);
        let at = |seconds| Some(UNIX_EPOCH + Duration::from_secs(seconds));
        let expected = KnownFile {
            name: Some(file.name.clone()),
            folder: Some("/".into()),
            timestamps: Timestamps {
                created: at(BTRFS_CREATED),
                modified: at(BTRFS_WRITTEN),
                deleted: None,
            },
            size: file.content.len() as u64,
            extents: expect_extents(&file),
            confidence: Confidence::FsMetadata,
            source_object: Some(257),
        };
        let found = from_btrfs(&image);
        assert_eq!(found, [expected]);
        assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
    }
}

#[test]
fn a_btrfs_file_has_its_part_of_an_extent() {
    let (mut volume, [mut file]) = btrfs_with(["shot.jpg"]);
    let sector = BTRFS_SECTOR as u64;
    (file.extents[0].skip, file.extents[0].len) = (sector, sector);
    file.size = sector;
    volume.write(BTRFS_FS_TREE, &[&[&file]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[]]);
    volume.commit();

    let at = ByteOffset::new(BTRFS_DATA_AT as u64 + sector);
    let part = ByteRange::new(at, sector);
    let expected = ("shot.jpg", part, Confidence::FsMetadata);
    assert_deleted(
        &from_btrfs(&volume.into_bytes()),
        &[expected],
        "the second half",
    );
}

#[test]
fn the_content_of_a_small_btrfs_file_is_in_its_leaf() {
    let mut volume = BtrfsVolume::new(BTRFS_VOLUME);
    let content = content(700, 3);
    let file = volume.add_inline("icon.png", &content);
    volume.write(BTRFS_FS_TREE, &[&[&file]]);
    let leaf = volume.leaf_offsets(BTRFS_FS_TREE)[0];
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[]]);
    volume.commit();
    let image = volume.into_bytes();

    let files = btrfs_files(&image);

    let [file] = files.deleted.as_slice() else {
        panic!("one file, not {:?}", files.deleted)
    };
    assert_eq!(held(&image, &file.extents), content);
    let place = file.extents[0].start.get();
    assert!((leaf as u64..(leaf + BTRFS_NODE) as u64).contains(&place));
    assert!(!files.in_use.contains(place), "no other file can have it");
}

#[test]
fn a_btrfs_file_ends_before_what_the_medium_does_not_have() {
    type Make = fn(&mut BtrfsExtent);
    // The bytes of such an extent are not on the medium as they are in the file.
    let gaps: [(&str, Make); 4] = [
        ("compressed", |extent| extent.compression = 1),
        ("encrypted", |extent| extent.encryption = 1),
        // One that was split has a place in the hole, which is no address.
        ("a hole", |extent| {
            (extent.address, extent.skip) = (0, extent.address);
        }),
        ("not written", |extent| extent.is_unwritten = true),
    ];
    let first = (BTRFS_DATA_AT + 4 * BTRFS_SECTOR, BTRFS_SECTOR);
    let plan = FilePlan::fragmented("shot.jpg", &[first, (BTRFS_DATA_AT, BTRFS_FILE)]);
    for (gap, make) in gaps {
        for index in [0, 1] {
            let mut volume = BtrfsVolume::new(BTRFS_VOLUME);
            // An older leaf has bytes there, which are not those of the file
            // any more.
            let mut file = volume.add(&plan);
            volume.write(BTRFS_FS_TREE, &[&[&file]]);
            volume.commit();
            make(&mut file.extents[index]);
            volume.write(BTRFS_FS_TREE, &[&[&file]]);
            volume.commit();
            volume.write(BTRFS_FS_TREE, &[&[]]);
            volume.commit();

            let place = [NOWHERE, expect_extents(&plan)[0]][index];
            assert_deleted(
                &from_btrfs(&volume.into_bytes()),
                &[("shot.jpg", place, Confidence::FsMetadata)],
                &format!("{gap} at {index}"),
            );
        }
    }
}

#[test]
fn a_btrfs_file_has_a_place_when_all_of_it_is_on_this_device() {
    // Of a mirrored chunk each device has all. Of a striped one it has a part,
    // and which one is not known.
    for (profile, place) in [(BTRFS_RAID1, btrfs_place(0)), (BTRFS_RAID0, NOWHERE)] {
        let mut volume = BtrfsVolume::with_profiles(BTRFS_VOLUME, 0, profile);
        let file = volume.add(&FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_FILE));
        volume.write(BTRFS_FS_TREE, &[&[&file]]);
        volume.commit();
        volume.write(BTRFS_FS_TREE, &[&[]]);
        volume.commit();

        assert_deleted(
            &from_btrfs(&volume.into_bytes()),
            &[("shot.jpg", place, Confidence::FsMetadata)],
            &format!("{profile:#x}"),
        );
    }
}

#[test]
fn a_btrfs_file_is_as_its_last_leaf_describes_it() {
    let (mut volume, [file, other]) = btrfs_with(["IMG_0042.JPG", "other.jpg"]);
    let half = BTRFS_FILE as u64 / 2;
    let mut begun = file.clone();
    (begun.size, begun.extents[0].len) = (half, half);
    let renamed = BtrfsFile {
        name: "beach.jpg".to_owned(),
        ..begun.clone()
    };
    for version in [&begun, &renamed] {
        volume.write(BTRFS_FS_TREE, &[&[version, &other]]);
        volume.commit();
    }

    // Its deletion takes the name first. What has it open can still write to it,
    // and when nothing has it open any more it is emptied.
    let open = BtrfsFile { links: 0, ..file };
    let emptied = BtrfsFile {
        size: 0,
        extents: Vec::new(),
        ..open.clone()
    };
    let steps: [(&str, &[&BtrfsFile]); 3] = [
        ("open", &[&open, &other]),
        ("emptied", &[&emptied, &other]),
        ("gone", &[&other]),
    ];
    let expected = [("beach.jpg", btrfs_place(0), Confidence::FsMetadata)];
    for (step, files) in steps {
        volume.write(BTRFS_FS_TREE, &[files]);
        volume.commit();
        let found = btrfs_files(&volume.clone().into_bytes());
        assert_deleted(&found.deleted, &expected, step);
        let other = ("other.jpg", btrfs_place(1), Confidence::FsMetadata);
        assert_deleted(&found.existing, &[other], step);
    }
}

#[test]
fn a_btrfs_file_without_content_is_neither_there_nor_deleted() {
    let (mut volume, files) = btrfs_with(["gone.jpg", "kept.jpg"]);
    let [gone, kept] = files.map(|file| BtrfsFile {
        size: 0,
        extents: Vec::new(),
        ..file
    });
    for files in [&[&gone, &kept][..], &[&kept]] {
        volume.write(BTRFS_FS_TREE, &[files]);
        volume.commit();
    }
    let found = btrfs_files(&volume.into_bytes());
    assert_eq!(found.deleted, []);
    assert_eq!(found.existing, []);
}

#[test]
fn a_btrfs_file_can_go_on_in_the_next_leaf() {
    let mut volume = BtrfsVolume::new(BTRFS_VOLUME);
    let plan = |name, at| {
        let first = (BTRFS_DATA_AT + (at + 3) * BTRFS_SECTOR, BTRFS_SECTOR);
        let second = (BTRFS_DATA_AT + at * BTRFS_SECTOR, BTRFS_SECTOR);
        FilePlan::fragmented(name, &[first, second])
    };
    let [gone, kept] = [plan("gone.jpg", 0), plan("kept.jpg", 8)];
    let parts = [&gone, &kept].map(|plan| volume.add(plan).split(1));
    let [(gone_first, gone_rest), (first, rest)] = &parts;
    let leaves: &[&[&BtrfsFile]] = &[&[gone_first], &[gone_rest, first], &[rest]];
    // A subvolume that was deleted, of which there is a snapshot.
    volume.write(256, leaves);
    volume.snapshot(257, 256);
    volume.write(BTRFS_FS_TREE, leaves);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[first], &[rest]]);
    volume.write(257, &[&[first], &[rest]]);
    volume.remove(256);
    volume.commit();
    let image = volume.into_bytes();

    let found = from_btrfs(&image);

    // Two trees had it, so it is deleted twice.
    assert_eq!(found.len(), 2);
    for file in found {
        assert_eq!(file.name.as_deref(), Some("gone.jpg"));
        assert_recovers_the_planted_bytes(&image, &gone, &file.extents);
    }
}

#[test]
fn a_former_btrfs_leaf_is_read_long_after_its_generation() {
    let (mut volume, [file]) = btrfs_with(["gone.jpg"]);
    volume.write(BTRFS_FS_TREE, &[&[&file]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[]]);
    for later in 1..6 {
        volume.commit();
        // The superblock names four generations, today's included.
        let tier = if later < 4 {
            Confidence::FsMetadata
        } else {
            Confidence::JournalResidue
        };
        let image = volume.clone().into_bytes();
        let expected = ("gone.jpg", btrfs_place(0), tier);
        assert_deleted(
            &from_btrfs(&image),
            &[expected],
            &format!("{later} generations later"),
        );
    }
}

#[test]
fn a_btrfs_file_that_exists_is_not_deleted_whatever_became_of_a_snapshot() {
    type Leaves<'a> = &'a [&'a [&'a BtrfsFile]];
    let names = ["1.jpg", "gone.jpg", "2.jpg", "3.jpg", "4.jpg"];
    let (volume, [one, gone, two, three, four]) = btrfs_with(names);
    // Each tree that had the file says so.
    let deleted = |image: Vec<u8>| -> HashSet<_> {
        let files = from_btrfs(&image).into_iter();
        files.map(|file| (file.name, file.extents)).collect()
    };
    let expected = HashSet::from([(Some("gone.jpg".to_owned()), vec![btrfs_place(1)])]);
    let cases: [(&str, Leaves<'_>, Leaves<'_>); 2] = [
        (
            "one leaf",
            &[&[&one, &gone, &two, &three, &four]],
            &[&[&one, &two, &three, &four]],
        ),
        (
            "several leaves",
            &[&[&one, &gone], &[&two], &[&three], &[&four]],
            &[&[&one], &[&two], &[&three], &[&four]],
        ),
    ];
    for (leaves, before, after) in cases {
        // Made and deleted again.
        let mut made = volume.clone();
        made.write(BTRFS_FS_TREE, before);
        made.commit();
        made.snapshot(256, BTRFS_FS_TREE);
        made.commit();
        made.write(BTRFS_FS_TREE, after);
        made.remove(256);
        made.commit();
        assert_eq!(deleted(made.into_bytes()), expected, "{leaves}, made");

        // It takes the place of what it is a snapshot of.
        let mut back = volume.clone();
        back.write(BTRFS_FS_TREE, &[&[]]);
        back.write(256, before);
        back.commit();
        back.snapshot(257, 256);
        back.commit();
        back.remove(256);
        back.commit();
        let image = back.clone().into_bytes();
        assert_deleted(&from_btrfs(&image), &[], &format!("{leaves}, in its place"));
        back.write(257, after);
        back.commit();
        assert_eq!(
            deleted(back.into_bytes()),
            expected,
            "{leaves}, in its place"
        );
    }
}

#[test]
fn a_btrfs_file_that_only_a_snapshot_has_is_deleted() {
    let (mut volume, [kept, gone]) = btrfs_with(["kept.jpg", "gone.jpg"]);
    volume.write(BTRFS_FS_TREE, &[&[&kept], &[&gone]]);
    volume.snapshot(256, BTRFS_FS_TREE);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[&kept]]);
    for _ in 0..5 {
        volume.commit();
    }
    let image = volume.into_bytes();

    // The leaf is that of a tree of today, so it is as good as any.
    let expected = ("gone.jpg", btrfs_place(1), Confidence::FsMetadata);
    assert_deleted(&from_btrfs(&image), &[expected], "in a snapshot");
    // Its extent is in use, but by the same file.
    let in_use = btrfs_files(&image).in_use;
    assert!(!in_use.overlaps(btrfs_place(1)));
    assert!(in_use.overlaps(btrfs_place(0)));
}

#[test]
fn the_files_of_a_btrfs_subvolume_are_deleted_with_it() {
    let (mut volume, [file, other]) = btrfs_with(["trip.jpg", "kept.jpg"]);
    volume.write(BTRFS_FS_TREE, &[&[&other]]);
    volume.write(256, &[&[&file]]);
    volume.commit();
    let expected = [("trip.jpg", btrfs_place(0), Confidence::FsMetadata)];
    // It loses its name first, and is taken apart later.
    volume.drop_references(256);
    volume.commit();
    assert_deleted(
        &from_btrfs(&volume.clone().into_bytes()),
        &expected,
        "released",
    );
    volume.remove(256);
    volume.commit();
    assert_deleted(&from_btrfs(&volume.into_bytes()), &expected, "removed");
}

#[test]
fn a_deleted_btrfs_file_is_in_the_folders_as_they_were_last() {
    let (mut volume, [mut gone]) = btrfs_with(["gone.jpg"]);
    let (photos, mut year) = (volume.folder("Photos"), volume.folder("2008"));
    (year.parent, gone.parent) = (photos.number, year.number);
    let renamed = BtrfsFile {
        name: "Photos of us".to_owned(),
        ..photos.clone()
    };
    // A subvolume counts from the same number on.
    let theirs = BtrfsFile {
        name: "Music".to_owned(),
        ..year.clone()
    };
    let song = BtrfsFile {
        name: "song.jpg".to_owned(),
        ..gone.clone()
    };
    // The name of a folder can be the first thing in a leaf.
    let rest = BtrfsFile {
        name: "Photos of 2008".to_owned(),
        is_continuation: true,
        ..photos.clone()
    };
    let before = [&gone, &photos, &year];
    volume.write(BTRFS_FS_TREE, &[&before]);
    volume.write(256, &[&[&song, &theirs]]);
    volume.commit();
    assert_eq!(from_btrfs(&volume.clone().into_bytes()), []);
    for (leaves, expected, case) in [
        (
            &[&[&renamed, &year][..]][..],
            "/Photos of us/2008",
            "the folders are there",
        ),
        (
            &[&[], &[&rest, &year]],
            "/Photos of 2008/2008",
            "the name begins a leaf",
        ),
        (&[&[]], "/Photos of 2008/2008", "all are gone"),
    ] {
        volume.write(BTRFS_FS_TREE, leaves);
        volume.write(256, &[&[&theirs]]);
        volume.commit();
        let found = from_btrfs(&volume.clone().into_bytes());
        let folders = ["gone.jpg", "song.jpg"].map(|name| folder_of(&found, name));
        // Nothing says what the one above is called in the subvolume.
        assert_eq!(folders, [Some(expected), Some("Music")], "{case}");
    }
}

#[test]
fn what_a_btrfs_volume_has_in_use_are_its_trees_and_its_extents() {
    let (mut volume, [gone, kept]) = btrfs_with(["gone.jpg", "kept.jpg"]);
    volume.write(BTRFS_FS_TREE, &[&[&gone, &kept]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[&kept]]);
    volume.commit();
    let blocks: Vec<usize> = volume.tree_block_offsets().to_vec();
    // The first half of the place goes to another file.
    let first = FilePlan::new("now.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let now = volume.add(&first);
    let mut later = volume.clone();
    later.write(BTRFS_FS_TREE, &[&[&kept, &now]]);
    later.commit();

    let sectors = |from: usize, len: usize| from / BTRFS_SECTOR..(from + len) / BTRFS_SECTOR;
    for (volume, files) in [(volume, 1..2), (later, 0..2)] {
        let has_now = files.start == 0;
        let blocks = if has_now {
            volume.tree_block_offsets()
        } else {
            &blocks
        };
        let mut expected: Vec<usize> = blocks
            .iter()
            .flat_map(|&at| sectors(at, BTRFS_NODE))
            .chain(sectors(BTRFS_DATA_AT + BTRFS_FILE, BTRFS_FILE))
            .chain(sectors(BTRFS_DATA_AT, BTRFS_SECTOR).filter(|_| has_now))
            .collect();
        expected.sort_unstable();
        let image = volume.into_bytes();
        let files = btrfs_files(&image);
        assert_eq!(units_in_use(&files, BTRFS_SECTOR, &image), expected);
        // What it lost since is for others to find out.
        assert_eq!(files.deleted[0].extents, [btrfs_place(0)]);
    }
}

#[test]
fn a_btrfs_file_is_where_its_chunk_was() {
    let (mut volume, [gone]) = btrfs_with(["gone.jpg"]);
    volume.write(BTRFS_FS_TREE, &[&[&gone]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[]]);
    volume.commit();
    volume.remove_chunk(BTRFS_DATA_AT);
    volume.commit();
    let old = ("gone.jpg", btrfs_place(0), Confidence::FsMetadata);
    let image = volume.clone().into_bytes();
    assert_deleted(&from_btrfs(&image), &[old], "the chunk was given up");

    // Another chunk gets the same addresses, and lies elsewhere.
    let at = BTRFS_DATA_AT + 32 * BTRFS_SECTOR;
    volume.add_chunk(BTRFS_DATA, at, 32 * BTRFS_SECTOR);
    let plan = FilePlan::new("later.jpg", at, BTRFS_FILE);
    let later = volume.add(&plan);
    assert_eq!(later.extents[0].address, gone.extents[0].address);
    volume.write(BTRFS_FS_TREE, &[&[&later]]);
    volume.commit();
    let image = volume.clone().into_bytes();
    assert_deleted(&from_btrfs(&image), &[old], "the addresses are used again");
    let in_use = btrfs_files(&image).in_use;
    assert!(!in_use.overlaps(btrfs_place(0)));
    assert!(in_use.overlaps(expect_extents(&plan)[0]));
    // The chunk is still there when the chunk tree is written again.
    volume.add_chunk(BTRFS_DATA, at + 32 * BTRFS_SECTOR, BTRFS_SECTOR);
    volume.write(BTRFS_FS_TREE, &[&[]]);
    volume.commit();
    let old = (old.0, old.1, Confidence::JournalResidue);
    let new = (
        "later.jpg",
        expect_extents(&plan)[0],
        Confidence::FsMetadata,
    );
    assert_deleted(
        &from_btrfs(&volume.into_bytes()),
        &[old, new],
        "both are deleted",
    );
}

#[test]
fn a_btrfs_file_is_found_after_its_trees_were_moved() {
    let mut volume = BtrfsVolume::new(2 * BTRFS_VOLUME);
    let place = |index| FilePlan::new("", BTRFS_DATA_AT + index * BTRFS_FILE, BTRFS_FILE);
    let [gone, kept] = [("gone.jpg", 0), ("kept.jpg", 1)].map(|(name, index)| BtrfsFile {
        name: name.to_owned(),
        ..volume.add(&place(index))
    });
    volume.write(BTRFS_FS_TREE, &[&[&gone, &kept]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[&kept]]);
    volume.commit();
    volume.relocate_trees(3 * BTRFS_VOLUME / 2, BTRFS_VOLUME / 2);
    let mut expected = ("gone.jpg", btrfs_place(0), Confidence::FsMetadata);
    for generations in 1..6 {
        volume.commit();
        if generations > 2 {
            expected.2 = Confidence::JournalResidue;
        }
        let image = volume.clone().into_bytes();
        assert_deleted(
            &from_btrfs(&image),
            &[expected],
            &format!("{generations} generations"),
        );
    }

    // The chunk tree is moved as well. Where the trees were is only in a leaf
    // that lies where that tree was.
    volume.add_chunk(BTRFS_SYSTEM, BTRFS_VOLUME, 8 * BTRFS_NODE);
    volume.commit();
    volume.remove_chunk(BTRFS_CHUNK_TREE_AT);
    volume.commit();
    assert_deleted(
        &from_btrfs(&volume.into_bytes()),
        &[expected],
        "the chunk tree is moved",
    );
}

#[test]
fn a_btrfs_block_is_read_from_its_other_copy() {
    let mut volume = BtrfsVolume::with_profiles(BTRFS_VOLUME, BTRFS_DUP, 0);
    let file = volume.add(&FilePlan::new("gone.jpg", BTRFS_DATA_AT, BTRFS_FILE));
    let kept = volume.add(&FilePlan::new(
        "kept.jpg",
        BTRFS_DATA_AT + BTRFS_FILE,
        BTRFS_FILE,
    ));
    volume.write(BTRFS_FS_TREE, &[&[&file, &kept]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[&kept]]);
    volume.commit();
    let image = volume.into_bytes();
    let expected = [("gone.jpg", btrfs_place(0), Confidence::FsMetadata)];
    let half = (BTRFS_DATA_AT - BTRFS_METADATA_AT) / 2;
    for lost in [0, half] {
        let mut image = image.clone();
        image[BTRFS_METADATA_AT + lost..][..half].fill(0);
        assert_deleted(&from_btrfs(&image), &expected, &format!("lost from {lost}"));
    }
}

#[test]
fn a_btrfs_address_that_was_written_again_is_not_followed() {
    // An earlier generation leads to a leaf of the volume, which has become one
    // of another tree. The files in it are those of that tree, and exist.
    let (mut volume, [gone, a, b]) = btrfs_with(["gone.jpg", "a.jpg", "b.jpg"]);
    volume.write(BTRFS_FS_TREE, &[&[&gone]]);
    volume.write(256, &[&[&a]]);
    let leaf = volume.leaf_offsets(BTRFS_FS_TREE)[0];
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[]]);
    volume.commit();
    volume.place_next_block_at(leaf);
    volume.write(256, &[&[&a, &b]]);
    volume.commit();

    assert_deleted(&from_btrfs(&volume.into_bytes()), &[], "written again");
}

#[test]
fn a_btrfs_volume_keeps_its_blocks_when_it_gets_another_identity() {
    let (mut volume, [gone, kept]) = btrfs_with(["gone.jpg", "kept.jpg"]);
    volume.write(BTRFS_FS_TREE, &[&[&gone, &kept]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[&kept]]);
    volume.commit();
    volume.change_fsid();

    let expected = ("gone.jpg", btrfs_place(0), Confidence::FsMetadata);
    assert_deleted(
        &from_btrfs(&volume.into_bytes()),
        &[expected],
        "another identity",
    );
}

#[test]
fn the_checksum_of_btrfs_is_crc_32c() {
    // The vectors of RFC 3720, B.4, and the one every catalogue of CRCs has.
    let counting: [u8; 32] = std::array::from_fn(|at| u8::try_from(at).expect("small"));
    for (bytes, sum) in [
        (&b"123456789"[..], 0xE306_9283),
        (&[0; 32], 0x8A91_36AA),
        (&[0xFF; 32], 0x62A8_AB43),
        (&counting, 0x46DD_794E),
    ] {
        assert_eq!(crc32c(bytes), sum, "{bytes:02X?}");
    }
}

/// A btrfs volume with a deleted file, and where the leaf lies that has it.
fn btrfs_with_a_former_leaf() -> (Vec<u8>, usize) {
    let (mut volume, [file]) = btrfs_with(["shot.jpg"]);
    volume.write(BTRFS_FS_TREE, &[&[&file]]);
    let leaf = volume.leaf_offsets(BTRFS_FS_TREE)[0];
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[]]);
    volume.commit();
    (volume.into_bytes(), leaf)
}

#[test]
fn a_btrfs_block_that_is_damaged_says_nothing() {
    let (image, leaf) = btrfs_with_a_former_leaf();
    assert_eq!(from_btrfs(&image).len(), 1);

    // A byte the checksum covers.
    let mut flipped = image.clone();
    flipped[leaf + BTRFS_NODE - 1] ^= 0xFF;
    assert_deleted(&from_btrfs(&flipped), &[], "a flipped byte");

    // The block of another volume, which a file can hold.
    let mut foreign = image.clone();
    foreign[leaf + 32] ^= 0xFF;
    update_btrfs_checksum(&mut foreign, leaf);
    assert_deleted(&from_btrfs(&foreign), &[], "another volume");
}

#[test]
fn a_btrfs_node_that_leads_to_itself_has_an_end() {
    let (image, leaf) = btrfs_with_a_former_leaf();
    let blocks = (leaf..BTRFS_DATA_AT).step_by(BTRFS_NODE);
    for at in blocks.filter(|&at| image[at + 32] != 0) {
        let mut image = image.clone();
        make_btrfs_node_cyclic(&mut image, at);
        // That this returns is what counts.
        assert!(from_btrfs(&image).len() <= 1, "{at}");
    }
}

#[test]
fn a_btrfs_leaf_has_no_more_items_than_fit() {
    let (mut image, leaf) = btrfs_with_a_former_leaf();
    image[leaf + 96..leaf + 100].copy_from_slice(&u32::MAX.to_le_bytes());
    update_btrfs_checksum(&mut image, leaf);

    let expected = ("shot.jpg", btrfs_place(0), Confidence::FsMetadata);
    assert_deleted(&from_btrfs(&image), &[expected], "4 billion items");
}

#[test]
fn a_btrfs_superblock_that_is_not_all_there_locates_no_volume() {
    let (image, _) = btrfs_with_a_former_leaf();
    for keep in [0, 64, 100, BTRFS_SUPERBLOCK_AT, BTRFS_SUPERBLOCK_AT + 2048] {
        let cut = image[..keep].to_vec();
        let volume = Btrfs::locate(&mut Cursor::new(&cut), BTRFS_ANCHOR, &[]);
        assert_eq!(volume, None, "cut at {keep}");
    }

    let mut flipped = image;
    flipped[BTRFS_SUPERBLOCK_AT + 100] ^= 0xFF;
    let volume = Btrfs::locate(&mut Cursor::new(&flipped), BTRFS_ANCHOR, &[]);
    assert_eq!(volume, None);
    assert_eq!(residue(&flipped).headers, []);
}

#[test]
fn a_btrfs_volume_is_found_by_the_copy_of_its_superblock() {
    // It is 64 MiB into the volume. A copy says which one it is, and so where
    // the volume begins.
    const COPY_AT: usize = 64 << 20;
    let file = FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let mut image = btrfs_volume(COPY_AT + BTRFS_SECTOR, &file);
    image[BTRFS_SUPERBLOCK_AT..][..BTRFS_SECTOR].fill(0);

    let mut src = Cursor::new(&image);
    let copy = ByteOffset::new(COPY_AT as u64);
    let fs = Btrfs::locate(&mut src, copy, &[]).expect("a btrfs volume");
    let volume = fs.volume();
    assert_eq!(volume.range.start, ByteOffset::new(0));
    assert_eq!(volume.range.len, image.len() as u64);
    assert_eq!(volume.allocation_bytes, BTRFS_SECTOR as u64);
    let found = fs.recover_deleted(&mut src, &[]).deleted;
    assert_eq!(found.len(), 1);
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn a_btrfs_volume_is_read_as_its_newest_superblock_has_it() {
    const COPY_AT: usize = 64 << 20;
    let mut volume = BtrfsVolume::new(COPY_AT + BTRFS_SECTOR);
    let file = volume.add(&FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_SECTOR));
    volume.write(BTRFS_FS_TREE, &[&[&file]]);
    volume.commit();
    let before = volume.clone().into_bytes();
    volume.write(BTRFS_FS_TREE, &[&[]]);
    volume.commit();
    let mut image = volume.into_bytes();
    // The last write to one of them was lost, and that is the one found.
    for lost in [BTRFS_SUPERBLOCK_AT, COPY_AT] {
        let last = image[lost..][..BTRFS_SECTOR].to_vec();
        image[lost..][..BTRFS_SECTOR].copy_from_slice(&before[lost..][..BTRFS_SECTOR]);
        let mut src = Cursor::new(&image);
        let lost_at = ByteOffset::new(lost as u64);
        let fs = Btrfs::locate(&mut src, lost_at, &[]).expect("a btrfs volume");
        let found = fs.recover_deleted(&mut src, &[]).deleted;
        assert_eq!(found.len(), 1, "{lost}");
        image[lost..][..BTRFS_SECTOR].copy_from_slice(&last);
    }
}

/// A btrfs volume with a deleted file and one that exists. What its trees are for
/// lies as `trees` says, and content as `data` does. It reaches further than its
/// chunks do.
fn btrfs_with_a_file_gone(trees: u64, data: u64) -> BtrfsVolume {
    let mut volume = BtrfsVolume::with_profiles(BTRFS_VOLUME, trees, data);
    volume.remove_chunk(BTRFS_DATA_AT);
    volume.add_chunk(BTRFS_DATA | data, BTRFS_DATA_AT, 16 * BTRFS_FILE);
    let [gone, kept] = [("gone.jpg", 0), ("kept.jpg", 1)].map(|(name, index)| {
        let at = BTRFS_DATA_AT + index * BTRFS_FILE;
        volume.add(&FilePlan::new(name, at, BTRFS_FILE))
    });
    volume.write(BTRFS_FS_TREE, &[&[&gone, &kept]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[&kept]]);
    volume.commit();
    volume
}

#[test]
fn a_btrfs_block_is_told_by_its_header() {
    let volume = btrfs_with_a_file_gone(0, 0);
    let blocks = volume.tree_block_offsets().to_vec();
    let mut image = volume.into_bytes();
    assert_eq!(residue(&image).btrfs_blocks.len(), blocks.len());
    for (at, bits, is_one) in [
        (56, 0x02, true),
        // Not written, and with other flags.
        (56, 0x01, false),
        (57, 0x01, false),
        // Its references are kept as they were before 2009.
        (63, 0x01, false),
        // Another checksum has more bytes.
        (4, 0x80, false),
        (31, 0x01, false),
    ] {
        image[blocks[1] + at] ^= bits;
        let others = blocks.len() - 1;
        let found = residue(&image).btrfs_blocks.len();
        assert_eq!(found, others + usize::from(is_one), "{at}");
        image[blocks[1] + at] ^= bits;
    }
}

#[test]
fn the_tree_of_devices_says_where_a_btrfs_volume_has_its_addresses_as_well() {
    let known = [("gone.jpg", btrfs_place(0), Confidence::FsMetadata)];
    // Nothing but a chunk says whether a device has a copy or a stripe. Without
    // one, no block is known to be of today.
    let unknown = ["gone.jpg", "kept.jpg"];
    let unknown = unknown.map(|name| (name, NOWHERE, Confidence::JournalResidue));
    for (data, expected) in [
        (0, &known[..]),
        (BTRFS_DUP, &known[..]),
        (BTRFS_RAID1, &unknown[..]),
        (BTRFS_RAID0, &unknown[..]),
    ] {
        let mut image = btrfs_with_a_file_gone(0, data).into_bytes();
        image[BTRFS_CHUNK_TREE_AT..BTRFS_METADATA_AT].fill(0);
        let blocks = residue(&image).btrfs_blocks;

        let files = btrfs_files_among(&image, &blocks);

        assert_deleted(&files.deleted, expected, &format!("{data:#x}"));
        assert!(!files.in_use.overlaps(btrfs_place(0)));
        let is_known = files.in_use.overlaps(btrfs_place(1));
        assert_eq!(is_known, expected == known, "{data:#x}");
    }
}

#[test]
fn a_btrfs_chunk_that_was_given_up_is_in_a_former_leaf_of_the_tree_of_devices() {
    let (mut volume, [gone]) = btrfs_with(["gone.jpg"]);
    volume.write(BTRFS_FS_TREE, &[&[&gone]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[]]);
    volume.commit();
    volume.remove_chunk(BTRFS_DATA_AT);
    volume.commit();
    // Another has the same addresses now, and lies elsewhere.
    let at = BTRFS_DATA_AT + 32 * BTRFS_SECTOR;
    volume.add_chunk(BTRFS_DATA, at, 32 * BTRFS_SECTOR);
    let plan = FilePlan::new("later.jpg", at, BTRFS_FILE);
    let later = volume.add(&plan);
    volume.write(BTRFS_FS_TREE, &[&[&later]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[]]);
    volume.commit();
    let mut image = volume.into_bytes();
    image[BTRFS_CHUNK_TREE_AT..BTRFS_METADATA_AT].fill(0);
    let blocks = residue(&image).btrfs_blocks;

    let files = btrfs_files_among(&image, &blocks);

    // No superblock leads as far back as to the first.
    let later = expect_extents(&plan)[0];
    let expected = [
        ("gone.jpg", btrfs_place(0), Confidence::JournalResidue),
        ("later.jpg", later, Confidence::FsMetadata),
    ];
    assert_deleted(&files.deleted, &expected, "in both chunks");

    image[BTRFS_SUPERBLOCK_AT..][..BTRFS_SECTOR].fill(0);
    let left = btrfs_volumes_left(&image, &[]);
    assert_eq!(left.len(), 1);
    assert_deleted(&left[0].1.deleted, &expected, "without a superblock");
}

#[test]
fn a_btrfs_volume_without_a_superblock_is_put_together_from_its_tree_blocks() {
    const AT: usize = (2 << 20) + 63 * SECTOR;
    let volume = btrfs_with_a_file_gone(0, 0);
    let devices = volume.tree_block_offsets()[3];
    let mut image = [vec![0; AT], volume.into_bytes(), vec![0; SECTOR]].concat();
    image[AT + BTRFS_SUPERBLOCK_AT..][..BTRFS_SECTOR].fill(0);
    assert_eq!(residue(&image).headers, []);
    let start = ByteOffset::new(AT as u64);
    let place = |index| {
        let place = btrfs_place(index);
        ByteRange::new(ByteOffset::new(place.start.get() + AT as u64), place.len)
    };
    let end_of_chunks = BTRFS_DATA_AT + 16 * BTRFS_FILE;
    let chunk_tree = BTRFS_CHUNK_TREE_AT..BTRFS_METADATA_AT;
    for (lost, bytes) in [
        (0..0, BTRFS_VOLUME),
        (devices..devices + BTRFS_NODE, BTRFS_VOLUME),
        // Only the chunk tree says how large a device is.
        (chunk_tree.clone(), end_of_chunks),
    ] {
        let mut image = image.clone();
        image[AT + lost.start..AT + lost.end].fill(0);

        let found = btrfs_volumes_left(&image, &[]);

        let [(volume, files)] = &*found else {
            panic!("{} volumes without {lost:?}", found.len());
        };
        let expected = Volume {
            kind: FsKind::Btrfs,
            origin: Origin::Residual,
            range: ByteRange::new(start, bytes as u64),
            allocation_bytes: BTRFS_SECTOR as u64,
            allocation_offset: 0,
            formatted: Some(UNIX_EPOCH + Duration::from_secs(BTRFS_FORMATTED)),
        };
        assert_eq!(*volume, expected, "without {lost:?}");
        let deleted = ("gone.jpg", place(0), Confidence::FsMetadata);
        assert_deleted(&files.deleted, &[deleted], &format!("without {lost:?}"));
        let kept = ("kept.jpg", place(1), Confidence::FsMetadata);
        assert_deleted(&files.existing, &[kept], &format!("without {lost:?}"));
        assert!(files.in_use.overlaps(place(1)));
        assert!(!files.in_use.overlaps(place(0)));
    }

    // Nothing says where its addresses lie, and none is guessed at.
    for lost in [chunk_tree, devices..devices + BTRFS_NODE] {
        image[AT + lost.start..AT + lost.end].fill(0);
    }
    assert!(btrfs_volumes_left(&image, &[]).is_empty());
}

#[test]
fn a_btrfs_volume_begins_where_its_blocks_show_it() {
    // The two copies of its trees lie this far from each other, and either
    // shows a beginning that is right for the other.
    const APART: usize = (BTRFS_DATA_AT - BTRFS_METADATA_AT) / 2;
    const AT: usize = 1 << 20;
    let volume = btrfs_with_a_file_gone(BTRFS_DUP, 0);
    let mut image = [vec![0; AT], volume.into_bytes()].concat();
    image[AT + BTRFS_SUPERBLOCK_AT..AT + BTRFS_METADATA_AT].fill(0);
    let trees = AT + BTRFS_METADATA_AT;
    let begins = |image: &[u8], known: &[usize]| {
        let known: Vec<_> = known.iter().map(|at| ByteOffset::new(*at as u64)).collect();
        let found = btrfs_volumes_left(image, &known);
        assert_eq!(found.len(), 1);
        usize::try_from(found[0].0.range.start.get()).expect("within the image")
    };
    assert_eq!(begins(&image, &[]), AT);
    assert_eq!(begins(&image, &[AT - APART, AT + APART]), AT);

    // One block of the first copy is enough.
    let mut second = image.clone();
    second[trees..trees + APART - BTRFS_NODE].fill(0);
    let last = trees + APART - BTRFS_NODE;
    let leaf = image[trees..trees + BTRFS_NODE].to_vec();
    second[last..last + BTRFS_NODE].copy_from_slice(&leaf);
    assert_eq!(begins(&second, &[AT + APART]), AT + APART);
    second[last..last + BTRFS_NODE].fill(0);
    second[trees..trees + BTRFS_NODE].copy_from_slice(&leaf);
    assert_eq!(begins(&second, &[AT + APART]), AT);

    // Without any it is where a partition begins, or else the first of the two.
    second[trees..trees + APART].fill(0);
    assert_eq!(begins(&second, &[]), AT);
    let mut first = image;
    first[trees + APART..trees + 2 * APART].fill(0);
    assert_eq!(begins(&first, &[]), AT - APART);
    assert_eq!(begins(&first, &[AT]), AT);
}

#[test]
fn a_btrfs_volume_of_two_devices_is_put_together_from_its_chunks_alone() {
    let volume = btrfs_with_a_file_gone(BTRFS_RAID1, BTRFS_RAID1);
    // The first two items of one leaf are the devices, and its last is the chunk
    // for content. The last two of the other are what the second device has.
    let [chunks, extents] = [
        volume.tree_block_offsets()[2],
        volume.tree_block_offsets()[3],
    ];
    let whole = volume.into_bytes();
    let without_last = |image: &mut Vec<u8>, leaf: usize, count: u8| {
        image[leaf + 96] -= count;
        update_btrfs_checksum(image, leaf);
    };
    let without_device = |image: &mut Vec<u8>, index: usize| {
        image[chunks + 101 + 25 * index + 8] = 0;
        update_btrfs_checksum(image, chunks);
    };
    let left = |image: &[u8]| {
        let mut image = image.to_vec();
        image[BTRFS_SUPERBLOCK_AT..][..BTRFS_SECTOR].fill(0);
        btrfs_volumes_left(&image, &[])
    };
    let of_one = |image: &[u8]| {
        let [(volume, files)] = &*left(image) else {
            panic!("one volume")
        };
        (volume.range.len, files.deleted.clone())
    };
    let (len, deleted) = of_one(&whole);
    let [gone, nowhere] =
        [btrfs_place(0), NOWHERE].map(|place| [("gone.jpg", place, Confidence::FsMetadata)]);
    assert_deleted(&deleted, &gone, "by its chunk");
    assert_eq!(len, BTRFS_VOLUME as u64);

    // It is as large as its chunks reach here, and not on the other device.
    let mut image = whole.clone();
    without_device(&mut image, 0);
    without_device(&mut image, 1);
    let (len, _) = of_one(&image);
    assert_eq!(len, (BTRFS_DATA_AT + 16 * BTRFS_FILE) as u64);

    // An extent can be a stripe. That there is another device is known by its
    // item, by a chunk, by its own extents, and by the superblock.
    let mut image = btrfs_with_a_file_gone(0, BTRFS_RAID1).into_bytes();
    without_last(&mut image, chunks, 1);
    without_last(&mut image, extents, 1);
    assert_deleted(&of_one(&image).1, &nowhere, "a device");
    let mut image = whole.clone();
    without_last(&mut image, chunks, 1);
    without_last(&mut image, extents, 2);
    without_device(&mut image, 1);
    assert_deleted(&of_one(&image).1, &nowhere, "a chunk");

    let mut image = whole;
    image[BTRFS_CHUNK_TREE_AT..BTRFS_METADATA_AT].fill(0);
    assert!(left(&image).is_empty());
    without_last(&mut image, extents, 2);
    let blocks = residue(&image).btrfs_blocks;
    let files = btrfs_files_among(&image, &blocks);
    // No block is known to be of today.
    let unknown = ["gone.jpg", "kept.jpg"];
    let unknown = unknown.map(|name| (name, NOWHERE, Confidence::JournalResidue));
    assert_deleted(&files.deleted, &unknown, "a superblock");
}

#[test]
fn a_btrfs_volume_can_have_more_trees_than_one_leaf_tells_of() {
    let mut volume = BtrfsVolume::new(BTRFS_VOLUME);
    let names: Vec<String> = (0..12).map(|index| format!("{index:02}.jpg")).collect();
    let files = names.iter().enumerate().map(|(index, name)| {
        let at = BTRFS_DATA_AT + index * BTRFS_FILE;
        volume.add(&FilePlan::new(name, at, BTRFS_FILE))
    });
    let files: Vec<_> = files.collect();
    // This one has more levels than the tree of roots.
    volume.write(BTRFS_FS_TREE, &[&[&files[0]], &[&files[1]], &[&files[2]]]);
    for (tree, file) in (256..).zip(&files[3..]) {
        volume.write(tree, &[&[file]]);
    }
    volume.commit();
    // Two leaves, and the block above them.
    let &[.., leaf, root] = volume.tree_block_offsets() else {
        panic!("a tree of roots")
    };
    let mut image = volume.into_bytes();
    let lost = |files: &Files| -> Vec<String> {
        let names = files.existing.iter().map(|file| file.name.clone());
        names.map(|name| name.expect("a name")).collect()
    };
    assert_eq!(lost(&btrfs_files(&image)), names);

    image[BTRFS_SUPERBLOCK_AT..][..BTRFS_SECTOR].fill(0);
    let left = |image: &[u8]| {
        let found = btrfs_volumes_left(image, &[]);
        assert_eq!(found.len(), 1);
        lost(&found[0].1)
    };
    assert_eq!(left(&image), names);

    // As btrfs does it: the uppermost block is written first.
    let blocks = [leaf, root].map(|at| image[at..at + BTRFS_NODE].to_vec());
    for (at, mut block) in [root, leaf].into_iter().zip(blocks) {
        block[48..56].copy_from_slice(&image[at + 48..at + 56]);
        image[at..at + BTRFS_NODE].copy_from_slice(&block);
    }
    let address = image[root + 48..root + 56].to_vec();
    image[leaf + 101 + 33 + 17..][..8].copy_from_slice(&address);
    update_btrfs_checksum(&mut image, leaf);
    update_btrfs_checksum(&mut image, root);
    assert_eq!(left(&image), names);
}

#[test]
fn a_copy_of_a_btrfs_volume_says_nothing_of_the_first() {
    // The volume was copied, and then either was used on its own. Both got a
    // chunk for the same addresses in the same generation.
    let mut first = btrfs_with_a_file_gone(0, 0);
    let mut copy = first.clone();
    let end = BTRFS_DATA_AT + 16 * BTRFS_FILE;
    let go_on = |volume: &mut BtrfsVolume, name, at| {
        volume.add_chunk(BTRFS_DATA, at, 2 * BTRFS_FILE);
        let plan = FilePlan::new(name, at, BTRFS_FILE);
        let file = volume.add(&plan);
        volume.write(BTRFS_FS_TREE, &[&[&file]]);
        volume.commit();
        volume.write(BTRFS_FS_TREE, &[&[]]);
        volume.commit();
        expect_extents(&plan)[0]
    };
    let ours = go_on(&mut first, "ours.jpg", end);
    go_on(&mut copy, "theirs.jpg", end + 2 * BTRFS_FILE);
    let image = [first.into_bytes(), copy.into_bytes()].concat();
    let blocks = residue(&image).btrfs_blocks;

    let files = btrfs_files_among(&image, &blocks);

    let expected = [
        ("gone.jpg", btrfs_place(0), Confidence::FsMetadata),
        ("kept.jpg", btrfs_place(1), Confidence::FsMetadata),
        ("ours.jpg", ours, Confidence::FsMetadata),
    ];
    assert_deleted(&files.deleted, &expected, "of the first");
}

#[test]
fn btrfs_volumes_are_told_apart_by_their_identity() {
    let mut image = Vec::new();
    for (name, identity) in [("one.jpg", [1; 16]), ("two.jpg", [2; 16])] {
        let mut volume = BtrfsVolume::new(BTRFS_VOLUME).with_fsid(identity);
        let file = volume.add(&FilePlan::new(name, BTRFS_DATA_AT, BTRFS_FILE));
        volume.write(BTRFS_FS_TREE, &[&[&file]]);
        volume.commit();
        image.extend(volume.into_bytes());
    }
    let names = |found: &[(Volume, Files)]| -> Vec<_> {
        let start = |volume: &Volume| volume.range.start.get();
        let mut names: Vec<_> = found
            .iter()
            .flat_map(|(volume, files)| {
                let names = files.existing.iter().map(|file| file.name.clone());
                names.map(|name| (start(volume), name.expect("a name")))
            })
            .collect();
        names.sort_unstable();
        names
    };
    let second = BTRFS_VOLUME as u64;
    let both = [(0, "one.jpg".to_owned()), (second, "two.jpg".to_owned())];
    assert_eq!(names(&btrfs_volumes_left(&image, &[])), both);

    // The first has a superblock that says all of this.
    let blocks = residue(&image).btrfs_blocks;
    let mut src = Cursor::new(&image);
    let first = Btrfs::locate(&mut src, BTRFS_ANCHOR, &blocks).expect("the first");
    let left = Btrfs::from_blocks(&mut src, &blocks, &[&first], &[]);
    let starts: Vec<u64> = left
        .iter()
        .map(|fs| fs.volume().range.start.get())
        .collect();
    assert_eq!(starts, [second]);
}

// residue sweep

#[test]
fn a_sector_of_a_fat_folder_is_told_from_any_other() {
    for (kind, mut volume) in fat_volumes(64) {
        let folder = volume.folder(FatVolume::ROOT, "DCIM", 2);
        let names = ["IMG_0042.JPG", "vacation.jpg", "Ação à beira-mar.jpeg"];
        let files = names.map(|name| {
            let mut entries = Vec::new();
            for _ in 0..12 {
                let file = volume.write(folder, name, &[1]);
                entries.extend(file.entries.clone());
                volume.delete(&file);
            }
            entries
        });
        let used = |at: usize, end: usize| {
            let len = (end - at + 32).next_multiple_of(SECTOR);
            ByteRange::new(ByteOffset::new(at as u64), len as u64)
        };
        let (root, folder) = (volume.offset_of(FatVolume::ROOT), volume.offset_of(folder));
        let last = files.iter().flatten().max().expect("entries");
        let mut expected = vec![used(folder, *last)];
        // In exFAT the root begins with what is not about files.
        if kind != FsKind::ExFat {
            expected.insert(0, used(root, root));
        }
        let found = residue(&volume.into_bytes()).fat_folders;
        assert_eq!(found, expected, "{kind:?}");
    }

    let file = FilePlan::new("kept.jpg", BTRFS_DATA_AT, 4096);
    let text = b"Dear all, the photographs of the trip are on the card.\r\n";
    // The end of a file, room for others, and a longer one.
    let links = (0..128_u32).map(|cluster| match cluster {
        2 => 0x0FFF_FFFF,
        3..=26 => 0,
        _ => 0x0B01 + cluster,
    });
    let table: Vec<u8> = links.flat_map(u32::to_le_bytes).collect();
    for (case, bytes) in [
        ("nothing", vec![0; 1 << 16]),
        ("never written", vec![0xFF; 1 << 16]),
        ("spaces", vec![b' '; 1 << 16]),
        ("one letter", vec![b'A'; 1 << 16]),
        ("text", text.repeat(1 << 10)),
        ("an allocation table", table),
        ("noise", Disk::noisy(1 << 20, 7).into_bytes()),
        ("a photograph", photo_jpeg(640, 480, 7)),
        ("NTFS", ntfs_volume(BTRFS_VOLUME, &file)),
        ("ext4", ext4_volume(BTRFS_VOLUME, &file)),
        ("btrfs", btrfs_volume(BTRFS_VOLUME, &file)),
    ] {
        assert_eq!(residue(&bytes).fat_folders, [], "{case}");
    }
}

#[test]
fn an_entry_that_no_file_can_have_is_none_of_a_folder() {
    for (kind, mut volume) in fat_volumes(64) {
        let folder = volume.folder(FatVolume::ROOT, "DCIM", 1);
        let entries = volume.write(folder, "a photograph.jpg", &[1]).entries;
        let at = volume.offset_of(folder);
        let sector = &volume.into_bytes()[at..at + SECTOR];
        let is_folder = |sector: &[u8]| !residue(sector).fat_folders.is_empty();
        assert!(is_folder(sector), "{kind:?}");

        // An entry of the file, a byte of it, and what that never holds.
        let odd: &[(usize, usize, u8)] = match kind {
            FsKind::Fat12 | FsKind::Fat32 => &[
                // The number of a part, and what it has in place of a cluster.
                (0, 0, 21),
                (0, 26, 1),
                // The first and a further character, the attributes, the case.
                (2, 0, b' '),
                (2, 3, b'a'),
                (2, 11, 0x40),
                (2, 12, 1),
                // Sixty seconds or 24 hours, and a day of zero.
                (2, 14, 30),
                (2, 15, 24 << 3),
                (2, 22, 30),
                (2, 16, 0),
                (2, 24, 0),
            ],
            _ => &[
                // The number of entries that follow, and what is reserved.
                (0, 1, 1),
                (0, 1, 19),
                (0, 6, 1),
                (0, 31, 1),
                // Another flag, no name, and what is reserved.
                (1, 1, 4),
                (1, 3, 0),
                (1, 2, 1),
                (1, 7, 1),
                (1, 16, 1),
                // A flag, and a control character.
                (2, 1, 1),
                (2, 2, 0x1F),
            ],
        };
        for &(entry, byte, value) in odd {
            let mut sector = sector.to_vec();
            sector[entries[entry] - at + byte] = value;
            assert!(!is_folder(&sector), "{kind:?}: {value} at {entry}, {byte}");
        }
    }
}

/// Asserts that a volume says that it has `files`, each with its name, its times
/// and its place, the first in the folder `/Photos/2008` and the other in the root.
fn assert_existing(mut found: Vec<KnownFile>, image: &[u8], files: &[FilePlan], case: &str) {
    found.sort_by(|one, other| one.name.cmp(&other.name));
    let names: Vec<_> = found.iter().map(|file| file.name.as_deref()).collect();
    let expected: Vec<_> = files.iter().map(|file| Some(file.name.as_str())).collect();
    assert_eq!(names, expected, "{case}");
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

/// When another took its place, these are the files that it lost.
#[test]
fn a_volume_says_when_it_was_formatted() {
    let at = |seconds| Some(UNIX_EPOCH + Duration::from_secs(seconds));

    let image = NtfsVolume::new(NTFS_VOLUME).into_bytes();
    let ntfs = Ntfs::locate(&mut Cursor::new(&image), ByteOffset::new(0));
    // NTFS counts from 1601.
    let made = NTFS_CREATED / 10_000_000 - 11_644_473_600;
    assert_eq!(ntfs.expect("an NTFS volume").volume().formatted, at(made));

    // Every copy of a superblock of ext4 says it. The bits from the 33rd on are
    // in a field of their own, and none is set before 2106.
    let formatted = EXT4_FORMATTED.into();
    for (high, expected) in [(0, at(formatted)), (1, at(formatted + (1 << 32)))] {
        let mut superblock = ext4_superblock(256);
        superblock[630] = high;
        let ext4 = Ext4::from_superblock(&superblock, EXT4_ANCHOR);
        assert_eq!(ext4.expect("a superblock").volume().formatted, expected);
    }
    // Older programs left the field empty.
    let superblock = with_bytes(&ext4_superblock(256), 264, &0_u32.to_le_bytes());
    let ext4 = Ext4::from_superblock(&superblock, EXT4_ANCHOR);
    assert_eq!(ext4.expect("a superblock").volume().formatted, None);

    // The tree of roots has more than one leaf.
    let (mut volume, [file]) = btrfs_with(["shot.jpg"]);
    for tree in iter::once(BTRFS_FS_TREE).chain(256..267) {
        volume.write(tree, &[&[&file]]);
    }
    volume.commit();
    volume.commit();
    let last = *volume
        .tree_block_offsets()
        .last()
        .expect("the last tree of roots");
    let mut image = volume.into_bytes();
    let formatted = |image: &[u8]| {
        let fs = Btrfs::locate(&mut Cursor::new(image), BTRFS_ANCHOR, &[]);
        fs.expect("a btrfs volume").volume().formatted
    };
    assert_eq!(formatted(&image), at(BTRFS_FORMATTED));
    image[last..last + BTRFS_NODE].fill(0);
    assert_eq!(formatted(&image), at(BTRFS_FORMATTED), "by the one before");
    image[BTRFS_METADATA_AT..BTRFS_DATA_AT].fill(0);
    assert_eq!(formatted(&image), None, "no tree of roots is left");
}

#[test]
fn a_volume_names_the_files_it_has_and_says_where_they_lie() {
    // Each lies where every system here can have a file. That of the second is
    // in two pieces, the later of which comes first on the medium.
    let at = |cluster: usize| BTRFS_DATA_AT + cluster * 4096;
    let files = [
        FilePlan::new("harbour.jpg", at(0), 9000),
        FilePlan::fragmented("lighthouse.jpg", &[(at(12), 8192), (at(6), 5000)]),
    ];
    let gone = FilePlan::new("gone.jpg", at(20), 4096);

    let mut ntfs = NtfsVolume::new(NTFS_VOLUME);
    let photos = ntfs.add(NtfsRecord::live("Photos").as_folder());
    let year = NtfsRecord::live("2008").as_folder();
    let year = ntfs.add(year.in_folder(ntfs_reference(photos, 1)));
    for (file, folder) in files.iter().zip([year, 5]) {
        let record = NtfsRecord::live(&file.name).in_folder(ntfs_reference(folder, 1));
        let record = ntfs.store_content(record, file);
        ntfs.add(record);
    }
    let record = ntfs.store_content(NtfsRecord::deleted(&gone.name), &gone);
    ntfs.add(record);
    let image = ntfs.into_bytes();
    let found = ntfs_files(&image);
    assert_eq!(found.deleted.len(), 1);
    assert_existing(found.existing, &image, &files, "NTFS");

    let mut ext4 = Ext4Volume::new(1 << 20);
    let photos = ext4.folder(EXT4_ROOT, "Photos");
    let year = ext4.folder(photos, "2008");
    for (file, folder) in files.iter().zip([year, EXT4_ROOT]) {
        ext4.add(folder, file);
    }
    let image = ext4.into_bytes();
    for origin in [Origin::Current, Origin::Residual] {
        let found = ext4_files(&image, origin);
        assert_eq!(found.deleted, []);
        assert_existing(found.existing, &image, &files, "ext4");
    }

    let mut btrfs = BtrfsVolume::new(BTRFS_VOLUME);
    let (photos, mut year) = (btrfs.folder("Photos"), btrfs.folder("2008"));
    year.parent = photos.number;
    let [mut first, second, third] = [&files[0], &files[1], &gone].map(|file| btrfs.add(file));
    first.parent = year.number;
    let folders = [&photos, &year];
    btrfs.write(BTRFS_FS_TREE, &[&folders, &[&first, &second, &third]]);
    btrfs.commit();
    btrfs.write(BTRFS_FS_TREE, &[&folders, &[&first, &second]]);
    btrfs.commit();
    let image = btrfs.into_bytes();
    let found = btrfs_files(&image);
    assert_eq!(found.deleted.len(), 1);
    assert_existing(found.existing, &image, &files, "btrfs");

    let mut apfs = ApfsContainer::new(APFS_CONTAINER);
    let (photos, mut year) = (apfs.folder("Photos"), apfs.folder("2008"));
    year.parent = photos.number;
    let [mut first, second, third] = [&files[0], &files[1], &gone].map(|file| apfs.add(file));
    first.parent = year.number;
    let folders = [&photos, &year];
    let before = [&folders[..], &[&first, &second, &third]];
    apfs_write(&mut apfs, &[&before, &[&folders, &[&first, &second]]]);
    let image = apfs.into_bytes();
    let found = apfs_files(&image);
    assert_eq!(found.deleted.len(), 1);
    assert_existing(found.existing, &image, &files, "APFS");

    for (kind, mut card) in fat_volumes(64) {
        let photos = card.folder(FatVolume::ROOT, "Photos", 1);
        let year = card.folder(photos, "2008", 1);
        let first = card.write(year, "harbour.jpg", &content(9000, 1));
        // It goes around the first.
        let gone = card.write(year, "gone.jpg", &content(FAT_CLUSTER, 2));
        card.write(year, "notes.txt", &content(FAT_CLUSTER, 3));
        card.delete(&gone);
        let second = card.write(FatVolume::ROOT, "lighthouse.jpg", &content(9000, 4));
        assert_eq!(second.plan.parts.len(), 2);
        let image = card.into_bytes();
        let files = [first.plan, second.plan];
        for origin in [Origin::Current, Origin::Residual] {
            let mut found = fat_volume_files(&mut Cursor::new(&image), &image, 0, &[], origin);
            assert_eq!(found.deleted.len(), 1);
            let is_note = |file: &KnownFile| file.name.as_deref() == Some("notes.txt");
            found.existing.retain(|file| !is_note(file));
            assert_existing(found.existing, &image, &files, &format!("{kind:?}"));
        }
    }
}

#[test]
fn a_volume_is_still_found_under_a_later_format() {
    // Formatted as NTFS: a new boot sector at the start. The superblock of the
    // filesystem before it is further in, and still there, as is what it held.
    let on_ext4 = FilePlan::new("old.jpg", 64 * EXT4_BLOCK, 2 * EXT4_BLOCK);
    let on_btrfs = FilePlan::new("old.jpg", BTRFS_DATA_AT, 2 * BTRFS_SECTOR);
    let on_apfs = FilePlan::new("old.jpg", APFS_DATA_AT, 2 * APFS_BLOCK);
    let ext4 = ext4_volume(512 * EXT4_BLOCK, &on_ext4);
    let btrfs = btrfs_volume(BTRFS_VOLUME, &on_btrfs);
    let apfs = apfs_container(APFS_CONTAINER, &on_apfs);
    // APFS writes its superblocks one behind another.
    let ring = [2, 4].map(|block| ByteOffset::new(block * APFS_BLOCK as u64));
    for (mut image, file, kind, anchors, recover) in [
        (
            ext4,
            on_ext4,
            FsKind::Ext4,
            &[EXT4_ANCHOR][..],
            from_ext4 as fn(&[u8]) -> Vec<KnownFile>,
        ),
        (btrfs, on_btrfs, FsKind::Btrfs, &[BTRFS_ANCHOR], from_btrfs),
        (apfs, on_apfs, FsKind::Apfs, &ring, from_apfs),
    ] {
        let formatted = NtfsVolume::new(image.len()).into_bytes();
        image[..SECTOR].copy_from_slice(&formatted[..SECTOR]);

        let now = [(ByteOffset::new(0), FsKind::Ntfs)].into_iter();
        let expected = now.chain(anchors.iter().map(|at| (*at, kind)));
        let expected: Vec<_> = expected
            .map(|(at, kind)| VolumeHeader { at, kind })
            .collect();
        assert_eq!(residue(&image).headers, expected);
        let found = recover(&image);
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
        .with(16384, &record(4096))
        .into_bytes();

    let region = |at, len| ByteRange::new(ByteOffset::new(at), len);
    let expected = [region(8192, 2048), region(16384, 4096)];
    assert_eq!(residue(&image).ntfs_records, expected);
}

#[test]
fn windows_scanned_in_any_order_give_one_sweep() {
    // Workers finish their windows in any order, and a name can come from the
    // first index that has one. Two scans of a medium must give one name.
    const WINDOW: usize = 32 * 1024;
    let volume = NtfsVolume::new(256 * 1024).into_bytes();
    let buffer = ntfs_index_buffer(
        &[(42, ntfs_file_name("old-name.jpg", NTFS_CREATED, 1))],
        &[],
    );
    let mut card = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
    let entry = card.write(FatVolume::ROOT, "OTHER.TXT", &[1]).entries[0];
    let folder = card.into_bytes()[entry..entry + 32].repeat(WINDOW / 32);
    let file = FilePlan::new("shot.jpg", APFS_DATA_AT, 1);
    let container = apfs_container(APFS_CONTAINER, &file);
    let mut image = Disk::zeroed(volume.len() + container.len()).with(0, &volume);
    image = image.with(volume.len(), &container);
    image = image.with(80 * 1024, &folder);
    for at in (128 * 1024..256 * 1024).step_by(24 * 1024) {
        image = image.with(at, &buffer);
    }
    let image = image.into_bytes();

    let step = WINDOW - fs::WINDOW_OVERLAP_BYTES;
    let windows: Vec<FsStructures> = (0..image.len())
        .step_by(step)
        .map(|at| {
            let window = &image[at..image.len().min(at + WINDOW)];
            let mut found = FsStructures::default();
            let start = ByteOffset::new(at as u64);
            assert!(fs::scan_window(window, start, &mut found));
            found
        })
        .collect();
    let joined = |windows: Vec<FsStructures>| {
        let mut sweep = FsStructures::default();
        for window in windows {
            sweep.merge(window);
        }
        sweep.normalize();
        sweep
    };

    let whole = residue(&image);
    assert!(
        whole.ntfs_index_entries.len() > 4,
        "the case needs several buffers"
    );
    assert_eq!(whole.fat_folders.len(), 1, "it lies in two windows");
    assert_eq!(whole.apfs_objects.len(), 3, "two checkpoints and the trees");
    assert_eq!(joined(windows.clone()), whole);
    assert_eq!(joined(windows.into_iter().rev().collect()), whole);
}

/// How long the lists of a sweep are, in the order [`FsStructures`] has them.
fn lengths(sweep: &FsStructures) -> [usize; 7] {
    [
        sweep.headers.len(),
        sweep.ntfs_records.len(),
        sweep.ntfs_tables.len(),
        sweep.ntfs_index_entries.len(),
        sweep.fat_folders.len(),
        sweep.apfs_objects.len(),
        sweep.btrfs_blocks.len(),
    ]
}

#[test]
fn a_list_of_the_sweep_that_is_full_ends_no_other() {
    // Copies of one superblock filled a list, and from there to the end of a
    // disk nobody looked for the records of a file system.
    const WINDOW: usize = 1 << 20;
    // Regions that touch are one, so each has a sector behind it.
    let apart = |bytes: &[u8]| [bytes, &[0; SECTOR]].concat();
    let volume = NtfsVolume::new(256 * 1024).into_bytes();
    let table = &volume[NTFS_FIRST_FILE_AT - 24 * NTFS_RECORD..][..NTFS_RECORD];
    let record = NtfsRecord::deleted("photo.jpg").into_bytes(NTFS_FIRST_FILE, NTFS_RECORD);
    // As many names as such a buffer has room for.
    let entry = |record| (record, ntfs_file_name("old-name.jpg", NTFS_CREATED, 1));
    let index = ntfs_index_buffer(&(24..59).map(entry).collect::<Vec<_>>(), &[]);
    let mut card = FatVolume::fat32(64 * FAT_CLUSTER, FAT_CLUSTER);
    let entry = card.write(FatVolume::ROOT, "OTHER.TXT", &[1]).entries[0];
    let folder = card.into_bytes()[entry..entry + 32].repeat(SECTOR / 32);
    let file = FilePlan::new("shot.jpg", APFS_DATA_AT, 1);
    let container = apfs_container(APFS_CONTAINER, &file);
    let object = residue(&container).apfs_objects[0].start.get();
    let object = usize::try_from(object).expect("a small number");
    let file = FilePlan::new("photo.jpg", BTRFS_DATA_AT, 1);
    let trees = btrfs_volume(BTRFS_DATA_AT + BTRFS_SECTOR, &file);
    // In the order of the lists. What a tree block is, its first sector says.
    let kinds = [
        volume[..SECTOR].to_vec(),
        apart(&record),
        apart(table),
        index,
        apart(&folder),
        apart(&container[object..object + APFS_BLOCK]),
        trees[BTRFS_CHUNK_TREE_AT..][..SECTOR].to_vec(),
    ];
    let all: Vec<u8> = kinds.iter().flat_map(|bytes| apart(bytes)).collect();
    let alone = lengths(&residue(&all));
    assert_eq!(
        alone,
        [1, 2, 1, 35, 1, 1, 1],
        "the first record is one as well"
    );

    for (full, bytes) in kinds.iter().enumerate() {
        let window = bytes.repeat(WINDOW / bytes.len());
        let mut found = FsStructures::default();
        let mut at = 0;
        let mut scan = |window: &[u8], found: &mut FsStructures| {
            at += 2 * WINDOW as u64;
            assert!(at < 1 << 36, "there is no end to list {full}");
            fs::scan_window(window, ByteOffset::new(at), found)
        };
        while scan(&window, &mut found) {}

        let before = lengths(&found);
        assert!(!scan(&all, &mut found), "list {full} has one more");

        let mut expected = std::array::from_fn(|list| before[list] + alone[list]);
        expected[full] = before[full];
        assert_eq!(lengths(&found), expected, "list {full} is full");
    }
}

/// A superblock of a volume in blocks of `4096 << larger` bytes, as `mke2fs`
/// makes them.
fn superblock_of(larger: u32) -> Vec<u8> {
    let fields = [
        (0, 2 * 8192),
        (4, 2 * 32_768),
        (20, 0),
        (24, 2 + larger),
        (32, 32_768),
        (40, 8192),
    ];
    let set =
        |raw: Vec<u8>, &(at, value): &(usize, u32)| with_bytes(&raw, at, &value.to_le_bytes());
    fields.iter().fold(ext4_superblock(256), set)
}

#[test]
fn a_copy_of_a_superblock_in_a_journal_is_no_anchor() {
    // Older versions of Linux changed the first superblock with every file that
    // was deleted. So the journal of a volume has thousands of copies of it,
    // each with the next block that changed behind it.
    let file = FilePlan::new("a.jpg", 64 * EXT4_BLOCK, 1);
    let volume = ext4_volume(256 * EXT4_BLOCK, &file);
    let block = |index: usize| volume[index * EXT4_BLOCK..][..EXT4_BLOCK].to_vec();
    let folder = ext4_directory(&[(2, "."), (2, ".."), (11, "lost+found")], |_| true);
    let others = [
        ("an inode table", block(3)),
        ("a bitmap", block(EXT4_BLOCK_BITMAP)),
        ("a folder", folder),
        ("a block of the journal", block(EXT4_JOURNAL)),
        ("a block of zeros", vec![0; EXT4_BLOCK]),
        ("an erased block", vec![0xFF; EXT4_BLOCK]),
    ];
    // In blocks of 4 KiB, the superblock is the second quarter of one.
    let small = |next: &[u8]| [&[0; 1024], block(1).as_slice(), next].concat();
    let front = [&[0; 1024], superblock_of(0).as_slice(), &[0; 2048]].concat();
    let large = |next: &[u8]| [&front, next].concat();
    let anchors = |medium: &[u8]| {
        // A window goes on behind that.
        let window = [medium, &[0; fs::WINDOW_OVERLAP_BYTES]].concat();
        residue(&window).headers.len()
    };

    for (what, other) in &others {
        assert_eq!(anchors(&small(other)), 0, "{what} is behind it");
        assert_eq!(anchors(&large(other)), 0, "{what} is behind it, in 4 KiB");
    }

    // The bitmaps and the table of the first group, as `mke2fs` places them.
    let places = [(0, 1025_u32), (4, 1041), (8, 1057)].into_iter();
    let descriptors = places.fold(vec![0; EXT4_BLOCK], |raw, (at, block)| {
        with_bytes(&raw, at, &block.to_le_bytes())
    });
    let own = small(&block(EXT4_DESCRIPTORS));
    assert_eq!(anchors(&own), 1);
    assert_eq!(anchors(&large(&descriptors)), 1);
    let cut = residue(&own[..2 * EXT4_BLOCK]);
    assert_eq!(cut.headers, [], "the next window has all of it");
    // No window has the descriptors of one in larger blocks.
    let larger = [&[0; 1024], superblock_of(1).as_slice()].concat();
    assert_eq!(anchors(&larger), 1);
    // One of another group is in no journal, and what descriptors it lost other
    // copies have.
    let mut copy = block(1);
    copy[90] = 1;
    let front = vec![0; (EXT4_BLOCKS_PER_GROUP + 1) * EXT4_BLOCK];
    assert_eq!(anchors(&[front, copy].concat()), 1);
}

#[test]
fn what_no_file_system_wrote_leaves_no_residue() {
    let zeros = vec![0; 512 * 1024];
    // An erased one can be all ones, and their sum is right in APFS.
    let ones = vec![0xFF; 512 * 1024];
    let patterned = (0..512_u32 * 1024)
        .map(|i| u8::try_from((i * 37 + 11) % 251).unwrap_or(0))
        .collect();
    for region in [zeros, ones, patterned] {
        assert_eq!(residue(&region), FsStructures::default(), "{}", region[0]);
    }
}

#[test]
fn an_absurd_exfat_cluster_size_is_rejected_before_any_allocation() {
    // One changed byte in the size of a cluster asks for 512 TiB.
    let mut boot = FatVolume::exfat(64 * FAT_CLUSTER, FAT_CLUSTER).into_bytes();
    boot.truncate(SECTOR);
    let read = |boot: &[u8]| Fat::from_boot_sector(boot, ByteOffset::new(0));
    assert!(read(&boot).is_some());
    boot[109] = 40;
    assert!(read(&boot).is_none());
}

#[test]
fn a_fat_size_cannot_claim_more_than_the_volume() {
    for (kind, mut volume) in fat_volumes(64) {
        let file = volume.write(FatVolume::ROOT, "photo.jpg", &content(9000, 1));
        volume.delete(&file);
        let mut image = volume.into_bytes();
        if kind == FsKind::ExFat {
            let stream = file.entries[1];
            image[stream + 8..stream + 16].fill(0xFF);
            image[stream + 24..stream + 32].fill(0xFF);
            reseal_exfat(&mut image, &file.entries);
        } else {
            let entry = *file.entries.last().expect("an entry");
            image[entry + 28..entry + 32].fill(0xFF);
        }

        let found = fat_files(&image, &[]);

        assert_eq!(found.len(), 1, "{kind:?}");
        assert!(!found[0].extents.is_empty(), "{kind:?}");
        let end = ByteOffset::new(image.len() as u64);
        for extent in &found[0].extents {
            assert!(extent.end().is_some_and(|at| at <= end), "{extent:?}");
        }
    }
}

#[test]
fn an_absurd_gpt_entry_size_is_rejected_before_any_allocation() {
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "one range is one partition extent, not a mistyped length"
    )]
    let image = gpt_image(4 * 1024 * 1024, &[2048..=4095]);
    // Claim 2 MiB per entry: the array would be gigabytes.
    let mut broken = with_bytes(&image, SECTOR + 84, &(1_u32 << 21).to_le_bytes());
    // Recompute the header CRC so only the size cap can reject it.
    let mut crc = crc32fast::Hasher::new();
    broken[SECTOR + 16..SECTOR + 20].fill(0);
    crc.update(&broken[SECTOR..SECTOR + 92]);
    let value = crc.finalize();
    broken[SECTOR + 16..SECTOR + 20].copy_from_slice(&value.to_le_bytes());
    // Wipe the backup header so no fallback can rescue it.
    let end = broken.len();
    broken[end - SECTOR..].fill(0);

    assert_eq!(
        partitions(&broken),
        undivided(&broken),
        "an entry size beyond one sector must fail the parse"
    );
}

#[test]
fn a_fat_directory_chain_that_loops_terminates() {
    // The directory is full, so nothing in it marks its end, and its cluster
    // points back at itself (`A-UNTRUSTED-ONDISK`).
    let mut volume = FatVolume::fat32(256 * FAT_CLUSTER, FAT_CLUSTER);
    let file = volume.write(FatVolume::ROOT, "photo.jpg", &content(9000, 1));
    for _ in file.entries.len()..FAT_CLUSTER / 32 {
        volume.write(FatVolume::ROOT, "KEPT.TXT", &[1]);
    }
    volume.delete(&file);
    let mut image = volume.into_bytes();
    let root = FAT32_TABLE_AT + 2 * 4;
    image[root..root + 4].copy_from_slice(&2_u32.to_le_bytes());

    let found = fat_files(&image, &[]);

    assert_placed(&found, &[(&file, Confidence::ContiguousCarve)]);
    assert_eq!(found.len(), 1, "the directory is read once");
}
