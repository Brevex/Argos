//! The reassembly search timed at the size a real disk gives it.
//!
//! `benches/engine.rs` times it on a small image in a small region. On a real
//! disk the time goes to photographs of camera size among others of the same
//! camera. Their tables are the same, so a wrong continuation decodes on for as
//! long as the photograph it lies in, which costs a hundred times what the same
//! search costs in noise.
//!
//! So this fills a region of [`REGION_BYTES`] with photographs of one camera,
//! cuts one of them at a block and leaves out its rest. No recovery claims the
//! others. The search tries all it may and finds nothing, which is what it does
//! most of the time.
//!
//! `ARGOS_REPLAY_CEILING` sets how many hypotheses are tried, [`BENCH_CEILING`]
//! by default. The engine tries up to [`reassemble::MAX_HYPOTHESES`]. Read
//! `linearity` first: it says whether what is measured here also holds there.

use std::io::Cursor;
use std::thread;
use std::time::{Duration, Instant};

use argos_engine::carve::reassemble::{self, Attempt, Broken, Cost, Free, Limits};
use argos_engine::carve::{self, Scratch, Verdict, blocks};
use argos_engine::finding::{ByteOffset, Format, MediumError, Spans};
use argos_engine::fixture::images::Camera;

/// Fragment grid the search steps on, and the medium's allocation unit.
const BLOCK: usize = blocks::BLOCK_BYTES;

/// Bytes one region holds, as the reassembly stage sets it.
const REGION_BYTES: usize = 256 * 1024 * 1024;

/// Hypotheses each case is timed over, a hundredth of what the engine tries, so
/// that a run takes minutes. `linearity` says whether that is allowed.
const BENCH_CEILING: u64 = 2_048;

/// Different photographs in the region, which holds each of them many times.
const PHOTOS: u64 = 24;

/// One of the two searches, over a region in memory.
type Technique<'a> = fn(
    &mut Cursor<&'a [u8]>,
    Broken,
    Free<'_>,
    u64,
    Limits,
    &mut Scratch,
    &dyn Fn() -> bool,
) -> Result<Attempt, MediumError>;

/// A region with one photograph in it whose rest is missing.
struct Medium {
    bytes: Vec<u8>,
    broken: Broken,
    /// Where a piece could begin, as the stage picks the places.
    candidates: Vec<ByteOffset>,
}

impl Medium {
    /// The region with `photo` cut into it, and where the decoder gives up on
    /// it, as validation would record it.
    fn with(photo: &[u8], region: &[u8]) -> Self {
        // Whole blocks, half of the frame, with photographs on both sides.
        let keep = (photo.len() / 2 / BLOCK * BLOCK).max(BLOCK);
        let at = region.len() / 3 / BLOCK * BLOCK;
        let mut bytes = region.to_vec();
        bytes[at..][..keep].copy_from_slice(&photo[..keep]);

        let (src, end) = (&mut Cursor::new(bytes.as_slice()), bytes.len() as u64);
        let header = ByteOffset::new(at as u64);
        let verdict = carve::validate(Format::Jpeg, src, header, end, &mut Scratch::new());
        let Ok(Verdict::Broken(broken)) = verdict else {
            panic!("half a photograph is {verdict:?}");
        };
        let candidates = (0..)
            .step_by(BLOCK)
            .zip(bytes.chunks(BLOCK))
            .filter(|(_, block)| blocks::can_hold_scan(block))
            .map(|(at, _)| ByteOffset::new(at))
            .collect();
        Self {
            bytes,
            broken,
            candidates,
        }
    }

    /// Searches once, and says what that took.
    fn time<'a>(&'a self, technique: Technique<'a>, ceiling: u64) -> (Cost, Duration) {
        let free = Free {
            candidates: &self.candidates,
            spoken_for: &Spans::default(),
        };
        let limits = Limits {
            max_hypotheses: ceiling,
            ..Limits::default()
        };
        let mut src = Cursor::new(self.bytes.as_slice());
        let (end, scratch) = (self.bytes.len() as u64, &mut Scratch::new());
        let began = Instant::now();
        let attempt = technique(&mut src, self.broken, free, end, limits, scratch, &|| false);
        let took = began.elapsed();
        let attempt = attempt.expect("the region is memory");
        assert_eq!(attempt.reassembly, None, "the rest is not there");
        (attempt.cost, took)
    }
}

