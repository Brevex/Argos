//! How much comes back, and what finding it costs.
//!
//! Nothing may be reported that was not planted. That much is absolute: a
//! search that recovers more by sometimes joining bytes that never were one
//! file is worse than one that recovers less, because nobody can tell its
//! results apart. The rates are measured, printed under `--nocapture`, and held
//! to floors, so that a search that gets worse fails here.

use std::io::{Read, Seek};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use argos_engine::carve::BLOCK_BYTES as BLOCK;
use argos_engine::finding::{ByteOffset, ByteRange, Spans};
use argos_engine::fixture::images::{Camera, SparseDisk, TAKEN, photo_jpeg, without_exif};
use argos_engine::fixture::{self, Collected};
use argos_engine::{ScanConfig, ScanConfigBuilder, ScanReport};

fn scan_without_deadline<V>(
    view: &V,
    len: u64,
    workers: usize,
    config: ScanConfigBuilder,
) -> (Vec<Collected>, ScanReport)
where
    V: Read + Seek + Send + Clone,
{
    let config = config
        .workers(NonZeroUsize::new(workers).expect("not zero"))
        .reassembly_budget(None)
        .build();
    fixture::scan(view, len, config.expect("a valid configuration"))
}

const PHOTOGRAPHS: usize = 8;

const FIRST_SECTOR_SINCE_WINDOWS_VISTA: u64 = 2048;
const FIRST_SECTOR_UP_TO_WINDOWS_XP: u64 = 63;

const BEYOND_A_SEARCH_BLOCK_BY_BLOCK: u64 = 192 << 20;

const PERCENT_WITH_COLOURS: u64 = 75;

struct Pattern {
    name: &'static str,
    photograph: fn(index: usize) -> Vec<u8>,
    pieces: usize,
    gap_blocks: usize,
    gap_in_the_middle: u64,
    first_sector: u64,
    order: fn(photograph: usize, piece: usize) -> (usize, usize),
    overwritten_piece: Option<usize>,
    min_whole_percent: usize,
    min_shown_percent: u64,
}

fn first_to_last(photograph: usize, piece: usize) -> (usize, usize) {
    (photograph, piece)
}

fn last_to_first(photograph: usize, piece: usize) -> (usize, usize) {
    (photograph, usize::MAX - piece)
}

fn interleaved(photograph: usize, piece: usize) -> (usize, usize) {
    (photograph + piece, piece)
}

fn all_first_pieces_first(photograph: usize, piece: usize) -> (usize, usize) {
    (piece, photograph)
}

fn shuffled(photograph: usize, piece: usize) -> (usize, usize) {
    ((photograph * 5 + piece * 11 + 3) % 13, photograph)
}

fn seed(index: usize) -> u64 {
    0x51ED_2A11_0000_0001_u64.wrapping_mul(index as u64 + 1)
}

fn half_with_thumbnail(index: usize) -> Vec<u8> {
    let seed = seed(index);
    match index % 4 {
        0 => Camera::COMPACT.picture((1600, 1200), TAKEN, seed),
        1 => without_exif(&Camera::PHONE.picture((1600, 1200), TAKEN, seed)),
        2 => Camera::PHONE.picture((2048, 1536), TAKEN, seed),
        _ => photo_jpeg(2048, 1536, seed),
    }
}

fn half_with_thumbnail_and_all_with_restart_markers(index: usize) -> Vec<u8> {
    let seed = seed(index);
    match index % 4 {
        0 | 1 => Camera::MARKED.picture((1600, 1200), TAKEN, seed),
        _ => without_exif(&Camera::MARKED.picture((2048, 1536), TAKEN, seed)),
    }
}

fn each_scene_twice(index: usize) -> Vec<u8> {
    let (seed, moved) = (seed(index / 2), [(0, 0), (6, 4)][index % 2]);
    let camera = [Camera::COMPACT, Camera::PHONE][index / 2 % 2];
    camera.picture_moved((1600, 1200), TAKEN, seed, moved)
}

struct Planted {
    image: Vec<u8>,
    extents: Vec<ByteRange>,
}

impl Planted {
    fn offset_in_image(&self, extent: ByteRange) -> Option<usize> {
        let mut piece_offset = 0;
        for piece in &self.extents {
            let is_inside =
                piece.start <= extent.start && extent.end_saturating() <= piece.end_saturating();
            if is_inside {
                let offset = piece_offset + extent.start.get() - piece.start.get();
                return usize::try_from(offset).ok();
            }
            piece_offset += piece.len;
        }
        None
    }

    fn is_source_of(&self, artifact: &Collected, extents_content: &[u8]) -> bool {
        let finding = &artifact.finding;
        let offsets: Option<Vec<usize>> = finding
            .extents
            .iter()
            .map(|extent| self.offset_in_image(*extent))
            .collect();
        offsets.is_some_and(|offsets| {
            let is_unbroken = self.image[offsets[0]..].starts_with(extents_content);
            let says_where_it_resumes = !finding.resume_points.is_empty();
            is_unbroken || says_where_it_resumes && offsets.is_sorted()
        })
    }
}

fn plant(pattern: &Pattern) -> (SparseDisk, Vec<Planted>) {
    let mut photographs: Vec<Planted> = (0..PHOTOGRAPHS)
        .map(|index| Planted {
            image: (pattern.photograph)(index),
            extents: vec![ByteRange::new(ByteOffset::new(0), 0); pattern.pieces],
        })
        .collect();
    let mut pieces: Vec<(usize, usize)> = (0..PHOTOGRAPHS)
        .flat_map(|photograph| (0..pattern.pieces).map(move |piece| (photograph, piece)))
        .collect();
    pieces.sort_by_key(|&(photograph, piece)| (pattern.order)(photograph, piece));

    let mut left = Vec::new();
    let mut at = pattern.first_sector * 512;
    for (index, &(photograph, piece)) in pieces.iter().enumerate() {
        if index == pieces.len() / 2 {
            at += pattern.gap_in_the_middle;
        }
        let Planted { image, extents } = &mut photographs[photograph];
        let unlike_its_neighbours = photograph % 3;
        let blocks = image.len() / pattern.pieces / BLOCK - unlike_its_neighbours;
        let from = piece * blocks * BLOCK;
        let is_last = piece + 1 == pattern.pieces;
        let end = if is_last {
            image.len()
        } else {
            from + blocks * BLOCK
        };
        extents[piece] = ByteRange::new(ByteOffset::new(at), (end - from) as u64);
        if pattern.overwritten_piece != Some(piece) {
            left.push((at, image[from..end].to_vec()));
        }
        at += ((end - from).next_multiple_of(BLOCK) + pattern.gap_blocks * BLOCK) as u64;
    }
    let noise = SparseDisk::noisy(at + 64 * BLOCK as u64);
    let disk = left
        .iter()
        .fold(noise, |disk, (at, piece)| disk.with(*at, piece));
    (disk, photographs)
}

struct Recovery {
    whole: usize,
    beginnings: usize,
    shown_percent: u64,
    wrong: usize,
    took: Duration,
}

