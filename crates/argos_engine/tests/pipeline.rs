//! End-to-end scans over synthetic media, judged by the bytes the sink
//! received.

use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};
use std::{iter, slice};

use argos_engine::carve::compose::compose;
use argos_engine::carve::graft::HeaderDonor;
use argos_engine::carve::raster::{MAX_DECODE_BYTES, decode_rgba};
use argos_engine::carve::{self, Scratch, Verdict};
use argos_engine::finding::{
    ByteOffset, ByteRange, Confidence, Finding, Format, LostFile, Spans, Stage,
};
use argos_engine::fixture::{Collected, Collector, Events, images, volumes, with_bytes};
use argos_engine::fs::{FsKind, Origin};
use argos_engine::store::{Balance, Ceiling, Coverage};
use argos_engine::triage::Standing;
use argos_engine::{
    Discard, Medium, ProgressSink, RunState, ScanConfig, ScanError, ScanEvent, ScanReport,
    ScanSession, Stages, Unit,
};

/// The smallest chunk a scan may use, so that a small medium still has many of
/// them.
const CHUNK: usize = argos_engine::MIN_CHUNK_BYTES;

fn views(image: &[u8], count: usize) -> Vec<Cursor<Vec<u8>>> {
    (0..count).map(|_| Cursor::new(image.to_vec())).collect()
}

/// What there is of the artifacts but for the pieces that nothing says the photograph of.
fn without_pieces(mut artifacts: Vec<Collected>) -> Vec<Collected> {
    artifacts.retain(|found| found.finding.confidence != Confidence::Grafted);
    artifacts
}

fn config(workers: usize) -> ScanConfig {
    ScanConfig::builder()
        .workers(NonZeroUsize::new(workers).expect("at least one worker"))
        .chunk_bytes(CHUNK)
        // The generated pictures are a few dozen pixels across.
        .min_long_side(0)
        .build()
        .expect("valid configuration")
}

/// Runs a full scan and returns what the sink collected alongside the report.
fn scan_with(image: &[u8], config: ScanConfig) -> (Vec<Collected>, ScanReport) {
    scan_through(views(image, config.workers().get()), image.len(), config)
}

/// The same through views of another kind, over a medium of `len` bytes.
fn scan_through<V: Read + Seek + Send>(
    views: Vec<V>,
    len: usize,
    config: ScanConfig,
) -> (Vec<Collected>, ScanReport) {
    let session = ScanSession::new(config);
    let medium = Medium::new(views, len as u64).expect("medium");
    let mut sink = Collector::new();
    let report = session.start(medium, &mut sink, &Discard).expect("scan");
    let coverage = &report.coverage;
    let balance = coverage.balance.as_ref().expect("a medium was swept");
    assert_eq!(sum(balance), coverage.bytes_swept, "each byte once");
    (sink.artifacts().to_vec(), report)
}

/// The bytes that `balance` has under some heading.
fn sum(balance: &Balance) -> u64 {
    let Balance {
        unreadable,
        recovered,
        in_use,
        blank,
        orphaned_jpeg,
        other,
    } = *balance;
    unreadable + recovered + in_use + blank + orphaned_jpeg + other
}

fn scan(image: &[u8]) -> (Vec<Collected>, ScanReport) {
    scan_with(image, config(4))
}

/// The names of `files`, in their order.
fn names_of(files: &[LostFile]) -> Vec<&str> {
    files.iter().map(|file| &*file.name).collect()
}

/// A disk with `count` different JPEGs and one PNG, far enough apart to cross
/// several chunk boundaries.
fn disk_with_images(count: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut disk = images::Disk::filled(CHUNK * 4);
    let mut planted = Vec::new();
    for index in 0..count {
        let image = images::Jpeg::new()
            .with_entropy_bytes(64 + index * 7)
            .build();
        disk = disk.with(CHUNK / 2 + index * CHUNK, &image);
        planted.push(image);
    }
    let png = images::png(9, 4);
    disk = disk.with(CHUNK * 3 + 1024, &png);
    planted.push(png);
    (disk.into_bytes(), planted)
}

#[test]
fn every_planted_image_comes_back_byte_identical() {
    let (image, planted) = disk_with_images(3);

    let (artifacts, report) = scan(&image);

    assert_eq!(artifacts.len(), planted.len(), "one artifact per image");
    for expected in &planted {
        assert!(
            artifacts.iter().any(|got| &got.bytes == expected),
            "a planted image did not come back byte-identical"
        );
    }
    assert_eq!(report.state, RunState::Finished);
    assert_eq!(report.unreadable, []);
    assert_eq!(report.artifacts, planted.len() as u64);
}

#[test]
fn the_default_configuration_brings_back_a_photograph() {
    let photograph = images::photo_jpeg(320, 240, 0xC0FF_EE00);
    let disk = images::Disk::filled(CHUNK * 2).with(4096, &photograph);
    let disk = disk.into_bytes();
    let medium = Medium::new(views(&disk, 1), disk.len() as u64).expect("medium");
    let mut sink = Collector::new();

    let session = ScanSession::new(ScanConfig::default());
    let report = session.start(medium, &mut sink, &Discard).expect("scan");

    assert_eq!((report.state, report.artifacts), (RunState::Finished, 1));
    assert_eq!(sink.artifacts()[0].bytes, photograph);
}

#[test]
fn a_carved_artifact_is_reported_at_the_carving_tier_with_its_extents() {
    let mut disk = images::Disk::filled(CHUNK * 2);
    let jpeg = images::Jpeg::new().build();
    let at = CHUNK + 4096;
    disk = disk.with(at, &jpeg);

    let (artifacts, _) = scan(&disk.into_bytes());

    let [artifact] = artifacts.as_slice() else {
        panic!("expected exactly one artifact, got {}", artifacts.len());
    };
    assert_eq!(artifact.finding.format, Format::Jpeg);
    assert_eq!(artifact.finding.stage, Stage::Carve);
    // Carving proves contiguity and nothing more: never a metadata tier.
    assert_eq!(artifact.finding.confidence, Confidence::ContiguousCarve);
    assert_eq!(artifact.finding.extents.len(), 1);
    assert_eq!(artifact.finding.extents[0].start.get(), at as u64);
    assert_eq!(artifact.finding.extents[0].len, jpeg.len() as u64);
    assert_eq!(artifact.bytes, jpeg);
}

#[test]
fn the_result_does_not_depend_on_how_many_workers_ran() {
    let (image, _) = disk_with_images(4);

    let (one, report_one) = scan_with(&image, config(1));
    let (many, report_many) = scan_with(&image, config(8));

    assert_eq!(one, many, "the manifest must not depend on worker count");
    assert_eq!(report_one.artifacts, report_many.artifacts);
    assert_eq!(
        report_one.rejected_candidates,
        report_many.rejected_candidates
    );
}

#[test]
fn the_search_finds_the_same_images_however_many_threads_ran_it() {
    // The headers of a region are searched by several threads, and one recovery
    // changes which bytes the next header may take. Broken images, because the
    // whole ones above say nothing about that.
    let block = argos_engine::carve::BLOCK_BYTES;
    let mut disk = images::Disk::noisy(96 * block, 0x51ED_2A11_0000_0001);
    for nth in 0..4_usize {
        let photo = images::photo_jpeg(320, 240, 0xC0FF_EE00 ^ nth as u64);
        let at = (8 + nth * 20) * block;
        disk = disk.with(at, &photo[..block]);
        // Two of the four have a rest to find.
        if nth % 2 == 1 {
            disk = disk.with(at + 6 * block, &photo[block..]);
        }
    }
    let image = disk.into_bytes();

    let (one, report_one) = scan_with(&image, config(1));
    let (many, report_many) = scan_with(&image, config(8));

    assert!(
        report_one.coverage.reassembled > 0,
        "the fixture must reassemble something for this to mean anything"
    );
    assert_eq!(
        one, many,
        "the same medium searched on more threads must yield the same artifacts"
    );
    assert_eq!(
        report_one.coverage.reassembled,
        report_many.coverage.reassembled
    );
    assert_eq!(
        report_one.coverage.reassembly_attempted,
        report_many.coverage.reassembly_attempted
    );
}

#[test]
fn two_runs_over_the_same_medium_produce_the_same_manifest() {
    let (image, _) = disk_with_images(3);

    let (first, _) = scan(&image);
    let (second, _) = scan(&image);

    assert_eq!(first, second);
}

#[test]
fn an_image_stored_twice_is_reported_once_with_the_earlier_extent() {
    let jpeg = images::Jpeg::new().build();
    let image = images::Disk::filled(CHUNK * 3)
        .with(4096, &jpeg)
        .with(CHUNK * 2, &jpeg)
        .into_bytes();

    let (artifacts, report) = scan(&image);

    let [artifact] = artifacts.as_slice() else {
        panic!("identical content must collapse to one artifact");
    };
    assert_eq!(artifact.finding.extents[0].start.get(), 4096);
    assert_eq!(report.coverage.duplicates, 1);
    assert_eq!(artifact.bytes, jpeg);
}

#[test]
fn of_several_copies_of_a_picture_the_one_with_a_name_is_kept() {
    let jpeg = images::Jpeg::new().build();
    let file = volumes::FilePlan::new("holiday.jpg", 4 * CHUNK, jpeg.len());
    let file = file.with_content(jpeg.clone());
    let disk = volumes::ntfs_volume(CHUNK * 8, &file);
    // All that is known of a file deleted from a card is where it began, which
    // is no more evidence than its bytes in a row are.
    let mut card = volumes::FatVolume::fat32(4 * 1024 * 1024, 4096);
    let photo = card.write(volumes::FatVolume::ROOT, "holiday.jpg", &jpeg);
    card.delete(&photo);
    let card = [vec![0; 16 * CHUNK], card.into_bytes()].concat();
    let on_card = 16 * CHUNK + photo.plan.parts[0].0;

    for (mut image, at, confidence) in [
        (disk, 4 * CHUNK, Confidence::FsMetadata),
        (card, on_card, Confidence::ContiguousCarve),
    ] {
        for copy in [2 * CHUNK, at + 2 * CHUNK] {
            image[copy..][..jpeg.len()].copy_from_slice(&jpeg);
        }

        let (artifacts, report) = scan(&image);

        let [artifact] = artifacts.as_slice() else {
            panic!("one picture, not {artifacts:?}");
        };
        assert_eq!(artifact.finding.name.as_deref(), Some("holiday.jpg"));
        assert_eq!(artifact.finding.confidence, confidence);
        assert_eq!(artifact.finding.start().get(), at as u64);
        assert_eq!(report.coverage.duplicates, 2);
        assert_eq!(report.lost_files, []);
    }
}

#[test]
fn of_several_copies_without_a_name_the_one_with_the_most_evidence_is_kept() {
    let block = argos_engine::carve::BLOCK_BYTES;
    let photo = images::photo_jpeg(320, 240, 0xC0FF_EE01);
    let image = images::Disk::noisy(96 * block, 0x51ED_2A11_0000_0002)
        .with(8 * block, &photo[..block])
        .with(14 * block, &photo[block..])
        .with(60 * block, &photo)
        .into_bytes();

    let (artifacts, report) = scan(&image);

    let [artifact] = artifacts.as_slice() else {
        panic!("one picture, not {artifacts:?}");
    };
    assert_eq!(report.coverage.reassembled, 1, "the pieces were joined too");
    assert_eq!(report.coverage.duplicates, 1);
    assert_eq!(artifact.finding.confidence, Confidence::ContiguousCarve);
    assert_eq!(artifact.finding.start().get(), 60 * block as u64);
}

#[test]
fn a_named_picture_far_behind_a_cache_is_no_entry_of_it() {
    // The one with a name is written first, wherever it lies.
    let picture = |seed: usize| images::photo_jpeg(64, 48, seed as u64);
    let own = picture(8);
    let file = volumes::FilePlan::new("holiday.jpg", 80 * CHUNK, own.len()).with_content(own);
    let mut image = volumes::ntfs_volume(96 * CHUNK, &file);
    for index in 0..8 {
        let entry = picture(index);
        image[2 * CHUNK + index * 4096..][..entry.len()].copy_from_slice(&entry);
    }

    let (artifacts, report) = scan(&image);

    let rows = artifacts.iter().zip(&report.annotations);
    let around: Vec<_> = rows
        .map(|(artifact, row)| (artifact.finding.name.is_some(), row.same_size_neighbours))
        .collect();
    let mut expected = vec![(false, Some(8)); 9];
    expected[0] = (true, None);
    assert_eq!(around, expected);
}

#[test]
fn a_deleted_file_recovered_from_ntfs_keeps_its_name_and_beats_carving() {
    let jpeg = images::Jpeg::new().build();
    let file =
        volumes::FilePlan::new("holiday.jpg", 128 * 1024, jpeg.len()).with_content(jpeg.clone());
    let mut volume = volumes::NtfsVolume::new(CHUNK * 6);
    let record = volume.store_content(volumes::NtfsRecord::deleted(&file.name), &file);
    let number = volume.add(record);
    let entry = volumes::usn_deletion(&file.name, number, volumes::NTFS_DELETED);
    let run = volume.write(20, &entry);
    let journal = volumes::NtfsRecord::live("$UsnJrnl");
    volume.add(journal.stream("$J", &[run], entry.len() as u64));

    let (artifacts, report) = scan(&volume.into_bytes());

    let recovered = artifacts
        .iter()
        .find(|artifact| artifact.finding.name.is_some())
        .expect("the deleted file must come back with its name");
    assert_eq!(recovered.finding.name.as_deref(), Some("holiday.jpg"));
    assert!(recovered.finding.timestamps.deleted.is_some());
    assert_eq!(report.coverage.journal_deletions, 1);
    assert_eq!(recovered.finding.stage, Stage::Filesystem);
    assert_eq!(recovered.finding.confidence, Confidence::FsMetadata);
    assert!(
        recovered.finding.source_object.is_some(),
        "a finding must be traceable back to the filesystem object it came from"
    );
    assert_eq!(recovered.bytes, jpeg);
    // The carver finds the same bytes; merging keeps the stronger evidence.
    assert_eq!(
        artifacts.len(),
        1,
        "one file recovered twice is still one artifact"
    );
}

#[test]
fn a_deleted_file_recovered_from_btrfs_keeps_its_name_and_beats_carving() {
    let jpeg = images::Jpeg::new().build();
    let file = volumes::FilePlan::new("holiday.jpg", volumes::BTRFS_DATA_AT, jpeg.len())
        .with_content(jpeg.clone());
    let image = volumes::btrfs_volume(CHUNK * 16, &file);

    let (artifacts, _) = scan(&image);

    let recovered = artifacts
        .iter()
        .find(|artifact| artifact.finding.name.is_some())
        .expect("the deleted file must come back with its name");
    assert_eq!(recovered.finding.name.as_deref(), Some("holiday.jpg"));
    assert_eq!(recovered.finding.stage, Stage::Filesystem);
    assert_eq!(recovered.finding.confidence, Confidence::FsMetadata);
    assert!(
        recovered.finding.source_object.is_some(),
        "a finding must be traceable back to the filesystem object it came from"
    );
    assert_eq!(recovered.bytes, jpeg);
    assert_eq!(
        artifacts.len(),
        1,
        "one file recovered twice is still one artifact"
    );
}

#[test]
fn a_truncated_png_is_recorded_as_a_break_and_never_written_as_a_header() {
    // A PNG is verified chunk by chunk, so one that lost its end has proven its
    // `IHDR` and no part of the picture. The break is recorded, and nothing is
    // written.
    //
    // Noise, because a gradient compresses to less than the smallest prefix.
    let (width, height) = (96_u32, 96_u32);
    let mut raw = Vec::new();
    let mut seed = 0x2E7F_1B93_u32;
    for _ in 0..height {
        // Filter byte, then a row of noise.
        raw.extend_from_slice(&[0]);
        for _ in 0..width * 3 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            raw.push((seed >> 24) as u8);
        }
    }
    let png = images::png_from_scanlines(width, height, &raw);
    assert!(
        png.len() > 2048,
        "the fixture must be big enough that half of it is a meaningful prefix"
    );
    let at = 8192;
    let image = images::Disk::filled(CHUNK * 3)
        .with(at, &png[..png.len() / 2])
        .into_bytes();

    let (artifacts, report) = scan(&image);

    assert_eq!(
        report.coverage.partial_prefixes, 0,
        "a PNG header is not a recovery: {report:?}"
    );
    assert!(
        artifacts.is_empty(),
        "nothing verified past the header, so nothing may be written"
    );

    // With what the frame declares, so that a later run can search it.
    let [point] = report.fragmentation.as_slice() else {
        panic!("the break must be recorded: {report:?}");
    };
    assert_eq!(point.start.get(), at as u64);
    assert_eq!(point.format, Format::Png);
    assert_eq!(
        point.declared_size,
        Some((width, height)),
        "and it must state the size it claims, so a floor can act on it"
    );
}

#[test]
fn a_volume_whose_first_sector_was_overwritten_is_still_found_by_its_copy() {
    // A later format wrote over the start of the volume. The boot sector is
    // gone, and its copy at the end and the `$MFT` are not. Taken for a start,
    // the copy points a volume's length past itself, and nobody would report
    // the file.
    let jpeg = images::Jpeg::new().build();
    let file =
        volumes::FilePlan::new("childhood.jpg", 128 * 1024, jpeg.len()).with_content(jpeg.clone());
    let volume = volumes::ntfs_volume(CHUNK * 6, &file);

    // Wipe the primary boot sector, leaving the copy at the last sector.
    let mut image = volume;
    let sector = volumes::SECTOR;
    image[..sector].fill(0);
    assert_ne!(
        image[image.len() - sector..],
        [0; 512],
        "the copy is the only anchor left, so it has to still be there"
    );

    let (artifacts, _) = scan(&image);

    let recovered = artifacts
        .iter()
        .find(|artifact| artifact.finding.name.is_some())
        .expect("the copy must lead back to the volume and its deleted file");
    assert_eq!(recovered.finding.name.as_deref(), Some("childhood.jpg"));
    assert_eq!(recovered.finding.stage, Stage::Filesystem);
    assert_eq!(recovered.finding.confidence, Confidence::FsMetadata);
    assert_eq!(recovered.bytes, jpeg);
}

#[test]
fn a_fragmented_deleted_file_is_reassembled_from_its_extents_in_order() {
    let jpeg = images::photo_jpeg(320, 240, 0x51ED_2A11_0000_0002);
    // Not in the order of the medium: joined by address, the bytes would
    // differ.
    let cluster = volumes::NTFS_CLUSTER;
    let file = volumes::FilePlan::fragmented(
        "split.jpg",
        &[
            (64 * cluster, cluster),
            (32 * cluster, jpeg.len() - cluster),
        ],
    )
    .with_content(jpeg.clone());
    let image = volumes::ntfs_volume(CHUNK * 8, &file);

    let (artifacts, report) = scan(&image);

    let [recovered] = artifacts.as_slice() else {
        panic!("expected one artifact, got {artifacts:?}");
    };
    assert!(recovered.finding.name.is_some());
    assert_eq!(
        recovered.finding.extents.len(),
        2,
        "both fragments are reported"
    );
    assert_eq!(
        recovered.bytes, jpeg,
        "the extents must concatenate to the planted bytes, in file order"
    );
    // Its header breaks off for the decoder, and nothing is left to search for.
    assert_eq!(report.fragmentation, []);
    assert_eq!(report.coverage.reassembly_attempted, 0);
    assert_eq!(report.rejected_candidates, 0);
}

/// No two pictures begin at one byte. Where a file system says how one goes on,
/// what lies behind its first piece is no second one, even if it decodes to an
/// end.
#[test]
fn a_picture_its_file_system_gave_back_is_not_carved_again_from_its_first_piece() {
    let photo = images::photo_jpeg(320, 240, 0x51ED_2A11_0000_0003);
    let cluster = volumes::NTFS_CLUSTER;
    let is_an_image = |bytes: &[u8]| {
        let (start, end) = (ByteOffset::new(0), bytes.len() as u64);
        let mut medium = Cursor::new(bytes);
        let verdict = carve::validate(Format::Jpeg, &mut medium, start, end, &mut Scratch::new());
        matches!(verdict, Ok(Verdict::Whole(length)) if length == end)
    };
    let another = (cluster + 1..photo.len())
        .map(|at| {
            let mut another = photo.clone();
            another[at] ^= 1;
            another
        })
        .find(|another| is_an_image(another))
        .expect("a bit that changes the picture and not where it ends");
    let file = volumes::FilePlan::fragmented(
        "split.jpg",
        &[
            (32 * cluster, cluster),
            (64 * cluster, photo.len() - cluster),
        ],
    )
    .with_content(photo.clone());
    let mut image = volumes::ntfs_volume(CHUNK * 8, &file);
    image[33 * cluster..][..photo.len() - cluster].copy_from_slice(&another[cluster..]);

    let (artifacts, report) = scan(&image);

    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].bytes, photo);
    assert_eq!(report.rejected_candidates, 0);
}

#[test]
fn photographs_deleted_from_a_card_come_back_whole_and_named() {
    let photos = [5, 6].map(|seed| images::photo_jpeg(320, 240, seed));
    let (len, cluster) = (40 * 1024 * 1024, 512);
    for (is_fat32, mut card) in [
        (false, volumes::FatVolume::fat16(len, 1024)),
        (true, volumes::FatVolume::fat32(len, cluster)),
        (false, volumes::FatVolume::exfat(len, cluster)),
    ] {
        let root = volumes::FatVolume::ROOT;
        // More than half a cluster number can tell apart, which is all that
        // Windows leaves in an entry of FAT32.
        card.write(root, "long.mov", &vec![0; 35 * 1024 * 1024]);
        let older = card.write(root, "older.jpg", &[0; 3000]);
        let first = card.write(root, "first.jpg", &photos[0]);
        card.delete(&older);
        let second = card.write(root, "second.jpg", &photos[1]);
        assert_eq!(second.plan.parts.len(), 2, "it lies around the first");
        card.delete(&first);
        card.delete(&second);
        let mut image = card.into_bytes();
        for file in [&older, &first, &second].into_iter().filter(|_| is_fat32) {
            let entry = *file.entries.last().expect("an entry");
            image[entry + 20..entry + 22].fill(0);
        }

        let (artifacts, report) = scan(&image);

        for (name, photo) in ["first.jpg", "second.jpg"].iter().zip(&photos) {
            let named = |found: &&Collected| found.finding.name.as_deref() == Some(*name);
            let found = artifacts.iter().find(named).expect(name);
            assert_eq!(&found.bytes, photo, "{name}");
        }
        assert_eq!(artifacts.len(), 2);
        // Their directory said enough, so nothing was left to search for, and
        // the older file is one whose content is gone.
        assert_eq!(report.coverage.reassembly_attempted, 0);
        assert_eq!(report.coverage.metadata_unconfirmed, 1);
    }
}

#[test]
fn a_photograph_from_a_deleted_folder_has_its_own_name() {
    let photo = images::photo_jpeg(640, 480, 5);
    let (len, cluster, root) = (4 * 1024 * 1024, 4096, volumes::FatVolume::ROOT);
    for mut card in [
        volumes::FatVolume::fat16(len, cluster),
        volumes::FatVolume::fat32(len, cluster),
        volumes::FatVolume::exfat(len, cluster),
    ] {
        let trip = card.folder(root, "trip", 1);
        // The photograph begins where this one was, whose entry a folder that
        // still exists has.
        let older = card.write(root, "older.jpg", &[0x11; 3000]);
        card.write(root, "still here.txt", &[0; 100]);
        card.delete(&older);
        let file = card.write(trip, "photo.jpg", &photo);
        assert_eq!(file.plan.parts.len(), 2);
        card.delete(&file);
        card.delete_folder(trip);

        let (artifacts, report) = scan(&card.into_bytes());

        assert_eq!(artifacts.len(), 1);
        let name = artifacts[0].finding.name.as_deref();
        assert_eq!(name, Some("photo.jpg"));
        assert_eq!(artifacts[0].bytes, photo);
        assert_eq!(report.coverage.metadata_unconfirmed, 1);
    }
}

#[test]
fn a_camera_file_from_before_a_format_is_told_by_its_last_image() {
    // Nothing in a folder of exFAT says that it is one of this volume. The size
    // of a file in it does when its images end exactly there.
    let photos = [5, 6].map(|seed| images::photo_jpeg(640, 480, seed));
    let previews = [(320, 7), (160, 8)].map(|(width, seed)| images::photo_jpeg(width, 120, seed));
    let listed = images::with_appended_images(&photos[0], &previews, 512);
    let trailed = [&*photos[1], &[7; 900]].concat();
    let (cluster, root) = (4096, volumes::FatVolume::ROOT);
    let mut card = volumes::FatVolume::exfat(4 * 1024 * 1024, cluster);
    for (name, content) in [("listed.jpg", &listed), ("trailed.jpg", &trailed)] {
        let folder = card.folder(root, name, 1);
        card.write(folder, name, content);
    }

    let (artifacts, _) = scan(&card.reformatted(cluster).into_bytes());

    let found: Vec<(Option<&str>, &[u8])> = artifacts
        .iter()
        .map(|found| (found.finding.name.as_deref(), &*found.bytes))
        .collect();
    assert_eq!(found, [(Some("listed.jpg"), &*listed), (None, &photos[1])]);
}

#[test]
fn a_deleted_file_whose_volume_is_gone_is_still_named_and_dated() {
    // A format left the record, and neither a boot sector nor the records that
    // say where the table was. The clusters cannot be placed, but the record
    // still says which file it was, how large and when.
    let jpeg = images::Jpeg::new().with_entropy_bytes(4096).build();
    let file = volumes::FilePlan::new("holiday.jpg", 128 * 1024, jpeg.len()).with_content(jpeg);
    let mut image = volumes::ntfs_volume(CHUNK * 6, &file);
    // With any one of the four the volume could still be placed.
    let cluster = volumes::NTFS_CLUSTER;
    let end = image.len();
    for gone in [0..volumes::SECTOR, 4 * cluster..5 * cluster] {
        image[gone].fill(0);
    }
    image[end - 2 * cluster..].fill(0);

    let (_, report) = scan(&image);

    assert!(
        report.coverage.unattributed_residue > 0,
        "the record sits in a region no volume covers"
    );
    let named = report
        .lost_files
        .iter()
        .find(|lost| lost.name == "holiday.jpg")
        .expect("a record no volume covers must still name its file");
    assert_eq!(named.size, file.content.len() as u64);
    assert!(
        !named.timestamps.is_empty(),
        "the record carries the times the file was made and last written"
    );
    assert_eq!(named.folder.as_deref(), Some("/"));
    assert_eq!(
        named.source_object,
        Some(volumes::NTFS_FIRST_FILE_AT as u64),
        "where the record lay is where the lost $MFT lay"
    );

    // Says how much there was to place, or a disk that was formatted again
    // would look like an empty one (`A-CONFIDENCE-HONEST`).
    let census = report.coverage.residue_census;
    assert!(
        census.seen >= census.valid && census.valid > 0,
        "the records the sweep found were read, not merely counted: {census:?}"
    );
    assert!(
        census.non_resident > 0,
        "the deleted record carries a run list, and the census must say so: {census:?}"
    );
    assert_eq!(
        census.runs.iter().sum::<u64>(),
        census.non_resident,
        "every record with a map falls in exactly one bucket"
    );
}

