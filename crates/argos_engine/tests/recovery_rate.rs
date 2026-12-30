//! How much comes back, and what finding it costs.
//!
//! Nothing may be reported that was not planted. That much is absolute: a
//! search that recovers more by sometimes joining bytes that never were one
//! file is worse than one that recovers less, because nobody can tell its
//! results apart. The rates are measured, printed under `--nocapture`, and held
//! to floors, so that a search that gets worse fails here.

use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use argos_engine::carve::compose::compose;
use argos_engine::carve::{BLOCK_BYTES as BLOCK, Scratch};
use argos_engine::finding::{ByteOffset, ByteRange, Finding, Spans};
use argos_engine::fixture::images::{Camera, SparseDisk, photo_jpeg};
use argos_engine::fixture::{Collected, Collector};
use argos_engine::{Discard, Medium, ScanConfig, ScanSession};

const MEMORY: &str = "memory has no bad sectors";

/// One way the files of a disk end up in pieces.
struct Pattern {
    name: &'static str,
    /// One of its photographs.
    photograph: fn(sample: usize) -> Vec<u8>,
    /// Pieces that each of them is in.
    pieces: usize,
    /// Blocks between two pieces.
    gap: usize,
    /// Bytes more behind the first half of the pieces.
    far: u64,
    /// Sector that the volume begins at, whose clusters are of [`BLOCK`] bytes.
    volume: u64,
    /// The order that the pieces lie in: of each, the photograph and the place
    /// that it has in that.
    order: fn(photograph: usize, piece: usize) -> (usize, usize),
    /// The piece of each photograph that something was written over.
    lost: Option<usize>,
    /// Percent of the photographs that have to come back whole, and of the bytes that are
    /// left of all of them that have to be in something that comes back.
    floor: usize,
    shown: u64,
}

/// Photographs on each disk.
const SAMPLES: usize = 8;

/// One photograph after the other, from its first piece to its last.
fn forwards(photograph: usize, piece: usize) -> (usize, usize) {
    (photograph, piece)
}

/// From its last piece to its first.
fn backwards(photograph: usize, piece: usize) -> (usize, usize) {
    (photograph, usize::MAX - piece)
}

/// Behind each piece the next one of the photograph before. Without a gap a
/// break lies in front of the middle of another photograph.
fn mixed(photograph: usize, piece: usize) -> (usize, usize) {
    (photograph + piece, piece)
}

/// All first pieces, then all second ones.
fn apart(photograph: usize, piece: usize) -> (usize, usize) {
    (piece, photograph)
}

/// The pieces in no order at all.
fn shuffled(photograph: usize, piece: usize) -> (usize, usize) {
    ((photograph * 5 + piece * 11 + 3) % 13, photograph)
}

/// When all of them were taken.
const TAKEN: &str = "2008:07:12 15:30:00";

fn seed(sample: usize) -> u64 {
    0x51ED_2A11_0000_0001_u64.wrapping_mul(sample as u64 + 1)
}

/// Photographs of all kinds. Half of them have a thumbnail to go by, as what a
/// camera writes has, and of the others there is nothing but their rows.
fn various(sample: usize) -> Vec<u8> {
    let seed = seed(sample);
    match sample % 4 {
        0 => Camera::COMPACT.picture((1600, 1200), TAKEN, seed),
        1 => without_exif(&Camera::PHONE.picture((1600, 1200), TAKEN, seed)),
        2 => Camera::PHONE.picture((2048, 1536), TAKEN, seed),
        _ => photo_jpeg(2048, 1536, seed),
    }
}

/// The same from a camera that writes restart markers.
fn marked(sample: usize) -> Vec<u8> {
    let seed = seed(sample);
    match sample % 4 {
        0 | 1 => Camera::MARKED.picture((1600, 1200), TAKEN, seed),
        _ => without_exif(&Camera::MARKED.picture((2048, 1536), TAKEN, seed)),
    }
}

/// Each scene twice, from a hand that moved a little in between.
fn twice(sample: usize) -> Vec<u8> {
    let (seed, moved) = (seed(sample / 2), [(0, 0), (6, 4)][sample % 2]);
    let camera = [Camera::COMPACT, Camera::PHONE][sample / 2 % 2];
    camera.picture_moved((1600, 1200), TAKEN, seed, moved)
}

/// `picture` without the segment that a camera begins it with.
fn without_exif(picture: &[u8]) -> Vec<u8> {
    assert_eq!(picture[2..4], [0xFF, 0xE1], "the EXIF comes first");
    let segment = usize::from(u16::from_be_bytes([picture[4], picture[5]]));
    [&picture[..2], &picture[4 + segment..]].concat()
}

/// A photograph and where its pieces were planted.
struct Planted {
    image: Vec<u8>,
    extents: Vec<ByteRange>,
}

impl Planted {
    /// Where in the file the bytes of `extent` lie, when one of its pieces holds
    /// them.
    fn place_of(&self, extent: ByteRange) -> Option<usize> {
        let mut before = 0;
        self.extents.iter().find_map(|piece| {
            let within = extent.start.get().checked_sub(piece.start.get());
            let within = within.filter(|_| extent.end_saturating() <= piece.end_saturating());
            let place = within.map(|within| before + within);
            before += piece.len;
            place.and_then(|place| usize::try_from(place).ok())
        })
    }

    /// Whether nothing in what was `found`, whose extents hold these `bytes`, is of another
    /// file. Nothing between them is left out either, unless it says so.
    fn holds(&self, found: &Finding, bytes: &[u8]) -> bool {
        let extents = found.extents.iter();
        let places: Option<Vec<usize>> = extents.map(|&extent| self.place_of(extent)).collect();
        places.is_some_and(|places| {
            let is_run = self.image[places[0]..].starts_with(bytes);
            is_run || !found.resume_points.is_empty() && places.is_sorted()
        })
    }
}

/// The photographs of `pattern` on a disk.
fn planted(pattern: &Pattern) -> (SparseDisk, Vec<Planted>) {
    let mut photographs: Vec<Planted> = (0..SAMPLES)
        .map(|sample| Planted {
            image: (pattern.photograph)(sample),
            extents: vec![ByteRange::new(ByteOffset::new(0), 0); pattern.pieces],
        })
        .collect();
    let mut pieces: Vec<(usize, usize)> = (0..SAMPLES)
        .flat_map(|photograph| (0..pattern.pieces).map(move |piece| (photograph, piece)))
        .collect();
    pieces.sort_by_key(|&(photograph, piece)| (pattern.order)(photograph, piece));

    let mut placed = Vec::new();
    let mut at = pattern.volume * 512;
    for (index, &(which, piece)) in pieces.iter().enumerate() {
        if index == pieces.len() / 2 {
            at += pattern.far;
        }
        let photograph = &mut photographs[which];
        // Not all of one size, so that the count alone does not tell them apart.
        let each = photograph.image.len() / pattern.pieces / BLOCK - which % 3;
        let from = piece * each * BLOCK;
        let is_last = piece + 1 == pattern.pieces;
        let to = if is_last {
            photograph.image.len()
        } else {
            from + each * BLOCK
        };
        photograph.extents[piece] = ByteRange::new(ByteOffset::new(at), (to - from) as u64);
        if pattern.lost != Some(piece) {
            placed.push((at, photograph.image[from..to].to_vec()));
        }
        at += ((to - from).next_multiple_of(BLOCK) + pattern.gap * BLOCK) as u64;
    }
    let mut disk = SparseDisk::noisy(at + 64 * BLOCK as u64);
    for (at, bytes) in placed {
        disk = disk.with(at, &bytes);
    }
    (disk, photographs)
}