fn recover(pattern: &Pattern) -> Recovery {
    let (disk, photographs) = plant(pattern);
    let began = Instant::now();
    let config = ScanConfig::builder().min_long_side(0);
    let (artifacts, _) = scan_without_deadline(&disk, disk.len, 4, config);
    let took = began.elapsed();

    let mut has_beginning = [false; PHOTOGRAPHS];
    let (mut whole, mut wrong, mut shown) = (0, 0, Spans::default());
    for artifact in &artifacts {
        let extents = &artifact.finding.extents;
        let read = disk.read_extents(extents);
        let is_as_described = artifact
            .composed_from(&read)
            .is_some_and(|composed| composed == artifact.bytes);
        let source = photographs
            .iter()
            .position(|photograph| photograph.is_source_of(artifact, &read));
        let Some(source) = source.filter(|_| is_as_described) else {
            wrong += 1;
            continue;
        };
        shown.extend(extents.iter().copied());
        let photograph = &photographs[source];
        if artifact.bytes == photograph.image {
            whole += 1;
        } else if extents[0].start == photograph.extents[0].start {
            has_beginning[source] = true;
        }
    }
    let left = photographs.iter().flat_map(|photograph| {
        let pieces = photograph.extents.iter().enumerate();
        pieces.filter(|(piece, _)| pattern.overwritten_piece != Some(*piece))
    });
    Recovery {
        whole,
        beginnings: has_beginning.into_iter().filter(|has| *has).count(),
        shown_percent: percent_covered(&shown, left.map(|(_, piece)| *piece)),
        wrong,
        took,
    }
}

fn percent_covered(shown: &Spans, pieces: impl Iterator<Item = ByteRange>) -> u64 {
    let (mut all, mut covered) = (0, 0);
    for piece in pieces {
        all += piece.len;
        let (mut at, end) = (piece.start.get(), piece.end_saturating().get());
        while at < end {
            let from = shown.next_covered(at).min(end);
            at = shown.next_uncovered(from).min(end);
            covered += at - from;
        }
    }
    covered * 100 / all
}

const fn pattern(
    name: &'static str,
    pieces: usize,
    gap_blocks: usize,
    order: fn(usize, usize) -> (usize, usize),
) -> Pattern {
    Pattern {
        name,
        photograph: half_with_thumbnail,
        pieces,
        gap_blocks,
        gap_in_the_middle: 0,
        first_sector: FIRST_SECTOR_SINCE_WINDOWS_VISTA,
        order,
        overwritten_piece: None,
        min_whole_percent: 100,
        min_shown_percent: 100,
    }
}

const PATTERNS: [Pattern; 15] = [
    pattern("2 pieces, small gap", 2, 1, first_to_last),
    pattern("2 pieces, large gap", 2, 90, first_to_last),
    pattern("2 pieces, stored backwards", 2, 9, last_to_first),
    Pattern {
        first_sector: FIRST_SECTOR_UP_TO_WINDOWS_XP,
        ..pattern("2 pieces, volume at sector 63", 2, 0, interleaved)
    },
    Pattern {
        gap_in_the_middle: BEYOND_A_SEARCH_BLOCK_BY_BLOCK,
        ..pattern("2 pieces, far apart", 2, 9, all_first_pieces_first)
    },
    pattern("2 pieces, another behind them", 2, 0, interleaved),
    pattern("3 pieces", 3, 12, first_to_last),
    pattern("3 pieces, another behind them", 3, 0, interleaved),
    Pattern {
        first_sector: FIRST_SECTOR_UP_TO_WINDOWS_XP,
        ..pattern("4 pieces, in no order", 4, 5, shuffled)
    },
    Pattern {
        photograph: half_with_thumbnail_and_all_with_restart_markers,
        ..pattern("4 pieces, restart markers", 4, 0, interleaved)
    },
    Pattern {
        photograph: each_scene_twice,
        ..pattern("2 pieces, each scene twice", 2, 0, interleaved)
    },
    Pattern {
        photograph: each_scene_twice,
        ..pattern("3 pieces, each scene twice", 3, 0, interleaved)
    },
    Pattern {
        overwritten_piece: Some(0),
        min_whole_percent: 0,
        min_shown_percent: PERCENT_WITH_COLOURS,
        ..pattern("beginning written over", 3, 0, interleaved)
    },
    Pattern {
        overwritten_piece: Some(1),
        min_whole_percent: 0,
        min_shown_percent: 85,
        ..pattern("middle written over", 3, 0, interleaved)
    },
    Pattern {
        overwritten_piece: Some(2),
        min_whole_percent: 0,
        min_shown_percent: 90,
        ..pattern("end written over", 3, 0, interleaved)
    },
];

#[test]
fn recovery_rates_per_fragmentation_pattern() {
    println!(
        "{:<30} {:>5} {:>5} {:>5} {:>5} {:>7}",
        "pattern", "back", "shown", "parts", "wrong", "seconds"
    );
    for pattern in PATTERNS {
        let Recovery {
            whole,
            beginnings,
            shown_percent,
            wrong,
            took,
        } = recover(&pattern);
        let whole_percent = whole * 100 / PHOTOGRAPHS;
        println!(
            "{:<30} {whole_percent:>4}% {shown_percent:>4}% {beginnings:>5} {wrong:>5} {:>7.1}",
            pattern.name,
            took.as_secs_f32(),
        );
        assert_eq!(wrong, 0, "bytes that never were one file");
        assert!(whole_percent >= pattern.min_whole_percent);
        assert!(shown_percent >= pattern.min_shown_percent);
        let has_all_beginnings_and_no_whole = matches!(pattern.overwritten_piece, Some(1..));
        if has_all_beginnings_and_no_whole {
            assert_eq!(beginnings, PHOTOGRAPHS);
        }
    }
}

/// PNGs, which are followed from chunk to chunk within a stretch of the medium.
mod chunks {
    use std::time::{Duration, Instant};

    use argos_engine::carve::png::{self, Attempt, PieceSearch, SearchLimits};
    use argos_engine::carve::{Scratch, Verdict};
    use argos_engine::finding::{ByteOffset, ByteRange, Spans};
    use argos_engine::fixture::NO_BAD_SECTORS;
    use argos_engine::fixture::images::{
        Fragmented, SparseDisk, fragmented_on_sparse_disk, photo_png,
    };

    use super::BLOCK;

    const MIB: u64 = 1024 * 1024;

    fn image() -> Vec<u8> {
        photo_png(300, 200, 0x1234_5678_9ABC_DEF0, 8 << 10)
    }

    fn search(layout: &Fragmented<SparseDisk>, claimed: &Spans, limits: SearchLimits) -> Attempt {
        let (src, medium_len) = (&mut layout.disk.clone(), layout.disk.len);
        let (start, scratch) = (layout.extents[0].start, &mut Scratch::new());
        let broken = match png::validate(src, start, medium_len, scratch) {
            Ok(Verdict::Broken(broken)) => broken,
            verdict => panic!("no image in pieces: {verdict:?}"),
        };
        let search = PieceSearch {
            src,
            medium_len,
            taken: claimed,
            limits,
            must_stop: || false,
            scratch,
        };
        search.run(broken).expect(NO_BAD_SECTORS)
    }

