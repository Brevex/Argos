use std::hint::black_box;
use std::io::Cursor;

use argos_engine::carve::entropy::ScanSource;
use argos_engine::carve::join::{self, Photograph, SearchArea};
use argos_engine::carve::runs::DecodableRuns;
use argos_engine::carve::{self, BLOCK_BYTES as BLOCK, BlockMap, ClusterGrid, Detector, Scratch};
use argos_engine::finding::{ByteOffset, Format, Spans};
use argos_engine::fixture::images::{
    Camera, Disk, SampleKind, TAKEN, noisy_png, photo_jpeg, sample,
};
use argos_engine::fixture::{self, NO_BAD_SECTORS};
use argos_engine::fs::{self, FsStructures};
use argos_engine::{ScanConfig, triage};
use criterion::{Criterion, Throughput, criterion_group, criterion_main};

const START: ByteOffset = ByteOffset::new(0);

fn whole_scan(c: &mut Criterion) {
    const MEDIUM_BYTES: usize = 256 << 20;
    const PICTURES: usize = 8;

    let mut disk = Disk::noisy(MEDIUM_BYTES, 0x2545_F491_4F6C_DD1D);
    for index in 0..PICTURES {
        let at = index * (MEDIUM_BYTES / PICTURES);
        let picture = if index.is_multiple_of(2) {
            photo_jpeg(1024, 768, at as u64)
        } else {
            noisy_png(256, 256, at as u64)
        };
        disk = disk.with(at + BLOCK, &picture);
    }
    let disk = disk.into_bytes();
    let view = Cursor::new(disk.as_slice());
    let config = ScanConfig::builder()
        .min_long_side(0)
        .build()
        .expect("a valid configuration");

    let mut group = c.benchmark_group("scan");
    group.throughput(Throughput::Bytes(disk.len() as u64));
    group.sample_size(10);
    group.bench_function("whole medium", |b| {
        b.iter(|| {
            let (_, report) = fixture::scan(&view, disk.len() as u64, config.clone());
            assert_eq!(report.artifacts, PICTURES as u64);
        });
    });
    group.finish();
}

fn passes_over_every_byte(c: &mut Criterion) {
    let surface = Disk::noisy(8 << 20, 0x51ED_2A11_0000_0001).into_bytes();

    let mut group = c.benchmark_group("surface");
    group.throughput(Throughput::Bytes(surface.len() as u64));
    group.bench_function("signature detection", |b| {
        let detector = Detector::new();
        let mut hits = Vec::new();
        b.iter(|| {
            hits.clear();
            detector.find_signatures(&surface, START, usize::MAX, &mut hits);
        });
    });
    group.bench_function("file system detection", |b| {
        b.iter(|| {
            let mut found = FsStructures::default();
            fs::scan_window(&surface, START, &mut found);
            found
        });
    });
    group.bench_function("blank and JPEG blocks", |b| {
        b.iter(|| {
            let mut found = BlockMap::default();
            found.add_window(&surface, START);
            found
        });
    });
    group.finish();
}

fn validation(c: &mut Criterion) {
    let photo = photo_jpeg(640, 480, 0x0F1E_2D3C_4B5A_6978);
    let screenshot = noisy_png(256, 256, 1);

    let mut group = c.benchmark_group("validation");
    for (name, format, image) in [
        ("JPEG", Format::Jpeg, photo),
        ("PNG", Format::Png, screenshot),
    ] {
        let len = image.len() as u64;
        group.throughput(Throughput::Bytes(len));
        group.bench_function(name, |b| {
            let mut scratch = Scratch::new();
            b.iter(|| {
                let mut src = Cursor::new(&image);
                black_box(carve::validate(format, &mut src, START, len, &mut scratch))
            });
        });
    }
    group.finish();
}

fn photograph_around_others_of_its_camera() -> Vec<u8> {
    const OTHERS: u64 = 48;

    let picture = |seed: u64| Camera::COMPACT.picture((1600, 1200), TAKEN, seed);
    let photograph = picture(0x51ED_2A11_0000_0001);
    let (first, rest) = photograph.split_at(photograph.len() / 2 / BLOCK * BLOCK);
    let mut disk = first.to_vec();
    for seed in 1..=OTHERS {
        disk.extend(picture(seed));
        disk.resize(disk.len().next_multiple_of(BLOCK), 0);
    }
    disk.extend(rest);
    disk
}

fn reassembly(c: &mut Criterion) {
    let disk = photograph_around_others_of_its_camera();
    let len = disk.len() as u64;
    let src = &mut Cursor::new(&disk);
    let scratch = &mut Scratch::new();
    let photograph = Photograph::read(src, START, len, ClusterGrid::default(), scratch)
        .expect(NO_BAD_SECTORS)
        .expect("a header that says all");
    let read_runs = |src: &mut Cursor<_>, scratch: &mut Scratch| {
        let mut runs = DecodableRuns::default();
        let source = ScanSource {
            src,
            header: photograph.header(),
            limit: len,
            scratch,
        };
        runs.read(source, 0..len).expect(NO_BAD_SECTORS);
        runs
    };

    let mut group = c.benchmark_group("reassembly");
    group.sample_size(20);
    group.throughput(Throughput::Bytes(len));
    group.bench_function("index", |b| b.iter(|| read_runs(src, scratch)));

    let runs = read_runs(src, scratch);
    let area = SearchArea {
        runs: &runs,
        taken: &Spans::default(),
        medium_len: len,
    };
    group.throughput(Throughput::Elements(len / BLOCK as u64));
    group.bench_function("photograph in two pieces", |b| {
        b.iter(|| {
            let (assembly, _) = join::assemble(src, &photograph, area, scratch, &|| false);
            assert!(assembly.is_some_and(|assembly| assembly.is_whole));
        });
    });
    group.finish();
}

fn triage_of_one_picture(c: &mut Criterion) {
    let image = sample(SampleKind::Photograph, 12_345);

    let mut group = c.benchmark_group("triage");
    group.throughput(Throughput::Elements(image.pixel_count()));
    group.bench_function("features", |b| {
        b.iter(|| triage::features(black_box(&image)));
    });
    group.bench_function("label", |b| {
        b.iter(|| triage::decide(black_box(&image)));
    });
    group.bench_function("perceptual hash", |b| {
        b.iter(|| triage::perceptual_hash(black_box(&image)));
    });
    group.finish();
}

criterion_group!(
    benches,
    whole_scan,
    passes_over_every_byte,
    validation,
    reassembly,
    triage_of_one_picture
);
criterion_main!(benches);
