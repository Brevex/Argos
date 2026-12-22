//! The file systems: deleted files come back with their names, times and the
//! extents that hold their bytes, also from a volume a later format left
//! behind. Damaged metadata, and metadata that points at itself, is refused or
//! bounded and never misread.

use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::ops::Range;
use std::time::{Duration, UNIX_EPOCH};

use argos_engine::finding::{ByteOffset, ByteRange, Confidence, Timestamps};
use argos_engine::fixture::volumes::{
    APFS_BLOCK, BTRFS_DATA_AT, BTRFS_NODE, BTRFS_SECTOR, BTRFS_SUPERBLOCK_AT, EXT4_BLOCK,
    EXT4_FILE, EXT4_FILE_AT, EXT4_FILE_DELETED_AT, EXT4_FILE_WRITTEN_AT, EXT4_JOURNAL,
    EXT4_JOURNAL_BLOCKS, EXT4_LEAF, FAT_CLUSTER, FilePlan, Image, NTFS_CLUSTER, SECTOR,
    apfs_container, apfs_cyclic_tree, btrfs_cyclic_tree, btrfs_node_logical, btrfs_node_offset,
    btrfs_reseal, btrfs_volume, btrfs_volume_compressed, btrfs_volume_striped_data,
    exfat_boot_sector, exfat_volume, ext4_backup_superblock, ext4_superblock, ext4_volume,
    ext4_volume_with_journal, fat32_volume, gpt_image, mbr, ntfs_boot_sector, ntfs_indx,
    ntfs_record, ntfs_record_resident, ntfs_usn_record, ntfs_volume, resident_payload_offset,
    run_list, truncated, usn_journal, with_u16_le, with_u32_le, zero_filled,
};
use argos_engine::fs::ntfs::{self, Ntfs};
use argos_engine::fs::volumes::{self, Sweep};
use argos_engine::fs::{DeletedFile, FsKind, Origin, apfs, btrfs, ext4, fat};

/// The extents a recovered file must claim, given its plan.
fn expect_extents(file: &FilePlan) -> Vec<ByteRange> {
    file.parts
        .iter()
        .map(|&(offset, len)| ByteRange::new(ByteOffset::new(offset as u64), len as u64))
        .collect()
}

/// Asserts that the claimed extents hold, in the order of the file, the bytes
/// that were planted. Offsets alone would also match a recovery that points at
/// the wrong bytes.
fn assert_recovers_the_planted_bytes(image: &[u8], file: &FilePlan, extents: &[ByteRange]) {
    assert_eq!(extents, expect_extents(file), "claimed extents");
    let mut recovered = Vec::with_capacity(file.content.len());
    for extent in extents {
        let start = usize::try_from(extent.start.get()).expect("test offsets fit usize");
        let len = usize::try_from(extent.len).expect("test lengths fit usize");
        recovered.extend_from_slice(&image[start..start + len]);
    }
    assert_eq!(
        recovered, file.content,
        "the claimed extents must hold the planted bytes"
    );
}

/// The partitions the tables of `image` list.
fn partitions(image: &[u8]) -> Vec<ByteRange> {
    volumes::partition_tables(&mut Cursor::new(image), image.len() as u64)
}

/// What a sweep of `image` finds, read as one window.
fn residue(image: &[u8]) -> Sweep {
    let mut found = Sweep::default();
    let whole = volumes::scan_window(image, ByteOffset::new(0), image.len() as u64, &mut found);
    assert!(whole, "the sweep must reach the end of the image");
    found.normalize();
    found
}

/// The deleted files that orphaned records in `len` bytes from `at` describe,
/// for a volume that began at `volume`.
fn orphan_scan(image: &[u8], volume: usize, at: usize, len: u64) -> Vec<DeletedFile> {
    let volume = ByteOffset::new(volume as u64);
    let geometry = Ntfs {
        volume_offset: volume,
        cluster_bytes: NTFS_CLUSTER as u64,
        mft_offset: volume,
        record_size: 1024,
        volume_bytes: 0,
    };
    let range = ByteRange::new(ByteOffset::new(at as u64), len);
    let census = &mut ntfs::Census::default();
    geometry.orphan_scan(&mut Cursor::new(image), range, census)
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
    let start = ByteOffset::new(0);
    let file = FilePlan::new("kept.jpg", BTRFS_DATA_AT, 4096);

    let image = ntfs_volume(BTRFS_VOLUME, 64 * NTFS_CLUSTER, &file);
    let third_record = 64 * NTFS_CLUSTER + 2 * 1024;
    let mut src = Damaged::at(&image, third_record);
    let ntfs = Ntfs::open(&mut src, start).expect("NTFS");
    let from_ntfs = ntfs.recover_deleted(&mut src);

    let image = ext4_volume(BTRFS_VOLUME, &file);
    let mut src = Damaged::at(&image, 11 * EXT4_BLOCK);
    let ext4 = ext4::Ext4::open(&mut src, start).expect("ext4");
    let from_ext4 = ext4.recover_from_journal(&mut src);

    let image = btrfs_volume(BTRFS_VOLUME, &file);
    let mut src = Damaged::at(&image, btrfs_node_offset(2));
    let btrfs = btrfs::Btrfs::open(&mut src, start).expect("btrfs");
    let live = btrfs.live(&mut src);
    let from_btrfs = btrfs.recover_deleted(&mut src, &live);

    let image = fat32_volume(BTRFS_VOLUME, &file);
    let allocation_table = 32 * SECTOR;
    let mut src = Damaged::at(&image, allocation_table);
    let fat = fat::Fat::open(&mut src, start).expect("FAT32");
    let from_fat = fat.recover_deleted(&mut src);

    for (system, found) in [
        ("NTFS", from_ntfs),
        ("ext4", from_ext4),
        ("btrfs", from_btrfs),
        ("FAT32", from_fat),
    ] {
        assert_eq!(found.len(), 1, "{system}");
        assert_eq!(found[0].extents, expect_extents(&file), "{system}");
    }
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

    assert!(
        partitions(&image).is_empty(),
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
        let cut = truncated(&image, keep);
        assert!(
            partitions(&cut).is_empty(),
            "a table truncated at {keep} bytes must not be reported"
        );
    }
}

#[test]
fn plain_mbr_partitions_are_listed() {
    let image = Image::new(1024 * 1024)
        .with(0, &mbr(2048, 1024, 0x83))
        .into_bytes();

    let sector = SECTOR as u64;
    assert_eq!(
        partitions(&image),
        [ByteRange::new(
            ByteOffset::new(2048 * sector),
            1024 * sector
        )]
    );
}

// NTFS

#[test]
fn ntfs_recovers_a_deleted_file_with_name_timestamps_and_extents() {
    let file = FilePlan::new("evidence.jpg", 512 * 1024, 9000);
    let image = ntfs_volume(2 * 1024 * 1024, 64 * NTFS_CLUSTER, &file);

    let mut src = Cursor::new(&image);
    let volume = Ntfs::open(&mut src, ByteOffset::new(0)).expect("the boot sector must validate");
    let found = volume.recover_deleted(&mut src);

    assert_eq!(found.len(), 1);
    let recovered = &found[0];
    assert_eq!(recovered.name.as_deref(), Some("evidence.jpg"));
    assert_eq!(recovered.size, file.content.len() as u64);
    assert_eq!(recovered.confidence, Confidence::FsMetadata);
    assert!(recovered.timestamps.created.is_some());
    assert!(recovered.timestamps.modified.is_some());
    assert_recovers_the_planted_bytes(&image, &file, &recovered.extents);
}