    fn assert_is_found(layout: &Fragmented<SparseDisk>, claimed: &Spans, limits: SearchLimits) {
        let found = search(layout, claimed, limits).reassembly;
        assert_eq!(found.expect("the image").extents, layout.extents);
    }

    #[test]
    fn a_piece_megabytes_from_its_header_is_found_on_either_side() {
        for starts in [[8 * MIB, 32 * MIB], [40 * MIB, 8 * MIB]] {
            let layout = fragmented_on_sparse_disk(64 * MIB, &image(), &starts, BLOCK);
            assert_is_found(&layout, &Spans::default(), SearchLimits::default());
            assert_eq!(layout.disk.read_extents(&layout.extents), image());
        }
    }

    /// An allocator writes on from where it stopped, so the places nearest the
    /// break are looked at first, wherever on the medium that is.
    #[test]
    fn the_places_nearest_the_break_come_first() {
        let starts = [40 * MIB, 42 * MIB];
        let layout = fragmented_on_sparse_disk(64 * MIB, &image(), &starts, BLOCK);
        let limits = SearchLimits {
            max_hypotheses: 1_100,
            ..SearchLimits::default()
        };
        assert_is_found(&layout, &Spans::default(), limits);
    }

    #[test]
    fn an_image_whose_rest_is_not_on_the_medium_is_not_found() {
        let (image, header) = (image(), 8 * MIB);
        let held = &image[..image.len() / 2];
        let layout = Fragmented {
            disk: SparseDisk::noisy(64 * MIB).with(header, held),
            extents: vec![ByteRange::new(ByteOffset::new(header), held.len() as u64)],
            image,
        };
        let found = search(&layout, &Spans::default(), SearchLimits::default());
        assert_eq!(found.reassembly, None);
    }

    /// A disk hands the search one extent for each file already recovered, over
    /// a million on a terabyte, and it asks about them for every block it
    /// considers.
    #[test]
    fn what_was_recovered_elsewhere_neither_changes_the_search_nor_slows_it() {
        let starts = [4, 1500].map(|block| (block * BLOCK) as u64);
        let layout = fragmented_on_sparse_disk(8 * MIB, &image(), &starts, BLOCK);
        let fastest_of_three = |files_elsewhere: u64| {
            let claimed: Spans = (0..files_elsewhere)
                .map(|index| ByteRange::new(ByteOffset::new(8 * MIB + index * 8192), 4096))
                .collect();
            let runs = [(); 3].map(|()| {
                let began = Instant::now();
                assert_is_found(&layout, &claimed, SearchLimits::default());
                began.elapsed()
            });
            runs.into_iter().min().expect("three runs")
        };

        let [none, some, all] = [0, 100_000, 400_000].map(fastest_of_three);
        let unmeasurable = Duration::from_millis(50);
        assert!(
            all < none * 5 + unmeasurable && all < some * 2 + unmeasurable,
            "{none:?} with nothing recovered, {some:?} with a quarter, {all:?} with all"
        );
    }
}

/// Recall on images whose answers somebody else published.
///
/// Everything above looks for what this project planted. A published corpus,
/// such as the DFRWS carving challenges of 2006 and 2007 or the `CFReDS` file
/// carving cases of NIST, was split up by people with no stake in this tool.
/// They are too large to keep here, so `ARGOS_CORPUS_DIR` names a directory
/// that holds, for each case, `case.raw` (or `.dd`, `.img`, `.bin`) and
/// `case.sha256`, the digests of the files in it as `sha256sum` writes them.
/// Without it there is nothing to measure and the test passes.
mod published {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};

    use argos_engine::ScanConfig;
    use argos_engine::finding::Digest;
    use argos_engine::fixture::images::{Disk, photo_jpeg};

    use super::scan_without_deadline;

    type NamesByDigest = BTreeMap<String, String>;

    fn parse_sha256sum(text: &str) -> Result<NamesByDigest, String> {
        const BINARY_MODE: char = '*';

        let mut names = BTreeMap::new();
        for (index, line) in text.lines().map(str::trim).enumerate() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (digest, name) = line
                .split_once(char::is_whitespace)
                .filter(|(digest, _)| {
                    digest.len() == 2 * Digest::LEN
                        && digest.bytes().all(|digit| digit.is_ascii_hexdigit())
                })
                .ok_or_else(|| format!("line {}: not a digest and a name", index + 1))?;
            let name = name.trim_start().trim_start_matches(BINARY_MODE);
            names.insert(digest.to_lowercase(), name.to_owned());
        }
        Ok(names)
    }

    fn count_artifacts_and_name_missed(
        image: &[u8],
        wanted: &NamesByDigest,
    ) -> (usize, Vec<String>) {
        let config = ScanConfig::builder().min_long_side(0);
        let (artifacts, _) =
            scan_without_deadline(&Cursor::new(image), image.len() as u64, 4, config);
        let mut missed = wanted.clone();
        for artifact in &artifacts {
            missed.remove(&artifact.sha256.to_string());
        }
        (artifacts.len(), missed.into_values().collect())
    }

    fn image_beside(list: &Path) -> PathBuf {
        ["raw", "dd", "img", "bin"]
            .map(|kind| list.with_extension(kind))
            .into_iter()
            .find(|image| image.is_file())
            .unwrap_or_else(|| panic!("no image beside {}", list.display()))
    }

    #[test]
    fn recall_against_published_corpora() {
        let Some(directory) = std::env::var_os("ARGOS_CORPUS_DIR").map(PathBuf::from) else {
            println!("ARGOS_CORPUS_DIR names no corpus, so none was measured");
            return;
        };
        let mut cases = 0;
        for entry in fs::read_dir(&directory).expect("the corpus directory") {
            let list = entry.expect("an entry of the corpus directory").path();
            if list.extension().is_none_or(|kind| kind != "sha256") {
                continue;
            }
            let image = image_beside(&list);
            let text = fs::read_to_string(&list).expect("a readable list of answers");
            let wanted =
                parse_sha256sum(&text).unwrap_or_else(|why| panic!("{}: {why}", list.display()));

            let content = fs::read(&image).expect("an image");
            let (recovered, missed) = count_artifacts_and_name_missed(&content, &wanted);

            cases += 1;
            println!(
                "{}: {} of {} known files, {recovered} artifacts in all",
                image.display(),
                wanted.len() - missed.len(),
                wanted.len()
            );
            for name in missed {
                println!("  missed  {name}");
            }
        }
        assert!(cases > 0, "no .sha256 file in {}", directory.display());
    }

    /// What measures the others has to tell a file that came back from one that
    /// did not.
    #[test]
    fn a_recovery_counts_as_found_and_an_absent_file_as_missed() {
        let photographs = [1, 2].map(|seed| photo_jpeg(320, 240, 0xC0F5_0000_0000_0000 + seed));
        let [present, absent] = [&photographs[0], &photographs[1]]
            .map(|bytes| Digest::new(<sha2::Sha256 as sha2::Digest>::digest(bytes).into()));
        let list = format!("{present}  present.jpg\n{absent} *absent.jpg\n");
        let image = Disk::filled(4 << 20)
            .with(1 << 20, &photographs[0])
            .into_bytes();

        let wanted = parse_sha256sum(&list).expect("two answers");
        let (recovered, missed) = count_artifacts_and_name_missed(&image, &wanted);

        assert_eq!(recovered, 1);
        assert_eq!(missed, ["absent.jpg"]);
    }

    /// A list cut short would flatter the recall.
    #[test]
    fn an_answer_that_cannot_be_read_is_refused() {
        let digest = "0".repeat(64);
        let good = format!("# a comment\n\n{digest}  a name.jpg\n");
        let names = parse_sha256sum(&good).expect("one answer");
        assert_eq!(names[&digest], "a name.jpg");

        for bad in [digest.as_str(), "nothexdigits  x.jpg"] {
            parse_sha256sum(bad).unwrap_err();
        }
    }
}