fn main() {
    let ceiling: u64 = std::env::var("ARGOS_REPLAY_CEILING")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(BENCH_CEILING);
    println!(
        "ceiling {ceiling} hypotheses (shipped: {})",
        reassemble::MAX_HYPOTHESES
    );

    let photos = photographs();
    let region = region_of(&photos);
    let (large, small) = (
        Medium::with(&photos[0], &region),
        Medium::with(&photos[1], &region),
    );
    println!(
        "region  {} bytes of photographs, {} places where a piece could begin\n",
        region.len(),
        large.candidates.len()
    );

    println!(
        "{:<28} {:>8} {:>10} {:>9} {:>9} {:>10} {:>9} {:>6} {:>7} {:>12}",
        "search",
        "decoded",
        "hypotheses",
        "wall",
        "per hyp",
        "probe MiB",
        "path MiB",
        "whole",
        "Mpixels",
        "all of them"
    );
    for (size, medium) in [("large frame", &large), ("small frame", &small)] {
        for (name, technique) in [
            ("gap", reassemble::bifragment as Technique<'_>),
            ("walk", reassemble::parallel_unique_path),
        ] {
            let (cost, took) = medium.time(technique, ceiling);
            let each = took.as_secs_f64() / real(cost.hypotheses.max(1));
            println!(
                "{:<28} {:>8} {:>10} {:>8.3}s {:>7.1}us {:>10} {:>9} {:>6} {:>7} {:>11.0}s",
                format!("{size}, {name}"),
                medium.broken.decoded,
                cost.hypotheses,
                took.as_secs_f64(),
                each * 1e6,
                cost.probe_bytes >> 20,
                cost.path_bytes >> 20,
                cost.exact_decodes,
                cost.pixels / 1_000_000,
                each * real(reassemble::MAX_HYPOTHESES),
            );
        }
    }

    linearity(&large, ceiling);
    scaling(&large, ceiling);
}

/// Whether each hypothesis costs the same, from two limits, one twice the
/// other. When the time doubles as well, the figures above also hold for the
/// engine's own limit.
fn linearity(medium: &Medium, ceiling: u64) {
    let [low, high] =
        [ceiling, 2 * ceiling].map(|ceiling| medium.time(reassemble::bifragment, ceiling));
    println!(
        "\nlinearity  {:.2}x the hypotheses cost {:.2}x the time",
        real(high.0.hypotheses) / real(low.0.hypotheses.max(1)),
        high.1.as_secs_f64() / low.1.as_secs_f64().max(f64::MIN_POSITIVE)
    );
}

/// Throughput with more workers over one shared region.
///
/// Nothing is locked, because each has its own view and its own buffers. What
/// they share is the memory they read from, and that is what this measures.
fn scaling(medium: &Medium, ceiling: u64) {
    println!("\nworkers    wall    items/s   speedup");
    let mut alone = 0.0_f64;
    for workers in [1_u32, 2, 6, 12] {
        let began = Instant::now();
        thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| medium.time(reassemble::bifragment, ceiling));
            }
        });
        let took = began.elapsed().as_secs_f64();
        let rate = f64::from(workers) / took;
        if workers == 1 {
            alone = rate;
        }
        println!(
            "{workers:>7} {took:>7.3}s {rate:>10.3} {:>8.2}x",
            rate / alone
        );
    }
}

/// Photographs of one camera: a large one, a small one and then of all sizes.
fn photographs() -> Vec<Vec<u8>> {
    const SIZES: [(u16, u16); 3] = [(2048, 1536), (1024, 768), (1600, 1200)];
    thread::scope(|scope| {
        let taken: Vec<_> = (0..PHOTOS)
            .zip(SIZES.iter().cycle())
            .map(|(index, &(width, height))| {
                scope.spawn(move || {
                    let seed = 0x51ED_2A11_0000_0001_u64.wrapping_mul(index + 1);
                    Camera::COMPACT.picture(width, height, "2008:07:12 15:30:00", seed)
                })
            })
            .collect();
        taken
            .into_iter()
            .map(|photo| photo.join().expect("a photograph"))
            .collect()
    })
}

/// A region of [`REGION_BYTES`] full of whole photographs, each beginning on a
/// block, as a file system places them.
fn region_of(photos: &[Vec<u8>]) -> Vec<u8> {
    let mut region = Vec::with_capacity(REGION_BYTES + BLOCK);
    for photo in photos.iter().cycle() {
        let room = REGION_BYTES - region.len();
        region.extend_from_slice(&photo[..photo.len().min(room)]);
        region.resize(region.len().next_multiple_of(BLOCK), 0);
        if region.len() >= REGION_BYTES {
            break;
        }
    }
    region
}

/// `count` as a figure to divide by; nothing counted here passes 32 bits.
fn real(count: u64) -> f64 {
    u32::try_from(count).map_or(f64::INFINITY, f64::from)
}
