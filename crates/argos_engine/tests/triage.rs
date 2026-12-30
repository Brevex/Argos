//! What triage says of recovered images, and that saying it changes nothing.
//!
//! The two mistakes a label can make do not cost the same: a photograph called
//! an asset moves out of the sight of whoever looks for it, while an asset
//! called a photograph is one more file in the list. An image that shows
//! neither side is `Ambiguous`, which says so.

use std::io::Cursor;
use std::num::NonZeroUsize;

use argos_engine::finding::{Capture, PixelImage};
use argos_engine::fixture::images::{
    Disk, Noise, SampleKind, icon_png, photo_jpeg, photo_jpeg_with_quality, png_from_scanlines,
    sample, update_png_checksums,
};
use argos_engine::fixture::{Collected, Collector};
use argos_engine::triage::{
    Decision, Evidence, NEAR_DUPLICATE_DISTANCE, RULES_VERSION, Standing, TriageLabel, TriageScore,
    decide, hamming, perceptual_hash, standing,
};
use argos_engine::{Discard, MIN_CHUNK_BYTES, Medium, ScanConfig, ScanReport, ScanSession};

const CHUNK: usize = MIN_CHUNK_BYTES;

/// A medium holding `images`, a chunk apart, over unrelated bytes.
fn disk_with(images: &[Vec<u8>]) -> Vec<u8> {
    let mut disk = Disk::noisy(CHUNK * (images.len() + 1), 0x7A1D_0001);
    for (index, image) in images.iter().enumerate() {
        disk = disk.with(CHUNK / 2 + index * CHUNK, image);
    }
    disk.into_bytes()
}

/// Two photographs with an icon between them.
fn mixed_disk() -> Vec<u8> {
    disk_with(&[
        photo_jpeg(160, 120, 0xBEEF),
        icon_png(96, 7),
        photo_jpeg(160, 120, 0xBEF0),
    ])
}

fn scan(disk: &[u8], triage: bool, min_long_side: u32) -> (Vec<Collected>, ScanReport) {
    let config = ScanConfig::builder()
        .workers(NonZeroUsize::new(2).expect("not zero"))
        .chunk_bytes(CHUNK)
        .triage(triage)
        .previews(true)
        .min_long_side(min_long_side)
        .build()
        .expect("a valid configuration");
    let views = vec![Cursor::new(disk.to_vec()); 2];
    let medium = Medium::new(views, disk.len() as u64).expect("a medium");
    let mut sink = Collector::new();
    let report = ScanSession::new(config)
        .start(medium, &mut sink, &Discard)
        .expect("a scan");
    (sink.artifacts().to_vec(), report)
}

/// The rule the whole stage is held to (`A-TRIAGE-NOT-VERDICT`).
#[test]
fn labelling_an_artifact_synthetic_removes_none_of_them() {
    let disk = mixed_disk();
    let (without, plain) = scan(&disk, false, 0);
    let (with, triaged) = scan(&disk, true, 0);

    assert_eq!(without.len(), 3);
    assert_eq!(without, with);
    assert_eq!(plain.artifacts, triaged.artifacts);

    assert!(plain.annotations.iter().all(|row| row.score.is_none()));
    let icon = triaged.annotations[1].score.expect("a label");
    assert_eq!(icon.label, TriageLabel::SyntheticAsset);
}

#[test]
fn every_persisted_artifact_gets_an_annotation_keyed_by_its_hash() {
    let (artifacts, report) = scan(&mixed_disk(), true, 0);

    let stored: Vec<_> = artifacts.iter().map(|artifact| artifact.sha256).collect();
    let annotated: Vec<_> = report.annotations.iter().map(|row| row.sha256).collect();
    assert_eq!(annotated, stored, "one each, in order");
    assert_eq!((report.triage.scored, report.triage.unscored), (3, 0));
    assert_eq!(report.triage.model_version.as_deref(), Some(RULES_VERSION));
}

#[test]
fn near_duplicates_stay_two_artifacts_and_share_one_label() {
    let encoded = [85, 70].map(|quality| photo_jpeg_with_quality(160, 120, 0xD00D, quality));
    assert_ne!(encoded[0], encoded[1]);

    let (artifacts, report) = scan(&disk_with(&encoded), true, 0);

    assert_eq!(artifacts.len(), 2);
    let [first, second] = report.annotations.as_slice() else {
        panic!("one annotation each, got {:?}", report.annotations);
    };
    assert_eq!(first.near_duplicate_of, None);
    assert_eq!(second.near_duplicate_of, Some(first.sha256));
    assert_eq!(second.score, first.score);
    assert_eq!(report.triage.scored, 2);
}