#[test]
fn a_metadata_claim_the_medium_contradicts_is_counted_rather_than_reported() {
    // A claim about clusters that hold something else by now is dropped, and
    // counted: "the bytes were overwritten" is not "nobody looked".
    let jpeg = images::Jpeg::new().with_entropy_bytes(4096).build();
    let file = volumes::FilePlan::new("gone.jpg", 128 * 1024, jpeg.len()).with_content(jpeg);
    let intact = volumes::ntfs_volume(CHUNK * 6, &file);

    // Control: with the clusters still holding the file, the claim confirms.
    let (_, before) = scan(&intact);
    assert_eq!(
        before.coverage.metadata_unconfirmed, 0,
        "a claim the medium confirms is not counted as contradicted"
    );

    // Only the clusters of the file change.
    let mut reused = intact;
    let at = file.offset();
    reused[at..at + file.content.len()].fill(0x5A);

    let (_, after) = scan(&reused);
    assert_eq!(after.coverage.metadata_unconfirmed, 1);
    // The records of a volume's own `$MFT` are not residue as well.
    assert_eq!(after.coverage.attributed_residue, 0);
    // It was there, and that is all there is to say of it.
    assert_eq!(names_of(&before.lost_files), [""; 0]);
    assert_eq!(names_of(&after.lost_files), ["gone.jpg"]);
}

/// A volume of each system with a folder `Photos` in its root and `files`, each of
/// which says whether it is in that folder. A card puts them where it has room.
fn volumes_with(files: &[(bool, volumes::FilePlan)]) -> Vec<(FsKind, Vec<u8>)> {
    const LEN: usize = 16 * CHUNK;
    const ROOT: u64 = 5;
    let mut ntfs = volumes::NtfsVolume::new(LEN);
    let photos = ntfs.add(volumes::NtfsRecord::live("Photos").as_folder());
    for (is_within, file) in files {
        let folder = if *is_within { photos } else { ROOT };
        let record = volumes::NtfsRecord::live(&file.name);
        let record = record.in_folder(volumes::ntfs_reference(folder, 1));
        let record = ntfs.store_content(record, file);
        ntfs.add(record);
    }

    let mut ext4 = volumes::Ext4Volume::new(LEN);
    let photos = ext4.folder(volumes::EXT4_ROOT, "Photos");
    for (is_within, file) in files {
        ext4.add(
            if *is_within {
                photos
            } else {
                volumes::EXT4_ROOT
            },
            file,
        );
    }

    let mut btrfs = volumes::BtrfsVolume::new(LEN);
    let photos = btrfs.folder("Photos");
    let mut held = vec![photos.clone()];
    for (is_within, file) in files {
        let mut file = btrfs.add(file);
        if *is_within {
            file.parent = photos.number;
        }
        held.push(file);
    }
    btrfs.write(volumes::BTRFS_FS_TREE, &[&held.iter().collect::<Vec<_>>()]);
    btrfs.commit();

    let mut apfs = volumes::ApfsContainer::new(LEN);
    let photos = apfs.folder("Photos");
    let mut held = vec![photos.clone()];
    for (is_within, file) in files {
        let mut file = apfs.add(file);
        if *is_within {
            file.parent = photos.number;
        }
        held.push(file);
    }
    apfs.write(volumes::APFS_VOLUME, &[&held.iter().collect::<Vec<_>>()]);
    apfs.commit();

    let mut all = vec![
        (FsKind::Ntfs, ntfs.into_bytes()),
        (FsKind::Ext4, ext4.into_bytes()),
        (FsKind::Btrfs, btrfs.into_bytes()),
        (FsKind::Apfs, apfs.into_bytes()),
    ];
    let short = (FsKind::Fat12, volumes::FatVolume::fat16(4 << 20, 4096));
    for (kind, mut card) in cards().into_iter().chain([short]) {
        let root = volumes::FatVolume::ROOT;
        let photos = card.folder(root, "Photos", 1);
        for (is_within, file) in files {
            let folder = if *is_within { photos } else { root };
            card.write(folder, &file.name, &file.content);
        }
        all.push((kind, card.into_bytes()));
    }
    all
}

/// A disk that gives nothing back would pass for one that had nothing.
#[test]
fn what_a_lost_volume_had_and_did_not_come_back_is_listed() {
    const AT: usize = 1 << 20;
    let picture = images::Jpeg::new().with_entropy_bytes(6000).build();
    // Each lies where every system here can have a file, and only the first of
    // them is what its name says.
    let file = |name, cluster: usize, len| {
        volumes::FilePlan::new(name, volumes::BTRFS_DATA_AT + cluster * 4096, len)
    };
    let kept = file("kept.jpg", 0, picture.len()).with_content(picture);
    let files = [
        (true, kept),
        (true, file("gone.CR2", 4, 9000)),
        (true, file("notes.txt", 8, 3000)),
        (false, file("party.avi", 12, 20_000)),
    ];
    for (kind, volume) in volumes_with(&files) {
        let image = images::Disk::zeroed(AT + volume.len()).with(AT, &volume);

        let (artifacts, report) = scan(&image.into_bytes());

        let found = report.volumes.iter();
        let found: Vec<_> = found.map(|volume| (volume.kind, volume.origin)).collect();
        assert_eq!(found, [(kind, Origin::Residual)]);
        let names = artifacts.iter().map(|one| one.finding.name.as_deref());
        assert_eq!(names.collect::<Vec<_>>(), [Some("kept.jpg")], "{kind:?}");
        let listed = report.lost_files.iter();
        let listed: Vec<_> = listed
            .map(|file| (file.folder.as_deref(), &*file.name, file.size))
            .collect();
        let expected = [
            (Some("/"), "party.avi", 20_000),
            (Some("/Photos"), "gone.CR2", 9000),
        ];
        assert_eq!(listed, expected, "{kind:?}");
        for file in &report.lost_files {
            assert!(file.timestamps.modified.is_some(), "{kind:?}");
            assert!(file.source_object.is_some(), "{kind:?}");
        }
    }
}

#[test]
fn what_came_back_is_not_called_lost() {
    let cluster = volumes::NTFS_CLUSTER;
    let picture = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
    let clusters = picture.len().div_ceil(cluster) as u64;
    let [mut half, blank] = [picture.clone(), vec![0x5A; picture.len()]];
    half[picture.len() / 2..].fill(0x5A);
    let deleted = |name, clusters, size: usize| {
        volumes::NtfsRecord::deleted(name).stream("", &[(40, clusters)], size as u64)
    };
    let whole = |name| deleted(name, clusters, picture.len());
    let photos = volumes::ntfs_reference(volumes::NTFS_FIRST_FILE, 1);
    let copy = || whole("copy.jpg").in_folder(photos);
    let folder = || volumes::NtfsRecord::live("Photos").as_folder();
    for (content, records, back, lost) in [
        (&picture, vec![whole("one.jpg")], &["one.jpg"][..], &[][..]),
        // Of several names for one picture the report keeps one.
        (
            &picture,
            vec![whole("one.jpg"), whole("other.jpg")],
            &["one.jpg"],
            &[],
        ),
        // Some of it is still there.
        (&half, vec![whole("one.jpg")], &["one.jpg"], &[]),
        // A camera gives the same names again and again.
        (
            &picture,
            vec![whole("one.jpg"), deleted("one.jpg", 1, 3000)],
            &["one.jpg"],
            &["one.jpg"],
        ),
        // What is there is longer, and so of a later file.
        (
            &picture,
            vec![deleted("small.jpg", 1, 3000)],
            &[""],
            &["small.jpg"],
        ),
        (&blank, vec![whole("one.jpg")], &[], &["one.jpg"]),
        // It never had any content.
        (&blank, vec![deleted("empty.jpg", 1, 0)], &[], &[]),
        // A photograph that somebody kept in two folders.
        (
            &blank,
            vec![folder(), whole("copy.jpg"), copy()],
            &[],
            &["copy.jpg"],
        ),
    ] {
        let mut volume = volumes::NtfsVolume::new(CHUNK * 8);
        volume.write(40, content);
        for record in &records {
            volume.add(record.clone());
        }

        let (artifacts, report) = scan(&volume.into_bytes());

        let names = artifacts.iter();
        let names: Vec<&str> = names
            .map(|one| one.finding.name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(names, back, "{records:?}");
        assert_eq!(names_of(&report.lost_files), lost, "{records:?}");
        // Of two folders the one that says more.
        let folders = report.lost_files.iter().map(|file| file.folder.as_deref());
        let expected = if records.len() == 3 { "/Photos" } else { "/" };
        assert!(folders.eq(lost.iter().map(|_| Some(expected))));
    }
}

/// Somebody put it back, or kept it in another place.
#[test]
fn a_picture_that_a_volume_of_today_has_is_not_called_lost() {
    let file = |name, cluster: usize, len| {
        volumes::FilePlan::new(name, volumes::BTRFS_DATA_AT + cluster * 4096, len)
    };
    let before = [
        (true, file("back.CR2", 0, 9000)),
        (true, file("gone.CR2", 4, 9000)),
    ];
    // A camera gives the same names again and again.
    let today = [
        (false, file("BACK.cr2", 0, 9000)),
        (true, file("gone.CR2", 4, 9001)),
    ];
    let (_, before) = volumes_with(&before).swap_remove(0);
    for (kind, today) in volumes_with(&today) {
        let (_, report) = scan(&[today, before.clone()].concat());

        let found = report.volumes.iter();
        let found: Vec<_> = found.map(|volume| (volume.kind, volume.origin)).collect();
        let expected = [(kind, Origin::Current), (FsKind::Ntfs, Origin::Residual)];
        assert_eq!(found, expected);
        let lost: Vec<_> = report.lost_files.iter().collect();
        let lost: Vec<_> = lost.iter().map(|file| (&*file.name, file.size)).collect();
        assert_eq!(lost, [("gone.CR2", 9000)], "{kind:?}");
    }
}

/// Its first folder is gone, and there it reads as a file that was deleted.
#[test]
fn a_picture_that_was_moved_is_not_called_lost() {
    let root = volumes::FatVolume::ROOT;
    for (kind, mut card) in cards() {
        let [before, now] = ["before", "now"].map(|name| card.folder(root, name, 1));
        let photo = card.write(before, "photo.jpg", &[1; 9000]);
        let film = card.write(before, "film.avi", &[2; 9000]);
        card.rename(&photo, now, "photo.jpg");
        card.delete(&film);
        card.delete_folder(before);

        let (_, report) = scan(&card.into_bytes());

        assert_eq!(names_of(&report.lost_files), ["film.avi"], "{kind:?}");
    }
}

/// Recorded and not written, it still came back.
#[test]
fn a_picture_under_the_size_floor_is_not_called_lost() {
    let picture = images::Jpeg::new().with_entropy_bytes(6000).build();
    let at = 40 * volumes::NTFS_CLUSTER;
    let file = volumes::FilePlan::new("small.jpg", at, picture.len()).with_content(picture);
    let config = ScanConfig::builder().chunk_bytes(CHUNK).min_long_side(9000);

    let image = volumes::ntfs_volume(CHUNK * 6, &file);
    let (_, report) = scan_with(&image, config.build().expect("a valid configuration"));

    assert_eq!(report.coverage.omitted_assets, 1);
    assert_eq!(report.lost_files, []);
}

/// An index keeps the name, the size and the times of a file, and not its place.
/// The image that it was comes back by its signature.
#[test]
fn a_picture_without_a_name_is_probably_the_file_of_its_size_and_date() {
    // The index says that all were written at 12:26:40 in UTC. Where the camera
    // was it was three hours earlier, and it took five seconds.
    let photo = |taken, seed| images::Camera::COMPACT.picture((320, 240), taken, seed);
    let photos = [
        ("beach.jpg", photo("2019:08:11 09:26:35", 1)),
        ("other day.jpg", photo("2019:08:10 09:31:35", 2)),
        ("undated.jpg", images::photo_jpeg(320, 240, 3)),
    ];
    let mut volume = volumes::NtfsVolume::new(CHUNK * 16);
    let entries = (900..).zip(&photos).map(|(record, (name, photo))| {
        let size = photo.len() as u64;
        (
            record,
            volumes::ntfs_file_name(name, volumes::NTFS_CREATED + 1, size),
        )
    });
    volume.write(
        20,
        &volumes::ntfs_index_buffer(&entries.collect::<Vec<_>>(), &[]),
    );
    for ((_, photo), cluster) in photos.iter().zip([40, 80, 120]) {
        volume.write(cluster, photo);
    }

    let (artifacts, report) = scan(&volume.into_bytes());

    for (name, photo) in &photos {
        let is_it = |artifact: &&Collected| artifact.bytes == *photo;
        let artifact = artifacts.iter().find(is_it).expect(name);
        // Nothing leads from the entry to these bytes, and none of it is taken
        // for what is known of them.
        assert_eq!(artifact.finding.name, None);
        assert!(artifact.finding.timestamps.is_empty());
        let file = artifact.probable_file.as_ref();
        let file = file.map(|file| (&*file.name, file.folder.as_deref(), file.size));
        let is_its = *name == "beach.jpg";
        let expected = is_its.then_some((*name, Some("/"), photo.len() as u64));
        assert_eq!(file, expected, "{name}");
    }
    let lost = names_of(&report.lost_files);
    assert_eq!(lost, ["other day.jpg", "undated.jpg"]);
}

/// The record of a file goes to the next one, and its clusters as well. The index
/// of its folder can still list it.
#[test]
fn a_picture_that_only_an_index_lists_is_listed_too() {
    // Later than those of the system.
    const MADE: u64 = volumes::NTFS_CREATED + 100;
    let own = volumes::NTFS_FIRST_FILE;
    let name = |name, made, size| volumes::ntfs_file_name(name, made, size);
    let then = || vec![(own, name("then.jpg", MADE, 9000))];
    // The same file as it was while it was written.
    let earlier = |size| {
        let mut earlier = name("then.jpg", MADE, size);
        earlier[16..24].copy_from_slice(&(MADE + 1).to_le_bytes());
        vec![(own, earlier)]
    };
    let folder = || {
        vec![
            (own, name("beach.jpg", MADE, 9000)),
            (own + 1, name("notes.txt", MADE + 1, 9000)),
            (own + 2, name("party.avi", MADE + 2, 9000)),
        ]
    };
    let live = |name, made| {
        let record = volumes::NtfsRecord::live(name).created_at(made);
        vec![record.stream("", &[(40, 1)], 4096)]
    };
    // The records of a volume, and its indexes with the numbers of what was taken
    // out of them. An entry that was the last lost its own number to that.
    for (records, indexes, lost) in [
        (
            vec![],
            vec![(folder(), None)],
            &["beach.jpg", "party.avi"][..],
        ),
        (
            vec![],
            vec![(folder(), Some(own + 2))],
            &["beach.jpg", "party.avi"],
        ),
        // One file, whether or not its older entry lost the number.
        (
            vec![],
            vec![(then(), None), (earlier(5000), None)],
            &["then.jpg"],
        ),
        (
            vec![],
            vec![(earlier(5000), Some(own)), (then(), None)],
            &["then.jpg"],
        ),
        (
            vec![],
            vec![(then(), Some(own)), (earlier(5000), Some(own))],
            &["then.jpg"],
        ),
        // It has another name today.
        (live("now.jpg", MADE), vec![(then(), None)], &[]),
        (live("now.jpg", MADE), vec![(then(), Some(own))], &[]),
        // And here another file has its record.
        (
            live("later.jpg", MADE + 9),
            vec![(then(), None)],
            &["then.jpg"],
        ),
    ] {
        let mut volume = volumes::NtfsVolume::new(CHUNK * 6);
        for record in &records {
            volume.add(record.clone());
        }
        for (cluster, (entries, removed)) in (20..).zip(&indexes) {
            let index = volumes::ntfs_index_buffer(entries, removed.as_slice());
            volume.write(cluster, &index);
        }

        let (artifacts, report) = scan(&volume.into_bytes());

        let case = format!("{records:?}, {} indexes", indexes.len());
        assert_eq!(artifacts.len(), 0, "{case}");
        assert_eq!(names_of(&report.lost_files), lost, "{case}");
        let cluster = volumes::NTFS_CLUSTER as u64;
        let place = 20 * cluster..22 * cluster;
        for file in &report.lost_files {
            assert_eq!((file.folder.as_deref(), file.size), (Some("/"), 9000));
            assert!(!file.timestamps.is_empty());
            // Where the entry lies is what it is known from.
            assert!(file.source_object.is_some_and(|at| place.contains(&at)));
        }
    }
}

/// Of a card on which nothing but one folder is left, nobody can say where its
/// clusters were.
#[test]
fn what_a_folder_without_a_card_lists_is_listed() {
    let root = volumes::FatVolume::ROOT;
    for (kind, mut card) in cards() {
        let camera = card.folder(root, "DCIM", 1);
        card.write(camera, "a photograph.jpg", &[1; 9000]);
        card.write(camera, "notes.txt", &[2; 100]);
        let film = card.write(camera, "party.avi", &[3; 5000]);
        card.delete(&film);
        // What is left of its first name reads as a file that was deleted.
        let draft = card.write(camera, "draft.jpg", &[4; 3000]);
        card.rename(&draft, camera, "final.jpg");
        let folder = CARD_AT + card.offset_of(camera);
        let begins = card.offset_of(root);
        let mut held = without_boot_sectors(kind, card);
        held[begins..begins + 4096].fill(0);

        let (artifacts, report) = scan(&disk_with_card(&held));

        assert_eq!((artifacts.len(), &*report.volumes), (0, &[][..]));
        let expected = ["a photograph.jpg", "final.jpg", "party.avi"];
        assert_eq!(names_of(&report.lost_files), expected, "{kind:?}");
        for file in &report.lost_files {
            assert_eq!(file.folder, None);
            assert_eq!(file.source_object, Some(folder as u64));
        }
    }
}

/// Somebody kept the image of a disk. What it has in it is there, and not lost but
/// for what had been deleted from it.
#[test]
fn what_a_file_of_today_has_in_it_is_not_called_lost() {
    let root = volumes::FatVolume::ROOT;
    let listed = volumes::ntfs_file_name("listed.jpg", volumes::NTFS_CREATED, 9000);
    let index = volumes::ntfs_index_buffer(&[(40, listed)], &[]);
    let record = volumes::NtfsRecord::live("recorded.jpg").stream("", &[(9, 1)], 3000);
    let record = record.into_bytes(41, volumes::NTFS_RECORD);
    for (_, mut card) in cards() {
        card.write(root, "kept.jpg", &[1; 9000]);
        let gone = card.write(root, "gone.jpg", &[2; 5000]);
        card.delete(&gone);
        let held = [&card.into_bytes()[..1 << 20], &index, &record].concat();
        let at = 400 * volumes::NTFS_CLUSTER;
        let copy = volumes::FilePlan::new("disk.img", at, held.len()).with_content(held);
        let all = ["gone.jpg", "kept.jpg", "listed.jpg", "recorded.jpg"];
        for (record, expected) in [
            (volumes::NtfsRecord::live(&copy.name), &all[..1]),
            (volumes::NtfsRecord::deleted(&copy.name), &all[..]),
        ] {
            let mut today = volumes::NtfsVolume::new(8 << 20);
            let record = today.store_content(record, &copy);
            today.add(record);

            let (artifacts, report) = scan(&today.into_bytes());

            assert_eq!((artifacts.len(), report.volumes.len()), (0, 2));
            let mut names = names_of(&report.lost_files);
            names.sort_unstable();
            assert_eq!(names, expected);
        }
    }
}

/// What a deleted file had goes to the next one that needs room. The picture
/// that is there then is not the deleted file's, and gets no name from it.
#[test]
fn a_deleted_file_is_not_given_what_another_has_now() {
    let picture = images::Jpeg::new().with_entropy_bytes(6000).build();
    let (cluster, block) = (volumes::NTFS_CLUSTER, volumes::EXT4_BLOCK);

    let now = volumes::FilePlan::new("now.jpg", 40 * cluster, picture.len());
    let now = now.with_content(picture.clone());
    let mut ntfs = volumes::NtfsVolume::new(CHUNK * 6);
    let record = ntfs.store_content(volumes::NtfsRecord::live("now.jpg"), &now);
    ntfs.add(record);
    let before = volumes::NtfsRecord::deleted("before.jpg");
    ntfs.add(before.stream("", &[(40, 4)], 4 * cluster as u64));

    let before = volumes::FilePlan::new("before.jpg", 64 * block, 16 * block);
    let mut ext4 = volumes::ext4_volume(CHUNK * 6, &before);
    ext4[64 * block..][..picture.len()].copy_from_slice(&picture);
    volumes::mark_ext4_blocks_used(&mut ext4, &[1..20, 64..72]);

    let place = volumes::BTRFS_DATA_AT;
    let before = volumes::FilePlan::new("before.jpg", place, 4 * volumes::BTRFS_SECTOR);
    let now = volumes::FilePlan::new("now.jpg", place, picture.len());
    let mut btrfs = volumes::BtrfsVolume::new(CHUNK * 16);
    let mut apfs = volumes::ApfsContainer::new(CHUNK * 16);
    for plan in [before, now.with_content(picture.clone())] {
        let file = btrfs.add(&plan);
        btrfs.write(volumes::BTRFS_FS_TREE, &[&[&file]]);
        btrfs.commit();
        let file = apfs.add(&plan);
        apfs.write(volumes::APFS_VOLUME, &[&[&file]]);
        apfs.commit();
    }

    for image in [
        ntfs.into_bytes(),
        ext4,
        btrfs.into_bytes(),
        apfs.into_bytes(),
    ] {
        let (artifacts, report) = scan(&image);

        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        assert_eq!(artifacts[0].bytes, picture);
        assert_eq!(artifacts[0].finding.name, None);
        assert_eq!(report.coverage.metadata_unconfirmed, 1);
    }
}

#[test]
fn of_the_files_that_had_one_place_the_last_to_write_there_has_what_it_holds() {
    let picture = images::Jpeg::new().with_entropy_bytes(6000).build();
    let cluster = volumes::NTFS_CLUSTER;
    let last = volumes::FilePlan::new("last.jpg", 40 * cluster, picture.len());
    let last = last.with_content(picture.clone());
    for is_listed_first in [true, false] {
        let mut volume = volumes::NtfsVolume::new(CHUNK * 6);
        let last = volume.store_content(volumes::NtfsRecord::deleted("last.jpg"), &last);
        let before = volumes::NtfsRecord::deleted("before.jpg");
        let before = before.stream("", &[(40, 4)], 4 * cluster as u64);
        let mut records = [last, before];
        if !is_listed_first {
            records.reverse();
        }
        for record in records {
            volume.add(record);
        }

        let (artifacts, report) = scan(&volume.into_bytes());

        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        assert_eq!(artifacts[0].finding.name.as_deref(), Some("last.jpg"));
        assert_eq!(artifacts[0].bytes, picture);
        assert_eq!(report.coverage.metadata_unconfirmed, 1);
    }
}

/// A file can have been given blocks and not have written to them yet. What the
/// deleted one left there is its own when the size agrees. When it does not,
/// the picture still begins in blocks that nobody else has.
#[test]
fn a_picture_in_blocks_that_were_only_given_away_is_still_whole() {
    let picture = images::Jpeg::new().with_entropy_bytes(6000).build();
    let block = volumes::EXT4_BLOCK;
    let mut appended = picture.clone();
    appended.resize(8 * block, 0x5A);
    // Its images end where the file does, as the picture alone would.
    let listed = images::with_appended_images(&picture, &[images::Jpeg::new().build()], block);
    for (content, kept) in [
        (&picture, &picture),
        (&appended, &picture),
        (&listed, &listed),
    ] {
        let file = volumes::FilePlan::new("photo.jpg", 64 * block, content.len());
        let file = file.with_content(content.clone());
        let mut image = volumes::ext4_volume(CHUNK * 6, &file);
        volumes::mark_ext4_blocks_used(&mut image, &[1..20, 66..72]);

        let (artifacts, _) = scan(&image);

        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        assert_eq!(artifacts[0].finding.name.as_deref(), Some("photo.jpg"));
        assert_eq!(artifacts[0].bytes, *kept);
    }
}

#[test]
fn a_deleted_file_ends_before_the_first_bytes_of_another() {
    let cluster = volumes::NTFS_CLUSTER;
    let picture = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
    let clusters = picture.len().div_ceil(cluster);
    // Some cameras append to their pictures.
    let mut appended = picture.clone();
    appended.resize((clusters + 3) * cluster, 0x5A);
    // That the last image is whole says nothing of what lies before it.
    let listed =
        images::with_appended_images(&picture, &[images::photo_jpeg(320, 240, 7)], cluster);
    // The first of these stops a decoder. The other decodes for a while.
    let others = [
        vec![0xFF; cluster],
        images::Disk::noisy(cluster, 7).into_bytes(),
    ];
    for (content, kept, confidence, others_found) in [
        (picture, 3, Confidence::PartialOrThumbnail, 0),
        (listed, 3, Confidence::PartialOrThumbnail, 1),
        // All of the picture is there.
        (appended, clusters + 1, Confidence::FsMetadata, 0),
    ] {
        for other in &others {
            let len = content.len();
            let file = volumes::FilePlan::new("photo.jpg", 40 * cluster, len);
            let file = file.with_content(content.clone());
            let other = volumes::FilePlan::new("other", (40 + kept) * cluster, cluster)
                .with_content(other.clone());
            let mut volume = volumes::NtfsVolume::new(CHUNK * 8);
            for (record, file) in [
                (volumes::NtfsRecord::deleted("photo.jpg"), &file),
                (volumes::NtfsRecord::live("other"), &other),
            ] {
                let record = volume.store_content(record, file);
                volume.add(record);
            }

            let (artifacts, _) = scan(&volume.into_bytes());

            let artifacts = without_pieces(artifacts);
            assert_eq!(artifacts.len(), 1 + others_found, "{artifacts:?}");
            assert_eq!(artifacts[0].finding.name.as_deref(), Some("photo.jpg"));
            assert_eq!(artifacts[0].finding.confidence, confidence);
            assert_eq!(artifacts[0].finding.declared_size, Some(len as u64));
            assert_eq!(artifacts[0].bytes, content[..kept * cluster]);
        }
    }
}

/// A format of another system writes over both boot sectors. What the table says
/// is then as good as before.
#[test]
fn a_volume_without_a_boot_sector_has_lost_its_files() {
    let cluster = volumes::NTFS_CLUSTER;
    let photo = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0006);
    let half = (photo.len() / 2).next_multiple_of(cluster);
    let parts = [(60 * cluster, half), (30 * cluster, photo.len() - half)];
    let file = volumes::FilePlan::fragmented("holiday.jpg", &parts).with_content(photo.clone());
    let mut volume = volumes::NtfsVolume::new(8 * CHUNK);
    let record = volume.store_content(volumes::NtfsRecord::live("holiday.jpg"), &file);
    volume.add(record);
    let mut image = volume.into_bytes();
    let end = image.len() - volumes::SECTOR;
    image[..volumes::SECTOR].fill(0);
    image[end..].fill(0);

    let (artifacts, report) = scan(&image);

    let whole = ByteRange::new(ByteOffset::new(0), image.len() as u64);
    let listed = report.volumes.iter();
    let listed: Vec<_> = listed.map(|volume| (volume.origin, volume.range)).collect();
    assert_eq!(listed, [(Origin::Residual, whole)]);
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].finding.name.as_deref(), Some("holiday.jpg"));
    assert_eq!(artifacts[0].bytes, photo);
    assert_eq!(report.lost_files, []);
}

