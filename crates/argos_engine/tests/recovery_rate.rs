//! How much comes back, and what finding it costs.
//!
//! Nothing may be reported that was not planted. That much is absolute: a
//! search that recovers more by sometimes joining bytes that never were one
//! file is worse than one that recovers less, because nobody can tell its
//! results apart. The rates are measured, printed under `--nocapture`, and held
//! to floors, so that a search that gets worse fails here.

use std::io::{Read, Seek};
use std::time::{Duration, Instant};

use argos_engine::carve::blocks::BLOCK_BYTES as BLOCK;
use argos_engine::carve::reassemble::{self, Assembled, Attempt, Broken, Cost, Free, Limits};
use argos_engine::carve::{Scratch, Verdict, jpeg};
use argos_engine::finding::{ByteOffset, ByteRange, Spans};
use argos_engine::fixture::images::{
    Fragmented, fragmented, photo_jpeg, photo_jpeg_rgb, photo_jpeg_with_restarts,
};

const MEMORY: &str = "memory has no bad sectors";

/// Where the photograph that begins at `header` stops making sense.
fn break_of(src: &mut (impl Read + Seek), header: ByteOffset, end: u64) -> Broken {
    match jpeg::validate(src, header, end, &mut Scratch::new()) {
        Ok(Verdict::Broken(broken)) => broken,
        verdict => panic!("no photograph in pieces: {verdict:?}"),
    }
}

fn across_a_gap(
    src: &mut (impl Read + Seek),
    broken: Broken,
    candidates: &[ByteOffset],
    end: u64,
) -> Attempt {
    let free = Free {
        candidates,
        spoken_for: &Spans::default(),
    };
    let (limits, scratch) = (Limits::default(), &mut Scratch::new());
    reassemble::bifragment(src, broken, free, end, limits, scratch, &|| false).expect(MEMORY)
}

fn walk(src: &mut (impl Read + Seek), broken: Broken, free: Free<'_>, end: u64) -> Attempt {
    let (limits, scratch) = (Limits::default(), &mut Scratch::new());
    reassemble::parallel_unique_path(src, broken, free, end, limits, scratch, &|| false)
        .expect(MEMORY)
}

/// One way a file ends up in pieces.
struct Pattern {
    name: &'static str,
    /// MCUs between the encoder's restart markers, zero for none.
    restarts: u16,
    /// Percent of the samples that have to come back.
    floor: usize,
    split: fn(&[u8], usize) -> Fragmented,
}

/// Photographs tried for each pattern.
const SAMPLES: usize = 8;

/// Free blocks behind the last fragment, which a search looking for one that
/// lies before the header walks through first.
const TRAILING: usize = 64;

fn seed_of(sample: usize) -> u64 {
    0x51ED_2A11_0000_0001_u64.wrapping_mul(sample as u64 + 1)
}

/// One of the photographs: of the size a camera takes, because decoding a path
/// and judging its joins cost by the size of the frame, and in either colour
/// model.
fn photograph(sample: usize, restarts: u16) -> Vec<u8> {
    let (seed, colour) = (seed_of(sample), !sample.is_multiple_of(2));
    let (width, height) = if colour { (1600, 1200) } else { (2048, 1536) };
    match (restarts, colour) {
        (0, false) => photo_jpeg(width, height, seed),
        (0, true) => photo_jpeg_rgb(width, height, seed),
        _ => photo_jpeg_with_restarts(width, height, seed, restarts),
    }
}

/// Blocks of each piece but the last, and of the last.
fn piece_blocks(image: &[u8], pieces: usize) -> (usize, usize) {
    let piece = image.len() / pieces / BLOCK;
    (piece, image.len().div_ceil(BLOCK) - piece * (pieces - 1))
}

/// The pieces in the order of the file, `gaps` blocks apart.
fn forwards(image: &[u8], gaps: &[usize]) -> Fragmented {
    let (piece, last) = piece_blocks(image, gaps.len() + 1);
    let mut starts = vec![4 * BLOCK];
    let mut block = 4;
    for gap in gaps {
        assert!(*gap > 0, "pieces that meet are one piece");
        block += piece + gap;
        starts.push(block * BLOCK);
    }
    fragmented((block + last + TRAILING) * BLOCK, image, &starts, BLOCK)
}

/// The second of two pieces before the first, `gap` blocks apart.
fn backwards(image: &[u8], gap: usize) -> Fragmented {
    let (piece, last) = piece_blocks(image, 2);
    let first = 8 + last + gap;
    let length = (first + piece + TRAILING) * BLOCK;
    fragmented(length, image, &[first * BLOCK, 8 * BLOCK], BLOCK)
}

