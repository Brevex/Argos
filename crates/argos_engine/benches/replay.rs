//! The reassembly search timed at the size a real disk gives it.
//!
//! `benches/engine.rs` times it on a small image in a small region. On a real
//! disk the time goes to frames of 4128x3096 among other photographs, which
//! cost a hundred times what the same search costs in noise.
//!
//! So this fills a region of [`REGION_BYTES`] with whole photographs, cuts one
//! of them at a block and leaves out its rest. The search tries all it may and
//! finds nothing, which is what it does most of the time.
//!
//! # The photographs
//!
//! They are somebody's, so none is in this repository. `ARGOS_REPLAY_CORPUS`
//! names a folder of whole `.jpg` files that a scan wrote. Without it, this
//! says what it needs and ends.
//!
//! # The numbers
//!
//! `ARGOS_REPLAY_CEILING` sets how many hypotheses are tried, [`BENCH_CEILING`]
//! by default. The engine tries up to [`reassemble::MAX_HYPOTHESES`], which
//! took 4,112 s for one image. Read `linearity` first: it says whether what is
//! measured here also holds there.

use std::io::Cursor;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use argos_engine::carve::reassemble::{self, Broken, Cost, Limits};
use argos_engine::carve::{self, Scratch, Verdict, blocks};
use argos_engine::finding::{ByteOffset, Format, Spans};

/// Fragment grid the search steps on, and the medium's allocation unit.
const BLOCK: usize = blocks::BLOCK_BYTES;

/// [`BLOCK`] as the search's own offsets count it.
const BLOCK_BYTES: u64 = blocks::BLOCK_BYTES as u64;

/// Bytes one region holds, as the reassembly stage sets it.
const REGION_BYTES: usize = 256 * 1024 * 1024;

/// Hypotheses each case is timed over, a hundredth of what the engine tries, so
/// that a run takes minutes. `linearity` says whether that is allowed.
const BENCH_CEILING: u64 = 2_048;

/// What one stratum of the queue costs.
struct Timing {
    stratum: String,
    /// Frame the candidate declares, as the manifest records it.
    declared: Option<(u32, u32)>,
    /// MCUs the candidate's prefix accounted for — the queue's sort key.
    decoded: u32,
    /// What the search spent, by the kind of work it spent it on.
    cost: Cost,
    elapsed: Duration,
    /// Whether the search assembled anything, which the field case does not.
    assembled: bool,
}

impl Timing {
    fn per_hypothesis(&self) -> f64 {
        if self.cost.hypotheses == 0 {
            return 0.0;
        }
        self.elapsed.as_secs_f64() / real(self.cost.hypotheses)
    }

    /// What one item would cost at the engine's own limit, if each hypothesis
    /// costs the same.
    fn at_shipped_ceiling(&self) -> f64 {
        self.per_hypothesis() * real(reassemble::MAX_HYPOTHESES)
    }
}

fn main() {
    let Some(dir) = std::env::var_os("ARGOS_REPLAY_CORPUS").map(PathBuf::from) else {
        println!(
            "ARGOS_REPLAY_CORPUS is not set.\n\
             Point it at a directory of whole .jpg files a scan recovered from the medium \
             under audit; the harness fills a {REGION_BYTES}-byte region with them and cuts \
             one, which is the shape the field queue's expensive items have."
        );
        return;
    };

    let mut photos = load_photos(&dir);
    if photos.is_empty() {
        println!("{} holds no readable .jpg", dir.display());
        return;
    }
    // Largest first: the tail item is the one the queue sorts to the front.
    photos.sort_by_key(|photo| std::cmp::Reverse(photo.len()));
    println!(
        "corpus  {} photographs from {}, largest {} bytes",
        photos.len(),
        dir.display(),
        photos[0].len()
    );

    let ceiling: u64 = std::env::var("ARGOS_REPLAY_CEILING")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(BENCH_CEILING);
    println!(
        "ceiling {ceiling} hypotheses (shipped: {})\n",
        reassemble::MAX_HYPOTHESES
    );

    let region = region_of(&photos);
    let blocks = blocks_of(&region);
    println!(
        "region  {} bytes of whole photographs, {} blocks the walk may continue into\n",
        region.len(),
        blocks.len()
    );

    let mut timings = Vec::new();
    for (stratum, index) in [
        ("tail (largest frame)", 0),
        ("median (smallest frame)", photos.len() - 1),
    ] {
        if let Some(timing) = time_stratum(stratum, &photos, index, &region, ceiling) {
            timings.push(timing);
        }
        if let Some(timing) = time_walk(stratum, &photos, index, &region, &blocks, ceiling) {
            timings.push(timing);
        }
    }

    println!(
        "{:<38} {:>11} {:>8} {:>12} {:>13} {:>11}",
        "stratum", "declared", "decoded", "hypotheses", "wall", "per hyp"
    );
    for timing in &timings {
        let declared = timing
            .declared
            .map_or_else(|| "-".to_owned(), |(w, h)| format!("{w}x{h}"));
        println!(
            "{:<38} {declared:>11} {:>8} {:>12} {:>12.3}s {:>9.1}us{}",
            timing.stratum,
            timing.decoded,
            timing.cost.hypotheses,
            timing.elapsed.as_secs_f64(),
            timing.per_hypothesis() * 1e6,
            if timing.assembled {
                "  (assembled)"
            } else {
                ""
            }
        );
    }

    println!(
        "\nprojected at the shipped ceiling of {} hypotheses:",
        reassemble::MAX_HYPOTHESES
    );
    for timing in &timings {
        println!(
            "  {:<38} {:>10.1}s per item",
            timing.stratum,
            timing.at_shipped_ceiling()
        );
    }

    breakdown(&timings);
    linearity(&photos, &region, ceiling);
    scaling(&photos, &region, ceiling);
}

