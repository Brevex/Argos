//! What a scan spends its time on (`M-HOTPATH`).
//!
//! The whole scan comes first, because it is what a person waits for. Detection
//! and classification run over every byte of the medium and are timed in bytes
//! per second. Validation runs once per candidate. What is left of photographs is
//! read for the index once for each coding, and each photograph in pieces is held
//! against all of it.
//! Triage runs once per artifact.

use std::io::Cursor;

use argos_engine::carve::entropy::ScanSource;
use argos_engine::carve::join::{self, Photograph, SearchArea};
use argos_engine::carve::runs::DecodableRuns;
use argos_engine::carve::{self, BLOCK_BYTES, BlockMap, ClusterGrid, Detector, Scratch};
use argos_engine::finding::{ByteOffset, Format, Spans};
use argos_engine::fixture::Collector;
use argos_engine::fixture::images::{Camera, Disk, SampleKind, noisy_png, photo_jpeg, sample};
use argos_engine::fs::{self, FsStructures};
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
            let report = ScanSession::new(config.clone())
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
            detector.find_signatures(&surface, ByteOffset::new(0), usize::MAX, &mut hits);
        });
    });

    group.bench_function("file system detection", |b| {
        b.iter(|| {
            let mut found = FsStructures::default();
            fs::scan_window(&surface, ByteOffset::new(0), &mut found);
            found
        });
    });

    group.bench_function("blank and JPEG blocks", |b| {
        b.iter(|| {
            let mut found = BlockMap::default();
            found.add_window(&surface, ByteOffset::new(0));
            found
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

/// Photographs of one camera that nobody has, in whole blocks, and among them the
/// two pieces of one more: the first at the start, and the other at the end.
/// Their tables are the same, so all of it decodes.
fn crowd() -> (Vec<u8>, ByteOffset) {
    const OTHERS: u64 = 48;
    let picture = |seed| Camera::COMPACT.picture(1600, 1200, "2008:07:12 15:30:00", seed);
    let own = picture(0x51ED_2A11_0000_0001);
    let (held, rest) = own.split_at(own.len() / 2 / BLOCK_BYTES * BLOCK_BYTES);
    let mut disk = held.to_vec();
    for seed in 1..=OTHERS {
        disk.extend(picture(seed));
        disk.resize(disk.len().next_multiple_of(BLOCK_BYTES), 0);
    }
    disk.extend(rest);
    (disk, ByteOffset::new(0))
}

/// Putting photographs together: reading the index, and one search through it.
fn reassembly(c: &mut Criterion) {
    let (disk, header) = crowd();
    let len = disk.len() as u64;
    let (src, scratch) = (&mut Cursor::new(disk.as_slice()), &mut Scratch::new());
    let photograph = Photograph::read(src, header, len, ClusterGrid::default(), scratch);
    let photograph = photograph.expect("in-memory read").expect("a photograph");
    let index = |scratch: &mut Scratch| {
        let (src, mut strands) = (&mut Cursor::new(disk.as_slice()), DecodableRuns::default());
        let source = ScanSource {
            src,
            header: photograph.header(),
            limit: len,
            scratch,
        };
        strands.read(source, 0..len).expect("in-memory read");
        strands
    };

    let mut group = c.benchmark_group("reassembly");
    group.sample_size(20);
    group.throughput(Throughput::Bytes(len));
    group.bench_function("index", |b| b.iter(|| index(scratch)));

    let strands = index(scratch);
    let taken = Spans::default();
    let ground = SearchArea {
        runs: &strands,
        taken: &taken,
        medium_len: len,
    };
    group.throughput(Throughput::Elements(len / BLOCK_BYTES as u64));
    group.bench_function("photograph in two pieces", |b| {
        b.iter(|| {
            let (path, _) = join::assemble(src, &photograph, ground, scratch, &|| false);
            assert!(path.is_some_and(|path| path.is_whole));
        });
    });
    group.finish();
}

/// What triage costs per artifact: its statistics, its label, and its
/// perceptual hash.
fn triage_of_one(c: &mut Criterion) {
    let image = sample(SampleKind::Photograph, 12_345).image;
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
    reassembly,
    triage_of_one
);
criterion_main!(benches);
