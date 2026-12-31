use std::fmt::Debug;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use argos_engine::carve::{self, Scratch, Verdict};
use argos_engine::finding::{ByteOffset, Confidence, Format, Stage};
use argos_engine::fixture::images::{Disk, Jpeg, noisy_png, photo_jpeg, png};
use argos_engine::fixture::volumes::{
    EXFAT_TABLE_AT, FAT_CLUSTER, FAT32_TABLE_AT, FatVolume, FilePlan, NtfsRecord, NtfsVolume,
    SECTOR, mbr,
};
use argos_engine::fixture::{self, Collected, Collector, NO_BAD_SECTORS, range, with_bytes};
use argos_engine::fs::{FsKind, Origin};
use argos_engine::store::Balance;
use argos_engine::{
    DEFAULT_MIN_LONG_SIDE, Discard, MIN_CHUNK_BYTES as CHUNK, Medium, ProgressSink, RunState,
    ScanConfig, ScanConfigBuilder, ScanEvent, ScanReport, ScanSession, Stages,
};

const ONLY_CARVING: Stages = Stages {
    filesystem: false,
    carving: true,
    reassembly: false,
};

fn config(workers: usize) -> ScanConfigBuilder {
    ScanConfig::builder()
        .workers(NonZeroUsize::new(workers).expect("at least one worker"))
        .chunk_bytes(CHUNK)
        .min_long_side(0)
}

fn scan(image: &[u8]) -> (Vec<Collected>, ScanReport) {
    scan_with(image, config(4))
}

fn scan_with(image: &[u8], config: ScanConfigBuilder) -> (Vec<Collected>, ScanReport) {
    scan_view(&Cursor::new(image), image.len(), config)
}

fn scan_view<V>(view: &V, len: usize, config: ScanConfigBuilder) -> (Vec<Collected>, ScanReport)
where
    V: Read + Seek + Send + Clone,
{
    let config = config.build().expect("a valid configuration");
    let (artifacts, report) = fixture::scan(view, len as u64, config);
    let coverage = &report.coverage;
    let balance = coverage.balance.as_ref().expect("a medium was swept");
    assert_eq!(total(balance), coverage.bytes_swept, "each byte once");
    (artifacts, report)
}

fn total(balance: &Balance) -> u64 {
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

fn session(config: ScanConfigBuilder) -> ScanSession {
    ScanSession::new(config.build().expect("a valid configuration"))
}

fn run<V: Read + Seek + Send>(
    session: &ScanSession,
    views: Vec<V>,
    len: usize,
    progress: &dyn ProgressSink,
) -> (Vec<Collected>, ScanReport) {
    let medium = Medium::new(views, len as u64).expect("at least one view");
    let mut sink = Collector::new();
    let report = session.start(medium, &mut sink, progress);
    (sink.artifacts().to_vec(), report.expect("a scan"))
}

struct OnEvent<F>(F);

impl<F: Fn(ScanEvent) + Send + Sync> ProgressSink for OnEvent<F> {
    fn emit(&self, event: ScanEvent) {
        self.0(event);
    }
}

fn flag_during(stage: Stage, flag: &AtomicBool) -> OnEvent<impl Fn(ScanEvent)> {
    OnEvent(move |event| {
        if let ScanEvent::StageStarted { stage: started, .. } = event {
            flag.store(started == stage, Ordering::Release);
        }
    })
}

#[derive(Clone)]
struct Intercepted<V, F> {
    inner: V,
    before_read: F,
}

impl<V: Read + Seek, F: Fn(&Range<u64>) -> io::Result<()>> Read for Intercepted<V, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let at = self.inner.stream_position()?;
        (self.before_read)(&(at..at.saturating_add(buf.len() as u64)))?;
        self.inner.read(buf)
    }
}

impl<V: Seek, F> Seek for Intercepted<V, F> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn overlap(one: &Range<u64>, other: &Range<u64>) -> bool {
    one.start < other.end && other.start < one.end
}

fn fail_if(is_bad_sector: bool) -> io::Result<()> {
    if is_bad_sector {
        return Err(io::Error::other("medium reports bad sector"));
    }
    Ok(())
}

const fn offset(at: usize) -> ByteOffset {
    ByteOffset::new(at as u64)
}

#[track_caller]
fn only<T: Debug>(found: &[T]) -> &T {
    let [one] = found else {
        panic!("exactly one, not {found:?}");
    };
    one
}

#[track_caller]
fn only_photograph(artifacts: &[Collected]) -> &Collected {
    let is_photograph = |found: &&Collected| found.finding.parent.is_none();
    let mut photographs = artifacts.iter().filter(is_photograph);
    match (photographs.next(), photographs.next()) {
        (Some(photograph), None) => photograph,
        _ => panic!("exactly one photograph, not {artifacts:?}"),
    }
}

#[track_caller]
fn find_by_name<'a>(artifacts: &'a [Collected], name: &str) -> &'a Collected {
    let found = artifacts
        .iter()
        .find(|found| found.finding.name.as_deref() == Some(name));
    found.unwrap_or_else(|| panic!("nothing is called {name}"))
}

fn find_by_start(artifacts: &[Collected], at: usize) -> Option<&Collected> {
    artifacts
        .iter()
        .find(|found| found.finding.start() == offset(at))
}

fn names_of(artifacts: &[Collected]) -> Vec<Option<&str>> {
    artifacts
        .iter()
        .map(|found| found.finding.name.as_deref())
        .collect()
}

fn lost_names(report: &ScanReport) -> Vec<&str> {
    report.lost_files.iter().map(|file| &*file.name).collect()
}

fn volumes_of(report: &ScanReport) -> Vec<(FsKind, Origin)> {
    report
        .volumes
        .iter()
        .map(|volume| (volume.kind, volume.origin))
        .collect()
}

fn without_grafted(mut artifacts: Vec<Collected>) -> Vec<Collected> {
    artifacts.retain(|found| found.finding.confidence != Confidence::Grafted);
    artifacts
}

fn position_in(image: &[u8], part: &[u8]) -> usize {
    image
        .windows(part.len())
        .position(|bytes| bytes == part)
        .expect("the part")
}

fn is_whole_jpeg(bytes: &[u8]) -> bool {
    let medium = &mut Cursor::new(bytes);
    let len = bytes.len() as u64;
    let verdict = carve::validate(Format::Jpeg, medium, offset(0), len, &mut Scratch::new());
    verdict.expect(NO_BAD_SECTORS) == Verdict::Whole(len)
}

const NTFS_PARTITION: u8 = 0x07;
const LINUX_PARTITION: u8 = 0x83;

fn resized(content: &[u8], len: usize) -> Vec<u8> {
    let mut content = content.to_vec();
    content.resize(len, 0x5A);
    content
}

fn partition_table(at: usize, len: usize, kind: u8) -> Vec<u8> {
    let sectors = |bytes: usize| u32::try_from(bytes / SECTOR).expect("a small disk");
    mbr(&[(sectors(at), sectors(len), kind)])
}

fn ntfs_with_live(len: usize, file: &FilePlan) -> Vec<u8> {
    let mut volume = NtfsVolume::new(len);
    volume.add_file(NtfsRecord::live(&file.name), file);
    volume.into_bytes()
}

const FIRST_PARTITION_BEFORE_VISTA: usize = 63 * SECTOR;
const CARD_BYTES: usize = 4 << 20;

fn cards() -> [(FsKind, FatVolume); 2] {
    [
        (FsKind::Fat32, FatVolume::fat32(CARD_BYTES, FAT_CLUSTER)),
        (FsKind::ExFat, FatVolume::exfat(CARD_BYTES, FAT_CLUSTER)),
    ]
}

fn without_boot_sectors(kind: FsKind, card: FatVolume) -> Vec<u8> {
    let first_table = match kind {
        FsKind::Fat32 => FAT32_TABLE_AT,
        _ => EXFAT_TABLE_AT,
    };
    let mut image = card.into_bytes();
    image[..first_table].fill(0);
    image
}

fn disk_with_card(card: &[u8]) -> Vec<u8> {
    let disk = Disk::zeroed(2 * CARD_BYTES).with(FIRST_PARTITION_BEFORE_VISTA, card);
    disk.into_bytes()
}

fn without_boot_sectors_or_root(kind: FsKind, card: FatVolume) -> Vec<u8> {
    let root = card.offset_of(FatVolume::ROOT);
    let mut image = without_boot_sectors(kind, card);
    image[root..root + FAT_CLUSTER].fill(0);
    image
}

fn disk_with_images(jpegs: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut disk = Disk::filled(4 * CHUNK);
    let mut planted = Vec::new();
    for index in 0..jpegs {
        let jpeg = Jpeg::new().with_entropy_bytes(64 + index * 7).build();
        disk = disk.with(CHUNK / 2 + index * CHUNK, &jpeg);
        planted.push(jpeg);
    }
    let png = png(9, 4);
    disk = disk.with(3 * CHUNK + 1024, &png);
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
            artifacts.iter().any(|got| got.bytes == *expected),
            "a planted image did not come back byte-identical"
        );
    }
    assert_eq!(report.state, RunState::Finished);
    assert_eq!(report.unreadable, []);
    assert_eq!(report.artifacts, planted.len() as u64);
}

#[test]
fn the_default_configuration_brings_back_a_photograph() {
    let photograph = photo_jpeg(320, 240, 0xC0FF_EE00);
    let disk = Disk::filled(2 * CHUNK).with(4096, &photograph).into_bytes();
    let one_view_for_all_workers = vec![Cursor::new(&disk)];

    let session = ScanSession::new(ScanConfig::default());
    let (artifacts, report) = run(&session, one_view_for_all_workers, disk.len(), &Discard);

    assert_eq!((report.state, report.artifacts), (RunState::Finished, 1));
    assert_eq!(artifacts[0].bytes, photograph);
}