/// What the time went to, by kind of work.
///
/// A hypothesis costs the bytes it appends. Three other things cost the whole
/// image: to decode a path from its start, to decode a complete assembly again,
/// and to render a frame for the check of its seams. In a small image nobody
/// sees the difference.
fn breakdown(timings: &[Timing]) {
    println!(
        "\n{:<38} {:>10} {:>7} {:>10} {:>7} {:>11} {:>7} {:>9}",
        "stratum", "probe MiB", "paths", "path MiB", "exact", "exact MiB", "frames", "Mpixels"
    );
    for timing in timings {
        let cost = timing.cost;
        println!(
            "{:<38} {:>10} {:>7} {:>10} {:>7} {:>11} {:>7} {:>9}",
            timing.stratum,
            cost.probe_bytes / (1024 * 1024),
            cost.path_decodes,
            cost.path_bytes / (1024 * 1024),
            cost.exact_decodes,
            cost.exact_bytes / (1024 * 1024),
            cost.pixel_decodes,
            cost.pixels / 1_000_000,
        );
    }
}

/// Throughput with more workers over one shared region.
///
/// Nothing is locked, because each has its own view and its own buffers. What
/// they share is the memory they read from, and that is what this measures.
fn scaling(photos: &[Vec<u8>], region: &[u8], ceiling: u64) {
    let Some((disk, broken)) = planted(photos, 0, region) else {
        return;
    };
    let medium_len = disk.len() as u64;
    println!("\nworkers   items    wall    items/s   speedup");
    let mut baseline = 0.0_f64;
    for workers in [1_usize, 2, 6, 12] {
        let items = f64::from(u32::try_from(workers).unwrap_or(u32::MAX));
        let started = Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let disk = disk.as_slice();
                scope.spawn(move || {
                    let mut scratch = Scratch::new();
                    let mut src = Cursor::new(disk);
                    reassemble::bifragment(
                        &mut src,
                        broken,
                        medium_len,
                        limits(ceiling),
                        &mut scratch,
                    )
                    .expect("the region is memory")
                });
            }
        });
        let elapsed = started.elapsed().as_secs_f64();
        let rate = items / elapsed;
        if workers == 1 {
            baseline = rate;
        }
        println!(
            "{workers:>7} {items:>7.0} {elapsed:>7.3}s {rate:>10.3} {:>8.2}x",
            rate / baseline
        );
    }
}

/// Whether each hypothesis costs the same, from two limits, one twice the
/// other. When the time doubles as well, the figures above also hold for the
/// engine's own limit.
fn linearity(photos: &[Vec<u8>], region: &[u8], ceiling: u64) {
    let Some(low) = time_stratum("linearity/1x", photos, 0, region, ceiling) else {
        return;
    };
    let Some(high) = time_stratum("linearity/2x", photos, 0, region, ceiling * 2) else {
        return;
    };
    let hyp_ratio = real(high.cost.hypotheses) / real(low.cost.hypotheses.max(1));
    let time_ratio = high.elapsed.as_secs_f64() / low.elapsed.as_secs_f64().max(f64::MIN_POSITIVE);
    println!(
        "\nlinearity  {}x the hypotheses cost {:.3}x the time  ({:.1}us vs {:.1}us per hypothesis)",
        hyp_ratio,
        time_ratio,
        low.per_hypothesis() * 1e6,
        high.per_hypothesis() * 1e6
    );
}

/// Times one search over `region` with `photos[index]` cut and its rest absent.
fn time_stratum(
    stratum: &'static str,
    photos: &[Vec<u8>],
    index: usize,
    region: &[u8],
    ceiling: u64,
) -> Option<Timing> {
    planted(photos, index, region).map(|(disk, broken)| {
        let medium_len = disk.len() as u64;
        let mut scratch = Scratch::new();
        let mut src = Cursor::new(disk.as_slice());
        let started = Instant::now();
        let attempt =
            reassemble::bifragment(&mut src, broken, medium_len, limits(ceiling), &mut scratch)
                .expect("the region is memory");
        let elapsed = started.elapsed();
        Timing {
            stratum: format!("{stratum} / gap search"),
            declared: broken.declared,
            decoded: broken.decoded,
            cost: attempt.cost,
            elapsed,
            assembled: attempt.reassembly.is_some(),
        }
    })
}