/// What came of a disk.
struct Measured {
    /// Photographs that came back whole.
    whole: usize,
    /// Photographs that came back up to somewhere.
    parts: usize,
    /// Percent of the bytes that are left of the photographs that something shows.
    shown: u64,
    /// Artifacts that have bytes of two photographs, or others than those that they say.
    wrong: usize,
    took: Duration,
}

/// Scans the disk of `pattern` as `argos scan` does.
fn measure(pattern: &Pattern) -> Measured {
    let (disk, photographs) = planted(pattern);
    let workers = NonZeroUsize::new(4).expect("not zero");
    let config = ScanConfig::builder()
        .workers(workers)
        .min_long_side(0)
        // What comes back does not depend on how busy the machine is.
        .reassembly_budget(None)
        .build()
        .expect("a valid configuration");
    let views = vec![disk.clone(); workers.get()];
    let medium = Medium::new(views, disk.len).expect("a medium");
    let mut sink = Collector::new();
    let began = Instant::now();
    ScanSession::new(config)
        .start(medium, &mut sink, &Discard)
        .expect("a scan");
    let took = began.elapsed();

    let mut has_part = [false; SAMPLES];
    let (mut whole, mut wrong) = (0, 0);
    let (mut shown, scratch) = (Spans::default(), &mut Scratch::new());
    for Collected { finding, bytes, .. } in sink.artifacts() {
        let extents = &finding.extents;
        let read = disk.read_extents(extents);
        let mut owners = photographs.iter();
        let owner = owners.position(|photograph| photograph.holds(finding, &read));
        let is_sound = if finding.resume_points.is_empty() {
            read == *bytes
        } else {
            let lent = finding.donated_header.as_ref().map(|lent| &*lent.bytes);
            let made = compose(lent, &read, extents, &finding.resume_points, scratch);
            made.is_some_and(|made| made.bytes == *bytes)
        };
        let Some(owner) = owner.filter(|_| is_sound) else {
            wrong += 1;
            continue;
        };
        shown.extend(extents.iter().copied());
        if *bytes == photographs[owner].image {
            whole += 1;
        } else if extents[0].start == photographs[owner].extents[0].start {
            has_part[owner] = true;
        }
    }
    let pieces = photographs.iter().flat_map(|photograph| {
        let pieces = photograph.extents.iter().enumerate();
        pieces.filter(|(piece, _)| pattern.lost != Some(*piece))
    });
    let (mut left, mut seen) = (0, 0);
    for (_, piece) in pieces {
        left += piece.len;
        let (mut at, end) = (piece.start.get(), piece.end_saturating().get());
        while at < end {
            let from = shown.next_covered(at).min(end);
            at = shown.next_uncovered(from).min(end);
            seen += at - from;
        }
    }
    Measured {
        whole,
        parts: has_part.into_iter().filter(|has| *has).count(),
        shown: seen * 100 / left,
        wrong,
        took,
    }
}

#[test]
fn recovery_rates_per_fragmentation_pattern() {
    let pattern = |name, pieces, gap, order| Pattern {
        name,
        photograph: various,
        pieces,
        gap,
        far: 0,
        volume: 2048,
        order,
        lost: None,
        floor: 100,
        shown: 100,
    };
    let patterns = [
        pattern("2 pieces, small gap", 2, 1, forwards),
        pattern("2 pieces, large gap", 2, 90, forwards),
        pattern("2 pieces, stored backwards", 2, 9, backwards),
        // Where every volume began up to Windows XP: between two blocks.
        Pattern {
            volume: 63,
            ..pattern("2 pieces, volume at sector 63", 2, 0, mixed)
        },
        // Further than any search block by block goes.
        Pattern {
            far: 192 << 20,
            ..pattern("2 pieces, far apart", 2, 9, apart)
        },
        pattern("2 pieces, another behind them", 2, 0, mixed),
        pattern("3 pieces", 3, 12, forwards),
        pattern("3 pieces, another behind them", 3, 0, mixed),
        Pattern {
            volume: 63,
            ..pattern("4 pieces, in no order", 4, 5, shuffled)
        },
        Pattern {
            photograph: marked,
            ..pattern("4 pieces, restart markers", 4, 0, mixed)
        },
        // Behind a break goes on the other shot of the same scene.
        Pattern {
            photograph: twice,
            ..pattern("2 pieces, each scene twice", 2, 0, mixed)
        },
        Pattern {
            photograph: twice,
            ..pattern("3 pieces, each scene twice", 3, 0, mixed)
        },
        // Two of the eight are without colours, and no camera writes a header for that.
        Pattern {
            lost: Some(0),
            floor: 0,
            shown: 75,
            ..pattern("beginning written over", 3, 0, mixed)
        },
        Pattern {
            lost: Some(1),
            floor: 0,
            shown: 85,
            ..pattern("middle written over", 3, 0, mixed)
        },
        Pattern {
            lost: Some(2),
            floor: 0,
            shown: 90,
            ..pattern("end written over", 3, 0, mixed)
        },
    ];

    println!(
        "{:<30} {:>5} {:>5} {:>5} {:>5} {:>7}",
        "pattern", "back", "shown", "parts", "wrong", "seconds"
    );
    for pattern in patterns {
        let Measured {
            whole,
            parts,
            shown,
            wrong,
            took,
        } = measure(&pattern);
        let percent = whole * 100 / SAMPLES;
        println!(
            "{:<30} {percent:>4}% {shown:>4}% {parts:>5} {wrong:>5} {:>7.1}",
            pattern.name,
            took.as_secs_f32(),
        );
        assert_eq!(wrong, 0, "{}: bytes that never were one file", pattern.name);
        assert!(
            percent >= pattern.floor,
            "{}: {percent}% instead of {}%",
            pattern.name,
            pattern.floor
        );
        assert!(
            shown >= pattern.shown,
            "{}: {shown}% shown instead of {}%",
            pattern.name,
            pattern.shown
        );
        // The first piece is there and says what it is.
        if matches!(pattern.lost, Some(1..)) {
            assert_eq!(parts, SAMPLES, "{}: beginnings", pattern.name);
        }
    }
}

/// PNGs, which are followed from chunk to chunk within a stretch of the medium.
mod chunks {
    use argos_engine::carve::png::{self, Attempt, PieceSearch, SearchLimits};
    use argos_engine::carve::{BrokenImage, Scratch, Verdict};
    use argos_engine::fixture::images::{Fragmented, fragmented_on_sparse_disk, photo_png};