/// How much of what a disk still holds a scan gives back.
///
/// Every disk here has had a life before the one it has now. Pictures were
/// copied to it, it was formatted, perhaps for another system, and it was used
/// again. Or something was written into the middle of each picture. The test
/// knows which bytes of each picture are left, and so how many of its pixels a
/// perfect recovery would return. What a scan returns is held against that.
///
/// No pixel may come back that is not the picture's own, and no file of today
/// may be said to be lost. How bright the end of a picture is whose middle is gone
/// is what its thumbnail tells, and may be a little off. That says to within a row
/// where in the picture something belongs that has a hole on either side, and little
/// may lie in the wrong one. How much does come back is printed under `--nocapture`
/// and held to floors, so that a scan that gets worse fails here.
mod disk_history {
    use std::fmt::Display;
    use std::io::Cursor;
    use std::ops::Range;

    use argos_engine::carve::raster::decode_rgba;
    use argos_engine::finding::{Confidence, Format, PixelImage};
    use argos_engine::fixture::Collected;
    use argos_engine::fixture::images::{Camera, Noise, TAKEN, jpeg_header, mcu_boundaries, noise};
    use argos_engine::fixture::volumes::{
        APFS_VOLUME, ApfsContainer, BTRFS_DATA, BTRFS_DATA_AT, BTRFS_FS_TREE, BTRFS_METADATA,
        BTRFS_METADATA_AT, BtrfsVolume, EXT4_BLOCK, EXT4_BLOCKS_PER_GROUP, EXT4_DATA_AT, EXT4_ROOT,
        Ext4Volume, FatVolume, FilePlan, NTFS_FIRST_FILE, NTFS_RECORD, NtfsLayout, NtfsRecord,
        NtfsVolume, SECTOR, mbr,
    };
    use argos_engine::{ScanConfig, ScanReport};

    use super::scan_without_deadline;

    const MIB: usize = 1 << 20;
    const CLUSTER: usize = 4096;

    const PARTITION_AT: usize = MIB;
    const VOLUME_BYTES: usize = 32 * MIB;
    const FILE_AREA: Range<usize> = 3 * MIB..VOLUME_BYTES - 2 * MIB;

    const NTFS_TABLE_OF_WINDOWS: usize = 2 * MIB;
    const NTFS_TABLE_OF_LINUX: usize = 4 * CLUSTER;
    const EXT4_GROUP: usize = EXT4_BLOCKS_PER_GROUP * EXT4_BLOCK;

    const DECODER_TOLERANCE: i32 = 2;
    const THUMBNAIL_TOLERANCE: i32 = 6;
    const MAX_PERCENT_ONE_ROW_OFF: usize = 2;

    fn scan(disk: &[u8]) -> (Vec<Collected>, ScanReport) {
        let len = disk.len() as u64;
        scan_without_deadline(&Cursor::new(disk), len, 2, ScanConfig::builder())
    }

    fn in_parallel<T: Send>(count: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
        std::thread::scope(|scope| {
            let work = &work;
            let running: Vec<_> = (0..count)
                .map(|index| scope.spawn(move || work(index)))
                .collect();
            running
                .into_iter()
                .map(|thread| thread.join().expect("no panic"))
                .collect()
        })
    }

    fn count_true(flags: &[bool]) -> usize {
        flags.iter().filter(|flag| **flag).count()
    }

    struct Photo {
        name: String,
        bytes: Vec<u8>,
        pieces: usize,
        pixels: PixelImage,
        mcu_boundaries: Vec<usize>,
        mcus_per_row: u32,
        mcu_size: (u32, u32),
    }

    #[derive(Default)]
    struct ShownMcus {
        is_own: Vec<bool>,
        one_row_off: usize,
        foreign: usize,
    }

    impl Photo {
        fn take(index: usize, seed: u64) -> Self {
            let sizes = [(1024, 768), (1280, 960), (1600, 1200), (2048, 1536)];
            let camera = if index % 3 == 2 {
                Camera::PHONE
            } else {
                Camera::COMPACT
            };
            let taken = format!("2008:07:{:02} 15:42:07", 1 + index % 28);
            let seed = (seed + index as u64).wrapping_mul(0x51ED_2A11_0000_0001);
            let bytes = camera.picture(sizes[index % sizes.len()], &taken, seed);
            let (header, _) = jpeg_header(&bytes);
            Self {
                name: format!("IMG_{:04}.JPG", 100 + index),
                pieces: if index % 5 == 1 { 2 } else { 1 },
                pixels: decode_rgba(Format::Jpeg, &bytes).expect("a picture"),
                mcu_boundaries: mcu_boundaries(&bytes),
                mcus_per_row: header.mcus_per_row(),
                mcu_size: header.mcu_size(),
                bytes,
            }
        }

        fn mcu_count(&self) -> usize {
            self.mcu_boundaries.len() - 1
        }

        fn piece_bytes(&self) -> usize {
            (self.bytes.len() / self.pieces).next_multiple_of(CLUSTER)
        }

        fn intact_mcus(&self, volume: &[u8], parts: &[(usize, usize)]) -> Vec<bool> {
            let mut is_sector_intact = Vec::new();
            let mut content = self.bytes.as_slice();
            for &(at, len) in parts {
                let (part, rest) = content.split_at(len);
                let sectors = part.chunks(SECTOR).zip(volume[at..][..len].chunks(SECTOR));
                is_sector_intact.extend(sectors.map(|(was, is)| was == is));
                content = rest;
            }
            self.mcu_boundaries
                .windows(2)
                .map(|boundaries| {
                    let last_byte_of_previous_mcu = boundaries[0] - 1;
                    let first_sector = last_byte_of_previous_mcu / SECTOR;
                    let sectors = first_sector..boundaries[1].div_ceil(SECTOR);
                    is_sector_intact[sectors].iter().all(|is| *is)
                })
                .collect()
        }