/// What a file lost is no part of its picture.
#[test]
fn a_photograph_that_lost_its_end_is_labelled_by_what_is_left() {
    let cut = [10, 30, 60, 90].map(|part| {
        let photo = photo_jpeg_with_quality(320, 240, 0xD00D ^ part as u64, 95);
        photo[..photo.len() * part / 100].to_vec()
    });

    let (artifacts, report) = scan(&disk_with(&cut), true, 0);

    assert_eq!(artifacts.len(), cut.len());
    for row in &report.annotations {
        let label = row.score.map(|score| score.label);
        assert_eq!(label, Some(TriageLabel::Photograph));
        assert_eq!((row.perceptual_hash, row.near_duplicate_of), (None, None));
    }
}

/// Transparency is what a PNG says, and in a JPEG that data is missing.
#[test]
fn a_png_is_all_there_however_much_shows_through() {
    const COLOUR_TYPE_AT: usize = 25;
    const TRUECOLOUR_WITH_ALPHA: u8 = 6;
    let row = |y: u32| {
        let pixels = (0..96).flat_map(move |x| [shade(x * 2), shade(y * 2), 128, shade(x * 8)]);
        std::iter::once(0).chain(pixels)
    };
    let mut icon = png_from_scanlines(96, 96, &(0..96).flat_map(row).collect::<Vec<_>>());
    icon[COLOUR_TYPE_AT] = TRUECOLOUR_WITH_ALPHA;
    update_png_checksums(&mut icon);

    let (_, report) = scan(&disk_with(&[icon]), true, 0);

    let row = &report.annotations[0];
    let decided_by = row.score.map(|score| score.decided_by);
    assert_eq!(decided_by, Some(Decision::Transparency));
    assert!(row.perceptual_hash.is_some());
}

/// An opinion about what a run did not store would be the first half of a path
/// from a label to a disposal.
#[test]
fn an_artifact_the_floor_kept_out_is_never_looked_at() {
    let (artifacts, report) = scan(&mixed_disk(), true, 4096);

    assert_eq!(report.coverage.omitted_assets, 3);
    assert_eq!((artifacts.len(), report.artifacts), (0, 0));
    assert_eq!(report.annotations.len(), 0);
    assert_eq!((report.triage.scored, report.triage.unscored), (0, 0));
    assert_eq!(report.previews_written, 0);
}

/// The gate of every change to a rule or a threshold (`A-EVAL-GATED`).
///
/// The seeds lie far from those of [`thresholds`], so no sample here shaped a
/// number it is judged by. A change is committed with what this prints.
#[test]
fn the_rules_keep_their_precision_and_recall() {
    const SAMPLES: u64 = 40;
    let (mut found, mut wrong, mut photographs) = (0, 0, 0);

    for kind in SampleKind::ALL {
        let scores: Vec<TriageScore> = (0..SAMPLES)
            .map(|index| decide(&sample(kind, index * 7 + 1)))
            .collect();
        let count = |label| scores.iter().filter(|score| score.label == label).count();
        for score in &scores {
            assert_eq!(
                score.label == TriageLabel::Photograph,
                score.decided_by == Decision::SensorTexture
            );
            assert_eq!(
                score.label == TriageLabel::Ambiguous,
                score.decided_by == Decision::Inconclusive
            );
        }
        if kind.expected_label() == TriageLabel::Photograph {
            let called_assets = count(TriageLabel::SyntheticAsset);
            assert_eq!(called_assets, 0, "{} called an asset", kind.name());
            photographs += scores.len();
            found += count(TriageLabel::Photograph);
        } else {
            wrong += count(TriageLabel::Photograph);
        }
        let correct = count(kind.expected_label());
        println!("{:<18} {correct} of {SAMPLES} right", kind.name());
        let least_percent = if kind == SampleKind::HighResAsset {
            95
        } else {
            90
        };
        assert!(
            correct * 100 >= least_percent * scores.len(),
            "{}",
            kind.name()
        );
    }

    println!("photograph precision {found}/{}", found + wrong);
    println!("photograph recall    {found}/{photographs}");
    assert_eq!(wrong, 0, "assets called photographs");
}

/// An image of `side` by `side` whose pixels come from their column and row.
fn drawn(side: u32, mut pixel: impl FnMut(u32, u32) -> [u8; 4]) -> PixelImage {
    let at = |index: u32| (index % side, index / side);
    let rgba = (0..side * side).map(at).flat_map(|(x, y)| pixel(x, y));
    PixelImage::new(side, side, rgba.collect())
}

/// `level` of 256 steps, as one byte.
fn shade(level: u32) -> u8 {
    u8::try_from(level.min(255)).expect("at most a byte")
}

