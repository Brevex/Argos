//! Benchmarks for what a scan spends its time on.
//!
//! The whole scan comes first, because it is what a person waits for. The rest
//! measures apart the three very different costs inside it. Detection and
//! classification run over **every byte of the medium**, so they are judged in
//! bytes per second. Validation and entropy decoding run per candidate, and
//! entropy decoding runs thousands of times per fragmented candidate during
//! reassembly, so they are judged per image. Triage runs once per recovered
//! artifact, and what matters there is that it stays small beside the other two
//! (`M-HOTPATH`).

use std::io::Cursor;

use argos_engine::carve::{self, Detector, Scratch, blocks, entropy, reassemble};
use argos_engine::finding::{ByteOffset, Format};
use argos_engine::fixture::Collector;
use argos_engine::fixture::images::{self, Disk, Slice, noisy_png, photo_jpeg, sample};
use argos_engine::{Discard, Medium, ScanConfig, ScanSession, triage};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};

/// Surface a whole-medium pass is measured over.
const SURFACE_BYTES: usize = 8 * 1024 * 1024;

/// Medium a whole scan is measured over. Its filler is noise, so the detector
/// meets the false `FF D8 FF` hits a real one produces.
const MEDIUM_BYTES: usize = 256 * 1024 * 1024;

/// Bytes from one picture planted in it to the next.
const PICTURE_EVERY: usize = 32 * 1024 * 1024;

fn whole_scan(c: &mut Criterion) {
    let mut disk = Disk::noisy(MEDIUM_BYTES, 0x2545_F491_4F6C_DD1D);
    for at in (0..MEDIUM_BYTES).step_by(PICTURE_EVERY) {
        disk = if at.is_multiple_of(2 * PICTURE_EVERY) {
            disk.with(at + 4096, &photo_jpeg(1024, 768, at as u64))
        } else {
            disk.with(at + 4096, &noisy_png(256, 256, at as u64))
        };
    }
    let disk = disk.into_bytes();
    let config = ScanConfig::builder()
        .min_long_side(0)
        .build()
        .expect("the default settings");

    let mut group = c.benchmark_group("scan");
    group.throughput(Throughput::Bytes(disk.len() as u64));
    group.sample_size(10);
    group.bench_function("whole medium", |b| {
        b.iter(|| {
            let views = vec![Cursor::new(disk.as_slice()); config.workers().get()];
            let medium = Medium::new(views, disk.len() as u64).expect("a view per worker");
            let mut sink = Collector::new();
            let report = ScanSession::new(config)
                .start(medium, &mut sink, &Discard)
                .expect("a scan of memory");
            assert_eq!(report.artifacts, (MEDIUM_BYTES / PICTURE_EVERY) as u64);
        });
    });
    group.finish();
}

fn surface_passes(c: &mut Criterion) {
    let surface = Disk::noisy(SURFACE_BYTES, 0x51ED_2A11_0000_0001).into_bytes();

    let mut group = c.benchmark_group("surface");
    group.throughput(Throughput::Bytes(surface.len() as u64));

    group.bench_function("signature detection", |b| {
        let detector = Detector::new();
        let mut hits = Vec::new();
        b.iter(|| {
            hits.clear();
            detector.hits_in(&surface, ByteOffset::new(0), usize::MAX, &mut hits);
        });
    });

    group.bench_function("block classification", |b| {
        b.iter(|| {
            for block in surface.chunks(blocks::BLOCK_BYTES) {
                std::hint::black_box(blocks::classify(block));
            }
        });
    });
    group.finish();
}

fn per_image(c: &mut Criterion) {
    let image = photo_jpeg(640, 480, 0x0F1E_2D3C_4B5A_6978);

    let mut group = c.benchmark_group("image");
    group.throughput(Throughput::Bytes(image.len() as u64));

    group.bench_function("structural validation", |b| {
        let mut scratch = Scratch::new();
        b.iter(|| {
            let mut src = Cursor::new(&image);
            std::hint::black_box(carve::validate(
                Format::Jpeg,
                &mut src,
                ByteOffset::new(0),
                image.len() as u64,
                &mut scratch,
            ))
        });
    });

    // The reassembly oracle: one of these runs per hypothesis, so its cost is
    // what bounds how wide a search can be.
    group.bench_function("entropy decode", |b| {
        let mut scratch = Scratch::new();
        b.iter(|| {
            let mut src = Cursor::new(&image);
            std::hint::black_box(entropy::scan(
                &mut src,
                ByteOffset::new(0),
                image.len() as u64,
                &mut scratch,
            ))
        });
    });
    group.finish();
}

/// The reassembly search itself.
///
/// This is what the stage's decode budget is spent on, so it is the number
/// that says whether reassembly can run by default. Both the case that
/// succeeds and the case that exhausts its budget are measured: a scan meets
/// far more of the second than the first.
fn reassembly_search(c: &mut Criterion) {
    let block = blocks::BLOCK_BYTES;
    let image = photo_jpeg(320, 240, 0x51ED_2A11_0000_0001);
    let found = images::fragmented(64 * block, &image, &[4 * block, 20 * block], block);
    // The same image with nothing to find: the second fragment is absent, so
    // the search runs to its budget and gives up.
    let missing = Disk::noisy(64 * block, 0x1357_9BDF_2468_ACE0)
        .with(4 * block, &image[..2 * block])
        .into_bytes();

    let mut group = c.benchmark_group("reassembly");
    group.sample_size(20);

    for (name, disk) in [
        ("gap search, found", &found.disk),
        ("gap search, exhausted", &missing),
    ] {
        group.bench_function(name, |b| {
            let mut scratch = Scratch::new();
            b.iter(|| {
                let mut src = Cursor::new(disk.as_slice());
                let len = disk.len() as u64;
                let Some(broken) = reassemble::locate_break(
                    &mut src,
                    ByteOffset::new(4 * block as u64),
                    Format::Jpeg,
                    len,
                    &mut scratch,
                )
                .expect("in-memory read") else {
                    return;
                };
                std::hint::black_box(
                    reassemble::bifragment(
                        &mut src,
                        broken,
                        len,
                        reassemble::Limits::default(),
                        &mut scratch,
                    )
                    .expect("in-memory read"),
                );
            });
        });
    }
    group.finish();
}

/// What triage costs per artifact: its statistics, the whole label, and the
/// hash near-duplicates are grouped by.
fn triage_of_one(c: &mut Criterion) {
    let image = sample(Slice::Photograph, 12_345).image;
    let mut group = c.benchmark_group("triage");
    group.throughput(Throughput::Elements(image.pixel_count()));
    group.bench_function("features", |b| {
        b.iter(|| triage::features(std::hint::black_box(&image)));
    });
    group.bench_function("label", |b| {
        b.iter(|| triage::decide(std::hint::black_box(&image)));
    });
    group.bench_function("perceptual hash", |b| {
        b.iter(|| triage::perceptual_hash(std::hint::black_box(&image)));
    });
    group.finish();
}

criterion_group!(
    benches,
    whole_scan,
    surface_passes,
    per_image,
    reassembly_search,
    triage_of_one
);
criterion_main!(benches);