    use super::{BLOCK, ByteOffset, ByteRange, Duration, Instant, MEMORY, Spans, SparseDisk};

    const MIB: u64 = 1024 * 1024;

    fn image() -> Vec<u8> {
        photo_png(300, 200, 0x1234_5678_9ABC_DEF0, 8 << 10)
    }

    fn follow(layout: &Fragmented<SparseDisk>, claimed: &Spans, limits: SearchLimits) -> Attempt {
        let (src, end) = (&mut layout.disk.clone(), layout.disk.len);
        let scratch = &mut Scratch::new();
        let header = layout.extents[0].start;
        let broken: BrokenImage = match png::validate(src, header, end, scratch) {
            Ok(Verdict::Broken(broken)) => broken,
            verdict => panic!("no image in pieces: {verdict:?}"),
        };
        let search = PieceSearch {
            src,
            medium_len: end,
            taken: claimed,
            limits,
            must_stop: || false,
            scratch,
        };
        search.run(broken).expect(MEMORY)
    }

    #[test]
    fn a_piece_megabytes_from_its_header_is_found_on_either_side() {
        for starts in [[8 * MIB, 32 * MIB], [40 * MIB, 8 * MIB]] {
            let layout = fragmented_on_sparse_disk(64 * MIB, &image(), &starts, BLOCK);
            let found = follow(&layout, &Spans::default(), SearchLimits::default());
            let found = found.reassembly.expect("the image");
            assert_eq!(found.extents, layout.extents);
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
        let found = follow(&layout, &Spans::default(), limits).reassembly;
        assert_eq!(found.expect("the image").extents, layout.extents);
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
        let found = follow(&layout, &Spans::default(), SearchLimits::default());
        assert_eq!(found.reassembly, None);
    }

    /// A disk hands the search one extent for each file already recovered, over
    /// a million on a terabyte, and it asks about them for every block it
    /// considers.
    #[test]
    fn what_was_recovered_elsewhere_neither_changes_the_search_nor_slows_it() {
        let starts = [4, 1500].map(|block| (block * BLOCK) as u64);
        let layout = fragmented_on_sparse_disk(8 * MIB, &image(), &starts, BLOCK);
        let elsewhere = |files: u64| -> Spans {
            (0..files)
                .map(|index| ByteRange::new(ByteOffset::new(8 * MIB + index * 8192), 4096))
                .collect()
        };

        // The fastest of three, because a busy machine slows some of them.
        let search = |claimed: &Spans| {
            let runs = [(); 3].map(|()| {
                let began = Instant::now();
                let attempt = follow(&layout, claimed, SearchLimits::default());
                let took = began.elapsed();
                let found = attempt.reassembly.expect("the image");
                assert_eq!(found.extents, layout.extents);
                took
            });
            runs.into_iter().min().expect("three runs")
        };

        let [none, some, all] = [0, 100_000, 400_000].map(|files| search(&elsewhere(files)));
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
    use std::io::Cursor;
    use std::num::NonZeroUsize;
    use std::path::PathBuf;

    use argos_engine::finding::Digest;
    use argos_engine::fixture::Collector;
    use argos_engine::fixture::images::{Disk, photo_jpeg};
    use argos_engine::{Discard, Medium, ScanConfig, ScanSession};

    /// The names `sha256sum` wrote, by digest.
    fn answers(text: &str) -> Result<BTreeMap<String, String>, String> {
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
            // Before the name of a file read in binary mode stands an asterisk.
            let name = name.trim_start().trim_start_matches('*');
            names.insert(digest.to_lowercase(), name.to_owned());
        }
        Ok(names)
    }

    /// Scans `image`: how many artifacts came back, and which of `wanted` did
    /// not, byte for byte.
    fn scan(image: &[u8], wanted: &BTreeMap<String, String>) -> (usize, Vec<String>) {
        let workers = NonZeroUsize::new(4).expect("not zero");
        // Neither a size nor a clock decides what counts; the answers do.
        let config = ScanConfig::builder()
            .workers(workers)
            .min_long_side(0)
            .reassembly_budget(None)
            .build()
            .expect("a valid configuration");
        let views = vec![Cursor::new(image.to_vec()); workers.get()];
        let medium = Medium::new(views, image.len() as u64).expect("a medium");
        let mut sink = Collector::new();
        ScanSession::new(config)
            .start(medium, &mut sink, &Discard)
            .expect("a scan");

        let mut missed = wanted.clone();
        for artifact in sink.artifacts() {
            missed.remove(&artifact.sha256.to_string());
        }
        (sink.artifacts().len(), missed.into_values().collect())
    }

    #[test]
    fn recall_against_published_corpora() {
        let Some(directory) = std::env::var_os("ARGOS_CORPUS_DIR").map(PathBuf::from) else {
            println!("ARGOS_CORPUS_DIR names no corpus, so none was measured");
            return;
        };
        let mut cases = 0;
        for entry in std::fs::read_dir(&directory).expect("the corpus directory") {
            let list = entry.expect("an entry of the corpus directory").path();
            if list.extension().is_none_or(|kind| kind != "sha256") {
                continue;
            }
            let image = ["raw", "dd", "img", "bin"]
                .map(|kind| list.with_extension(kind))
                .into_iter()
                .find(|image| image.is_file())
                .unwrap_or_else(|| panic!("no image beside {}", list.display()));
            let text = std::fs::read_to_string(&list).expect("a readable list of answers");
            let wanted = answers(&text).unwrap_or_else(|why| panic!("{}: {why}", list.display()));

            let (recovered, missed) = scan(&std::fs::read(&image).expect("an image"), &wanted);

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
        let digest =
            |bytes: &[u8]| Digest::new(<sha2::Sha256 as sha2::Digest>::digest(bytes).into());
        let list = format!(
            "{}  present.jpg\n{} *absent.jpg\n",
            digest(&photographs[0]),
            digest(&photographs[1])
        );
        let image = Disk::filled(4 << 20)
            .with(1 << 20, &photographs[0])
            .into_bytes();

        let (recovered, missed) = scan(&image, &answers(&list).expect("two answers"));

        assert_eq!(recovered, 1);
        assert_eq!(missed, ["absent.jpg"]);
    }

    /// A list cut short would flatter the recall.
    #[test]
    fn an_answer_that_cannot_be_read_is_refused() {
        let digest = "0".repeat(64);
        let good = format!("# a comment\n\n{digest}  a name.jpg\n");
        assert_eq!(answers(&good).expect("one answer")[&digest], "a name.jpg");

        for bad in [digest.as_str(), "nothexdigits  x.jpg"] {
            answers(bad).unwrap_err();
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
    use std::io::Cursor;
    use std::num::NonZeroUsize;
    use std::ops::{ControlFlow, Range};

    use argos_engine::carve::Scratch;
    use argos_engine::carve::entropy::{JpegHeader, ScanSource};
    use argos_engine::carve::raster::decode_rgba;
    use argos_engine::finding::{ByteOffset, Confidence, Format, PixelImage};
    use argos_engine::fixture::images::{Camera, Noise};
    use argos_engine::fixture::volumes::{
        APFS_VOLUME, ApfsContainer, BTRFS_DATA, BTRFS_DATA_AT, BTRFS_FS_TREE, BTRFS_METADATA,
        BTRFS_METADATA_AT, BtrfsVolume, EXT4_BLOCK, EXT4_BLOCKS_PER_GROUP, EXT4_DATA_AT, EXT4_ROOT,
        Ext4Volume, FatVolume, FilePlan, NTFS_FIRST_FILE, NTFS_RECORD, NtfsLayout, NtfsRecord,
        NtfsVolume, SECTOR, mbr,
    };
    use argos_engine::fixture::{Collected, Collector};
    use argos_engine::{Discard, Medium, ScanConfig, ScanReport, ScanSession};

    const MIB: usize = 1 << 20;

    /// The one partition of a disk, which begins where every system has put it
    /// since 2008, and its size.
    const PARTITION_AT: usize = MIB;
    const VOLUME: usize = 32 * MIB;

    /// What all of the systems here allot, and so what a picture loses at a time.
    const CLUSTER: usize = 4096;

    /// Where files lie in a volume: between what the systems write at its two ends.
    const FILES: Range<usize> = 3 * MIB..VOLUME - 2 * MIB;

    /// Where the table of an NTFS volume begins that Windows formatted: two formats
    /// of one size put it at the same place. Linux puts it at the front, where most
    /// formats write.
    const NTFS_TABLE: usize = 2 * MIB;
    const MKNTFS_TABLE: usize = 4 * CLUSTER;

    /// How far two decodes of the same data may differ.
    const TOLERANCE: i32 = 2;

    /// What ext4 has at the start of every group.
    const GROUP: usize = EXT4_BLOCKS_PER_GROUP * EXT4_BLOCK;
    const TABLES: usize = EXT4_DATA_AT;

    /// How many percent of the units that are left may come back a row too high or too low.
    const MOST_BESIDE: usize = 2;

    /// What an artifact shows of a picture.
    #[derive(Default)]
    struct Shown {
        /// For each unit of the picture whether it is there as that has it.
        own: Vec<bool>,
        /// Units that show what the picture has one row further up or down, and those that
        /// show something else. What a decoder puts where nothing was is no picture.
        beside: usize,
        foreign: usize,
    }

    /// A picture, as it was before anything happened to it.
    struct Photo {
        name: String,
        bytes: Vec<u8>,
        pixels: PixelImage,
        /// Where in the file its first unit begins, and where each of them ends.
        places: Vec<usize>,
        /// Units side by side, and the columns and rows of one.
        across: u32,
        unit: (u32, u32),
    }

    impl Photo {
        /// Picture `index` of an album, of the size and with the tables of one of
        /// two cameras.
        fn take(index: usize, seed: u64) -> Self {
            let sizes = [(1024, 768), (1280, 960), (1600, 1200), (2048, 1536)];
            let (width, height) = sizes[index % sizes.len()];
            let camera = if index % 3 == 2 {
                Camera::PHONE
            } else {
                Camera::COMPACT
            };
            let taken = format!("2008:07:{:02} 15:42:07", 1 + index % 28);
            let seed = (seed + index as u64).wrapping_mul(0x51ED_2A11_0000_0001);
            let bytes = camera.picture((width, height), &taken, seed);
            let pixels = decode_rgba(Format::Jpeg, &bytes).expect("a picture");

            let (src, scratch) = (&mut Cursor::new(&bytes), &mut Scratch::new());
            let (start, limit) = (ByteOffset::new(0), bytes.len() as u64);
            let header = JpegHeader::read(src, start, limit, scratch);
            let (header, data) = header
                .expect("memory has no bad sectors")
                .expect("a header");
            let inside = |at: u64| usize::try_from(at).expect("inside the picture");
            let begins = inside(data.byte_offset());
            let mut places = vec![begins];
            let rest = &bytes[begins..];
            let source = ScanSource {
                src: &mut Cursor::new(rest),
                header: &header,
                limit: rest.len() as u64,
                scratch,
            };
            let whole = source.follow(data, 0, |unit| {
                places.push(begins + inside(unit.next.byte_offset()));
                ControlFlow::Continue(())
            });
            let whole = whole.expect("memory has no bad sectors");
            assert!(whole.is_complete(), "a picture: {whole:?}");
            Self {
                name: format!("IMG_{:04}.JPG", 100 + index),
                bytes,
                pixels,
                places,
                across: header.mcus_per_row(),
                unit: header.mcu_size(),
            }
        }

        fn unit_count(&self) -> usize {
            self.places.len() - 1
        }

        /// Which units are still on `disk` when the pieces of the file lay at `parts`:
        /// those of which every sector is what it was. A unit can begin in the last byte of
        /// the one before.
        fn left(&self, disk: &[u8], parts: &[(usize, usize)]) -> Vec<bool> {
            let mut intact = Vec::new();
            let mut content = self.bytes.as_slice();
            for &(at, len) in parts {
                let (part, rest) = content.split_at(len);
                let pairs = part.chunks(SECTOR).zip(disk[at..][..len].chunks(SECTOR));
                intact.extend(pairs.map(|(was, is)| was == is));
                content = rest;
            }
            let units = self.places.windows(2);
            let sectors = units.map(|unit| (unit[0] - 1) / SECTOR..unit[1].div_ceil(SECTOR));
            let left = sectors.map(|sectors| intact[sectors].iter().all(|is| *is));
            left.collect()
        }

        /// What `artifact` shows of this picture. `None` when it is an image of another size,
        /// as the thumbnail of this one is, or too little of one to show anything.
        fn compare(&self, artifact: &Collected) -> Option<Shown> {
            /// How far off the levels are at the most that a thumbnail tells. Of 859
            /// photographs that real cameras took, one was off by more.
            const TOLD: i32 = 6;

            let picture = decode_rgba(artifact.finding.format, &artifact.bytes)?;
            let size = |picture: &PixelImage| (picture.width(), picture.height());
            if size(&picture) != size(&self.pixels) {
                return None;
            }
            let is_rebuilt = artifact.finding.confidence == Confidence::Rebuilt;
            let told = if is_rebuilt { TOLD } else { 0 };
            let count = u32::try_from(self.unit_count()).expect("a small picture");
            let mut shown = Shown::default();
            for index in 0..count {
                let is_own = self.is_shown(index, &picture, index, told);
                shown.own.push(is_own);
                if is_own || self.is_blank(&picture, index) {
                    continue;
                }
                let rows = [index.checked_sub(self.across), Some(index + self.across)];
                let mut rows = rows.into_iter().flatten().filter(|own| *own < count);
                if is_rebuilt && rows.any(|own| self.is_shown(own, &picture, index, told)) {
                    shown.beside += 1;
                } else {
                    shown.foreign += 1;
                }
            }
            Some(shown)
        }

        /// Whether unit `index` of `picture`, whose levels can be off by what is `told`, shows
        /// what unit `own` of this one does.
        fn is_shown(&self, own: u32, picture: &PixelImage, index: u32, told: i32) -> bool {
            /// By how much the levels are off by different amounts within one unit, because
            /// each of its three colours is rounded.
            const ROUNDED: i32 = 6;

            (0..4).all(|channel| {
                let value = |of: &PixelImage, at: usize| i32::from(of.rgba()[at + channel]);
                let pairs = || {
                    let pairs = self.inside(own).zip(self.inside(index));
                    pairs.map(|(own, at)| (value(&self.pixels, own), value(picture, at)))
                };
                // Nothing is brighter than white, so at both ends of the scale it does not show
                // how far a level is off.
                let shows = |value: i32| (1..255).contains(&value);
                let off = pairs().filter(|(was, is)| shows(*was) && shows(*is));
                let off = off.map(|(was, is)| is - was);
                let spread = off.clone().max().zip(off.min());
                let is_near = |(was, is): (i32, i32)| (is - was).abs() <= told + TOLERANCE;
                spread.is_none_or(|(most, least)| most - least <= ROUNDED) && pairs().all(is_near)
            })
        }

        /// Whether unit `index` of `picture` has one colour alone.
        fn is_blank(&self, picture: &PixelImage, index: u32) -> bool {
            let mut pixels = self.inside(index).map(|at| &picture.rgba()[at..at + 4]);
            let first = pixels.next().expect("a unit has pixels");
            pixels.all(|pixel| {
                let mut pairs = pixel.iter().zip(first);
                pairs.all(|(own, first)| i32::from(own.abs_diff(*first)) <= TOLERANCE)
            })
        }

        /// Where the pixels of unit `index` lie in a picture of this size. Those at its edge
        /// are left out, whose colours depend on the unit next to it.
        fn inside(&self, index: u32) -> impl Iterator<Item = usize> + Clone + use<> {
            const EDGE: u32 = 2;

            let ((columns, rows), width) = (self.unit, self.pixels.width());
            let (left, top) = (index % self.across * columns, index / self.across * rows);
            let inside = |edge, size| edge + EDGE..edge + size - EDGE;
            let places = inside(top, rows).flat_map(move |row| {
                let columns = inside(left, columns);
                columns.map(move |column| (row, column))
            });
            places.map(move |(row, column)| (row * width + column) as usize * 4)
        }
    }

    /// Runs `work` for each number below `count` at once.
    fn each<T: Send>(count: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
        std::thread::scope(|scope| {
            let work = &work;
            let running: Vec<_> = (0..count)
                .map(|index| scope.spawn(move || work(index)))
                .collect();
            running
                .into_iter()
                .map(|one| one.join().expect("no panic"))
                .collect()
        })
    }

    /// What compresses no further, as most of what fills a disk.
    fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut noise = Noise::new(seed);
        let byte = |_| u8::try_from(noise.below(256)).expect("below 256");
        (0..len).map(byte).collect()
    }

    /// How many pieces picture `index` of the album was written in.
    fn pieces(index: usize) -> usize {
        if index % 5 == 1 { 2 } else { 1 }
    }

    /// The file systems a disk has had.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum System {
        Ntfs,
        /// NTFS that Linux formatted.
        Mkntfs,
        Ext4,
        Fat32,
        ExFat,
        Btrfs,
        Apfs,
    }

    impl System {
        /// A volume that holds `files`, and on NTFS and btrfs `before` others that
        /// came to it first.
        fn holding(self, files: &[FilePlan], before: usize) -> Vec<u8> {
            match self {
                Self::Ntfs | Self::Mkntfs => {
                    let own = usize::try_from(NTFS_FIRST_FILE).expect("a small number");
                    let records = own + before + files.len();
                    let clusters = (records * NTFS_RECORD).div_ceil(CLUSTER) as u64;
                    let table = if self == Self::Ntfs {
                        NTFS_TABLE
                    } else {
                        MKNTFS_TABLE
                    };
                    let layout = NtfsLayout {
                        table: vec![((table / CLUSTER) as u64, clusters)],
                        ..NtfsLayout::default()
                    };
                    let mut volume = NtfsVolume::with_layout(VOLUME, layout);
                    for number in 0..before {
                        let record = NtfsRecord::live(&format!("note-{number}.txt"));
                        volume.add(record.attribute(0x80, b"a few words"));
                    }
                    for file in files {
                        let record = volume.store_content(NtfsRecord::live(&file.name), file);
                        volume.add(record);
                    }
                    volume.into_bytes()
                }
                Self::Ext4 => {
                    let mut volume = Ext4Volume::new(VOLUME);
                    let folder = volume.folder(EXT4_ROOT, "Pictures");
                    for file in files {
                        volume.add(folder, file);
                    }
                    volume.into_bytes()
                }
                Self::Btrfs => {
                    // Every format gives another identity. The trees lie behind what
                    // the next one blanks.
                    let identity = [u8::from(before > 0); 16];
                    let mut volume = BtrfsVolume::new(VOLUME).with_fsid(identity);
                    volume.remove_chunk(BTRFS_METADATA_AT);
                    volume.remove_chunk(BTRFS_DATA_AT);
                    volume.add_chunk(BTRFS_METADATA, FILES.start - 3 * MIB / 4, 3 * MIB / 4);
                    volume.add_chunk(BTRFS_DATA, FILES.start, VOLUME - FILES.start);
                    let mut held = Vec::new();
                    for number in 0..before {
                        held.push(volume.add_inline(&format!("note-{number}.txt"), b"a few words"));
                    }
                    held.extend(files.iter().map(|file| volume.add(file)));
                    let files: Vec<_> = held.iter().collect();
                    volume.write(BTRFS_FS_TREE, &files.chunks(8).collect::<Vec<_>>());
                    volume.commit();
                    volume.into_bytes()
                }
                Self::Apfs => {
                    let mut container = ApfsContainer::new(VOLUME);
                    let files: Vec<_> = files.iter().map(|file| container.add(file)).collect();
                    let files: Vec<_> = files.iter().collect();
                    container.write(APFS_VOLUME, &files.chunks(8).collect::<Vec<_>>());
                    container.commit();
                    container.into_bytes()
                }
                Self::Fat32 | Self::ExFat => panic!("a card is written by `card`"),
            }
        }

        /// The first life of a disk: a volume with `album` in it, and where each
        /// picture lies.
        fn first(self, album: &[Photo]) -> (Vec<u8>, Vec<FilePlan>) {
            match self {
                Self::Fat32 => return card(FatVolume::fat32(VOLUME, CLUSTER), album),
                Self::ExFat => return card(FatVolume::exfat(VOLUME, CLUSTER), album),
                _ => {}
            }
            let mut free = FILES.start;
            let mut take = |len: usize| {
                let len = len.next_multiple_of(CLUSTER);
                if free / GROUP != (free + len) / GROUP {
                    free = free.next_multiple_of(GROUP) + TABLES;
                }
                free += len;
                free - len
            };
            let mut plans = Vec::new();
            let mut others = Vec::new();
            for (index, photo) in album.iter().enumerate() {
                let piece = (photo.bytes.len() / pieces(index)).next_multiple_of(CLUSTER);
                let mut parts = Vec::new();
                for part in photo.bytes.chunks(piece) {
                    parts.push((take(part.len()), part.len()));
                    // Something else comes after every piece.
                    let len = (1 + 7 * index % 40) * CLUSTER;
                    let name = format!("other-{index}-{}.dat", parts.len());
                    let other = FilePlan::new(&name, take(len), len);
                    others.push(other.with_content(noise(len, others.len() as u64 + 1)));
                }
                plans.push(
                    FilePlan::fragmented(&photo.name, &parts).with_content(photo.bytes.clone()),
                );
            }
            others.extend(plans.iter().cloned());
            (self.holding(&others, 64), plans)
        }

        /// What a quick format writes, or blanks, where the volume that it makes has
        /// nothing: where each begins, and its length.
        fn blanked(self) -> Vec<(usize, usize)> {
            let at_both_ends = |len| vec![(0, len), (VOLUME - len, len)];
            match self {
                Self::Ntfs | Self::Mkntfs => vec![(0, 8 * 1024)],
                // What the tables do not use is blanked by the first mount.
                Self::Ext4 => (0..VOLUME)
                    .step_by(GROUP)
                    .map(|group| (group, TABLES))
                    .chain([(VOLUME - 64 * 1024, 64 * 1024)])
                    .collect(),
                Self::Btrfs => at_both_ends(2 * MIB),
                Self::Fat32 | Self::ExFat | Self::Apfs => Vec::new(),
            }
        }

        /// Makes `disk` one that was formatted with this system and then given
        /// `files`.
        fn format(self, disk: &mut [u8], files: &[FilePlan]) {
            let disk = &mut disk[PARTITION_AT..];
            let volume = self.holding(files, 0);
            for (old, new) in disk.chunks_mut(CLUSTER).zip(volume.chunks(CLUSTER)) {
                if new.iter().any(|byte| *byte != 0) {
                    old.copy_from_slice(new);
                }
            }
            let parts = files.iter().flat_map(|file| file.parts.iter().copied());
            for (at, len) in self.blanked().into_iter().chain(parts) {
                disk[at..at + len].copy_from_slice(&volume[at..at + len]);
            }
        }
    }

    /// The first life of a card: a FAT32 or exFAT `volume`, whose files take the
    /// first clusters that are free.
    fn card(mut volume: FatVolume, album: &[Photo]) -> (Vec<u8>, Vec<FilePlan>) {
        const ROOT: usize = FatVolume::ROOT;
        volume.write(ROOT, "FIRST.DAT", &noise(FILES.start, 1));
        let folder = volume.folder(ROOT, "DCIM", 2);
        let write = |(index, photo): (usize, &Photo)| {
            let piece = (photo.bytes.len() / pieces(index)).next_multiple_of(CLUSTER);
            // It goes into the holes that others leave.
            let holes: Vec<_> = (1..pieces(index))
                .map(|hole| {
                    let seed = (index * 8 + hole) as u64;
                    let gone = volume.write(ROOT, "GONE.DAT", &noise(piece, seed));
                    volume.write(ROOT, "KEPT.DAT", &noise(9 * CLUSTER, seed + 1));
                    gone
                })
                .collect();
            for hole in &holes {
                volume.delete(hole);
            }
            volume.write(folder, &photo.name, &photo.bytes).plan
        };
        let plans = album.iter().enumerate().map(write).collect();
        (volume.into_bytes(), plans)
    }

    /// What a disk got after its format: files that take `percent` of the volume, in
    /// pieces of `run` bytes that lie anywhere in it.
    fn later(percent: usize, run: usize, photos: &[Photo]) -> Vec<FilePlan> {
        let mut noisy = Noise::new((percent * run) as u64 + 1);
        let is_free = |at: &usize| (at % GROUP) >= TABLES;
        let mut slots: Vec<usize> = (FILES.start..FILES.end - run)
            .step_by(run)
            .filter(is_free)
            .collect();
        for index in (1..slots.len()).rev() {
            slots.swap(index, noisy.below(index + 1));
        }
        slots.truncate(percent * VOLUME / 100 / run);

        let mut photos = photos.iter();
        let mut files = Vec::new();
        while !slots.is_empty() {
            let index = files.len();
            let photo = (index % 4 == 0).then(|| photos.next()).flatten();
            let (name, content) = match (index % 4, photo) {
                (0, Some(photo)) => (format!("NEW_{index:04}.JPG"), photo.bytes.clone()),
                (1, _) => (
                    format!("new-{index}.txt"),
                    b"All work and no play. ".repeat(8 * run / 22),
                ),
                (2, _) => (format!("new-{index}.bin"), vec![0; 8 * run]),
                _ => (format!("new-{index}.zip"), noise(8 * run, index as u64 + 1)),
            };
            let taken = slots.len().saturating_sub(content.len().div_ceil(run));
            let slots = slots.split_off(taken);
            let parts: Vec<_> = slots
                .iter()
                .zip(content.chunks(run))
                .map(|(at, part)| (*at, part.len()))
                .collect();
            let len = parts.iter().map(|(_, len)| len).sum();
            files.push(FilePlan::fragmented(&name, &parts).with_content(content[..len].to_vec()));
        }
        files
    }

    /// Two lives of a disk, and what a scan of it has to give back.
    struct History {
        name: &'static str,
        first: System,
        second: System,
        /// Percent of the volume that was written since, and in pieces of how many
        /// bytes.
        written: (usize, usize),
        /// How many pictures come back whole, how many of those have their name and
        /// a date, and what percent of all the pixels left comes back.
        floors: [usize; 3],
    }

    /// What became of an album.
    #[derive(Debug, Default)]
    struct Outcome {
        /// Pictures of which every byte is left, and those that came back.
        whole_left: usize,
        whole: usize,
        named: usize,
        /// Units that are left, those that came back, those that did a row too high or too low,
        /// and those of a picture that are not its own.
        units_left: usize,
        units: usize,
        beside: usize,
        foreign: usize,
        /// Files of today that are said to be lost, and images with the name of a
        /// file that was somewhere else.
        accused: usize,
        misnamed: usize,
    }

    fn scan(disk: &[u8]) -> (Vec<Collected>, ScanReport) {
        let workers = NonZeroUsize::new(2).expect("not zero");
        // The answers decide what counts, and not a clock.
        let config = ScanConfig::builder()
            .workers(workers)
            .reassembly_budget(None)
            .build();
        let views = vec![Cursor::new(disk); workers.get()];
        let medium = Medium::new(views, disk.len() as u64).expect("a medium");
        let mut sink = Collector::new();
        let report = ScanSession::new(config.expect("a valid configuration"))
            .start(medium, &mut sink, &Discard)
            .expect("a scan");
        (sink.artifacts().to_vec(), report)
    }

    /// Lives `history` with `album`, and says what a scan gives back of it. `others`
    /// are pictures of the second life.
    fn live(history: &History, album: &[Photo], others: &[Photo]) -> Outcome {
        let (volume, plans) = history.first.first(album);
        let mut disk = vec![0; PARTITION_AT + VOLUME];
        let sector = |at: usize| u32::try_from(at / SECTOR).expect("a small disk");
        disk[..SECTOR].copy_from_slice(&mbr(&[(sector(PARTITION_AT), sector(VOLUME), 7)]));
        disk[PARTITION_AT..].copy_from_slice(&volume);
        let (percent, run) = history.written;
        let today = later(percent, run, others);
        history.second.format(&mut disk, &today);

        let (artifacts, report) = scan(&disk);
        // Only its volume knows where the pieces of a file lie, so one of today that has
        // some comes back with its name. It is not said to be lost.
        let is_in_pieces = |artifact: &&Collected| {
            let mut files = today.iter().filter(|file| file.parts.len() > 1);
            files.any(|file| artifact.bytes == file.content)
        };
        let recovered = artifacts
            .iter()
            .filter(|artifact| !is_in_pieces(artifact))
            .filter_map(|artifact| artifact.finding.name.as_deref());
        let lost = report.lost_files.iter().map(|file| &*file.name);
        let is_of_today = |name: &&str| today.iter().any(|file| file.name == *name);
        let start = |artifact: &Collected| {
            let at = artifact.finding.start().get();
            usize::try_from(at).expect("a small disk") - PARTITION_AT
        };
        let has = |plan: &FilePlan, at: usize| {
            let mut parts = plan.parts.iter();
            parts.any(|&(start, len)| (start..start + len).contains(&at))
        };
        let is_misnamed = |artifact: &&Collected| {
            let name = artifact.finding.name.as_deref();
            let mut files = plans.iter().chain(&today);
            name.is_some_and(|name| {
                !files.any(|file| file.name == name && has(file, start(artifact)))
            })
        };
        let mut outcome = Outcome {
            accused: recovered.chain(lost).filter(is_of_today).count(),
            misnamed: artifacts.iter().filter(is_misnamed).count(),
            ..Outcome::default()
        };
        for file in &today {
            let theirs = artifacts
                .iter()
                .filter(|artifact| has(file, start(artifact)));
            if let Some(photo) = others
                .iter()
                .find(|photo| photo.bytes.starts_with(&file.content))
            {
                for shown in theirs.filter_map(|artifact| photo.compare(artifact)) {
                    outcome.beside += shown.beside;
                    outcome.foreign += shown.foreign;
                }
            }
        }
        for (photo, plan) in album.iter().zip(&plans) {
            let parts = plan.parts.iter();
            let parts: Vec<_> = parts.map(|(at, len)| (PARTITION_AT + at, *len)).collect();
            let left = photo.left(&disk, &parts);
            let mut back = vec![false; left.len()];
            let mut whole = None;
            for artifact in &artifacts {
                // What begins in a file of today is its own, whatever was there before.
                let at = start(artifact);
                if !has(plan, at) || today.iter().any(|file| has(file, at)) {
                    continue;
                }
                let Some(shown) = photo.compare(artifact) else {
                    continue;
                };
                outcome.beside += shown.beside;
                outcome.foreign += shown.foreign;
                back.iter_mut()
                    .zip(shown.own)
                    .for_each(|(back, own)| *back |= own);
                if artifact.bytes == photo.bytes {
                    whole = Some(artifact);
                }
            }
            let count = |units: &[bool]| units.iter().filter(|unit| **unit).count();
            outcome.whole_left += usize::from(left.iter().all(|unit| *unit));
            outcome.units_left += count(&left);
            outcome.units += count(&back);
            if let Some(artifact) = whole {
                let finding = &artifact.finding;
                let times = &finding.timestamps;
                let is_dated = times.created.is_some() || times.modified.is_some();
                outcome.whole += 1;
                outcome.named +=
                    usize::from(finding.name.as_deref() == Some(photo.name.as_str()) && is_dated);
            }
        }
        outcome
    }

    /// Something that was written into the middle of each picture of an album.
    struct Written {
        name: &'static str,
        /// By how many bytes the pictures begin behind the clusters that it was written in.
        behind: usize,
        /// So many bytes of it, over what a picture has from the byte `from` on. It is given
        /// the file of a picture of something else.
        what: fn(from: usize, len: usize, other: &[u8]) -> Vec<u8>,
        /// Whether it goes on over the beginning of the next picture, and leaves nothing but
        /// the end of that.
        is_over_the_next: bool,
        /// What percent of the pixels left comes back, of the pictures whose beginning is.
        floor: usize,
    }

    /// Writes into the middle of every picture of `album`. Says how many percent of the
    /// pixels left a scan gives back, and how many units that are not the picture's own.
    fn written_into(written: &Written, album: &[Photo], others: &[Vec<u8>]) -> (usize, usize) {
        let mut random = Noise::new(0x51ED_0AB6);
        let mut disk = noise(MIB, 7);
        let mut starts = Vec::new();
        for photo in album {
            disk.resize(disk.len().next_multiple_of(CLUSTER) + written.behind, 0);
            starts.push(disk.len());
            disk.extend(&photo.bytes);
        }
        disk.extend(noise(MIB, 8));
        let data = |index: usize| (starts[index] + album[index].places[0]).div_ceil(CLUSTER);
        let end = |index: usize| (starts[index] + album[index].bytes.len()) / CLUSTER;
        let step = if written.is_over_the_next { 2 } else { 1 };
        for index in (0..album.len()).step_by(step) {
            // Not in the first clusters of its data, nor in the last.
            let (first, last) = (data(index) + 2, end(index) - 4);
            let most = 16 + random.below((last - first) * 2 / 3 - 16);
            let from = first + random.below(last - first - most);
            let to = if written.is_over_the_next {
                let next = data(index + 1);
                next + 1 + random.below((end(index + 1) - next) / 2)
            } else {
                from + most
            };
            let (at, len) = (from * CLUSTER, (to - from) * CLUSTER);
            let what = (written.what)(at - starts[index], len, &others[index]);
            disk[at..at + len].copy_from_slice(&what);
        }

        let (artifacts, _) = scan(&disk);
        let (mut units_left, mut units, mut foreign) = (0, 0, 0);
        for (photo, start) in album.iter().zip(&starts).step_by(step) {
            let left = photo.left(&disk, &[(*start, photo.bytes.len())]);
            let mut its = artifacts
                .iter()
                .filter(|artifact| artifact.finding.start().get() == *start as u64);
            let shown = its.find_map(|artifact| photo.compare(artifact));
            let shown = shown.unwrap_or_default();
            units_left += left.iter().filter(|is| **is).count();
            units += shown.own.iter().filter(|is| **is).count();
            // One hole leaves nothing with one on either side.
            foreign += shown.foreign + shown.beside;
        }
        (units * 100 / units_left, foreign)
    }

    /// The end of a picture is still its data when its middle is gone. The data of another
    /// one decodes there as well as its own did.
    #[test]
    fn what_is_left_of_pictures_that_something_was_written_into() {
        const PICTURES: usize = 24;

        let nothing = |_, len, _: &[u8]| vec![0; len];
        let anything = |from, len, _: &[u8]| noise(len, from as u64);
        // From its lower half, because one sky goes on like another.
        let a_picture = |from: usize, len: usize, other: &[u8]| {
            let data = other[other.len() / 2 + from % CLUSTER..].iter().cycle();
            data.take(len).copied().collect()
        };
        let written = |name, behind, what, is_over_the_next, floor| Written {
            name,
            behind,
            what,
            is_over_the_next,
            floor,
        };
        let all = [
            written("nothing", 0, nothing, false, 98),
            written("noise", 0, anything, false, 98),
            written("another picture", 0, a_picture, false, 98),
            written("the same on other clusters", 3584, a_picture, false, 98),
            written("noise, up into the next", 0, anything, true, 98),
            written("a picture, up into the next", 0, a_picture, true, 98),
        ];
        let album = each(PICTURES, |index| Photo::take(index, 101));
        let others = each(PICTURES, |index| {
            Camera::COMPACT.picture(
                (2048, 1536),
                "2008:07:12 15:30:00",
                0x0E_0001 + index as u64,
            )
        });
        let outcomes = each(all.len(), |index| {
            written_into(&all[index], &album, &others)
        });
        for (written, (back, foreign)) in all.iter().zip(&outcomes) {
            println!("{:<28} {back:>4}% back, {foreign} foreign", written.name);
        }
        for (written, (back, foreign)) in all.iter().zip(outcomes) {
            assert_eq!(foreign, 0, "{}", written.name);
            assert!(back >= written.floor, "{}: {back}%", written.name);
        }
    }

    /// What disks have gone through.
    fn histories() -> [History; 18] {
        use System::{Apfs, Btrfs, ExFat, Ext4, Fat32, Mkntfs, Ntfs};
        let history = |name, first, second, written, floors| History {
            name,
            first,
            second,
            written,
            floors,
        };
        // A format as ext4 takes the names from an ext4 volume that was there, and one
        // picture from the card. Of another there a level horizon passes for the end of its
        // first piece, for it begins right where a block does.
        [
            history("NTFS, then NTFS", Ntfs, Ntfs, (0, MIB), [16, 16, 100]),
            history("NTFS, then ext4", Ntfs, Ext4, (0, MIB), [16, 16, 100]),
            history("NTFS, then btrfs", Ntfs, Btrfs, (0, MIB), [16, 16, 100]),
            history("mkntfs, then ext4", Mkntfs, Ext4, (0, MIB), [16, 16, 100]),
            history("ext4, then NTFS", Ext4, Ntfs, (0, MIB), [16, 16, 100]),
            history("ext4, then ext4", Ext4, Ext4, (0, MIB), [16, 0, 100]),
            history("btrfs, then ext4", Btrfs, Ext4, (0, MIB), [16, 16, 100]),
            history("btrfs, then btrfs", Btrfs, Btrfs, (0, MIB), [16, 16, 100]),
            history("APFS, then NTFS", Apfs, Ntfs, (0, MIB), [16, 16, 100]),
            history("FAT32, then NTFS", Fat32, Ntfs, (0, MIB), [16, 16, 100]),
            history("exFAT, then ext4", ExFat, Ext4, (0, MIB), [14, 14, 95]),
            history("NTFS twice, 25% written", Ntfs, Ntfs, (25, MIB), [8, 8, 99]),
            history("ext4, NTFS, 50% written", Ext4, Ntfs, (50, MIB), [3, 3, 90]),
            // Years of small files leave holes in many of the pictures. On FAT32 and exFAT
            // these lay on other clusters than the files of today do.
            history(
                "NTFS twice, 10% in 64 KiB",
                Ntfs,
                Ntfs,
                (10, MIB / 16),
                [11, 11, 94],
            ),
            history(
                "NTFS twice, 25% in 64 KiB",
                Ntfs,
                Ntfs,
                (25, MIB / 16),
                [3, 3, 59],
            ),
            history(
                "ext4, NTFS, 25% in 256 KiB",
                Ext4,
                Ntfs,
                (25, MIB / 4),
                [5, 5, 78],
            ),
            history(
                "FAT32, NTFS, 5% in 64 KiB",
                Fat32,
                Ntfs,
                (5, MIB / 16),
                [11, 0, 92],
            ),
            history(
                "exFAT, ext4, 10% in 64 KiB",
                ExFat,
                Ext4,
                (10, MIB / 16),
                [9, 9, 91],
            ),
        ]
    }

    #[test]
    fn what_is_left_of_an_album_after_a_format() {
        let histories = histories();
        let mut album = each(20, |index| Photo::take(index, 1));
        let others = album.split_off(16);
        let outcomes = each(histories.len(), |index| {
            live(&histories[index], &album, &others)
        });

        println!(
            "{:<28} {:>5} {:>5} {:>5} {:>7} {:>7} {:>7} {:>7} {:>7} {:>8}",
            "history",
            "whole",
            "back",
            "named",
            "% left",
            "% back",
            "beside",
            "foreign",
            "accused",
            "misnamed"
        );
        for (history, outcome) in histories.iter().zip(&outcomes) {
            let units: usize = album.iter().map(Photo::unit_count).sum();
            let percent = |part: usize, of: usize| part * 100 / of.max(1);
            println!(
                "{:<28} {:>5} {:>5} {:>5} {:>7} {:>7} {:>7} {:>7} {:>7} {:>8}",
                history.name,
                outcome.whole_left,
                outcome.whole,
                outcome.named,
                percent(outcome.units_left, units),
                percent(outcome.units, outcome.units_left),
                outcome.beside,
                outcome.foreign,
                outcome.accused,
                outcome.misnamed,
            );
        }
        for (history, outcome) in histories.iter().zip(&outcomes) {
            assert_eq!(outcome.foreign, 0, "{}: {outcome:?}", history.name);
            let is_beside = outcome.beside * 100 > outcome.units_left * MOST_BESIDE;
            assert!(!is_beside, "{}: {outcome:?}", history.name);
            assert_eq!(outcome.accused, 0, "{}: {outcome:?}", history.name);
            assert_eq!(outcome.misnamed, 0, "{}: {outcome:?}", history.name);
            let back = [
                outcome.whole,
                outcome.named,
                outcome.units * 100 / outcome.units_left.max(1),
            ];
            let is_enough = back
                .iter()
                .zip(history.floors)
                .all(|(back, floor)| *back >= floor);
            assert!(
                is_enough,
                "{}: {back:?} of {:?}",
                history.name, history.floors
            );
        }
    }
}