/// A format puts its superblocks where those of the volume before were, and
/// blanks what follows them. The tree of devices is among the other trees, and
/// each block of these says which volume it is of.
#[test]
fn a_btrfs_volume_without_a_superblock_has_lost_its_files() {
    const AT: usize = 1 << 20;
    const LEN: usize = 32 * CHUNK;
    // The second copy of the trees begins here.
    const COPY_AT: usize = usize::midpoint(volumes::BTRFS_METADATA_AT, volumes::BTRFS_DATA_AT);
    let sector = volumes::BTRFS_SECTOR;
    let photo = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0009);
    let half = (photo.len() / 2).next_multiple_of(sector);
    let data = volumes::BTRFS_DATA_AT;
    let parts = [(data + 80 * sector, half), (data, photo.len() - half)];
    let file = volumes::FilePlan::fragmented("holiday.jpg", &parts).with_content(photo.clone());
    let volume = |identity, profile, files: &[&volumes::FilePlan]| {
        let volume = volumes::BtrfsVolume::with_profiles(LEN, profile, 0);
        let mut volume = volume.with_fsid([identity; 16]);
        let files: Vec<_> = files.iter().map(|file| volume.add(file)).collect();
        volume.write(volumes::BTRFS_FS_TREE, &[&files.iter().collect::<Vec<_>>()]);
        volume.commit();
        volume.into_bytes()
    };
    let before = volume(1, volumes::BTRFS_DUP, &[&file]);
    let mut formatted = before.clone();
    formatted[..COPY_AT].copy_from_slice(&volume(2, 0, &[])[..COPY_AT]);
    // By the first copy alone it could also begin before the partition does.
    let mut damaged = before.clone();
    damaged[..volumes::BTRFS_METADATA_AT].fill(0);
    damaged[COPY_AT..data].fill(0);
    // This one has a superblock, and is where no partition begins any more.
    let mut unmapped = before;
    unmapped[volumes::BTRFS_CHUNK_TREE_AT..volumes::BTRFS_METADATA_AT].fill(0);

    let sectors = |len: usize| u32::try_from(len / volumes::SECTOR).expect("a small disk");
    let whole = ByteRange::new(ByteOffset::new(AT as u64), LEN as u64);
    for (volume, partition_at, origins) in [
        (formatted, AT, &[Origin::Current, Origin::Residual][..]),
        (damaged, AT, &[Origin::Residual]),
        (unmapped, AT / 2, &[Origin::Residual]),
    ] {
        let image = images::Disk::zeroed(AT + LEN)
            .with(
                0,
                &volumes::mbr(&[(sectors(partition_at), sectors(LEN), 0x83)]),
            )
            .with(AT, &volume)
            .into_bytes();

        let (artifacts, report) = scan(&image);

        let listed = report.volumes.iter();
        let listed: Vec<_> = listed
            .map(|volume| (volume.kind, volume.origin, volume.range))
            .collect();
        let expected: Vec<_> = origins
            .iter()
            .map(|origin| (FsKind::Btrfs, *origin, whole))
            .collect();
        assert_eq!(listed, expected);
        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        assert_eq!(artifacts[0].finding.name.as_deref(), Some("holiday.jpg"));
        assert_eq!(artifacts[0].finding.confidence, Confidence::FsMetadata);
        assert_eq!(artifacts[0].bytes, photo);
        assert_eq!(report.lost_files, []);
    }
}

/// The range of a scan can have the copy of a boot sector or of a superblock,
/// and not the first one, which is what says that a volume is of today.
#[test]
fn a_scan_of_a_part_of_a_volume_calls_none_of_its_files_lost() {
    let picture = images::Jpeg::new().with_entropy_bytes(6000).build();
    let plan = |at| {
        let file = volumes::FilePlan::new("kept.jpg", at, picture.len());
        file.with_content(picture.clone())
    };
    let cluster = volumes::NTFS_CLUSTER;
    let mut ntfs = volumes::NtfsVolume::new(8 * CHUNK);
    let record = ntfs.store_content(volumes::NtfsRecord::live("kept.jpg"), &plan(80 * cluster));
    ntfs.add(record);
    let ntfs = ntfs.into_bytes();
    let group = volumes::EXT4_BLOCKS_PER_GROUP * volumes::EXT4_BLOCK;
    let mut ext4 = volumes::Ext4Volume::new(2 * group);
    ext4.add(volumes::EXT4_ROOT, &plan(group + group / 2));
    let ext4 = ext4.into_bytes();
    let mut btrfs = volumes::BtrfsVolume::new(32 * CHUNK);
    let kept = btrfs.add(&plan(volumes::BTRFS_DATA_AT));
    btrfs.write(volumes::BTRFS_FS_TREE, &[&[&kept]]);
    btrfs.commit();
    let btrfs = btrfs.into_bytes();

    for (image, range) in [
        // Without either boot sector, and with the second.
        (&ntfs, volumes::SECTOR..ntfs.len() - volumes::SECTOR),
        (&ntfs, 40 * cluster..ntfs.len()),
        (&ext4, group..ext4.len()),
        (&btrfs, volumes::BTRFS_METADATA_AT..btrfs.len()),
    ] {
        let [start, end] = [range.start, range.end].map(|at| ByteOffset::new(at as u64));
        let builder = ScanConfig::builder().chunk_bytes(CHUNK).min_long_side(0);
        let config = builder.range(start..end).build();
        let (artifacts, report) = scan_with(image, config.expect("valid configuration"));

        let origins = report.volumes.iter().map(|volume| volume.origin);
        assert_eq!(origins.collect::<Vec<_>>(), [Origin::Current]);
        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        assert_eq!(artifacts[0].bytes, picture);
        assert_eq!(artifacts[0].finding.name, None, "nobody lost it");
        assert_eq!(report.lost_files, []);
    }
}

/// By an old copy of a superblock everything lay where the volume of today has it.
/// Read as another volume, it would have lost the files of that one.
#[test]
fn what_is_left_of_a_format_of_the_same_size_is_no_volume_of_its_own() {
    let block = volumes::EXT4_BLOCK;
    let group = volumes::EXT4_BLOCKS_PER_GROUP * block;
    let picture = images::Jpeg::new().with_entropy_bytes(6000).build();
    let file = volumes::FilePlan::new("kept.jpg", 100 * block, picture.len());
    let mut volume = volumes::Ext4Volume::new(2 * group);
    volume.add(volumes::EXT4_ROOT, &file.with_content(picture.clone()));
    let copy = group + block;
    let mut image = with_bytes(
        &volume.into_bytes(),
        copy + 264,
        &1_230_076_800_u32.to_le_bytes(),
    );
    image[copy + 104..][..16].fill(7);

    let (artifacts, report) = scan(&image);

    let [volume] = &*report.volumes else {
        panic!("one volume, not {:?}", report.volumes)
    };
    let formatted = Duration::from_secs(volumes::EXT4_FORMATTED.into());
    assert_eq!(volume.formatted, Some(UNIX_EPOCH + formatted));
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].bytes, picture);
    assert_eq!(artifacts[0].finding.name, None, "nobody lost it");
    assert_eq!(report.lost_files, []);
}

/// Whatever system it was, a volume that another took the place of still says
/// what its files were called. What came later wrote over some of them.
#[test]
fn a_file_of_a_lost_volume_ends_before_what_others_have_there() {
    let cluster = volumes::NTFS_CLUSTER;
    let (before_at, kept) = (8 * CHUNK, 3);
    let photos = [4, 5].map(|seed| images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0000 + seed));
    let plan = |name, at: usize, content: &[u8]| {
        volumes::FilePlan::new(name, at * cluster, content.len()).with_content(content.to_vec())
    };
    let one_cluster = vec![0xFF; cluster];
    // One that it had in the end, and one that it had deleted, whose place it
    // had given to another in part.
    let mut before = volumes::NtfsVolume::new(7 * CHUNK);
    for (record, file) in [
        (
            volumes::NtfsRecord::live("had.jpg"),
            plan("", 40, &photos[0]),
        ),
        (
            volumes::NtfsRecord::deleted("gone.jpg"),
            plan("", 70, &photos[1]),
        ),
        (
            volumes::NtfsRecord::live("heir"),
            plan("", 70 + kept, &one_cluster),
        ),
    ] {
        let record = before.store_content(record, &file);
        before.add(record);
    }
    let mut today = volumes::NtfsVolume::new(16 * CHUNK);
    let at = before_at / cluster + 40 + kept;
    let record = today.store_content(
        volumes::NtfsRecord::live("today"),
        &plan("", at, &one_cluster),
    );
    today.add(record);
    let mut image = today.into_bytes();
    let of_today = image[at * cluster..][..cluster].to_vec();
    image[before_at..][..7 * CHUNK].copy_from_slice(&before.into_bytes());
    image[at * cluster..][..cluster].copy_from_slice(&of_today);

    let (artifacts, report) = scan(&image);

    let origins: Vec<_> = report.volumes.iter().map(|volume| volume.origin).collect();
    assert_eq!(origins, [Origin::Current, Origin::Residual]);
    let artifacts = without_pieces(artifacts);
    assert_eq!(artifacts.len(), 2, "{artifacts:?}");
    for (name, photo) in ["had.jpg", "gone.jpg"].into_iter().zip(&photos) {
        let named = |found: &&Collected| found.finding.name.as_deref() == Some(name);
        let found = artifacts.iter().find(named).expect(name);
        assert_eq!(found.bytes, photo[..kept * cluster], "{name}");
        let confidence = found.finding.confidence;
        assert_eq!(confidence, Confidence::PartialOrThumbnail, "{name}");
    }
}

/// A volume that was made smaller leaves copies of its first sectors behind its
/// new end, and those lead to the files that it still has.
#[test]
fn a_volume_that_has_another_size_now_has_lost_nothing() {
    let picture = images::Jpeg::new().with_entropy_bytes(6000).build();
    let (cluster, block) = (volumes::NTFS_CLUSTER, volumes::EXT4_BLOCK);
    let plan = |at| volumes::FilePlan::new("kept.jpg", at, picture.len());
    let plan = |at| plan(at).with_content(picture.clone());

    let mut volume = volumes::NtfsVolume::new(8 * CHUNK);
    let record = volume.store_content(volumes::NtfsRecord::live("kept.jpg"), &plan(40 * cluster));
    volume.add(record);
    let mut ntfs = volume.into_bytes();
    let counted = 16 * CHUNK - volumes::SECTOR;
    let mut boot = ntfs[..volumes::SECTOR].to_vec();
    boot[40..48].copy_from_slice(&((counted / volumes::SECTOR) as u64).to_le_bytes());
    ntfs.resize(counted, 0);
    ntfs.extend(boot);

    let group = volumes::EXT4_BLOCKS_PER_GROUP * block;
    let mut volume = volumes::Ext4Volume::new(2 * group);
    volume.add(volumes::EXT4_ROOT, &plan(100 * block));
    let mut ext4 = volume.into_bytes();
    for superblock in [block, group + block] {
        ext4[superblock + 104..][..16].fill(7);
    }
    // One group of sixteen inodes, and the block before it.
    let ext4 = with_bytes(&ext4, block, &16_u32.to_le_bytes());
    let blocks = u32::try_from(volumes::EXT4_BLOCKS_PER_GROUP + 1).expect("a small volume");
    let ext4 = with_bytes(&ext4, block + 4, &blocks.to_le_bytes());

    for (image, listed) in [(ntfs, 2), (ext4, 1)] {
        let (artifacts, report) = scan(&image);

        assert_eq!(report.volumes.len(), listed);
        assert_eq!(report.volumes[0].origin, Origin::Current);
        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        assert_eq!(artifacts[0].bytes, picture);
        assert_eq!(artifacts[0].finding.name, None, "nobody lost it");
        assert_eq!(report.lost_files, []);
        assert_eq!(report.coverage.metadata_unconfirmed, 0);
    }
}

/// Windows XP began the first partition at sector 63, and every system since
/// begins it at 2048. So the table of the volume that a disk had first lies in
/// the one of today as well, by which its records say something else.
#[test]
fn the_pictures_say_which_volume_an_orphaned_record_was_in() {
    let cluster = volumes::NTFS_CLUSTER;
    let (before_at, today_at) = (63 * volumes::SECTOR, 2048 * volumes::SECTOR);
    let photo = |seed: u64| images::photo_jpeg(320, 240, 0x51ED_2A11_0000_0000 + seed);
    let photos = [photo(1), photo(2), [&*photo(3), &[7; 900]].concat()];
    let layout = volumes::NtfsLayout {
        table: vec![(300, 8)],
        ..volumes::NtfsLayout::default()
    };
    let disk_with = |photos: &[&Vec<u8>]| {
        let mut before = volumes::NtfsVolume::with_layout(3 << 20, layout.clone());
        for (index, photo) in photos.iter().enumerate() {
            let name = format!("{index}.jpg");
            let at = (400 + 40 * index) * cluster;
            let file = volumes::FilePlan::new(&name, at, photo.len());
            let file = file.with_content((*photo).clone());
            let record = before.store_content(volumes::NtfsRecord::live(&name), &file);
            before.add(record);
        }
        let mut before = before.into_bytes();
        // The records that say where the table is are gone, and another file
        // has the first by now.
        let table = 300 * cluster;
        let other = table + 6 * volumes::NTFS_RECORD;
        before.copy_within(other..other + volumes::NTFS_RECORD, table);
        let mirror = before.len() - 2 * cluster;
        before[mirror..mirror + cluster].fill(0);
        let today = volumes::NtfsVolume::new(3 << 20).into_bytes();
        let sectors = u32::try_from(today.len() / volumes::SECTOR).expect("a small disk");
        // Nothing was written yet to most of the volume of today.
        let mut image = images::Disk::zeroed(today_at + today.len())
            .with(today_at, &today)
            .with(before_at, &before)
            .with(0, &volumes::mbr(&[(2048, sectors, 0x07)]))
            .into_bytes();
        for (new, old) in image[today_at..]
            .chunks_mut(cluster)
            .zip(today.chunks(cluster))
        {
            if old.iter().any(|byte| *byte != 0) {
                new.copy_from_slice(old);
            }
        }
        image
    };

    for (kept, others) in [
        // The last ends with something else, and so does not prove that it is
        // the one that its record is about. Those before it do that.
        (&photos[..], 0),
        // Alone, it is where the volume says that the record lies in.
        (&photos[2..], 0),
        // Of three only one is where that says, and it proves nothing.
        (&photos[2..], 2),
    ] {
        let missing = vec![0x5A; 5000];
        let mut contents: Vec<&Vec<u8>> = kept.iter().collect();
        contents.extend(iter::repeat_n(&missing, others));
        let (artifacts, report) = scan(&disk_with(&contents));

        let is_known = others == 0;
        assert_eq!(artifacts.len(), kept.len(), "{artifacts:?}");
        for (index, photo) in kept.iter().enumerate() {
            let is_it = |found: &&Collected| photo.starts_with(&found.bytes);
            let found = artifacts.iter().find(is_it).expect("the photograph");
            let name = format!("{index}.jpg");
            let expected = is_known.then_some(name.as_str());
            assert_eq!(found.finding.name.as_deref(), expected);
        }
        let unattributed = report.coverage.unattributed_residue;
        assert_eq!(unattributed, u64::from(!is_known));
        let lost = report.lost_files.len();
        assert_eq!(lost, if is_known { 0 } else { kept.len() + others });
    }
}

/// A disk on which an NTFS volume that began at sector 63 had `files`. Whatever
/// says where a volume begins is gone: both boot sectors, the records of the
/// files of the system, and their copies. The table went on far behind its first
/// piece, which has the records of four files.
fn without_a_beginning(files: &[volumes::FilePlan]) -> Vec<u8> {
    let cluster = volumes::NTFS_CLUSTER;
    let layout = volumes::NtfsLayout {
        table: vec![(300, 7), (1300, 4)],
        ..volumes::NtfsLayout::default()
    };
    let mut volume = volumes::NtfsVolume::with_layout(6 << 20, layout);
    for file in files {
        let record = volume.store_content(volumes::NtfsRecord::live(&file.name), file);
        volume.add(record);
    }
    let mut volume = volume.into_bytes();
    let end = volume.len();
    for gone in [
        0..cluster,
        300 * cluster..303 * cluster,
        end - 2 * cluster..end,
    ] {
        volume[gone].fill(0);
    }
    let start = 63 * volumes::SECTOR;
    let image = images::Disk::zeroed(8 << 20).with(start, &volume);
    image.into_bytes()
}

/// Picture `index` of those on a disk [`without_a_beginning`], which its volume
/// had in cluster `at`.
fn numbered(index: usize, at: usize) -> volumes::FilePlan {
    let photo = images::photo_jpeg(320, 240, 0x51ED_2A11_0000_0000 + index as u64);
    let at = at * volumes::NTFS_CLUSTER;
    let file = volumes::FilePlan::new(&format!("{index}.jpg"), at, photo.len());
    file.with_content(photo)
}

/// GRUB writes over sector 63, and the next system over the end of the volume
/// and some of its table. Then only the pictures say where it began.
#[test]
fn the_lengths_of_the_pictures_say_where_a_volume_began() {
    let cluster = volumes::NTFS_CLUSTER;
    // One lay in two pieces, the second of which comes first. And to one a
    // camera appended something: nothing in its piece of the table has the
    // length of a picture, and all of those that have it lie before that.
    let split = numbered(3, 0).content;
    let half = 2 * cluster;
    let parts = [(900 * cluster, half), (850 * cluster, split.len() - half)];
    let split = volumes::FilePlan::fragmented("3.jpg", &parts).with_content(split);
    let trailed = [&*numbered(4, 0).content, &[7; 900]].concat();
    let at = 950 * cluster;
    let trailed = volumes::FilePlan::new("4.jpg", at, trailed.len()).with_content(trailed);
    let whole = |index| numbered(index, 400 + 40 * index);
    let files = [whole(0), whole(1), whole(2), split, trailed];

    let (artifacts, report) = scan(&without_a_beginning(&files));

    assert_eq!(artifacts.len(), files.len(), "{artifacts:?}");
    for file in &files {
        let named = |found: &&Collected| found.finding.name.as_deref() == Some(&file.name);
        let found = artifacts.iter().find(named).expect(&file.name);
        assert_eq!(found.bytes, file.content, "{}", file.name);
        assert_eq!(found.finding.confidence, Confidence::FsMetadata);
        assert!(found.finding.timestamps.modified.is_some());
    }
    let volume = report.volumes[0];
    assert_eq!(report.volumes.len(), 1);
    assert_eq!(
        (volume.kind, volume.origin),
        (FsKind::Ntfs, Origin::Residual)
    );
    assert_eq!(volume.range.start.get(), 63 * volumes::SECTOR as u64);
    assert_eq!(volume.allocation_bytes, cluster as u64);
    assert_eq!(report.lost_files, []);
    // What the records say is not searched for.
    assert_eq!(report.fragmentation, []);
    assert_eq!(report.coverage.reassembly_attempted, 0);
    let Coverage {
        attributed_residue,
        unattributed_residue,
        ..
    } = report.coverage;
    assert_eq!((attributed_residue, unattributed_residue), (2, 0));
}

/// Linux took the names out of the records when it deleted the files. No table
/// has these any more, but the index of the folder says which record each of its
/// files had.
#[test]
fn an_index_names_the_records_that_no_table_has() {
    let files = [0, 1, 2].map(|index| volumes::FilePlan {
        name: String::new(),
        ..numbered(index, 400 + 40 * index)
    });
    let disk = without_a_beginning(&files);
    for (made, expected) in [
        (
            volumes::NTFS_CREATED,
            ["0.jpg", "1.jpg", "2.jpg"].map(|name| Some(("/", name))),
        ),
        // Of the files that had the records before.
        (volumes::NTFS_CREATED - 1, [None; 3]),
    ] {
        let entries = files.iter().enumerate().map(|(index, file)| {
            let size = file.content.len() as u64;
            let name = volumes::ntfs_file_name(&format!("{index}.jpg"), made, size);
            (volumes::NTFS_FIRST_FILE + index as u64, name)
        });
        let index = volumes::ntfs_index_buffer(&entries.collect::<Vec<_>>(), &[]);
        let image = images::Disk::zeroed(disk.len()).with(0, &disk);

        let (artifacts, report) = scan(&image.with(7 << 20, &index).into_bytes());

        let names = artifacts.iter().map(|found| {
            let Finding { folder, name, .. } = &found.finding;
            folder.as_deref().zip(name.as_deref())
        });
        assert_eq!(names.collect::<Vec<_>>(), expected);
        // Only what is a picture by its name says where a volume began.
        let is_known = expected[0].is_some();
        assert_eq!(report.volumes.len(), usize::from(is_known));
        let lost = if is_known {
            &[][..]
        } else {
            &["0.jpg", "1.jpg", "2.jpg"]
        };
        assert_eq!(names_of(&report.lost_files), lost);
    }
}

/// Every record here has the length of a picture that is there. What the
/// pictures say of the volume has to be the same, and something that can be.
#[test]
fn pictures_that_agree_on_no_beginning_name_nothing() {
    let cluster = volumes::NTFS_CLUSTER;
    let is_told = |moved: [usize; 3], pieces: usize| {
        let mut files = Vec::new();
        let mut held = Vec::new();
        for (index, moved) in moved.into_iter().enumerate() {
            let file = numbered(index, 400 + 40 * index);
            let (at, len) = file.parts[0];
            let first = len / pieces / cluster * cluster;
            let parts = [(at, first), (at + 20 * cluster, len - first)];
            let parts = if pieces == 1 { &file.parts } else { &parts[..] };
            files.push(volumes::FilePlan::fragmented(&file.name, parts));
            held.push((63 * volumes::SECTOR + at + moved, file.content));
        }
        let mut image = images::Disk::zeroed(8 << 20).with(0, &without_a_beginning(&files));
        for (at, photo) in held {
            image = image.with(at, &photo);
        }

        let (artifacts, report) = scan(&image.into_bytes());

        assert_eq!(artifacts.len(), 3, "{artifacts:?}");
        let named = artifacts
            .iter()
            .filter(|found| found.finding.name.is_some());
        let told = (named.count(), report.volumes.len(), report.lost_files.len());
        assert!([(3, 1, 0), (0, 0, 3)].contains(&told), "{told:?}");
        told == (3, 1, 0)
    };

    assert!(is_told([0; 3], 1));
    assert!(is_told([5 * cluster; 3], 1), "it began elsewhere");
    assert!(!is_told([0, 3 * cluster, 7 * cluster], 1));
    assert!(!is_told([700 * cluster; 3], 1), "it has its records in it");
    assert!(!is_told([100; 3], 1), "no volume begins within a sector");
    assert!(!is_told([0; 3], 2), "a file in pieces is not there in one");
}

/// Chance can make one picture as long as a file. And a table that was moved
/// leaves a second record of it.
#[test]
fn one_picture_does_not_say_where_a_volume_began() {
    for records in 1..=2 {
        let files = vec![numbered(0, 400); records];
        let (artifacts, report) = scan(&without_a_beginning(&files));

        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        assert_eq!(artifacts[0].finding.name, None);
        assert_eq!(report.volumes, []);
        assert_eq!(names_of(&report.lost_files), ["0.jpg"]);
    }
}

/// Every picture is there twice, and the second ones lie as far behind the first
/// as their records say of the files. So half of them agree on another volume,
/// which began that much later.
#[test]
fn a_folder_that_was_copied_shows_one_volume() {
    let file = |index: usize| volumes::FilePlan {
        name: format!("{index}.jpg"),
        ..numbered(index % 3, 400 + 40 * index)
    };
    let files: Vec<_> = (0..6).map(file).collect();

    let (artifacts, report) = scan(&without_a_beginning(&files));

    let began = report.volumes.iter().map(|volume| volume.range.start.get());
    assert_eq!(began.collect::<Vec<_>>(), [63 * volumes::SECTOR as u64]);
    // Of two copies the first is reported.
    let names = artifacts.iter().map(|found| found.finding.name.as_deref());
    let expected = ["0.jpg", "1.jpg", "2.jpg"].map(Some);
    assert_eq!(names.collect::<Vec<_>>(), expected);
    assert_eq!(report.lost_files, []);
}

/// The disk of `before`, formatted since and then used as `today` says.
fn with_today(before: Vec<u8>, today: volumes::NtfsVolume) -> Vec<u8> {
    let mut image = before;
    let written = today.into_bytes();
    let clusters = written.chunks(volumes::NTFS_CLUSTER);
    for (old, new) in image.chunks_mut(volumes::NTFS_CLUSTER).zip(clusters) {
        if new.iter().any(|byte| *byte != 0) {
            old.copy_from_slice(new);
        }
    }
    image
}

/// The copies that a disk has today lie as far from each other as the lost ones
/// did when all were copied at once.
#[test]
fn a_picture_that_is_in_use_shows_no_earlier_volume() {
    let mut today = volumes::NtfsVolume::new(8 << 20);
    let mut files = Vec::new();
    for index in 0..3 {
        let copy = numbered(index, 600 + 40 * index);
        // A copy is made when it is copied.
        let record = volumes::NtfsRecord::live(&copy.name).created_at(volumes::NTFS_WRITTEN);
        let record = today.store_content(record, &copy);
        today.add(record);
        let (at, len) = numbered(index, 400 + 40 * index).parts[0];
        files.push(volumes::FilePlan::new(&copy.name, at, len));
    }

    let (artifacts, report) = scan(&with_today(without_a_beginning(&files), today));

    let listed = report.volumes.iter().map(|volume| volume.origin);
    assert_eq!(listed.collect::<Vec<_>>(), [Origin::Current]);
    assert_eq!(artifacts.len(), 3, "{artifacts:?}");
    assert!(artifacts.iter().all(|found| found.finding.name.is_none()));
    // There is a copy of each.
    assert_eq!(report.lost_files, []);
}

/// What the volume of today has, and what it had until it was deleted, took the
/// place of what a camera had appended to a picture.
#[test]
fn a_file_of_a_volume_that_pictures_showed_ends_before_later_ones() {
    let cluster = volumes::NTFS_CLUSTER;
    let later = images::Jpeg::new().with_entropy_bytes(3000).build();
    let trailed = [numbered(3, 0).content, vec![7; 5 * cluster]].concat();
    let len = trailed.len();
    let trailed = volumes::FilePlan::new("3.jpg", 900 * cluster, len).with_content(trailed);
    let files: Vec<_> = (0..3)
        .map(|index| numbered(index, 400 + 40 * index))
        .chain([trailed.clone()])
        .collect();
    let before = without_a_beginning(&files);
    let trailed_at = 63 * volumes::SECTOR + 900 * cluster;
    let later_at = (trailed_at + len - 3 * cluster) / cluster;

    for record in [
        volumes::NtfsRecord::live("later.jpg"),
        volumes::NtfsRecord::deleted("later.jpg"),
    ] {
        let mut today = volumes::NtfsVolume::new(8 << 20);
        let file = volumes::FilePlan::new("later.jpg", later_at * cluster, later.len());
        let record = today.store_content(record, &file.with_content(later.clone()));
        today.add(record);

        let (artifacts, _) = scan(&with_today(before.clone(), today));

        let named = |found: &&Collected| found.finding.name.as_deref() == Some("3.jpg");
        let found = artifacts.iter().find(named).expect("the picture");
        let left = later_at * cluster - trailed_at;
        assert_eq!(found.bytes, trailed.content[..left]);
        assert_eq!(found.finding.confidence, Confidence::FsMetadata);
    }
}