#[test]
fn an_image_is_labelled_by_the_property_that_gives_it_away() {
    let mut noise = Noise::new(0x7A1D_0002);
    let flat = drawn(64, |_, _| [200, 200, 200, 255]);
    let transparent = drawn(64, |x, _| [255, 255, 255, if x % 2 == 0 { 0 } else { 255 }]);
    let palette = [[0, 0, 0], [90, 0, 0], [0, 90, 0], [0, 0, 90]];
    let of_four_colours = drawn(128, |_, _| {
        let [red, green, blue] = palette[noise.below(4)];
        [red, green, blue, 255]
    });
    let smooth = drawn(256, |x, y| [shade(x), shade(y), 128, 255]);
    for (image, label, decided_by) in [
        (flat, TriageLabel::SyntheticAsset, Decision::FlatFill),
        (
            transparent,
            TriageLabel::SyntheticAsset,
            Decision::Transparency,
        ),
        (
            of_four_colours,
            TriageLabel::SyntheticAsset,
            Decision::Palette,
        ),
        (smooth, TriageLabel::Ambiguous, Decision::Inconclusive),
    ] {
        let score = decide(&image);
        assert_eq!((score.label, score.decided_by), (label, decided_by));
    }
}

/// The hash of a picture that has one.
fn hash_of(image: &PixelImage) -> u64 {
    perceptual_hash(image).expect("a picture with light and shade")
}

fn half_as_large(image: &PixelImage) -> PixelImage {
    let (width, height) = (image.width(), image.height());
    let pixels = image.rgba().as_chunks::<4>().0;
    let rgba = (0..height / 2)
        .flat_map(|y| (0..width / 2).map(move |x| (2 * y * width + 2 * x) as usize))
        .flat_map(|at| pixels[at])
        .collect();
    PixelImage::new(width / 2, height / 2, rgba)
}

fn encoded_again(image: &PixelImage, noise: &mut Noise) -> PixelImage {
    let pixels = image.rgba().as_chunks::<4>().0.iter();
    let rgba = pixels.flat_map(|[red, green, blue, alpha]| {
        let mut near = |level: u8| {
            let off = u8::try_from(noise.below(13)).expect("below thirteen");
            level.saturating_add(off).saturating_sub(6)
        };
        [near(*red), near(*green), near(*blue), *alpha]
    });
    PixelImage::new(image.width(), image.height(), rgba.collect())
}

#[test]
fn a_copy_resized_or_encoded_again_hashes_near_its_original() {
    for seed in 0..10 {
        let original = sample(SampleKind::Photograph, seed * 7 + 1);
        let mut noise = Noise::new(seed);
        for copy in [
            half_as_large(&original),
            encoded_again(&original, &mut noise),
        ] {
            let distance = hamming(hash_of(&original), hash_of(&copy));
            assert!(distance <= NEAR_DUPLICATE_DISTANCE, "{distance} bits apart");
        }
    }
}

/// A group shares one label, so a picture that falls into the wrong one gets
/// the label of another.
#[test]
fn pictures_that_are_no_copies_hash_far_apart() {
    let hashes = |kind, count: u64| -> Vec<u64> {
        (0..count)
            .map(|index| hash_of(&sample(kind, index * 7 + 1)))
            .collect()
    };
    let photographs = hashes(SampleKind::Photograph, 12);
    let assets = hashes(SampleKind::HighResAsset, 10);

    for (index, photograph) in photographs.iter().enumerate() {
        for other in photographs[index + 1..].iter().chain(&assets) {
            let distance = hamming(*photograph, *other);
            assert!(distance > NEAR_DUPLICATE_DISTANCE, "{distance} bits apart");
        }
    }
}

/// The hash compares one part of a picture with another, so everything without
/// parts would hash alike: a blank page, a black frame, a spacer.
#[test]
fn only_a_picture_with_light_and_shade_has_a_hash() {
    for colour in [[0; 4], [128; 4], [255; 4], [200, 20, 20, 255]] {
        assert_eq!(perceptual_hash(&drawn(64, |_, _| colour)), None);
    }

    let faint = drawn(64, |_, y| {
        let level = shade(100 + y / 4);
        [level, level, level, 255]
    });
    assert!(perceptual_hash(&faint).is_some());
}