#[test]
fn the_boot_sector_copy_resolves_to_the_volume_rather_than_past_it() {
    // NTFS keeps its boot sector at the first sector of a volume and at the
    // last, and the two are alike. Taken for a start, the copy puts the volume
    // and its `$MFT` a volume's length past where they are, and none of its
    // files would come back.
    let volume_len = 2 * 1024 * 1024;
    let planted_at = 8 * 1024 * 1024;
    let file = FilePlan::new("evidence.jpg", 512 * 1024, 9000);
    let volume = ntfs_volume(volume_len, 64 * NTFS_CLUSTER, &file);
    // Not at zero, where "it starts at the anchor" and "it starts at zero"
    // would be the same.
    let image = Image::new(16 * 1024 * 1024)
        .with(planted_at, &volume)
        .into_bytes();
    let mut src = Cursor::new(&image);

    let primary = ByteOffset::new(planted_at as u64);
    let copy = ByteOffset::new((planted_at + volume_len - SECTOR) as u64);

    // Both anchors parse as boot sectors — that is the whole problem.
    assert!(
        Ntfs::open(&mut src, copy).is_some(),
        "the copy must look exactly like a boot sector, or this test is not the case"
    );

    // Confirmed against the `$MFT`, both resolve to the same volume.
    let from_primary = Ntfs::locate(&mut src, primary).expect("the primary must resolve");
    let from_copy =
        Ntfs::locate(&mut src, copy).expect("the copy must resolve to the volume it belongs to");

    assert_eq!(from_primary.volume_offset, primary);
    assert_eq!(
        from_copy.volume_offset, primary,
        "the copy must name the volume's start, not its own position"
    );
    assert_eq!(from_copy.mft_offset, from_primary.mft_offset);

    // And what that buys: the file comes back from either anchor.
    let found = from_copy.recover_deleted(&mut src);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name.as_deref(), Some("evidence.jpg"));
}

#[test]
fn the_change_journal_dates_a_batch_deletion_and_names_what_it_removed() {
    // The journal is the only place where NTFS records when a file was deleted:
    // a hundred files removed at once are a hundred entries with one time.
    let volume_len = 2 * 1024 * 1024;
    let mft_at = 64 * NTFS_CLUSTER;
    let journal_at = 96 * NTFS_CLUSTER;

    let batch = [
        ("infancia-001.jpg", 7_u64),
        ("infancia-002.jpg", 8),
        ("infancia-003.jpg", 9),
    ];
    let journal = usn_journal(&batch);
    let runs = run_list(&[(
        journal_at as u64 / NTFS_CLUSTER as u64,
        (journal.len() as u64).div_ceil(NTFS_CLUSTER as u64),
    )]);

    // Record 0 is the `$MFT`, and record 1 `$UsnJrnl`, whose journal is a named
    // stream.
    let mft_run = run_list(&[(mft_at as u64 / NTFS_CLUSTER as u64, 1)]);
    let mft_record = ntfs_record(true, None, 0, Some(&mft_run), NTFS_CLUSTER as u64);
    let usn_record = ntfs_usn_record("$J", &runs, journal.len() as u64);

    let image = Image::new(volume_len)
        .with(0, &ntfs_boot_sector(volume_len, mft_at))
        .with(mft_at, &mft_record)
        .with(mft_at + 1024, &usn_record)
        .with(journal_at, &journal)
        .into_bytes();

    let mut src = Cursor::new(&image);
    let volume = Ntfs::locate(&mut src, ByteOffset::new(0)).expect("the volume must resolve");
    let events = volume.change_journal(&mut src);

    assert_eq!(events.len(), batch.len(), "every deletion must be reported");
    let names: Vec<&str> = events
        .iter()
        .map(|entry| entry.event.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["infancia-001.jpg", "infancia-002.jpg", "infancia-003.jpg"]
    );

    // One timestamp across the batch: the signature of a single action.
    let stamps: std::collections::BTreeSet<_> =
        events.iter().map(|entry| entry.event.timestamp).collect();
    assert_eq!(stamps.len(), 1, "a batch deletion shares one moment");
    assert!(stamps.iter().next().expect("a stamp").is_some());

    // Each event points at its record, which ties it to a recovery better than
    // a name.
    assert_eq!(
        events[0].source_object,
        (mft_at + 7 * 1024) as u64,
        "an event must resolve through the volume's own geometry"
    );
}

#[test]
fn a_volume_without_a_change_journal_reports_no_events_rather_than_failing() {
    let file = FilePlan::new("evidence.jpg", 512 * 1024, 9000);
    let image = ntfs_volume(2 * 1024 * 1024, 64 * NTFS_CLUSTER, &file);
    let mut src = Cursor::new(&image);
    let volume = Ntfs::locate(&mut src, ByteOffset::new(0)).expect("the volume must resolve");

    assert!(
        volume.change_journal(&mut src).is_empty(),
        "no journal is not a failure — most residual volumes have none"
    );
}

#[test]
fn a_sector_that_parses_as_a_boot_sector_by_chance_locates_no_volume() {
    // A terabyte holds many sectors that look like a boot sector and describe
    // no volume. Kept, one costs the walk of an `$MFT` of noise, and orphaned
    // records would be placed by it.
    let file = FilePlan::new("evidence.jpg", 512 * 1024, 9000);
    let volume = ntfs_volume(2 * 1024 * 1024, 64 * NTFS_CLUSTER, &file);
    // The boot sector alone, with no volume behind it.
    let image = Image::new(4 * 1024 * 1024)
        .with(1024 * 1024, &volume[..SECTOR])
        .into_bytes();
    let mut src = Cursor::new(&image);

    let stray = ByteOffset::new(1024 * 1024);
    assert!(
        Ntfs::open(&mut src, stray).is_some(),
        "it must still parse, or the test proves nothing"
    );
    assert_eq!(
        Ntfs::locate(&mut src, stray),
        None,
        "no $MFT behind it means no volume to report"
    );
}