/// An empty card of either family, with clusters of 4 KiB.
fn cards() -> [(FsKind, volumes::FatVolume); 2] {
    let (len, cluster) = (4 << 20, 4096);
    [
        (FsKind::Fat32, volumes::FatVolume::fat32(len, cluster)),
        (FsKind::ExFat, volumes::FatVolume::exfat(len, cluster)),
    ]
}

/// What a card holds that lost both of its boot sectors.
fn without_boot_sectors(kind: FsKind, card: volumes::FatVolume) -> Vec<u8> {
    let table = match kind {
        FsKind::Fat32 => volumes::FAT32_TABLE_AT,
        _ => volumes::EXFAT_TABLE_AT,
    };
    let mut held = card.into_bytes();
    held[..table].fill(0);
    held
}

/// Where a card lies on a disk of 8 MiB: at sector 63, as all did for long.
const CARD_AT: usize = 63 * volumes::SECTOR;

fn disk_with_card(held: &[u8]) -> Vec<u8> {
    let disk = images::Disk::zeroed(8 << 20).with(CARD_AT, held);
    disk.into_bytes()
}

/// A camera makes a folder in a folder, and nothing but these and the pictures
/// says where the volume was once both boot sectors are gone.
#[test]
fn the_folders_of_a_card_say_where_it_was() {
    let root = volumes::FatVolume::ROOT;
    for (kind, mut card) in cards() {
        // An allocation table shows where it begins by two clusters in a row that
        // lead to the next, so the picture around the folders has three first.
        let gap = card.write(root, "gap", &[1; 3 * 4096]);
        let above = card.folder(root, "DCIM", 1);
        let camera = card.folder(above, "100ARGOS", 1);
        card.delete(&gap);
        let files = [0, 1, 2, 3].map(|index| {
            let name = format!("a photograph {index}.jpg");
            card.write(camera, &name, &numbered(index, 0).content)
        });
        assert_eq!(files[0].plan.parts.len(), 2);
        let whole = card.clone().into_bytes();

        for held in [whole, without_boot_sectors(kind, card)] {
            let (artifacts, report) = scan(&disk_with_card(&held));

            assert_eq!(artifacts.len(), files.len(), "{artifacts:?}");
            for file in &files {
                let name = Some(file.plan.name.as_str());
                let named = |found: &&Collected| found.finding.name.as_deref() == name;
                let found = artifacts.iter().find(named).expect("the picture");
                assert_eq!(found.bytes, file.plan.content, "{kind:?}");
                assert_eq!(found.finding.confidence, Confidence::FsMetadata);
                assert!(found.finding.timestamps.modified.is_some());
            }
            // There is one volume, whichever way it was found.
            let [volume] = report.volumes[..] else {
                panic!("{:?}", report.volumes)
            };
            assert_eq!((volume.kind, volume.origin), (kind, Origin::Residual));
            assert_eq!(volume.allocation_bytes, 4096);
            assert_eq!(report.fragmentation, []);
            assert_eq!(report.coverage.reassembly_attempted, 0);
        }
    }
}

/// The folders of a volume say how it was laid out, whichever kind it is, and
/// one that is still there would be found twice, and as one that is gone.
#[test]
fn a_card_of_today_has_lost_only_what_was_deleted() {
    let (len, root) = (4 << 20, volumes::FatVolume::ROOT);
    let [fat32, exfat] = cards();
    for (kind, mut card) in [
        (FsKind::Fat12, volumes::FatVolume::fat16(len, 4096)),
        (FsKind::Fat16, volumes::FatVolume::fat16(len, 512)),
        fat32,
        exfat,
    ] {
        let above = card.folder(root, "DCIM", 1);
        let camera = card.folder(above, "100ARGOS", 1);
        let files = [0, 1, 2, 3].map(|index| {
            let name = format!("a photograph {index}.jpg");
            card.write(camera, &name, &numbered(index, 0).content)
        });
        card.delete(&files[3]);

        let (artifacts, report) = scan(&card.into_bytes());

        assert_eq!(artifacts.len(), files.len(), "{kind:?}");
        let names = artifacts
            .iter()
            .filter_map(|one| one.finding.name.as_deref());
        assert_eq!(names.collect::<Vec<_>>(), [&*files[3].plan.name]);
        let volumes = report.volumes.iter();
        let volumes: Vec<_> = volumes.map(|one| (one.kind, one.origin)).collect();
        assert_eq!(volumes, [(kind, Origin::Current)]);
        assert_eq!(report.lost_files, []);
    }
}

/// The boot sector of FAT16 has no copy. Without it, what its folders say makes
/// it one of FAT32, and only its bytes say where a file in pieces went on.
#[test]
fn a_fat16_card_that_is_gone_still_names_its_files() {
    let root = volumes::FatVolume::ROOT;
    let mut card = volumes::FatVolume::fat16(4 << 20, 512);
    let gap = card.write(root, "gap", &[1; 4096]);
    let above = card.folder(root, "DCIM", 1);
    let camera = card.folder(above, "100ARGOS", 1);
    card.delete(&gap);
    let files = [0, 1, 2, 3].map(|index| {
        let name = format!("a photograph {index}.jpg");
        card.write(camera, &name, &numbered(index, 0).content)
    });
    assert_eq!(files[0].plan.parts.len(), 2);
    let whole = card.into_bytes();
    let mut without = whole.clone();
    without[..volumes::SECTOR].fill(0);

    for (held, kind, tier) in [
        (whole, FsKind::Fat16, Confidence::FsMetadata),
        (without, FsKind::Fat32, Confidence::Reassembled),
    ] {
        let (artifacts, report) = scan(&disk_with_card(&held));

        assert_eq!(artifacts.len(), files.len(), "{kind:?}");
        for file in &files {
            let name = Some(&*file.plan.name);
            let named = |found: &&Collected| found.finding.name.as_deref() == name;
            let found = artifacts.iter().find(named).expect("the picture");
            assert_eq!(found.bytes, file.plan.content, "{kind:?}");
            if file.plan.parts.len() == 2 {
                assert_eq!(found.finding.confidence, tier, "{kind:?}");
            }
        }
        let volumes = report.volumes.iter();
        let volumes: Vec<_> = volumes.map(|one| (one.kind, one.origin)).collect();
        assert_eq!(volumes, [(kind, Origin::Residual)]);
    }
}

/// What is there once can be anything's. FAT32 has more to say than exFAT, in
/// which a folder does not state its own cluster, and less of what was deleted.
#[test]
fn one_folder_or_one_picture_does_not_say_where_a_card_was() {
    let root = volumes::FatVolume::ROOT;
    // How many folders and pictures there are, and whether the pictures were
    // deleted. Then whether they show a volume of FAT32, and one of exFAT.
    for (folders, pictures, is_deleted, shown) in [
        (1, 0, false, [false, false]),
        (2, 0, false, [true, false]),
        (1, 1, false, [true, false]),
        (1, 1, true, [false, false]),
        (1, 2, false, [true, true]),
        (1, 2, true, [false, true]),
    ] {
        for ((kind, mut card), is_shown) in cards().into_iter().zip(shown) {
            let within: Vec<_> = (0..folders)
                .map(|index| card.folder(root, &format!("folder {index}"), 1))
                .collect();
            let files: Vec<_> = (0..pictures)
                .map(|index| {
                    let photo = numbered(index, 0).content;
                    card.write(within[0], &format!("photo {index}.jpg"), &photo)
                })
                .collect();
            for file in files.iter().filter(|_| is_deleted) {
                card.delete(file);
            }
            let mut held = without_boot_sectors(kind, card.clone());
            held[card.offset_of(root)..][..4096].fill(0);

            let (artifacts, report) = scan(&disk_with_card(&held));

            let case = format!("{kind:?}, {folders} and {pictures}, deleted: {is_deleted}");
            assert_eq!(report.volumes.len(), usize::from(is_shown), "{case}");
            assert_eq!(artifacts.len(), pictures, "{case}");
            let named = artifacts.iter().filter(|one| one.finding.name.is_some());
            let expected = if is_shown { pictures } else { 0 };
            assert_eq!(named.count(), expected, "{case}");
            // The volume goes as far as its pictures at least.
            let mut held = artifacts.iter().flat_map(|one| &one.finding.extents);
            let is_in = |extent: &ByteRange| {
                let mut volumes = report.volumes.iter();
                volumes.all(|volume| volume.range.contains(*extent))
            };
            assert!(held.all(is_in), "{case}");
        }
    }
}

/// Somebody kept the image of a card.
#[test]
fn a_card_in_a_file_of_today_is_no_volume_that_is_gone() {
    let root = volumes::FatVolume::ROOT;
    for (kind, mut card) in cards() {
        let above = card.folder(root, "DCIM", 1);
        let camera = card.folder(above, "100ARGOS", 1);
        for index in 0..3 {
            let photo = numbered(index, 0).content;
            card.write(camera, &format!("photo {index}.jpg"), &photo);
        }
        let held = without_boot_sectors(kind, card);
        let held = &held[..1 << 20];
        let at = 400 * volumes::NTFS_CLUSTER;
        let copy = volumes::FilePlan::new("card.img", at, held.len()).with_content(held.to_vec());
        for is_deleted in [false, true] {
            let mut today = volumes::NtfsVolume::new(8 << 20);
            let record = if is_deleted {
                volumes::NtfsRecord::deleted(&copy.name)
            } else {
                volumes::NtfsRecord::live(&copy.name)
            };
            let record = today.store_content(record, &copy);
            today.add(record);

            let (artifacts, report) = scan(&today.into_bytes());

            assert_eq!(artifacts.len(), 3, "{kind:?}");
            let named = artifacts.iter().filter(|one| one.finding.name.is_some());
            let (shown, volumes) = if is_deleted { (3, 2) } else { (0, 1) };
            assert_eq!((named.count(), report.volumes.len()), (shown, volumes));
        }
    }
}

/// FAT32 does not say where a deleted file went on. It is taken to have the next
/// clusters that are free, and a file was in between of which nothing is left.
#[test]
fn a_picture_that_did_not_go_on_as_assumed_is_put_together() {
    let root = volumes::FatVolume::ROOT;
    let mut card = volumes::FatVolume::fat32(4 << 20, 4096);
    let gap = card.write(root, "GAP", &[1; 3 * 4096]);
    let between = card.write(root, "BETWEEN", &[2; 4 * 4096]);
    card.delete(&gap);
    let photo = card.write(root, "a photograph.jpg", &images::photo_jpeg(640, 480, 5));
    assert_eq!(photo.plan.parts.len(), 2);
    card.delete(&between);
    card.delete(&photo);
    let mut image = card.into_bytes();
    // Its entry was given out again.
    let [other, lost] = [&gap, &between].map(|file| file.entries[0]);
    image.copy_within(other..other + 32, lost);

    let (artifacts, _) = scan(&image);

    let [found] = &*artifacts else {
        panic!("{artifacts:?}")
    };
    assert!(
        found.bytes == photo.plan.content,
        "{found:?} of {:?}",
        photo.plan.parts
    );
    assert_eq!(found.finding.confidence, Confidence::Reassembled);
    assert_eq!(found.finding.name.as_deref(), Some("a photograph.jpg"));
}

/// Its volume says where the pieces lie, so nobody has to look for them, and none
/// of them is offered to another photograph.
#[test]
fn a_file_of_today_in_pieces_comes_back_from_what_its_volume_says() {
    let cluster = volumes::NTFS_CLUSTER;
    let photo = images::Camera::COMPACT.picture((320, 240), "2019:01:02 03:04:05", 0x51ED);
    let first = photo.len() / 2 / cluster * cluster;
    let runs = [(300 * cluster, first), (40 * cluster, photo.len() - first)];
    let file = volumes::FilePlan::fragmented("today.jpg", &runs).with_content(photo.clone());
    let mut volume = volumes::NtfsVolume::new(32 * CHUNK);
    let record = volume.store_content(volumes::NtfsRecord::live("today.jpg"), &file);
    volume.add(record);

    let (artifacts, report) = scan(&volume.into_bytes());

    let whole = artifacts.iter().filter(|one| one.finding.parent.is_none());
    let [found] = whole.collect::<Vec<_>>()[..] else {
        panic!("{artifacts:?}");
    };
    assert!(found.bytes == photo, "{found:?}");
    assert_eq!(found.finding.confidence, Confidence::FsMetadata);
    assert_eq!(found.finding.name.as_deref(), Some("today.jpg"));
    assert_eq!(report.coverage.reassembly_attempted, 0);
    assert_eq!(report.lost_files, []);
}

/// The manifest says where pieces can still lie, so that a later search does not
/// have to read all of the medium for them.
#[test]
fn what_is_left_of_photographs_is_recorded_whether_or_not_it_was_searched() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let photo = |seed| images::Camera::COMPACT.picture((640, 480), "2008:07:12 15:30:00", seed);
    let (torn, other) = (photo(1), photo(2));
    let half = torn.len() / 2 / BLOCK * BLOCK;
    let (header, rest, orphan) = (4 * BLOCK, 100 * BLOCK, 200 * BLOCK);
    let image = images::Disk::noisy(300 * BLOCK, 0x51ED_0AAD)
        .with(header, &torn[..half])
        .with(rest, &torn[half..])
        .with(orphan, &other[8 * BLOCK..])
        .into_bytes();
    let scan_for = |stages: Stages| {
        let builder = ScanConfig::builder().chunk_bytes(CHUNK).min_long_side(0);
        let (_, report) = scan_with(&image, builder.stages(stages).build().expect("valid"));
        let left = report.leftovers.expect("a medium was swept");
        left.into_iter().collect::<Spans>()
    };
    let has = |left: &Spans, at: usize| left.contains((at + BLOCK) as u64);

    let searched = scan_for(Stages::default());
    assert!(
        !has(&searched, header) && !has(&searched, rest),
        "it is whole"
    );
    assert!(has(&searched, orphan));
    let not_searched = scan_for(Stages {
        reassembly: false,
        ..Stages::default()
    });
    for at in [rest, orphan] {
        assert!(has(&not_searched, at), "{at}");
    }
}

/// Nothing says which of two places a photograph goes on at, so the record names
/// both. When one of them turns out to be somebody's, it is the other.
#[test]
fn a_photograph_that_may_go_on_at_two_places_says_so() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let torn = images::Camera::COMPACT.picture((1024, 768), "2008:07:12 15:30:00", 0x0432_1015);
    let half = torn.len() / 2 / BLOCK * BLOCK;
    let other = images::with_brightness_shift(&torn, half + 100..torn.len());
    let (header, one, two) = (4 * BLOCK, 100 * BLOCK, 200 * BLOCK);
    let disk = || {
        images::Disk::noisy(300 * BLOCK, 0x51ED_0AAE)
            .with(header, &torn[..half])
            .with(one, &torn[half..])
            .with(two, &other[half..])
    };
    let of_photograph = |artifacts: Vec<Collected>| {
        let mut found = artifacts.into_iter();
        let found = found.find(|artifact| artifact.finding.extents[0].start.get() == header as u64);
        found.expect("the photograph begins there")
    };

    let doubtful = of_photograph(scan(&disk().into_bytes()).0);
    assert_eq!(doubtful.finding.confidence, Confidence::PartialOrThumbnail);
    assert!(doubtful.bytes == torn[..half], "only its first piece");
    let mut places = doubtful.finding.possible_continuations.expect("two places");
    places.sort_unstable();
    assert_eq!(places, [one, two].map(|at| ByteOffset::new(at as u64)));

    // The other photograph is there as a whole, so its rest is no place to go on.
    let whole = disk().with(two - half, &other).into_bytes();
    let settled = of_photograph(scan(&whole).0);
    assert_eq!(settled.finding.confidence, Confidence::Reassembled);
    assert!(settled.bytes == torn, "all of it");
    assert_eq!(settled.finding.possible_continuations, None);
}

/// Windows moves the table to defragment it, and leaves the records where they
/// were.
#[test]
fn a_file_is_not_lost_when_a_former_copy_of_its_record_is_found() {
    let cluster = volumes::NTFS_CLUSTER;
    let picture = images::Jpeg::new().with_entropy_bytes(6000).build();
    let file = volumes::FilePlan::new("kept.jpg", 40 * cluster, picture.len());
    let file = file.with_content(picture.clone());
    let mut volume = volumes::NtfsVolume::new(8 * CHUNK);
    let record = volume.store_content(volumes::NtfsRecord::live("kept.jpg"), &file);
    let number = volume.add(record.clone());
    let copy = record.into_bytes(number, volumes::NTFS_RECORD);
    volume.write(80, &copy);

    let (artifacts, report) = scan(&volume.into_bytes());

    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].bytes, picture);
    assert_eq!(artifacts[0].finding.name, None);
    assert_eq!(report.lost_files, []);
    // Its volume is known, and there is nothing to say of it.
    let Coverage {
        attributed_residue,
        unattributed_residue,
        metadata_unconfirmed,
        ..
    } = report.coverage;
    assert_eq!((attributed_residue, unattributed_residue), (1, 0));
    assert_eq!(metadata_unconfirmed, 0);
}

/// What a scan finds of a deleted file that lies in two pieces.
fn scan_pieces(content: &[u8]) -> Vec<Collected> {
    let cluster = volumes::NTFS_CLUSTER;
    let first = 2 * cluster;
    let parts = [(60 * cluster, first), (40 * cluster, content.len() - first)];
    let file = volumes::FilePlan::fragmented("photo.jpg", &parts).with_content(content.to_vec());
    scan(&volumes::ntfs_volume(CHUNK * 8, &file)).0
}

#[test]
fn a_deleted_file_ends_before_the_picture_of_one_that_left_no_metadata() {
    let cluster = volumes::NTFS_CLUSTER;
    let photo = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
    // Its data goes on in what lies behind it until a code comes up that ends
    // it, and all of that is one chunk.
    let screenshot = images::photo_png(300, 200, 0x51ED_2A11_0000_0004, usize::MAX);
    let others = [
        images::photo_jpeg(320, 240, 0x51ED_2A11_0000_0005),
        images::noisy_png(64, 64, 9),
    ];
    for (picture, other) in [&photo, &screenshot]
        .into_iter()
        .flat_map(|picture| others.iter().map(move |other| (picture, other)))
    {
        let behind = picture.len().next_multiple_of(cluster) + cluster;
        // In the middle of the picture, and behind it.
        for at in [3 * cluster, behind] {
            let mut content = picture.clone();
            content.resize(at, 0x5A);
            content.extend(other);
            content.resize(content.len() + cluster, 0x5A);

            let artifacts = scan_pieces(&content);

            assert_eq!(artifacts.len(), 2, "{artifacts:?}");
            for artifact in artifacts {
                let is_named = artifact.finding.name.is_some();
                let expected = if is_named { &content[..at] } else { other };
                assert_eq!(artifact.bytes, expected);
            }
        }
    }
}

/// Cameras append pictures to their own and list them in the first, whose own
/// thumbnail can begin on a cluster as well.
#[test]
fn the_further_pictures_of_a_file_stay_in_it() {
    let cluster = volumes::NTFS_CLUSTER;
    let picture = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
    let preview = images::photo_jpeg(320, 240, 0x51ED_2A11_0000_0005);

    let mut described = images::Jpeg::new()
        .with_exif_thumbnail(&images::Jpeg::new().build())
        .with_entropy_bytes(2 * cluster)
        .build();
    let starts = described.windows(3).skip(2);
    let thumbnail = 2 + starts.take_while(|bytes| **bytes != described[..3]).count();
    // A comment moves the thumbnail to where a cluster begins.
    let comment = cluster - thumbnail - 2;
    let mut segment = vec![0xFF, 0xFE];
    segment.extend(u16::try_from(comment).expect("short").to_be_bytes());
    segment.resize(comment + 2, b' ');
    described.splice(2..2, segment);

    for mut content in [
        images::with_appended_images(&picture, &[&preview], cluster),
        [&*picture, &preview].concat(),
        described,
        // Shorter than a cluster.
        images::Jpeg::new().build(),
    ] {
        content.resize(content.len() + 2 * cluster, 0x5A);

        let artifacts = scan_pieces(&content);

        let mut found = artifacts
            .iter()
            .filter(|found| found.finding.parent.is_none());
        let whole = found.next().expect("the file");
        assert_eq!(whole.finding.name.as_deref(), Some("photo.jpg"));
        assert!(whole.bytes == content, "{artifacts:?}");
        assert!(found.next().is_none(), "{artifacts:?}");
    }
}

/// A file system that copies on write keeps once what a file and its changed
/// copy have in common.
#[test]
fn two_files_that_share_their_first_bytes_both_come_back() {
    let cluster = volumes::NTFS_CLUSTER;
    let mut rows = images::Disk::noisy(128 * 385, 9).into_bytes();
    for row in rows.chunks_mut(385) {
        row[0] = 0; // Not filtered.
    }
    let original = images::png_from_scanlines(128, 128, &rows);
    *rows.last_mut().expect("a row") ^= 1;
    let changed = images::png_from_scanlines(128, 128, &rows);
    assert_eq!(original[..cluster], changed[..cluster]);

    let mut volume = volumes::NtfsVolume::new(CHUNK * 8);
    let first = volume.write(40, &original[..cluster]);
    let files = [("original.png", original, 41), ("changed.png", changed, 80)];
    for (age, (name, content, rest)) in files.iter().enumerate() {
        let created = volumes::NTFS_CREATED + age as u64;
        let record = volumes::NtfsRecord::deleted(name).created_at(created);
        let rest = volume.write(*rest, &content[cluster..]);
        volume.add(record.stream("", &[first, rest], content.len() as u64));
    }

    let (artifacts, _) = scan(&volume.into_bytes());

    assert_eq!(artifacts.len(), 2, "{artifacts:?}");
    for (name, content, _) in files {
        let mut named = artifacts.iter();
        let found = named.find(|found| found.finding.name.as_deref() == Some(name));
        assert_eq!(found.expect("both have a name").bytes, content);
    }
}

/// A place is given to another file only after the one that had it is gone.
#[test]
fn of_two_files_with_one_beginning_the_later_has_the_picture() {
    let cluster = volumes::NTFS_CLUSTER;
    let mut content = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
    content.resize(content.len().next_multiple_of(cluster) + 4 * cluster, 0x5A);
    let clusters = (content.len() / cluster) as u64;
    let second = |time: u64, seconds: u64| time + seconds * 10_000_000;
    for (created, deleted) in [
        ([0, 1], None),
        ([0, 0], Some([0, 1])),
        // One moved here from another disk keeps the time it was made there.
        ([1, 0], Some([0, 1])),
    ] {
        let mut volume = volumes::NtfsVolume::new(CHUNK * 8);
        volume.write(40, &content);
        let mut journal = Vec::new();
        for (index, name) in ["before.jpg", "after.jpg"].into_iter().enumerate() {
            let created = second(volumes::NTFS_CREATED, created[index]);
            let clusters = clusters - index as u64;
            let record = volumes::NtfsRecord::deleted(name).created_at(created);
            let size = clusters * cluster as u64;
            let number = volume.add(record.stream("", &[(40, clusters)], size));
            if let Some(deleted) = deleted {
                let deleted = second(volumes::NTFS_DELETED, deleted[index]);
                journal.extend(volumes::usn_deletion(name, number, deleted));
            }
        }
        let run = volume.write(20, &journal);
        let entries = volumes::NtfsRecord::live("$UsnJrnl");
        volume.add(entries.stream("$J", &[run], journal.len() as u64));

        let (artifacts, report) = scan(&volume.into_bytes());

        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        assert_eq!(artifacts[0].finding.name.as_deref(), Some("after.jpg"));
        assert_eq!(artifacts[0].bytes, content[..content.len() - cluster]);
        assert_eq!(report.coverage.metadata_unconfirmed, 1);
    }
}

#[test]
fn a_picture_put_together_is_that_of_the_file_it_begins_with() {
    let picture = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0005);
    let cluster = volumes::NTFS_CLUSTER;
    let len = picture.len() as u64;
    // A picture that is longer than the file took its place.
    for (size, name) in [(len, Some("photo.jpg")), (len - 1, None)] {
        let mut volume = volumes::NtfsVolume::new(CHUNK * 8);
        let first = volume.write(40, &picture[..2 * cluster]);
        volume.write(42, &vec![0xFF; 18 * cluster]);
        volume.write(60, &picture[2 * cluster..]);
        // The record with the rest of its runs is gone.
        let record = volumes::NtfsRecord::deleted("photo.jpg");
        volume.add(record.stream("", &[first], size));

        let (artifacts, _) = scan(&volume.into_bytes());

        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        assert!(artifacts[0].bytes == picture, "other bytes");
        let finding = &artifacts[0].finding;
        assert_eq!(finding.confidence, Confidence::Reassembled);
        assert_eq!(finding.name.as_deref(), name);
        assert_eq!(finding.declared_size, name.map(|_| size));
    }
}

#[test]
fn a_file_from_the_filesystem_before_the_last_format_still_comes_back() {
    // Volumes formatted as NTFS, which writes over their beginning. Of the ext4
    // one, the superblock of the second group is left. All of those that the
    // APFS one had are gone.
    let jpeg = images::Jpeg::new().with_entropy_bytes(2048).build();
    let plan = |at| volumes::FilePlan::new("older.jpg", at, jpeg.len()).with_content(jpeg.clone());
    let block = volumes::EXT4_BLOCK;
    let ext4 = volumes::ext4_volume(
        (volumes::EXT4_BLOCKS_PER_GROUP + 256) * block,
        &plan(64 * block),
    );
    let at = volumes::APFS_DATA_AT;
    let apfs = volumes::apfs_container(2 * at, &plan(at));
    let first_object = 9 * volumes::APFS_BLOCK;
    for (kind, mut image, written) in [
        (FsKind::Ext4, ext4, 8 * 1024),
        (FsKind::Apfs, apfs, first_object),
    ] {
        let formatted = volumes::NtfsVolume::new(image.len()).into_bytes();
        image[..written].fill(0);
        image[..volumes::SECTOR].copy_from_slice(&formatted[..volumes::SECTOR]);

        let (artifacts, report) = scan(&image);

        let recovered = artifacts
            .iter()
            .find(|artifact| artifact.finding.confidence == Confidence::JournalResidue)
            .expect("the file from before the format");
        assert_eq!(recovered.finding.stage, Stage::Filesystem, "{kind:?}");
        assert!(recovered.finding.source_object.is_some(), "{kind:?}");
        assert_eq!(recovered.finding.name.as_deref(), Some("older.jpg"));
        assert_eq!(recovered.bytes, jpeg, "{kind:?}");
        let older: Vec<_> = report
            .volumes
            .iter()
            .filter(|volume| volume.kind == kind)
            .collect();
        let [older] = older.as_slice() else {
            panic!("one volume of {kind:?}, not {older:?}")
        };
        assert_eq!(older.origin, Origin::Residual, "{kind:?}");
        let whole = ByteRange::new(ByteOffset::new(0), image.len() as u64);
        assert_eq!(older.range, whole, "{kind:?}");
    }
}