        fn compare(&self, artifact: &Collected) -> Option<ShownMcus> {
            let finding = &artifact.finding;
            let picture = decode_rgba(finding.format, &artifact.bytes)?;
            let size = |picture: &PixelImage| (picture.width(), picture.height());
            if size(&picture) != size(&self.pixels) {
                return None;
            }
            let is_placed_by_thumbnail = finding.confidence == Confidence::Rebuilt;
            let tolerance = if is_placed_by_thumbnail {
                DECODER_TOLERANCE + THUMBNAIL_TOLERANCE
            } else {
                DECODER_TOLERANCE
            };
            let count = u32::try_from(self.mcu_count()).expect("a small picture");
            let mut shown = ShownMcus::default();
            for mcu in 0..count {
                let matches_own = |own: u32| self.is_shown(own, &picture, mcu, tolerance);
                let is_own = matches_own(mcu);
                shown.is_own.push(is_own);
                if is_own || self.is_of_one_color(&picture, mcu) {
                    continue;
                }
                let (above, below) = (mcu.checked_sub(self.mcus_per_row), mcu + self.mcus_per_row);
                let mut rows_beside = above.into_iter().chain((below < count).then_some(below));
                if is_placed_by_thumbnail && rows_beside.any(matches_own) {
                    shown.one_row_off += 1;
                } else {
                    shown.foreign += 1;
                }
            }
            Some(shown)
        }

        fn is_shown(&self, own: u32, picture: &PixelImage, mcu: u32, tolerance: i32) -> bool {
            const MAX_SPREAD_BY_ROUNDING: i32 = 6;

            (0..4).all(|channel| {
                let level = |of: &PixelImage, at: usize| i32::from(of.rgba()[at + channel]);
                let levels = || {
                    let offsets = self.pixel_offsets(own).zip(self.pixel_offsets(mcu));
                    offsets.map(|(own, at)| (level(&self.pixels, own), level(picture, at)))
                };
                let is_unclipped = |level: i32| (1..255).contains(&level);
                let errors = levels()
                    .filter(|(was, is)| is_unclipped(*was) && is_unclipped(*is))
                    .map(|(was, is)| is - was);
                let extremes = errors.clone().max().zip(errors.min());
                extremes.is_none_or(|(most, least)| most - least <= MAX_SPREAD_BY_ROUNDING)
                    && levels().all(|(was, is)| (is - was).abs() <= tolerance)
            })
        }

        fn is_of_one_color(&self, picture: &PixelImage, mcu: u32) -> bool {
            let mut pixels = self
                .pixel_offsets(mcu)
                .map(|at| &picture.rgba()[at..at + 4]);
            let first = pixels.next().expect("an MCU has pixels");
            pixels.all(|pixel| {
                let mut levels = pixel.iter().zip(first);
                levels.all(|(level, first)| i32::from(level.abs_diff(*first)) <= DECODER_TOLERANCE)
            })
        }

