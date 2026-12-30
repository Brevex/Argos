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
        0 => Camera::COMPACT.picture(1600, 1200, TAKEN, seed),
        1 => without_exif(&Camera::PHONE.picture(1600, 1200, TAKEN, seed)),
        2 => Camera::PHONE.picture(2048, 1536, TAKEN, seed),
        _ => photo_jpeg(2048, 1536, seed),
    }
}

/// The same from a camera that writes restart markers.
fn marked(sample: usize) -> Vec<u8> {
    let seed = seed(sample);
    match sample % 4 {
        0 | 1 => Camera::MARKED.picture(1600, 1200, TAKEN, seed),
        _ => without_exif(&Camera::MARKED.picture(2048, 1536, TAKEN, seed)),
    }
}

/// Each scene twice, from a hand that moved a little in between.
fn twice(sample: usize) -> Vec<u8> {
    let (seed, moved) = (seed(sample / 2), [(0, 0), (6, 4)][sample % 2]);
    let camera = [Camera::COMPACT, Camera::PHONE][sample / 2 % 2];
    camera.picture_moved(1600, 1200, TAKEN, seed, moved)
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
    let mut disk = SparseDisk::noisy(at + 64 * BLOCK as u64, 0x5DEE_CE66_D000_0001);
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
    let medium = Medium::new(views, disk.len()).expect("a medium");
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
    use argos_engine::fixture::images::{Planted, photo_png, planted};

    use super::{BLOCK, ByteOffset, ByteRange, Duration, Instant, MEMORY, Spans, SparseDisk};

    const MIB: u64 = 1024 * 1024;

    fn image() -> Vec<u8> {
        photo_png(300, 200, 0x1234_5678_9ABC_DEF0, 8 << 10)
    }

    fn follow(layout: &Planted, claimed: &Spans, limits: SearchLimits) -> Attempt {
        let (src, end) = (&mut layout.source(), layout.disk.len());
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
            let layout = planted(64 * MIB, &image(), &starts, BLOCK as u64);
            let found = follow(&layout, &Spans::default(), SearchLimits::default());
            let found = found.reassembly.expect("the image");
            assert_eq!(found.extents, layout.extents);
            assert_eq!(layout.planted_bytes(), image());
        }
    }

    /// An allocator writes on from where it stopped, so the places nearest the
    /// break are looked at first, wherever on the medium that is.
    #[test]
    fn the_places_nearest_the_break_come_first() {
        let starts = [40 * MIB, 42 * MIB];
        let layout = planted(64 * MIB, &image(), &starts, BLOCK as u64);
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
        let layout = Planted {
            disk: SparseDisk::noisy(64 * MIB, 0x5DEE_CE66_D000_0001).with(header, held),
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
        let layout = planted(8 * MIB, &image(), &starts, BLOCK as u64);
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