#[test]
fn ntfs_recovers_a_fragmented_file_in_run_order() {
    // Not in the order of the medium: joined by address, the bytes would
    // differ.
    let file = FilePlan::fragmented(
        "fragmented.jpg",
        &[
            (128 * NTFS_CLUSTER, NTFS_CLUSTER),
            (64 * NTFS_CLUSTER, NTFS_CLUSTER),
            (200 * NTFS_CLUSTER, 3000),
        ],
    );
    let image = ntfs_volume(4 * 1024 * 1024, 16 * NTFS_CLUSTER, &file);

    let mut src = Cursor::new(&image);
    let volume = Ntfs::open(&mut src, ByteOffset::new(0)).expect("the boot sector must validate");
    let found = volume.recover_deleted(&mut src);

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].extents.len(), 3, "one extent per data run");
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn ntfs_orphan_scan_finds_records_outside_any_mft() {
    let file = FilePlan::new("orphan.png", 700 * 1024, 4096);
    let volume = ntfs_volume(2 * 1024 * 1024, 64 * NTFS_CLUSTER, &file);
    // A format leaves the record and no boot sector.
    let record_at = 64 * NTFS_CLUSTER + 1024;
    let record = volume[record_at..record_at + 1024].to_vec();
    let mut image = volume;
    image[..SECTOR].fill(0);
    let orphan_at = 1_500_000_usize.next_multiple_of(1024);
    image[orphan_at..orphan_at + 1024].copy_from_slice(&record);

    let found = orphan_scan(&image, 0, orphan_at, 1024 * 16);

    assert_eq!(found.len(), 1, "the orphaned record must still be readable");
    assert_eq!(found[0].name.as_deref(), Some("orphan.png"));
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn an_orphaned_record_names_and_dates_its_file_without_any_volume() {
    // A format left the record, and nothing that says where its volume began.
    // The record still names the file. Where the content lies is another claim,
    // and this must not make it.
    let file = FilePlan::new("carousel.jpg", 700 * 1024, 40960);
    let volume = ntfs_volume(2 * 1024 * 1024, 64 * NTFS_CLUSTER, &file);
    let record_at = 64 * NTFS_CLUSTER + 1024;
    let record = volume[record_at..record_at + 1024].to_vec();
    let mut image = volume;
    image[..SECTOR].fill(0);
    let orphan_at = 1_500_000_usize.next_multiple_of(1024);
    image[orphan_at..orphan_at + 1024].copy_from_slice(&record);

    let found = ntfs::orphan_records(
        &mut Cursor::new(&image),
        ByteRange::new(ByteOffset::new(orphan_at as u64), 1024 * 16),
        &mut ntfs::Census::default(),
    );

    let [lost] = found.as_slice() else {
        panic!("expected exactly one orphaned record, got {}", found.len());
    };
    assert_eq!(lost.name.as_deref(), Some("carousel.jpg"));
    assert_eq!(lost.size, 40960, "the record states its own content length");
    assert_eq!(
        lost.record_at, orphan_at as u64,
        "the record's own position is where the lost $MFT lay"
    );
    assert!(
        !lost.timestamps.is_empty(),
        "a record carries the times the file was made and last written"
    );
    // The runs count the clusters of the volume, so a guess at its geometry can
    // be tested against them.
    assert!(
        lost.first_cluster.is_some(),
        "the run list gave a first cluster"
    );
    assert_eq!(
        lost.clusters * NTFS_CLUSTER as u64,
        40960,
        "the runs account for exactly the stated size at the true cluster size"
    );
}

#[test]
fn a_record_truncated_at_any_boundary_is_never_misread() {
    let file = FilePlan::new("evidence.jpg", 512 * 1024, 4096);
    let image = ntfs_volume(2 * 1024 * 1024, 64 * NTFS_CLUSTER, &file);
    let record_at = 64 * NTFS_CLUSTER + 1024;
    let record = &image[record_at..record_at + 1024];

    for keep in (0..1024).step_by(7) {
        let cut = truncated(record, keep);
        let mut probe = vec![0_u8; 4096];
        probe[..cut.len()].copy_from_slice(&cut);
        let found = orphan_scan(&probe, 0, 0, 1024);
        // Refused or parsed, but never with an extent past the end of the
        // address space.
        for recovered in found {
            for extent in recovered.extents {
                assert!(
                    extent.end().is_some(),
                    "a record truncated at {keep} produced an unbounded extent"
                );
            }
        }
    }
}

#[test]
fn an_overflowed_attribute_length_is_rejected() {
    // The first attribute's length field claims far more than the record.
    let record = ntfs_record(false, Some("x.jpg"), 0, Some(&run_list(&[(4, 1)])), 4096);
    let broken = with_u16_le(&record, 64 + 4, u16::MAX);
    let mut probe = vec![0_u8; 4096];
    probe[..broken.len()].copy_from_slice(&broken);

    let found = orphan_scan(&probe, 0, 0, 1024);
    assert!(
        found.is_empty(),
        "an attribute claiming more than the record must fail the parse"
    );
}

#[test]
fn ntfs_index_slack_yields_names_with_no_surviving_record() {
    let buffer = ntfs_indx(&[("holiday.jpg", 42), ("receipt.png", 43)]);
    let ghosts = ntfs::indx_names(&buffer);

    let names: Vec<&str> = ghosts.iter().map(|ghost| ghost.name.as_str()).collect();
    assert!(names.contains(&"holiday.jpg"));
    assert!(names.contains(&"receipt.png"));
    assert_eq!(ghosts[0].mft_record, 42);
}

#[test]
fn usn_journal_yields_deletion_events() {
    let journal = usn_journal(&[("deleted.jpg", 77)]);
    let deletions = ntfs::usn_deletions(&journal);

    assert_eq!(deletions.len(), 1);
    assert_eq!(deletions[0].name, "deleted.jpg");
    assert_eq!(deletions[0].mft_record, 77);
    assert!(deletions[0].timestamp.is_some());
}

#[test]
fn no_debug_impl_ever_renders_a_name_read_off_the_medium() {
    let file = FilePlan::new("private-photo.jpg", 512 * 1024, 2048);
    let image = ntfs_volume(2 * 1024 * 1024, 64 * NTFS_CLUSTER, &file);
    let mut src = Cursor::new(&image);
    let volume = Ntfs::open(&mut src, ByteOffset::new(0)).expect("valid");

    let rendered = [
        format!("{:?}", volume.recover_deleted(&mut src)[0]),
        format!(
            "{:?}",
            ntfs::indx_names(&ntfs_indx(&[("private-photo.jpg", 1)]))
        ),
        format!(
            "{:?}",
            ntfs::usn_deletions(&usn_journal(&[("private-photo.jpg", 1)]))
        ),
        {
            let planted = FilePlan::new("private-photo.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
            let volume = btrfs_volume(BTRFS_VOLUME, &planted);
            let mut src = Cursor::new(&volume);
            let fs = btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("valid");
            let live = fs.live(&mut src);
            format!("{:?}", fs.recover_deleted(&mut src, &live))
        },
    ];
    for output in rendered {
        assert!(
            !output.contains("private-photo"),
            "Debug leaked a name read off the medium: {output}"
        );
    }
}

// ext4

/// The deleted files that the journal of the ext4 volume `image` describes.
fn from_ext4(image: &[u8]) -> Vec<DeletedFile> {
    let mut src = Cursor::new(image);
    let fs = ext4::Ext4::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    fs.recover_from_journal(&mut src)
}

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
    assert_eq!(recovered.source_object, Some(EXT4_FILE as u64));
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
    let (mut image, _) = ext4_with_a_deleted_file();
    let expected = from_ext4(&image);
    let log = (EXT4_JOURNAL + 1) * EXT4_BLOCK..(EXT4_JOURNAL + EXT4_JOURNAL_BLOCKS) * EXT4_BLOCK;
    for turned in 1..EXT4_JOURNAL_BLOCKS - 1 {
        image[log.clone()].rotate_right(EXT4_BLOCK);
        assert_eq!(from_ext4(&image), expected, "turned by {turned} blocks");
    }
}

#[test]
fn a_transaction_that_was_cut_short_proves_nothing() {
    // The blocks behind its descriptor may be what an earlier transaction left
    // there, and no copies of what the descriptor lists.
    let (image, _) = ext4_with_a_deleted_file();
    let number_at = (EXT4_JOURNAL + 1) * EXT4_BLOCK + 8;
    let cut_short = with_u32_le(&image, number_at, 500_u32.swap_bytes());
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
        EXT4_FILE_WRITTEN_AT..EXT4_FILE_WRITTEN_AT + 256,
        EXT4_FILE_AT,
    );
    assert_eq!(from_ext4(&existing), []);

    // The same inode given out again, which its generation shows.
    let reused = with_u32_le(&existing, EXT4_FILE_AT + 100, 7);
    assert_eq!(from_ext4(&reused), deleted);

    // A volume that was not unmounted: its journal has a deletion that did not
    // get into place yet.
    let superblock = EXT4_JOURNAL * EXT4_BLOCK;
    let first_not_in_place = with_u32_le(&existing, superblock + 24, 2_u32.swap_bytes());
    let dirty = with_u32_le(&first_not_in_place, superblock + 28, 1_u32.swap_bytes());
    assert_eq!(from_ext4(&dirty), deleted);
}

