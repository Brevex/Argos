//! Benchmarks for what a scan spends its time on.
//!
//! Three very different costs live here and they are measured separately on
//! purpose. Detection and classification run over **every byte of the medium**,
//! so they are judged in bytes per second. Validation and entropy decoding run
//! per candidate, and entropy decoding runs thousands of times per fragmented
//! candidate during reassembly, so they are judged per image. Triage runs once
//! per recovered artifact, and what matters there is that it stays small beside
//! the other two (`M-HOTPATH`).

use std::io::Cursor;

use argos_engine::carve::{self, Detector, Scratch, blocks, entropy, reassemble};
use argos_engine::finding::{ByteOffset, Format};
use argos_engine::fixture::images::{self, Disk, Slice, photo_jpeg, sample};
use argos_engine::triage::{self, Triage};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};

/// Surface a whole-medium pass is measured over.
const SURFACE_BYTES: usize = 8 * 1024 * 1024;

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
        b.iter(|| Triage::decide(std::hint::black_box(&image)));
    });
    group.bench_function("perceptual hash", |b| {
        b.iter(|| triage::perceptual_hash(std::hint::black_box(&image)));
    });
    group.finish();
}

criterion_group!(
    benches,
    surface_passes,
    per_image,
    reassembly_search,
    triage_of_one
);
criterion_main!(benches);