#[test]
fn a_volume_is_listed_once_and_says_whether_it_is_current() {
    // The NTFS volume has a copy of its boot sector behind the sectors it
    // counts, and the partition table lists it. The others are what an earlier
    // table listed. The ext4 volume has a superblock in each of its two groups,
    // and the APFS container some more in its ring.
    let (first, sectors) = (128, 768);
    let ntfs_at = first as usize * volumes::SECTOR;
    let ext4_at = 1024 * 1024;
    let apfs_at = 11 * 1024 * 1024;
    let file = volumes::FilePlan::new("gone.jpg", 128 * 1024, 4096);
    let ntfs = volumes::ntfs_volume(sectors as usize * volumes::SECTOR, &file);
    let ext4_blocks = volumes::EXT4_BLOCKS_PER_GROUP + 256;
    let ext4 = volumes::ext4_volume(ext4_blocks * volumes::EXT4_BLOCK, &file);
    let content = volumes::FilePlan::new("kept.jpg", volumes::APFS_DATA_AT, 4096);
    let apfs = volumes::apfs_container(1024 * 1024, &content);
    let image = images::Disk::zeroed(13 * 1024 * 1024)
        .with(0, &volumes::mbr(&[(first, sectors, 0x07)]))
        .with(ntfs_at, &ntfs)
        .with(ext4_at, &ext4)
        .with(apfs_at, &apfs)
        .into_bytes();

    let (_, report) = scan(&image);

    let listed: Vec<_> = report
        .volumes
        .iter()
        .map(|volume| (volume.kind, volume.origin, volume.range))
        .collect();
    let covers = |at: usize, len: usize| ByteRange::new(ByteOffset::new(at as u64), len as u64);
    let counted = ntfs.len() - volumes::SECTOR;
    let expected = [
        (FsKind::Ntfs, Origin::Current, covers(ntfs_at, counted)),
        (FsKind::Ext4, Origin::Residual, covers(ext4_at, ext4.len())),
        (FsKind::Apfs, Origin::Residual, covers(apfs_at, apfs.len())),
    ];
    assert_eq!(listed, expected);
}

#[test]
fn metadata_pointing_at_bytes_that_are_not_an_image_yields_nothing() {
    // Without a signature at the start there is no image to claim, at any tier.
    let file = volumes::FilePlan::new("stale.jpg", 128 * 1024, 4096).with_content(vec![0x5A; 4096]);
    let image = volumes::ntfs_volume(CHUNK * 6, &file);

    let (artifacts, report) = scan(&image);

    assert!(
        artifacts.is_empty(),
        "stale metadata must not become a top-tier finding"
    );
    assert_eq!(report.state, RunState::Finished);
}

#[test]
fn a_corrupt_candidate_is_counted_and_never_reported() {
    let jpeg = images::Jpeg::new().build();
    let survivor = images::png(16, 16);
    let image = images::Disk::filled(CHUNK * 4)
        // Its picture is gone.
        .with(4096, &jpeg[..256])
        // The length of its first segment, then a byte its header's checksum
        // covers.
        .with(CHUNK, &with_bytes(&jpeg, 4, &[!jpeg[4]]))
        .with(
            2 * CHUNK,
            &with_bytes(&images::png(32, 32), 20, &[!images::png(32, 32)[20]]),
        )
        .with(3 * CHUNK, &survivor)
        .into_bytes();

    let (artifacts, report) = scan(&image);

    let bytes: Vec<_> = artifacts.iter().map(|artifact| &artifact.bytes).collect();
    assert_eq!(bytes, [&survivor], "what follows them is still found");
    assert_eq!(report.rejected_candidates, 3);
}

#[test]
fn an_image_is_found_wherever_its_signature_falls() {
    let len = CHUNK * 3;
    let restarts = images::Jpeg::new().with_restart_interval(4).build();
    // The bytes before it can look like the beginning of another one.
    let before: [&[u8]; 3] = [&[], &[0xFF, 0xD8], &[0xFF, 0xD8, 0xFF, 0xD8]];
    for picture in [images::png(16, 16), restarts] {
        // On no boundary at all, across the edge of a chunk, and at the very
        // end.
        for at in [1_003, CHUNK - 3, 2 * CHUNK - 1, len - picture.len()] {
            for before in before {
                let image = images::Disk::filled(len)
                    .with(at - before.len(), before)
                    .with(at, &picture);
                let (artifacts, _) = scan(&image.into_bytes());
                let [artifact] = artifacts.as_slice() else {
                    let count = artifacts.len();
                    panic!("{count} artifacts for the picture at {at} behind {before:?}");
                };
                assert_eq!(artifact.finding.extents[0].start.get(), at as u64);
                assert_eq!(artifact.bytes, picture);
            }
        }
    }
}

#[test]
fn a_medium_of_zeros_holds_nothing_to_find_or_to_reject() {
    let (artifacts, report) = scan(&vec![0; CHUNK * 2]);
    assert_eq!(artifacts, []);
    assert_eq!(report.rejected_candidates, 0);
}

/// Broken candidates for the test of the budget: enough that a stage that
/// spends its whole limit on each would run out.
const BROKEN_CANDIDATES: usize = 200;

const MIB: u64 = 1024 * 1024;

#[test]
fn a_photograph_whose_tail_is_gone_comes_back_as_the_part_that_decodes() {
    // A photograph overwritten in part cannot be completed, and its beginning
    // decodes. Beside it, an entry of a thumbnail cache cut in the same way,
    // which must give nothing: the smallest size holds for a part as for a
    // whole.
    let photo = images::photo_jpeg(1600, 1200, 0x9E11_0000_0000_0007);
    let cache = images::photo_jpeg(258, 258, 0x9E11_0000_0000_0009);
    let disk = images::Disk::noisy(3 * 1024 * 1024, 0x0FF1_CE00_0000_0001)
        .with(64 * 1024, &photo[..photo.len() * 6 / 10])
        .with(2 * 1024 * 1024, &cache[..cache.len() * 6 / 10])
        .into_bytes();

    let config = ScanConfig::builder()
        .workers(NonZeroUsize::new(2).expect("at least one worker"))
        .chunk_bytes(CHUNK)
        .min_long_side(argos_engine::DEFAULT_MIN_LONG_SIDE)
        .build()
        .expect("valid configuration");
    let (artifacts, report) = scan_with(&disk, config);

    let partials: Vec<_> = artifacts
        .iter()
        .filter(|artifact| artifact.finding.confidence == Confidence::PartialOrThumbnail)
        .collect();
    let [partial] = partials.as_slice() else {
        panic!("expected exactly the photograph's prefix, got {partials:?}");
    };
    assert_eq!(partial.finding.extents[0].start.get(), 64 * 1024);
    // The decoder may go a little into what follows before a code stops
    // matching. Those bytes are on the medium. All that the photograph did
    // cover has to come back, and nothing invented.
    let planted = photo.len() * 6 / 10;
    let overlap = partial.bytes.len().min(planted);
    assert_eq!(
        &partial.bytes[..overlap],
        &photo[..overlap],
        "the prefix must be the photograph's own bytes"
    );
    assert!(
        partial.bytes.len() >= planted * 9 / 10,
        "the decoder should reach nearly all of what survived: {} of {planted}",
        partial.bytes.len()
    );
    assert!(
        partial.bytes.len() <= planted + 64 * 1024,
        "and must not run far past it: {} of {planted}",
        partial.bytes.len()
    );
    assert_eq!(report.coverage.partial_prefixes, 1);
    assert_eq!(
        report.coverage.reassembly_skipped_small, 1,
        "the cache entry declares 258 pixels and is left to the floor"
    );
}

#[test]
fn a_fragmented_photograph_far_into_a_large_medium_is_reassembled() {
    // A header two hundred megabytes in, with its rest nearby and most blocks
    // far away. The medium is generated as it is read, so the distances are a
    // disk's.
    let photo = images::photo_jpeg(320, 240, 0xC0FF_EE00_0000_0001);
    let header = 200 * MIB;
    let starts = [header, header + 6 * MIB];
    let layout = images::fragmented_on_sparse_disk(260 * MIB, &photo, &starts, carve::BLOCK_BYTES);

    let workers = 4;
    let session = ScanSession::new(config(workers));
    let views: Vec<_> = (0..workers).map(|_| layout.disk.clone()).collect();
    let medium = Medium::new(views, layout.disk.len).expect("medium");
    let mut sink = Collector::new();
    let report = session.start(medium, &mut sink, &Discard).expect("scan");

    let recovered = sink
        .artifacts()
        .iter()
        .find(|artifact| artifact.finding.confidence == Confidence::Reassembled)
        .expect("the fragmented photograph must be reassembled");
    assert_eq!(
        recovered.bytes, photo,
        "a reassembly must be the planted bytes, not merely something that decoded"
    );
    assert_eq!(
        recovered.finding.extents.len(),
        2,
        "both fragments are reported: {:?}",
        recovered.finding.extents
    );
    assert_eq!(report.coverage.reassembled, 1);
}

#[test]
fn every_fragmentation_point_is_offered_to_reassembly() {
    // None has a rest to find, so each costs one failed attempt. A stage that
    // stops before the last has spent its budget on something else.
    //
    // Real photographs, so that the decoder has a scan to walk, and each
    // another one, so that none completes another.
    let stride = 16384;
    let mut disk = images::Disk::noisy(stride * (BROKEN_CANDIDATES + 2), 0x0BEE_F00D_0000_0001);
    for index in 0..BROKEN_CANDIDATES {
        let photo = images::photo_jpeg(160, 120, 0x51ED_0000_0000_0001 + index as u64);
        let truncated = photo[..photo.len() / 2].to_vec();
        disk = disk.with(stride * (index + 1), &truncated);
    }

    let (_, report) = scan(&disk.into_bytes());

    assert_eq!(
        report.coverage.reassembly_attempted, BROKEN_CANDIDATES as u64,
        "every fragmentation point the sweep found must reach the search"
    );
    assert_eq!(
        report.coverage.reassembled, 0,
        "no remainder was planted, so reassembling one would be inventing it"
    );
}

/// Notes whether a scan is in a stage, or past its beginning.
struct During {
    stage: Stage,
    now: Arc<AtomicBool>,
    /// Whether that goes on when the stage is over.
    goes_on: bool,
}

impl During {
    fn new(stage: Stage) -> Self {
        Self {
            stage,
            now: Arc::default(),
            goes_on: false,
        }
    }
}

impl ProgressSink for During {
    fn emit(&self, event: ScanEvent) {
        if let ScanEvent::StageStarted { stage, .. } = event {
            let is_past = self.goes_on && self.now.load(Ordering::Acquire);
            self.now
                .store(stage == self.stage || is_past, Ordering::Release);
        }
    }
}

/// A view that fails every read of some ranges, as a medium with bad sectors
/// does, while `fails` is set.
struct Damaged<V> {
    inner: V,
    bad: Vec<Range<u64>>,
    fails: Arc<AtomicBool>,
    /// How many reads have failed.
    failed: Arc<AtomicU64>,
}

impl<V> Damaged<V> {
    fn always(inner: V, bad: Range<usize>) -> Self {
        Self::when(Arc::new(AtomicBool::new(true)), inner, bad)
    }

    fn when(fails: Arc<AtomicBool>, inner: V, bad: Range<usize>) -> Self {
        let bad = iter::once(bad.start as u64..bad.end as u64).collect();
        let failed = Arc::default();
        Self {
            inner,
            bad,
            fails,
            failed,
        }
    }
}

impl<V: Read + Seek> Read for Damaged<V> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let at = self.inner.stream_position()?;
        let end = at.saturating_add(buf.len() as u64);
        let is_hit = self.bad.iter().any(|bad| at < bad.end && bad.start < end);
        if is_hit && self.fails.load(Ordering::Acquire) {
            self.failed.fetch_add(1, Ordering::Release);
            return Err(io::Error::other("medium reports bad sector"));
        }
        self.inner.read(buf)
    }
}

impl<V: Seek> Seek for Damaged<V> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Scans a medium that does not read at `bad`. What counts as damage are the
/// blocks that hold some of that, and no other.
fn scan_damaged(image: &[u8], bad: Range<usize>) -> (Vec<Collected>, ScanReport) {
    let config = ScanConfig::builder()
        .workers(NonZeroUsize::new(2).expect("at least one worker"))
        .chunk_bytes(image.len())
        .min_long_side(0)
        .build()
        .expect("valid configuration");
    let views = views(image, 2).into_iter();
    let views = views
        .map(|view| Damaged::always(view, bad.clone()))
        .collect();
    let (artifacts, report) = scan_through(views, image.len(), config);

    let first = bad.start - bad.start % carve::BLOCK_BYTES;
    let len = bad.end.next_multiple_of(carve::BLOCK_BYTES) - first;
    let damaged = ByteRange::new(ByteOffset::new(first as u64), len as u64);
    assert_eq!(report.unreadable, [damaged]);
    assert!(
        !report.is_complete(),
        "a damaged scan is not a complete one"
    );
    for artifact in &artifacts {
        let extents = &artifact.finding.extents;
        assert!(!extents.iter().any(|extent| extent.overlaps(damaged)));
    }
    (artifacts, report)
}

#[test]
fn an_unreadable_region_is_reported_and_never_recovered_from() {
    let jpeg = images::Jpeg::new().build();
    let readable_at = 4096;
    let damaged_at = CHUNK + 8192;
    let image = images::Disk::filled(CHUNK * 3)
        .with(readable_at, &jpeg)
        .with(damaged_at, &jpeg)
        .into_bytes();

    let (artifacts, _) = scan_damaged(&image, damaged_at..damaged_at + jpeg.len());

    // The intact copy is still recovered; nothing is reported from the damage.
    assert_eq!(artifacts.len(), 1);
    assert_eq!(
        artifacts[0].finding.extents[0].start.get(),
        readable_at as u64
    );
}

/// The clusters beside a bad sector are as good as any others, also between two of
/// them, and a dead stretch that is wider than a chunk is one. Each read that fails
/// can take a disk seconds.
#[test]
fn damage_is_told_of_once_and_with_nothing_around_it_that_reads() {
    const BLOCK: u64 = carve::BLOCK_BYTES as u64;
    const SPAN: u64 = 64 * 1024;
    let mut noise = images::Noise::new(0x5EED_0BAD_5EC7_000B);
    let len = 24 * CHUNK;
    for round in 0..120 {
        let chunk = CHUNK << noise.below(4);
        // Anywhere on the medium, or a few blocks from each other.
        let within = [len / 512, 1 + noise.below(600)][noise.below(2)];
        let from = noise.below(len / 512 - within + 1);
        let bad: Vec<Range<u64>> = (0..=noise.below(5))
            .map(|_| {
                let sectors = [1, 1, 1 + noise.below(200), 1 + noise.below(900)];
                let sectors = sectors[noise.below(4)];
                let first = (from + noise.below(within)).min(len / 512 - sectors);
                first as u64 * 512..(first + sectors) as u64 * 512
            })
            .collect();
        let view = Damaged {
            bad: bad.clone(),
            ..Damaged::always(Cursor::new(vec![0; len]), 0..1)
        };
        let failed = Arc::clone(&view.failed);
        let stages = Stages {
            filesystem: false,
            reassembly: false,
            ..Stages::default()
        };
        let config = ScanConfig::builder().workers(NonZeroUsize::MIN);
        let config = config
            .stages(stages)
            .chunk_bytes(chunk)
            .build()
            .expect("valid configuration");
        let medium = Medium::new(vec![view], len as u64).expect("medium");
        let events = Events::new();
        let report = ScanSession::new(config).start(medium, &mut Collector::new(), &events);
        let report = report.expect("scan");

        let case = format!("round {round}: {bad:?} in chunks of {chunk}");
        let told = events.seen().into_iter().filter_map(|event| match event {
            ScanEvent::RegionUnreadable { range } => Some(range),
            _ => None,
        });
        assert_eq!(told.collect::<Vec<_>>(), report.unreadable, "{case}");
        let ranges = report.unreadable.iter().map(|&range| range.into());
        let ranges: Vec<Range<u64>> = ranges.collect();
        assert!(
            ranges.windows(2).all(|two| two[0].end < two[1].start),
            "{case}"
        );
        let holds = |range: &Range<u64>| {
            let hit = |bad: &Range<u64>| bad.start < range.end && range.start < bad.end;
            bad.iter().any(hit)
        };
        for range in &ranges {
            assert!(
                holds(&(range.start..range.start + BLOCK)),
                "{case}: {range:?}"
            );
            assert!(holds(&(range.end - BLOCK..range.end)), "{case}: {range:?}");
            // What reads in it is shorter than what lies in front of that.
            let mut readable = 0;
            for block in (range.start..range.end).step_by(carve::BLOCK_BYTES) {
                readable += BLOCK;
                if holds(&(block..block + BLOCK)) {
                    readable = 0;
                }
                let before = block + BLOCK - readable - range.start;
                assert!(readable < before, "{case}: {readable} bytes at {block}");
            }
        }
        let damaged: Spans = report.unreadable.iter().copied().collect();
        for sector in bad.iter().flat_map(|run| run.clone().step_by(512)) {
            assert!(damaged.contains(sector), "{case}: sector at {sector}");
        }
        // At the most one for each span of a range, and in each chunk one for that, two for
        // the ends of the range, and one more for each time that it is twice as long.
        let most = ranges.iter().map(|range| {
            let length = range.end - range.start;
            let doubled = u64::from((length / BLOCK).ilog2());
            length / SPAN + 2 + (length / chunk as u64 + 2) * (3 + doubled)
        });
        let (most, failed): (u64, _) = (most.sum(), failed.load(Ordering::Acquire));
        assert!(failed <= most, "{case}: {failed} reads failed of {most}");
    }
}

/// A medium with some of each thing that a balance tells apart. The numbers are
/// those of the layout, and no picture ends or begins a block of another kind.
#[test]
fn the_balance_says_what_every_byte_of_the_medium_is() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let photo = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0070);
    let other = images::photo_jpeg(1024, 768, 0x51ED_2A11_0000_0071);
    // What follows the picture in its last block, which no JPEG has.
    let rest = [0xFF, 0x01].repeat((photo.len().next_multiple_of(BLOCK) - photo.len()) / 2);
    let blocks = photo.len().div_ceil(BLOCK);
    assert!(blocks < CHUNK / BLOCK, "the photograph fits a chunk");

    // One chunk of table, two of the volume of today, and then one of each.
    let volume_at = CHUNK;
    let kept = volumes::FilePlan::new("kept.txt", 20 * BLOCK, 3 * BLOCK);
    let mut volume = volumes::NtfsVolume::new(2 * CHUNK);
    let record = volume.store_content(volumes::NtfsRecord::live("kept.txt"), &kept);
    volume.add(record);
    let sectors = |bytes: usize| u32::try_from(bytes / volumes::SECTOR).expect("a small disk");
    let table = volumes::mbr(&[(sectors(volume_at), sectors(2 * CHUNK), 0x07)]);
    let (damaged, photo_at, copy_at) = (3 * CHUNK, 4 * CHUNK, 5 * CHUNK);
    let (erased, orphaned, noise) = (6 * CHUNK, 7 * CHUNK, 8 * CHUNK);
    let image = images::Disk::noisy(9 * CHUNK, 0x51ED_2A11_0000_0072)
        .with(0, &vec![0; CHUNK])
        .with(0, &table)
        .with(volume_at, &volume.into_bytes())
        .with(damaged, &photo)
        .with(photo_at, &photo)
        .with(photo_at + photo.len(), &rest)
        .with(copy_at, &photo)
        .with(copy_at + photo.len(), &rest)
        .with(erased, &vec![0xFF; CHUNK])
        .with(orphaned, &other[4 * BLOCK..][..5 * BLOCK])
        .into_bytes();

    let (artifacts, report) = scan_damaged(&image, damaged..damaged + CHUNK);

    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    let block = BLOCK as u64;
    // The records of five files, the copy of the first ones, a bit for each of
    // the 32 clusters, and the file.
    let in_use = 5 * volumes::NTFS_RECORD as u64 + block + 32 / 8 + 3 * block;
    // The partition table is not blank, and of the volume neither are the two
    // boot sectors, the list of clusters, the copy of the first records, the
    // file and four clusters with records.
    let blank = (16 - 1) + (32 - 2 - 1 - 1 - 3 - 4) + 16;
    let expected = Balance {
        unreadable: CHUNK as u64,
        recovered: 2 * photo.len() as u64,
        in_use,
        blank: blank * block,
        orphaned_jpeg: 5 * block,
        other: 0,
    };
    let other = (9 * CHUNK) as u64 - sum(&expected);
    let expected = Balance { other, ..expected };
    assert_eq!(report.coverage.balance, Some(expected));

    // Asked for less of it, a scan answers for less.
    let range = ByteOffset::new(orphaned as u64 + 2 * block)..ByteOffset::new(noise as u64);
    let builder = ScanConfig::builder().chunk_bytes(CHUNK).min_long_side(0);
    let config = builder.range(range).build().expect("valid configuration");
    let (_, report) = scan_with(&image, config);
    let expected = Balance {
        orphaned_jpeg: 3 * block,
        other: (noise - orphaned) as u64 - 5 * block,
        ..Balance::default()
    };
    assert_eq!(report.coverage.balance, Some(expected));
}

/// Damage is recorded in whole blocks, so a bad sector also costs the images
/// that share one with it. Its contents are unknown, and the report says so.
#[test]
fn a_recovery_lost_to_neighbouring_damage_is_counted_rather_than_vanishing() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let jpeg = images::Jpeg::new().build();
    // The header is in the block that reads, and the rest in the one that does
    // not.
    let straddling = CHUNK - jpeg.len() / 2;
    // Past the image, so that validation never reads it. What costs the finding
    // is the recorded range and not a failed read.
    let bad = CHUNK + BLOCK - 512;
    assert!(straddling + jpeg.len() < bad, "the image is too long");
    let image = images::Disk::filled(CHUNK * 4)
        .with(straddling, &jpeg)
        .into_bytes();

    let (artifacts, report) = scan_damaged(&image, bad..bad + 512);

    assert_eq!(report.coverage.dropped_unreadable, 1);
    // The beginning read well, and is the start of the picture.
    let [head] = artifacts.as_slice() else {
        panic!("{} artifacts and not one", artifacts.len());
    };
    assert_eq!(head.finding.confidence, Confidence::PartialOrThumbnail);
    assert_eq!(head.finding.start().get(), straddling as u64);
    assert_eq!(head.bytes, image[straddling..CHUNK], "nothing is padded");
    assert_eq!(head.finding.declared_size, None, "its end does not read");

    // The metadata of this one is right, and all of it is in the block that
    // does not read.
    let file = volumes::FilePlan::new("beach.jpg", CHUNK, jpeg.len()).with_content(jpeg);
    let image = volumes::ntfs_volume(CHUNK * 4, &file);
    let (artifacts, report) = scan_damaged(&image, bad..bad + 512);
    assert_eq!(artifacts, []);
    let coverage = report.coverage;
    let counted = (coverage.dropped_unreadable, coverage.metadata_unconfirmed);
    assert_eq!(counted, (1, 0));
}

/// All that a bad sector costs a photograph is the cluster it is in. What lies
/// behind that is found as the end of one whose middle was written over is.
#[test]
fn a_photograph_comes_back_around_the_bad_sector_in_it() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let photo = images::Camera::COMPACT.picture((1024, 768), "2008:07:12 15:30:00", 0x000A_0021);
    let mut card = volumes::FatVolume::fat32(4 << 20, BLOCK);
    let file = card.write(volumes::FatVolume::ROOT, "holiday.jpg", &photo);
    card.delete(&file);
    let at = file.plan.parts[0].0;
    let bad = at + photo.len() / 2;
    let (first, behind) = (bad - bad % BLOCK, bad - bad % BLOCK + BLOCK);

    let (artifacts, report) = scan_damaged(&card.into_bytes(), bad..bad + 1);

    let mut found = artifacts.iter().map(|artifact| &artifact.finding);
    let finding = found.find(|found| found.parent.is_none());
    let finding = finding.expect("the photograph");
    assert_eq!(finding.confidence, Confidence::Rebuilt);
    assert_eq!(finding.name.as_deref(), Some("holiday.jpg"));
    let [head, tail] = &*finding.extents else {
        panic!("two parts, not {:?}", finding.extents);
    };
    let [head, tail] = [*head, *tail].map(Range::<u64>::from);
    assert_eq!(
        (head.start, tail.end),
        (at as u64, (at + photo.len()) as u64)
    );
    // Of what reads in front of it only the unit is missing that it cuts, and of what
    // reads behind it as much as it takes to find the first whole one.
    let lost = [first as u64 - head.end, tail.start - behind as u64];
    let [before, after] = lost.map(|lost| usize::try_from(lost).expect("small"));
    assert!(before < 512 && after < BLOCK, "{lost:?} bytes that read");
    let coverage = &report.coverage;
    assert_eq!((coverage.rebuilt, coverage.dropped_unreadable), (1, 1));
}

#[test]
fn a_picture_comes_back_up_to_the_bad_sector_in_it() {
    let photo = images::photo_jpeg(1280, 960, 0x5EED_0BAD_5EC7_0001);
    let (at, bad) = (4096, CHUNK + 1000);
    // Behind the block of the bad sector lies something else by now.
    let left = CHUNK + carve::BLOCK_BYTES - at;
    assert!(left < photo.len() / 2, "the photograph is too short");
    let image = images::Disk::noisy(CHUNK * 4, 0x5EED_0BAD_5EC7_0002)
        .with(at, &photo[..left])
        .into_bytes();

    let (artifacts, report) = scan_damaged(&image, bad..bad + 512);

    let [head] = artifacts.as_slice() else {
        panic!("{} artifacts and not one", artifacts.len());
    };
    assert_eq!(head.finding.confidence, Confidence::PartialOrThumbnail);
    assert_eq!(head.finding.start().get(), at as u64);
    assert_eq!(head.bytes, photo[..head.bytes.len()]);
    // To the last unit of the picture in front of the damage.
    let lost = CHUNK - (at + head.bytes.len());
    assert!(lost < 256, "{lost} bytes that read are not in it");
    let coverage = &report.coverage;
    assert_eq!(
        (coverage.partial_prefixes, coverage.dropped_unreadable),
        (1, 1)
    );
}

/// The decoder reads ahead of itself, but the picture ends where it ends.
#[test]
fn a_picture_right_in_front_of_a_bad_sector_comes_back_whole() {
    let photo = images::photo_jpeg(640, 480, 0x5EED_0BAD_5EC7_0003);
    let image = images::Disk::noisy(CHUNK * 4, 0x5EED_0BAD_5EC7_0004)
        .with(2 * CHUNK - photo.len(), &photo)
        .into_bytes();

    let (artifacts, report) = scan_damaged(&image, 2 * CHUNK..2 * CHUNK + 512);

    let [whole] = artifacts.as_slice() else {
        panic!("{} artifacts and not one", artifacts.len());
    };
    assert_eq!(whole.finding.confidence, Confidence::ContiguousCarve);
    assert_eq!(whole.bytes, photo);
    assert_eq!(report.coverage.dropped_unreadable, 0);
}