/// Another photograph of the same camera between the two pieces.
///
/// They share their Huffman tables, so the wrong joint decodes, and only the
/// picture tells them apart.
fn around_another(image: &[u8], sample: usize) -> Fragmented {
    let other = photo_jpeg(2048, 1536, !seed_of(sample));
    let mut layout = forwards(image, &[other.len().div_ceil(BLOCK) + 8]);
    let at = (4 + piece_blocks(image, 2).0 + 4) * BLOCK;
    layout.disk[at..at + other.len()].copy_from_slice(&other);
    assert_eq!(layout.planted_bytes(), image, "the other fits in the gap");
    layout
}

/// Puts `layout` together as the engine does: the search for one missing piece
/// first, and the walk for what that cannot complete.
fn reassembled(layout: &Fragmented) -> (Option<Vec<u8>>, Cost) {
    let (src, end) = (&mut layout.source(), layout.disk.len() as u64);
    let broken = break_of(src, layout.extents[0].start, end);
    let candidates = &layout.candidates(0, BLOCK);
    let mut attempt = across_a_gap(src, broken, candidates, end);
    if attempt.reassembly.is_none() {
        let spent = attempt.cost;
        let free = Free {
            candidates,
            spoken_for: &Spans::default(),
        };
        attempt = walk(src, broken, free, end);
        attempt.cost.merge(spent);
    }
    let bytes = attempt.reassembly.map(|found| {
        let mut bytes = Vec::new();
        Assembled::new(src, &found.extents)
            .read_to_end(&mut bytes)
            .expect(MEMORY);
        bytes
    });
    (bytes, attempt.cost)
}

/// Tries every sample of `pattern`: how many came back, how many answers were
/// wrong, and what it all cost.
fn measure(pattern: &Pattern) -> (usize, usize, Cost) {
    let attempt = |sample: usize| {
        let image = photograph(sample, pattern.restarts);
        let (found, cost) = reassembled(&(pattern.split)(&image, sample));
        (found.map(|bytes| bytes == image), cost)
    };
    let attempts: Vec<_> = std::thread::scope(|scope| {
        let attempt = &attempt;
        let running: Vec<_> = (0..SAMPLES)
            .map(|sample| scope.spawn(move || attempt(sample)))
            .collect();
        running
            .into_iter()
            .map(|sample| sample.join().expect("no panic"))
            .collect()
    });
    let (mut recovered, mut fabricated, mut cost) = (0, 0, Cost::default());
    for (right, spent) in attempts {
        recovered += usize::from(right == Some(true));
        fabricated += usize::from(right == Some(false));
        cost.merge(spent);
    }
    (recovered, fabricated, cost)
}

#[test]
fn recovery_rates_per_fragmentation_pattern() {
    let pattern = |name, floor, split| Pattern {
        name,
        restarts: 0,
        floor,
        split,
    };
    // In three pieces or four, one photograph of the eight is lost where the
    // walk settles on a wrong piece deeper than it reconsiders.
    let patterns = [
        pattern("2 fragments, small gap", 100, |image, sample| {
            forwards(image, &[1 + sample])
        }),
        pattern("2 fragments, large gap", 100, |image, sample| {
            forwards(image, &[50 + sample * 4])
        }),
        pattern("3 fragments", 87, |image, sample| {
            forwards(image, &[12 + sample, 20 + sample])
        }),
        pattern("4 fragments", 87, |image, sample| {
            forwards(image, &[9 + sample, 21, 27])
        }),
        pattern("2 fragments, stored backwards", 100, |image, sample| {
            backwards(image, 45 + sample)
        }),
        // A wrong piece is refused at the next marker.
        Pattern {
            restarts: 4,
            ..pattern("4 fragments, restart markers", 100, |image, sample| {
                forwards(image, &[9 + sample, 21, 27])
            })
        },
        pattern("2 fragments, competing photo", 100, around_another),
    ];

    println!(
        "{:<30} {:>5} {:>6} {:>10} {:>9} {:>7} {:>8} {:>6} {:>9} {:>7} {:>8}",
        "pattern",
        "back",
        "wrong",
        "hypotheses",
        "probe MiB",
        "paths",
        "path MiB",
        "whole",
        "whole MiB",
        "frames",
        "Mpixels"
    );
    for pattern in patterns {
        let (recovered, fabricated, cost) = measure(&pattern);
        let percent = recovered * 100 / SAMPLES;
        println!(
            "{:<30} {percent:>4}% {fabricated:>6} {:>10} {:>9} {:>7} {:>8} {:>6} {:>9} {:>7} {:>8}",
            pattern.name,
            cost.hypotheses,
            cost.probe_bytes >> 20,
            cost.path_decodes,
            cost.path_bytes >> 20,
            cost.exact_decodes,
            cost.exact_bytes >> 20,
            cost.pixel_decodes,
            cost.pixels / 1_000_000,
        );
        assert_eq!(
            fabricated, 0,
            "{}: bytes that never were one file",
            pattern.name
        );
        assert!(
            percent >= pattern.floor,
            "{}: {percent}% instead of {}%",
            pattern.name,
            pattern.floor
        );
    }
}