        fn pixel_offsets(&self, mcu: u32) -> impl Iterator<Item = usize> + Clone + use<> {
            const EDGE_BLENDED_WITH_NEXT_MCU: u32 = 2;

            let ((columns, rows), width) = (self.mcu_size, self.pixels.width());
            let left = mcu % self.mcus_per_row * columns;
            let top = mcu / self.mcus_per_row * rows;
            let inner = |edge, size| {
                edge + EDGE_BLENDED_WITH_NEXT_MCU..edge + size - EDGE_BLENDED_WITH_NEXT_MCU
            };
            inner(top, rows).flat_map(move |row| {
                inner(left, columns).map(move |column| (row * width + column) as usize * 4)
            })
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum FileSystem {
        Ntfs,
        NtfsOfLinux,
        Ext4,
        Fat32,
        ExFat,
        Btrfs,
        Apfs,
    }

    impl FileSystem {
        fn volume_with(self, files: &[FilePlan], older_files: usize) -> Vec<u8> {
            match self {
                Self::Ntfs => ntfs_volume(NTFS_TABLE_OF_WINDOWS, files, older_files),
                Self::NtfsOfLinux => ntfs_volume(NTFS_TABLE_OF_LINUX, files, older_files),
                Self::Ext4 => ext4_volume(files),
                Self::Btrfs => btrfs_volume(files, older_files),
                Self::Apfs => apfs_volume(files),
                Self::Fat32 | Self::ExFat => panic!("only the first life of a card is here"),
            }
        }

        fn volume_with_album(self, album: &[Photo]) -> (Vec<u8>, Vec<FilePlan>) {
            match self {
                Self::Fat32 => card_with_album(FatVolume::fat32(VOLUME_BYTES, CLUSTER), album),
                Self::ExFat => card_with_album(FatVolume::exfat(VOLUME_BYTES, CLUSTER), album),
                _ => {
                    let (photos, others) = plan_album(album);
                    let files = [others, photos.clone()].concat();
                    (self.volume_with(&files, 64), photos)
                }
            }
        }

        fn parts_blanked_by_format(self) -> Vec<(usize, usize)> {
            match self {
                Self::Ntfs | Self::NtfsOfLinux => vec![(0, 8 * 1024)],
                Self::Ext4 => (0..VOLUME_BYTES)
                    .step_by(EXT4_GROUP)
                    .map(|group| (group, EXT4_DATA_AT))
                    .chain([(VOLUME_BYTES - 64 * 1024, 64 * 1024)])
                    .collect(),
                Self::Btrfs => vec![(0, 2 * MIB), (VOLUME_BYTES - 2 * MIB, 2 * MIB)],
                Self::Fat32 | Self::ExFat | Self::Apfs => Vec::new(),
            }
        }

        fn quick_format(self, volume: &mut [u8], files: &[FilePlan]) {
            let formatted = self.volume_with(files, 0);
            for (old, new) in volume.chunks_mut(CLUSTER).zip(formatted.chunks(CLUSTER)) {
                if new.iter().any(|byte| *byte != 0) {
                    old.copy_from_slice(new);
                }
            }
            let parts = files.iter().flat_map(|file| file.parts.iter().copied());
            for (at, len) in self.parts_blanked_by_format().into_iter().chain(parts) {
                volume[at..at + len].copy_from_slice(&formatted[at..at + len]);
            }
        }
    }

    fn ntfs_volume(table_at: usize, files: &[FilePlan], older_files: usize) -> Vec<u8> {
        let system_files = usize::try_from(NTFS_FIRST_FILE).expect("a small number");
        let records = system_files + older_files + files.len();
        let clusters = (records * NTFS_RECORD).div_ceil(CLUSTER) as u64;
        let layout = NtfsLayout {
            table: vec![((table_at / CLUSTER) as u64, clusters)],
            ..NtfsLayout::default()
        };
        let mut volume = NtfsVolume::with_layout(VOLUME_BYTES, layout);
        for number in 0..older_files {
            let record = NtfsRecord::live(&format!("note-{number}.txt"));
            volume.add(record.attribute(0x80, b"a few words"));
        }
        for file in files {
            let record = volume.store_content(NtfsRecord::live(&file.name), file);
            volume.add(record);
        }
        volume.into_bytes()
    }

    fn ext4_volume(files: &[FilePlan]) -> Vec<u8> {
        let mut volume = Ext4Volume::new(VOLUME_BYTES);
        let folder = volume.folder(EXT4_ROOT, "Pictures");
        for file in files {
            volume.add(folder, file);
        }
        volume.into_bytes()
    }

    fn btrfs_volume(files: &[FilePlan], older_files: usize) -> Vec<u8> {
        const METADATA_BYTES: usize = 3 * MIB / 4;
        const METADATA_BEHIND_WHAT_A_FORMAT_BLANKS: usize = FILE_AREA.start - METADATA_BYTES;

        let fsid_of_this_format = [u8::from(older_files > 0); 16];
        let mut volume = BtrfsVolume::new(VOLUME_BYTES).with_fsid(fsid_of_this_format);
        volume.remove_chunk(BTRFS_METADATA_AT);
        volume.remove_chunk(BTRFS_DATA_AT);
        volume.add_chunk(
            BTRFS_METADATA,
            METADATA_BEHIND_WHAT_A_FORMAT_BLANKS,
            METADATA_BYTES,
        );
        volume.add_chunk(BTRFS_DATA, FILE_AREA.start, VOLUME_BYTES - FILE_AREA.start);
        let mut held: Vec<_> = (0..older_files)
            .map(|number| volume.add_inline(&format!("note-{number}.txt"), b"a few words"))
            .collect();
        held.extend(files.iter().map(|file| volume.add(file)));
        let held: Vec<_> = held.iter().collect();
        volume.write(BTRFS_FS_TREE, &held.chunks(8).collect::<Vec<_>>());
        volume.commit();
        volume.into_bytes()
    }

    fn apfs_volume(files: &[FilePlan]) -> Vec<u8> {
        let mut container = ApfsContainer::new(VOLUME_BYTES);
        let held: Vec<_> = files.iter().map(|file| container.add(file)).collect();
        let held: Vec<_> = held.iter().collect();
        container.write(APFS_VOLUME, &held.chunks(8).collect::<Vec<_>>());
        container.commit();
        container.into_bytes()
    }

    fn plan_album(album: &[Photo]) -> (Vec<FilePlan>, Vec<FilePlan>) {
        let mut free = FILE_AREA.start;
        let mut allocate = |len: usize| {
            let len = len.next_multiple_of(CLUSTER);
            if free / EXT4_GROUP != (free + len) / EXT4_GROUP {
                free = free.next_multiple_of(EXT4_GROUP) + EXT4_DATA_AT;
            }
            free += len;
            free - len
        };
        let (mut photos, mut others) = (Vec::new(), Vec::new());
        for (index, photo) in album.iter().enumerate() {
            let mut parts = Vec::new();
            for part in photo.bytes.chunks(photo.piece_bytes()) {
                parts.push((allocate(part.len()), part.len()));
                let len = (1 + 7 * index % 40) * CLUSTER;
                let name = format!("other-{index}-{}.dat", parts.len());
                let content = noise(others.len() as u64 + 1, len);
                others.push(FilePlan::new(&name, allocate(len), len).with_content(content));
            }
            let plan = FilePlan::fragmented(&photo.name, &parts);
            photos.push(plan.with_content(photo.bytes.clone()));
        }
        (photos, others)
    }

    fn card_with_album(mut volume: FatVolume, album: &[Photo]) -> (Vec<u8>, Vec<FilePlan>) {
        const ROOT: usize = FatVolume::ROOT;

        volume.write(ROOT, "FIRST.DAT", &noise(1, FILE_AREA.start));
        let folder = volume.folder(ROOT, "DCIM", 2);
        let mut plans = Vec::new();
        for (index, photo) in album.iter().enumerate() {
            let holes: Vec<_> = (1..photo.pieces)
                .map(|hole| {
                    let seed = (index * 8 + hole) as u64;
                    let gone = volume.write(ROOT, "GONE.DAT", &noise(seed, photo.piece_bytes()));
                    volume.write(ROOT, "KEPT.DAT", &noise(seed + 1, 9 * CLUSTER));
                    gone
                })
                .collect();
            for hole in &holes {
                volume.delete(hole);
            }
            plans.push(volume.write(folder, &photo.name, &photo.bytes).plan);
        }
        (volume.into_bytes(), plans)
    }

    fn files_written_since(percent: usize, run: usize, photos: &[Photo]) -> Vec<FilePlan> {
        let mut free_runs = shuffled_free_runs(percent, run);
        let mut photos = photos.iter();
        let mut files = Vec::new();
        while !free_runs.is_empty() {
            let index = files.len();
            let photo = (index % 4 == 0).then(|| photos.next()).flatten();
            let (name, content) = match (index % 4, photo) {
                (0, Some(photo)) => (format!("NEW_{index:04}.JPG"), photo.bytes.clone()),
                (1, _) => (
                    format!("new-{index}.txt"),
                    b"All work and no play. ".repeat(8 * run / 22),
                ),
                (2, _) => (format!("new-{index}.bin"), vec![0; 8 * run]),
                _ => (format!("new-{index}.zip"), noise(index as u64 + 1, 8 * run)),
            };
            let kept = free_runs.len().saturating_sub(content.len().div_ceil(run));
            let parts: Vec<_> = free_runs
                .split_off(kept)
                .into_iter()
                .zip(content.chunks(run))
                .map(|(at, part)| (at, part.len()))
                .collect();
            let len = parts.iter().map(|(_, len)| len).sum();
            files.push(FilePlan::fragmented(&name, &parts).with_content(content[..len].to_vec()));
        }
        files
    }

    fn shuffled_free_runs(percent: usize, run: usize) -> Vec<usize> {
        let mut random = Noise::new((percent * run) as u64 + 1);
        let mut runs: Vec<usize> = (FILE_AREA.start..FILE_AREA.end - run)
            .step_by(run)
            .filter(|at| at % EXT4_GROUP >= EXT4_DATA_AT)
            .collect();
        for index in (1..runs.len()).rev() {
            runs.swap(index, random.below(index + 1));
        }
        runs.truncate(percent * VOLUME_BYTES / 100 / run);
        runs
    }

    struct History {
        first: FileSystem,
        second: FileSystem,
        percent_written_since: usize,
        run_written_since: usize,
        min_whole: usize,
        min_named: usize,
        min_percent_back: usize,
    }

    struct UsedDisk {
        bytes: Vec<u8>,
        album_files: Vec<FilePlan>,
        files_of_today: Vec<FilePlan>,
    }

    impl History {
        fn name(&self) -> String {
            let (percent, kib) = (self.percent_written_since, self.run_written_since / 1024);
            format!(
                "{:?}, {:?}, {percent}% in {kib} KiB",
                self.first, self.second
            )
        }

        fn disk(&self, album: &[Photo], others: &[Photo]) -> UsedDisk {
            let sectors = |bytes: usize| u32::try_from(bytes / SECTOR).expect("a small disk");
            let partition = (sectors(PARTITION_AT), sectors(VOLUME_BYTES), 7);
            let (volume, album_files) = self.first.volume_with_album(album);
            let files_of_today =
                files_written_since(self.percent_written_since, self.run_written_since, others);
            let mut bytes = vec![0; PARTITION_AT + VOLUME_BYTES];
            bytes[..SECTOR].copy_from_slice(&mbr(&[partition]));
            bytes[PARTITION_AT..].copy_from_slice(&volume);
            self.second
                .quick_format(&mut bytes[PARTITION_AT..], &files_of_today);
            UsedDisk {
                bytes,
                album_files,
                files_of_today,
            }
        }
    }

    fn holds(file: &FilePlan, at: usize) -> bool {
        let mut parts = file.parts.iter();
        parts.any(|&(start, len)| (start..start + len).contains(&at))
    }

    fn offset_in_volume(artifact: &Collected) -> usize {
        let at = artifact.finding.start().get();
        usize::try_from(at).expect("a small disk") - PARTITION_AT
    }

    impl UsedDisk {
        fn is_in_a_file_of_today(&self, artifact: &Collected) -> bool {
            let at = offset_in_volume(artifact);
            self.files_of_today.iter().any(|file| holds(file, at))
        }

        fn count_files_of_today_called_lost(
            &self,
            artifacts: &[Collected],
            report: &ScanReport,
        ) -> usize {
            let is_put_together_by_its_volume = |artifact: &Collected| {
                let mut files = self.files_of_today.iter();
                files.any(|file| file.parts.len() > 1 && artifact.bytes == file.content)
            };
            let recovered = artifacts
                .iter()
                .filter(|artifact| !is_put_together_by_its_volume(artifact))
                .filter_map(|artifact| artifact.finding.name.as_deref());
            let lost = report.lost_files.iter().map(|file| &*file.name);
            recovered
                .chain(lost)
                .filter(|name| self.files_of_today.iter().any(|file| file.name == *name))
                .count()
        }

        fn count_misnamed(&self, artifacts: &[Collected]) -> usize {
            let is_misnamed = |artifact: &&Collected| {
                let mut files = self.album_files.iter().chain(&self.files_of_today);
                artifact.finding.name.as_deref().is_some_and(|name| {
                    !files.any(|file| file.name == name && holds(file, offset_in_volume(artifact)))
                })
            };
            artifacts.iter().filter(is_misnamed).count()
        }
    }

    #[derive(Debug, Default)]
    struct Outcome {
        whole_left: usize,
        whole_back: usize,
        named: usize,
        mcus_left: usize,
        mcus_back: usize,
        mcus_one_row_off: usize,
        mcus_foreign: usize,
        called_lost: usize,
        misnamed: usize,
    }

    impl Outcome {
        fn of(history: &History, album: &[Photo], others: &[Photo]) -> Self {
            let disk = history.disk(album, others);
            let (artifacts, report) = scan(&disk.bytes);
            let mut outcome = Self {
                called_lost: disk.count_files_of_today_called_lost(&artifacts, &report),
                misnamed: disk.count_misnamed(&artifacts),
                ..Self::default()
            };
            for file in &disk.files_of_today {
                let mut photos = others.iter();
                if let Some(photo) = photos.find(|photo| photo.bytes.starts_with(&file.content)) {
                    let in_file = |artifact: &&Collected| holds(file, offset_in_volume(artifact));
                    outcome.compare(photo, artifacts.iter().filter(in_file));
                }
            }
            for (photo, file) in album.iter().zip(&disk.album_files) {
                let of_photo = artifacts.iter().filter(|artifact| {
                    holds(file, offset_in_volume(artifact)) && !disk.is_in_a_file_of_today(artifact)
                });
                let is_back = outcome.compare(photo, of_photo.clone());
                let is_left = photo.intact_mcus(&disk.bytes[PARTITION_AT..], &file.parts);
                outcome.whole_left += usize::from(is_left.iter().all(|is_left| *is_left));
                outcome.mcus_left += count_true(&is_left);
                outcome.mcus_back += count_true(&is_back);
                let mut whole = of_photo.filter(|artifact| artifact.bytes == photo.bytes);
                if let Some(artifact) = whole.next_back() {
                    let finding = &artifact.finding;
                    let is_named = finding.name.as_deref() == Some(photo.name.as_str());
                    let times = &finding.timestamps;
                    let is_dated = times.created.is_some() || times.modified.is_some();
                    outcome.whole_back += 1;
                    outcome.named += usize::from(is_named && is_dated);
                }
            }
            outcome
        }

        fn compare<'a>(
            &mut self,
            photo: &Photo,
            artifacts: impl Iterator<Item = &'a Collected>,
        ) -> Vec<bool> {
            let mut is_back = vec![false; photo.mcu_count()];
            for shown in artifacts.filter_map(|artifact| photo.compare(artifact)) {
                self.mcus_one_row_off += shown.one_row_off;
                self.mcus_foreign += shown.foreign;
                for (is_back, is_own) in is_back.iter_mut().zip(shown.is_own) {
                    *is_back |= is_own;
                }
            }
            is_back
        }

        fn percent_back(&self) -> usize {
            self.mcus_back * 100 / self.mcus_left.max(1)
        }

        fn columns(&self, album_mcus: usize) -> [usize; 9] {
            [
                self.whole_left,
                self.whole_back,
                self.named,
                self.mcus_left * 100 / album_mcus,
                self.percent_back(),
                self.mcus_one_row_off,
                self.mcus_foreign,
                self.called_lost,
                self.misnamed,
            ]
        }
    }