#[test]
fn a_picture_is_put_together_from_pieces_on_either_side_of_a_bad_sector() {
    let block = carve::BLOCK_BYTES;
    let photo = images::photo_jpeg(640, 480, 0x5EED_0BAD_5EC7_0005);
    let (first, second) = photo.split_at(5 * block);
    let at = CHUNK - 2 * block - first.len();
    let image = images::Disk::noisy(CHUNK * 4, 0x5EED_0BAD_5EC7_0006)
        .with(at, first)
        .with(2 * CHUNK, second)
        .into_bytes();

    let (artifacts, _) = scan_damaged(&image, CHUNK..CHUNK + 512);

    let [whole] = artifacts.as_slice() else {
        panic!("{} artifacts and not one", artifacts.len());
    };
    assert_eq!(whole.finding.confidence, Confidence::Reassembled);
    assert_eq!(whole.bytes, photo);
}

#[test]
fn a_thumbnail_in_front_of_a_bad_sector_comes_back() {
    let thumbnail = images::photo_jpeg(320, 240, 0x5EED_0BAD_5EC7_0007);
    let photo = images::Jpeg::new().with_exif_thumbnail(&thumbnail).build();
    let within = photo.windows(thumbnail.len());
    let within = within.clone().position(|bytes| bytes == thumbnail);
    let at = CHUNK - thumbnail.len() - within.expect("the photograph carries it");
    let image = images::Disk::noisy(CHUNK * 3, 0x5EED_0BAD_5EC7_0008)
        .with(at, &photo)
        .into_bytes();

    let (artifacts, _) = scan_damaged(&image, CHUNK..CHUNK + 512);

    let [artifact] = artifacts.as_slice() else {
        panic!("{} artifacts and not one", artifacts.len());
    };
    assert_eq!(artifact.finding.parent, Some(ByteOffset::new(at as u64)));
    assert_eq!(artifact.bytes, thumbnail);
}

/// A failing disk loses sectors while it is read, and some of them read again.
#[test]
fn a_sector_that_stops_reading_after_the_sweep_costs_little_more_than_it_held() {
    let photo = images::photo_jpeg(1280, 960, 0x5EED_0BAD_5EC7_0009);
    let (at, bad, known) = (4096, CHUNK + 1000, 7 * CHUNK);
    let image = images::Disk::noisy(CHUNK * 8, 0x5EED_0BAD_5EC7_000A)
        .with(at, &photo)
        .into_bytes();

    for reads_again in [false, true] {
        let validation = During {
            goes_on: !reads_again,
            ..During::new(Stage::Validation)
        };
        let view = Damaged::always(Cursor::new(image.clone()), known..known + 512);
        let view = Damaged::when(Arc::clone(&validation.now), view, bad..bad + 512);
        let medium = Medium::new(vec![view], image.len() as u64).expect("medium");
        let mut sink = Collector::new();
        let session = ScanSession::new(config(1));
        let report = session.start(medium, &mut sink, &validation).expect("scan");

        let recorded: Spans = report.unreadable.iter().copied().collect();
        assert!(recorded.contains(known as u64) && !recorded.contains(bad as u64));
        let [found] = sink.artifacts() else {
            panic!("{} artifacts and not one", sink.artifacts().len());
        };
        if reads_again {
            assert_eq!(found.finding.confidence, Confidence::ContiguousCarve);
            assert!(found.bytes == photo, "all of it reads by now");
            continue;
        }
        assert_eq!(found.finding.confidence, Confidence::PartialOrThumbnail);
        assert_eq!(found.bytes, photo[..found.bytes.len()]);
        // One read ahead, and what of a unit was in front of it.
        let lost = bad - (at + found.bytes.len());
        assert!(
            lost < 64 * 1024 + 256,
            "{lost} bytes that read are not in it"
        );
    }
}

#[test]
fn a_deleted_file_in_which_no_image_begins_is_not_read() {
    // On a hard disk each of these reads waits until the head is there, and a
    // volume can have a hundred thousand deleted files.
    let at = 2 * CHUNK;
    let volume_with = |name| {
        let file = volumes::FilePlan::new(name, at, 5_000);
        volumes::ntfs_volume(CHUNK * 6, &file)
    };
    let reads = |image: &Vec<u8>, stages: Stages, swept: usize| {
        let recovery = During::new(Stage::Filesystem);
        let medium = Cursor::new(image.clone());
        let view = Damaged::when(Arc::clone(&recovery.now), medium, at..at + 512);
        let failed = Arc::clone(&view.failed);
        let config = ScanConfig::builder()
            .workers(NonZeroUsize::MIN)
            .chunk_bytes(CHUNK)
            .stages(stages)
            .range(..ByteOffset::new(swept as u64))
            .build()
            .expect("valid configuration");
        let medium = Medium::new(vec![view], image.len() as u64).expect("medium");
        let session = ScanSession::new(config);
        let report = session.start(medium, &mut Collector::new(), &recovery);
        let unconfirmed = report.expect("scan").coverage.metadata_unconfirmed;
        (failed.load(Ordering::Acquire), unconfirmed)
    };
    let all = Stages::default();
    let only_metadata = Stages {
        carving: false,
        reassembly: false,
        ..all
    };

    let image = volume_with("photo.jpg");
    assert_eq!(reads(&image, all, image.len()), (0, 1), "the sweep saw it");
    assert_eq!(
        reads(&image, only_metadata, image.len()),
        (1, 1),
        "nobody looked"
    );
    assert_eq!(reads(&image, all, at), (1, 1), "nobody looked there");
    let more = [image, many_anchors()].concat();
    let missed = "what is missing of the anchors is no image";
    assert_eq!(reads(&more, all, more.len()), (0, 1), "{missed}");

    // Nobody is told to look for an image in what is called a note.
    let image = volume_with("note.txt");
    for (stages, swept) in [(all, image.len()), (only_metadata, image.len()), (all, at)] {
        assert_eq!(reads(&image, stages, swept), (0, 0), "{stages:?} {swept}");
    }
}

#[test]
fn a_deleted_picture_is_found_behind_more_signatures_than_are_kept() {
    // A worker keeps two million.
    let signatures = [0xFF, 0xD8, 0xFF, 0xFF].repeat(2_010_000);
    let at = (CHUNK + signatures.len()).next_multiple_of(CHUNK);
    let photo = images::photo_jpeg(320, 240, 0x5EED_0BAD_5EC7_000B);
    let file = volumes::FilePlan::new("beach.jpg", at, photo.len()).with_content(photo.clone());
    let mut image = volumes::ntfs_volume(at + 4 * CHUNK, &file);
    image[CHUNK..CHUNK + signatures.len()].copy_from_slice(&signatures);

    let (artifacts, report) = scan_with(&image, config(1));

    assert_eq!(report.coverage.ceilings, [Ceiling::Detection].into());
    assert!(!report.is_complete(), "not all of it was searched");
    let [found] = artifacts.as_slice() else {
        panic!("{} artifacts and not one", artifacts.len());
    };
    assert_eq!(found.finding.name.as_deref(), Some("beach.jpg"));
    assert_eq!(found.bytes, photo);
}

/// More copies of a boot sector than a worker keeps anchors, which is four
/// thousand. None has a volume behind it.
fn many_anchors() -> Vec<u8> {
    volumes::NtfsVolume::new(4 * CHUNK).into_bytes()[..512].repeat(5_000)
}

#[test]
fn a_lost_picture_is_found_behind_more_anchors_than_are_kept() {
    let photo = images::photo_jpeg(320, 240, 0x5EED_0BAD_5EC7_000C);
    let front = many_anchors();
    let at = front.len().next_multiple_of(CHUNK);
    let mut volume = volumes::NtfsVolume::new(6 * CHUNK);
    let file = volumes::FilePlan::new("beach.jpg", 3 * CHUNK, photo.len());
    let record = volumes::NtfsRecord::live("beach.jpg");
    let record = volume.store_content(record, &file.with_content(photo.clone()));
    volume.add(record);
    let volume = volume.into_bytes();
    let image = images::Disk::zeroed(at + volume.len());
    let image = image.with(0, &front).with(at, &volume).into_bytes();

    let (artifacts, report) = scan_with(&image, config(1));

    assert_eq!(report.coverage.ceilings, [Ceiling::Metadata].into());
    assert!(!report.is_complete(), "something was left out");
    let [found] = artifacts.as_slice() else {
        panic!("{} artifacts and not one", artifacts.len());
    };
    assert_eq!(found.finding.name.as_deref(), Some("beach.jpg"));
    assert_eq!(found.bytes, photo);
}

/// A progress sink that cancels the run the first time the sweep reports.
struct CancelOnProgress {
    session: ScanSession,
    seen: Arc<AtomicU64>,
}

impl ProgressSink for CancelOnProgress {
    fn emit(&self, event: ScanEvent) {
        if let ScanEvent::StageProgress { .. } = event {
            self.seen.fetch_add(1, Ordering::Relaxed);
            self.session.cancel();
        }
    }
}

#[test]
fn cancelling_stops_the_scan_and_keeps_what_was_already_found() {
    let (image, _) = disk_with_images(2);
    let session = ScanSession::new(config(2));

    // Cancel as soon as the sweep reports its first chunk of progress.
    let seen_progress = Arc::new(AtomicU64::new(0));
    let progress = CancelOnProgress {
        session: session.clone(),
        seen: Arc::clone(&seen_progress),
    };

    let medium = Medium::new(views(&image, 2), image.len() as u64).expect("medium");
    let mut sink = Collector::new();
    let report = session.start(medium, &mut sink, &progress).expect("scan");

    assert_eq!(report.state, RunState::Cancelled);
    assert_eq!(session.state(), RunState::Cancelled);
    assert!(seen_progress.load(Ordering::Relaxed) >= 1);
    // Cancellation takes effect within one chunk of the request.
    assert!(
        report.coverage.bytes_swept < image.len() as u64,
        "cancelling must stop the sweep, not merely mark it"
    );
}

/// A progress sink that cancels the run once the writing stage has started.
struct CancelOnStage {
    session: ScanSession,
    stage: Stage,
}

impl ProgressSink for CancelOnStage {
    fn emit(&self, event: ScanEvent) {
        if let ScanEvent::StageStarted { stage, .. } = event
            && stage == self.stage
        {
            self.session.cancel();
        }
    }
}

/// A medium that cancels the run when its byte at `at` is read for a deleted
/// file.
struct CancelOnRead {
    inner: Cursor<Vec<u8>>,
    at: u64,
    session: ScanSession,
    stage: Arc<AtomicBool>,
}

impl Read for CancelOnRead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let from = self.inner.position();
        let holds = (from..from + buf.len() as u64).contains(&self.at);
        if holds && self.stage.load(Ordering::Acquire) {
            self.session.cancel();
        }
        self.inner.read(buf)
    }
}