/// Times the graph walk for the same image. The stage searches every header in
/// both ways.
fn time_walk(
    stratum: &'static str,
    photos: &[Vec<u8>],
    index: usize,
    region: &[u8],
    blocks: &[ByteOffset],
    ceiling: u64,
) -> Option<Timing> {
    planted(photos, index, region).map(|(disk, broken)| {
        let medium_len = disk.len() as u64;
        let mut scratch = Scratch::new();
        let mut src = Cursor::new(disk.as_slice());
        let started = Instant::now();
        let walk = reassemble::parallel_unique_path(
            &mut src,
            broken,
            blocks,
            &Spans::default(),
            medium_len,
            limits(ceiling),
            &mut scratch,
        )
        .expect("the region is memory");
        let elapsed = started.elapsed();
        Timing {
            stratum: format!("{stratum} / graph walk"),
            declared: broken.declared,
            decoded: broken.decoded,
            cost: walk.cost,
            elapsed,
            assembled: walk.reassembly.is_some(),
        }
    })
}

/// The region with `photos[index]` cut into it, and where the decoder gives up
/// on it, as validation would record it.
fn planted(photos: &[Vec<u8>], index: usize, region: &[u8]) -> Option<(Vec<u8>, Broken)> {
    let photo = photos.get(index)?;
    // Whole blocks, half of the frame.
    let keep = (photo.len() / 2 / BLOCK * BLOCK).max(BLOCK);
    let at = plant_at(region.len(), keep);
    let mut disk = region.to_vec();
    disk[at..at + keep].copy_from_slice(&photo[..keep]);

    let medium_len = disk.len() as u64;
    let mut scratch = Scratch::new();
    let mut src = Cursor::new(disk.as_slice());
    let header = ByteOffset::new(at as u64);
    let verdict = carve::validate(Format::Jpeg, &mut src, header, medium_len, &mut scratch);
    match verdict.expect("the region is memory") {
        Verdict::Broken(broken) => Some((disk, broken)),
        Verdict::Whole(_) | Verdict::Nothing => None,
    }
}

/// The search bounded to `ceiling`, on the grid the medium allocates in.
fn limits(ceiling: u64) -> Limits {
    Limits {
        max_hypotheses: ceiling,
        search_floor: 0,
        block_bytes: BLOCK_BYTES,
        block_origin: 0,
        ..Limits::default()
    }
}

/// The blocks of the region that could hold image data, as the stage picks
/// them.
fn blocks_of(region: &[u8]) -> Vec<ByteOffset> {
    region
        .as_chunks::<BLOCK>()
        .0
        .iter()
        .enumerate()
        .filter(|(_, chunk)| blocks::classify(*chunk).class.can_hold_image_data())
        .map(|(index, _)| ByteOffset::new(offset_of(index)))
        .collect()
}

/// Where the cut photograph lies: on a block, with whole photographs on both
/// sides of it.
fn plant_at(region_len: usize, keep: usize) -> usize {
    let at = region_len / 3 / BLOCK * BLOCK;
    at.min(region_len.saturating_sub(keep))
}

/// A region of [`REGION_BYTES`] full of whole photographs. In noise a
/// hypothesis stops at the first illegal code, and here it goes on.
fn region_of(photos: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(REGION_BYTES);
    let mut which = 0_usize;
    while out.len() < REGION_BYTES {
        let photo = &photos[which % photos.len()];
        let take = photo.len().min(REGION_BYTES - out.len());
        out.extend_from_slice(&photo[..take]);
        // A file system begins each file on a block.
        while !out.len().is_multiple_of(BLOCK) && out.len() < REGION_BYTES {
            out.push(0);
        }
        which += 1;
    }
    out.truncate(REGION_BYTES);
    out
}

/// Enough photographs to fill a region: the largest [`REGION_PHOTOS`], and the
/// smallest few for the other end of the scale.
fn load_photos(dir: &std::path::Path) -> Vec<Vec<u8>> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut sized: Vec<(u64, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jpg"))
        })
        .filter_map(|path| {
            std::fs::metadata(&path)
                .ok()
                .map(|meta| (meta.len(), path))
                .filter(|(len, _)| *len > BLOCK_BYTES * 2)
        })
        .collect();
    sized.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));

    let mut wanted: Vec<&PathBuf> = sized.iter().take(REGION_PHOTOS).map(|(_, at)| at).collect();
    wanted.extend(sized.iter().rev().take(SMALL_PHOTOS).map(|(_, at)| at));
    wanted
        .into_iter()
        .filter_map(|path| std::fs::read(path).ok())
        .collect()
}

/// `count` as a figure to divide by; nothing counted here passes 32 bits.
fn real(count: u64) -> f64 {
    u32::try_from(count).map_or(f64::INFINITY, f64::from)
}

/// Where a block's bytes start, in the region's own coordinates.
fn offset_of(index: usize) -> u64 {
    u64::try_from(index.saturating_mul(BLOCK)).unwrap_or(u64::MAX)
}

/// Largest photographs read, which fill the region and provide the tail item.
const REGION_PHOTOS: usize = 48;

/// Smallest photographs read, which provide the other end of the queue.
const SMALL_PHOTOS: usize = 4;