#[test]
fn an_ext4_file_comes_back_as_it_was_last() {
    // The second transaction made the file shorter instead of deleting it.
    let (mut image, file) = ext4_with_a_deleted_file();
    image.copy_within(
        EXT4_FILE_WRITTEN_AT..EXT4_FILE_WRITTEN_AT + 256,
        EXT4_FILE_DELETED_AT,
    );
    let shorter = 2053;
    let found = from_ext4(&with_u32_le(&image, EXT4_FILE_DELETED_AT + 4, shorter));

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
    let late = with_u32_le(&image, EXT4_FILE_WRITTEN_AT + 144, 1 << 31);
    let late = with_u32_le(&late, EXT4_FILE_WRITTEN_AT + 148, 1);
    assert_eq!(times(&late).created, at(1 << 31));

    // The inodes of an older file system have no time of creation.
    let older = with_u16_le(&image, EXT4_FILE_WRITTEN_AT + 128, 0);
    assert_eq!(times(&older).created, None);

    // Until the space of the file is free, the field for the time of its
    // deletion holds the number of another inode.
    let unfinished = with_u32_le(&image, EXT4_FILE_AT + 20, 9);
    assert_eq!(times(&unfinished).deleted, expected.deleted);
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
    only_in_journal[EXT4_LEAF * EXT4_BLOCK..][..EXT4_BLOCK].fill(0xEE);
    // The third tag, after two of 16 bytes and the identity behind the first.
    let third_tag = (EXT4_JOURNAL + 1) * EXT4_BLOCK + 12 + 2 * 16 + 16;
    let only_in_place = with_u32_le(&image, third_tag, 1_u32.swap_bytes());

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
    // What settles an anchor is whether the root directory it implies is there.
    let sb = ext4_superblock(256);
    let stray = Image::new(256 * EXT4_BLOCK)
        .with(EXT4_BLOCK, &sb)
        .into_bytes();

    assert!(
        ext4::Ext4::from_superblock(&sb, ByteOffset::new(0)).is_some(),
        "the superblock is self-consistent, which is exactly why consistency \
         cannot be the whole test"
    );
    assert_eq!(
        ext4::Ext4::locate(&mut Cursor::new(&stray), ByteOffset::new(0)),
        None,
        "no root directory is behind this anchor, so it names no filesystem"
    );

    // The same anchor, with a filesystem behind it, does locate.
    let file = FilePlan::new("kept.jpg", 64 * EXT4_BLOCK, 4096);
    let real = ext4_volume(256 * EXT4_BLOCK, &file);
    assert!(
        ext4::Ext4::locate(&mut Cursor::new(&real), ByteOffset::new(0)).is_some(),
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
            ext4::Ext4::from_superblock(&sb, ByteOffset::new(0)),
            None,
            "a superblock with {what} is not a superblock"
        );
    }
}

#[test]
fn ext4_falls_back_to_a_backup_superblock() {
    let file = FilePlan::new("deleted.jpg", 64 * EXT4_BLOCK, EXT4_BLOCK);
    let mut image = ext4_volume(256 * EXT4_BLOCK, &file);
    // The copy in group 1, with the first one destroyed.
    image.resize(8200 * EXT4_BLOCK, 0);
    let primary = image[EXT4_BLOCK..2 * EXT4_BLOCK].to_vec();
    let backup_at = 8192 * EXT4_BLOCK + 1024;
    image[backup_at..backup_at + EXT4_BLOCK].copy_from_slice(&primary);
    image[EXT4_BLOCK..2 * EXT4_BLOCK].fill(0);

    let fs = ext4::Ext4::open(&mut Cursor::new(&image), ByteOffset::new(0))
        .expect("a backup superblock must be found");
    assert_eq!(fs.block_bytes, EXT4_BLOCK as u64);
}

#[test]
fn a_backup_superblock_locates_the_volume_it_belongs_to_rather_than_past_it() {
    // Only a backup superblock is left. Taken for the first one, it puts the
    // volume and all its blocks a whole number of groups too far.
    let file = FilePlan::new("deleted.jpg", 64 * EXT4_BLOCK, EXT4_BLOCK);
    let mut image = ext4_volume(256 * EXT4_BLOCK, &file);
    image.resize(8200 * EXT4_BLOCK, 0);
    let primary = image[EXT4_BLOCK..2 * EXT4_BLOCK].to_vec();
    let backup_at = 8193 * EXT4_BLOCK;
    image[backup_at..backup_at + EXT4_BLOCK].copy_from_slice(&ext4_backup_superblock(&primary, 1));
    image[EXT4_BLOCK..2 * EXT4_BLOCK].fill(0);

    // Where the sweep would place the volume: 1,024 bytes before the
    // superblock.
    let anchor = ByteOffset::new((backup_at - 1024) as u64);
    let located = ext4::Ext4::locate(&mut Cursor::new(&image), anchor)
        .expect("a backup names the volume it belongs to");
    assert_eq!(
        located.volume_offset,
        ByteOffset::new(0),
        "the backup must resolve to the volume's real start, not to its own"
    );
    assert_eq!(located.block_bytes, EXT4_BLOCK as u64);
}

#[test]
fn an_extent_tree_claiming_an_impossible_depth_yields_no_extents() {
    // Nine levels, where the format stops at five.
    let (image, _) = ext4_with_a_deleted_file();
    let too_deep = with_u16_le(&image, EXT4_FILE_WRITTEN_AT + 46, 9);
    assert_eq!(from_ext4(&too_deep), []);
}

// FAT32 / exFAT

#[test]
fn fat32_recovers_a_deleted_entry_with_its_long_name() {
    let file = FilePlan::new("vacation-photo.jpg", 256 * FAT_CLUSTER, 5000);
    let image = fat32_volume(1024 * FAT_CLUSTER, &file);

    let mut src = Cursor::new(&image);
    let volume =
        fat::Fat::open(&mut src, ByteOffset::new(0)).expect("the boot sector must validate");
    assert_eq!(volume.kind, FsKind::Fat32);
    let found = volume.recover_deleted(&mut src);

    assert_eq!(found.len(), 1);
    let recovered = &found[0];
    assert_eq!(recovered.name.as_deref(), Some("vacation-photo.jpg"));
    assert_eq!(recovered.size, file.content.len() as u64);
    assert!(recovered.timestamps.modified.is_some());
    assert_recovers_the_planted_bytes(&image, &file, &recovered.extents);
    assert_eq!(
        recovered.confidence,
        Confidence::Reassembled,
        "the FAT chain is gone, so contiguity is an assumption, not metadata"
    );
}

#[test]
fn exfat_recovers_a_deleted_entry_set_with_exact_extents() {
    let file = FilePlan::new("clip.png", 256 * FAT_CLUSTER, 7000);
    let image = exfat_volume(1024 * FAT_CLUSTER, &file);

    let mut src = Cursor::new(&image);
    let volume =
        fat::Fat::open(&mut src, ByteOffset::new(0)).expect("the boot sector must validate");
    assert_eq!(volume.kind, FsKind::ExFat);
    let found = volume.recover_deleted(&mut src);

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name.as_deref(), Some("clip.png"));
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
    assert_eq!(
        found[0].confidence,
        Confidence::FsMetadata,
        "a NoFatChain stream stores exact extents"
    );
}

#[test]
fn a_zero_filled_or_truncated_fat_directory_yields_nothing() {
    let file = FilePlan::new("clip.png", 256 * FAT_CLUSTER, 1024);
    let image = fat32_volume(1024 * FAT_CLUSTER, &file);
    let volume = fat::Fat::from_boot_sector(&image[..SECTOR], ByteOffset::new(0))
        .expect("the boot sector must validate");

    assert!(
        volume
            .deleted_in_directory(&zero_filled(FAT_CLUSTER))
            .is_empty()
    );
    for keep in [0_usize, 1, 31, 33, 100] {
        // A partial entry must never be reported as a recovered file.
        let cut = truncated(&zero_filled(FAT_CLUSTER), keep);
        assert!(volume.deleted_in_directory(&cut).is_empty());
    }
}