impl Seek for CancelOnRead {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// A scan of `image` that is cancelled when a file system leads it to the byte at
/// `at`.
fn scan_cancelled_at(at: usize, image: Vec<u8>) -> (Vec<Collected>, ScanReport) {
    let session = ScanSession::new(config(1));
    let reading = During::new(Stage::Filesystem);
    let len = image.len() as u64;
    let view = CancelOnRead {
        inner: Cursor::new(image),
        at: at as u64,
        session: session.clone(),
        stage: Arc::clone(&reading.now),
    };
    let medium = Medium::new(vec![view], len).expect("medium");
    let mut sink = Collector::new();
    let report = session.start(medium, &mut sink, &reading).expect("scan");
    assert_eq!(report.state, RunState::Cancelled);
    (sink.artifacts().to_vec(), report)
}

#[test]
fn a_cancelled_run_calls_nothing_lost_that_it_did_not_look_for() {
    let photo = images::photo_jpeg(320, 240, 1);
    let at = 40 * volumes::NTFS_CLUSTER;
    let photo = volumes::FilePlan::new("photo.jpg", at, photo.len()).with_content(photo);
    let mut volume = volumes::NtfsVolume::new(CHUNK * 8);
    let record = volume.store_content(volumes::NtfsRecord::deleted("photo.jpg"), &photo);
    volume.add(record);
    let listed = volumes::ntfs_file_name("listed.jpg", volumes::NTFS_CREATED + 100, 9000);
    volume.write(20, &volumes::ntfs_index_buffer(&[(900, listed)], &[]));
    let record = volumes::NtfsRecord::live("recorded.jpg").stream("", &[(9, 1)], 3000);
    volume.write(22, &record.into_bytes(901, volumes::NTFS_RECORD));
    let image = volume.into_bytes();

    let (_, whole) = scan(&image);
    // All records have been read here, and no volume was looked for in which this
    // one can have been.
    let session = ScanSession::new(config(1));
    let progress = CancelOnStage {
        session: session.clone(),
        stage: Stage::Validation,
    };
    let medium = Medium::new(views(&image, 1), image.len() as u64).expect("medium");
    let later = session.start(medium, &mut Collector::new(), &progress);
    let later = later.expect("scan");
    let (_, sooner) = scan_cancelled_at(at, image);

    let lost = names_of(&whole.lost_files);
    assert_eq!(lost, ["listed.jpg", "recorded.jpg"]);
    assert_eq!(later.state, RunState::Cancelled);
    assert_eq!(names_of(&later.lost_files), ["listed.jpg"]);
    assert_eq!(sooner.lost_files, []);
}

#[test]
fn cancelling_in_the_middle_of_a_volume_keeps_the_files_found_before() {
    let root = volumes::FatVolume::ROOT;
    let mut card = volumes::FatVolume::exfat(1024 * 1024, 4096);
    let files = [(160, 1), (320, 2), (640, 3)].map(|(width, seed)| {
        let photo = images::photo_jpeg(width, 240, seed);
        card.write(root, &format!("photo {seed}.jpg"), &photo)
    });
    for file in &files {
        card.delete(file);
    }

    let (artifacts, report) = scan_cancelled_at(files[1].plan.offset(), card.into_bytes());

    // The smallest is looked at first, and the largest not at all.
    let names = artifacts.iter().map(|file| file.finding.name.as_deref());
    let names: Vec<_> = names.collect();
    assert_eq!(names, [Some("photo 1.jpg"), Some("photo 2.jpg")]);
    assert_eq!(report.coverage.metadata_unconfirmed, 0);
    assert_eq!(report.lost_files, [], "nobody looked for the last one");
}

#[test]
fn cancelling_stops_the_stage_that_writes_artifacts() {
    // On a real disk, reading the findings back takes as long as there are
    // findings. A stop takes effect between two of them, so every file is whole
    // and in the manifest.
    let mut disk = images::Disk::filled(CHUNK * 6);
    for index in 0..24 {
        let jpeg = images::Jpeg::new()
            .with_entropy_bytes(512 + index * 3)
            .build();
        disk = disk.with(4096 + index * 8192, &jpeg);
    }
    let image = disk.into_bytes();

    let session = ScanSession::new(config(2));
    let progress = CancelOnStage {
        session: session.clone(),
        stage: Stage::Report,
    };
    let medium = Medium::new(views(&image, 2), image.len() as u64).expect("medium");
    let mut sink = Collector::new();

    let report = session.start(medium, &mut sink, &progress).expect("scan");

    assert_eq!(report.state, RunState::Cancelled);
    assert_eq!(
        sink.artifacts().len(),
        0,
        "cancelling before the first artifact must stop the stage, not run it to the end"
    );

    // Without the stop there is more to write.
    let (all, _) = scan(&image);
    assert!(
        all.len() > 8,
        "the fixture recovers {} artifacts",
        all.len()
    );
}

/// A progress sink that cancels the run as a given stage finishes.
struct CancelWhenStageEnds {
    session: ScanSession,
    stage: Stage,
}

impl ProgressSink for CancelWhenStageEnds {
    fn emit(&self, event: ScanEvent) {
        if let ScanEvent::StageFinished { stage, .. } = event
            && stage == self.stage
        {
            self.session.cancel();
        }
    }
}

#[test]
fn cancelling_the_search_still_writes_what_the_search_found() {
    // Cancelling means to stop searching and write what was found. Stopping
    // that as well takes a second request.
    let mut disk = images::Disk::filled(CHUNK * 6);
    for index in 0..24 {
        let jpeg = images::Jpeg::new()
            .with_entropy_bytes(512 + index * 3)
            .build();
        disk = disk.with(4096 + index * 8192, &jpeg);
    }
    let image = disk.into_bytes();

    let session = ScanSession::new(config(2));
    // As validation ends, when every finding exists and none is written.
    let progress = CancelWhenStageEnds {
        session: session.clone(),
        stage: Stage::Validation,
    };
    let medium = Medium::new(views(&image, 2), image.len() as u64).expect("medium");
    let mut sink = Collector::new();

    let report = session.start(medium, &mut sink, &progress).expect("scan");

    assert_eq!(report.state, RunState::Cancelled);
    let (all, _) = scan(&image);
    assert!(
        all.len() > 8,
        "the fixture recovers {} artifacts",
        all.len()
    );
    assert_eq!(
        sink.artifacts().len(),
        all.len(),
        "a cancelled search must write the findings it had, not discard them"
    );
}

#[test]
fn pausing_suspends_the_run_until_it_is_resumed() {
    let (image, _) = disk_with_images(2);
    let session = ScanSession::new(config(2));
    session.pause();
    assert_eq!(session.state(), RunState::Paused);

    let resumer = session.clone();
    let waiter = std::thread::spawn(move || {
        // The run cannot progress while paused; resume it from outside.
        std::thread::sleep(std::time::Duration::from_millis(50));
        resumer.resume();
    });

    let medium = Medium::new(views(&image, 2), image.len() as u64).expect("medium");
    let mut sink = Collector::new();
    let report = session.start(medium, &mut sink, &Discard).expect("scan");
    waiter.join().expect("resumer thread");

    assert_eq!(report.state, RunState::Finished);
    assert_eq!(report.coverage.bytes_swept, image.len() as u64);
}

/// Pauses the run as a given stage begins, and lets it go on as soon as it says
/// that it stopped.
struct PauseWhenStageBegins {
    session: ScanSession,
    stage: Stage,
    events: Events,
}

impl ProgressSink for PauseWhenStageBegins {
    fn emit(&self, event: ScanEvent) {
        self.events.emit(event);
        match event {
            ScanEvent::StageStarted { stage, .. } if stage == self.stage => self.session.pause(),
            ScanEvent::StateChanged {
                state: RunState::Paused,
            } => self.session.resume(),
            _ => {}
        }
    }
}

#[test]
fn a_pause_is_kept_and_announced_in_whatever_stage_it_lands() {
    // A display lets a person resume a run only once the run says that it
    // stopped. A deleted file and a photograph in two pieces give every stage
    // something to do.
    let block = argos_engine::carve::BLOCK_BYTES;
    let deleted = images::Jpeg::new().build();
    let file = volumes::FilePlan::new("holiday.jpg", 128 * 1024, deleted.len())
        .with_content(deleted.clone());
    let volume = volumes::ntfs_volume(CHUNK * 6, &file);
    let photo = images::photo_jpeg(320, 240, 0x51ED_2A11_0000_0001);
    let mut image =
        images::fragmented(256 * block, &photo, &[160 * block, 180 * block], block).disk;
    image[..volume.len()].copy_from_slice(&volume);
    let (expected, _) = scan_with(&image, config(2));

    // The sweep comes last: a run that kept a pause without saying so would
    // wait there for ever.
    for stage in [
        Stage::Filesystem,
        Stage::Validation,
        Stage::Reassembly,
        Stage::Report,
        Stage::Carve,
    ] {
        let session = ScanSession::new(config(2));
        let progress = PauseWhenStageBegins {
            session: session.clone(),
            stage,
            events: Events::new(),
        };
        let medium = Medium::new(views(&image, 2), image.len() as u64).expect("medium");
        let mut sink = Collector::new();
        let report = session.start(medium, &mut sink, &progress).expect("scan");

        let states: Vec<_> = progress
            .events
            .seen()
            .into_iter()
            .skip_while(
                |event| !matches!(event, ScanEvent::StageStarted { stage: s, .. } if *s == stage),
            )
            .take_while(
                |event| !matches!(event, ScanEvent::StageFinished { stage: s, .. } if *s == stage),
            )
            .filter_map(|event| match event {
                ScanEvent::StateChanged { state } => Some(state),
                _ => None,
            })
            .collect();
        assert_eq!(
            states,
            [RunState::Paused, RunState::Running],
            "what {stage} said about being paused"
        );
        assert_eq!(report.state, RunState::Finished);
        assert_eq!(
            sink.artifacts(),
            expected,
            "a pause during {stage} changed what the scan recovers"
        );
    }
}

#[test]
fn a_sink_that_refuses_an_artifact_stops_the_scan() {
    let (image, _) = disk_with_images(3);
    let session = ScanSession::new(config(2));
    let medium = Medium::new(views(&image, 2), image.len() as u64).expect("medium");
    let mut sink = Collector::failing_at(1);
    let events = Events::new();

    let err = session
        .start(medium, &mut sink, &events)
        .expect_err("a sink failure must not be swallowed");

    assert!(matches!(err, ScanError::Sink(_)));
    assert!(
        !events.seen().contains(&ScanEvent::StateChanged {
            state: RunState::Finished
        }),
        "a run that failed must not announce that it finished"
    );
    assert_eq!(
        sink.artifacts().len(),
        1,
        "results before the failure stand"
    );
}

#[test]
fn progress_events_bracket_every_stage_and_carry_no_content() {
    let (image, _) = disk_with_images(1);
    let session = ScanSession::new(config(2));
    let medium = Medium::new(views(&image, 2), image.len() as u64).expect("medium");
    let mut sink = Collector::new();
    let events = Events::new();

    session.start(medium, &mut sink, &events).expect("scan");
    let seen = events.seen();

    assert!(seen.contains(&ScanEvent::StateChanged {
        state: RunState::Running
    }));
    assert!(seen.contains(&ScanEvent::StateChanged {
        state: RunState::Finished
    }));
    for stage in [
        Stage::Carve,
        Stage::Filesystem,
        Stage::Validation,
        Stage::Report,
    ] {
        assert!(
            seen.iter().any(
                |event| matches!(event, ScanEvent::StageStarted { stage: s, .. } if *s == stage)
            ),
            "stage {stage} never announced itself"
        );
    }
    // One per chunk and never one per sector.
    let progress = seen
        .iter()
        .filter(|event| matches!(event, ScanEvent::StageProgress { .. }))
        .count();
    assert!(
        (1..=16).contains(&progress),
        "unbatched progress: {progress} events"
    );
}

#[test]
fn every_stage_that_can_run_long_reports_progress_while_it_runs() {
    // Validation and the report can each run for minutes on a real medium, and
    // a stage that says nothing for minutes looks stalled.
    let (image, _) = disk_with_images(3);
    let session = ScanSession::new(config(2));
    let medium = Medium::new(views(&image, 2), image.len() as u64).expect("medium");
    let mut sink = Collector::new();
    let events = Events::new();

    session.start(medium, &mut sink, &events).expect("scan");
    let seen = events.seen();

    for stage in [Stage::Carve, Stage::Validation, Stage::Report] {
        assert!(
            seen.iter().any(
                |event| matches!(event, ScanEvent::StageProgress { stage: s, .. } if *s == stage)
            ),
            "stage {stage} ran without ever reporting progress"
        );
    }

    // A percentage of candidates is not one of bytes.
    let unit_of = |wanted: Stage| {
        seen.iter().find_map(|event| match event {
            ScanEvent::StageProgress { stage, unit, .. } if *stage == wanted => Some(*unit),
            _ => None,
        })
    };
    assert_eq!(unit_of(Stage::Carve), Some(Unit::Bytes));
    assert_eq!(unit_of(Stage::Validation), Some(Unit::Items));
    assert_eq!(unit_of(Stage::Report), Some(Unit::Bytes));
}

/// Scans a medium with one photograph in pieces under `budget`. Returns what
/// reassembly announced itself as, every event, and the report.
fn reassembly_under(
    budget: Option<std::time::Duration>,
) -> ((Unit, u64), Vec<ScanEvent>, ScanReport) {
    let photo = images::photo_jpeg(320, 240, 0xC0FF_EE00_0000_0001);
    let starts = [2 * MIB, 3 * MIB];
    let layout = images::fragmented_on_sparse_disk(8 * MIB, &photo, &starts, carve::BLOCK_BYTES);

    let workers = 2;
    let config = ScanConfig::builder()
        .workers(NonZeroUsize::new(workers).expect("at least one worker"))
        .chunk_bytes(CHUNK)
        .min_long_side(0)
        .reassembly_budget(budget)
        .build()
        .expect("valid configuration");
    let session = ScanSession::new(config);
    let views: Vec<_> = (0..workers).map(|_| layout.disk.clone()).collect();
    let medium = Medium::new(views, layout.disk.len).expect("medium");
    let mut sink = Collector::new();
    let events = Events::new();

    let report = session.start(medium, &mut sink, &events).expect("scan");
    let seen = events.seen();
    let announced = seen
        .iter()
        .find_map(|event| match event {
            ScanEvent::StageStarted { stage, unit, total } if *stage == Stage::Reassembly => {
                Some((*unit, *total))
            }
            _ => None,
        })
        .expect("reassembly must announce itself");
    (announced, seen, report)
}

/// The unit of every progress event of reassembly.
fn reassembly_units(seen: &[ScanEvent]) -> Vec<Unit> {
    seen.iter()
        .filter_map(|event| match event {
            ScanEvent::StageProgress { stage, unit, .. } if *stage == Stage::Reassembly => {
                Some(*unit)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_deadline_bounded_reassembly_reports_against_the_deadline() {
    // The stage ends on its budget, so that is what it reports against. Its
    // steps cost from seconds to more than an hour, the largest first, and
    // their share would run far behind the work done.
    let budget = std::time::Duration::from_hours(1);
    let ((unit, total), seen, _) = reassembly_under(Some(budget));

    assert_eq!(
        unit,
        Unit::Seconds,
        "a stage that ends on a clock reports against that clock"
    );
    assert_eq!(
        total,
        budget.as_secs(),
        "the denominator is the budget, which is what the stage actually reaches"
    );
    assert!(
        unit.supports_percentage(),
        "elapsed of a budget is a fraction a display may show"
    );
    for unit in reassembly_units(&seen) {
        assert_eq!(unit, Unit::Seconds, "the unit must not change mid-stage");
    }
}

#[test]
fn reassembly_counts_steps_and_does_not_offer_them_as_a_candidate_count() {
    // Without a budget the stage says how much of its queue it went through, in
    // steps and not in headers: each header is searched twice, and each region
    // is read as well (`A-CONFIDENCE-HONEST`).
    let ((unit, total), seen, report) = reassembly_under(None);

    assert_eq!(
        unit,
        Unit::Steps,
        "a stage whose item costs several steps counts steps, and says so"
    );
    assert!(
        total > report.coverage.reassembly_attempted,
        "the premise: {total} steps stands for fewer headers, so reading it as headers \
         understates what was searched"
    );
    assert!(
        !unit.supports_percentage(),
        "steps cost different amounts and the dear ones go first, so no display may \
         render a fraction of them as a fraction of the work"
    );
    for unit in reassembly_units(&seen) {
        assert_eq!(unit, Unit::Steps, "the unit must not change mid-stage");
    }
}

#[test]
fn the_report_stage_reaches_its_total_even_when_findings_are_not_stored() {
    // Every finding costs the stage a read, whatever becomes of it. The
    // duplicate here is read, hashed and not stored. Left out of the count, it
    // would keep the bar from filling.
    let mut disk = images::Disk::filled(CHUNK * 4);
    let jpeg = images::Jpeg::new().with_entropy_bytes(96).build();
    disk = disk.with(CHUNK / 2, &jpeg);
    disk = disk.with(CHUNK * 2, &jpeg);
    let image = disk.into_bytes();

    let session = ScanSession::new(config(2));
    let medium = Medium::new(views(&image, 2), image.len() as u64).expect("medium");
    let mut sink = Collector::new();
    let events = Events::new();

    let report = session.start(medium, &mut sink, &events).expect("scan");

    assert_eq!(
        report.coverage.duplicates, 1,
        "the fixture must produce a duplicate"
    );
    assert_eq!(report.artifacts, 1, "and only one copy may be stored");

    let last = events
        .seen()
        .into_iter()
        .filter_map(|event| match event {
            ScanEvent::StageProgress {
                stage: Stage::Report,
                done,
                total,
                ..
            } => Some((done, total)),
            _ => None,
        })
        .next_back()
        .expect("the report stage reports progress");
    assert_eq!(
        last.0, last.1,
        "the report stage ended at {}/{} of its own work",
        last.0, last.1
    );
}

#[test]
fn stored_events_count_recoveries_and_never_candidates() {
    // A display shows these figures while a scan runs. The disk holds three
    // images in noise that also gives signatures, and only the three count
    // (`A-CONFIDENCE-HONEST`).
    let (image, expected) = disk_with_images(3);
    let session = ScanSession::new(config(2));
    let medium = Medium::new(views(&image, 2), image.len() as u64).expect("medium");
    let mut sink = Collector::new();
    let events = Events::new();

    let report = session.start(medium, &mut sink, &events).expect("scan");
    let stored: Vec<(u64, u64)> = events
        .seen()
        .iter()
        .filter_map(|event| match event {
            ScanEvent::ArtifactStored { artifacts, bytes } => Some((*artifacts, *bytes)),
            _ => None,
        })
        .collect();

    assert_eq!(
        stored.len() as u64,
        report.artifacts,
        "one event per artifact stored, no more and no fewer"
    );
    // They only grow.
    for pair in stored.windows(2) {
        let (before, after) = (pair[0], pair[1]);
        assert_eq!(after.0, before.0 + 1, "artifact counts skip nothing");
        assert!(after.1 > before.1, "byte counts only grow");
    }
    let last = stored.last().copied().expect("at least one artifact");
    assert_eq!(last.0, report.artifacts);
    assert_eq!(
        last.1,
        expected.iter().map(|image| image.len() as u64).sum::<u64>(),
        "the bytes reported are the bytes of the images that were recovered"
    );
}

#[test]
fn restricting_the_range_restricts_what_is_found() {
    let jpeg = images::Jpeg::new().build();
    let image = images::Disk::filled(CHUNK * 4)
        .with(4096, &jpeg)
        .with(CHUNK * 3, &jpeg)
        .into_bytes();
    let config = ScanConfig::builder()
        .workers(NonZeroUsize::new(2).expect("two workers"))
        .chunk_bytes(CHUNK)
        .min_long_side(0)
        .range(argos_engine::finding::ByteOffset::new(CHUNK as u64)..)
        .stages(Stages {
            filesystem: false,
            carving: true,
            reassembly: false,
        })
        .build()
        .expect("valid configuration");

    let (artifacts, _) = scan_with(&image, config);

    let [artifact] = artifacts.as_slice() else {
        panic!("expected only the image inside the range");
    };
    assert_eq!(artifact.finding.extents[0].start.get(), (CHUNK * 3) as u64);
}

#[test]
fn an_embedded_thumbnail_is_a_separate_lower_tier_artifact() {
    let thumbnail = images::Jpeg::new().build();
    let parent = images::Jpeg::new().with_exif_thumbnail(&thumbnail).build();
    let image = images::Disk::filled(CHUNK * 2)
        .with(4096, &parent)
        .into_bytes();

    let (artifacts, _) = scan(&image);

    let thumb = artifacts
        .iter()
        .find(|artifact| artifact.finding.parent.is_some())
        .expect("the embedded thumbnail must be reported");
    assert_eq!(thumb.finding.confidence, Confidence::PartialOrThumbnail);
    assert_eq!(thumb.finding.parent, Some(ByteOffset::new(4096)));
    assert_eq!(thumb.bytes, thumbnail);
    assert!(
        artifacts
            .iter()
            .any(|artifact| artifact.bytes == parent && artifact.finding.parent.is_none()),
        "the parent image is reported in its own right"
    );
}

#[test]
fn an_embedded_thumbnail_outlives_the_picture_it_was_made_of() {
    let thumbnail = images::Jpeg::new().with_entropy_bytes(256).build();
    let parent = images::Jpeg::new().with_exif_thumbnail(&thumbnail).build();
    let at = parent
        .windows(thumbnail.len())
        .position(|bytes| bytes == thumbnail)
        .expect("the parent carries it");
    let image = images::Disk::filled(CHUNK * 2)
        .with(4096, &parent[..at + thumbnail.len()])
        .into_bytes();

    let (artifacts, report) = scan(&image);

    assert_eq!(
        report.rejected_candidates, 0,
        "a candidate that gave a picture back was not rejected"
    );
    let [artifact] = artifacts.as_slice() else {
        panic!(
            "{} artifacts, where only the thumbnail is whole",
            artifacts.len()
        );
    };
    assert_eq!(artifact.bytes, thumbnail);
    // It validates on its own as well, and is a thumbnail all the same.
    assert_eq!(artifact.finding.confidence, Confidence::PartialOrThumbnail);
    assert_eq!(artifact.finding.parent, Some(ByteOffset::new(4096)));
}

/// What is left of an image when all of its data was written over.
fn header_of(image: &[u8]) -> Vec<u8> {
    /// Bytes of a marker in front of the data and of its segment, for three components.
    const SOS_BYTES: usize = 14;

    let data = image.windows(2).rposition(|pair| pair == [0xFF, 0xDA]);
    image[..data.expect("a scan") + SOS_BYTES].to_vec()
}

/// It says when and with what the photograph was taken, as this would. Of a photograph
/// that came back nobody needs it, wherever the copy of it lies that did not, nor of a
/// picture that is too small itself.
#[test]
fn the_thumbnail_of_a_photograph_that_is_gone_is_written_whatever_its_size() {
    let picture = |(width, height), taken, seed| {
        images::Camera::COMPACT.picture((width, height), taken, seed)
    };
    let gone = picture((1024, 768), "2008:07:12 15:30:00", 0x7A11);
    let twice = picture((1024, 768), "2009:01:01 00:00:00", 0x7A12);
    let small = picture((256, 192), "2009:01:01 00:00:00", 0x7A13);
    let disk = images::Disk::noisy(8 * CHUNK, 0x7A14)
        .with(CHUNK, &header_of(&gone))
        .with(2 * CHUNK, &header_of(&twice))
        .with(3 * CHUNK, &header_of(&small))
        .with(4 * CHUNK, &twice)
        .into_bytes();
    let config = ScanConfig::builder().chunk_bytes(CHUNK).build();

    let (artifacts, report) = scan_with(&disk, config.expect("valid configuration"));

    let [whole, thumbnail] = artifacts.as_slice() else {
        panic!("one photograph and one thumbnail, not {artifacts:?}");
    };
    assert!(whole.bytes == twice, "the photograph that came back");
    assert_eq!(
        thumbnail.finding.parent,
        Some(ByteOffset::new(CHUNK as u64))
    );
    assert!(
        gone.windows(thumbnail.bytes.len())
            .any(|bytes| bytes == thumbnail.bytes)
    );
    let capture = &thumbnail.capture;
    assert_eq!(capture.model.as_deref(), Some("Compact"));
    assert_eq!(capture.taken.as_deref(), Some("2008:07:12 15:30:00"));
    // One of each of the other two, and no second one of the photograph that is there twice.
    assert_eq!(report.coverage.omitted_assets, 2);
}

/// They have one size and lie as near to each other as the entries of a cache do.
#[test]
fn the_thumbnails_of_a_folder_that_is_gone_are_no_cache() {
    let mut disk = images::Disk::noisy(10 * CHUNK, 0x7A20);
    for index in 0..9 {
        let taken = format!("2008:07:12 15:30:0{index}");
        let image = images::Camera::COMPACT.picture((1024, 768), &taken, 0x7A21 + index);
        let at = usize::try_from(index).expect("a few") * CHUNK;
        disk = disk.with(at, &header_of(&image));
    }
    let config = ScanConfig::builder().chunk_bytes(CHUNK).build();

    let (artifacts, report) = scan_with(&disk.into_bytes(), config.expect("valid"));

    let are_thumbnails = artifacts.iter().all(|found| found.finding.parent.is_some());
    assert!(are_thumbnails && artifacts.len() == 9, "{artifacts:?}");
    let rows = report.annotations.iter();
    let standings: Vec<_> = rows.map(|row| row.standing).collect();
    assert_eq!(standings, [Standing::CameraNamed; 9]);
}

#[test]
fn a_scan_that_covers_nothing_is_a_configuration_error() {
    let err = ScanConfig::builder()
        .stages(Stages {
            filesystem: false,
            carving: false,
            reassembly: false,
        })
        .build()
        .expect_err("a scan with no stages finds nothing and must be refused");
    assert!(err.to_string().contains("finds nothing"));

    let err = Medium::new(Vec::<Cursor<Vec<u8>>>::new(), 4096)
        .expect_err("a medium with no views cannot be read");
    assert!(err.to_string().contains("at least one"));
}

#[test]
fn filesystem_metadata_whose_bytes_do_not_validate_drops_to_the_partial_tier() {
    // The metadata points at bytes that are no valid image. A file did live
    // here, but it must not come back as a whole one at the strongest tier
    // (`A-CONFIDENCE-HONEST`).
    let jpeg = images::Jpeg::new().with_entropy_bytes(8192).build();
    let cluster = volumes::NTFS_CLUSTER;
    let kept = jpeg.len() - cluster;
    let mut file = volumes::FilePlan::fragmented(
        "holed.jpg",
        &[(64 * cluster, cluster), (32 * cluster, kept - cluster)],
    )
    .with_content(jpeg[..kept].to_vec());
    // The metadata insists the file is longer than the extents describe.
    file.content = jpeg[..kept].to_vec();
    let image = volumes::ntfs_volume(CHUNK * 8, &file);

    let (artifacts, _) = scan(&image);

    let recovered = artifacts
        .iter()
        .find(|artifact| artifact.finding.name.is_some())
        .expect("the metadata is still evidence that a file lived here");
    assert_eq!(recovered.finding.confidence, Confidence::PartialOrThumbnail);
    assert!(
        recovered.finding.declared_size.is_some(),
        "an artifact must state the length its metadata claimed"
    );
}

#[test]
fn confidence_orders_metadata_above_all_carving() {
    let tiers = [
        Confidence::Grafted,
        Confidence::Rebuilt,
        Confidence::PartialOrThumbnail,
        Confidence::Reassembled,
        Confidence::ContiguousCarve,
        Confidence::JournalResidue,
        Confidence::FsMetadata,
    ];
    assert!(tiers.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(tiers.iter().max(), Some(&Confidence::FsMetadata));
}

/// What lies between two pieces of a picture is no part of it, whatever a
/// decoder makes of it. The artifact has to name both extents, so that anybody
/// can check them against the medium.
#[test]
fn a_photograph_in_two_pieces_comes_back_without_what_lies_between_them() {
    let photograph = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0001);
    comes_back_from_two_pieces(&photograph);
    let screenshot = images::photo_png(300, 200, 0x51ED_2A11_0000_0001, 8 << 10);
    comes_back_from_two_pieces(&screenshot);
}

fn comes_back_from_two_pieces(image: &[u8]) {
    let block = argos_engine::carve::BLOCK_BYTES;
    let half = image.len() / 2 / block * block;
    let (first, second) = (4 * block, 24 * block);
    let gap = second - first - half;
    let other = images::photo_jpeg(1024, 768, 0x51ED_2A11_0000_0002);
    let text = b"Neither of these lines belongs to a photograph.\n".repeat(gap);
    for (what, between) in [
        ("other data", images::Disk::noisy(gap, 5).into_bytes()),
        ("never written", vec![0x00; gap]),
        ("erased", vec![0xFF; gap]),
        ("text", text[..gap].to_vec()),
        ("another photograph", other[block..][..gap].to_vec()),
    ] {
        let disk = images::Disk::noisy(96 * block, 6)
            .with(first, &image[..half])
            .with(first + half, &between)
            .with(second, &image[half..])
            .into_bytes();

        let (artifacts, report) = scan_with(&disk, config(2));

        let artifacts = without_pieces(artifacts);
        assert_eq!(artifacts.len(), 1, "{what}: {artifacts:?}");
        assert!(artifacts[0].bytes == image, "{what}: other bytes");
        let finding = &artifacts[0].finding;
        assert_eq!(finding.confidence, Confidence::Reassembled, "{what}");
        assert_eq!(finding.stage, Stage::Reassembly, "{what}");
        let begins: Vec<_> = finding.extents.iter().map(|it| it.start.get()).collect();
        assert_eq!(begins, [first as u64, second as u64], "{what}");
        assert_eq!(report.coverage.reassembled, 1, "{what}");
    }
}

/// The first partition of a disk used to begin at sector 63, and the tables of
/// a FAT32 volume end at any sector. A file begins where a cluster does, so its
/// header tells where the others lie when no volume was found around it.
#[test]
fn a_photograph_in_three_pieces_comes_back_from_a_partition_at_sector_63() {
    let block = argos_engine::carve::BLOCK_BYTES;
    let image = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0063);
    let starts = [4 * block, 20 * block, 44 * block];
    let layout = images::fragmented(96 * block, &image, &starts, block);
    // A picture at any offset, as inside a document, in front of it.
    let document = images::photo_jpeg(320, 240, 7)[..5000].to_vec();
    let before = images::Disk::noisy(63 * 512, 0x51ED_2A11_0000_0064).with(700, &document);
    let medium = [before.into_bytes(), layout.disk].concat();

    let (artifacts, _) = scan_with(&medium, config(2));

    let whole = artifacts.iter().find(|artifact| artifact.bytes == image);
    let whole = whole.expect("the photograph, byte for byte");
    assert_eq!(whole.finding.confidence, Confidence::Reassembled);
    assert_eq!(whole.finding.extents.len(), 3);
}

/// An earlier version of a file can leave its first piece on the medium, and
/// what completes one of the two completes the other.
#[test]
fn the_pieces_of_one_picture_are_not_given_to_another_header() {
    let block = argos_engine::carve::BLOCK_BYTES;
    let image = images::photo_jpeg(640, 480, 0x51ED_2A11_0000_0065);
    let starts = [4 * block, 20 * block, 44 * block];
    let mut layout = images::fragmented(96 * block, &image, &starts, block);
    let first = starts[0]..starts[0] + 3 * block;
    layout.disk.copy_within(first, 70 * block);

    let (artifacts, report) = scan_with(&layout.disk, config(2));

    let whole = artifacts.iter().filter(|artifact| artifact.bytes == image);
    assert_eq!(whole.count(), 1, "{artifacts:?}");
    assert_eq!(report.coverage.reassembly_attempted, 2);
    assert_eq!(report.coverage.reassembled, 1);
}

/// The first cluster of one photograph can state a segment that ends where one of
/// the photograph behind it does. Then both headers lead to the same data, and the
/// thumbnail says whose it is.
#[test]
fn a_photograph_begins_with_the_header_that_shows_it() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let photo = |seed| images::Camera::COMPACT.picture((1024, 768), "2008:07:12 15:30:00", seed);
    let (lost, torn) = (photo(0x0432_3001), photo(0x0432_3002));
    // Its EXIF comes first in either, and says how long it is behind its marker.
    let exif = usize::from(u16::from_be_bytes([torn[4], torn[5]]));
    let stated = u16::try_from(BLOCK + exif).expect("a segment has room for it");
    let mut front = lost[..BLOCK].to_vec();
    front[4..6].copy_from_slice(&stated.to_be_bytes());
    let half = torn.len() / 2 / BLOCK * BLOCK;
    let (outer, inner, rest) = (9 * BLOCK, 10 * BLOCK, 100 * BLOCK);
    let disk = images::Disk::noisy(200 * BLOCK, 0x51ED_0AAF)
        .with(outer, &front)
        .with(inner, &torn[..half])
        .with(rest, &torn[half..])
        .into_bytes();

    let (artifacts, _) = scan(&disk);

    let begins_at = |at: usize| {
        let mut found = artifacts.iter();
        found.find(|artifact| artifact.finding.extents[0].start.get() == at as u64)
    };
    let whole = begins_at(inner).expect("the photograph");
    assert_eq!(whole.finding.confidence, Confidence::Reassembled);
    assert!(whole.bytes == torn, "all of it and nothing else");
    assert_eq!(begins_at(outer), None, "it has no data of its own");
}

/// Two copies of a photograph of which one has gone bad in its first piece want
/// the same rest. The one that shows itself better has it, wherever the two lie,
/// and the other takes the next copy of it.
#[test]
fn of_two_photographs_with_one_rest_the_surer_has_it() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let sound = images::Camera::COMPACT.picture((1024, 768), "2008:07:12 15:30:00", 0x0432_3003);
    let half = sound.len() / 2 / BLOCK * BLOCK;
    let bad = images::with_brightness_shift(&sound, half / 2..half);
    assert!(bad[half..] == sound[half..], "their rests are one");
    let (first, second, near, far) = (4 * BLOCK, 60 * BLOCK, 100 * BLOCK, 200 * BLOCK);
    let disk = images::Disk::noisy(300 * BLOCK, 0x51ED_0AB0)
        .with(first, &bad[..half])
        .with(second, &sound[..half])
        .with(near, &sound[half..]);
    let begins_at = |artifacts: &[Collected], at: usize| {
        let mut found = artifacts.iter();
        let found = found.find(|artifact| artifact.finding.extents[0].start.get() == at as u64);
        found.expect("a photograph begins there").clone()
    };

    let (artifacts, _) = scan(&disk.clone().into_bytes());
    let whole = begins_at(&artifacts, second);
    assert_eq!(whole.finding.confidence, Confidence::Reassembled);
    assert!(whole.bytes == sound, "all of the one that is sound");
    let part = begins_at(&artifacts, first);
    assert_eq!(part.finding.confidence, Confidence::PartialOrThumbnail);
    assert!(part.bytes == bad[..half], "its first piece and no more");

    let (artifacts, _) = scan(&disk.with(far, &sound[half..]).into_bytes());
    for (at, rest, image) in [(second, near, &sound), (first, far, &bad)] {
        let whole = begins_at(&artifacts, at);
        assert!(whole.bytes == *image, "{at}");
        assert_eq!(whole.finding.extents[1].start.get(), rest as u64, "{at}");
    }
}

/// Two shots of one scene that were written in turns, each in two pieces and as
/// close as files are. The first piece of the second and the last of the first
/// have the right number of units together, so they are an image to every decoder.
struct InTurns {
    shots: [Vec<u8>; 2],
    glued: Vec<u8>,
    /// Where that begins, and where the piece behind it does.
    at: usize,
    last: usize,
    disk: Vec<u8>,
}

impl InTurns {
    const BLOCK: usize = carve::BLOCK_BYTES;

    /// The camera `moved` in between, and both were cut behind `held` blocks.
    fn of(camera: images::Camera, moved: (usize, usize), held: usize) -> Self {
        let shot =
            |moved| camera.picture_moved((1024, 768), "2008:07:12 15:30:00", 0x5C0E_0000, moved);
        let shots = [shot((0, 0)), shot(moved)];
        let held = held * Self::BLOCK;
        let pieces = [&shots[0], &shots[1]].map(|shot| shot.split_at(held));
        let glued = [pieces[1].0, pieces[0].1].concat();
        let len = glued.len() as u64;
        let (src, start) = (&mut Cursor::new(&glued), ByteOffset::new(0));
        let verdict = carve::jpeg::validate(src, start, len, &mut Scratch::new());
        assert_eq!(verdict.expect("memory"), Verdict::Whole(len));

        let at = 4 * Self::BLOCK + held;
        let last = (at + glued.len()).next_multiple_of(Self::BLOCK);
        let disk = images::Disk::noisy(200 * Self::BLOCK, 0x51ED_0AB2)
            .with(at - held, pieces[0].0)
            .with(at, &glued)
            .with(last, pieces[1].1)
            .into_bytes();
        Self {
            shots,
            glued,
            at,
            last,
            disk,
        }
    }
}

/// Files that are written at the same time lie in turns. What two of them are
/// together is no photograph, and both come back.
#[test]
fn photographs_that_were_written_in_turns_are_not_glued_together() {
    for (camera, moved, held) in [
        (images::Camera::COMPACT, (6, 1), 15),
        (images::Camera::PHONE, (2, 0), 33),
    ] {
        let turns = InTurns::of(camera, moved, held);
        let tier_of = |artifacts: &[Collected], image: &[u8]| {
            let mut found = artifacts.iter();
            let found = found.find(|artifact| artifact.bytes == image);
            found.map(|found| found.finding.confidence)
        };

        let (artifacts, report) = scan(&turns.disk);
        for shot in &turns.shots {
            assert_eq!(tier_of(&artifacts, shot), Some(Confidence::Reassembled));
        }
        assert_eq!(tier_of(&artifacts, &turns.glued), None);
        assert_eq!(report.coverage.reassembled, 2);

        // The second one has lost its end. The first is whole all the same, so
        // what lay as one has no more than its first piece.
        let mut disk = turns.disk.clone();
        disk.truncate(turns.last);
        let (artifacts, _) = scan(&disk);
        let [first, second] = &turns.shots;
        assert_eq!(tier_of(&artifacts, first), Some(Confidence::Reassembled));
        assert_eq!(tier_of(&artifacts, &turns.glued), None);
        let part = &second[..held * InTurns::BLOCK];
        let tier = tier_of(&artifacts, part);
        assert_eq!(tier, Some(Confidence::PartialOrThumbnail));
    }
}

/// The pixels say of a whole photograph now and then that it breaks. So one of
/// which they do stays what it is until something else goes on there, and the
/// record says where they do.
#[test]
fn a_photograph_whose_pixels_are_torn_is_reported_as_it_lies() {
    let held = 33;
    let turns = InTurns::of(images::Camera::PHONE, (2, 0), held);
    let stages = Stages {
        reassembly: false,
        ..Stages::default()
    };
    let builder = ScanConfig::builder().chunk_bytes(CHUNK).min_long_side(0);
    let not_searched = builder.stages(stages).build().expect("valid");
    let alone = images::Disk::noisy(200 * InTurns::BLOCK, 0x51ED_0AB3).with(turns.at, &turns.glued);
    for (disk, config) in [
        (alone.into_bytes(), config(1)),
        (turns.disk.clone(), not_searched),
    ] {
        let (artifacts, report) = scan_with(&disk, config);

        let mut found = artifacts.iter();
        let found = found.find(|artifact| artifact.finding.start().get() == turns.at as u64);
        let found = found.expect("the photograph");
        assert!(found.bytes == turns.glued, "all of it");
        assert_eq!(found.finding.confidence, Confidence::ContiguousCarve);
        // Only the other one is reported by its beginning. And as long as nobody
        // looked, this one can still be the piece of something.
        let is_searched = report.coverage.reassembly_attempted > 0;
        assert_eq!(report.coverage.partial_prefixes, u64::from(!is_searched));
        let left: Spans = report
            .leftovers
            .expect("it was swept")
            .into_iter()
            .collect();
        assert_eq!(left.overlaps(found.finding.extents[0]), !is_searched);
        let mut broken = report.fragmentation.iter();
        let broken = broken.find(|broken| broken.start.get() == turns.at as u64);
        let break_at = broken.expect("it is on record").break_at;
        assert_eq!(break_at.get(), (turns.at + held * InTurns::BLOCK) as u64);
    }
}

/// Cancels the run once reassembly has gone as many steps as it says.
struct CancelAtStep {
    session: ScanSession,
    step: u64,
}

impl ProgressSink for CancelAtStep {
    fn emit(&self, event: ScanEvent) {
        let done = match event {
            ScanEvent::StageStarted {
                stage: Stage::Reassembly,
                ..
            } => 0,
            ScanEvent::StageProgress {
                stage: Stage::Reassembly,
                done,
                ..
            } => done,
            _ => return,
        };
        if done >= self.step {
            self.session.cancel();
        }
    }
}

/// Wherever a search is stopped, all that was whole before it is reported still:
/// as it lies, or as what the photographs have of it that it belongs to.
#[test]
fn a_search_that_is_stopped_loses_nothing_that_was_whole() {
    let turns = InTurns::of(images::Camera::COMPACT, (6, 1), 15);
    let builder = ScanConfig::builder().chunk_bytes(CHUNK).min_long_side(0);
    let one = builder.workers(NonZeroUsize::MIN).reassembly_budget(None);
    let config = one.build().expect("valid");
    let whole = turns.at as u64..(turns.at + turns.glued.len()) as u64;
    let mut as_it_lay = Vec::new();
    for step in 0..=4 {
        let session = ScanSession::new(config.clone());
        let cancel = CancelAtStep {
            session: session.clone(),
            step,
        };
        let medium = Medium::new(views(&turns.disk, 1), turns.disk.len() as u64);
        let mut sink = Collector::new();
        let report = session.start(medium.expect("medium"), &mut sink, &cancel);
        assert_eq!(report.expect("scan").state, RunState::Cancelled, "{step}");

        let extents = sink.artifacts().iter();
        let extents = extents.flat_map(|artifact| &*artifact.finding.extents);
        let reported: Spans = extents.copied().collect();
        let end = reported.next_uncovered(whole.start);
        assert!(end >= whole.end, "step {step}: {end} of {whole:?}");
        let mut images = sink.artifacts().iter();
        let found = images.find(|artifact| artifact.bytes == turns.glued);
        let tier = found.map(|found| found.finding.confidence);
        assert!(tier.is_none_or(|tier| tier == Confidence::ContiguousCarve));
        as_it_lay.push(tier.is_some());
    }
    assert!(as_it_lay.contains(&true) && as_it_lay.contains(&false));
}

/// What was written over the middle of a photograph took neither its end from it nor
/// its name. The file is the one that anybody can make of what the record says.
#[test]
fn a_photograph_whose_middle_is_gone_comes_back_with_its_end_and_its_name() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let photograph =
        images::Camera::COMPACT.picture((1024, 768), "2008:07:12 15:30:00", 0x000A_0001);
    let gone = 10 * BLOCK..30 * BLOCK;
    let mut card = volumes::FatVolume::fat32(4 << 20, BLOCK);
    let file = card.write(volumes::FatVolume::ROOT, "holiday.jpg", &photograph);
    card.delete(&file);
    let at = file.plan.parts[0].0;
    let mut disk = card.into_bytes();
    let written = images::Disk::noisy(gone.len(), 0x51ED_0AB4).into_bytes();
    disk[at + gone.start..at + gone.end].copy_from_slice(&written);

    let (artifacts, report) = scan(&disk);
    let photographs = artifacts.iter();
    let mut found = photographs.filter(|found| found.finding.parent.is_none());
    let (Some(rebuilt), None) = (found.next(), found.next()) else {
        panic!("one photograph, not {artifacts:?}");
    };
    let finding = &rebuilt.finding;
    assert_eq!(finding.confidence, Confidence::Rebuilt);
    assert_eq!(finding.stage, Stage::Reassembly);
    assert_eq!(finding.name.as_deref(), Some("holiday.jpg"));
    assert_eq!(finding.declared_size, Some(photograph.len() as u64));
    let [beginning, end] = &*finding.extents else {
        panic!("two parts, not {:?}", finding.extents);
    };
    let ends = |extent: &ByteRange| extent.end_saturating().get();
    assert_eq!(beginning.start.get(), at as u64);
    assert!(ends(beginning) <= (at + gone.start) as u64);
    assert!(end.start.get() >= (at + gone.end) as u64);
    assert_eq!(ends(end), (at + photograph.len()) as u64);

    let data = [beginning, end].map(|extent| {
        let [start, end] = [extent.start.get(), ends(extent)];
        &disk[usize::try_from(start).expect("a start")..usize::try_from(end).expect("an end")]
    });
    let (data, scratch) = (data.concat(), &mut Scratch::new());
    let made = compose(
        None,
        &data,
        &finding.extents,
        &finding.resume_points,
        scratch,
    );
    let made = made.expect("a photograph").bytes;
    assert!(made == rebuilt.bytes, "the file is made of something else");
    let (src, len) = (&mut Cursor::new(&rebuilt.bytes), rebuilt.bytes.len() as u64);
    let verdict = carve::validate(Format::Jpeg, src, ByteOffset::new(0), len, scratch);
    assert_eq!(verdict.expect("memory"), Verdict::Whole(len));

    let coverage = &report.coverage;
    assert_eq!((coverage.rebuilt, coverage.partial_prefixes), (1, 0));
    assert_eq!(report.lost_files, [], "it is no file that is missing");
}

/// Years of small writes left holes all over a photograph. All that lies between them is in
/// the one file that comes back, and none of it is a picture besides.
#[test]
fn a_photograph_with_several_holes_is_one_file_of_all_its_parts() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let photograph =
        images::Camera::COMPACT.picture((1024, 768), "2008:07:12 15:30:00", 0x000A_0002);
    let at = 4 * BLOCK;
    let mut disk = images::Disk::noisy(100 * BLOCK, 0x51ED_0AB5).with(at, &photograph);
    let holes = [10..16, 24..28, 40..42].map(|hole| hole.start * BLOCK..hole.end * BLOCK);
    for hole in &holes {
        let written = images::Disk::noisy(hole.len(), hole.start as u64).into_bytes();
        disk = disk.with(at + hole.start, &written);
    }
    let disk = disk.into_bytes();