#[test]
fn a_carved_artifact_is_reported_at_the_carving_tier_with_its_extents() {
    let jpeg = Jpeg::new().build();
    let at = CHUNK + 4096;

    let (artifacts, _) = scan(&Disk::filled(2 * CHUNK).with(at, &jpeg).into_bytes());

    let Collected { finding, bytes, .. } = only(&artifacts);
    assert_eq!(finding.format, Format::Jpeg);
    assert_eq!(finding.stage, Stage::Carve);
    assert_eq!(finding.confidence, Confidence::ContiguousCarve);
    assert_eq!(*finding.extents, [range(at, jpeg.len())]);
    assert_eq!(*bytes, jpeg);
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
fn two_runs_over_the_same_medium_produce_the_same_manifest() {
    let (image, _) = disk_with_images(3);

    let (first, _) = scan(&image);
    let (second, _) = scan(&image);

    assert_eq!(first, second);
}

#[test]
fn a_truncated_png_is_recorded_as_a_break_and_never_written_as_a_header() {
    const AT: usize = 8192;

    let png = noisy_png(96, 96, 0x2E7F_1B93);
    let first_half = &png[..png.len() / 2];
    assert!(first_half.len() > 1024, "more than the smallest prefix");

    let (artifacts, report) = scan(&Disk::filled(3 * CHUNK).with(AT, first_half).into_bytes());

    assert_eq!(artifacts, [], "nothing verified past the header");
    assert_eq!(report.coverage.partial_prefixes, 0, "{report:?}");
    let point = only(&report.fragmentation);
    assert_eq!(point.start, offset(AT));
    assert_eq!(point.format, Format::Png);
    assert_eq!(point.declared_size, Some((96, 96)));
}

#[test]
fn a_photograph_whose_tail_is_gone_comes_back_as_the_part_that_decodes() {
    const PHOTOGRAPH_AT: usize = 64 * 1024;
    const MAX_BYTES_OF_WHAT_FOLLOWS: usize = 64 * 1024;

    let first_60_percent = |image: &[u8]| image[..image.len() * 6 / 10].to_vec();
    let left = first_60_percent(&photo_jpeg(1600, 1200, 0x9E11_0000_0000_0007));
    let entry_of_a_thumbnail_cache = photo_jpeg(258, 258, 0x9E11_0000_0000_0009);
    let disk = Disk::noisy(3 << 20, 0x0FF1_CE00_0000_0001)
        .with(PHOTOGRAPH_AT, &left)
        .with(2 << 20, &first_60_percent(&entry_of_a_thumbnail_cache))
        .into_bytes();

    let (artifacts, report) = scan_with(&disk, config(2).min_long_side(DEFAULT_MIN_LONG_SIDE));

    let partials: Vec<_> = artifacts
        .iter()
        .filter(|found| found.finding.confidence == Confidence::PartialOrThumbnail)
        .collect();
    let partial = only(&partials);
    assert_eq!(partial.finding.start(), offset(PHOTOGRAPH_AT));
    let len = partial.bytes.len();
    let of_the_photograph = len.min(left.len());
    assert_eq!(
        partial.bytes[..of_the_photograph],
        left[..of_the_photograph],
        "the prefix must be the photograph's own bytes"
    );
    let expected = left.len() * 9 / 10..=left.len() + MAX_BYTES_OF_WHAT_FOLLOWS;
    assert!(expected.contains(&len), "{len} bytes of {}", left.len());
    assert_eq!(report.coverage.partial_prefixes, 1);
    assert_eq!(report.coverage.reassembly_skipped_small, 1, "the entry");
}

#[test]
fn a_corrupt_candidate_is_counted_and_never_reported() {
    let jpeg = Jpeg::new().build();
    let intact = png(32, 32);
    let survivor = png(16, 16);
    let without_its_picture = &jpeg[..256];
    let with_another_segment_length = with_bytes(&jpeg, 4, &[!jpeg[4]]);
    let with_a_header_its_checksum_denies = with_bytes(&intact, 20, &[!intact[20]]);
    let image = Disk::filled(4 * CHUNK)
        .with(4096, without_its_picture)
        .with(CHUNK, &with_another_segment_length)
        .with(2 * CHUNK, &with_a_header_its_checksum_denies)
        .with(3 * CHUNK, &survivor);

    let (artifacts, report) = scan(&image.into_bytes());

    assert_eq!(only(&artifacts).bytes, survivor, "it follows all of them");
    assert_eq!(report.rejected_candidates, 3);
}

#[test]
fn an_image_is_found_wherever_its_signature_falls() {
    const LEN: usize = 3 * CHUNK;
    const ON_NO_BOUNDARY: usize = 1_003;
    const ACROSS_AN_EDGE: usize = CHUNK - 3;
    const LAST_BYTE_OF_A_CHUNK: usize = 2 * CHUNK - 1;

    let jpeg = Jpeg::new().with_restart_interval(4).build();
    let like_the_beginning_of_another: [&[u8]; 3] = [&[], &[0xFF, 0xD8], &[0xFF, 0xD8, 0xFF, 0xD8]];
    for picture in [png(16, 16), jpeg] {
        let at_the_end = LEN - picture.len();
        for at in [
            ON_NO_BOUNDARY,
            ACROSS_AN_EDGE,
            LAST_BYTE_OF_A_CHUNK,
            at_the_end,
        ] {
            for before in like_the_beginning_of_another {
                let image = Disk::filled(LEN)
                    .with(at - before.len(), before)
                    .with(at, &picture);

                let (artifacts, _) = scan(&image.into_bytes());

                let case = format!("the picture at {at} behind {before:?}");
                assert_eq!(artifacts.len(), 1, "{case}");
                assert_eq!(artifacts[0].finding.start(), offset(at), "{case}");
                assert_eq!(artifacts[0].bytes, picture, "{case}");
            }
        }
    }
}

#[test]
fn a_medium_of_zeros_holds_nothing_to_find_or_to_reject() {
    let (artifacts, report) = scan(&vec![0; 2 * CHUNK]);

    assert_eq!(artifacts, []);
    assert_eq!(report.rejected_candidates, 0);
}

#[test]
fn restricting_the_range_restricts_what_is_found() {
    let jpeg = Jpeg::new().build();
    let image = Disk::filled(4 * CHUNK)
        .with(4096, &jpeg)
        .with(3 * CHUNK, &jpeg)
        .into_bytes();
    let config = config(2).range(offset(CHUNK)..).stages(ONLY_CARVING);

    let (artifacts, _) = scan_with(&image, config);

    assert_eq!(only(&artifacts).finding.start(), offset(3 * CHUNK));
}

#[test]
fn a_scan_that_covers_nothing_is_a_configuration_error() {
    let no_stages = Stages {
        filesystem: false,
        carving: false,
        reassembly: false,
    };
    let config = ScanConfig::builder().stages(no_stages).build();
    let err = config.expect_err("a scan with no stages must be refused");
    assert!(err.to_string().contains("finds nothing"));

    let no_views = Vec::<Cursor<Vec<u8>>>::new();
    let err = Medium::new(no_views, 4096).expect_err("a medium with no views cannot be read");
    assert!(err.to_string().contains("at least one"));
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

mod filesystem {
    use std::io::Cursor;
    use std::ops::Range;
    use std::slice;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use argos_engine::finding::{Confidence, Finding, Stage};
    use argos_engine::fixture::images::{
        Camera, Disk, Jpeg, noisy_png, photo_jpeg, photo_png, png_from_scanlines,
        with_appended_images, with_comment_aligning,
    };
    use argos_engine::fixture::volumes::{
        APFS_VOLUME, ApfsContainer, BTRFS_DATA_AT, BTRFS_FS_TREE, BTRFS_SECTOR, BtrfsVolume,
        EXT4_BLOCK, EXT4_DATA_AT, FAT_CLUSTER, FatFile, FatVolume, FilePlan, NTFS_CLUSTER,
        NTFS_CREATED, NTFS_DELETED, NTFS_FIRST_FILE, NTFS_ROOT, NtfsRecord, NtfsVolume, SECTOR,
        btrfs_volume, ext4_volume, mark_ext4_blocks_used, ntfs_file_name, ntfs_folder_name,
        ntfs_index_buffer, ntfs_reference, ntfs_volume, usn_deletion,
    };
    use argos_engine::fixture::{Collected, put, with_bytes};
    use argos_engine::store::{Ceiling, Coverage};
    use argos_engine::{RunState, Stages};

    use super::{
        CHUNK, Intercepted, config, fail_if, find_by_name, flag_during, is_whole_jpeg, lost_names,
        names_of, ntfs_with_live, offset, only, only_photograph, overlap, position_in, resized,
        run, scan, scan_with, session, without_grafted,
    };

    fn assert_comes_from_metadata(found: &Collected, file: &FilePlan) {
        let Collected { finding, bytes, .. } = found;
        assert_eq!(finding.name.as_deref(), Some(&*file.name));
        assert_eq!(finding.stage, Stage::Filesystem);
        assert_eq!(finding.confidence, Confidence::FsMetadata);
        assert!(finding.source_object.is_some(), "it says where that stands");
        assert_eq!(*bytes, file.content);
    }

    #[test]
    fn a_deleted_file_recovered_from_ntfs_keeps_its_name_and_beats_carving() {
        let file = FilePlan::holding("holiday.jpg", 128 * 1024, &Jpeg::new().build());
        let mut volume = NtfsVolume::new(6 * CHUNK);
        let number = volume.add_file(NtfsRecord::deleted(&file.name), &file);
        let deletion = usn_deletion(&file.name, number, NTFS_DELETED);
        let run = volume.write(20, &deletion);
        let journal = NtfsRecord::live("$UsnJrnl");
        volume.add(journal.stream("$J", &[run], deletion.len() as u64));

        let (artifacts, report) = scan(&volume.into_bytes());

        let recovered = only(&artifacts);
        assert_comes_from_metadata(recovered, &file);
        assert!(recovered.finding.timestamps.deleted.is_some());
        assert_eq!(report.coverage.journal_deletions, 1);
    }

    #[test]
    fn a_deleted_file_recovered_from_btrfs_keeps_its_name_and_beats_carving() {
        let file = FilePlan::holding("holiday.jpg", BTRFS_DATA_AT, &Jpeg::new().build());

        let (artifacts, _) = scan(&btrfs_volume(16 * CHUNK, &file));

        assert_comes_from_metadata(only(&artifacts), &file);
    }

    #[test]
    fn a_volume_whose_first_sector_was_overwritten_is_still_found_by_its_copy() {
        let file = FilePlan::holding("childhood.jpg", 128 * 1024, &Jpeg::new().build());
        let mut image = ntfs_volume(6 * CHUNK, &file);
        image[..SECTOR].fill(0);
        let copy = &image[image.len() - SECTOR..];
        assert_ne!(*copy, [0; SECTOR], "nothing else leads to the volume");

        let (artifacts, _) = scan(&image);

        assert_comes_from_metadata(only(&artifacts), &file);
    }

    #[test]
    fn a_fragmented_deleted_file_is_reassembled_from_its_extents_in_order() {
        let jpeg = photo_jpeg(320, 240, 0x51ED_2A11_0000_0002);
        let the_second_piece_lies_first = [
            (64 * NTFS_CLUSTER, NTFS_CLUSTER),
            (32 * NTFS_CLUSTER, jpeg.len() - NTFS_CLUSTER),
        ];
        let file =
            FilePlan::fragmented("split.jpg", &the_second_piece_lies_first).with_content(jpeg);

        let (artifacts, report) = scan(&ntfs_volume(8 * CHUNK, &file));

        let recovered = only(&artifacts);
        assert_comes_from_metadata(recovered, &file);
        assert_eq!(*recovered.finding.extents, file.extents());
        assert_eq!(report.fragmentation, [], "nothing is left to search for");
        assert_eq!(report.coverage.reassembly_attempted, 0);
        assert_eq!(report.rejected_candidates, 0);
    }

    #[test]
    fn a_picture_its_file_system_gave_back_is_not_carved_again_from_its_first_piece() {
        let photo = photo_jpeg(320, 240, 0x51ED_2A11_0000_0003);
        let another_that_ends_in_the_same_place = (NTFS_CLUSTER + 1..photo.len())
            .map(|at| with_bytes(&photo, at, &[photo[at] ^ 1]))
            .find(|another| is_whole_jpeg(another))
            .expect("a bit that changes nothing but the picture");
        let parts = [
            (32 * NTFS_CLUSTER, NTFS_CLUSTER),
            (64 * NTFS_CLUSTER, photo.len() - NTFS_CLUSTER),
        ];
        let file = FilePlan::fragmented("split.jpg", &parts).with_content(photo);
        let mut image = ntfs_volume(8 * CHUNK, &file);
        let behind_the_first_piece = 33 * NTFS_CLUSTER;
        let its_rest = &another_that_ends_in_the_same_place[NTFS_CLUSTER..];
        put(&mut image, behind_the_first_piece, its_rest);

        let (artifacts, report) = scan(&image);

        assert_eq!(only(&artifacts).bytes, file.content);
        assert_eq!(report.rejected_candidates, 0);
    }

    fn clear_high_half_of_first_cluster(image: &mut [u8], file: &FatFile) {
        const HIGH_HALF_AT: usize = 20;

        let short_entry = *file.entries.last().expect("an entry");
        put(image, short_entry + HIGH_HALF_AT, &[0; 2]);
    }

    #[test]
    fn photographs_deleted_from_a_card_come_back_whole_and_named() {
        const CARD_BYTES: usize = 40 << 20;
        const MORE_CLUSTERS_THAN_HALF_A_NUMBER_COUNTS: usize = 35 << 20;

        let photos = [5, 6].map(|seed| photo_jpeg(320, 240, seed));
        for (is_deleted_by_windows, mut card) in [
            (false, FatVolume::fat16(CARD_BYTES, 1024)),
            (true, FatVolume::fat32(CARD_BYTES, 512)),
            (false, FatVolume::exfat(CARD_BYTES, 512)),
        ] {
            let mut write = |name, content: &[u8]| card.write(FatVolume::ROOT, name, content);
            write(
                "long.mov",
                &vec![0; MORE_CLUSTERS_THAN_HALF_A_NUMBER_COUNTS],
            );
            let older = write("older.jpg", &[0; 3000]);
            let first = write("first.jpg", &photos[0]);
            card.delete(&older);
            let second = card.write(FatVolume::ROOT, "second.jpg", &photos[1]);
            assert_eq!(second.plan.parts.len(), 2, "it lies around the first");
            card.delete(&first);
            card.delete(&second);
            let mut image = card.into_bytes();
            if is_deleted_by_windows {
                for file in [&older, &first, &second] {
                    clear_high_half_of_first_cluster(&mut image, file);
                }
            }

            let (artifacts, report) = scan(&image);

            assert_eq!(artifacts.len(), 2);
            for (name, photo) in ["first.jpg", "second.jpg"].iter().zip(&photos) {
                assert_eq!(find_by_name(&artifacts, name).bytes, *photo, "{name}");
            }
            let Coverage {
                reassembly_attempted,
                metadata_unconfirmed,
                ..
            } = report.coverage;
            assert_eq!(reassembly_attempted, 0, "their directory says enough");
            assert_eq!(metadata_unconfirmed, 1, "the content of the older is gone");
        }
    }

    #[test]
    fn a_photograph_from_a_deleted_folder_has_its_own_name() {
        let photo = photo_jpeg(640, 480, 5);
        for mut card in [
            FatVolume::fat16(4 << 20, FAT_CLUSTER),
            FatVolume::fat32(4 << 20, FAT_CLUSTER),
            FatVolume::exfat(4 << 20, FAT_CLUSTER),
        ] {
            let trip = card.folder(FatVolume::ROOT, "trip", 1);
            let older_in_a_folder_that_exists =
                card.write(FatVolume::ROOT, "older.jpg", &[0x11; 3000]);
            card.write(FatVolume::ROOT, "still here.txt", &[0; 100]);
            card.delete(&older_in_a_folder_that_exists);
            let file = card.write(trip, "photo.jpg", &photo);
            assert_eq!(
                file.plan.offset(),
                older_in_a_folder_that_exists.plan.offset()
            );
            assert_eq!(file.plan.parts.len(), 2);
            card.delete(&file);
            card.delete_folder(trip);

            let (artifacts, report) = scan(&card.into_bytes());

            let found = only(&artifacts);
            assert_eq!(found.finding.name.as_deref(), Some("photo.jpg"));
            assert_eq!(found.bytes, photo);
            assert_eq!(report.coverage.metadata_unconfirmed, 1);
        }
    }

    #[test]
    fn a_camera_file_from_before_a_format_is_told_by_its_last_image() {
        let photos = [5, 6].map(|seed| photo_jpeg(640, 480, seed));
        let previews = [(320, 7), (160, 8)].map(|(width, seed)| photo_jpeg(width, 120, seed));
        let ends_with_an_image_it_lists = with_appended_images(&photos[0], &previews, 512);
        let ends_with_other_bytes = [&*photos[1], &[7; 900]].concat();
        let mut card = FatVolume::exfat(4 << 20, FAT_CLUSTER);
        for (name, content) in [
            ("listed.jpg", &ends_with_an_image_it_lists),
            ("trailed.jpg", &ends_with_other_bytes),
        ] {
            let folder = card.folder(FatVolume::ROOT, name, 1);
            card.write(folder, name, content);
        }

        let (artifacts, _) = scan(&card.reformatted(FAT_CLUSTER).into_bytes());

        assert_eq!(names_of(&artifacts), [Some("listed.jpg"), None]);
        assert_eq!(artifacts[0].bytes, ends_with_an_image_it_lists);
        assert_eq!(artifacts[1].bytes, photos[1]);
    }

    #[test]
    fn a_metadata_claim_the_medium_contradicts_is_counted_rather_than_reported() {
        let jpeg = Jpeg::new().with_entropy_bytes(4096).build();
        let file = FilePlan::holding("gone.jpg", 128 * 1024, &jpeg);
        let intact = ntfs_volume(6 * CHUNK, &file);
        let with_its_clusters_reused = with_bytes(&intact, file.offset(), &vec![0x5A; jpeg.len()]);

        let (_, before) = scan(&intact);
        let (_, after) = scan(&with_its_clusters_reused);

        assert_eq!(before.coverage.metadata_unconfirmed, 0);
        assert_eq!(lost_names(&before), [""; 0]);
        assert_eq!(after.coverage.metadata_unconfirmed, 1);
        assert_eq!(lost_names(&after), ["gone.jpg"]);
        let residue = after.coverage.attributed_residue;
        assert_eq!(residue, 0, "a record of the table of its volume is none");
    }

    #[test]
    fn metadata_pointing_at_bytes_that_are_not_an_image_yields_nothing() {
        let file = FilePlan::holding("stale.jpg", 128 * 1024, &[0x5A; 4096]);

        let (artifacts, report) = scan(&ntfs_volume(6 * CHUNK, &file));

        assert_eq!(artifacts, []);
        assert_eq!(report.state, RunState::Finished);
    }

    #[test]
    fn filesystem_metadata_whose_bytes_do_not_validate_drops_to_the_partial_tier() {
        let mut content = Jpeg::new().with_entropy_bytes(8192).build();
        content.truncate(content.len() - NTFS_CLUSTER);
        let parts = [
            (64 * NTFS_CLUSTER, NTFS_CLUSTER),
            (32 * NTFS_CLUSTER, content.len() - NTFS_CLUSTER),
        ];
        let file = FilePlan::fragmented("holed.jpg", &parts).with_content(content);

        let (artifacts, _) = scan(&ntfs_volume(8 * CHUNK, &file));

        let recovered = &find_by_name(&artifacts, "holed.jpg").finding;
        assert_eq!(recovered.confidence, Confidence::PartialOrThumbnail);
        assert!(
            recovered.declared_size.is_some(),
            "what the metadata claims"
        );
    }

    #[test]
    fn a_deleted_file_is_not_given_what_another_has_now() {
        let picture = Jpeg::new().with_entropy_bytes(6000).build();

        let now = FilePlan::holding("now.jpg", 40 * NTFS_CLUSTER, &picture);
        let before = NtfsRecord::deleted("before.jpg");
        let mut ntfs = NtfsVolume::new(6 * CHUNK);
        ntfs.add_file(NtfsRecord::live("now.jpg"), &now);
        ntfs.add(before.stream("", &[(40, 4)], 4 * NTFS_CLUSTER as u64));

        let before = FilePlan::new("before.jpg", EXT4_DATA_AT, 16 * EXT4_BLOCK);
        let mut ext4 = ext4_volume(6 * CHUNK, &before);
        put(&mut ext4, EXT4_DATA_AT, &picture);
        mark_ext4_blocks_used(&mut ext4, &[1..20, 64..72]);

        let before = FilePlan::new("before.jpg", BTRFS_DATA_AT, 4 * BTRFS_SECTOR);
        let now = FilePlan::holding("now.jpg", BTRFS_DATA_AT, &picture);
        let mut btrfs = BtrfsVolume::new(16 * CHUNK);
        let mut apfs = ApfsContainer::new(16 * CHUNK);
        for plan in [before, now] {
            let file = btrfs.add(&plan);
            btrfs.write(BTRFS_FS_TREE, &[&[&file]]);
            btrfs.commit();
            let file = apfs.add(&plan);
            apfs.write(APFS_VOLUME, &[&[&file]]);
            apfs.commit();
        }

        for image in [
            ntfs.into_bytes(),
            ext4,
            btrfs.into_bytes(),
            apfs.into_bytes(),
        ] {
            let (artifacts, report) = scan(&image);

            let found = only(&artifacts);
            assert_eq!(found.bytes, picture);
            assert_eq!(found.finding.name, None);
            assert_eq!(report.coverage.metadata_unconfirmed, 1);
        }
    }

    #[test]
    fn of_the_files_that_had_one_place_the_last_to_write_there_has_what_it_holds() {
        let picture = Jpeg::new().with_entropy_bytes(6000).build();
        let last = FilePlan::holding("last.jpg", 40 * NTFS_CLUSTER, &picture);
        for order in [["last.jpg", "before.jpg"], ["before.jpg", "last.jpg"]] {
            let mut volume = NtfsVolume::new(6 * CHUNK);
            for name in order {
                let record = NtfsRecord::deleted(name);
                match name {
                    "last.jpg" => volume.add_file(record, &last),
                    _ => volume.add(record.stream("", &[(40, 4)], 4 * NTFS_CLUSTER as u64)),
                };
            }

            let (artifacts, report) = scan(&volume.into_bytes());

            let found = only(&artifacts);
            assert_eq!(found.finding.name.as_deref(), Some("last.jpg"));
            assert_eq!(found.bytes, picture);
            assert_eq!(report.coverage.metadata_unconfirmed, 1);
        }
    }

    #[test]
    fn a_picture_in_blocks_that_were_only_given_away_is_still_whole() {
        let picture = Jpeg::new().with_entropy_bytes(6000).build();
        let with_other_bytes_behind = resized(&picture, 8 * EXT4_BLOCK);
        let with_an_image_behind =
            with_appended_images(&picture, &[Jpeg::new().build()], EXT4_BLOCK);
        for (content, kept) in [
            (&picture, &picture),
            (&with_other_bytes_behind, &picture),
            (&with_an_image_behind, &with_an_image_behind),
        ] {
            let file = FilePlan::holding("photo.jpg", EXT4_DATA_AT, content);
            let mut image = ext4_volume(6 * CHUNK, &file);
            let from_its_third_block = 66..72;
            mark_ext4_blocks_used(&mut image, &[1..20, from_its_third_block]);

            let (artifacts, _) = scan(&image);

            let found = only(&artifacts);
            assert_eq!(found.finding.name.as_deref(), Some("photo.jpg"));
            assert_eq!(found.bytes, *kept);
        }
    }

    #[test]
    fn a_deleted_file_ends_before_the_first_bytes_of_another() {
        let picture = photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
        let clusters = picture.len().div_ceil(NTFS_CLUSTER);
        let with_other_bytes_behind = resized(&picture, (clusters + 3) * NTFS_CLUSTER);
        let with_an_image_behind =
            with_appended_images(&picture, &[photo_jpeg(320, 240, 7)], NTFS_CLUSTER);
        let stops_a_decoder_at_once = vec![0xFF; NTFS_CLUSTER];
        let decodes_for_a_while = Disk::noisy(NTFS_CLUSTER, 7).into_bytes();
        for (content, kept, confidence, others_found) in [
            (picture, 3, Confidence::PartialOrThumbnail, 0),
            (with_an_image_behind, 3, Confidence::PartialOrThumbnail, 1),
            (
                with_other_bytes_behind,
                clusters + 1,
                Confidence::FsMetadata,
                0,
            ),
        ] {
            for other in [&stops_a_decoder_at_once, &decodes_for_a_while] {
                let file = FilePlan::holding("photo.jpg", 40 * NTFS_CLUSTER, &content);
                let other = FilePlan::holding("other", (40 + kept) * NTFS_CLUSTER, other);
                let mut volume = NtfsVolume::new(8 * CHUNK);
                volume.add_file(NtfsRecord::deleted("photo.jpg"), &file);
                volume.add_file(NtfsRecord::live("other"), &other);

                let (artifacts, _) = scan(&volume.into_bytes());

                let artifacts = without_grafted(artifacts);
                assert_eq!(artifacts.len(), 1 + others_found, "{artifacts:?}");
                let Collected { finding, bytes, .. } = &artifacts[0];
                assert_eq!(finding.name.as_deref(), Some("photo.jpg"));
                assert_eq!(finding.confidence, confidence);
                assert_eq!(finding.declared_size, Some(content.len() as u64));
                assert_eq!(*bytes, content[..kept * NTFS_CLUSTER]);
            }
        }
    }

    #[test]
    fn a_picture_that_did_not_go_on_as_assumed_is_put_together() {
        const ENTRY_BYTES: usize = 32;

        let mut card = FatVolume::fat32(4 << 20, FAT_CLUSTER);
        let gap = card.write(FatVolume::ROOT, "GAP", &[1; 3 * FAT_CLUSTER]);
        let between = card.write(FatVolume::ROOT, "BETWEEN", &[2; 4 * FAT_CLUSTER]);
        card.delete(&gap);
        let photo = photo_jpeg(640, 480, 5);
        let photo = card.write(FatVolume::ROOT, "a photograph.jpg", &photo);
        assert_eq!(photo.plan.parts.len(), 2, "it lies around the one between");
        card.delete(&between);
        card.delete(&photo);
        let mut image = card.into_bytes();
        let [entry, entry_given_out_again] = [&gap, &between].map(|file| file.entries[0]);
        image.copy_within(entry..entry + ENTRY_BYTES, entry_given_out_again);

        let (artifacts, _) = scan(&image);

        let found = only(&artifacts);
        let parts = &photo.plan.parts;
        assert!(found.bytes == photo.plan.content, "{found:?} of {parts:?}");
        assert_eq!(found.finding.confidence, Confidence::Reassembled);
        assert_eq!(found.finding.name.as_deref(), Some("a photograph.jpg"));
    }

    #[test]
    fn a_file_of_today_in_pieces_comes_back_from_what_its_volume_says() {
        let photo = Camera::COMPACT.picture((320, 240), "2019:01:02 03:04:05", 0x51ED);
        let first = photo.len() / 2 / NTFS_CLUSTER * NTFS_CLUSTER;
        let parts = [
            (300 * NTFS_CLUSTER, first),
            (40 * NTFS_CLUSTER, photo.len() - first),
        ];
        let file = FilePlan::fragmented("today.jpg", &parts).with_content(photo);

        let (artifacts, report) = scan(&ntfs_with_live(32 * CHUNK, &file));

        assert_comes_from_metadata(only_photograph(&artifacts), &file);
        assert_eq!(report.coverage.reassembly_attempted, 0);
        assert_eq!(report.lost_files, []);
    }

    fn scan_deleted_in_two_pieces(content: &[u8]) -> Vec<Collected> {
        let first = 2 * NTFS_CLUSTER;
        let parts = [
            (60 * NTFS_CLUSTER, first),
            (40 * NTFS_CLUSTER, content.len() - first),
        ];
        let file = FilePlan::fragmented("photo.jpg", &parts).with_content(content.to_vec());
        scan(&ntfs_volume(8 * CHUNK, &file)).0
    }

    #[test]
    fn a_deleted_file_ends_before_the_picture_of_one_that_left_no_metadata() {
        let photo = photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
        let screenshot_in_one_chunk = photo_png(300, 200, 0x51ED_2A11_0000_0004, usize::MAX);
        let others = [
            photo_jpeg(320, 240, 0x51ED_2A11_0000_0005),
            noisy_png(64, 64, 9),
        ];
        for picture in [&photo, &screenshot_in_one_chunk] {
            let in_the_middle = 3 * NTFS_CLUSTER;
            let behind_it = picture.len().next_multiple_of(NTFS_CLUSTER) + NTFS_CLUSTER;
            for at in [in_the_middle, behind_it] {
                for other in &others {
                    let other_and_more = resized(other, other.len() + NTFS_CLUSTER);
                    let content = [resized(picture, at), other_and_more].concat();

                    let artifacts = scan_deleted_in_two_pieces(&content);

                    assert_eq!(artifacts.len(), 2, "{artifacts:?}");
                    for artifact in artifacts {
                        let is_the_file = artifact.finding.name.is_some();
                        let expected = if is_the_file { &content[..at] } else { other };
                        assert_eq!(artifact.bytes, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn the_further_pictures_of_a_file_stay_in_it() {
        let picture = photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
        let preview = photo_jpeg(320, 240, 0x51ED_2A11_0000_0005);
        let shorter_than_a_cluster = Jpeg::new().build();
        let with_thumbnail = Jpeg::new()
            .with_exif_thumbnail(&shorter_than_a_cluster)
            .with_entropy_bytes(2 * NTFS_CLUSTER)
            .build();
        let thumbnail_at = position_in(&with_thumbnail, &shorter_than_a_cluster);
        let with_thumbnail_where_a_cluster_begins =
            with_comment_aligning(&with_thumbnail, thumbnail_at, NTFS_CLUSTER);
        for content in [
            with_appended_images(&picture, &[&preview], NTFS_CLUSTER),
            [&*picture, &preview].concat(),
            with_thumbnail_where_a_cluster_begins,
            shorter_than_a_cluster,
        ] {
            let content = resized(&content, content.len() + 2 * NTFS_CLUSTER);

            let artifacts = scan_deleted_in_two_pieces(&content);

            let whole = only_photograph(&artifacts);
            assert_eq!(whole.finding.name.as_deref(), Some("photo.jpg"));
            assert!(whole.bytes == content, "{artifacts:?}");
        }
    }

    #[test]
    fn two_files_that_share_their_first_bytes_both_come_back() {
        const SIDE: u32 = 128;
        const ROW_BYTES: usize = 1 + 3 * SIDE as usize;
        const UNFILTERED: u8 = 0;

        let mut rows = Disk::noisy(SIDE as usize * ROW_BYTES, 9).into_bytes();
        for row in rows.chunks_mut(ROW_BYTES) {
            row[0] = UNFILTERED;
        }
        let original = png_from_scanlines(SIDE, SIDE, &rows);
        *rows.last_mut().expect("a row") ^= 1;
        let changed = png_from_scanlines(SIDE, SIDE, &rows);
        assert_eq!(original[..NTFS_CLUSTER], changed[..NTFS_CLUSTER]);

        let mut volume = NtfsVolume::new(8 * CHUNK);
        let shared = volume.write(40, &original[..NTFS_CLUSTER]);
        let files = [("original.png", original, 41), ("changed.png", changed, 80)];
        for (created, (name, content, rest_at)) in (NTFS_CREATED..).zip(&files) {
            let rest = volume.write(*rest_at, &content[NTFS_CLUSTER..]);
            let record = NtfsRecord::deleted(name).created_at(created);
            volume.add(record.stream("", &[shared, rest], content.len() as u64));
        }

        let (artifacts, _) = scan(&volume.into_bytes());

        assert_eq!(artifacts.len(), 2, "{artifacts:?}");
        for (name, content, _) in files {
            assert_eq!(find_by_name(&artifacts, name).bytes, content);
        }
    }

    #[test]
    fn of_two_files_with_one_beginning_the_later_has_the_picture() {
        const SECOND: u64 = 10_000_000;

        let picture = photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
        let clusters = picture.len().div_ceil(NTFS_CLUSTER) + 4;
        let content = resized(&picture, clusters * NTFS_CLUSTER);
        let made_earlier = [("before.jpg", 0), ("after.jpg", 1)];
        let made_at_one_time = [("before.jpg", 0), ("after.jpg", 0)];
        let kept_its_time_when_it_came_from_another_disk = [("before.jpg", 1), ("after.jpg", 0)];
        for (created, are_deletions_on_record) in [
            (made_earlier, false),
            (made_at_one_time, true),
            (kept_its_time_when_it_came_from_another_disk, true),
        ] {
            let mut volume = NtfsVolume::new(8 * CHUNK);
            volume.write(40, &content);
            let mut journal = Vec::new();
            for (index, (name, created)) in (0..).zip(created) {
                let clusters = clusters as u64 - index;
                let record = NtfsRecord::deleted(name).created_at(NTFS_CREATED + created * SECOND);
                let size = clusters * NTFS_CLUSTER as u64;
                let number = volume.add(record.stream("", &[(40, clusters)], size));
                if are_deletions_on_record {
                    let deleted = NTFS_DELETED + index * SECOND;
                    journal.extend(usn_deletion(name, number, deleted));
                }
            }
            let run = volume.write(20, &journal);
            let record = NtfsRecord::live("$UsnJrnl");
            volume.add(record.stream("$J", &[run], journal.len() as u64));

            let (artifacts, report) = scan(&volume.into_bytes());

            let found = only(&artifacts);
            assert_eq!(found.finding.name.as_deref(), Some("after.jpg"));
            assert_eq!(found.bytes, content[..content.len() - NTFS_CLUSTER]);
            assert_eq!(report.coverage.metadata_unconfirmed, 1);
        }
    }

    #[test]
    fn a_picture_put_together_is_that_of_the_file_it_begins_with() {
        let picture = photo_jpeg(640, 480, 0x51ED_2A11_0000_0005);
        let (first_piece, second_piece) = picture.split_at(2 * NTFS_CLUSTER);
        let its_own_size = picture.len() as u64;
        let less_than_the_picture_has = its_own_size - 1;
        for (size, name) in [
            (its_own_size, Some("photo.jpg")),
            (less_than_the_picture_has, None),
        ] {
            let mut volume = NtfsVolume::new(8 * CHUNK);
            let only_run_on_record = volume.write(40, first_piece);
            volume.write(42, &vec![0xFF; 18 * NTFS_CLUSTER]);
            volume.write(60, second_piece);
            let record = NtfsRecord::deleted("photo.jpg");
            volume.add(record.stream("", &[only_run_on_record], size));

            let (artifacts, _) = scan(&volume.into_bytes());

            let Collected { finding, bytes, .. } = only(&artifacts);
            assert!(*bytes == picture, "other bytes");
            assert_eq!(finding.confidence, Confidence::Reassembled);
            assert_eq!(finding.name.as_deref(), name);
            assert_eq!(finding.declared_size, name.map(|_| size));
        }
    }

    const UNREAD_FILE_AT: usize = 2 * CHUNK;

    fn volume_with_other_bytes_called(name: &str) -> Vec<u8> {
        ntfs_volume(6 * CHUNK, &FilePlan::new(name, UNREAD_FILE_AT, 5_000))
    }

    fn reads_of_the_file(image: &[u8], stages: Stages, swept: usize) -> (u64, u64) {
        let is_recovering = AtomicBool::new(false);
        let reads = AtomicU64::new(0);
        let first_sector = UNREAD_FILE_AT as u64..(UNREAD_FILE_AT + SECTOR) as u64;
        let view = Intercepted {
            inner: Cursor::new(image),
            before_read: |read: &Range<u64>| {
                let is_of_the_file =
                    is_recovering.load(Ordering::Acquire) && overlap(read, &first_sector);
                reads.fetch_add(is_of_the_file.into(), Ordering::Release);
                fail_if(is_of_the_file)
            },
        };
        let progress = flag_during(Stage::Filesystem, &is_recovering);
        let config = config(1).stages(stages).range(..offset(swept));
        let (_, report) = run(&session(config), vec![view], image.len(), &progress);
        let unconfirmed = report.coverage.metadata_unconfirmed;
        (reads.load(Ordering::Acquire), unconfirmed)
    }

    #[test]
    fn a_deleted_file_in_which_no_image_begins_is_not_read() {
        let all = Stages::default();
        let only_metadata = Stages {
            carving: false,
            reassembly: false,
            ..all
        };

        let image = volume_with_other_bytes_called("photo.jpg");
        let whole = image.len();
        let up_to_the_file = UNREAD_FILE_AT;
        let reads = |stages, swept| reads_of_the_file(&image, stages, swept);
        assert_eq!(reads(all, whole), (0, 1), "the sweep saw it");
        assert_eq!(reads(only_metadata, whole), (1, 1), "nobody looked");
        assert_eq!(reads(all, up_to_the_file), (1, 1), "nobody looked there");
        let behind_it = [&*image, &more_anchors_than_a_worker_keeps()].concat();
        let missed = "what is missing of the anchors is no image";
        let reads_then = reads_of_the_file(&behind_it, all, behind_it.len());
        assert_eq!(reads_then, (0, 1), "{missed}");

        let what_is_called_a_note = volume_with_other_bytes_called("note.txt");
        for (stages, swept) in [(all, whole), (only_metadata, whole), (all, up_to_the_file)] {
            let reads = reads_of_the_file(&what_is_called_a_note, stages, swept);
            assert_eq!(reads, (0, 0), "{stages:?} {swept}");
        }
    }

    fn more_anchors_than_a_worker_keeps() -> Vec<u8> {
        const KEPT: usize = 4096;

        let boot_sector = &NtfsVolume::new(4 * CHUNK).into_bytes()[..SECTOR];
        boot_sector.repeat(KEPT + 904)
    }

    #[test]
    fn a_deleted_picture_is_found_behind_more_signatures_than_are_kept() {
        const KEPT_BY_A_WORKER: usize = 2_000_000;

        let signatures = [0xFF, 0xD8, 0xFF, 0xFF].repeat(KEPT_BY_A_WORKER + 10_000);
        let at = (CHUNK + signatures.len()).next_multiple_of(CHUNK);
        let photo = photo_jpeg(320, 240, 0x5EED_0BAD_5EC7_000B);
        let file = FilePlan::holding("beach.jpg", at, &photo);
        let image = with_bytes(&ntfs_volume(at + 4 * CHUNK, &file), CHUNK, &signatures);

        let (artifacts, report) = scan_with(&image, config(1));

        assert_eq!(report.coverage.ceilings, [Ceiling::Detection].into());
        assert!(!report.is_complete(), "not all of it was searched");
        assert_comes_from_metadata(only(&artifacts), &file);
    }

    #[test]
    fn a_lost_picture_is_found_behind_more_anchors_than_are_kept() {
        let photo = photo_jpeg(320, 240, 0x5EED_0BAD_5EC7_000C);
        let front = more_anchors_than_a_worker_keeps();
        let at = front.len().next_multiple_of(CHUNK);
        let file = FilePlan::holding("beach.jpg", 3 * CHUNK, &photo);
        let volume = ntfs_with_live(6 * CHUNK, &file);
        let image = Disk::zeroed(at + volume.len())
            .with(0, &front)
            .with(at, &volume)
            .into_bytes();

        let (artifacts, report) = scan_with(&image, config(1));

        assert_eq!(report.coverage.ceilings, [Ceiling::Metadata].into());
        assert!(!report.is_complete(), "something was left out");
        assert_comes_from_metadata(only(&artifacts), &file);
    }

    fn name_from_an_index(
        records: &[NtfsRecord],
        entries: &[(u64, Vec<u8>)],
        removed: &[u64],
    ) -> Option<String> {
        let jpeg = Jpeg::new().build();
        let mut volume = NtfsVolume::new(6 * CHUNK);
        for (record, at) in records.iter().zip((2 * CHUNK..).step_by(CHUNK / 2)) {
            volume.add_file(record.clone(), &FilePlan::holding("", at, &jpeg));
        }
        volume.write(20, &ntfs_index_buffer(entries, removed));

        let (mut artifacts, _) = scan(&volume.into_bytes());

        artifacts.retain(|found| found.finding.stage == Stage::Filesystem);
        let Finding { folder, name, .. } = &only(&artifacts).finding;
        assert_eq!(folder.as_deref(), name.as_ref().map(|_| "/"));
        name.as_deref().map(str::to_owned)
    }

    fn index_entry(record: u64, name: &str, created: u64) -> (u64, Vec<u8>) {
        let size = Jpeg::new().build().len() as u64;
        (record, ntfs_file_name(name, created, size))
    }

    #[test]
    fn a_file_whose_record_lost_its_name_gets_the_one_its_folder_had_for_it() {
        const OWN: u64 = NTFS_FIRST_FILE;

        let nameless = [NtfsRecord::deleted("")];
        let entry = [index_entry(OWN, "childhood.jpg", NTFS_CREATED)];

        let by_the_number_of_the_record = name_from_an_index(&nameless, &entry, &[]);
        assert_eq!(
            by_the_number_of_the_record.as_deref(),
            Some("childhood.jpg")
        );
        let by_the_times_and_the_size = name_from_an_index(&nameless, &entry, &[OWN]);
        assert_eq!(by_the_times_and_the_size.as_deref(), Some("childhood.jpg"));
        let with_a_name = [NtfsRecord::deleted("own.jpg")];
        let by_the_record_itself = name_from_an_index(&with_a_name, &entry, &[]);
        assert_eq!(by_the_record_itself.as_deref(), Some("own.jpg"));
    }

    #[test]
    fn a_record_without_a_name_gets_none_that_can_be_of_another_file() {
        const OWN: u64 = NTFS_FIRST_FILE;

        let nameless = || NtfsRecord::deleted("");
        let photo = |record| index_entry(record, "childhood.jpg", NTFS_CREATED);
        let mut larger = index_entry(OWN, "other.jpg", NTFS_CREATED);
        larger.1[48] += 1;
        for (case, records, entry, removed) in [
            ("another record", vec![nameless()], photo(OWN + 5), None),
            (
                "a file that had the record before",
                vec![nameless()],
                index_entry(OWN, "older.jpg", NTFS_CREATED - 1),
                None,
            ),
            ("another size", vec![nameless()], larger, Some(OWN)),
            (
                "a file that was made at the same moment",
                vec![nameless(), NtfsRecord::live("copy.jpg")],
                index_entry(OWN + 1, "copy.jpg", NTFS_CREATED),
                None,
            ),
            (
                "either of two",
                vec![nameless(), nameless()],
                photo(OWN),
                Some(OWN),
            ),
        ] {
            let name = name_from_an_index(&records, &[entry], removed.as_slice());
            assert_eq!(name, None, "{case}");
        }
    }

    #[test]
    fn of_the_names_an_index_has_for_a_file_the_last_that_is_no_alias_counts() {
        const CHANGED_AT: usize = 24;
        const NAMESPACE_AT: usize = 65;
        const DOS_ALIAS: u8 = 2;

        let named_since = |name, changed: u64| {
            let (record, mut entry) = index_entry(NTFS_FIRST_FILE, name, NTFS_CREATED);
            put(&mut entry, CHANGED_AT, &changed.to_le_bytes());
            (record, entry)
        };
        let mut alias = named_since("CHILDH~1.JPG", NTFS_CREATED + 3);
        alias.1[NAMESPACE_AT] = DOS_ALIAS;
        let entries = [
            named_since("childhood.jpg", NTFS_CREATED + 2),
            named_since("draft.jpg", NTFS_CREATED + 1),
            alias,
        ];

        let name = name_from_an_index(&[NtfsRecord::deleted("")], &entries, &[]);

        assert_eq!(name.as_deref(), Some("childhood.jpg"));
    }

    #[test]
    fn a_file_that_an_index_names_is_in_the_folder_that_had_the_index() {
        const MADE: u64 = NTFS_CREATED;

        let jpeg = Jpeg::new().build();
        let [root, photos, year] = [NTFS_ROOT, 40, 41].map(|number| ntfs_reference(number, 1));
        let mut photo = ntfs_file_name("childhood.jpg", MADE, jpeg.len() as u64);
        put(&mut photo, 0, &year.to_le_bytes());
        put(&mut photo, 24, &(MADE + 1).to_le_bytes());
        let photo = (NTFS_FIRST_FILE, photo);
        let outer = (40, ntfs_folder_name(root, "Photos", MADE - 9..MADE + 9));
        let inner = (41, ntfs_folder_name(photos, "2008", MADE - 5..MADE + 5));
        let gone_before_the_photo_was_made =
            (41, ntfs_folder_name(root, "Windows", MADE - 90..MADE - 50));
        for (indexes, expected) in [
            (vec![&inner, &outer], Some("/Photos/2008")),
            (vec![&inner], Some("2008")),
            (vec![], None),
        ] {
            let mut volume = NtfsVolume::new(6 * CHUNK);
            let file = FilePlan::holding("", 2 * CHUNK, &jpeg);
            volume.add_file(NtfsRecord::deleted(""), &file);
            let before_them = [&photo, &gone_before_the_photo_was_made];
            for (cluster, entry) in (20..).zip(before_them.into_iter().chain(indexes)) {
                volume.write(cluster, &ntfs_index_buffer(slice::from_ref(entry), &[]));
            }

            let (artifacts, _) = scan(&volume.into_bytes());

            let found = &only(&artifacts).finding;
            assert_eq!(found.name.as_deref(), Some("childhood.jpg"));
            assert_eq!(found.folder.as_deref(), expected);
        }
    }
}

mod lost_volumes {
    use std::time::{Duration, UNIX_EPOCH};

    use argos_engine::ScanReport;
    use argos_engine::finding::{Confidence, Stage};
    use argos_engine::fixture::images::{Disk, Jpeg, photo_jpeg};
    use argos_engine::fixture::volumes::{
        APFS_BLOCK, APFS_DATA_AT, BTRFS_CHUNK_TREE_AT, BTRFS_DATA_AT, BTRFS_DUP, BTRFS_FS_TREE,
        BTRFS_METADATA_AT, BTRFS_SECTOR, BtrfsVolume, EXT4_BLOCK, EXT4_BLOCKS_PER_GROUP,
        EXT4_DATA_AT, EXT4_FORMATTED, EXT4_ROOT, Ext4Volume, FilePlan, NTFS_CLUSTER, NTFS_RECORD,
        NtfsRecord, NtfsVolume, SECTOR, apfs_container, ext4_volume, ntfs_volume,
    };
    use argos_engine::fixture::{Collected, put, range, with_bytes};
    use argos_engine::fs::{FsKind, Origin};
    use argos_engine::store::Coverage;

    use super::{
        CHUNK, LINUX_PARTITION, NTFS_PARTITION, config, find_by_name, ntfs_with_live, offset, only,
        partition_table, scan, scan_with, volumes_of, without_grafted,
    };

    const EXT4_GROUP: usize = EXT4_BLOCKS_PER_GROUP * EXT4_BLOCK;

    fn ext4_with_live(len: usize, file: &FilePlan) -> Vec<u8> {
        let mut volume = Ext4Volume::new(len);
        volume.add(EXT4_ROOT, file);
        volume.into_bytes()
    }

    fn btrfs_with_live(mut volume: BtrfsVolume, files: &[&FilePlan]) -> Vec<u8> {
        let files: Vec<_> = files.iter().map(|file| volume.add(file)).collect();
        volume.write(BTRFS_FS_TREE, &[&files.iter().collect::<Vec<_>>()]);
        volume.commit();
        volume.into_bytes()
    }

    fn assert_is_not_lost(picture: &[u8], artifacts: &[Collected], report: &ScanReport) {
        let found = only(artifacts);
        assert_eq!(found.bytes, picture);
        assert_eq!(found.finding.name, None, "nobody lost it");
        assert_eq!(report.lost_files, []);
    }

    #[test]
    fn a_file_from_the_filesystem_before_the_last_format_still_comes_back() {
        let jpeg = Jpeg::new().with_entropy_bytes(2048).build();
        let file = |at| FilePlan::holding("older.jpg", at, &jpeg);
        let ext4 = ext4_volume(EXT4_GROUP + 256 * EXT4_BLOCK, &file(EXT4_DATA_AT));
        let apfs = apfs_container(2 * APFS_DATA_AT, &file(APFS_DATA_AT));
        let up_to_the_second_superblock = 8 * EXT4_BLOCK;
        let all_superblocks = 9 * APFS_BLOCK;
        for (kind, mut image, written_over) in [
            (FsKind::Ext4, ext4, up_to_the_second_superblock),
            (FsKind::Apfs, apfs, all_superblocks),
        ] {
            let formatted = NtfsVolume::new(image.len()).into_bytes();
            image[..written_over].fill(0);
            put(&mut image, 0, &formatted[..SECTOR]);

            let (artifacts, report) = scan(&image);

            let recovered = find_by_name(&artifacts, "older.jpg");
            let finding = &recovered.finding;
            assert_eq!(finding.confidence, Confidence::JournalResidue);
            assert_eq!(finding.stage, Stage::Filesystem, "{kind:?}");
            assert!(finding.source_object.is_some(), "{kind:?}");
            assert_eq!(recovered.bytes, jpeg, "{kind:?}");
            let of_that_kind: Vec<_> = report
                .volumes
                .iter()
                .filter(|volume| volume.kind == kind)
                .collect();
            let older = only(&of_that_kind);
            assert_eq!(older.origin, Origin::Residual, "{kind:?}");
            assert_eq!(older.range, range(0, image.len()), "{kind:?}");
        }
    }

    #[test]
    fn a_volume_is_listed_once_and_says_whether_it_is_current() {
        const NTFS_AT: usize = CHUNK;
        const EXT4_AT: usize = 1 << 20;
        const APFS_AT: usize = 11 << 20;

        let file = FilePlan::new("gone.jpg", 128 * 1024, 4096);
        let on_apfs = FilePlan::new("kept.jpg", APFS_DATA_AT, 4096);
        let ntfs = ntfs_volume(6 * CHUNK, &file);
        let ext4_with_two_superblocks = ext4_volume(EXT4_GROUP + 256 * EXT4_BLOCK, &file);
        let apfs_with_more_of_them = apfs_container(1 << 20, &on_apfs);
        let table_of_today = partition_table(NTFS_AT, ntfs.len(), NTFS_PARTITION);
        let image = Disk::zeroed(13 << 20)
            .with(0, &table_of_today)
            .with(NTFS_AT, &ntfs)
            .with(EXT4_AT, &ext4_with_two_superblocks)
            .with(APFS_AT, &apfs_with_more_of_them);

        let (_, report) = scan(&image.into_bytes());

        let listed: Vec<_> = report
            .volumes
            .iter()
            .map(|volume| (volume.kind, volume.origin, volume.range))
            .collect();
        let up_to_the_copy_of_its_boot_sector = ntfs.len() - SECTOR;
        let ntfs = range(NTFS_AT, up_to_the_copy_of_its_boot_sector);
        let ext4 = range(EXT4_AT, ext4_with_two_superblocks.len());
        let apfs = range(APFS_AT, apfs_with_more_of_them.len());
        let expected = [
            (FsKind::Ntfs, Origin::Current, ntfs),
            (FsKind::Ext4, Origin::Residual, ext4),
            (FsKind::Apfs, Origin::Residual, apfs),
        ];
        assert_eq!(listed, expected);
    }

    #[test]
    fn a_volume_without_a_boot_sector_has_lost_its_files() {
        let photo = photo_jpeg(640, 480, 0x51ED_2A11_0000_0006);
        let half = (photo.len() / 2).next_multiple_of(NTFS_CLUSTER);
        let parts = [
            (60 * NTFS_CLUSTER, half),
            (30 * NTFS_CLUSTER, photo.len() - half),
        ];
        let file = FilePlan::fragmented("holiday.jpg", &parts).with_content(photo);
        let mut image = ntfs_with_live(8 * CHUNK, &file);
        for boot_sector in [0, image.len() - SECTOR] {
            put(&mut image, boot_sector, &[0; SECTOR]);
        }

        let (artifacts, report) = scan(&image);

        let volume = only(&report.volumes);
        assert_eq!(volume.origin, Origin::Residual);
        assert_eq!(volume.range, range(0, image.len()));
        let found = only(&artifacts);
        assert_eq!(found.finding.name.as_deref(), Some("holiday.jpg"));
        assert_eq!(found.bytes, file.content);
        assert_eq!(report.lost_files, []);
    }

    const BTRFS_BYTES: usize = 32 * CHUNK;

    fn btrfs_states_without_the_superblock_of(file: &FilePlan) -> [(Vec<u8>, Vec<Origin>); 3] {
        const SECOND_COPY_OF_THE_TREES_AT: usize =
            usize::midpoint(BTRFS_METADATA_AT, BTRFS_DATA_AT);

        let with_two_copies = BtrfsVolume::with_profiles(BTRFS_BYTES, BTRFS_DUP, 0);
        let before = btrfs_with_live(with_two_copies.with_fsid([1; 16]), &[file]);
        let later = BtrfsVolume::new(BTRFS_BYTES).with_fsid([2; 16]);
        let later = btrfs_with_live(later, &[]);
        let formatted_again = with_bytes(&before, 0, &later[..SECOND_COPY_OF_THE_TREES_AT]);

        let mut with_the_first_copy_alone = before.clone();
        with_the_first_copy_alone[..BTRFS_METADATA_AT].fill(0);
        with_the_first_copy_alone[SECOND_COPY_OF_THE_TREES_AT..BTRFS_DATA_AT].fill(0);

        let mut without_its_map = before;
        without_its_map[BTRFS_CHUNK_TREE_AT..BTRFS_METADATA_AT].fill(0);
        [
            (formatted_again, vec![Origin::Current, Origin::Residual]),
            (with_the_first_copy_alone, vec![Origin::Residual]),
            (without_its_map, vec![Origin::Residual]),
        ]
    }

    #[test]
    fn a_btrfs_volume_without_a_superblock_has_lost_its_files() {
        const AT: usize = 1 << 20;

        let photo = photo_jpeg(640, 480, 0x51ED_2A11_0000_0009);
        let half = (photo.len() / 2).next_multiple_of(BTRFS_SECTOR);
        let parts = [
            (BTRFS_DATA_AT + 80 * BTRFS_SECTOR, half),
            (BTRFS_DATA_AT, photo.len() - half),
        ];
        let file = FilePlan::fragmented("holiday.jpg", &parts).with_content(photo);
        let elsewhere = AT / 2;
        let partitions_at = [AT, AT, elsewhere];
        let states = btrfs_states_without_the_superblock_of(&file);
        for ((volume, origins), partition_at) in states.into_iter().zip(partitions_at) {
            let table = partition_table(partition_at, BTRFS_BYTES, LINUX_PARTITION);
            let image = Disk::zeroed(AT + BTRFS_BYTES)
                .with(0, &table)
                .with(AT, &volume);

            let (artifacts, report) = scan(&image.into_bytes());

            let expected: Vec<_> = origins
                .iter()
                .map(|&origin| (FsKind::Btrfs, origin))
                .collect();
            assert_eq!(volumes_of(&report), expected);
            for volume in &report.volumes {
                assert_eq!(volume.range, range(AT, BTRFS_BYTES));
            }
            let Collected { finding, bytes, .. } = only(&artifacts);
            assert_eq!(finding.name.as_deref(), Some("holiday.jpg"));
            assert_eq!(finding.confidence, Confidence::FsMetadata);
            assert_eq!(*bytes, file.content);
            assert_eq!(report.lost_files, []);
        }
    }

    #[test]
    fn a_scan_of_a_part_of_a_volume_calls_none_of_its_files_lost() {
        let picture = Jpeg::new().with_entropy_bytes(6000).build();
        let kept_at = |at| FilePlan::holding("kept.jpg", at, &picture);
        let in_the_second_group = kept_at(EXT4_GROUP + EXT4_GROUP / 2);
        let ntfs = ntfs_with_live(8 * CHUNK, &kept_at(80 * NTFS_CLUSTER));
        let ext4 = ext4_with_live(2 * EXT4_GROUP, &in_the_second_group);
        let btrfs = btrfs_with_live(BtrfsVolume::new(BTRFS_BYTES), &[&kept_at(BTRFS_DATA_AT)]);
        let between_its_boot_sectors = SECTOR..ntfs.len() - SECTOR;
        let with_the_second_of_them = 40 * NTFS_CLUSTER..ntfs.len();
        let with_the_second_superblock = EXT4_GROUP..ext4.len();
        let without_any = BTRFS_METADATA_AT..btrfs.len();
        for (image, scanned) in [
            (&ntfs, between_its_boot_sectors),
            (&ntfs, with_the_second_of_them),
            (&ext4, with_the_second_superblock),
            (&btrfs, without_any),
        ] {
            let config = config(4).range(offset(scanned.start)..offset(scanned.end));

            let (artifacts, report) = scan_with(image, config);

            assert_eq!(only(&report.volumes).origin, Origin::Current);
            assert_is_not_lost(&picture, &artifacts, &report);
        }
    }

    const EXT4_UUID_AT: usize = 104;
    const EXT4_FORMATTED_AT: usize = 264;

    #[test]
    fn what_is_left_of_a_format_of_the_same_size_is_no_volume_of_its_own() {
        const EARLIER: u32 = 1_230_076_800;

        let picture = Jpeg::new().with_entropy_bytes(6000).build();
        let file = FilePlan::holding("kept.jpg", 100 * EXT4_BLOCK, &picture);
        let mut image = ext4_with_live(2 * EXT4_GROUP, &file);
        let second_superblock = EXT4_GROUP + EXT4_BLOCK;
        let its_time = second_superblock + EXT4_FORMATTED_AT;
        put(&mut image, its_time, &EARLIER.to_le_bytes());
        put(&mut image, second_superblock + EXT4_UUID_AT, &[7; 16]);

        let (artifacts, report) = scan(&image);

        let formatted = Duration::from_secs(EXT4_FORMATTED.into());
        let volume = only(&report.volumes);
        assert_eq!(volume.formatted, Some(UNIX_EPOCH + formatted));
        assert_is_not_lost(&picture, &artifacts, &report);
    }

    #[test]
    fn a_file_of_a_lost_volume_ends_before_what_others_have_there() {
        const BEFORE_AT: usize = 8 * CHUNK;
        const CLUSTERS_LEFT: usize = 3;

        let photos = [4, 5].map(|seed| photo_jpeg(640, 480, 0x51ED_2A11_0000_0000 + seed));
        let one_cluster = [0xFF; NTFS_CLUSTER];
        let content_at =
            |cluster, content: &[u8]| FilePlan::holding("", cluster * NTFS_CLUSTER, content);
        let mut before = NtfsVolume::new(7 * CHUNK);
        before.add_file(NtfsRecord::live("had.jpg"), &content_at(40, &photos[0]));
        before.add_file(NtfsRecord::deleted("gone.jpg"), &content_at(70, &photos[1]));
        let where_that_one_was = content_at(70 + CLUSTERS_LEFT, &one_cluster);
        before.add_file(NtfsRecord::live("heir"), &where_that_one_was);

        let where_the_first_was = BEFORE_AT / NTFS_CLUSTER + 40 + CLUSTERS_LEFT;
        let of_today = content_at(where_the_first_was, &one_cluster);
        let mut today = NtfsVolume::new(16 * CHUNK);
        today.add_file(NtfsRecord::live("today"), &of_today);
        let mut image = today.into_bytes();
        put(&mut image, BEFORE_AT, &before.into_bytes());
        put(&mut image, of_today.offset(), &one_cluster);

        let (artifacts, report) = scan(&image);

        let expected = [Origin::Current, Origin::Residual].map(|origin| (FsKind::Ntfs, origin));
        assert_eq!(volumes_of(&report), expected);
        let artifacts = without_grafted(artifacts);
        assert_eq!(artifacts.len(), 2, "{artifacts:?}");
        for (name, photo) in ["had.jpg", "gone.jpg"].into_iter().zip(&photos) {
            let Collected { finding, bytes, .. } = find_by_name(&artifacts, name);
            assert_eq!(*bytes, photo[..CLUSTERS_LEFT * NTFS_CLUSTER], "{name}");
            assert_eq!(finding.confidence, Confidence::PartialOrThumbnail);
        }
    }

    fn ntfs_made_smaller(file: &FilePlan) -> Vec<u8> {
        const FORMER_BYTES: usize = 16 * CHUNK;
        const SECTOR_COUNT_AT: usize = 40;

        let mut image = ntfs_with_live(8 * CHUNK, file);
        let former_sectors = (FORMER_BYTES / SECTOR - 1) as u64;
        let boot_sector = &image[..SECTOR];
        let former_copy = with_bytes(boot_sector, SECTOR_COUNT_AT, &former_sectors.to_le_bytes());
        image.resize(FORMER_BYTES - SECTOR, 0);
        image.extend(former_copy);
        image
    }

    fn ext4_made_smaller(file: &FilePlan) -> Vec<u8> {
        const INODES_OF_ONE_GROUP: u32 = 16;
        const BLOCK_COUNT_AT: usize = 4;

        let mut image = ext4_with_live(2 * EXT4_GROUP, file);
        for superblock in [EXT4_BLOCK, EXT4_GROUP + EXT4_BLOCK] {
            put(&mut image, superblock + EXT4_UUID_AT, &[7; 16]);
        }
        let one_group_and_the_block_before_it = EXT4_BLOCKS_PER_GROUP as u64 + 1;
        let blocks = &one_group_and_the_block_before_it.to_le_bytes()[..4];
        put(&mut image, EXT4_BLOCK, &INODES_OF_ONE_GROUP.to_le_bytes());
        put(&mut image, EXT4_BLOCK + BLOCK_COUNT_AT, blocks);
        image
    }

    #[test]
    fn a_volume_that_has_another_size_now_has_lost_nothing() {
        let picture = Jpeg::new().with_entropy_bytes(6000).build();
        let kept_at = |at| FilePlan::holding("kept.jpg", at, &picture);
        let ntfs = ntfs_made_smaller(&kept_at(40 * NTFS_CLUSTER));
        let ext4 = ext4_made_smaller(&kept_at(100 * EXT4_BLOCK));
        for (image, listed) in [(ntfs, 2), (ext4, 1)] {
            let (artifacts, report) = scan(&image);

            assert_eq!(report.volumes.len(), listed);
            assert_eq!(report.volumes[0].origin, Origin::Current);
            assert_is_not_lost(&picture, &artifacts, &report);
            assert_eq!(report.coverage.metadata_unconfirmed, 0);
        }
    }

    #[test]
    fn a_file_is_not_lost_when_a_former_copy_of_its_record_is_found() {
        let picture = Jpeg::new().with_entropy_bytes(6000).build();
        let file = FilePlan::holding("kept.jpg", 40 * NTFS_CLUSTER, &picture);
        let mut volume = NtfsVolume::new(8 * CHUNK);
        let number = volume.add_file(NtfsRecord::live("kept.jpg"), &file);
        let record_at = volume.offset_of(number);
        let mut image = volume.into_bytes();
        let where_the_table_was = 80 * NTFS_CLUSTER;
        image.copy_within(record_at..record_at + NTFS_RECORD, where_the_table_was);

        let (artifacts, report) = scan(&image);

        assert_is_not_lost(&picture, &artifacts, &report);
        let Coverage {
            attributed_residue,
            unattributed_residue,
            metadata_unconfirmed,
            ..
        } = report.coverage;
        assert_eq!((attributed_residue, unattributed_residue), (1, 0));
        assert_eq!(metadata_unconfirmed, 0);
    }
}

mod orphans {
    use std::slice;

    use argos_engine::ScanReport;
    use argos_engine::finding::{Confidence, Finding};
    use argos_engine::fixture::images::{Disk, Jpeg, photo_jpeg};
    use argos_engine::fixture::volumes::{
        FAT_CLUSTER, FatFile, FatVolume, FilePlan, NTFS_CLUSTER, NTFS_CREATED, NTFS_FIRST_FILE,
        NTFS_RECORD, NTFS_WRITTEN, NtfsLayout, NtfsRecord, NtfsVolume, SECTOR, ntfs_file_name,
        ntfs_index_buffer,
    };
    use argos_engine::fixture::{Collected, with_bytes};
    use argos_engine::fs::{FsKind, Origin};
    use argos_engine::store::Coverage;

    use super::{
        CARD_BYTES, FIRST_PARTITION_BEFORE_VISTA, NTFS_PARTITION, cards, disk_with_card,
        find_by_name, lost_names, names_of, offset, only, partition_table, scan, volumes_of,
        without_boot_sectors, without_boot_sectors_or_root,
    };

    const DISK_BYTES: usize = 8 << 20;
    const FIRST_PARTITION_SINCE_VISTA: usize = 2048 * SECTOR;

    fn write_over(disk: &mut [u8], today: NtfsVolume) {
        let today = today.into_bytes();
        let clusters = disk.chunks_mut(NTFS_CLUSTER);
        for (before, written) in clusters.zip(today.chunks(NTFS_CLUSTER)) {
            if written.iter().any(|byte| *byte != 0) {
                before.copy_from_slice(written);
            }
        }
    }

    fn numbered_photo(index: usize, cluster: usize) -> FilePlan {
        let photo = photo_jpeg(320, 240, 0x51ED_2A11_0000_0000 + index as u64);
        FilePlan::holding(&format!("{index}.jpg"), cluster * NTFS_CLUSTER, &photo)
    }

    fn three_photos() -> [FilePlan; 3] {
        [0, 1, 2].map(|index| numbered_photo(index, 400 + 40 * index))
    }

    fn three_without_their_photos() -> [FilePlan; 3] {
        three_photos().map(|photo| FilePlan::fragmented(&photo.name, &photo.parts))
    }

    fn assert_records_say_everything(
        files: &[FilePlan],
        artifacts: &[Collected],
        report: &ScanReport,
    ) {
        assert_eq!(artifacts.len(), files.len(), "{artifacts:?}");
        for file in files {
            let Collected { finding, bytes, .. } = find_by_name(artifacts, &file.name);
            assert_eq!(*bytes, file.content, "{}", file.name);
            assert_eq!(finding.confidence, Confidence::FsMetadata);
            assert!(finding.timestamps.modified.is_some());
        }
        assert_eq!(report.fragmentation, [], "nothing is left to search for");
        assert_eq!(report.coverage.reassembly_attempted, 0);
    }

    fn volume_whose_first_record_is_another_now(contents: &[&Vec<u8>]) -> Vec<u8> {
        const TABLE: usize = 300;

        let layout = NtfsLayout {
            table: vec![(TABLE as u64, 8)],
            ..NtfsLayout::default()
        };
        let mut volume = NtfsVolume::with_layout(3 << 20, layout);
        for (index, content) in contents.iter().enumerate() {
            let name = format!("{index}.jpg");
            let file = FilePlan::holding(&name, (400 + 40 * index) * NTFS_CLUSTER, content);
            volume.add_file(NtfsRecord::live(&name), &file);
        }
        let mut image = volume.into_bytes();
        let table = TABLE * NTFS_CLUSTER;
        let another = table + 6 * NTFS_RECORD;
        image.copy_within(another..another + NTFS_RECORD, table);
        let copy_of_the_first_records = image.len() - 2 * NTFS_CLUSTER;
        image[copy_of_the_first_records..][..NTFS_CLUSTER].fill(0);
        image
    }

    fn disk_with_two_tables_in_one_place(contents: &[&Vec<u8>]) -> Vec<u8> {
        let before = volume_whose_first_record_is_another_now(contents);
        let table_of_today = partition_table(FIRST_PARTITION_SINCE_VISTA, 3 << 20, NTFS_PARTITION);
        let mut disk = Disk::zeroed(FIRST_PARTITION_SINCE_VISTA + (3 << 20))
            .with(FIRST_PARTITION_BEFORE_VISTA, &before)
            .with(0, &table_of_today)
            .into_bytes();
        let today = NtfsVolume::new(3 << 20);
        write_over(&mut disk[FIRST_PARTITION_SINCE_VISTA..], today);
        disk
    }

    #[test]
    fn the_pictures_say_which_volume_an_orphaned_record_was_in() {
        let photo = |seed: u64| photo_jpeg(320, 240, 0x51ED_2A11_0000_0000 + seed);
        let proof = [photo(1), photo(2)];
        let longer_than_its_picture = [&*photo(3), &[7; 900]].concat();
        let gone = vec![0x5A; 5000];
        for (contents, photos, is_known) in [
            (
                vec![&proof[0], &proof[1], &longer_than_its_picture],
                3,
                true,
            ),
            (vec![&longer_than_its_picture], 1, true),
            (vec![&longer_than_its_picture, &gone, &gone], 1, false),
        ] {
            let (artifacts, report) = scan(&disk_with_two_tables_in_one_place(&contents));

            assert_eq!(artifacts.len(), photos, "{artifacts:?}");
            for (index, photo) in contents[..photos].iter().enumerate() {
                let is_it = |found: &&Collected| photo.starts_with(&found.bytes);
                let found = artifacts.iter().find(is_it).expect("the photograph");
                let name = format!("{index}.jpg");
                let expected = is_known.then_some(&*name);
                assert_eq!(found.finding.name.as_deref(), expected);
            }
            let unattributed = report.coverage.unattributed_residue;
            assert_eq!(unattributed, u64::from(!is_known));
            let lost = if is_known { 0 } else { contents.len() };
            assert_eq!(report.lost_files.len(), lost);
        }
    }

    fn disk_without_a_beginning(files: &[FilePlan]) -> Vec<u8> {
        let with_the_records_of_four_files = (300, 7);
        let with_the_other_records = (1300, 4);
        let layout = NtfsLayout {
            table: vec![with_the_records_of_four_files, with_the_other_records],
            ..NtfsLayout::default()
        };
        let mut volume = NtfsVolume::with_layout(6 << 20, layout);
        for file in files {
            volume.add_file(NtfsRecord::live(&file.name), file);
        }
        let mut volume = volume.into_bytes();
        let boot_sector = 0..NTFS_CLUSTER;
        let records_of_the_system = 300 * NTFS_CLUSTER..303 * NTFS_CLUSTER;
        let copies_of_both = volume.len() - 2 * NTFS_CLUSTER..volume.len();
        for gone in [boot_sector, records_of_the_system, copies_of_both] {
            volume[gone].fill(0);
        }
        let disk = Disk::zeroed(DISK_BYTES).with(FIRST_PARTITION_BEFORE_VISTA, &volume);
        disk.into_bytes()
    }

    #[test]
    fn the_lengths_of_the_pictures_say_where_a_volume_began() {
        let content = numbered_photo(3, 0).content;
        let the_second_piece_lies_first = [
            (900 * NTFS_CLUSTER, 2 * NTFS_CLUSTER),
            (850 * NTFS_CLUSTER, content.len() - 2 * NTFS_CLUSTER),
        ];
        let in_pieces = FilePlan::fragmented("3.jpg", &the_second_piece_lies_first);
        let content_of_the_fifth = [&*numbered_photo(4, 0).content, &[7; 900]].concat();
        let longer_than_its_picture_and_alone_in_its_piece_of_the_table =
            FilePlan::holding("4.jpg", 950 * NTFS_CLUSTER, &content_of_the_fifth);
        let mut files = three_photos().to_vec();
        files.push(in_pieces.with_content(content));
        files.push(longer_than_its_picture_and_alone_in_its_piece_of_the_table);

        let (artifacts, report) = scan(&disk_without_a_beginning(&files));

        assert_records_say_everything(&files, &artifacts, &report);
        let volume = only(&report.volumes);
        assert_eq!(
            (volume.kind, volume.origin),
            (FsKind::Ntfs, Origin::Residual)
        );
        assert_eq!(volume.range.start, offset(FIRST_PARTITION_BEFORE_VISTA));
        assert_eq!(volume.allocation_bytes, NTFS_CLUSTER as u64);
        assert_eq!(report.lost_files, []);
        let Coverage {
            attributed_residue,
            unattributed_residue,
            ..
        } = report.coverage;
        assert_eq!((attributed_residue, unattributed_residue), (2, 0));
    }

    #[test]
    fn an_index_names_the_records_that_no_table_has() {
        let nameless = three_photos().map(|file| FilePlan {
            name: String::new(),
            ..file
        });
        let disk = disk_without_a_beginning(&nameless);
        let names = ["0.jpg", "1.jpg", "2.jpg"];
        let when_others_had_the_records = NTFS_CREATED - 1;
        for (created, is_theirs) in [(NTFS_CREATED, true), (when_others_had_the_records, false)] {
            let entry = |(name, file): (&&str, &FilePlan)| {
                ntfs_file_name(name, created, file.content.len() as u64)
            };
            let entries = names.iter().zip(&nameless).map(entry);
            let entries: Vec<_> = (NTFS_FIRST_FILE..).zip(entries).collect();
            let image = with_bytes(&disk, 7 << 20, &ntfs_index_buffer(&entries, &[]));

            let (artifacts, report) = scan(&image);

            let found = artifacts.iter().map(|found| {
                let Finding { folder, name, .. } = &found.finding;
                folder.as_deref().zip(name.as_deref())
            });
            let expected = names.map(|name| is_theirs.then_some(("/", name)));
            assert_eq!(found.collect::<Vec<_>>(), expected);
            let volumes = usize::from(is_theirs);
            assert_eq!(report.volumes.len(), volumes, "by its name it is a picture");
            let lost = if is_theirs { &[][..] } else { &names };
            assert_eq!(lost_names(&report), lost);
        }
    }

    fn do_photos_show_a_volume(records: &[FilePlan], moved: [usize; 3]) -> bool {
        let mut disk = Disk::zeroed(DISK_BYTES).with(0, &disk_without_a_beginning(records));
        for (photo, moved) in three_photos().iter().zip(moved) {
            let at = FIRST_PARTITION_BEFORE_VISTA + photo.offset() + moved;
            disk = disk.with(at, &photo.content);
        }

        let (artifacts, report) = scan(&disk.into_bytes());

        assert_eq!(artifacts.len(), 3, "{artifacts:?}");
        let named = names_of(&artifacts).iter().flatten().count();
        let volumes = report.volumes.len();
        let lost = report.lost_files.len();
        let is_shown = volumes != 0;
        let expected = if is_shown { (3, 1, 0) } else { (0, 0, 3) };
        assert_eq!((named, volumes, lost), expected);
        is_shown
    }

    #[test]
    fn pictures_that_agree_on_no_beginning_name_nothing() {
        let in_one_piece = three_without_their_photos();
        let in_two_pieces = three_without_their_photos().map(|file| {
            let (at, len) = file.parts[0];
            let first = len / 2 / NTFS_CLUSTER * NTFS_CLUSTER;
            let parts = [(at, first), (at + 20 * NTFS_CLUSTER, len - first)];
            FilePlan::fragmented(&file.name, &parts)
        });
        let clusters = |moved: [usize; 3]| moved.map(|count| count * NTFS_CLUSTER);
        for (case, records, moved, expected) in [
            ("each in its place", &in_one_piece, [0; 3], true),
            ("it began elsewhere", &in_one_piece, clusters([5; 3]), true),
            ("no two agree", &in_one_piece, clusters([0, 3, 7]), false),
            (
                "its records would lie before it",
                &in_one_piece,
                clusters([700; 3]),
                false,
            ),
            ("within a sector", &in_one_piece, [100; 3], false),
            ("files in pieces", &in_two_pieces, [0; 3], false),
        ] {
            assert_eq!(do_photos_show_a_volume(records, moved), expected, "{case}");
        }
    }

    #[test]
    fn one_picture_does_not_say_where_a_volume_began() {
        let one_record = 1;
        let and_one_left_where_the_table_was = 2;
        for records in [one_record, and_one_left_where_the_table_was] {
            let files = vec![numbered_photo(0, 400); records];

            let (artifacts, report) = scan(&disk_without_a_beginning(&files));

            assert_eq!(names_of(&artifacts), [None]);
            assert_eq!(report.volumes, []);
            assert_eq!(lost_names(&report), ["0.jpg"]);
        }
    }

    #[test]
    fn a_folder_that_was_copied_shows_one_volume() {
        let photo_or_copy = |index: usize| FilePlan {
            name: format!("{index}.jpg"),
            ..numbered_photo(index % 3, 400 + 40 * index)
        };
        let files: Vec<_> = (0..6).map(photo_or_copy).collect();

        let (artifacts, report) = scan(&disk_without_a_beginning(&files));

        let start = only(&report.volumes).range.start;
        assert_eq!(start, offset(FIRST_PARTITION_BEFORE_VISTA));
        let the_first_of_two = ["0.jpg", "1.jpg", "2.jpg"].map(Some);
        assert_eq!(names_of(&artifacts), the_first_of_two);
        assert_eq!(report.lost_files, []);
    }

    #[test]
    fn a_picture_that_is_in_use_shows_no_earlier_volume() {
        let mut today = NtfsVolume::new(DISK_BYTES);
        for index in 0..3 {
            let as_far_apart_as_before = 600 + 40 * index;
            let copy = numbered_photo(index, as_far_apart_as_before);
            let made_when_it_was_copied = NtfsRecord::live(&copy.name).created_at(NTFS_WRITTEN);
            today.add_file(made_when_it_was_copied, &copy);
        }
        let mut disk = disk_without_a_beginning(&three_without_their_photos());
        write_over(&mut disk, today);

        let (artifacts, report) = scan(&disk);

        assert_eq!(volumes_of(&report), [(FsKind::Ntfs, Origin::Current)]);
        assert_eq!(names_of(&artifacts), [None; 3]);
        assert_eq!(report.lost_files, [], "there is a copy of each");
    }

    #[test]
    fn a_file_of_a_volume_that_pictures_showed_ends_before_later_ones() {
        let photo = numbered_photo(3, 0).content;
        let photo_and_what_a_camera_appended = [photo, vec![7; 5 * NTFS_CLUSTER]].concat();
        let file = FilePlan::holding(
            "3.jpg",
            900 * NTFS_CLUSTER,
            &photo_and_what_a_camera_appended,
        );
        let before = [&three_photos()[..], slice::from_ref(&file)].concat();
        let before = disk_without_a_beginning(&before);
        let start = FIRST_PARTITION_BEFORE_VISTA + file.offset();
        let near_its_end = start + file.content.len() - 3 * NTFS_CLUSTER;
        let end = near_its_end / NTFS_CLUSTER * NTFS_CLUSTER;
        let later = Jpeg::new().with_entropy_bytes(3000).build();
        let later = FilePlan::holding("later.jpg", end, &later);
        for record in [
            NtfsRecord::live("later.jpg"),
            NtfsRecord::deleted("later.jpg"),
        ] {
            let mut today = NtfsVolume::new(DISK_BYTES);
            today.add_file(record, &later);
            let mut disk = before.clone();
            write_over(&mut disk, today);

            let (artifacts, _) = scan(&disk);

            let found = find_by_name(&artifacts, "3.jpg");
            assert_eq!(found.bytes, file.content[..end - start]);
            assert_eq!(found.finding.confidence, Confidence::FsMetadata);
        }
    }

    fn make_camera_folder(card: &mut FatVolume) -> usize {
        let above = card.folder(FatVolume::ROOT, "DCIM", 1);
        card.folder(above, "100ARGOS", 1)
    }

    fn write_four_photos(card: &mut FatVolume, folder: usize) -> [FatFile; 4] {
        [0, 1, 2, 3].map(|index| {
            let name = format!("a photograph {index}.jpg");
            card.write(folder, &name, &numbered_photo(index, 0).content)
        })
    }

    fn write_photos_around_their_folder(card: &mut FatVolume, before_it: usize) -> [FatFile; 4] {
        let gap = card.write(FatVolume::ROOT, "gap", &vec![1; before_it]);
        let folder = make_camera_folder(card);
        card.delete(&gap);
        let files = write_four_photos(card, folder);
        assert_eq!(files[0].plan.parts.len(), 2);
        files
    }

    #[test]
    fn the_folders_of_a_card_say_where_it_was() {
        const SHOWS_WHERE_THE_TABLE_BEGINS: usize = 3 * FAT_CLUSTER;

        for (kind, mut card) in cards() {
            let files = write_photos_around_their_folder(&mut card, SHOWS_WHERE_THE_TABLE_BEGINS)
                .map(|file| file.plan);
            let whole = card.clone().into_bytes();
            for card in [whole, without_boot_sectors(kind, card)] {
                let (artifacts, report) = scan(&disk_with_card(&card));

                assert_records_say_everything(&files, &artifacts, &report);
                let volume = only(&report.volumes);
                assert_eq!((volume.kind, volume.origin), (kind, Origin::Residual));
                assert_eq!(volume.allocation_bytes, FAT_CLUSTER as u64);
            }
        }
    }

    #[test]
    fn a_card_of_today_has_lost_only_what_was_deleted() {
        let [fat32, exfat] = cards();
        for (kind, mut card) in [
            (FsKind::Fat12, FatVolume::fat16(CARD_BYTES, FAT_CLUSTER)),
            (FsKind::Fat16, FatVolume::fat16(CARD_BYTES, 512)),
            fat32,
            exfat,
        ] {
            let folder = make_camera_folder(&mut card);
            let files = write_four_photos(&mut card, folder);
            let deleted = &files[3];
            card.delete(deleted);

            let (artifacts, report) = scan(&card.into_bytes());

            assert_eq!(artifacts.len(), files.len(), "{kind:?}");
            let names: Vec<_> = names_of(&artifacts).into_iter().flatten().collect();
            assert_eq!(names, [&*deleted.plan.name]);
            assert_eq!(volumes_of(&report), [(kind, Origin::Current)]);
            assert_eq!(report.lost_files, []);
        }
    }

    #[test]
    fn a_fat16_card_that_is_gone_still_names_its_files() {
        let mut card = FatVolume::fat16(CARD_BYTES, 512);
        let files = write_photos_around_their_folder(&mut card, 8 * 512);
        let whole = card.into_bytes();
        let without_its_only_boot_sector = with_bytes(&whole, 0, &[0; SECTOR]);
        for (card, kind, confidence_in_what_lies_in_pieces) in [
            (whole, FsKind::Fat16, Confidence::FsMetadata),
            (
                without_its_only_boot_sector,
                FsKind::Fat32,
                Confidence::Reassembled,
            ),
        ] {
            let (artifacts, report) = scan(&disk_with_card(&card));

            assert_eq!(artifacts.len(), files.len(), "{kind:?}");
            for FatFile { plan, .. } in &files {
                let Collected { finding, bytes, .. } = find_by_name(&artifacts, &plan.name);
                assert_eq!(*bytes, plan.content, "{kind:?}");
                if plan.parts.len() == 2 {
                    assert_eq!(finding.confidence, confidence_in_what_lies_in_pieces);
                }
            }
            assert_eq!(volumes_of(&report), [(kind, Origin::Residual)]);
        }
    }

    fn card_without_a_root(
        (kind, mut card): (FsKind, FatVolume),
        folders: usize,
        photos: usize,
        are_deleted: bool,
    ) -> Vec<u8> {
        let mut folder = |index| card.folder(FatVolume::ROOT, &format!("folder {index}"), 1);
        let folders: Vec<_> = (0..folders).map(&mut folder).collect();
        let mut files = Vec::new();
        for index in 0..photos {
            let photo = numbered_photo(index, 0).content;
            files.push(card.write(folders[0], &format!("photo {index}.jpg"), &photo));
        }
        if are_deleted {
            for file in &files {
                card.delete(file);
            }
        }
        without_boot_sectors_or_root(kind, card)
    }

    #[test]
    fn one_folder_or_one_picture_does_not_say_where_a_card_was() {
        for (folders, photos, are_deleted, is_fat32_shown, is_exfat_shown) in [
            (1, 0, false, false, false),
            (2, 0, false, true, false),
            (1, 1, false, true, false),
            (1, 1, true, false, false),
            (1, 2, false, true, true),
            (1, 2, true, false, true),
        ] {
            for (card, is_shown) in cards().into_iter().zip([is_fat32_shown, is_exfat_shown]) {
                let kind = card.0;
                let case = format!("{kind:?}, {folders} and {photos}, deleted: {are_deleted}");
                let card = card_without_a_root(card, folders, photos, are_deleted);

                let (artifacts, report) = scan(&disk_with_card(&card));

                assert_eq!(report.volumes.len(), usize::from(is_shown), "{case}");
                assert_eq!(artifacts.len(), photos, "{case}");
                let named = names_of(&artifacts).iter().flatten().count();
                assert_eq!(named, if is_shown { photos } else { 0 }, "{case}");
                let mut extents = artifacts.iter().flat_map(|found| &found.finding.extents);
                for volume in &report.volumes {
                    assert!(
                        extents.all(|extent| volume.range.contains(*extent)),
                        "{case}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_card_in_a_file_of_today_is_no_volume_that_is_gone() {
        const FILE: &str = "card.img";

        for (kind, mut card) in cards() {
            let folder = make_camera_folder(&mut card);
            for index in 0..3 {
                let photo = numbered_photo(index, 0).content;
                card.write(folder, &format!("photo {index}.jpg"), &photo);
            }
            let first_part_of_the_card = &without_boot_sectors(kind, card)[..1 << 20];
            let file = FilePlan::holding(FILE, 400 * NTFS_CLUSTER, first_part_of_the_card);
            for (record, volumes, names) in [
                (NtfsRecord::live(FILE), 1, 0),
                (NtfsRecord::deleted(FILE), 2, 3),
            ] {
                let mut today = NtfsVolume::new(DISK_BYTES);
                today.add_file(record, &file);

                let (artifacts, report) = scan(&today.into_bytes());

                assert_eq!(artifacts.len(), 3, "{kind:?}");
                let named = names_of(&artifacts).iter().flatten().count();
                assert_eq!((report.volumes.len(), named), (volumes, names), "{kind:?}");
            }
        }
    }
}

mod lost_files {
    use argos_engine::fixture::images::{Camera, Disk, Jpeg, photo_jpeg};
    use argos_engine::fixture::put;
    use argos_engine::fixture::volumes::{
        APFS_VOLUME, ApfsContainer, BTRFS_DATA_AT, BTRFS_FS_TREE, BtrfsVolume, EXT4_ROOT,
        Ext4Volume, FAT_CLUSTER, FatVolume, FilePlan, NTFS_CLUSTER, NTFS_CREATED, NTFS_FIRST_FILE,
        NTFS_FIRST_FILE_AT, NTFS_RECORD, NTFS_ROOT, NtfsRecord, NtfsVolume, SECTOR, ntfs_file_name,
        ntfs_index_buffer, ntfs_reference, ntfs_volume,
    };
    use argos_engine::fs::{FsKind, Origin};

    use super::{
        CHUNK, FIRST_PARTITION_BEFORE_VISTA, cards, config, disk_with_card, lost_names, names_of,
        only, resized, scan, scan_with, volumes_of, without_boot_sectors_or_root,
    };

    #[test]
    fn a_deleted_file_whose_volume_is_gone_is_still_named_and_dated() {
        let jpeg = Jpeg::new().with_entropy_bytes(4096).build();
        let file = FilePlan::holding("holiday.jpg", 128 * 1024, &jpeg);
        let mut image = ntfs_volume(6 * CHUNK, &file);
        let boot_sector = 0..SECTOR;
        let first_records = 4 * NTFS_CLUSTER..5 * NTFS_CLUSTER;
        let copies_of_both = image.len() - 2 * NTFS_CLUSTER..image.len();
        for says_where_the_volume_was in [boot_sector, first_records, copies_of_both] {
            image[says_where_the_volume_was].fill(0);
        }

        let (_, report) = scan(&image);

        assert!(report.coverage.unattributed_residue > 0, "no volume has it");
        let lost = report
            .lost_files
            .iter()
            .find(|file| file.name == "holiday.jpg")
            .expect("the record still says so");
        assert_eq!(lost.size, jpeg.len() as u64);
        assert!(!lost.timestamps.is_empty(), "it says when as well");
        assert_eq!(lost.folder.as_deref(), Some("/"));
        assert_eq!(lost.source_object, Some(NTFS_FIRST_FILE_AT as u64));
        let census = report.coverage.residue_census;
        assert!(census.seen >= census.valid, "{census:?}");
        assert!(census.valid > 0, "{census:?}");
        assert!(census.non_resident > 0, "{census:?}");
        let counted_by_their_runs: u64 = census.runs.iter().sum();
        assert_eq!(counted_by_their_runs, census.non_resident);
    }

    #[derive(Clone, Copy)]
    enum Folder {
        Root,
        Photos,
    }

    impl Folder {
        fn choose<T>(self, root: T, photos: T) -> T {
            match self {
                Self::Root => root,
                Self::Photos => photos,
            }
        }
    }

    const VOLUME_BYTES: usize = 16 * CHUNK;

    fn ntfs_with_files(files: &[(Folder, FilePlan)]) -> Vec<u8> {
        let mut volume = NtfsVolume::new(VOLUME_BYTES);
        let photos = volume.add(NtfsRecord::live("Photos").as_folder());
        for (folder, file) in files {
            let folder = ntfs_reference(folder.choose(NTFS_ROOT, photos), 1);
            volume.add_file(NtfsRecord::live(&file.name).in_folder(folder), file);
        }
        volume.into_bytes()
    }

    fn ext4_with_files(files: &[(Folder, FilePlan)]) -> Vec<u8> {
        let mut volume = Ext4Volume::new(VOLUME_BYTES);
        let photos = volume.folder(EXT4_ROOT, "Photos");
        for (folder, file) in files {
            volume.add(folder.choose(EXT4_ROOT, photos), file);
        }
        volume.into_bytes()
    }

    fn btrfs_with_files(files: &[(Folder, FilePlan)]) -> Vec<u8> {
        let mut volume = BtrfsVolume::new(VOLUME_BYTES);
        let mut leaf = vec![volume.folder("Photos")];
        for (folder, file) in files {
            let mut file = volume.add(file);
            file.parent = folder.choose(file.parent, leaf[0].number);
            leaf.push(file);
        }
        volume.write(BTRFS_FS_TREE, &[&leaf.iter().collect::<Vec<_>>()]);
        volume.commit();
        volume.into_bytes()
    }

    fn apfs_with_files(files: &[(Folder, FilePlan)]) -> Vec<u8> {
        let mut container = ApfsContainer::new(VOLUME_BYTES);
        let mut leaf = vec![container.folder("Photos")];
        for (folder, file) in files {
            let mut file = container.add(file);
            file.parent = folder.choose(file.parent, leaf[0].number);
            leaf.push(file);
        }
        container.write(APFS_VOLUME, &[&leaf.iter().collect::<Vec<_>>()]);
        container.commit();
        container.into_bytes()
    }

    fn card_with_files(mut card: FatVolume, files: &[(Folder, FilePlan)]) -> Vec<u8> {
        let photos = card.folder(FatVolume::ROOT, "Photos", 1);
        for (folder, file) in files {
            let folder = folder.choose(FatVolume::ROOT, photos);
            card.write(folder, &file.name, &file.content);
        }
        card.into_bytes()
    }

    fn volumes_with_files(files: &[(Folder, FilePlan)]) -> Vec<(FsKind, Vec<u8>)> {
        let mut volumes = vec![
            (FsKind::Ntfs, ntfs_with_files(files)),
            (FsKind::Ext4, ext4_with_files(files)),
            (FsKind::Btrfs, btrfs_with_files(files)),
            (FsKind::Apfs, apfs_with_files(files)),
        ];
        let fat12 = (FsKind::Fat12, FatVolume::fat16(4 << 20, FAT_CLUSTER));
        let cards = cards()
            .into_iter()
            .chain([fat12])
            .map(|(kind, card)| (kind, card_with_files(card, files)));
        volumes.extend(cards);
        volumes
    }

    fn file_where_every_system_has_room(name: &str, block: usize, len: usize) -> FilePlan {
        FilePlan::new(name, BTRFS_DATA_AT + block * 4096, len)
    }

    #[test]
    fn what_a_lost_volume_had_and_did_not_come_back_is_listed() {
        const AT: usize = 1 << 20;

        let picture = Jpeg::new().with_entropy_bytes(6000).build();
        let kept = FilePlan::holding("kept.jpg", BTRFS_DATA_AT, &picture);
        let without_its_content = file_where_every_system_has_room;
        let files = [
            (Folder::Photos, kept),
            (Folder::Photos, without_its_content("gone.CR2", 4, 9000)),
            (Folder::Photos, without_its_content("notes.txt", 8, 3000)),
            (Folder::Root, without_its_content("party.avi", 12, 20_000)),
        ];
        for (kind, volume) in volumes_with_files(&files) {
            let disk = Disk::zeroed(AT + volume.len()).with(AT, &volume);

            let (artifacts, report) = scan(&disk.into_bytes());

            assert_eq!(volumes_of(&report), [(kind, Origin::Residual)]);
            assert_eq!(names_of(&artifacts), [Some("kept.jpg")], "{kind:?}");
            let lost = report
                .lost_files
                .iter()
                .map(|file| (file.folder.as_deref(), &*file.name, file.size));
            let expected = [
                (Some("/"), "party.avi", 20_000),
                (Some("/Photos"), "gone.CR2", 9000),
            ];
            assert_eq!(lost.collect::<Vec<_>>(), expected, "{kind:?}");
            for file in &report.lost_files {
                assert!(file.timestamps.modified.is_some(), "{kind:?}");
                assert!(file.source_object.is_some(), "{kind:?}");
            }
        }
    }

    fn volume_with_records(content: &[u8], records: &[NtfsRecord]) -> Vec<u8> {
        let mut volume = NtfsVolume::new(8 * CHUNK);
        volume.write(40, content);
        for record in records {
            volume.add(record.clone());
        }
        volume.into_bytes()
    }

    fn deleted_at_cluster_40(name: &str, size: usize) -> NtfsRecord {
        let clusters = size.div_ceil(NTFS_CLUSTER).max(1) as u64;
        NtfsRecord::deleted(name).stream("", &[(40, clusters)], size as u64)
    }

    #[test]
    fn what_came_back_is_not_called_lost() {
        let picture = photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
        let its_first_half = &picture[..picture.len() / 2];
        let without_the_other_half = resized(its_first_half, picture.len());
        let record = |name| deleted_at_cluster_40(name, picture.len());
        let another_name_for_it = record("other.jpg");
        for (content, records) in [
            (&picture, vec![record("one.jpg")]),
            (&without_the_other_half, vec![record("one.jpg")]),
            (&picture, vec![record("one.jpg"), another_name_for_it]),
        ] {
            let (artifacts, report) = scan(&volume_with_records(content, &records));

            assert_eq!(names_of(&artifacts), [Some("one.jpg")]);
            assert_eq!(report.lost_files, []);
        }
    }

    #[test]
    fn what_did_not_come_back_is_called_lost_unless_it_was_empty() {
        let picture = photo_jpeg(640, 480, 0x51ED_2A11_0000_0004);
        let blank = vec![0x5A; picture.len()];
        let whole = || deleted_at_cluster_40("one.jpg", picture.len());
        let shorter = || deleted_at_cluster_40("one.jpg", 3000);
        let empty = || deleted_at_cluster_40("one.jpg", 0);
        let lost = ["one.jpg"];
        for (content, records, back, lost) in [
            (
                &picture,
                vec![whole(), shorter()],
                vec![Some("one.jpg")],
                &lost[..],
            ),
            (&picture, vec![shorter()], vec![None], &lost),
            (&blank, vec![whole()], vec![], &lost),
            (&blank, vec![empty()], vec![], &[]),
        ] {
            let (artifacts, report) = scan(&volume_with_records(content, &records));

            assert_eq!(names_of(&artifacts), back, "{records:?}");
            assert_eq!(lost_names(&report), lost, "{records:?}");
            for file in &report.lost_files {
                assert_eq!(file.folder.as_deref(), Some("/"));
            }
        }
    }

    #[test]
    fn a_lost_picture_that_two_folders_had_is_listed_in_the_one_that_says_more() {
        let blank = vec![0x5A; 5 * NTFS_CLUSTER];
        let copy = deleted_at_cluster_40("copy.jpg", blank.len());
        let photos = ntfs_reference(NTFS_FIRST_FILE, 1);
        let records = [
            NtfsRecord::live("Photos").as_folder(),
            copy.clone(),
            copy.in_folder(photos),
        ];

        let (artifacts, report) = scan(&volume_with_records(&blank, &records));

        assert_eq!(artifacts, []);
        let lost = only(&report.lost_files);
        assert_eq!(lost.name, "copy.jpg");
        assert_eq!(lost.folder.as_deref(), Some("/Photos"));
    }

    #[test]
    fn a_picture_that_a_volume_of_today_has_is_not_called_lost() {
        let file = file_where_every_system_has_room;
        let before = ntfs_with_files(&[
            (Folder::Photos, file("back.CR2", 0, 9000)),
            (Folder::Photos, file("gone.CR2", 4, 9000)),
        ]);
        let another_with_the_same_name = file("gone.CR2", 4, 9001);
        let today = [
            (Folder::Root, file("BACK.cr2", 0, 9000)),
            (Folder::Photos, another_with_the_same_name),
        ];
        for (kind, today) in volumes_with_files(&today) {
            let (_, report) = scan(&[&*today, &before].concat());

            let expected = [(kind, Origin::Current), (FsKind::Ntfs, Origin::Residual)];
            assert_eq!(volumes_of(&report), expected);
            let lost = only(&report.lost_files);
            assert_eq!((&*lost.name, lost.size), ("gone.CR2", 9000), "{kind:?}");
        }
    }

    #[test]
    fn a_picture_that_was_moved_is_not_called_lost() {
        for (kind, mut card) in cards() {
            let [before, now] = ["before", "now"].map(|name| card.folder(FatVolume::ROOT, name, 1));
            let photo = card.write(before, "photo.jpg", &[1; 9000]);
            let film = card.write(before, "film.avi", &[2; 9000]);
            card.rename(&photo, now, "photo.jpg");
            card.delete(&film);
            card.delete_folder(before);

            let (_, report) = scan(&card.into_bytes());

            assert_eq!(lost_names(&report), ["film.avi"], "{kind:?}");
        }
    }

    #[test]
    fn a_picture_under_the_size_floor_is_not_called_lost() {
        let picture = Jpeg::new().with_entropy_bytes(6000).build();
        let file = FilePlan::holding("small.jpg", 40 * NTFS_CLUSTER, &picture);
        let more_than_it_has = 9000;

        let config = config(4).min_long_side(more_than_it_has);
        let (_, report) = scan_with(&ntfs_volume(6 * CHUNK, &file), config);

        assert_eq!(report.coverage.omitted_assets, 1);
        assert_eq!(report.lost_files, []);
    }

    #[test]
    fn a_picture_without_a_name_is_probably_the_file_of_its_size_and_date() {
        let photo = |taken, seed| Camera::COMPACT.picture((320, 240), taken, seed);
        let five_seconds_before_it_was_written_three_hours_west = "2019:08:11 09:26:35";
        let the_day_before = "2019:08:10 09:31:35";
        let photos = [
            (
                "beach.jpg",
                photo(five_seconds_before_it_was_written_three_hours_west, 1),
            ),
            ("other day.jpg", photo(the_day_before, 2)),
            ("undated.jpg", photo_jpeg(320, 240, 3)),
        ];
        let mut volume = NtfsVolume::new(16 * CHUNK);
        let mut index = Vec::new();
        for ((name, photo), place) in photos.iter().zip([1, 2, 3]) {
            let entry = ntfs_file_name(name, NTFS_CREATED + 1, photo.len() as u64);
            index.push((899 + place, entry));
            volume.write(40 * place, photo);
        }
        volume.write(20, &ntfs_index_buffer(&index, &[]));

        let (artifacts, report) = scan(&volume.into_bytes());

        for (name, photo) in &photos {
            let artifact = artifacts
                .iter()
                .find(|found| found.bytes == *photo)
                .expect(name);
            assert_eq!(artifact.finding.name, None, "nothing leads to its bytes");
            assert!(artifact.finding.timestamps.is_empty());
            let probable = artifact.probable_file.as_ref();
            let file = probable.map(|file| (&*file.name, file.folder.as_deref(), file.size));
            let is_known = *name == "beach.jpg";
            let expected = is_known.then_some((*name, Some("/"), photo.len() as u64));
            assert_eq!(file, expected, "{name}");
        }
        assert_eq!(lost_names(&report), ["other day.jpg", "undated.jpg"]);
    }

    const RECORD: u64 = NTFS_FIRST_FILE;
    const AFTER_THE_SYSTEM: u64 = NTFS_CREATED + 100;

    struct Index {
        entries: Vec<(u64, Vec<u8>)>,
        removed: Option<u64>,
    }

    fn index_with(name: &str, removed: Option<u64>) -> Index {
        Index {
            entries: vec![(RECORD, ntfs_file_name(name, AFTER_THE_SYSTEM, 9000))],
            removed,
        }
    }

    fn names_lost_by_indexes(indexes: &[Index], record: Option<NtfsRecord>) -> Vec<String> {
        const INDEXES_AT: u64 = 20;

        let mut volume = NtfsVolume::new(6 * CHUNK);
        if let Some(record) = record {
            volume.add(record);
        }
        for (cluster, Index { entries, removed }) in (INDEXES_AT..).zip(indexes) {
            volume.write(cluster, &ntfs_index_buffer(entries, removed.as_slice()));
        }

        let (artifacts, report) = scan(&volume.into_bytes());

        assert_eq!(artifacts, []);
        let clusters = INDEXES_AT..INDEXES_AT + indexes.len() as u64;
        for file in &report.lost_files {
            assert_eq!((file.folder.as_deref(), file.size), (Some("/"), 9000));
            assert!(!file.timestamps.is_empty());
            let entry = file.source_object.expect("where its entry lies");
            assert!(clusters.contains(&(entry / NTFS_CLUSTER as u64)), "{entry}");
        }
        lost_names(&report).into_iter().map(str::to_owned).collect()
    }

    #[test]
    fn a_picture_that_only_an_index_lists_is_listed_too() {
        let names = ["beach.jpg", "notes.txt", "party.avi"];
        let the_last_whose_entry_loses_its_number = RECORD + 2;
        for removed in [None, Some(the_last_whose_entry_loses_its_number)] {
            let entries = (0..)
                .zip(names)
                .map(|(index, name)| {
                    let entry = ntfs_file_name(name, AFTER_THE_SYSTEM + index, 9000);
                    (RECORD + index, entry)
                })
                .collect();

            let lost = names_lost_by_indexes(&[Index { entries, removed }], None);

            assert_eq!(lost, ["beach.jpg", "party.avi"]);
        }
    }

    #[test]
    fn a_picture_that_two_indexes_list_is_listed_once() {
        const WRITTEN_AT: usize = 16;

        let whole = |removed| index_with("then.jpg", removed);
        let while_it_was_written = |removed| {
            let mut entry = ntfs_file_name("then.jpg", AFTER_THE_SYSTEM, 5000);
            put(
                &mut entry,
                WRITTEN_AT,
                &(AFTER_THE_SYSTEM + 1).to_le_bytes(),
            );
            Index {
                entries: vec![(RECORD, entry)],
                removed,
            }
        };
        for indexes in [
            [whole(None), while_it_was_written(None)],
            [while_it_was_written(Some(RECORD)), whole(None)],
            [whole(Some(RECORD)), while_it_was_written(Some(RECORD))],
        ] {
            assert_eq!(names_lost_by_indexes(&indexes, None), ["then.jpg"]);
        }
    }

    #[test]
    fn a_picture_that_an_index_lists_by_an_earlier_name_is_not_lost() {
        let file = |name, created| {
            let record = NtfsRecord::live(name).created_at(created);
            Some(record.stream("", &[(40, 1)], 4096))
        };
        let renamed = || file("now.jpg", AFTER_THE_SYSTEM);
        let another_that_has_its_record = || file("later.jpg", AFTER_THE_SYSTEM + 9);
        for (record, removed, lost) in [
            (renamed(), None, &[][..]),
            (renamed(), Some(RECORD), &[]),
            (another_that_has_its_record(), None, &["then.jpg"]),
        ] {
            let index = index_with("then.jpg", removed);
            assert_eq!(names_lost_by_indexes(&[index], record), lost);
        }
    }

    #[test]
    fn what_a_folder_without_a_card_lists_is_listed() {
        for (kind, mut card) in cards() {
            let folder = card.folder(FatVolume::ROOT, "DCIM", 1);
            card.write(folder, "a photograph.jpg", &[1; 9000]);
            card.write(folder, "notes.txt", &[2; 100]);
            let film = card.write(folder, "party.avi", &[3; 5000]);
            card.delete(&film);
            let draft = card.write(folder, "draft.jpg", &[4; 3000]);
            card.rename(&draft, folder, "final.jpg");
            let folder_at = FIRST_PARTITION_BEFORE_VISTA + card.offset_of(folder);
            let the_folder_alone = without_boot_sectors_or_root(kind, card);

            let (artifacts, report) = scan(&disk_with_card(&the_folder_alone));

            assert_eq!(artifacts, []);
            assert_eq!(report.volumes, []);
            let expected = ["a photograph.jpg", "final.jpg", "party.avi"];
            assert_eq!(lost_names(&report), expected, "{kind:?}");
            for file in &report.lost_files {
                assert_eq!(file.folder, None);
                assert_eq!(file.source_object, Some(folder_at as u64));
            }
        }
    }

    #[test]
    fn what_a_file_of_today_has_in_it_is_not_called_lost() {
        const FILE: &str = "disk.img";

        let listed = ntfs_file_name("listed.jpg", NTFS_CREATED, 9000);
        let index = ntfs_index_buffer(&[(40, listed)], &[]);
        let record = NtfsRecord::live("recorded.jpg")
            .stream("", &[(9, 1)], 3000)
            .into_bytes(41, NTFS_RECORD);
        for (_, mut card) in cards() {
            card.write(FatVolume::ROOT, "kept.jpg", &[1; 9000]);
            let deleted = card.write(FatVolume::ROOT, "gone.jpg", &[2; 5000]);
            card.delete(&deleted);
            let content = [&card.into_bytes()[..1 << 20], &index, &record].concat();
            let file = FilePlan::holding(FILE, 400 * NTFS_CLUSTER, &content);
            let deleted_in_it = &["gone.jpg"][..];
            let all = &["gone.jpg", "kept.jpg", "listed.jpg", "recorded.jpg"];
            for (record, expected) in [
                (NtfsRecord::live(FILE), deleted_in_it),
                (NtfsRecord::deleted(FILE), all),
            ] {
                let mut today = NtfsVolume::new(8 << 20);
                today.add_file(record, &file);

                let (artifacts, report) = scan(&today.into_bytes());

                assert_eq!(artifacts, []);
                assert_eq!(report.volumes.len(), 2);
                let mut lost = lost_names(&report);
                lost.sort_unstable();
                assert_eq!(lost, expected);
            }
        }
    }
}

mod output {
    use std::io::{self, Cursor, Read, Seek, SeekFrom};
    use std::sync::atomic::{AtomicBool, Ordering};

    use argos_engine::carve::BLOCK_BYTES as BLOCK;
    use argos_engine::carve::raster::MAX_DECODE_BYTES;
    use argos_engine::finding::{Confidence, Stage};
    use argos_engine::fixture::images::{Camera, Disk, Jpeg, TAKEN, photo_jpeg};
    use argos_engine::fixture::volumes::{FAT_CLUSTER, FatVolume, FilePlan, ntfs_volume};
    use argos_engine::fixture::{Collected, Collector, ReadCounter, put};
    use argos_engine::triage::Standing;
    use argos_engine::{DEFAULT_MIN_LONG_SIDE, Discard, Medium};

    use super::{
        CHUNK, config, find_by_start, flag_during, names_of, offset, only, position_in, run, scan,
        scan_with, session,
    };

    #[test]
    fn an_image_stored_twice_is_reported_once_with_the_earlier_extent() {
        let jpeg = Jpeg::new().build();
        let image = Disk::filled(3 * CHUNK)
            .with(4096, &jpeg)
            .with(2 * CHUNK, &jpeg);

        let (artifacts, report) = scan(&image.into_bytes());

        let Collected { finding, bytes, .. } = only(&artifacts);
        assert_eq!(finding.start(), offset(4096));
        assert_eq!(*bytes, jpeg);
        assert_eq!(report.coverage.duplicates, 1);
    }

    #[test]
    fn of_several_copies_of_a_picture_the_one_with_a_name_is_kept() {
        const CARD_AT: usize = 16 * CHUNK;

        let jpeg = Jpeg::new().build();
        let file = FilePlan::holding("holiday.jpg", 4 * CHUNK, &jpeg);
        let disk = ntfs_volume(8 * CHUNK, &file);
        let all_of_it_is_on_record = Confidence::FsMetadata;

        let mut card = FatVolume::fat32(4 << 20, FAT_CLUSTER);
        let deleted = card.write(FatVolume::ROOT, "holiday.jpg", &jpeg);
        card.delete(&deleted);
        let card = [vec![0; CARD_AT], card.into_bytes()].concat();
        let on_card = CARD_AT + deleted.plan.offset();
        let only_its_beginning_is = Confidence::ContiguousCarve;

        for (mut image, at, confidence) in [
            (disk, file.offset(), all_of_it_is_on_record),
            (card, on_card, only_its_beginning_is),
        ] {
            for copy in [2 * CHUNK, at + 2 * CHUNK] {
                put(&mut image, copy, &jpeg);
            }

            let (artifacts, report) = scan(&image);

            let finding = &only(&artifacts).finding;
            assert_eq!(finding.name.as_deref(), Some("holiday.jpg"));
            assert_eq!(finding.confidence, confidence);
            assert_eq!(finding.start(), offset(at));
            assert_eq!(report.coverage.duplicates, 2);
            assert_eq!(report.lost_files, []);
        }
    }

    #[test]
    fn of_several_copies_without_a_name_the_one_with_the_most_evidence_is_kept() {
        let photo = photo_jpeg(320, 240, 0xC0FF_EE01);
        let (first_piece, second_piece) = photo.split_at(BLOCK);
        let image = Disk::noisy(96 * BLOCK, 0x51ED_2A11_0000_0002)
            .with(8 * BLOCK, first_piece)
            .with(14 * BLOCK, second_piece)
            .with(60 * BLOCK, &photo);

        let (artifacts, report) = scan(&image.into_bytes());

        let finding = &only(&artifacts).finding;
        assert_eq!(report.coverage.reassembled, 1, "the pieces were joined too");
        assert_eq!(report.coverage.duplicates, 1);
        assert_eq!(finding.confidence, Confidence::ContiguousCarve);
        assert_eq!(finding.start(), offset(60 * BLOCK));
    }

    #[test]
    fn a_named_picture_far_behind_a_cache_is_no_entry_of_it() {
        const ENTRIES: u32 = 8;

        let picture = |seed| photo_jpeg(64, 48, seed);
        let file = FilePlan::holding("holiday.jpg", 80 * CHUNK, &picture(ENTRIES.into()));
        let mut image = ntfs_volume(96 * CHUNK, &file);
        for (entry, at) in (0..ENTRIES).zip((2 * CHUNK..).step_by(4096)) {
            put(&mut image, at, &picture(entry.into()));
        }

        let (artifacts, report) = scan(&image);

        let neighbours = report
            .annotations
            .iter()
            .map(|row| row.same_size_neighbours);
        let names_and_neighbours: Vec<_> =
            names_of(&artifacts).into_iter().zip(neighbours).collect();
        let mut expected = vec![(Some("holiday.jpg"), None)];
        expected.extend([(None, Some(ENTRIES)); 8]);
        assert_eq!(names_and_neighbours, expected);
    }

    #[test]
    fn an_embedded_thumbnail_is_a_separate_lower_tier_artifact() {
        let thumbnail = Jpeg::new().build();
        let picture = Jpeg::new().with_exif_thumbnail(&thumbnail).build();
        let image = Disk::filled(2 * CHUNK).with(4096, &picture);

        let (artifacts, _) = scan(&image.into_bytes());

        let is_thumbnail = |found: &&Collected| found.finding.parent.is_some();
        let (thumbnails, pictures): (Vec<_>, Vec<_>) = artifacts.iter().partition(is_thumbnail);
        let Collected { finding, bytes, .. } = only(&thumbnails);
        assert_eq!(finding.confidence, Confidence::PartialOrThumbnail);
        assert_eq!(finding.parent, Some(offset(4096)));
        assert_eq!(*bytes, thumbnail);
        assert_eq!(only(&pictures).bytes, picture);
    }

    #[test]
    fn an_embedded_thumbnail_outlives_the_picture_it_was_made_of() {
        let thumbnail = Jpeg::new().with_entropy_bytes(256).build();
        let picture = Jpeg::new().with_exif_thumbnail(&thumbnail).build();
        let end_of_the_thumbnail = position_in(&picture, &thumbnail) + thumbnail.len();
        let image = Disk::filled(2 * CHUNK).with(4096, &picture[..end_of_the_thumbnail]);

        let (artifacts, report) = scan(&image.into_bytes());

        assert_eq!(report.rejected_candidates, 0, "it gave a picture back");
        let Collected { finding, bytes, .. } = only(&artifacts);
        assert_eq!(*bytes, thumbnail);
        let though_it_is_whole = finding.confidence;
        assert_eq!(though_it_is_whole, Confidence::PartialOrThumbnail);
        assert_eq!(finding.parent, Some(offset(4096)));
    }

    fn header_of(jpeg: &[u8]) -> &[u8] {
        const SCAN_HEADER_BYTES: usize = 14;

        let scan = jpeg.windows(2).rposition(|pair| pair == [0xFF, 0xDA]);
        &jpeg[..scan.expect("a scan") + SCAN_HEADER_BYTES]
    }

    #[test]
    fn the_thumbnail_of_a_photograph_that_is_gone_is_written_whatever_its_size() {
        let later = "2009:01:01 00:00:00";
        let gone = Camera::COMPACT.picture((1024, 768), TAKEN, 0x7A11);
        let there_as_well = Camera::COMPACT.picture((1024, 768), later, 0x7A12);
        let under_the_floor = Camera::COMPACT.picture((256, 192), later, 0x7A13);
        let disk = Disk::noisy(8 * CHUNK, 0x7A14)
            .with(CHUNK, header_of(&gone))
            .with(2 * CHUNK, header_of(&there_as_well))
            .with(3 * CHUNK, header_of(&under_the_floor))
            .with(4 * CHUNK, &there_as_well);

        let config = config(4).min_long_side(DEFAULT_MIN_LONG_SIDE);
        let (artifacts, report) = scan_with(&disk.into_bytes(), config);

        let [photograph, thumbnail] = &*artifacts else {
            panic!("one photograph and one thumbnail, not {artifacts:?}");
        };
        assert!(photograph.bytes == there_as_well, "{photograph:?}");
        assert_eq!(thumbnail.finding.parent, Some(offset(CHUNK)));
        let is_in_it = gone
            .windows(thumbnail.bytes.len())
            .any(|bytes| bytes == thumbnail.bytes);
        assert!(is_in_it);
        let capture = &thumbnail.capture;
        assert_eq!(capture.model.as_deref(), Some("Compact"));
        assert_eq!(capture.taken.as_deref(), Some(TAKEN));
        let one_of_each_other = 2;
        assert_eq!(report.coverage.omitted_assets, one_of_each_other);
    }

    #[test]
    fn the_thumbnails_of_a_folder_that_is_gone_are_no_cache() {
        let mut disk = Disk::noisy(10 * CHUNK, 0x7A20);
        for (index, at) in (0..9).zip((0..).step_by(CHUNK)) {
            let taken = format!("2008:07:12 15:30:0{index}");
            let photo = Camera::COMPACT.picture((1024, 768), &taken, 0x7A21 + index);
            disk = disk.with(at, header_of(&photo));
        }

        let config = config(4).min_long_side(DEFAULT_MIN_LONG_SIDE);
        let (artifacts, report) = scan_with(&disk.into_bytes(), config);

        assert_eq!(artifacts.len(), 9, "{artifacts:?}");
        for artifact in &artifacts {
            assert!(artifact.finding.parent.is_some(), "{artifact:?}");
        }
        let standings: Vec<_> = report.annotations.iter().map(|row| row.standing).collect();
        assert_eq!(standings, [Standing::CameraNamed; 9]);
    }

    #[test]
    fn a_recovered_photograph_carries_its_camera_and_date_into_the_report() {
        let [nikon_at, partial_at, canon_at] = [1 << 16, 1 << 19, 1 << 21];
        let nikon = Jpeg::new()
            .with_capture(
                "NIKON CORPORATION",
                "NIKON D80",
                "2009:07:14 16:22:05",
                (3872, 2592),
            )
            .with_entropy_bytes(4096)
            .build();
        let canon = Jpeg::new()
            .with_capture(
                "Canon",
                "Canon PowerShot A590",
                "2003:01:02 08:00:00",
                (2048, 1536),
            )
            .with_entropy_bytes(4096)
            .build();
        let without_exif = photo_jpeg(1600, 1200, 0x0CA5_0000_0000_0003);
        let disk = Disk::noisy(3 << 20, 0x0DA7_E000_0000_0001)
            .with(nikon_at, &nikon)
            .with(partial_at, &without_exif[..without_exif.len() * 6 / 10])
            .with(canon_at, &canon);

        let (artifacts, _) = scan_with(&disk.into_bytes(), config(2));

        let found_at = |at| find_by_start(&artifacts, at).expect("a photograph");
        let nikon = &found_at(nikon_at).capture;
        assert_eq!(nikon.model.as_deref(), Some("NIKON D80"));
        assert_eq!(nikon.taken.as_deref(), Some("2009:07:14 16:22:05"));
        assert_eq!(nikon.pixels, Some((3872, 2592)));
        let canon = &found_at(canon_at).capture;
        assert_eq!(canon.make.as_deref(), Some("Canon"));
        assert_eq!(canon.taken.as_deref(), Some("2003:01:02 08:00:00"));
        let Collected {
            finding, capture, ..
        } = found_at(partial_at);
        assert_eq!(finding.confidence, Confidence::PartialOrThumbnail);
        assert!(capture.is_empty(), "it says nothing of itself: {capture:?}");
    }

    #[test]
    fn a_picture_that_cannot_be_decoded_is_still_measured_by_its_frame() {
        let without_tables = Jpeg::new().without_tables().build();
        let disk = Disk::filled(4 * CHUNK)
            .with(64 * 1024, &without_tables)
            .into_bytes();
        for (floor, written, omitted) in [(0, 1, 0), (DEFAULT_MIN_LONG_SIDE, 0, 1)] {
            let (artifacts, report) = scan_with(&disk, config(2).min_long_side(floor));

            assert_eq!(artifacts.len(), written, "{artifacts:?}");
            assert_eq!(report.coverage.omitted_assets, omitted, "it is on record");
        }
    }

    #[test]
    fn an_artifact_is_read_off_the_medium_once_after_it_is_found() {
        let mut disk = Disk::noisy(4 << 20, 0x51ED_0AB7);
        for (index, at) in (0..8).zip((1 << 18..).step_by(1 << 18)) {
            disk = disk.with(at, &photo_jpeg(640, 480, 0x51 + index));
        }
        let image = disk.into_bytes();
        let counter = ReadCounter::default();
        let view = counter.counting(Cursor::new(&image));
        let session = session(config(1).previews(true));

        let (artifacts, _) = run(&session, vec![view], image.len(), &Discard);

        assert_eq!(artifacts.len(), 8);
        let written: u64 = artifacts.iter().map(|found| found.bytes.len() as u64).sum();
        let read_beyond_the_sweep = counter.bytes() - image.len() as u64;
        let with_one_more_pass = 4 * written;
        assert!(
            read_beyond_the_sweep < with_one_more_pass,
            "{read_beyond_the_sweep} bytes read to write {written}"
        );
    }

    struct ChangesAfterOneRead<'a> {
        inner: Cursor<&'a [u8]>,
        changing_byte: u64,
        is_writing: &'a AtomicBool,
        was_read: bool,
    }

    impl Read for ChangesAfterOneRead<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let index = self
                .changing_byte
                .checked_sub(self.inner.position())
                .and_then(|index| usize::try_from(index).ok());
            let read = self.inner.read(buf)?;
            if let Some(byte) = index.and_then(|index| buf[..read].get_mut(index))
                && self.is_writing.load(Ordering::Acquire)
            {
                *byte ^= u8::from(self.was_read);
                self.was_read = true;
            }
            Ok(read)
        }
    }

    impl Seek for ChangesAfterOneRead<'_> {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn a_medium_that_answers_differently_the_second_time_ends_the_scan() {
        const AT: usize = 64 * 1024;

        let read_twice = Jpeg::new()
            .with_entropy_bytes(MAX_DECODE_BYTES / 8 * 9)
            .build();
        assert!(read_twice.len() > MAX_DECODE_BYTES, "too large to hold");
        let disk = Disk::filled(read_twice.len() + 2 * AT)
            .with(AT, &read_twice)
            .into_bytes();

        let steady = vec![Cursor::new(&disk)];
        let (artifacts, _) = run(&session(config(1)), steady, disk.len(), &Discard);
        assert!(only(&artifacts).bytes == read_twice, "stored whole");

        let is_writing = AtomicBool::new(false);
        let changing = ChangesAfterOneRead {
            inner: Cursor::new(&disk),
            changing_byte: (AT + read_twice.len() / 2) as u64,
            is_writing: &is_writing,
            was_read: false,
        };
        let medium = Medium::new(vec![changing], disk.len() as u64).expect("a view");
        let mut sink = Collector::new();
        let progress = flag_during(Stage::Report, &is_writing);
        let ended = session(config(1)).start(medium, &mut sink, &progress);

        let err = ended.expect_err("nothing read from this medium can be trusted");
        assert!(err.to_string().contains("different bytes"), "{err}");
        assert!(sink.artifacts().is_empty(), "nothing of it was kept");
    }
}

mod damage {
    use std::io::Cursor;
    use std::ops::Range;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use argos_engine::carve::BLOCK_BYTES as BLOCK;
    use argos_engine::finding::{ByteRange, Confidence, Spans, Stage};
    use argos_engine::fixture::images::{Camera, Disk, Jpeg, Noise, TAKEN, photo_jpeg};
    use argos_engine::fixture::volumes::{FatVolume, FilePlan, NTFS_RECORD, SECTOR, ntfs_volume};
    use argos_engine::fixture::{Collected, Events, range};
    use argos_engine::store::{Balance, Coverage};
    use argos_engine::{ScanEvent, ScanReport};

    use super::{
        CHUNK, Intercepted, NTFS_PARTITION, ONLY_CARVING, OnEvent, config, fail_if, ntfs_with_live,
        offset, only, only_photograph, overlap, partition_table, position_in, run, scan_view,
        scan_with, session, total,
    };

    fn scan_damaged(image: &[u8], bad: Range<usize>) -> (Vec<Collected>, ScanReport) {
        let first = bad.start / BLOCK * BLOCK;
        let blocks_with_some_of_it = range(first, bad.end.next_multiple_of(BLOCK) - first);
        let bad = bad.start as u64..bad.end as u64;
        let view = Intercepted {
            inner: Cursor::new(image),
            before_read: |read: &Range<u64>| fail_if(overlap(read, &bad)),
        };

        let config = config(2).chunk_bytes(image.len());
        let (artifacts, report) = scan_view(&view, image.len(), config);

        assert_eq!(report.unreadable, [blocks_with_some_of_it]);
        assert!(!report.is_complete(), "some of it is not known");
        for extent in artifacts.iter().flat_map(|found| &found.finding.extents) {
            assert!(!extent.overlaps(blocks_with_some_of_it));
        }
        (artifacts, report)
    }

    const fn sector(at: usize) -> Range<usize> {
        at..at + SECTOR
    }

    #[test]
    fn an_unreadable_region_is_reported_and_never_recovered_from() {
        let (readable, damaged) = (4096, CHUNK + 8192);
        let jpeg = Jpeg::new().build();
        let image = Disk::filled(3 * CHUNK)
            .with(readable, &jpeg)
            .with(damaged, &jpeg)
            .into_bytes();

        let (artifacts, _) = scan_damaged(&image, damaged..damaged + jpeg.len());

        assert_eq!(only(&artifacts).finding.start(), offset(readable));
    }

    fn draw_bad_sectors(noise: &mut Noise, sectors: usize) -> Vec<Range<u64>> {
        let anywhere = sectors;
        let some_blocks_from_each_other = 1 + noise.below(600);
        let within = [anywhere, some_blocks_from_each_other][noise.below(2)];
        let from = noise.below(sectors - within + 1);
        let mut bad = Vec::new();
        for _ in 0..=noise.below(5) {
            let count = [1, 1, 1 + noise.below(200), 1 + noise.below(900)][noise.below(4)];
            let first = (from + noise.below(within)).min(sectors - count);
            bad.push((first * SECTOR) as u64..((first + count) * SECTOR) as u64);
        }
        bad
    }

    fn sweep_damaged(medium: &[u8], bad: &[Range<u64>], chunk: usize) -> (Vec<ByteRange>, u64) {
        let failed_reads = AtomicU64::new(0);
        let view = Intercepted {
            inner: Cursor::new(medium),
            before_read: |read: &Range<u64>| {
                let fails = bad.iter().any(|bad| overlap(read, bad));
                failed_reads.fetch_add(fails.into(), Ordering::Release);
                fail_if(fails)
            },
        };
        let events = Events::new();

        let session = session(config(1).chunk_bytes(chunk).stages(ONLY_CARVING));
        let (_, report) = run(&session, vec![view], medium.len(), &events);

        let mut told = events.seen();
        told.retain(|event| matches!(event, ScanEvent::RegionUnreadable { .. }));
        let recorded: Vec<_> = report
            .unreadable
            .iter()
            .map(|&range| ScanEvent::RegionUnreadable { range })
            .collect();
        assert_eq!(told, recorded, "{bad:?} in chunks of {chunk}");
        (report.unreadable, failed_reads.into_inner())
    }

    fn assert_damage_is_narrowed_down(range: &Range<u64>, bad: &[Range<u64>]) {
        const BLOCK_BYTES: u64 = BLOCK as u64;

        let is_damaged = |block: u64| {
            let block = block..block + BLOCK_BYTES;
            bad.iter().any(|bad| overlap(bad, &block))
        };
        assert!(is_damaged(range.start), "{range:?} of {bad:?}");
        let last_block = range.end - BLOCK_BYTES;
        assert!(is_damaged(last_block), "{range:?} of {bad:?}");
        let mut readable = 0;
        for block in (range.start..range.end).step_by(BLOCK) {
            let is_readable = !is_damaged(block);
            readable = if is_readable {
                readable + BLOCK_BYTES
            } else {
                0
            };
            let in_front_of_that = block + BLOCK_BYTES - readable - range.start;
            assert!(
                readable < in_front_of_that,
                "{readable} bytes that read at {block} in {range:?} of {bad:?}"
            );
        }
    }

    fn most_failed_reads(range: &Range<u64>, chunk: usize) -> u64 {
        const SPAN: u64 = 64 * 1024;

        let len = range.end - range.start;
        let one_for_each_span = len / SPAN + 2;
        let chunks = len / chunk as u64 + 2;
        let for_the_chunk_and_both_ends = 3;
        let whenever_it_is_twice_as_long = u64::from((len / BLOCK as u64).ilog2());
        one_for_each_span + chunks * (for_the_chunk_and_both_ends + whenever_it_is_twice_as_long)
    }

    #[test]
    fn damage_is_told_of_once_and_with_nothing_around_it_that_reads() {
        let mut noise = Noise::new(0x5EED_0BAD_5EC7_000B);
        let medium = vec![0; 24 * CHUNK];
        for _ in 0..120 {
            let chunk = CHUNK << noise.below(4);
            let bad = draw_bad_sectors(&mut noise, medium.len() / SECTOR);

            let (unreadable, failed_reads) = sweep_damaged(&medium, &bad, chunk);

            let case = format!("{bad:?} in chunks of {chunk}");
            let damaged: Spans = unreadable.iter().copied().collect();
            for sector in bad.iter().flat_map(|bad| bad.clone().step_by(SECTOR)) {
                assert!(damaged.contains(sector), "{case}: sector at {sector}");
            }
            let ranges: Vec<Range<u64>> = unreadable.into_iter().map(Into::into).collect();
            let are_apart = ranges.windows(2).all(|two| two[0].end < two[1].start);
            assert!(are_apart, "{case}: {ranges:?}");
            for range in &ranges {
                assert_damage_is_narrowed_down(range, &bad);
            }
            let most: u64 = ranges
                .iter()
                .map(|range| most_failed_reads(range, chunk))
                .sum();
            assert!(failed_reads <= most, "{case}: {failed_reads} of {most}");
        }
    }

    const VOLUME_AT: usize = CHUNK;
    const DAMAGED_AT: usize = 3 * CHUNK;
    const PHOTO_AT: usize = 4 * CHUNK;
    const COPY_AT: usize = 5 * CHUNK;
    const ERASED_AT: usize = 6 * CHUNK;
    const ORPHANED_AT: usize = 7 * CHUNK;
    const NOISE_AT: usize = 8 * CHUNK;

    fn disk_with_all_that_a_balance_counts(photo: &[u8]) -> Vec<u8> {
        let file = FilePlan::new("kept.txt", 20 * BLOCK, 3 * BLOCK);
        let volume = ntfs_with_live(2 * CHUNK, &file);
        let table = partition_table(VOLUME_AT, volume.len(), NTFS_PARTITION);
        let rest_of_its_last_block = photo.len().next_multiple_of(BLOCK) - photo.len();
        let no_jpeg = [0xFF, 0x01].repeat(rest_of_its_last_block / 2);
        let photo_and_no_other_behind_it = [photo, &no_jpeg].concat();
        let orphaned = &photo_jpeg(1024, 768, 0x51ED_2A11_0000_0071)[4 * BLOCK..9 * BLOCK];
        Disk::noisy(NOISE_AT + CHUNK, 0x51ED_2A11_0000_0072)
            .with(0, &vec![0; CHUNK])
            .with(0, &table)
            .with(VOLUME_AT, &volume)
            .with(DAMAGED_AT, photo)
            .with(PHOTO_AT, &photo_and_no_other_behind_it)
            .with(COPY_AT, &photo_and_no_other_behind_it)
            .with(ERASED_AT, &vec![0xFF; CHUNK])
            .with(ORPHANED_AT, orphaned)
            .into_bytes()
    }

    #[test]
    fn the_balance_says_what_every_byte_of_the_medium_is() {
        let photo = photo_jpeg(640, 480, 0x51ED_2A11_0000_0070);
        assert!(photo.len() <= CHUNK - BLOCK, "it fits into one chunk");
        let image = disk_with_all_that_a_balance_counts(&photo);

        let (artifacts, report) = scan_damaged(&image, DAMAGED_AT..DAMAGED_AT + CHUNK);

        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        let records_of_five_files = 5 * NTFS_RECORD;
        let copy_of_the_first_records = BLOCK;
        let a_bit_for_each_cluster = 2 * CHUNK / BLOCK / 8;
        let file = 3 * BLOCK;
        let in_use =
            records_of_five_files + copy_of_the_first_records + a_bit_for_each_cluster + file;
        let front_volume_and_erased = 4 * CHUNK;
        let partition_table = BLOCK;
        let boot_sectors_and_bitmap = 3 * BLOCK;
        let records_and_their_copy = 5 * BLOCK;
        let blank = front_volume_and_erased
            - (partition_table + boot_sectors_and_bitmap + records_and_their_copy + file);
        let expected = Balance {
            unreadable: CHUNK as u64,
            recovered: 2 * photo.len() as u64,
            in_use: in_use as u64,
            blank: blank as u64,
            orphaned_jpeg: 5 * BLOCK as u64,
            other: 0,
        };
        let other = image.len() as u64 - total(&expected);
        assert_eq!(report.coverage.balance, Some(Balance { other, ..expected }));
    }

    #[test]
    fn the_balance_of_a_part_of_a_medium_is_that_of_the_part() {
        let photo = photo_jpeg(640, 480, 0x51ED_2A11_0000_0070);
        let image = disk_with_all_that_a_balance_counts(&photo);
        let three_of_five_orphaned_blocks_on = offset(ORPHANED_AT + 2 * BLOCK);
        let part = config(4).range(three_of_five_orphaned_blocks_on..offset(NOISE_AT));

        let (_, report) = scan_with(&image, part);

        let expected = Balance {
            orphaned_jpeg: 3 * BLOCK as u64,
            other: (CHUNK - 5 * BLOCK) as u64,
            ..Balance::default()
        };
        assert_eq!(report.coverage.balance, Some(expected));
    }

    const LAST_SECTOR_OF_ITS_BLOCK: usize = CHUNK + BLOCK - SECTOR;

    #[test]
    fn a_recovery_lost_to_neighbouring_damage_is_counted_rather_than_vanishing() {
        let jpeg = Jpeg::new().build();
        let half_in_the_damaged_block = CHUNK - jpeg.len() / 2;
        let end = half_in_the_damaged_block + jpeg.len();
        assert!(end < LAST_SECTOR_OF_ITS_BLOCK, "all of it reads");
        let image = Disk::filled(4 * CHUNK)
            .with(half_in_the_damaged_block, &jpeg)
            .into_bytes();

        let (artifacts, report) = scan_damaged(&image, sector(LAST_SECTOR_OF_ITS_BLOCK));

        assert_eq!(report.coverage.dropped_unreadable, 1);
        let Collected { finding, bytes, .. } = only(&artifacts);
        assert_eq!(finding.confidence, Confidence::PartialOrThumbnail);
        assert_eq!(finding.start(), offset(half_in_the_damaged_block));
        assert_eq!(*bytes, image[half_in_the_damaged_block..CHUNK]);
        assert_eq!(finding.declared_size, None, "its end is not known");
    }

    #[test]
    fn a_file_on_record_that_is_lost_to_neighbouring_damage_is_counted_too() {
        let file = FilePlan::holding("beach.jpg", CHUNK, &Jpeg::new().build());
        let image = ntfs_volume(4 * CHUNK, &file);

        let (artifacts, report) = scan_damaged(&image, sector(LAST_SECTOR_OF_ITS_BLOCK));

        assert_eq!(artifacts, []);
        let Coverage {
            dropped_unreadable,
            metadata_unconfirmed,
            ..
        } = report.coverage;
        assert_eq!((dropped_unreadable, metadata_unconfirmed), (1, 0));
    }

    #[test]
    fn a_photograph_comes_back_around_the_bad_sector_in_it() {
        const A_UNIT_AT_MOST: u64 = 512;
        const ENOUGH_TO_FIND_THE_NEXT_UNIT: u64 = BLOCK as u64;

        let photo = Camera::COMPACT.picture((1024, 768), TAKEN, 0x000A_0021);
        let mut card = FatVolume::fat32(4 << 20, BLOCK);
        let file = card.write(FatVolume::ROOT, "holiday.jpg", &photo);
        card.delete(&file);
        let start = file.plan.offset();
        let bad = start + photo.len() / 2;

        let (artifacts, report) = scan_damaged(&card.into_bytes(), bad..bad + 1);

        let photograph = &only_photograph(&artifacts).finding;
        assert_eq!(photograph.confidence, Confidence::Rebuilt);
        assert_eq!(photograph.name.as_deref(), Some("holiday.jpg"));
        let [head, tail] = *photograph.extents else {
            panic!("two parts, not {:?}", photograph.extents);
        };
        assert_eq!(head.start, offset(start));
        assert_eq!(tail.end(), Some(offset(start + photo.len())));
        let damaged = only(&report.unreadable);
        let lost_in_front = damaged.start.get() - head.end_saturating().get();
        let lost_behind = tail.start.get() - damaged.end_saturating().get();
        assert!(lost_in_front < A_UNIT_AT_MOST, "{lost_in_front} bytes");
        assert!(
            lost_behind < ENOUGH_TO_FIND_THE_NEXT_UNIT,
            "{lost_behind} bytes"
        );
        let Coverage {
            rebuilt,
            dropped_unreadable,
            ..
        } = report.coverage;
        assert_eq!((rebuilt, dropped_unreadable), (1, 1));
    }

    const A_UNIT_OF_A_DRAWN_PHOTOGRAPH: usize = 256;

    #[test]
    fn a_picture_comes_back_up_to_the_bad_sector_in_it() {
        const AT: usize = 4096;

        let photo = photo_jpeg(1280, 960, 0x5EED_0BAD_5EC7_0001);
        let up_to_the_end_of_the_damaged_block = &photo[..CHUNK + BLOCK - AT];
        let image = Disk::noisy(4 * CHUNK, 0x5EED_0BAD_5EC7_0002)
            .with(AT, up_to_the_end_of_the_damaged_block)
            .into_bytes();

        let (artifacts, report) = scan_damaged(&image, sector(CHUNK + 1000));

        let Collected { finding, bytes, .. } = only(&artifacts);
        assert_eq!(finding.confidence, Confidence::PartialOrThumbnail);
        assert_eq!(finding.start(), offset(AT));
        assert_eq!(*bytes, photo[..bytes.len()]);
        let lost_in_front = CHUNK - (AT + bytes.len());
        assert!(
            lost_in_front < A_UNIT_OF_A_DRAWN_PHOTOGRAPH,
            "{lost_in_front}"
        );
        let Coverage {
            partial_prefixes,
            dropped_unreadable,
            ..
        } = report.coverage;
        assert_eq!((partial_prefixes, dropped_unreadable), (1, 1));
    }

    #[test]
    fn a_picture_right_in_front_of_a_bad_sector_comes_back_whole() {
        let photo = photo_jpeg(640, 480, 0x5EED_0BAD_5EC7_0003);
        let bad = 2 * CHUNK;
        let image = Disk::noisy(4 * CHUNK, 0x5EED_0BAD_5EC7_0004)
            .with(bad - photo.len(), &photo)
            .into_bytes();

        let (artifacts, report) = scan_damaged(&image, sector(bad));

        let whole = only(&artifacts);
        assert_eq!(whole.finding.confidence, Confidence::ContiguousCarve);
        assert_eq!(whole.bytes, photo);
        assert_eq!(report.coverage.dropped_unreadable, 0);
    }

    #[test]
    fn a_picture_is_put_together_from_pieces_on_either_side_of_a_bad_sector() {
        let photo = photo_jpeg(640, 480, 0x5EED_0BAD_5EC7_0005);
        let (first, second) = photo.split_at(5 * BLOCK);
        let image = Disk::noisy(4 * CHUNK, 0x5EED_0BAD_5EC7_0006)
            .with(CHUNK - 2 * BLOCK - first.len(), first)
            .with(2 * CHUNK, second)
            .into_bytes();

        let (artifacts, _) = scan_damaged(&image, sector(CHUNK));

        let whole = only(&artifacts);
        assert_eq!(whole.finding.confidence, Confidence::Reassembled);
        assert_eq!(whole.bytes, photo);
    }

    #[test]
    fn a_thumbnail_in_front_of_a_bad_sector_comes_back() {
        let thumbnail = photo_jpeg(320, 240, 0x5EED_0BAD_5EC7_0007);
        let photo = Jpeg::new().with_exif_thumbnail(&thumbnail).build();
        let end_of_the_thumbnail = position_in(&photo, &thumbnail) + thumbnail.len();
        let at = CHUNK - end_of_the_thumbnail;
        let image = Disk::noisy(3 * CHUNK, 0x5EED_0BAD_5EC7_0008).with(at, &photo);

        let (artifacts, _) = scan_damaged(&image.into_bytes(), sector(CHUNK));

        let found = only(&artifacts);
        assert_eq!(found.finding.parent, Some(offset(at)));
        assert_eq!(found.bytes, thumbnail);
    }

    const PHOTO_BEFORE_THE_LOST_SECTOR: usize = 4096;
    const LOST_IN_THE_VALIDATION: usize = CHUNK + 1000;

    fn scan_while_a_sector_is_lost(photo: &[u8], reads_again: bool) -> Collected {
        const LOST_BEFORE_THE_SCAN: usize = 7 * CHUNK;

        let image = Disk::noisy(8 * CHUNK, 0x5EED_0BAD_5EC7_000A)
            .with(PHOTO_BEFORE_THE_LOST_SECTOR, photo)
            .into_bytes();
        let is_lost = AtomicBool::new(false);
        let progress = OnEvent(|event| {
            if let ScanEvent::StageStarted { stage, .. } = event {
                let is_validating = stage == Stage::Validation;
                if is_validating || reads_again {
                    is_lost.store(is_validating, Ordering::Release);
                }
            }
        });
        let [before, later] = [LOST_BEFORE_THE_SCAN, LOST_IN_THE_VALIDATION].map(|at| at as u64);
        let sector = |at: u64| at..at + SECTOR as u64;
        let view = Intercepted {
            inner: Cursor::new(&image),
            before_read: |read: &Range<u64>| {
                let is_lost = is_lost.load(Ordering::Acquire) && overlap(read, &sector(later));
                fail_if(is_lost || overlap(read, &sector(before)))
            },
        };

        let (mut artifacts, report) = run(&session(config(1)), vec![view], image.len(), &progress);

        let recorded: Spans = report.unreadable.into_iter().collect();
        assert!(recorded.contains(before) && !recorded.contains(later));
        assert_eq!(artifacts.len(), 1, "{artifacts:?}");
        artifacts.remove(0)
    }

    #[test]
    fn a_sector_that_stops_reading_after_the_sweep_costs_little_more_than_it_held() {
        const READ_AHEAD: usize = 64 * 1024;

        let photo = photo_jpeg(1280, 960, 0x5EED_0BAD_5EC7_0009);

        let Collected { finding, bytes, .. } = scan_while_a_sector_is_lost(&photo, false);

        assert_eq!(finding.confidence, Confidence::PartialOrThumbnail);
        assert_eq!(bytes, photo[..bytes.len()]);
        let lost = LOST_IN_THE_VALIDATION - (PHOTO_BEFORE_THE_LOST_SECTOR + bytes.len());
        assert!(
            lost < READ_AHEAD + A_UNIT_OF_A_DRAWN_PHOTOGRAPH,
            "{lost} bytes"
        );
    }

    #[test]
    fn a_sector_that_reads_again_when_an_artifact_is_written_costs_nothing() {
        let photo = photo_jpeg(1280, 960, 0x5EED_0BAD_5EC7_0009);

        let Collected { finding, bytes, .. } = scan_while_a_sector_is_lost(&photo, true);

        assert_eq!(finding.confidence, Confidence::ContiguousCarve);
        assert_eq!(bytes, photo);
    }
}

mod session {
    use std::io::Cursor;
    use std::ops::Range;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use argos_engine::carve::BLOCK_BYTES as BLOCK;
    use argos_engine::finding::Stage;
    use argos_engine::fixture::images::{
        Disk, Jpeg, fragmented, fragmented_on_sparse_disk, photo_jpeg,
    };
    use argos_engine::fixture::volumes::{
        FAT_CLUSTER, FatVolume, FilePlan, NTFS_CLUSTER, NTFS_CREATED, NTFS_RECORD, NtfsRecord,
        NtfsVolume, ntfs_file_name, ntfs_index_buffer, ntfs_volume,
    };
    use argos_engine::fixture::{Collected, Collector, Events, put};
    use argos_engine::{
        Discard, Medium, ProgressSink, RunState, ScanError, ScanEvent, ScanReport, ScanSession,
        Unit,
    };

    use super::{
        CHUNK, Intercepted, OnEvent, config, disk_with_images, flag_during, lost_names, names_of,
        run, scan, scan_with, session,
    };

    fn run_on(
        session: &ScanSession,
        image: &[u8],
        progress: &dyn ProgressSink,
    ) -> (Vec<Collected>, ScanReport) {
        run(session, vec![Cursor::new(image); 2], image.len(), progress)
    }

    fn scan_cancelled_when(
        is_moment: impl Fn(&ScanEvent) -> bool + Send + Sync,
        image: &[u8],
    ) -> (Vec<Collected>, ScanReport) {
        let session = session(config(2));
        let progress = OnEvent(|event| {
            if is_moment(&event) {
                session.cancel();
            }
        });
        let (artifacts, report) = run_on(&session, image, &progress);
        assert_eq!(report.state, RunState::Cancelled);
        assert_eq!(session.state(), RunState::Cancelled);
        (artifacts, report)
    }

    fn scan_cancelled_where_a_file_lies(at: usize, image: &[u8]) -> (Vec<Collected>, ScanReport) {
        let session = session(config(1));
        let is_recovering = AtomicBool::new(false);
        let view = Intercepted {
            inner: Cursor::new(image),
            before_read: |read: &Range<u64>| {
                if is_recovering.load(Ordering::Acquire) && read.contains(&(at as u64)) {
                    session.cancel();
                }
                Ok(())
            },
        };
        let progress = flag_during(Stage::Filesystem, &is_recovering);
        let (artifacts, report) = run(&session, vec![view], image.len(), &progress);
        assert_eq!(report.state, RunState::Cancelled);
        (artifacts, report)
    }

    #[test]
    fn cancelling_stops_the_scan_and_keeps_what_was_already_found() {
        let (image, _) = disk_with_images(2);
        let is_first_chunk = |event: &ScanEvent| matches!(event, ScanEvent::StageProgress { .. });

        let (_, report) = scan_cancelled_when(is_first_chunk, &image);

        let swept = report.coverage.bytes_swept;
        assert!(swept < image.len() as u64, "{swept} bytes were still read");
    }

    #[test]
    fn a_cancelled_run_calls_nothing_lost_that_it_did_not_look_for() {
        const PHOTO_AT: usize = 40 * NTFS_CLUSTER;

        let photo = FilePlan::holding("photo.jpg", PHOTO_AT, &photo_jpeg(320, 240, 1));
        let listed = ntfs_file_name("listed.jpg", NTFS_CREATED + 100, 9000);
        let recorded = NtfsRecord::live("recorded.jpg").stream("", &[(9, 1)], 3000);
        let mut volume = NtfsVolume::new(8 * CHUNK);
        volume.add_file(NtfsRecord::deleted("photo.jpg"), &photo);
        volume.write(20, &ntfs_index_buffer(&[(900, listed)], &[]));
        volume.write(22, &recorded.into_bytes(901, NTFS_RECORD));
        let image = volume.into_bytes();
        let has_read_all_records = |event: &ScanEvent| {
            let stage = Stage::Validation;
            matches!(event, ScanEvent::StageStarted { stage: started, .. } if *started == stage)
        };

        let (_, whole) = scan(&image);
        let (_, before_a_volume_was_looked_for) = scan_cancelled_when(has_read_all_records, &image);
        let (_, among_the_records) = scan_cancelled_where_a_file_lies(PHOTO_AT, &image);

        assert_eq!(lost_names(&whole), ["listed.jpg", "recorded.jpg"]);
        assert_eq!(lost_names(&before_a_volume_was_looked_for), ["listed.jpg"]);
        assert_eq!(lost_names(&among_the_records), [""; 0]);
    }

    #[test]
    fn cancelling_in_the_middle_of_a_volume_keeps_the_files_found_before() {
        let mut card = FatVolume::exfat(1 << 20, FAT_CLUSTER);
        let from_the_smallest_on = [(160, 1), (320, 2), (640, 3)].map(|(width, seed)| {
            let photo = photo_jpeg(width, 240, seed);
            card.write(FatVolume::ROOT, &format!("photo {seed}.jpg"), &photo)
        });
        for file in &from_the_smallest_on {
            card.delete(file);
        }
        let second = from_the_smallest_on[1].plan.offset();

        let (artifacts, report) = scan_cancelled_where_a_file_lies(second, &card.into_bytes());

        let names = [Some("photo 1.jpg"), Some("photo 2.jpg")];
        assert_eq!(names_of(&artifacts), names);
        assert_eq!(report.coverage.metadata_unconfirmed, 0);
        assert_eq!(report.lost_files, [], "nobody looked for the last one");
    }

    fn disk_with_24_images() -> Vec<u8> {
        let mut disk = Disk::filled(6 * CHUNK);
        for index in 0..24 {
            let jpeg = Jpeg::new().with_entropy_bytes(512 + index * 3).build();
            disk = disk.with(4096 + index * 8192, &jpeg);
        }
        disk.into_bytes()
    }

    #[test]
    fn cancelling_stops_the_stage_that_writes_artifacts() {
        let image = disk_with_24_images();
        let is_about_to_write = |event: &ScanEvent| {
            let stage = Stage::Report;
            matches!(event, ScanEvent::StageStarted { stage: started, .. } if *started == stage)
        };

        let (written, _) = scan_cancelled_when(is_about_to_write, &image);
        let (all, _) = scan(&image);

        assert_eq!((written.len(), all.len()), (0, 24));
    }

    #[test]
    fn cancelling_the_search_still_writes_what_the_search_found() {
        let image = disk_with_24_images();
        let has_found_all = |event: &ScanEvent| {
            let stage = Stage::Validation;
            matches!(event, ScanEvent::StageFinished { stage: finished, .. } if *finished == stage)
        };

        let (written, _) = scan_cancelled_when(has_found_all, &image);
        let (all, _) = scan(&image);

        assert_eq!((written.len(), all.len()), (24, 24));
    }

    #[test]
    fn pausing_suspends_the_run_until_it_is_resumed() {
        let (image, _) = disk_with_images(2);
        let session = session(config(2));
        session.pause();
        assert_eq!(session.state(), RunState::Paused);

        let (_, report) = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(50));
                session.resume();
            });
            run_on(&session, &image, &Discard)
        });

        assert_eq!(report.state, RunState::Finished);
        assert_eq!(report.coverage.bytes_swept, image.len() as u64);
    }

    fn disk_with_work_for_every_stage() -> Vec<u8> {
        let deleted = FilePlan::holding("holiday.jpg", 128 * 1024, &Jpeg::new().build());
        let volume = ntfs_volume(6 * CHUNK, &deleted);
        let photo = photo_jpeg(320, 240, 0x51ED_2A11_0000_0001);
        let mut disk = fragmented(256 * BLOCK, &photo, &[160 * BLOCK, 180 * BLOCK], BLOCK).disk;
        put(&mut disk, 0, &volume);
        disk
    }

    fn states_told_in(wanted: Stage, seen: &[ScanEvent]) -> Vec<RunState> {
        let mut is_in_it = false;
        let mut states = Vec::new();
        for event in seen {
            match event {
                ScanEvent::StageStarted { stage, .. } if *stage == wanted => is_in_it = true,
                ScanEvent::StageFinished { stage, .. } if *stage == wanted => is_in_it = false,
                ScanEvent::StateChanged { state } if is_in_it => states.push(*state),
                _ => {}
            }
        }
        states
    }

    #[test]
    fn a_pause_is_kept_and_announced_in_whatever_stage_it_lands() {
        let image = disk_with_work_for_every_stage();
        let (expected, _) = scan_with(&image, config(2));
        let where_a_silent_pause_would_never_end = Stage::Carve;
        for stage in [
            Stage::Filesystem,
            Stage::Validation,
            Stage::Reassembly,
            Stage::Report,
            where_a_silent_pause_would_never_end,
        ] {
            let session = session(config(2));
            let events = Events::new();
            let progress = OnEvent(|event| {
                match event {
                    ScanEvent::StageStarted { stage: started, .. } if started == stage => {
                        session.pause();
                    }
                    ScanEvent::StateChanged {
                        state: RunState::Paused,
                    } => session.resume(),
                    _ => {}
                }
                events.emit(event);
            });

            let (artifacts, report) = run_on(&session, &image, &progress);

            let states = states_told_in(stage, &events.seen());
            assert_eq!(states, [RunState::Paused, RunState::Running], "{stage}");
            assert_eq!(report.state, RunState::Finished);
            assert_eq!(artifacts, expected, "{stage}");
        }
    }

    #[test]
    fn a_sink_that_refuses_an_artifact_stops_the_scan() {
        let (image, _) = disk_with_images(3);
        let medium = Medium::new(vec![Cursor::new(&image); 2], image.len() as u64);
        let mut sink = Collector::failing_at(1);
        let events = Events::new();

        let ended = session(config(2)).start(medium.expect("two views"), &mut sink, &events);

        assert!(matches!(ended, Err(ScanError::Sink(_))), "{ended:?}");
        let finished = ScanEvent::StateChanged {
            state: RunState::Finished,
        };
        assert!(!events.seen().contains(&finished));
        assert_eq!(sink.artifacts().len(), 1, "what came before it stays");
    }

    fn events_of_a_scan(image: &[u8]) -> (Vec<ScanEvent>, ScanReport) {
        let events = Events::new();
        let (_, report) = run_on(&session(config(2)), image, &events);
        (events.seen(), report)
    }

    fn announced(wanted: Stage, seen: &[ScanEvent]) -> Option<(Unit, u64)> {
        seen.iter().find_map(|event| match event {
            ScanEvent::StageStarted { stage, unit, total } if *stage == wanted => {
                Some((*unit, *total))
            }
            _ => None,
        })
    }

    fn progress_of(wanted: Stage, seen: &[ScanEvent]) -> Vec<(Unit, u64, u64)> {
        seen.iter()
            .filter_map(|event| match event {
                ScanEvent::StageProgress {
                    stage,
                    unit,
                    done,
                    total,
                } if *stage == wanted => Some((*unit, *done, *total)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn progress_events_bracket_every_stage_and_carry_no_content() {
        const CHUNKS_AND_THE_OTHER_STAGES: usize = 16;

        let (image, _) = disk_with_images(1);

        let (seen, _) = events_of_a_scan(&image);

        for state in [RunState::Running, RunState::Finished] {
            assert!(
                seen.contains(&ScanEvent::StateChanged { state }),
                "{state:?}"
            );
        }
        let stages = [
            Stage::Carve,
            Stage::Filesystem,
            Stage::Validation,
            Stage::Report,
        ];
        let mut told = 0;
        for stage in stages {
            assert!(announced(stage, &seen).is_some(), "{stage}");
            told += progress_of(stage, &seen).len();
        }
        assert!((1..=CHUNKS_AND_THE_OTHER_STAGES).contains(&told), "{told}");
    }

    #[test]
    fn every_stage_that_can_run_long_reports_progress_while_it_runs() {
        let (image, _) = disk_with_images(3);

        let (seen, _) = events_of_a_scan(&image);

        for (stage, unit) in [
            (Stage::Carve, Unit::Bytes),
            (Stage::Validation, Unit::Items),
            (Stage::Report, Unit::Bytes),
        ] {
            let progress = progress_of(stage, &seen);
            assert_eq!(progress.first().map(|told| told.0), Some(unit), "{stage}");
        }
    }

    fn reassembly_under(budget: Option<Duration>) -> (Unit, u64, ScanReport) {
        const DISK_BYTES: usize = 8 << 20;

        let photo = photo_jpeg(320, 240, 0xC0FF_EE00_0000_0001);
        let starts = [2 << 20, 3 << 20];
        let disk = fragmented_on_sparse_disk(DISK_BYTES as u64, &photo, &starts, BLOCK).disk;
        let session = session(config(2).reassembly_budget(budget));
        let events = Events::new();

        let (_, report) = run(&session, vec![disk; 2], DISK_BYTES, &events);

        let seen = events.seen();
        let (unit, total) = announced(Stage::Reassembly, &seen).expect("the search");
        for (told, _, _) in progress_of(Stage::Reassembly, &seen) {
            assert_eq!(told, unit, "it stays the one that was announced");
        }
        (unit, total, report)
    }

    #[test]
    fn a_deadline_bounded_reassembly_reports_against_the_deadline() {
        let budget = Duration::from_hours(1);

        let (unit, total, _) = reassembly_under(Some(budget));

        assert_eq!((unit, total), (Unit::Seconds, budget.as_secs()));
        assert!(unit.supports_percentage(), "seconds are all alike");
    }

    #[test]
    fn reassembly_counts_steps_and_does_not_offer_them_as_a_candidate_count() {
        let (unit, steps, report) = reassembly_under(None);

        assert_eq!(unit, Unit::Steps);
        assert!(!unit.supports_percentage(), "the dear ones go first");
        let headers = report.coverage.reassembly_attempted;
        assert!(steps > headers, "{steps} steps for {headers} headers");
    }

    #[test]
    fn the_report_stage_reaches_its_total_even_when_findings_are_not_stored() {
        let jpeg = Jpeg::new().with_entropy_bytes(96).build();
        let image = Disk::filled(4 * CHUNK)
            .with(CHUNK / 2, &jpeg)
            .with(2 * CHUNK, &jpeg)
            .into_bytes();

        let (seen, report) = events_of_a_scan(&image);

        assert_eq!((report.artifacts, report.coverage.duplicates), (1, 1));
        let progress = progress_of(Stage::Report, &seen);
        let (_, done, total) = progress.last().expect("how far it is");
        assert_eq!(done, total);
    }

    #[test]
    fn stored_events_count_recoveries_and_never_candidates() {
        let (image, planted) = disk_with_images(3);

        let (seen, report) = events_of_a_scan(&image);

        let (counts, bytes): (Vec<u64>, Vec<u64>) = seen
            .iter()
            .filter_map(|event| match event {
                ScanEvent::ArtifactStored { artifacts, bytes } => Some((*artifacts, *bytes)),
                _ => None,
            })
            .unzip();
        let planted_bytes: usize = planted.iter().map(Vec::len).sum();
        assert_eq!(report.artifacts, planted.len() as u64);
        assert_eq!(counts, (1..=report.artifacts).collect::<Vec<_>>());
        assert!(
            bytes.is_sorted_by(|before, after| before < after),
            "{bytes:?}"
        );
        assert_eq!(bytes.last(), Some(&(planted_bytes as u64)));
    }
}

mod reassembly {
    use std::io::Cursor;

    use argos_engine::carve::BLOCK_BYTES as BLOCK;
    use argos_engine::carve::graft::HeaderDonor;
    use argos_engine::carve::raster::decode_rgba;
    use argos_engine::finding::{Confidence, Format, Spans, Stage};
    use argos_engine::fixture::images::{
        Camera, Disk, TAKEN, fragmented, fragmented_on_sparse_disk, photo_jpeg, photo_png,
        with_brightness_shift,
    };
    use argos_engine::fixture::volumes::FatVolume;
    use argos_engine::fixture::{Collected, bytes_in, put, range, with_bytes};
    use argos_engine::store::Coverage;
    use argos_engine::{RunState, ScanEvent, ScanReport, Stages};

    use super::{
        CARD_BYTES, CHUNK, FIRST_PARTITION_BEFORE_VISTA, OnEvent, config, find_by_start,
        is_whole_jpeg, offset, only, only_photograph, run, scan, scan_view, scan_with, session,
        without_grafted,
    };

    fn picture(camera: Camera, seed: u64) -> Vec<u8> {
        camera.picture((1024, 768), TAKEN, seed)
    }

    fn halves(image: &[u8]) -> (&[u8], &[u8]) {
        image.split_at(image.len() / 2 / BLOCK * BLOCK)
    }

    fn find_by_bytes<'a>(artifacts: &'a [Collected], image: &[u8]) -> Option<&'a Collected> {
        artifacts.iter().find(|found| found.bytes == image)
    }

    fn confidence_of(artifacts: &[Collected], image: &[u8]) -> Option<Confidence> {
        find_by_bytes(artifacts, image).map(|found| found.finding.confidence)
    }

    fn with_confidence(artifacts: &[Collected], confidence: Confidence) -> Vec<&Collected> {
        artifacts
            .iter()
            .filter(|found| found.finding.confidence == confidence)
            .collect()
    }

    fn leftovers(report: &ScanReport) -> Spans {
        let left = report.leftovers.as_ref().expect("a medium was swept");
        left.iter().copied().collect()
    }

    const WITHOUT_REASSEMBLY: Stages = Stages {
        filesystem: true,
        carving: true,
        reassembly: false,
    };

    #[test]
    fn the_search_finds_the_same_images_however_many_threads_ran_it() {
        let mut disk = Disk::noisy(96 * BLOCK, 0x51ED_2A11_0000_0001);
        for (index, has_a_rest) in [false, true, false, true].into_iter().enumerate() {
            let photo = photo_jpeg(320, 240, 0xC0FF_EE00 ^ index as u64);
            let (first, rest) = photo.split_at(BLOCK);
            let at = (8 + index * 20) * BLOCK;
            disk = disk.with(at, first);
            if has_a_rest {
                disk = disk.with(at + 6 * BLOCK, rest);
            }
        }
        let image = disk.into_bytes();

        let (one, report_of_one) = scan_with(&image, config(1));
        let (many, report_of_many) = scan_with(&image, config(8));

        assert_eq!(one, many);
        for report in [report_of_one, report_of_many] {
            let Coverage {
                reassembly_attempted,
                reassembled,
                ..
            } = report.coverage;
            assert_eq!((reassembly_attempted, reassembled), (4, 2));
        }
    }

    #[test]
    fn what_is_left_of_photographs_is_recorded_whether_or_not_it_was_searched() {
        let photo = |seed: u64| Camera::COMPACT.picture((640, 480), TAKEN, seed);
        let (torn, other) = (photo(1), photo(2));
        let (first, rest) = halves(&torn);
        let without_its_header = &other[8 * BLOCK..];
        let places = [4, 100, 200].map(|block| block * BLOCK);
        let [first_at, rest_at, other_at] = places;
        let image = Disk::noisy(300 * BLOCK, 0x51ED_0AAD)
            .with(first_at, first)
            .with(rest_at, rest)
            .with(other_at, without_its_header)
            .into_bytes();
        let are_left = |config| {
            let left = leftovers(&scan_with(&image, config).1);
            places.map(|at| left.contains((at + BLOCK) as u64))
        };

        let searched = are_left(config(4));
        let not_searched = are_left(config(4).stages(WITHOUT_REASSEMBLY));

        let but_for_the_whole_photograph = [false, false, true];
        let but_for_the_reported_beginning = [false, true, true];
        assert_eq!(searched, but_for_the_whole_photograph);
        assert_eq!(not_searched, but_for_the_reported_beginning);
    }

    const HEADER_AT: usize = 4 * BLOCK;
    const TWO_PLACES: [usize; 2] = [100 * BLOCK, 200 * BLOCK];

    fn photograph_that_may_go_on_at_two_places() -> ([Vec<u8>; 2], Disk) {
        let photograph = picture(Camera::COMPACT, 0x0432_1015);
        let (first, rest) = halves(&photograph);
        let other = with_brightness_shift(&photograph, first.len() + 100..photograph.len());
        let disk = Disk::noisy(300 * BLOCK, 0x51ED_0AAE)
            .with(HEADER_AT, first)
            .with(TWO_PLACES[0], rest)
            .with(TWO_PLACES[1], halves(&other).1);
        ([photograph, other], disk)
    }

    #[test]
    fn a_photograph_that_may_go_on_at_two_places_says_so() {
        let ([photograph, _], disk) = photograph_that_may_go_on_at_two_places();

        let (artifacts, _) = scan(&disk.into_bytes());

        let found = find_by_start(&artifacts, HEADER_AT).expect("its first piece");
        assert_eq!(found.finding.confidence, Confidence::PartialOrThumbnail);
        assert!(found.bytes == halves(&photograph).0, "no more than that");
        let mut places = found.finding.possible_continuations.expect("two places");
        places.sort_unstable();
        assert_eq!(places, TWO_PLACES.map(offset));
    }

    #[test]
    fn a_place_that_belongs_to_a_whole_photograph_is_none_to_go_on_at() {
        let ([photograph, other], disk) = photograph_that_may_go_on_at_two_places();
        let other_at = TWO_PLACES[1] - halves(&other).0.len();

        let (artifacts, _) = scan(&disk.with(other_at, &other).into_bytes());

        let found = find_by_start(&artifacts, HEADER_AT).expect("the photograph");
        assert_eq!(found.finding.confidence, Confidence::Reassembled);
        assert!(found.bytes == photograph, "all of it");
        assert_eq!(found.finding.possible_continuations, None);
    }

    #[test]
    fn a_fragmented_photograph_far_into_a_large_medium_is_reassembled() {
        const DISK_BYTES: usize = 260 << 20;

        let photo = photo_jpeg(320, 240, 0xC0FF_EE00_0000_0001);
        let starts = [200 << 20, 206 << 20];
        let planted = fragmented_on_sparse_disk(DISK_BYTES as u64, &photo, &starts, BLOCK);

        let (artifacts, report) = scan_view(&planted.disk, DISK_BYTES, config(4));

        let found = find_by_bytes(&artifacts, &photo).expect("the photograph");
        assert_eq!(found.finding.confidence, Confidence::Reassembled);
        assert_eq!(*found.finding.extents, *planted.extents);
        assert_eq!(report.coverage.reassembled, 1);
    }

    #[test]
    fn every_fragmentation_point_is_offered_to_reassembly() {
        const PHOTOGRAPHS: usize = 200;
        const STRIDE: usize = 16384;

        let mut disk = Disk::noisy(STRIDE * (PHOTOGRAPHS + 2), 0x0BEE_F00D_0000_0001);
        for index in 0..PHOTOGRAPHS {
            let photo = photo_jpeg(160, 120, 0x51ED_0000_0000_0001 + index as u64);
            let without_its_rest = &photo[..photo.len() / 2];
            disk = disk.with(STRIDE * (index + 1), without_its_rest);
        }

        let (_, report) = scan(&disk.into_bytes());

        let Coverage {
            reassembly_attempted,
            reassembled,
            ..
        } = report.coverage;
        assert_eq!((reassembly_attempted, reassembled), (PHOTOGRAPHS as u64, 0));
    }

    #[test]
    fn a_medium_of_noise_costs_reassembly_nothing() {
        let noise = Disk::noisy(4 * CHUNK, 0x2468_ACE0_1357_9BDF).into_bytes();

        let (artifacts, report) = scan_with(&noise, config(2));

        assert_eq!(artifacts, []);
        assert_eq!(report.coverage.reassembly_attempted, 0);
        assert!(report.coverage.ceilings.is_empty());
    }

    fn assert_comes_back_from_two_pieces(image: &[u8]) {
        const FIRST_AT: usize = 4 * BLOCK;
        const SECOND_AT: usize = 24 * BLOCK;

        let (first, second) = halves(image);
        let gap = SECOND_AT - FIRST_AT - first.len();
        let other = photo_jpeg(1024, 768, 0x51ED_2A11_0000_0002);
        let text = b"Neither of these lines belongs to a photograph.\n".repeat(gap);
        for (case, between) in [
            ("other data", Disk::noisy(gap, 5).into_bytes()),
            ("never written", vec![0x00; gap]),
            ("erased", vec![0xFF; gap]),
            ("text", text[..gap].to_vec()),
            ("another photograph", other[BLOCK..][..gap].to_vec()),
        ] {
            let disk = Disk::noisy(96 * BLOCK, 6)
                .with(FIRST_AT, first)
                .with(FIRST_AT + first.len(), &between)
                .with(SECOND_AT, second)
                .into_bytes();

            let (artifacts, report) = scan_with(&disk, config(2));

            let artifacts = without_grafted(artifacts);
            let Collected { finding, bytes, .. } = only(&artifacts);
            assert!(bytes == image, "{case}: other bytes");
            assert_eq!(finding.confidence, Confidence::Reassembled, "{case}");
            assert_eq!(finding.stage, Stage::Reassembly, "{case}");
            let pieces = [range(FIRST_AT, first.len()), range(SECOND_AT, second.len())];
            assert_eq!(*finding.extents, pieces, "{case}");
            assert_eq!(report.coverage.reassembled, 1, "{case}");
        }
    }

    #[test]
    fn a_photograph_in_two_pieces_comes_back_without_what_lies_between_them() {
        let photograph = photo_jpeg(640, 480, 0x51ED_2A11_0000_0001);
        let screenshot = photo_png(300, 200, 0x51ED_2A11_0000_0001, 8 << 10);
        assert_comes_back_from_two_pieces(&photograph);
        assert_comes_back_from_two_pieces(&screenshot);
    }

    const STARTS_OF_THREE_PIECES: [usize; 3] = [4 * BLOCK, 20 * BLOCK, 44 * BLOCK];

    #[test]
    fn a_photograph_in_three_pieces_comes_back_from_a_partition_at_sector_63() {
        let photo = photo_jpeg(640, 480, 0x51ED_2A11_0000_0063);
        let partition = fragmented(96 * BLOCK, &photo, &STARTS_OF_THREE_PIECES, BLOCK).disk;
        let of_a_document_on_no_cluster = &photo_jpeg(320, 240, 7)[..5000];
        let before = Disk::noisy(FIRST_PARTITION_BEFORE_VISTA, 0x51ED_2A11_0000_0064)
            .with(700, of_a_document_on_no_cluster);
        let medium = [before.into_bytes(), partition].concat();

        let (artifacts, _) = scan_with(&medium, config(2));

        let found = find_by_bytes(&artifacts, &photo).expect("the photograph");
        assert_eq!(found.finding.confidence, Confidence::Reassembled);
        assert_eq!(found.finding.extents.len(), 3);
    }

    #[test]
    fn the_pieces_of_one_picture_are_not_given_to_another_header() {
        let photo = photo_jpeg(640, 480, 0x51ED_2A11_0000_0065);
        let mut disk = fragmented(96 * BLOCK, &photo, &STARTS_OF_THREE_PIECES, BLOCK).disk;
        let first_piece_of_an_earlier_version = &photo[..3 * BLOCK];
        put(&mut disk, 70 * BLOCK, first_piece_of_an_earlier_version);

        let (artifacts, report) = scan_with(&disk, config(2));

        let whole = artifacts
            .iter()
            .filter(|found| found.bytes == photo)
            .count();
        assert_eq!(whole, 1, "{artifacts:?}");
        let Coverage {
            reassembly_attempted,
            reassembled,
            ..
        } = report.coverage;
        assert_eq!((reassembly_attempted, reassembled), (2, 1));
    }

    #[test]
    fn a_photograph_begins_with_the_header_that_shows_it() {
        const EXIF_LEN_AT: usize = 4;

        let [lost, torn] = [0x0432_3001, 0x0432_3002].map(|seed| picture(Camera::COMPACT, seed));
        let exif_len = u16::from_be_bytes([torn[EXIF_LEN_AT], torn[EXIF_LEN_AT + 1]]);
        let up_to_the_same_end = usize::from(exif_len) + BLOCK;
        let up_to_the_same_end =
            u16::try_from(up_to_the_same_end).expect("a segment has room for it");
        let front = with_bytes(
            &lost[..BLOCK],
            EXIF_LEN_AT,
            &up_to_the_same_end.to_be_bytes(),
        );
        let (first, rest) = halves(&torn);
        let [front_at, first_at, rest_at] = [9, 10, 100].map(|block| block * BLOCK);
        let disk = Disk::noisy(200 * BLOCK, 0x51ED_0AAF)
            .with(front_at, &front)
            .with(first_at, first)
            .with(rest_at, rest);

        let (artifacts, _) = scan(&disk.into_bytes());

        let whole = find_by_start(&artifacts, first_at).expect("the photograph");
        assert_eq!(whole.finding.confidence, Confidence::Reassembled);
        assert!(whole.bytes == torn, "all of it and nothing else");
        let nothing_of_the_other = find_by_start(&artifacts, front_at);
        assert_eq!(nothing_of_the_other, None);
    }

    const BAD_AT: usize = 4 * BLOCK;
    const SOUND_AT: usize = 60 * BLOCK;
    const REST_AT: usize = 100 * BLOCK;

    fn sound_and_bad_copy_with_one_rest() -> ([Vec<u8>; 2], Disk) {
        let sound = picture(Camera::COMPACT, 0x0432_3003);
        let (first, rest) = halves(&sound);
        let bad = with_brightness_shift(&sound, first.len() / 2..first.len());
        let (first_of_bad, rest_of_bad) = halves(&bad);
        assert!(rest_of_bad == rest, "only their first pieces differ");
        let disk = Disk::noisy(300 * BLOCK, 0x51ED_0AB0)
            .with(BAD_AT, first_of_bad)
            .with(SOUND_AT, first)
            .with(REST_AT, rest);
        ([sound, bad], disk)
    }

    #[test]
    fn of_two_photographs_with_one_rest_the_surer_has_it() {
        let ([sound, bad], disk) = sound_and_bad_copy_with_one_rest();

        let (artifacts, _) = scan(&disk.into_bytes());

        let whole = find_by_start(&artifacts, SOUND_AT).expect("the sound one");
        assert_eq!(whole.finding.confidence, Confidence::Reassembled);
        assert!(whole.bytes == sound, "all of it");
        let part = find_by_start(&artifacts, BAD_AT).expect("the bad one");
        assert_eq!(part.finding.confidence, Confidence::PartialOrThumbnail);
        assert!(part.bytes == halves(&bad).0, "its first piece and no more");
    }

    #[test]
    fn of_two_photographs_with_one_rest_the_other_has_the_next_copy_of_it() {
        const COPY_AT: usize = 200 * BLOCK;

        let ([sound, bad], disk) = sound_and_bad_copy_with_one_rest();
        let disk = disk.with(COPY_AT, halves(&sound).1);

        let (artifacts, _) = scan(&disk.into_bytes());

        for (at, rest_at, image) in [(SOUND_AT, REST_AT, sound), (BAD_AT, COPY_AT, bad)] {
            let whole = find_by_start(&artifacts, at).expect("a photograph");
            assert!(whole.bytes == image, "{at}");
            assert_eq!(whole.finding.extents[1].start, offset(rest_at), "{at}");
        }
    }

    struct WrittenInTurns {
        shots: [Vec<u8>; 2],
        first_piece_len: usize,
        glued: Vec<u8>,
        glued_at: usize,
        last_piece_at: usize,
        disk: Vec<u8>,
    }

    impl WrittenInTurns {
        fn new(camera: Camera, moved: (usize, usize), blocks_in_the_first_piece: usize) -> Self {
            const AT: usize = 4 * BLOCK;

            let shot = |moved| camera.picture_moved((1024, 768), TAKEN, 0x5C0E_0000, moved);
            let shots = [(0, 0), moved].map(shot);
            let first_piece_len = blocks_in_the_first_piece * BLOCK;
            let pieces = shots.each_ref().map(|shot| shot.split_at(first_piece_len));
            let glued = [pieces[1].0, pieces[0].1].concat();
            assert!(is_whole_jpeg(&glued), "no decoder sees that they are two");
            let glued_at = AT + first_piece_len;
            let last_piece_at = (glued_at + glued.len()).next_multiple_of(BLOCK);
            let disk = Disk::noisy(200 * BLOCK, 0x51ED_0AB2)
                .with(AT, pieces[0].0)
                .with(glued_at, &glued)
                .with(last_piece_at, pieces[1].1)
                .into_bytes();
            Self {
                shots,
                first_piece_len,
                glued,
                glued_at,
                last_piece_at,
                disk,
            }
        }

        fn by_a_compact_camera() -> Self {
            Self::new(Camera::COMPACT, (6, 1), 15)
        }

        fn by_a_phone() -> Self {
            Self::new(Camera::PHONE, (2, 0), 33)
        }
    }

    #[test]
    fn photographs_that_were_written_in_turns_are_not_glued_together() {
        for turns in [
            WrittenInTurns::by_a_compact_camera(),
            WrittenInTurns::by_a_phone(),
        ] {
            let (artifacts, report) = scan(&turns.disk);

            for shot in &turns.shots {
                assert_eq!(
                    confidence_of(&artifacts, shot),
                    Some(Confidence::Reassembled)
                );
            }
            assert_eq!(confidence_of(&artifacts, &turns.glued), None);
            assert_eq!(report.coverage.reassembled, 2);
        }
    }

    #[test]
    fn of_two_written_in_turns_the_one_without_its_end_keeps_its_first_piece() {
        for turns in [
            WrittenInTurns::by_a_compact_camera(),
            WrittenInTurns::by_a_phone(),
        ] {
            let without_the_end_of_the_second = &turns.disk[..turns.last_piece_at];

            let (artifacts, _) = scan(without_the_end_of_the_second);

            let [first, second] = &turns.shots;
            let first_piece = &second[..turns.first_piece_len];
            for (image, expected) in [
                (&**first, Some(Confidence::Reassembled)),
                (first_piece, Some(Confidence::PartialOrThumbnail)),
                (&turns.glued, None),
            ] {
                assert_eq!(confidence_of(&artifacts, image), expected);
            }
        }
    }

    fn assert_is_reported_as_it_lies(
        torn: &WrittenInTurns,
        (artifacts, report): (&[Collected], &ScanReport),
    ) {
        let found = find_by_start(artifacts, torn.glued_at).expect("the photograph");
        assert!(found.bytes == torn.glued, "all of it");
        assert_eq!(found.finding.confidence, Confidence::ContiguousCarve);
        let broken = report
            .fragmentation
            .iter()
            .find(|broken| broken.start == offset(torn.glued_at))
            .expect("it is on record");
        let break_at = offset(torn.glued_at + torn.first_piece_len);
        assert_eq!(broken.break_at, break_at);
    }

    #[test]
    fn a_photograph_whose_pixels_are_torn_is_reported_as_it_lies() {
        let torn = WrittenInTurns::by_a_phone();
        let alone = Disk::noisy(200 * BLOCK, 0x51ED_0AB3).with(torn.glued_at, &torn.glued);

        let (artifacts, report) = scan_with(&alone.into_bytes(), config(1));

        assert_is_reported_as_it_lies(&torn, (&artifacts, &report));
        assert_eq!(report.coverage.partial_prefixes, 0);
        let itself = range(torn.glued_at, torn.glued.len());
        assert!(!leftovers(&report).overlaps(itself), "it was searched");
    }

    #[test]
    fn a_torn_photograph_can_be_a_piece_of_others_until_it_is_searched() {
        let torn = WrittenInTurns::by_a_phone();

        let (artifacts, report) = scan_with(&torn.disk, config(4).stages(WITHOUT_REASSEMBLY));

        assert_is_reported_as_it_lies(&torn, (&artifacts, &report));
        let first_piece_of_the_other = 1;
        assert_eq!(report.coverage.partial_prefixes, first_piece_of_the_other);
        let itself = range(torn.glued_at, torn.glued.len());
        assert!(leftovers(&report).overlaps(itself));
    }

    fn scan_stopped_at(step: u64, disk: &[u8]) -> Vec<Collected> {
        let session = session(config(1).reassembly_budget(None));
        let progress = OnEvent(|event| {
            let steps_done = match event {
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
            if steps_done >= step {
                session.cancel();
            }
        });
        let (artifacts, report) = run(&session, vec![Cursor::new(disk)], disk.len(), &progress);
        assert_eq!(report.state, RunState::Cancelled, "{step}");
        artifacts
    }

    #[test]
    fn a_search_that_is_stopped_loses_nothing_that_was_whole() {
        let turns = WrittenInTurns::by_a_compact_camera();
        let whole = range(turns.glued_at, turns.glued.len());
        let mut lies_as_before = Vec::new();
        for step in 0..=4 {
            let artifacts = scan_stopped_at(step, &turns.disk);

            let reported: Spans = artifacts
                .iter()
                .flat_map(|found| &*found.finding.extents)
                .copied()
                .collect();
            let end = reported.next_uncovered(whole.start.get());
            let all_of_it = whole.end_saturating().get();
            assert!(end >= all_of_it, "step {step}: {end} of {whole}");
            let as_it_lay = confidence_of(&artifacts, &turns.glued);
            assert!(as_it_lay.is_none_or(|confidence| confidence == Confidence::ContiguousCarve));
            lies_as_before.push(as_it_lay.is_some());
        }
        assert!(lies_as_before.contains(&true) && lies_as_before.contains(&false));
    }

    fn assert_can_be_made_from_the_record(found: &Collected, disk: &[u8]) {
        let on_the_medium = bytes_in(disk, &found.finding.extents);
        let made = found.composed_from(&on_the_medium);
        let is_the_same = made.is_some_and(|made| made == found.bytes);
        assert!(is_the_same, "{:?}", found.finding);
    }

    #[test]
    fn a_photograph_whose_middle_is_gone_comes_back_with_its_end_and_its_name() {
        let photograph = picture(Camera::COMPACT, 0x000A_0001);
        let mut card = FatVolume::fat32(CARD_BYTES, BLOCK);
        let file = card.write(FatVolume::ROOT, "holiday.jpg", &photograph);
        card.delete(&file);
        let at = file.plan.offset();
        let gone = at + 10 * BLOCK..at + 30 * BLOCK;
        let written_over_it = Disk::noisy(gone.len(), 0x51ED_0AB4).into_bytes();
        let mut disk = card.into_bytes();
        put(&mut disk, gone.start, &written_over_it);

        let (artifacts, report) = scan(&disk);

        let found = only_photograph(&artifacts);
        let finding = &found.finding;
        assert_eq!(finding.confidence, Confidence::Rebuilt);
        assert_eq!(finding.stage, Stage::Reassembly);
        assert_eq!(finding.name.as_deref(), Some("holiday.jpg"));
        assert_eq!(finding.declared_size, Some(photograph.len() as u64));
        let [beginning, end] = *finding.extents else {
            panic!("two parts, not {:?}", finding.extents);
        };
        assert_eq!(beginning.start, offset(at));
        assert!(beginning.end_saturating() <= offset(gone.start));
        assert!(end.start >= offset(gone.end));
        assert_eq!(end.end_saturating(), offset(at + photograph.len()));
        assert_can_be_made_from_the_record(found, &disk);
        assert!(is_whole_jpeg(&found.bytes));
        let Coverage {
            rebuilt,
            partial_prefixes,
            ..
        } = report.coverage;
        assert_eq!((rebuilt, partial_prefixes), (1, 0));
        assert_eq!(report.lost_files, [], "it is no file that is missing");
    }

    #[test]
    fn a_photograph_with_several_holes_is_one_file_of_all_its_parts() {
        const AT: usize = 4 * BLOCK;

        let photograph = picture(Camera::COMPACT, 0x000A_0002);
        let end = photograph.len();
        let mut disk = Disk::noisy(100 * BLOCK, 0x51ED_0AB5).with(AT, &photograph);
        for hole in [10..16, 24..28, 40..42] {
            let first = hole.start * BLOCK;
            let written_over_it = Disk::noisy(hole.len() * BLOCK, first as u64).into_bytes();
            disk = disk.with(AT + first, &written_over_it);
        }
        let disk = disk.into_bytes();

        let (artifacts, report) = scan(&disk);

        let found = only_photograph(&artifacts);
        let finding = &found.finding;
        assert_eq!(finding.confidence, Confidence::Rebuilt);
        assert_eq!((report.coverage.rebuilt, report.coverage.grafted), (1, 0));
        let resumed: Vec<_> = finding
            .resume_points
            .iter()
            .map(|point| point.extent)
            .collect();
        assert_eq!(resumed, [1, 2, 3], "{finding:?}");
        assert_eq!(finding.extents.len(), 4);
        let left = [
            0..10 * BLOCK,
            16 * BLOCK..24 * BLOCK,
            28 * BLOCK..40 * BLOCK,
            42 * BLOCK..end,
        ];
        for (extent, left) in finding.extents.iter().zip(left) {
            let left = range(AT + left.start, left.len());
            assert!(left.contains(*extent), "{extent} of {left}");
            assert!(extent.len * 10 >= left.len * 7, "{extent} of {left}");
        }
        assert_can_be_made_from_the_record(found, &disk);
    }

    #[test]
    fn an_end_is_that_of_the_photograph_nearest_to_it() {
        let shots_of_one_scene = [(0, 0), (3, 2)]
            .map(|moved| Camera::COMPACT.picture_moved((1024, 768), TAKEN, 0x000A_0001, moved));
        let [first, second] = shots_of_one_scene;
        let [first_at, second_at] = [4, 12].map(|block| block * BLOCK);
        let first_until_the_second = &first[..second_at - first_at];
        let beginning = &second[..12 * BLOCK];
        let end_at = 36 * BLOCK;
        let disk = Disk::noisy(100 * BLOCK, 0x51ED_0AB6)
            .with(first_at, first_until_the_second)
            .with(second_at, beginning)
            .with(second_at + end_at, &second[end_at..]);

        let (artifacts, _) = scan(&disk.into_bytes());

        let farther = &find_by_start(&artifacts, first_at)
            .expect("the first")
            .finding;
        assert_eq!(farther.confidence, Confidence::PartialOrThumbnail);
        assert_eq!(farther.length(), first_until_the_second.len() as u64);
        let nearest = &find_by_start(&artifacts, second_at)
            .expect("the second")
            .finding;
        assert_eq!(nearest.confidence, Confidence::Rebuilt);
        let end = nearest.extents[1].end_saturating();
        assert_eq!(end, offset(second_at + second.len()));
    }

    #[test]
    fn a_photograph_whose_beginning_is_gone_is_shown_with_the_header_of_another() {
        const GONE: usize = 20 * BLOCK;

        let photograph = |camera: Camera, seed: u64| camera.picture((1280, 960), TAKEN, seed);
        let whole = photograph(Camera::COMPACT, 0x000A_0011);
        let of_that_camera = photograph(Camera::COMPACT, 0x000A_0012);
        let of_another_that_decodes_as_well = photograph(Camera::TURNED, 0x000A_0013);
        let [whole_at, one_at, other_at] = [4, 220, 440].map(|block| block * BLOCK);
        let (one, other) = (
            &of_that_camera[GONE..],
            &of_another_that_decodes_as_well[GONE..],
        );
        let disk = Disk::noisy(660 * BLOCK, 0x51ED_0AB8)
            .with(whole_at, &whole)
            .with(one_at, one)
            .with(other_at, other)
            .into_bytes();

        let (artifacts, report) = scan(&disk);

        let pieces = with_confidence(&artifacts, Confidence::Grafted);
        assert_eq!((report.coverage.grafted, pieces.len()), (2, 2));
        for (at, left, donor) in [
            (one_at, one, Some(offset(whole_at))),
            (other_at, other, None),
        ] {
            let left = range(at, left.len());
            let piece = pieces
                .iter()
                .find(|piece| left.contains(piece.finding.extents[0]))
                .expect("a piece of it");
            let extent = only(&piece.finding.extents);
            assert!(extent.len * 10 >= left.len * 9, "{extent} of {left}");
            let header = piece.finding.donated_header.as_ref().expect("a header");
            assert_eq!(header.donor, donor);
            assert_eq!(
                (piece.finding.stage, &piece.finding.name),
                (Stage::Reassembly, &None)
            );
            assert_can_be_made_from_the_record(piece, &disk);
            assert!(is_whole_jpeg(&piece.bytes));
        }
    }

    #[test]
    fn a_loose_piece_of_a_cmyk_picture_does_not_stop_the_scan() {
        for camera in [Camera::COMPACT, Camera::MARKED] {
            println!("{}", camera.model);
            let [one, other, lost] = [0x000A_0017, 0x000A_0018, 0x000A_0019]
                .map(|seed| camera.cmyk_picture((1024, 768), seed));
            let without_its_header = &lost[5 * BLOCK..];
            let disk = Disk::noisy(300 * BLOCK, 0x51ED_0ABB)
                .with(4 * BLOCK, &one)
                .with(100 * BLOCK, &other)
                .with(200 * BLOCK, without_its_header)
                .into_bytes();

            let (artifacts, report) = scan(&disk);

            assert_eq!(report.state, RunState::Finished);
            for whole in [&one, &other] {
                let confidence = confidence_of(&artifacts, whole);
                assert_eq!(confidence, Some(Confidence::ContiguousCarve));
            }
        }
    }

    #[test]
    fn a_photograph_that_is_given_lends_its_header() {
        let [lost, given] = [0x000A_0014, 0x000A_0015].map(|seed| picture(Camera::UNCOMMON, seed));
        let without_its_header = &lost[5 * BLOCK..];
        let disk = Disk::noisy(100 * BLOCK, 0x51ED_0AB9)
            .with(20 * BLOCK, without_its_header)
            .into_bytes();
        let reference = HeaderDonor::from_reference(&given).expect("a header");

        let (nothing, alone) = scan(&disk);
        let (artifacts, report) = scan_with(&disk, config(4).reference(reference));

        assert_eq!(nothing, []);
        let left = alone.leftovers.unwrap_or_default();
        assert_ne!(left, [], "it is known that something is there");
        let Collected { finding, .. } = only(&artifacts);
        assert_eq!(report.coverage.grafted, 1);
        assert_eq!(finding.confidence, Confidence::Grafted);
        let header = finding.donated_header.as_ref().expect("a header");
        assert_eq!(header.donor, None, "it is not on the medium");
        assert!(finding.length() * 10 >= without_its_header.len() as u64 * 9);
    }

    #[test]
    fn a_photograph_without_the_front_of_its_header_comes_back_with_all_of_its_picture() {
        const AT: usize = 20 * BLOCK;

        let photograph = picture(Camera::COMPACT, 0x000A_0016);
        let without_its_front = &photograph[BLOCK..];
        let disk = Disk::noisy(100 * BLOCK, 0x51ED_0ABA).with(AT + BLOCK, without_its_front);

        let (artifacts, report) = scan(&disk.into_bytes());

        let rebuilt = with_confidence(&artifacts, Confidence::Rebuilt);
        let Collected { finding, bytes, .. } = only(&rebuilt);
        assert_eq!((report.coverage.rebuilt, report.coverage.grafted), (1, 0));
        let end = finding.extents[0].end_saturating();
        assert_eq!(end, offset(AT + photograph.len()));
        let [found, taken] = [bytes, &photograph].map(|image| decode_rgba(Format::Jpeg, image));
        assert!(found.is_some() && found == taken, "another picture");
    }

    #[test]
    fn a_part_of_a_photograph_is_reported_when_it_shows_something() {
        const AT: usize = 4 * BLOCK;

        let photo = Camera::COMPACT.picture((1600, 1200), TAKEN, 0x0432_3004);
        let bytes_reported_of_the_first = |blocks: usize| {
            let disk = Disk::noisy(200 * BLOCK, 0x51ED_0AB1).with(AT, &photo[..blocks * BLOCK]);
            let (artifacts, report) = scan(&disk.into_bytes());
            assert_eq!(report.fragmentation.len(), 1, "it is known in any case");
            find_by_start(&artifacts, AT).map(|part| part.bytes.len())
        };
        let a_fifth_of_it = photo.len() / BLOCK / 5;
        let a_row_or_two_of_grey = 5;

        let shown = bytes_reported_of_the_first(a_fifth_of_it);
        let not_shown = bytes_reported_of_the_first(a_row_or_two_of_grey);

        assert_eq!(shown, Some(a_fifth_of_it * BLOCK));
        assert_eq!(not_shown, None, "of {} bytes", photo.len());
    }
}