// APFS

#[test]
fn apfs_recovers_an_inode_present_in_an_older_checkpoint() {
    let file = FilePlan::new("shot.jpg", 32 * APFS_BLOCK, 2 * APFS_BLOCK);
    let image = apfs_container(64 * APFS_BLOCK, &file);

    let mut src = Cursor::new(&image);
    let container = apfs::Apfs::open(&mut src, ByteOffset::new(0))
        .expect("the container superblock must validate");
    assert!(
        container.checkpoints.len() >= 2,
        "the descriptor ring must yield an older checkpoint"
    );
    let found = container.recover_deleted(&mut src);

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name.as_deref(), Some("shot.jpg"));
    assert_eq!(found[0].confidence, Confidence::FsMetadata);
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn apfs_rejects_an_object_whose_checksum_does_not_match() {
    let file = FilePlan::new("shot.jpg", 32 * APFS_BLOCK, APFS_BLOCK);
    let mut image = apfs_container(64 * APFS_BLOCK, &file);
    // Corrupt a byte covered by the Fletcher-64 checksum.
    image[64] ^= 0xFF;

    let container = apfs::Apfs::open(&mut Cursor::new(&image), ByteOffset::new(0));
    assert!(
        container.is_none(),
        "an object failing its checksum must never be trusted"
    );
}

#[test]
fn a_cyclic_apfs_tree_terminates_instead_of_looping() {
    let file = FilePlan::new("shot.jpg", 32 * APFS_BLOCK, APFS_BLOCK);
    let mut image = apfs_container(64 * APFS_BLOCK, &file);
    // The tree of the older checkpoint becomes a node that points back at
    // itself.
    let cyclic = apfs_cyclic_tree(9);
    image[9 * APFS_BLOCK..10 * APFS_BLOCK].copy_from_slice(&cyclic);

    let mut src = Cursor::new(&image);
    let container = apfs::Apfs::open(&mut src, ByteOffset::new(0))
        .expect("the container superblock must validate");
    // The bounded walk must return; that this call ends is the assertion.
    let found = container.recover_deleted(&mut src);
    assert!(
        found.is_empty(),
        "a cyclic tree carries no recoverable records"
    );
}

// btrfs

/// Size of the volume in every btrfs case: the metadata chunk, and room for
/// content.
const BTRFS_VOLUME: usize = 1 << 20;