    let (artifacts, report) = scan(&disk);
    let photographs = artifacts.iter();
    let mut found = photographs.filter(|found| found.finding.parent.is_none());
    let (Some(rebuilt), None) = (found.next(), found.next()) else {
        panic!("one photograph, not {artifacts:?}");
    };
    let finding = &rebuilt.finding;
    assert_eq!(finding.confidence, Confidence::Rebuilt);
    assert_eq!((report.coverage.rebuilt, report.coverage.grafted), (1, 0));
    let parts = finding.resume_points.iter().map(|rest| rest.extent);
    assert_eq!(parts.collect::<Vec<_>>(), [1, 2, 3], "{finding:?}");

    let [first, second, third] = &holes;
    let left = [
        first.end..second.start,
        second.end..third.start,
        third.end..photograph.len(),
    ];
    let mut data = Vec::new();
    for (extent, left) in finding
        .extents
        .iter()
        .zip(iter::once(&(0..first.start)).chain(&left))
    {
        let [start, end] = [extent.start, extent.end_saturating()]
            .map(|end| usize::try_from(end.get()).expect("a place in memory") - at);
        assert!(
            left.start <= start && end <= left.end,
            "{extent} of {left:?}"
        );
        assert!((end - start) * 10 >= left.len() * 7, "{extent} of {left:?}");
        data.extend_from_slice(&disk[at + start..at + end]);
    }
    let scratch = &mut Scratch::new();
    let made = compose(
        None,
        &data,
        &finding.extents,
        &finding.resume_points,
        scratch,
    );
    let is_same = made.expect("a photograph").bytes == rebuilt.bytes;
    assert!(is_same, "the parts make another file: {finding:?}");
}

/// Of two shots of a scene one was written over the middle of the other, and then its
/// own middle was. Either thumbnail shows the end that is left, and by the bytes in
/// between it could be of either. It is that of the nearer one.
#[test]
fn an_end_is_that_of_the_photograph_nearest_to_it() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let camera = images::Camera::COMPACT;
    let shot = |moved| camera.picture_moved((1024, 768), "2008:07:12 15:30:00", 0x000A_0001, moved);
    let (first, second) = (shot((0, 0)), shot((3, 2)));
    let gone = 12..36;
    let (one, other) = (4 * BLOCK, 12 * BLOCK);
    let disk = images::Disk::noisy(100 * BLOCK, 0x51ED_0AB6)
        .with(one, &first[..other - one])
        .with(other, &second[..gone.start * BLOCK])
        .with(other + gone.end * BLOCK, &second[gone.end * BLOCK..])
        .into_bytes();

    let (artifacts, _) = scan(&disk);
    let whose = |start: usize| {
        let photographs = artifacts.iter().map(|artifact| &artifact.finding);
        let mut its = photographs.filter(|found| found.extents[0].start.get() == start as u64);
        its.next().expect("a part of the photograph")
    };
    assert_eq!(whose(one).confidence, Confidence::PartialOrThumbnail);
    assert_eq!(whose(one).length(), (other - one) as u64);
    let nearest = whose(other);
    assert_eq!(nearest.confidence, Confidence::Rebuilt);
    let end = nearest.extents[1].end_saturating().get();
    assert_eq!(end, (other + second.len()) as u64);
}

/// A piece without a header is read with that of another photograph of its coding, or with
/// what nearly all cameras write when there is none. The file says whose header that is, and
/// is the one that anybody can make of the bytes that it names.
#[test]
fn a_photograph_whose_beginning_is_gone_is_shown_with_the_header_of_another() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    const GONE: usize = 20 * BLOCK;
    let of =
        |camera: images::Camera, seed| camera.picture((1280, 960), "2008:07:12 15:30:00", seed);
    let whole = of(images::Camera::COMPACT, 0x000A_0011);
    let same = of(images::Camera::COMPACT, 0x000A_0012);
    // A decoder reads the data of either as that of the other.
    let another = of(images::Camera::TURNED, 0x000A_0013);
    let [whole_at, same_at, another_at] = [4 * BLOCK, 220 * BLOCK, 440 * BLOCK];
    let disk = images::Disk::noisy(660 * BLOCK, 0x51ED_0AB8)
        .with(whole_at, &whole)
        .with(same_at, &same[GONE..])
        .with(another_at, &another[GONE..])
        .into_bytes();

    let (artifacts, report) = scan(&disk);
    let pieces = artifacts.iter();
    let pieces = pieces.filter(|found| found.finding.confidence == Confidence::Grafted);
    let pieces: Vec<&Collected> = pieces.collect();
    assert_eq!((report.coverage.grafted, pieces.len()), (2, 2));
    for (at, left, by) in [
        (same_at, same.len() - GONE, Some(whole_at as u64)),
        (another_at, another.len() - GONE, None),
    ] {
        let lies = |piece: &&&Collected| (at..at + left).contains(&start_of(piece));
        let piece = pieces.iter().find(lies).expect("a piece of it");
        let (finding, start) = (&piece.finding, start_of(piece));
        let end = start + usize::try_from(finding.length()).expect("a length");
        assert!(end <= at + left && (end - start) * 10 >= left * 9);
        let lent = finding.donated_header.as_ref().expect("a header");
        assert_eq!(lent.donor.map(ByteOffset::get), by);
        assert_eq!((finding.stage, &finding.name), (Stage::Reassembly, &None));

        let (header, scratch) = (Some(&*lent.bytes), &mut Scratch::new());
        let (extents, rests) = (&finding.extents, &finding.resume_points);
        let made = compose(header, &disk[start..end], extents, rests, scratch);
        assert!(made.expect("a picture").bytes == piece.bytes, "{at}");
        let (src, len) = (&mut Cursor::new(&piece.bytes), piece.bytes.len() as u64);
        let verdict = carve::validate(Format::Jpeg, src, ByteOffset::new(0), len, scratch);
        assert_eq!(verdict.expect("memory"), Verdict::Whole(len));
    }
}

/// Where the first byte of what was `found` lies.
fn start_of(found: &Collected) -> usize {
    usize::try_from(found.finding.extents[0].start.get()).expect("a place in memory")
}

/// Of a camera like no other neither what the medium has nor what is common reads the data.
/// A photograph that was kept elsewhere does.
#[test]
fn a_photograph_that_is_given_lends_its_header() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let camera = images::Camera::UNCOMMON;
    let photograph = |seed| camera.picture((1024, 768), "2008:07:12 15:30:00", seed);
    let (lost, given) = (photograph(0x000A_0014), photograph(0x000A_0015));
    let disk = images::Disk::noisy(100 * BLOCK, 0x51ED_0AB9)
        .with(20 * BLOCK, &lost[5 * BLOCK..])
        .into_bytes();

    let (artifacts, report) = scan(&disk);
    assert!(artifacts.is_empty(), "{artifacts:?}");
    let left = report.leftovers.as_deref().unwrap_or_default();
    assert!(!left.is_empty(), "and it is known that something is there");

    let lender = HeaderDonor::from_reference(&given).expect("a header");
    let builder = ScanConfig::builder().chunk_bytes(CHUNK).min_long_side(0);
    let config = builder.reference(lender).build().expect("valid");
    let (artifacts, report) = scan_with(&disk, config);
    let [piece] = &*artifacts else {
        panic!("one piece, not {artifacts:?}");
    };
    assert_eq!(report.coverage.grafted, 1);
    assert_eq!(piece.finding.confidence, Confidence::Grafted);
    let header = piece.finding.donated_header.as_ref().expect("a header");
    assert_eq!(header.donor, None, "it is not on the medium");
    let held = (lost.len() - 5 * BLOCK) as u64;
    assert!(piece.finding.length() * 10 >= held * 9);
}

/// Cameras write what reads the data at the end of the header. What is left of one says how
/// large the picture is and where all of it belongs.
#[test]
fn a_photograph_without_the_front_of_its_header_comes_back_with_all_of_its_picture() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let camera = images::Camera::COMPACT;
    let photograph = camera.picture((1024, 768), "2008:07:12 15:30:00", 0x000A_0016);
    let at = 20 * BLOCK;
    let disk = images::Disk::noisy(100 * BLOCK, 0x51ED_0ABA)
        .with(at + BLOCK, &photograph[BLOCK..])
        .into_bytes();

    let (artifacts, report) = scan(&disk);
    let rebuilt = artifacts.iter();
    let mut rebuilt = rebuilt.filter(|found| found.finding.confidence == Confidence::Rebuilt);
    let (Some(found), None) = (rebuilt.next(), rebuilt.next()) else {
        panic!("one photograph, not {artifacts:?}");
    };
    assert_eq!((report.coverage.rebuilt, report.coverage.grafted), (1, 0));
    let end = found.finding.extents[0].end_saturating().get();
    assert_eq!(end, (at + photograph.len()) as u64);
    let [found, taken] = [&found.bytes, &photograph].map(|image| decode_rgba(Format::Jpeg, image));
    assert!(found.is_some() && found == taken, "another picture");
}

/// A row or two at the top of a grey picture is not worth a file, and more is.
#[test]
fn a_part_of_a_photograph_is_reported_when_it_shows_something() {
    const BLOCK: usize = carve::BLOCK_BYTES;
    let photo = images::Camera::COMPACT.picture((1600, 1200), "2008:07:12 15:30:00", 0x0432_3004);
    let blocks = photo.len() / BLOCK;
    let part_of = |held: usize| {
        let disk = images::Disk::noisy(200 * BLOCK, 0x51ED_0AB1)
            .with(4 * BLOCK, &photo[..held * BLOCK])
            .into_bytes();
        let (artifacts, report) = scan(&disk);
        assert_eq!(report.fragmentation.len(), 1, "it is known in any case");
        let photographs = artifacts.into_iter();
        let mut photographs = photographs
            .filter(|artifact| artifact.finding.extents[0].start.get() == 4 * BLOCK as u64);
        photographs.next().map(|part| part.bytes.len())
    };
    assert_eq!(part_of(blocks / 5), Some(blocks / 5 * BLOCK));
    assert_eq!(part_of(5), None, "of {blocks} blocks");
}

#[test]
fn a_medium_of_noise_costs_reassembly_nothing() {
    // False signatures are the common case on a used disk. None of them
    // decodes, so there is nothing to search for.
    let disk = images::Disk::noisy(CHUNK * 4, 0x2468_ACE0_1357_9BDF).into_bytes();

    let (artifacts, report) = scan_with(&disk, config(2));

    assert_eq!(artifacts, []);
    assert_eq!(report.coverage.reassembly_attempted, 0);
    assert!(report.coverage.ceilings.is_empty());
}

#[test]
fn a_recovered_photograph_carries_its_camera_and_date_into_the_report() {
    // Two pictures of one camera on one afternoon, and one of another camera
    // years before. Only what they say about themselves tells them apart. The
    // second is cut, and must still say when it was taken.
    let whole = images::Jpeg::new()
        .with_capture(
            "NIKON CORPORATION",
            "NIKON D80",
            "2009:07:14 16:22:05",
            (3872, 2592),
        )
        .with_entropy_bytes(4096)
        .build();
    let partial_source = images::photo_jpeg(1600, 1200, 0x0CA5_0000_0000_0003);
    let older = images::Jpeg::new()
        .with_capture(
            "Canon",
            "Canon PowerShot A590",
            "2003:01:02 08:00:00",
            (2048, 1536),
        )
        .with_entropy_bytes(4096)
        .build();

    let disk = images::Disk::noisy(3 * 1024 * 1024, 0x0DA7_E000_0000_0001)
        .with(64 * 1024, &whole)
        .with(512 * 1024, &partial_source[..partial_source.len() * 6 / 10])
        .with(2 * 1024 * 1024, &older)
        .into_bytes();

    let (artifacts, _) = scan_with(&disk, config(2));

    let nikon = artifacts
        .iter()
        .find(|artifact| artifact.capture.model.as_deref() == Some("NIKON D80"))
        .expect("the whole photograph must report its camera");
    assert_eq!(nikon.capture.taken.as_deref(), Some("2009:07:14 16:22:05"));
    assert_eq!(nikon.capture.pixels, Some((3872, 2592)));

    let canon = artifacts
        .iter()
        .find(|artifact| artifact.capture.make.as_deref() == Some("Canon"))
        .expect("the older photograph must report its camera");
    assert_eq!(canon.capture.taken.as_deref(), Some("2003:01:02 08:00:00"));

    // A photograph without EXIF records nothing rather than something invented.
    let partial = artifacts
        .iter()
        .find(|artifact| artifact.finding.confidence == Confidence::PartialOrThumbnail)
        .expect("the truncated photograph must come back as its decodable part");
    assert!(
        partial.capture.is_empty(),
        "nothing may be reported about a picture that recorded nothing: {:?}",
        partial.capture
    );
}

/// The names that deleted files come back with, each behind its folder, from a
/// volume that has `records`, with the same picture in each, and an index with
/// `names` for them, given as record and entry, of which those of the `removed`
/// records were taken out.
fn named_by_an_index(
    records: &[volumes::NtfsRecord],
    names: &[(u64, Vec<u8>)],
    removed: &[u64],
) -> Vec<(Option<String>, Option<String>)> {
    let jpeg = images::Jpeg::new().build();
    let mut volume = volumes::NtfsVolume::new(CHUNK * 6);
    for (record, at) in records.iter().zip((CHUNK * 2..).step_by(CHUNK / 2)) {
        let file = volumes::FilePlan::new("", at, jpeg.len()).with_content(jpeg.clone());
        let record = volume.store_content(record.clone(), &file);
        volume.add(record);
    }
    volume.write(20, &volumes::ntfs_index_buffer(names, removed));
    let (artifacts, _) = scan(&volume.into_bytes());
    let of_records = artifacts
        .iter()
        .filter(|artifact| artifact.finding.stage == Stage::Filesystem);
    let text = |text: Option<&str>| text.map(str::to_owned);
    of_records
        .map(|artifact| {
            let Finding { folder, name, .. } = &artifact.finding;
            (text(folder.as_deref()), text(name.as_deref()))
        })
        .collect()
}

#[test]
fn a_file_whose_record_lost_its_name_gets_the_one_its_folder_had_for_it() {
    // Linux takes the name out of the record of a file it deletes. The index of
    // the folder keeps the entry until another is written there.
    const MADE: u64 = volumes::NTFS_CREATED;
    let size = images::Jpeg::new().build().len() as u64;
    let nameless = || volumes::NtfsRecord::deleted("");
    let own = volumes::NTFS_FIRST_FILE;
    let name = |name, made, size| volumes::ntfs_file_name(name, made, size);
    let photo = || name("childhood.jpg", MADE, size);
    // The same file under another name, which it had since `changed`.
    let since = |mut entry: Vec<u8>, changed: u64| {
        entry[24..32].copy_from_slice(&changed.to_le_bytes());
        entry
    };
    let alias = |mut entry: Vec<u8>| {
        entry[65] = 2;
        entry
    };

    for (records, names, removed, expected) in [
        // By the number of the record, or by the times and the size when the entry
        // has lost its number.
        (
            vec![nameless()],
            vec![(own, photo())],
            vec![],
            Some("childhood.jpg"),
        ),
        (
            vec![nameless()],
            vec![(own, photo())],
            vec![own],
            Some("childhood.jpg"),
        ),
        // Of a file with another record, of one that had it before, or of another
        // size.
        (vec![nameless()], vec![(own + 5, photo())], vec![], None),
        (
            vec![nameless()],
            vec![(own, name("older.jpg", MADE - 1, size))],
            vec![],
            None,
        ),
        (
            vec![nameless()],
            vec![(own, name("other.jpg", MADE, size + 1))],
            vec![own],
            None,
        ),
        // Of a file made at the same moment.
        (
            vec![nameless(), volumes::NtfsRecord::live("copy.jpg")],
            vec![(own + 1, name("copy.jpg", MADE, size))],
            vec![],
            None,
        ),
        // It could be that of either.
        (
            vec![nameless(), nameless()],
            vec![(own, photo())],
            vec![own],
            None,
        ),
        // The last of the names it had, and never the alias of one.
        (
            vec![nameless()],
            vec![
                (own, since(photo(), MADE + 2)),
                (own, since(name("draft.jpg", MADE, size), MADE + 1)),
                (
                    own,
                    alias(since(name("CHILDH~1.JPG", MADE, size), MADE + 3)),
                ),
            ],
            vec![],
            Some("childhood.jpg"),
        ),
        // What the record itself says is better evidence.
        (
            vec![volumes::NtfsRecord::deleted("own.jpg")],
            vec![(own, photo())],
            vec![],
            Some("own.jpg"),
        ),
    ] {
        let found = named_by_an_index(&records, &names, &removed);

        // Two with the same content are one artifact. All are in the root.
        let folder = expected.map(|_| "/".to_owned());
        let expected = expected.map(str::to_owned);
        assert_eq!(found, [(folder, expected)], "{names:?}");
    }
}

#[test]
fn a_file_that_an_index_names_is_in_the_folder_that_had_the_index() {
    // The records of both folders are gone, but not the index of the root, which
    // names the outer one, and that of the outer one, which names the inner one.
    const MADE: u64 = volumes::NTFS_CREATED;
    let jpeg = images::Jpeg::new().build();
    let [root, photos, year] = [5, 40, 41].map(|number| volumes::ntfs_reference(number, 1));
    let mut photo = volumes::ntfs_file_name("childhood.jpg", MADE, jpeg.len() as u64);
    photo[..8].copy_from_slice(&year.to_le_bytes());
    photo[24..32].copy_from_slice(&(MADE + 1).to_le_bytes());
    let photo = (volumes::NTFS_FIRST_FILE, photo);
    let outer = (
        40,
        volumes::ntfs_folder_name(root, "Photos", MADE - 9..MADE + 9),
    );
    let inner = (
        41,
        volumes::ntfs_folder_name(photos, "2008", MADE - 5..MADE + 5),
    );
    // An index of a volume that was gone before the picture was made.
    let before = (
        41,
        volumes::ntfs_folder_name(root, "Windows", MADE - 90..MADE - 50),
    );
    for (indexes, expected) in [
        (vec![&photo, &before, &inner, &outer], Some("/Photos/2008")),
        (vec![&photo, &before, &inner], Some("2008")),
        (vec![&photo, &before], None),
    ] {
        let mut volume = volumes::NtfsVolume::new(CHUNK * 6);
        let file = volumes::FilePlan::new("", CHUNK * 2, jpeg.len());
        let file = file.with_content(jpeg.clone());
        let record = volume.store_content(volumes::NtfsRecord::deleted(""), &file);
        volume.add(record);
        for (cluster, entry) in (20..).zip(indexes) {
            volume.write(
                cluster,
                &volumes::ntfs_index_buffer(slice::from_ref(entry), &[]),
            );
        }

        let (artifacts, _) = scan(&volume.into_bytes());

        let [only] = artifacts.as_slice() else {
            panic!("one picture, got {}", artifacts.len());
        };
        assert_eq!(only.finding.name.as_deref(), Some("childhood.jpg"));
        assert_eq!(only.finding.folder.as_deref(), expected);
    }
}

#[test]
fn a_picture_that_cannot_be_decoded_is_still_measured_by_its_frame() {
    let small = images::Jpeg::new().without_tables().build();
    let disk = images::Disk::filled(CHUNK * 4)
        .with(64 * 1024, &small)
        .into_bytes();

    let (kept, report) = scan_with(&disk, config(2));
    assert_eq!(kept.len(), 1, "with no floor the artifact is written");
    assert_eq!(report.coverage.omitted_assets, 0);

    let floored = ScanConfig::builder()
        .workers(NonZeroUsize::new(2).expect("at least one worker"))
        .chunk_bytes(CHUNK)
        .min_long_side(argos_engine::DEFAULT_MIN_LONG_SIDE)
        .build()
        .expect("valid configuration");
    let (written, report) = scan_with(&disk, floored);
    assert!(
        written.is_empty(),
        "a frame smaller than the floor stays out of the directory: {written:?}"
    );
    assert_eq!(
        report.coverage.omitted_assets, 1,
        "and is recorded as omitted rather than dropped, so the manifest still \
         locates its bytes"
    );
}

#[test]
fn an_artifact_is_read_off_the_medium_once_after_it_is_found() {
    // The results do not show how often a scan read the medium, and on a
    // spinning disk that is most of what it costs.
    let mut disk = images::Disk::noisy(4 * 1024 * 1024, 0x51ED_0AB7);
    for n in 0..8_usize {
        // Distinct, or deduplication by content hash collapses them into one.
        let photo = images::photo_jpeg(640, 480, 0x51 + n as u64);
        disk = disk.with(256 * 1024 * (n + 1), &photo);
    }
    let image = disk.into_bytes();

    let config = ScanConfig::builder()
        .workers(NonZeroUsize::new(1).expect("at least one worker"))
        .chunk_bytes(CHUNK)
        .min_long_side(0)
        // Making one takes the picture decoded, and must not take another read.
        .previews(true)
        .build()
        .expect("valid configuration");
    let tally = argos_engine::fixture::ReadCounter::default();
    let medium = Medium::new(
        vec![tally.counting(Cursor::new(image.clone()))],
        image.len() as u64,
    )
    .expect("medium");
    let mut sink = Collector::new();
    let report = ScanSession::new(config)
        .start(medium, &mut sink, &Discard)
        .expect("scan");

    assert_eq!(report.artifacts, 8);
    let stored: u64 = sink
        .artifacts()
        .iter()
        .map(|artifact| artifact.bytes.len() as u64)
        .sum();

    // Bytes read beyond the one sweep, for each byte recovered. Validation
    // reads the blocks of every candidate, and the writing its bytes once more.
    // As each of these is smaller than a block, that is 3.6 here. One more pass
    // over the artifacts would exceed 4.
    #[expect(
        clippy::cast_precision_loss,
        reason = "a read-volume ratio does not need more than f64 precision"
    )]
    let beyond = (tally.bytes() - image.len() as u64) as f64 / stored as f64;
    assert!(
        beyond < 4.0,
        "the scan read {beyond:.1} times each recovered byte beyond its sweep of the \
         medium; a stage is reading artifacts it already has"
    );
}

#[test]
fn a_medium_that_answers_differently_the_second_time_ends_the_scan() {
    // An artifact too large to hold is read twice. A medium that gives other
    // bytes the second time cannot be trusted, so the run ends, and the sink
    // hears of it before it keeps them.
    let image = images::Jpeg::new()
        .with_entropy_bytes(MAX_DECODE_BYTES / 8 * 9)
        .build();
    assert!(image.len() > MAX_DECODE_BYTES);
    let at = 64 * 1024;
    let disk: Arc<[u8]> = images::Disk::filled(image.len() + 2 * at)
        .with(at, &image)
        .into_bytes()
        .into();

    let scan = |changes: bool| {
        let writing = During::new(Stage::Report);
        let view = Changing {
            inner: Cursor::new(Arc::clone(&disk)),
            at: changes.then_some((at + image.len() / 2) as u64),
            writing: Arc::clone(&writing.now),
            seen: false,
        };
        let medium = Medium::new(vec![view], disk.len() as u64).expect("medium");
        let mut sink = Collector::new();
        let ended = ScanSession::new(config(1)).start(medium, &mut sink, &writing);
        (ended, sink)
    };

    let (steady, sink) = scan(false);
    assert_eq!(steady.expect("a steady medium").artifacts, 1);
    assert!(sink.artifacts()[0].bytes == image, "stored whole");

    let (changed, sink) = scan(true);
    let err = changed.expect_err("nothing read from this medium can be trusted");
    assert!(err.to_string().contains("different bytes"), "{err}");
    assert!(sink.artifacts().is_empty(), "and nothing of it was kept");
}

/// A medium whose byte at `at` is another from the second time it is read while
/// artifacts are written.
struct Changing {
    inner: Cursor<Arc<[u8]>>,
    at: Option<u64>,
    writing: Arc<AtomicBool>,
    seen: bool,
}

impl Read for Changing {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let from = self.inner.position();
        let read = self.inner.read(buf)?;
        let hit = self
            .at
            .and_then(|at| usize::try_from(at.checked_sub(from)?).ok())
            .filter(|hit| *hit < read && self.writing.load(Ordering::Acquire));
        if let Some(hit) = hit
            && std::mem::replace(&mut self.seen, true)
        {
            buf[hit] ^= 1;
        }
        Ok(read)
    }
}

impl Seek for Changing {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}
