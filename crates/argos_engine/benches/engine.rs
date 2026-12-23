//! What a scan spends its time on (`M-HOTPATH`).
//!
//! The whole scan comes first, because it is what a person waits for. Detection
//! and classification run over every byte of the medium and are timed in bytes
//! per second. Validation runs once per candidate. Most of that of a JPEG is the
//! decoding of its data, which runs thousands of times for each one in pieces.
//! Triage runs once per artifact.

use std::io::Cursor;

use argos_engine::carve::blocks::{self, Surface};
use argos_engine::carve::reassemble::{self, Free};
use argos_engine::carve::{self, Detector, Scratch, Verdict};
use argos_engine::finding::{ByteOffset, Format, Spans};
use argos_engine::fixture::Collector;
use argos_engine::fixture::images::{self, Disk, Slice, noisy_png, photo_jpeg, sample};
use argos_engine::fs::volumes::{self, Sweep};
use argos_engine::{Discard, Medium, ScanConfig, ScanSession, triage};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};

/// Surface a whole-medium pass is measured over.
const SURFACE_BYTES: usize = 8 * 1024 * 1024;

/// Size of the medium a whole scan is timed on. It is noise, so the detector
/// meets the false signatures a real one holds.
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

    group.bench_function("file system detection", |b| {
        b.iter(|| {
            let mut found = Sweep::default();
            volumes::scan_window(&surface, ByteOffset::new(0), &mut found);
            found
        });
    });

    group.bench_function("blank and JPEG blocks", |b| {
        b.iter(|| {
            let mut found = Surface::default();
            found.scan(&surface, ByteOffset::new(0));
            found
        });
    });

    group.bench_function("places for a piece", |b| {
        b.iter(|| {
            for block in surface.chunks(blocks::BLOCK_BYTES) {
                std::hint::black_box(blocks::can_hold_scan(block));
            }
        });
    });
    group.finish();
}

fn validation(c: &mut Criterion) {
    let mut group = c.benchmark_group("validation");
    for (name, format, image) in [
        (
            "JPEG",
            Format::Jpeg,
            photo_jpeg(640, 480, 0x0F1E_2D3C_4B5A_6978),
        ),
        ("PNG", Format::Png, noisy_png(256, 256, 1)),
    ] {
        group.throughput(Throughput::Bytes(image.len() as u64));
        group.bench_function(name, |b| {
            let mut scratch = Scratch::new();
            b.iter(|| {
                let mut src = Cursor::new(&image);
                let (start, limit) = (ByteOffset::new(0), image.len() as u64);
                std::hint::black_box(carve::validate(
                    format,
                    &mut src,
                    start,
                    limit,
                    &mut scratch,
                ))
            });
        });
    }
    group.finish();
}

/// The reassembly search, when it finds the rest and when there is none. A scan
/// meets the second far more often.
fn reassembly_search(c: &mut Criterion) {
    let block = blocks::BLOCK_BYTES;
    let image = photo_jpeg(320, 240, 0x51ED_2A11_0000_0001);
    let found = images::fragmented(64 * block, &image, &[4 * block, 20 * block], block);
    // The second fragment is absent, so the search tries all it may.
    let missing = Disk::noisy(64 * block, 0x1357_9BDF_2468_ACE0)
        .with(4 * block, &image[..2 * block])
        .into_bytes();
    // Every block, as if each could hold the rest.
    let candidates: Vec<ByteOffset> = (0..64)
        .map(|index| ByteOffset::new(index * block as u64))
        .collect();
    let free = Free {
        candidates: &candidates,
        spoken_for: &Spans::default(),
    };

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
                let header = ByteOffset::new(4 * block as u64);
                let verdict = carve::validate(Format::Jpeg, &mut src, header, len, &mut scratch)
                    .expect("in-memory read");
                let Verdict::Broken(broken) = verdict else {
                    panic!("a photograph in pieces is {verdict:?}");
                };
                std::hint::black_box(
                    reassemble::bifragment(
                        &mut src,
                        broken,
                        free,
                        len,
                        reassemble::Limits::default(),
                        &mut scratch,
                        &|| false,
                    )
                    .expect("in-memory read"),
                );
            });
        });
    }
    group.finish();
}

/// What triage costs per artifact: its statistics, its label, and its
/// perceptual hash.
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
    validation,
    reassembly_search,
    triage_of_one
);
criterion_main!(benches);