    fn print_row(name: &str, cells: [impl Display; 9]) {
        let cells = cells.map(|cell| format!("{cell:>9}"));
        println!("{name:<30}{}", cells.concat());
    }

    struct Overwrite {
        name: &'static str,
        photo_shift: usize,
        content: fn(offset_in_photo: usize, len: usize, another: &[u8]) -> Vec<u8>,
        reaches_the_next: bool,
    }

    fn zeros(_: usize, len: usize, _: &[u8]) -> Vec<u8> {
        vec![0; len]
    }

    fn random(offset_in_photo: usize, len: usize, _: &[u8]) -> Vec<u8> {
        noise(offset_in_photo as u64, len)
    }

    fn another_below_its_sky(offset_in_photo: usize, len: usize, another: &[u8]) -> Vec<u8> {
        let data = another[another.len() / 2 + offset_in_photo % CLUSTER..].iter();
        data.cycle().take(len).copied().collect()
    }

    impl Overwrite {
        fn photos_per_overwrite(&self) -> usize {
            if self.reaches_the_next { 2 } else { 1 }
        }

        fn disk(&self, album: &[Photo], others: &[Vec<u8>]) -> (Vec<u8>, Vec<usize>) {
            let mut random = Noise::new(0x51ED_0AB6);
            let mut disk = noise(7, MIB);
            let mut starts = Vec::new();
            for photo in album {
                disk.resize(disk.len().next_multiple_of(CLUSTER) + self.photo_shift, 0);
                starts.push(disk.len());
                disk.extend(&photo.bytes);
            }
            disk.extend(noise(8, MIB));
            let data_clusters = |index: usize| {
                let (start, photo) = (starts[index], &album[index]);
                let data_at = start + photo.mcu_boundaries[0];
                data_at.div_ceil(CLUSTER)..(start + photo.bytes.len()) / CLUSTER
            };
            for index in (0..album.len()).step_by(self.photos_per_overwrite()) {
                let clusters = data_clusters(index);
                let inner = clusters.start + 2..clusters.end - 4;
                let len = 16 + random.below(inner.len() * 2 / 3 - 16);
                let from = inner.start + random.below(inner.len() - len);
                let to = if self.reaches_the_next {
                    let next = data_clusters(index + 1);
                    next.start + 1 + random.below(next.len() / 2)
                } else {
                    from + len
                };
                let (at, overwritten) = (from * CLUSTER, &mut disk[from * CLUSTER..to * CLUSTER]);
                let content = (self.content)(at - starts[index], overwritten.len(), &others[index]);
                overwritten.copy_from_slice(&content);
            }
            (disk, starts)
        }