/// A disk hands the walk one extent for each file already recovered, over a
/// million on a terabyte, and the walk asks about them for every block it
/// considers.
#[test]
fn what_was_recovered_elsewhere_neither_changes_the_search_nor_slows_it() {
    let image = photo_jpeg(320, 240, 0x1234_5678_9ABC_DEF0);
    let layout = fragmented(2048 * BLOCK, &image, &[4 * BLOCK, 20 * BLOCK], BLOCK);
    let (candidates, end) = (layout.candidates(0, BLOCK), layout.disk.len() as u64);
    let elsewhere = |files: u64| -> Spans {
        (0..files)
            .map(|index| ByteRange::new(ByteOffset::new(end + index * 8192), 4096))
            .collect()
    };

    // The fastest of three, because a busy machine slows some of them.
    let search = |claimed: &Spans| {
        let runs = [(); 3].map(|()| {
            let src = &mut layout.source();
            let broken = break_of(src, layout.extents[0].start, end);
            let free = Free {
                candidates: &candidates,
                spoken_for: claimed,
            };
            let began = Instant::now();
            let attempt = walk(src, broken, free, end);
            let took = began.elapsed();
            let found = attempt.reassembly.expect("the photograph");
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

/// Distances a disk has and the layouts above have not, on media whose bytes
/// are made as they are read.
mod far_apart {
    use std::ops::Range;

    use argos_engine::carve::Scratch;
    use argos_engine::carve::reassemble::{Free, Limits, parallel_unique_path};
    use argos_engine::finding::{ByteOffset, Spans};
    use argos_engine::fixture::images::{Planted, SparseDisk, photo_jpeg, planted};

    use super::{BLOCK, MEMORY, across_a_gap, break_of, walk};

    const MIB: u64 = 1024 * 1024;

    fn image() -> Vec<u8> {
        photo_jpeg(320, 240, 0x1234_5678_9ABC_DEF0)
    }

    /// Every block of a stretch, whatever it holds.
    fn blocks(of: Range<u64>) -> Vec<ByteOffset> {
        of.step_by(BLOCK).map(ByteOffset::new).collect()
    }

    #[test]
    fn a_fragment_megabytes_from_its_header_is_found_on_either_side() {
        for starts in [[8 * MIB, 32 * MIB], [40 * MIB, 8 * MIB]] {
            let layout = planted(64 * MIB, &image(), &starts, BLOCK as u64);
            let (src, end) = (&mut layout.source(), layout.disk.len());
            let broken = break_of(src, ByteOffset::new(starts[0]), end);

            let found = across_a_gap(src, broken, &blocks(0..end), end).reassembly;

            assert_eq!(found.expect("the photograph").extents, layout.extents);
            assert_eq!(layout.planted_bytes(), image());
        }
    }

    /// An allocator writes on from where it stopped, so the walk tries the
    /// blocks nearest a header first, wherever on the medium that is.
    #[test]
    fn the_walk_reaches_a_continuation_behind_more_blocks_than_it_may_try() {
        let (header, rest) = (40 * MIB, 42 * MIB);
        let layout = planted(64 * MIB, &image(), &[header, rest], BLOCK as u64);
        let (src, end) = (&mut layout.source(), layout.disk.len());
        let broken = break_of(src, ByteOffset::new(header), end);
        let mut candidates = blocks(0..header - MIB);
        candidates.push(ByteOffset::new(rest));
        let free = Free {
            candidates: &candidates,
            spoken_for: &Spans::default(),
        };
        let limits = Limits {
            max_hypotheses: 1_000,
            ..Limits::default()
        };

        let scratch = &mut Scratch::new();
        let attempt = parallel_unique_path(src, broken, free, end, limits, scratch, &|| false);

        let found = attempt.expect(MEMORY).reassembly.expect("the photograph");
        assert_eq!(found.extents, layout.extents);
    }

    #[test]
    fn a_header_whose_continuation_is_not_on_the_medium_reassembles_to_nothing() {
        let (image, header) = (image(), 8 * MIB);
        let layout = Planted {
            disk: SparseDisk::noisy(64 * MIB, 0x5DEE_CE66_D000_0001)
                .with(header, &image[..image.len() / 2]),
            extents: Vec::new(),
            image,
        };
        let (src, end) = (&mut layout.source(), layout.disk.len());
        let broken = break_of(src, ByteOffset::new(header), end);
        let candidates = &blocks(header + 4 * MIB..header + 20 * MIB);
        let free = Free {
            candidates,
            spoken_for: &Spans::default(),
        };

        assert_eq!(across_a_gap(src, broken, candidates, end).reassembly, None);
        assert_eq!(walk(src, broken, free, end).reassembly, None);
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