#[test]
fn an_artifact_stands_where_the_strongest_fact_about_it_puts_it() {
    let nothing = Capture::default();
    let dated = Capture {
        taken: Some("2009:07:17 19:48:02".to_owned()),
        ..Capture::default()
    };
    let named = Capture {
        make: Some("samsung".to_owned()),
        model: Some("SM-G610M".to_owned()),
        ..dated.clone()
    };

    let smallest_camera_frame = Some((640, 480));
    let a_pixel_less = Some((639, 480));
    let not_decoded = None;
    for (pixels, capture, expected) in [
        (Some((320, 240)), &nothing, Standing::Unremarkable),
        (smallest_camera_frame, &nothing, Standing::PhotographSized),
        (a_pixel_less, &nothing, Standing::Unremarkable),
        (Some((1600, 1200)), &dated, Standing::Dated),
        (Some((1600, 1200)), &named, Standing::CameraNamed),
        (not_decoded, &named, Standing::CameraNamed),
        (not_decoded, &nothing, Standing::Unremarkable),
    ] {
        let evidence = Evidence::new(pixels, capture);
        assert_eq!(standing(&evidence), expected, "{pixels:?}");
    }

    let cached = Evidence {
        same_size_neighbours: Some(51),
        ..Evidence::new(Some((258, 258)), &named)
    };
    assert_eq!(standing(&cached), Standing::CacheNeighbour);
}

/// Weakest first, because a list is sorted by it, and by name in a manifest.
#[test]
fn every_standing_has_its_place_and_survives_being_written() {
    let ladder = [
        Standing::CacheNeighbour,
        Standing::Unremarkable,
        Standing::PhotographSized,
        Standing::Dated,
        Standing::CameraNamed,
    ];
    assert!(ladder.is_sorted());
    for standing in ladder {
        assert_eq!(standing.to_string().parse(), Ok(standing));
    }
    let label_and_no_standing = "photograph";
    label_and_no_standing.parse::<Standing>().unwrap_err();
}

/// Where the thresholds come from: how each feature spreads over samples that
/// the evaluation above never sees.
///
/// `cargo test -p argos_engine --test triage thresholds -- --nocapture` prints
/// the table that a change of a threshold is made from.
mod thresholds {
    use argos_engine::carve::raster::decode_rgba;
    use argos_engine::finding::Format;
    use argos_engine::fixture::images::{SampleKind, png, sample};
    use argos_engine::triage::{
        FLAT_RUN_ASSET_FRACTION, Features, PHOTOGRAPH_MAX_FLAT_RUN, PHOTOGRAPH_MIN_TEXTURE,
        TriageLabel, decide, features,
    };

    const SAMPLES: u64 = 200;

    struct Spread(Vec<f32>);

    impl Spread {
        fn of(measured: &[Features], feature: fn(&Features) -> f32) -> Self {
            let mut values: Vec<f32> = measured.iter().map(feature).collect();
            values.sort_by(f32::total_cmp);
            Self(values)
        }

        fn percentile(&self, percent: usize) -> f32 {
            self.0[(self.0.len() - 1) * percent / 100]
        }

        fn print(&self, kind: SampleKind, feature: &str) {
            let [least, p01, p50, p99, most] =
                [0, 1, 50, 99, 100].map(|percent| self.percentile(percent));
            println!(
                "{:<18} {feature:<8} {least:>7.3} {p01:>7.3} {p50:>7.3} {p99:>7.3} {most:>7.3}",
                kind.name()
            );
        }
    }

    fn measure_every_kind() -> [(SampleKind, Vec<Features>); 7] {
        std::thread::scope(|scope| {
            SampleKind::ALL
                .map(|kind| {
                    let measured = scope.spawn(move || {
                        (0..SAMPLES)
                            .map(|index| features(&sample(kind, 500_000 + index * 13)))
                            .collect()
                    });
                    (kind, measured)
                })
                .map(|(kind, measured)| (kind, measured.join().expect("no panic")))
        })
    }

    #[test]
    fn every_threshold_lies_between_photographs_and_assets() {
        println!(
            "{:<18} {:<8} {:>7} {:>7} {:>7} {:>7} {:>7}",
            "kind", "feature", "least", "p01", "p50", "p99", "most"
        );
        for (kind, measured) in measure_every_kind() {
            let texture = Spread::of(&measured, |of| of.textured_fraction);
            let flat = Spread::of(&measured, |of| of.flat_run_fraction);
            #[expect(
                clippy::cast_precision_loss,
                reason = "at most 256 levels, exact in f32"
            )]
            let luma = Spread::of(&measured, |of| of.distinct_luma as f32);
            texture.print(kind, "texture");
            flat.print(kind, "flat");
            luma.print(kind, "luma");

            if kind.expected_label() == TriageLabel::Photograph {
                assert!(texture.percentile(0) >= PHOTOGRAPH_MIN_TEXTURE);
                assert!(flat.percentile(100) <= PHOTOGRAPH_MAX_FLAT_RUN);
            } else {
                assert!(flat.percentile(0) > FLAT_RUN_ASSET_FRACTION);
            }
        }

        for (width, height) in [(64, 64), (200, 150)] {
            let image = decode_rgba(Format::Png, &png(width, height)).expect("a whole image");
            println!(
                "a drawn {width}x{height} PNG: {:?}, {:?}",
                features(&image),
                decide(&image)
            );
        }
    }
}