        fn percent_back_and_foreign_mcus(
            &self,
            album: &[Photo],
            others: &[Vec<u8>],
        ) -> (usize, usize) {
            let (disk, starts) = self.disk(album, others);
            let (artifacts, _) = scan(&disk);
            let (mut mcus_left, mut mcus_back, mut mcus_foreign) = (0, 0, 0);
            let photos = album.iter().zip(starts);
            for (photo, start) in photos.step_by(self.photos_per_overwrite()) {
                let shown = artifacts
                    .iter()
                    .filter(|artifact| artifact.finding.start().get() == start as u64)
                    .find_map(|artifact| photo.compare(artifact))
                    .unwrap_or_default();
                let is_left = photo.intact_mcus(&disk, &[(start, photo.bytes.len())]);
                mcus_left += count_true(&is_left);
                mcus_back += count_true(&shown.is_own);
                mcus_foreign += shown.foreign + shown.one_row_off;
            }
            (mcus_back * 100 / mcus_left, mcus_foreign)
        }
    }

    /// The end of a picture is still its data when its middle is gone. The data of another
    /// one decodes there as well as its own did.
    #[test]
    fn what_is_left_of_pictures_that_something_was_written_into() {
        const PICTURES: usize = 24;
        const MIN_PERCENT_BACK: usize = 98;

        let overwrite = |name, photo_shift, content, reaches_the_next| Overwrite {
            name,
            photo_shift,
            content,
            reaches_the_next,
        };
        let another = another_below_its_sky;
        let overwrites = [
            overwrite("nothing", 0, zeros, false),
            overwrite("noise", 0, random, false),
            overwrite("another picture", 0, another, false),
            overwrite("the same on other clusters", 3584, another, false),
            overwrite("noise, up into the next", 0, random, true),
            overwrite("a picture, up into the next", 0, another, true),
        ];
        let album = in_parallel(PICTURES, |index| Photo::take(index, 101));
        let others = in_parallel(PICTURES, |index| {
            Camera::COMPACT.picture((2048, 1536), TAKEN, 0x0E_0001 + index as u64)
        });
        let outcomes = in_parallel(overwrites.len(), |index| {
            overwrites[index].percent_back_and_foreign_mcus(&album, &others)
        });
        for (overwrite, (percent_back, foreign)) in overwrites.iter().zip(&outcomes) {
            println!(
                "{:<28} {percent_back:>4}% back, {foreign} foreign",
                overwrite.name
            );
        }
        for (overwrite, (percent_back, foreign)) in overwrites.iter().zip(outcomes) {
            assert_eq!(foreign, 0, "{}", overwrite.name);
            assert!(
                percent_back >= MIN_PERCENT_BACK,
                "{}: {percent_back}%",
                overwrite.name
            );
        }
    }

    const fn history(
        first: FileSystem,
        second: FileSystem,
        (percent_written_since, run_written_since): (usize, usize),
        [min_whole, min_named, min_percent_back]: [usize; 3],
    ) -> History {
        History {
            first,
            second,
            percent_written_since,
            run_written_since,
            min_whole,
            min_named,
            min_percent_back,
        }
    }

    const HISTORIES: [History; 18] = {
        use FileSystem::{Apfs, Btrfs, ExFat, Ext4, Fat32, Ntfs, NtfsOfLinux};

        const NOTHING: (usize, usize) = (0, MIB);
        [
            history(Ntfs, Ntfs, NOTHING, [16, 16, 100]),
            history(Ntfs, Ext4, NOTHING, [16, 16, 100]),
            history(Ntfs, Btrfs, NOTHING, [16, 16, 100]),
            history(NtfsOfLinux, Ext4, NOTHING, [16, 16, 100]),
            history(Ext4, Ntfs, NOTHING, [16, 16, 100]),
            history(Ext4, Ext4, NOTHING, [16, 0, 100]),
            history(Btrfs, Ext4, NOTHING, [16, 16, 100]),
            history(Btrfs, Btrfs, NOTHING, [16, 16, 100]),
            history(Apfs, Ntfs, NOTHING, [16, 16, 100]),
            history(Fat32, Ntfs, NOTHING, [16, 16, 100]),
            history(ExFat, Ext4, NOTHING, [14, 14, 95]),
            history(Ntfs, Ntfs, (25, MIB), [8, 8, 99]),
            history(Ext4, Ntfs, (50, MIB), [3, 3, 90]),
            history(Ntfs, Ntfs, (10, MIB / 16), [11, 11, 94]),
            history(Ntfs, Ntfs, (25, MIB / 16), [3, 3, 59]),
            history(Ext4, Ntfs, (25, MIB / 4), [5, 5, 78]),
            history(Fat32, Ntfs, (5, MIB / 16), [11, 0, 92]),
            history(ExFat, Ext4, (10, MIB / 16), [9, 9, 91]),
        ]
    };

    #[test]
    fn what_is_left_of_an_album_after_a_format() {
        const COLUMNS: [&str; 9] = [
            "whole", "back", "named", "% left", "% back", "row off", "foreign", "lost", "misnamed",
        ];

        let mut album = in_parallel(20, |index| Photo::take(index, 1));
        let others = album.split_off(16);
        let outcomes = in_parallel(HISTORIES.len(), |index| {
            Outcome::of(&HISTORIES[index], &album, &others)
        });

        let album_mcus = album.iter().map(Photo::mcu_count).sum();
        print_row("history", COLUMNS);
        for (history, outcome) in HISTORIES.iter().zip(&outcomes) {
            print_row(&history.name(), outcome.columns(album_mcus));
        }
        for (history, outcome) in HISTORIES.iter().zip(&outcomes) {
            let case = format!("{}: {outcome:?}", history.name());
            assert_eq!(outcome.mcus_foreign, 0, "{case}");
            assert!(
                outcome.mcus_one_row_off * 100 <= outcome.mcus_left * MAX_PERCENT_ONE_ROW_OFF,
                "{case}"
            );
            assert_eq!(outcome.called_lost, 0, "{case}");
            assert_eq!(outcome.misnamed, 0, "{case}");
            assert!(outcome.whole_back >= history.min_whole, "{case}");
            assert!(outcome.named >= history.min_named, "{case}");
            assert!(outcome.percent_back() >= history.min_percent_back, "{case}");
        }
    }
}