#[test]
fn btrfs_recovers_an_inode_present_in_an_older_backup_root() {
    let file = FilePlan::new("shot.jpg", BTRFS_DATA_AT, 3 * BTRFS_SECTOR);
    let image = btrfs_volume(BTRFS_VOLUME, &file);

    let mut src = Cursor::new(&image);
    let fs =
        btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    assert!(
        fs.backups.len() >= 2,
        "the superblock must retain an older root set"
    );
    let live = fs.live(&mut src);
    let found = fs.recover_deleted(&mut src, &live);

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name.as_deref(), Some("shot.jpg"));
    assert_eq!(found[0].confidence, Confidence::FsMetadata);
    assert!(
        found[0].timestamps.modified.is_some(),
        "the inode item's times must be carried through"
    );
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn btrfs_recovers_a_fragmented_file_in_extent_order() {
    let file = FilePlan::fragmented(
        "holiday.jpg",
        &[
            (BTRFS_DATA_AT + 4 * BTRFS_SECTOR, BTRFS_SECTOR),
            (BTRFS_DATA_AT, 2 * BTRFS_SECTOR),
            (BTRFS_DATA_AT + 8 * BTRFS_SECTOR, BTRFS_SECTOR),
        ],
    );
    let image = btrfs_volume(BTRFS_VOLUME, &file);

    let mut src = Cursor::new(&image);
    let fs =
        btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    let live = fs.live(&mut src);
    let found = fs.recover_deleted(&mut src, &live);

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].extents.len(), 3);
    // In the order of the file, which is not that of the medium.
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn a_btrfs_file_ends_where_its_size_says_and_not_with_its_last_sector() {
    let first = (BTRFS_DATA_AT + 4 * BTRFS_SECTOR, BTRFS_SECTOR);
    let last = (BTRFS_DATA_AT, BTRFS_SECTOR + 1234);
    let file = FilePlan::fragmented("shot.jpg", &[first, last]);
    let image = btrfs_volume(BTRFS_VOLUME, &file);

    let mut src = Cursor::new(&image);
    let fs =
        btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    let live = fs.live(&mut src);
    let found = fs.recover_deleted(&mut src, &live);

    assert_eq!(found.len(), 1);
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn btrfs_resolves_extents_through_the_chunk_tree() {
    let file = FilePlan::new("mapped.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let image = btrfs_volume(BTRFS_VOLUME, &file);

    let mut src = Cursor::new(&image);
    let fs =
        btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    let live = fs.live(&mut src);
    let found = fs.recover_deleted(&mut src, &live);

    assert_eq!(found.len(), 1);
    // The two addresses differ, so a reader that took one for the other would
    // not have got here.
    assert_ne!(
        btrfs_node_logical(0),
        btrfs_node_offset(0) as u64,
        "the fixture must not let logical and physical coincide"
    );
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn a_stale_tree_block_no_root_reaches_still_names_its_file() {
    let file = FilePlan::new("gone.jpg", BTRFS_DATA_AT, 2 * BTRFS_SECTOR);
    let image = btrfs_volume(BTRFS_VOLUME, &file);

    let mut src = Cursor::new(&image);
    let fs =
        btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    let live = fs.live(&mut src);
    let found = fs.orphan_scan(
        &mut src,
        &live,
        ByteRange::new(ByteOffset::new(0), image.len() as u64),
    );

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name.as_deref(), Some("gone.jpg"));
    // No live tree reaches the leaf, so the extents may belong to another file
    // by now.
    assert_eq!(found[0].confidence, Confidence::JournalResidue);
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn btrfs_rejects_a_block_whose_checksum_does_not_match() {
    let file = FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let mut image = btrfs_volume(BTRFS_VOLUME, &file);
    // Corrupt a byte the seal covers, and leave the seal alone.
    image[btrfs_node_offset(4) + 64] ^= 0xFF;

    let mut src = Cursor::new(&image);
    let fs =
        btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    let live = fs.live(&mut src);
    let found = fs.recover_deleted(&mut src, &live);

    assert!(
        found.is_empty(),
        "a block failing its checksum must never be trusted"
    );
}

#[test]
fn a_superblock_whose_checksum_does_not_match_locates_no_volume() {
    let file = FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let mut image = btrfs_volume(BTRFS_VOLUME, &file);
    image[BTRFS_SUPERBLOCK_AT + 100] ^= 0xFF;

    assert!(btrfs::Btrfs::open(&mut Cursor::new(&image), ByteOffset::new(0)).is_none());
    assert!(
        residue(&image).volumes.is_empty(),
        "a corrupt superblock must not be reported as a volume"
    );
}

#[test]
fn a_cyclic_btrfs_tree_terminates_instead_of_looping() {
    let file = FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let mut image = btrfs_volume(BTRFS_VOLUME, &file);
    // The tree of the past generation becomes a node that points back at
    // itself.
    let cyclic = btrfs_cyclic_tree(btrfs_node_logical(4));
    let at = btrfs_node_offset(4);
    image[at..at + BTRFS_NODE].copy_from_slice(&cyclic);

    let mut src = Cursor::new(&image);
    let fs =
        btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    // The bounded walk must return; that this call ends is the assertion.
    let live = fs.live(&mut src);
    let found = fs.recover_deleted(&mut src, &live);
    assert!(
        found.is_empty(),
        "a cyclic tree carries no recoverable records"
    );
}

#[test]
fn a_truncated_btrfs_superblock_is_never_misread() {
    let file = FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let image = btrfs_volume(BTRFS_VOLUME, &file);
    for keep in [0, 64, 100, BTRFS_SUPERBLOCK_AT, BTRFS_SUPERBLOCK_AT + 2048] {
        let cut = truncated(&image, keep);
        let opened = btrfs::Btrfs::open(&mut Cursor::new(&cut), ByteOffset::new(0));
        assert!(
            opened.is_none(),
            "a superblock cut at {keep} must not yield a volume"
        );
    }
}

#[test]
fn an_overflowed_item_count_is_rejected_before_any_allocation() {
    let file = FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let mut image = btrfs_volume(BTRFS_VOLUME, &file);
    // The number of items, at byte 96, with the checksum made right again.
    let at = btrfs_node_offset(4);
    image[at + 96..at + 100].copy_from_slice(&u32::MAX.to_le_bytes());
    btrfs_reseal(&mut image, at);

    let mut src = Cursor::new(&image);
    let fs =
        btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    // It ends at what the block can hold.
    let live = fs.live(&mut src);
    let found = fs.recover_deleted(&mut src, &live);
    assert!(
        found.len() <= 1,
        "an absurd item count must not multiply records"
    );
}

#[test]
fn a_striped_chunk_yields_no_extents_rather_than_wrong_ones() {
    let file = FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let image = btrfs_volume_striped_data(BTRFS_VOLUME, &file);

    let mut src = Cursor::new(&image);
    let fs =
        btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    let live = fs.live(&mut src);
    let found = fs.recover_deleted(&mut src, &live);

    assert!(
        found.is_empty(),
        "a chunk whose stripes are partly on another device must not be resolved"
    );
}

#[test]
fn a_compressed_extent_is_not_reported_as_the_file() {
    let file = FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let image = btrfs_volume_compressed(BTRFS_VOLUME, &file);

    let mut src = Cursor::new(&image);
    let fs =
        btrfs::Btrfs::open(&mut src, ByteOffset::new(0)).expect("the superblock must validate");
    let live = fs.live(&mut src);
    let found = fs.recover_deleted(&mut src, &live);

    assert!(
        found.is_empty(),
        "compressed bytes on the medium are not the file's bytes"
    );
}

#[test]
fn a_btrfs_mirror_locates_the_volume_when_the_primary_is_gone() {
    let file = FilePlan::new("shot.jpg", BTRFS_DATA_AT, BTRFS_SECTOR);
    let mut image = btrfs_volume(BTRFS_VOLUME, &file);
    // The first superblock is destroyed. A copy says which one it is, and so
    // where the volume begins.
    let mirror = argos_engine::fixture::volumes::btrfs_superblock(
        BTRFS_SUPERBLOCK_AT as u64,
        image.len() as u64,
        9,
        btrfs_node_logical(1),
        btrfs_node_logical(0),
        &[(6, btrfs_node_logical(3)), (9, btrfs_node_logical(1))],
    );
    assert_eq!(
        &image[BTRFS_SUPERBLOCK_AT..BTRFS_SUPERBLOCK_AT + 4096],
        &*mirror,
        "the fixture's superblock must be reproducible for this test to mean anything"
    );
    image[..BTRFS_SUPERBLOCK_AT].fill(0);

    let sweep = residue(&image);
    let volume = sweep
        .volumes
        .iter()
        .find(|volume| volume.kind == FsKind::Btrfs)
        .expect("the btrfs volume must be found");
    assert_eq!(volume.range.start, ByteOffset::new(0));
    assert_eq!(volume.allocation_bytes, BTRFS_SECTOR as u64);
}

#[test]
fn residue_sweep_finds_a_btrfs_volume_under_a_later_format() {
    let file = FilePlan::new("old.jpg", BTRFS_DATA_AT, 2 * BTRFS_SECTOR);
    let mut image = btrfs_volume(BTRFS_VOLUME, &file);
    // Formatted as NTFS: a boot sector at the start, and the superblock 64 KiB
    // in is still there, as are the trees and the content.
    let boot = ntfs_boot_sector(image.len(), 64 * NTFS_CLUSTER);
    image[..SECTOR].copy_from_slice(&boot);

    let sweep = residue(&image);
    let kinds: Vec<FsKind> = sweep.volumes.iter().map(|volume| volume.kind).collect();
    assert!(
        kinds.contains(&FsKind::Btrfs),
        "the pre-format btrfs volume must still be found: {kinds:?}"
    );

    let residual = sweep
        .volumes
        .iter()
        .find(|volume| volume.kind == FsKind::Btrfs)
        .expect("btrfs residue");
    assert_eq!(residual.origin, Origin::Residual);
    let mut src = Cursor::new(&image);
    let fs = btrfs::Btrfs::open(&mut src, residual.range.start)
        .expect("the residual superblock must validate");
    let live = fs.live(&mut src);
    let found = fs.recover_deleted(&mut src, &live);
    assert_eq!(found.len(), 1);
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

// residue sweep

#[test]
fn residue_sweep_finds_a_filesystem_two_reformats_ago() {
    // An ext4 volume formatted as NTFS: a boot sector at offset 0, and the
    // superblock 1 KiB in is still there, as is the content.
    let file = FilePlan::new("old.jpg", 64 * EXT4_BLOCK, 2 * EXT4_BLOCK);
    let mut image = ext4_volume(512 * EXT4_BLOCK, &file);
    // The re-format writes a fresh NTFS boot sector and its $MFT area only.
    let boot = ntfs_boot_sector(image.len(), 64 * NTFS_CLUSTER);
    image[..SECTOR].copy_from_slice(&boot);

    let sweep = residue(&image);

    let kinds: Vec<FsKind> = sweep.volumes.iter().map(|volume| volume.kind).collect();
    assert!(
        kinds.contains(&FsKind::Ntfs),
        "the current filesystem must be seen: {kinds:?}"
    );
    assert!(
        kinds.contains(&FsKind::Ext4),
        "the pre-format ext4 volume must still be found: {kinds:?}"
    );

    // And its deleted file comes back, byte for byte.
    let residual = sweep
        .volumes
        .iter()
        .find(|volume| volume.kind == FsKind::Ext4)
        .expect("ext4 residue");
    assert_eq!(residual.origin, Origin::Residual);
    let mut src = Cursor::new(&image);
    let fs = ext4::Ext4::open(&mut src, residual.range.start)
        .expect("the residual superblock must validate");
    let found = fs.recover_from_journal(&mut src);
    assert_eq!(found.len(), 1);
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn residue_sweep_marks_volumes_listed_in_the_current_table() {
    let file = FilePlan::new("photo.jpg", 256 * FAT_CLUSTER, 1024);
    let volume = fat32_volume(1024 * FAT_CLUSTER, &file);
    let mut sweep = residue(&volume);
    sweep.mark_current(&[ByteRange::new(ByteOffset::new(0), volume.len() as u64)]);

    let fat = sweep
        .volumes
        .iter()
        .find(|found| found.kind == FsKind::Fat32)
        .expect("the FAT volume must be found");
    assert_eq!(fat.origin, Origin::Current);
}

#[test]
fn windows_scanned_in_any_order_give_one_sweep() {
    // Workers finish their windows in any order, and a name can come from the
    // first index that has one. Two scans of a medium must give one name.
    const WINDOW: usize = 32 * 1024;
    let volume = ntfs_volume(256 * 1024, 16 * NTFS_CLUSTER, &FilePlan::new("a.jpg", 0, 1));
    let mut image = Image::new(volume.len()).with(0, &volume);
    for at in (128 * 1024..256 * 1024).step_by(24 * 1024) {
        image = image.with(at, &ntfs_indx(&[("old-name.jpg", 42)]));
    }
    let image = image.into_bytes();

    let step = WINDOW - volumes::WINDOW_OVERLAP_BYTES;
    let windows: Vec<Sweep> = (0..image.len())
        .step_by(step)
        .map(|at| {
            let window = &image[at..image.len().min(at + WINDOW)];
            let mut found = Sweep::default();
            let start = ByteOffset::new(at as u64);
            assert!(volumes::scan_window(
                window,
                start,
                image.len() as u64,
                &mut found
            ));
            found
        })
        .collect();
    let joined = |windows: Vec<Sweep>| {
        let mut sweep = Sweep::default();
        for window in windows {
            sweep.merge(window);
        }
        sweep.normalize();
        sweep
    };

    let whole = residue(&image);
    assert!(
        whole.ntfs_indexes.len() > 4,
        "the case needs several buffers"
    );
    assert_eq!(joined(windows.clone()), whole);
    assert_eq!(joined(windows.into_iter().rev().collect()), whole);
}

#[test]
fn zero_filled_and_random_regions_yield_no_anchors() {
    let zeros = zero_filled(512 * 1024);
    assert!(residue(&zeros).volumes.is_empty());

    let patterned: Vec<u8> = (0..512_u32 * 1024)
        .map(|i| u8::try_from((i * 37 + 11) % 251).unwrap_or(0))
        .collect();
    assert!(
        residue(&patterned).volumes.is_empty(),
        "patterned filler must not produce phantom volumes"
    );
}

// regressions: extents must point at the real bytes

#[test]
fn a_resident_data_extent_points_at_the_payload_in_the_record() {
    // A file of a few hundred bytes lies inside its record. Its extent must say
    // where on the medium, and not where in the record.
    let payload: Vec<u8> = (0..200_u16).map(|i| (i % 251) as u8).collect();
    let record = ntfs_record_resident("note.txt", &payload);
    let record_at = 1024 * 1024;
    let payload_at = record_at + resident_payload_offset(&record, &payload);
    let image = Image::new(2 * 1024 * 1024)
        .with(record_at, &record)
        .into_bytes();

    let found = orphan_scan(&image, 0, record_at, 1024);

    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].extents,
        vec![ByteRange::new(
            ByteOffset::new(payload_at as u64),
            payload.len() as u64
        )],
    );
    let start = payload_at;
    assert_eq!(
        &image[start..start + payload.len()],
        &*payload,
        "the claimed extent must hold the resident payload"
    );
}

#[test]
fn orphan_extents_are_resolved_against_the_volume_they_belong_to() {
    // Runs count clusters from the start of the volume, wherever that is.
    const VOLUME_AT: usize = 8 * 1024 * 1024;
    let file = FilePlan::new("orphan.jpg", VOLUME_AT + 64 * NTFS_CLUSTER, 4096);
    let inner = FilePlan::new("orphan.jpg", 64 * NTFS_CLUSTER, 4096);
    let volume = ntfs_volume(2 * 1024 * 1024, 16 * NTFS_CLUSTER, &inner);
    let image = Image::new(VOLUME_AT + 2 * 1024 * 1024)
        .with(VOLUME_AT, &volume)
        .into_bytes();

    let record_at = VOLUME_AT + 16 * NTFS_CLUSTER + 1024;
    let found = orphan_scan(&image, VOLUME_AT, record_at, 1024);

    assert_eq!(found.len(), 1);
    assert_recovers_the_planted_bytes(&image, &file, &found[0].extents);
}

#[test]
fn an_ntfs_file_ends_before_a_hole_in_it() {
    // One cluster at 4, two that are nowhere, and one at 9: what the last holds
    // belongs three clusters into the file, not one.
    let runs = [0x11, 1, 4, 0x01, 2, 0x11, 1, 5, 0];
    let size = 4 * NTFS_CLUSTER as u64;
    let record = ntfs_record(false, Some("holed.jpg"), 0, Some(&runs), size);
    let image = Image::new(64 * 1024).with(4096, &record).into_bytes();

    let found = orphan_scan(&image, 0, 4096, 1024);

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].size, size, "the size says that more is missing");
    let first = ByteOffset::new(4 * NTFS_CLUSTER as u64);
    assert_eq!(
        found[0].extents,
        [ByteRange::new(first, NTFS_CLUSTER as u64)]
    );
}

#[test]
fn an_orphaned_record_keeps_every_fragment_of_its_run_list() {
    // The runs are what a guess at the geometry is tested against, one trial
    // for each, and nothing else holds them once the record is gone.
    let runs = run_list(&[(4, 2), (64, 3), (9, 1)]);
    let record = ntfs_record(
        false,
        Some("split.jpg"),
        0,
        Some(&runs),
        6 * NTFS_CLUSTER as u64,
    );
    let image = Image::new(64 * 1024).with(0, &record).into_bytes();

    let found = ntfs::orphan_records(
        &mut Cursor::new(&image),
        ByteRange::new(ByteOffset::new(0), 1024),
        &mut ntfs::Census::default(),
    );

    let [lost] = found.as_slice() else {
        panic!("expected exactly one orphaned record, got {}", found.len());
    };
    let stated: Vec<(Option<u64>, u64)> = lost
        .runs
        .iter()
        .map(|run| (run.lcn, run.clusters))
        .collect();
    assert_eq!(
        stated,
        vec![(Some(4), 2), (Some(64), 3), (Some(9), 1)],
        "every run the record states must survive, in file order"
    );
    assert_eq!(lost.first_cluster, Some(4));
    assert_eq!(lost.clusters, 6);
    assert_eq!(
        lost.clusters * NTFS_CLUSTER as u64,
        lost.size,
        "the runs account for exactly the stated size at the true cluster size"
    );
}

#[test]
fn the_census_counts_the_records_the_scan_does_not_report() {
    // What the region held is counted even when none of it is reported, or a
    // thin medium would look like a stage that failed.
    let deleted = ntfs_record(
        false,
        Some("holiday.jpg"),
        0,
        Some(&run_list(&[(4, 1), (9, 1)])),
        2 * NTFS_CLUSTER as u64,
    );
    let live = ntfs_record(true, Some("live.jpg"), 0, Some(&run_list(&[(20, 1)])), 4096);
    let ledger = ntfs_record(
        false,
        Some("notes.txt"),
        0,
        Some(&run_list(&[(30, 1)])),
        4096,
    );
    let image = Image::new(64 * 1024)
        .with(0, &deleted)
        .with(1024, &live)
        .with(2048, &ledger)
        .into_bytes();

    let mut census = ntfs::Census::default();
    let found = ntfs::orphan_records(
        &mut Cursor::new(&image),
        ByteRange::new(ByteOffset::new(0), 3 * 1024),
        &mut census,
    );

    assert_eq!(found.len(), 2, "only the records marked free are reported");
    assert_eq!(
        census.seen, 3,
        "every `FILE` signature in the region is seen"
    );
    assert_eq!(census.valid, 3, "all three records parse");
    assert_eq!(
        census.in_use, 1,
        "the record the scan declines to report is what this exists to count"
    );
    assert_eq!(census.non_resident, 2, "both deleted records carry a map");
    assert_eq!(census.resident, 0);
    assert_eq!(
        census.image_named, 1,
        "only one of the deleted records names an image"
    );
    assert_eq!(
        (census.runs[0], census.runs[1]),
        (1, 1),
        "the one-run list and the two-run list land in their own buckets"
    );
    assert_eq!(
        census.runs.iter().sum::<u64>(),
        census.non_resident,
        "every record with a map is in exactly one bucket"
    );
}

#[test]
fn a_census_adds_the_second_region_to_the_first() {
    let record = ntfs_record(false, Some("one.jpg"), 0, Some(&run_list(&[(4, 1)])), 4096);
    let image = Image::new(64 * 1024).with(0, &record).into_bytes();
    let region = ByteRange::new(ByteOffset::new(0), 1024);

    let mut census = ntfs::Census::default();
    for pass in 1..=2 {
        ntfs::orphan_records(&mut Cursor::new(&image), region, &mut census);
        assert_eq!(
            (census.seen, census.valid, census.non_resident),
            (pass, pass, pass)
        );
        assert_eq!((census.image_named, census.runs[0]), (pass, pass));
    }
}

#[test]
fn the_orphan_scan_ignores_records_still_in_use() {
    let live = ntfs_record(true, Some("live.jpg"), 0, Some(&run_list(&[(4, 1)])), 4096);
    let image = Image::new(64 * 1024).with(0, &live).into_bytes();

    let found = orphan_scan(&image, 0, 0, 1024);
    assert!(found.is_empty(), "an in-use record is not a deleted file");
}

#[test]
fn every_recovery_records_its_source_filesystem_object() {
    let file = FilePlan::new("evidence.jpg", 512 * 1024, 4096);
    let image = ntfs_volume(2 * 1024 * 1024, 64 * NTFS_CLUSTER, &file);
    let mut src = Cursor::new(&image);
    let volume = Ntfs::open(&mut src, ByteOffset::new(0)).expect("valid");
    let found = volume.recover_deleted(&mut src);
    assert!(
        found[0].source_object.is_some(),
        "a finding must be traceable to the metadata object it came from"
    );
}

// regressions: corrupt geometry must not drive allocation

#[test]
fn an_absurd_exfat_cluster_size_is_rejected_before_any_allocation() {
    // One changed byte in the size of a cluster asks for 512 TiB.
    let boot = exfat_boot_sector(4 * 1024 * 1024, 64);
    let mut absurd = boot.clone();
    absurd[109] = 40;

    assert!(
        fat::Fat::from_boot_sector(&absurd, ByteOffset::new(0)).is_none(),
        "a cluster size beyond the format's maximum must fail the parse"
    );
}

#[test]
fn an_exfat_size_field_cannot_claim_more_than_the_volume() {
    let file = FilePlan::new("clip.png", 256 * FAT_CLUSTER, 4096);
    let image = exfat_volume(1024 * FAT_CLUSTER, &file);
    let volume = fat::Fat::from_boot_sector(&image[..SECTOR], ByteOffset::new(0))
        .expect("the boot sector must validate");

    // Overwrite the stream extension's size with the u64 maximum.
    let dir_at = 64 * SECTOR;
    let mut dir = image[dir_at..dir_at + FAT_CLUSTER].to_vec();
    dir[32 + 24..32 + 32].copy_from_slice(&u64::MAX.to_le_bytes());

    let found = volume.deleted_in_directory(&dir);
    assert_eq!(found.len(), 1);
    for extent in &found[0].extents {
        assert!(
            extent.end().is_some(),
            "an extent must never be unbounded: {extent:?}"
        );
        assert!(
            extent.end().expect("bounded").get() <= image.len() as u64,
            "an extent must never claim past the volume"
        );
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
    let mut broken = with_u32_le(&image, SECTOR + 84, 1 << 21);
    // Recompute the header CRC so only the size cap can reject it.
    let mut crc = crc32fast::Hasher::new();
    broken[SECTOR + 16..SECTOR + 20].fill(0);
    crc.update(&broken[SECTOR..SECTOR + 92]);
    let value = crc.finalize();
    broken[SECTOR + 16..SECTOR + 20].copy_from_slice(&value.to_le_bytes());
    // Wipe the backup header so no fallback can rescue it.
    let end = broken.len();
    broken[end - SECTOR..].fill(0);

    assert!(
        partitions(&broken).is_empty(),
        "an entry size beyond one sector must fail the parse"
    );
}

#[test]
fn fat32_recovers_a_deleted_file_from_inside_a_folder() {
    // The root of a person's volume holds folders, and the photographs are in
    // those.
    let file = FilePlan::new("childhood-birthday.jpg", 256 * FAT_CLUSTER, 5000);
    let image = argos_engine::fixture::volumes::fat32_volume_with_subdirectory(
        1024 * FAT_CLUSTER,
        "photos",
        &file,
    );

    let mut src = Cursor::new(&image);
    let volume =
        fat::Fat::open(&mut src, ByteOffset::new(0)).expect("the boot sector must validate");
    let found = volume.recover_deleted(&mut src);

    let recovered = found
        .iter()
        .find(|entry| entry.name.as_deref() == Some("childhood-birthday.jpg"))
        .expect("a deleted file one folder below the root must still be found");
    assert_eq!(recovered.size, file.content.len() as u64);
    assert_recovers_the_planted_bytes(&image, &file, &recovered.extents);
}

#[test]
fn a_fat_directory_chain_that_loops_terminates() {
    // A cluster that points back at itself ends the walk
    // (`A-UNTRUSTED-ONDISK`).
    let file = FilePlan::new("looped.jpg", 256 * FAT_CLUSTER, 4000);
    let mut image = argos_engine::fixture::volumes::fat32_volume_with_subdirectory(
        1024 * FAT_CLUSTER,
        "photos",
        &file,
    );
    // Point the root's allocation-table entry back at the root.
    let fat_at = 32 * 512;
    image[fat_at + 8..fat_at + 12].copy_from_slice(&2_u32.to_le_bytes());

    let mut src = Cursor::new(&image);
    let volume =
        fat::Fat::open(&mut src, ByteOffset::new(0)).expect("the boot sector must validate");

    let found = volume.recover_deleted(&mut src);
    assert!(
        found.iter().any(|entry| entry.name.is_some()),
        "the walk terminates and still reports what it legitimately read"
    );
}

#[test]
fn ntfs_recovers_a_file_whose_runs_outgrew_its_record() {
    // A run list that outgrows its record goes on in others, which an
    // `$ATTRIBUTE_LIST` names. Read from the first alone, the file comes back
    // cut short and looks recovered.
    let cluster = argos_engine::fixture::volumes::NTFS_CLUSTER;
    let file = argos_engine::fixture::volumes::FilePlan::fragmented(
        "scattered.jpg",
        &[(64 * cluster, cluster), (96 * cluster, 2 * cluster)],
    );
    let image = argos_engine::fixture::volumes::ntfs_volume_with_attribute_list(
        512 * cluster,
        4 * cluster,
        &file,
    );

    let mut src = Cursor::new(&image);
    let volume = Ntfs::open(&mut src, ByteOffset::new(0)).expect("the boot sector must validate");
    let found = volume.recover_deleted(&mut src);

    let recovered = found
        .iter()
        .find(|entry| entry.name.as_deref() == Some("scattered.jpg"))
        .expect("the deleted file must be recovered");
    assert_eq!(
        recovered.extents.len(),
        2,
        "both the base record's run and the extension record's must be \
         reported, got {:?}",
        recovered.extents
    );
    assert_recovers_the_planted_bytes(&image, &file, &recovered.extents);
}
