//! What counts as a whole image, what it says of itself, and how far it decodes.
//!
//! That accepted images come back byte for byte is in `pipeline.rs`, and that
//! no input makes these readers panic, hang or outgrow their bounds is in
//! `hostile.rs`.

use std::io::Cursor;

use argos_engine::carve::decode::{self, MAX_RGBA_PIXELS};
use argos_engine::carve::entropy::{self, ScanOutcome, ScanStop};
use argos_engine::carve::{self, Scratch, Verdict, jpeg};
use argos_engine::finding::{ByteOffset, Format};
use argos_engine::fixture::images::{
    Disk, Jpeg, exif_capture, exif_payload, photo_jpeg, photo_jpeg_rgb, photo_jpeg_with_restarts,
    png, png_from_raw, png_reseal, with_u16_be, with_u32_be,
};

const START: ByteOffset = ByteOffset::new(0);

/// What the validator of `format` says of `bytes`.
fn verdict(format: Format, bytes: &[u8]) -> Verdict {
    let (mut src, end) = (Cursor::new(bytes), bytes.len() as u64);
    carve::validate(format, &mut src, START, end, &mut Scratch::new())
        .expect("memory has no bad sectors")
}

/// How far the entropy decoder gets in `bytes`.
fn scan(bytes: &[u8]) -> ScanOutcome {
    let (mut src, end) = (Cursor::new(bytes), bytes.len() as u64);
    entropy::scan(&mut src, START, end, &mut Scratch::new()).expect("memory has no bad sectors")
}

/// Where the first marker whose second byte is `kind` stands.
fn marker(image: &[u8], kind: u8) -> usize {
    image
        .windows(2)
        .position(|pair| pair == [0xFF, kind])
        .expect("the fixture holds this marker")
}

/// A PNG of `rows`, filter bytes included, whose header states another frame.
fn png_stating(width: u32, height: u32, depth: u8, colour: u8, rows: &[u8]) -> Vec<u8> {
    let mut image = png_from_raw(1, 1, rows);
    image[16..20].copy_from_slice(&width.to_be_bytes());
    image[20..24].copy_from_slice(&height.to_be_bytes());
    image[24..26].copy_from_slice(&[depth, colour]);
    png_reseal(&mut image);
    image
}

/// A small photograph whose header states another frame.
fn jpeg_stating(width: u16, height: u16) -> Vec<u8> {
    let photo = photo_jpeg(64, 48, 0xDECD_0001);
    let frame = marker(&photo, 0xC0);
    with_u16_be(&with_u16_be(&photo, frame + 5, height), frame + 7, width)
}

#[test]
fn validator_reports_the_exact_length_despite_trailing_garbage() {
    for (format, image) in [
        (Format::Jpeg, Jpeg::new().build()),
        (Format::Png, png(8, 8)),
    ] {
        let mut followed = image.clone();
        followed.extend_from_slice(&[0x11; 4096]);
        assert_eq!(
            verdict(format, &followed),
            Verdict::Complete {
                length: image.len() as u64,
                thumbnail: None,
            },
            "{format:?}"
        );
    }
}

#[test]
fn truncation_at_every_byte_is_corrupt() {
    for (format, image) in [
        (Format::Jpeg, Jpeg::new().with_entropy_bytes(64).build()),
        (Format::Png, png(8, 8)),
    ] {
        for keep in 0..image.len() {
            let verdict = verdict(format, &image[..keep]);
            assert!(
                matches!(verdict, Verdict::Corrupt { .. }),
                "{format:?} cut at byte {keep}: {verdict:?}"
            );
        }
    }
}

#[test]
fn a_length_that_runs_past_the_image_is_corrupt() {
    for (format, image) in [
        // The length of the APP0 segment.
        (Format::Jpeg, with_u16_be(&Jpeg::new().build(), 4, u16::MAX)),
        // The length of the IHDR chunk, at the most the format allows.
        (Format::Png, with_u32_be(&png(8, 8), 8, 0x7FFF_FFFF)),
    ] {
        let verdict = verdict(format, &image);
        assert!(
            matches!(verdict, Verdict::Corrupt { .. }),
            "{format:?}: {verdict:?}"
        );
    }
}

#[test]
fn a_recovered_image_reports_the_camera_and_the_moment() {
    let image = Jpeg::new()
        .with_capture(
            "NIKON CORPORATION",
            "NIKON D80",
            "2009:07:14 16:22:05",
            (3872, 2592),
        )
        .build();

    let found = jpeg::metadata(&image);

    assert_eq!(found.make.as_deref(), Some("NIKON CORPORATION"));
    assert_eq!(found.model.as_deref(), Some("NIKON D80"));
    assert_eq!(found.taken.as_deref(), Some("2009:07:14 16:22:05"));
    assert_eq!(found.pixels, Some((3872, 2592)));
}

/// The description stands before the picture, so a photograph whose picture was
/// overwritten can still say which one it was.
#[test]
fn a_photograph_that_lost_its_picture_still_says_when_it_was_taken() {
    let image = Jpeg::new()
        .with_capture(
            "Canon",
            "Canon PowerShot A590",
            "2011:12:25 09:03:41",
            (3264, 2448),
        )
        .with_entropy_bytes(8192)
        .build();

    let found = jpeg::metadata(&image[..image.len() / 3]);

    assert_eq!(found.taken.as_deref(), Some("2011:12:25 09:03:41"));
    assert_eq!(found.model.as_deref(), Some("Canon PowerShot A590"));
}

#[test]
fn a_description_whose_offsets_point_outside_it_yields_nothing() {
    let payload = exif_capture("Make", "Model", "2009:01:01 00:00:00", (4, 4));
    // Past "Exif\0\0", the TIFF header states where the first directory is.
    let outside = with_u32_be(&payload, 6 + 4, u32::MAX);

    assert!(!jpeg::exif::metadata(&payload[6..]).is_empty());
    assert!(jpeg::exif::metadata(&outside[6..]).is_empty());
}

#[test]
fn directories_that_point_at_themselves_end_without_an_answer() {
    // The first directory names itself as the next one.
    let thumbnail = Jpeg::new().with_entropy_bytes(64).build();
    let chain = exif_payload(&thumbnail, true);
    assert_eq!(jpeg::exif::thumbnail(&chain[6..]), None);

    // It names itself as the one that holds the moment: the third entry's
    // value, past the prefix, the TIFF header, the count and two entries.
    let mut nested = exif_capture("Make", "Model", "2009:01:01 00:00:00", (4, 4));
    let at = 6 + 8 + 2 + 2 * 12 + 8;
    nested[at..at + 4].copy_from_slice(&8_u32.to_le_bytes());
    assert_eq!(jpeg::exif::metadata(&nested[6..]).taken, None);
}

#[test]
fn a_real_photograph_decodes_to_its_declared_size() {
    let image = decode::decode_rgba(Format::Jpeg, &photo_jpeg(64, 48, 0xDECD_0002))
        .expect("a whole photograph");

    assert_eq!((image.width(), image.height()), (64, 48));
    assert_eq!(image.rgba().len(), 64 * 48 * 4);
}

#[test]
fn every_png_colour_type_decodes_to_the_colours_it_stores() {
    // Two pixels in one row, behind its filter byte.
    let cases: [(u8, u8, &[u8], [u8; 8]); 6] = [
        (0, 8, &[0, 10, 200], [10, 10, 10, 255, 200, 200, 200, 255]),
        (
            4,
            8,
            &[0, 10, 40, 200, 90],
            [10, 10, 10, 40, 200, 200, 200, 90],
        ),
        (2, 8, &[0, 1, 2, 3, 4, 5, 6], [1, 2, 3, 255, 4, 5, 6, 255]),
        (6, 8, &[0, 1, 2, 3, 4, 5, 6, 7, 8], [1, 2, 3, 4, 5, 6, 7, 8]),
        // Of sixteen bits the upper eight are kept.
        (
            0,
            16,
            &[0, 10, 99, 200, 98],
            [10, 10, 10, 255, 200, 200, 200, 255],
        ),
        (
            6,
            16,
            &[0, 1, 91, 2, 92, 3, 93, 4, 94, 5, 95, 6, 96, 7, 97, 8, 98],
            [1, 2, 3, 4, 5, 6, 7, 8],
        ),
    ];
    for (colour, depth, row, expected) in cases {
        let whole = png_stating(2, 1, depth, colour, row);
        let image = decode::decode_rgba(Format::Png, &whole).expect("a whole image");
        assert_eq!(image.rgba(), expected, "colour type {colour}, {depth} bits");

        let short = png_stating(2, 4, depth, colour, row);
        assert_eq!(
            decode::decode_rgba(Format::Png, &short),
            None,
            "colour type {colour}, {depth} bits, with one row of four"
        );
    }
}

#[test]
fn a_frame_is_taken_up_to_the_ceiling_and_refused_past_it() {
    let edge = u16::try_from(MAX_RGBA_PIXELS.isqrt()).expect("an edge a JPEG can state");
    for (width, height, taken) in [
        (edge, edge, true),
        (edge, edge + 1, false),
        (u16::MAX, u16::MAX, false),
        (0, 16, false),
    ] {
        let stated = (u32::from(width), u32::from(height));
        for (format, image) in [
            (Format::Jpeg, jpeg_stating(width, height)),
            (Format::Png, png_stating(stated.0, stated.1, 8, 6, &[])),
        ] {
            assert_eq!(
                decode::dimensions(format, &image),
                taken.then_some(stated),
                "{format:?} of {width}x{height}"
            );
            if !taken {
                assert_eq!(decode::decode_rgba(format, &image), None);
            }
        }
    }
}

/// Refusing a frame is not enough: a decoder that has already made room for it
/// ends the process where that much memory cannot be had.
#[cfg(target_os = "linux")]
#[test]
fn refusing_an_oversized_frame_reserves_no_memory_for_it() {
    /// The most address space this process has held, in kilobytes.
    fn peak() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").expect("Linux describes itself");
        status
            .lines()
            .find_map(|line| line.strip_prefix("VmPeak:"))
            .and_then(|value| value.split_whitespace().next()?.parse().ok())
            .expect("a peak in kilobytes")
    }

    let side = 32768;
    let image = png_stating(side, side, 16, 6, &[]);
    let before = peak();
    assert_eq!(decode::decode_rgba(Format::Png, &image), None);
    let grew = peak() - before;

    // The tests beside this one reserve up to 128 MB each, far from half of the
    // 8 GB this frame would take.
    let frame = u64::from(side) * u64::from(side) * 8 / 1024;
    assert!(grew < frame / 2, "{grew} kB for a frame that was refused");
}

#[test]
fn a_real_photograph_decodes_every_mcu_it_declares() {
    let image = photo_jpeg(320, 240, 0xA1B2_C3D4_E5F6_0718);

    let outcome = scan(&image);

    assert_eq!(outcome.stop, ScanStop::Complete);
    assert!(outcome.is_complete());
    // One component: 40 by 30 blocks of 8 by 8.
    assert_eq!(outcome.mcus_across, 40);
    assert_eq!(outcome.mcus_required, 40 * 30);
    assert_eq!(outcome.mcus_decoded, outcome.mcus_required);
    assert_eq!(outcome.end.get(), image.len() as u64);

    let begins = |unit| {
        let seam = outcome.seam_at(unit);
        (seam.row, seam.column)
    };
    assert_eq!(begins(0), (0, 0));
    assert_eq!(begins(3 * 40 + 7), (3 * 8, 7 * 8));
}

#[test]
fn a_colour_photograph_with_subsampling_decodes_completely() {
    let outcome = scan(&photo_jpeg_rgb(160, 128, 0x0F1E_2D3C_4B5A_6978));

    assert!(outcome.is_complete(), "{outcome:?}");
    // Units of 16 by 16.
    assert_eq!(outcome.mcus_required, 10 * 8);
}

#[test]
fn a_truncated_photograph_is_never_complete_and_reports_how_far_it_got() {
    let image = photo_jpeg(320, 240, 0xA1B2_C3D4_E5F6_0718);

    let outcome = scan(&image[..image.len() / 2]);

    assert_eq!(outcome.stop, ScanStop::Broke);
    assert!(!outcome.is_complete());
    assert!(
        (1..outcome.mcus_required).contains(&outcome.mcus_decoded),
        "{outcome:?}"
    );
}

/// The search ranks what it tries by how far it decodes, so what does not
/// belong to an image must neither complete it nor look like a long stretch of
/// it.
#[test]
fn what_does_not_belong_to_a_photograph_neither_completes_nor_prolongs_it() {
    let image = photo_jpeg(320, 240, 0xA1B2_C3D4_E5F6_0718);
    let noise = Disk::noisy(256 * 1024, 0x1357_9BDF_2468_ACE0).into_bytes();
    let table = marker(&image, 0xDA) + 2;
    let picture = table + usize::from(u16::from_be_bytes([image[table], image[table + 1]]));

    for own in [picture, image.len() / 2] {
        let outcome = scan(&[&image[..own], &noise].concat());
        assert!(!outcome.is_complete(), "{own} own bytes: {outcome:?}");
        assert!(
            outcome.mcus_decoded < outcome.mcus_required,
            "{own} own bytes: {outcome:?}"
        );
    }

    // Noise that merely begins like an image has not even a frame.
    let outcome = scan(&[&[0xFF, 0xD8], noise.as_slice()].concat());
    assert!(!outcome.is_complete(), "{outcome:?}");
}

#[test]
fn restart_markers_out_of_order_break_the_scan() {
    let image = photo_jpeg_with_restarts(256, 128, 0x2468_ACE0_1357_9BDF, 4);
    assert!(scan(&image).is_complete());

    let mut disordered = image.clone();
    disordered[marker(&image, 0xD0) + 1] = 0xD1;

    let outcome = scan(&disordered);
    assert_eq!(outcome.stop, ScanStop::Broke);
    assert!(!outcome.is_complete());
}

/// Any marker may have fill before it, and an erased area reads like nothing
/// else. It counts only when the image goes on behind it.
#[test]
fn fill_belongs_to_an_image_only_when_it_goes_on_behind_it() {
    const FILL: [u8; 5] = [0xFF; 5];
    const INTERVAL: u16 = 128;
    let image = photo_jpeg_with_restarts(256, 128, 0x2468_ACE0_1357_9BDF, INTERVAL);
    let restart = marker(&image, 0xD0);
    let end = image.len() - 2;

    let filled = [
        &image[..restart],
        &FILL,
        &image[restart..end],
        &FILL,
        &image[end..],
    ]
    .concat();
    let outcome = scan(&filled);
    assert!(outcome.is_complete(), "{outcome:?}");
    assert_eq!(outcome.end.get(), filled.len() as u64);

    let half = image.len() / 2;
    let outcome = scan(&[&image[..half], &[0xFF; 4096]].concat());
    assert_eq!(outcome.stop, ScanStop::Broke);
    assert_eq!(outcome.end.get(), half as u64 + 2, "the marker it leads to");

    // What follows the restart marker breaks it, and not by a marker.
    let foreign = Disk::noisy(4096, 0x1357_9BDF_2468_ACE0).into_bytes();
    let foreign: Vec<u8> = foreign.iter().map(|byte| byte & 0x7F).collect();
    let [bare, filled] = [&[][..], &FILL].map(|fill| {
        let begins = [&image[..restart], fill, &image[restart..restart + 2]].concat();
        scan(&[&begins, foreign.as_slice()].concat())
    });
    assert_eq!(bare.mcus_decoded / u32::from(INTERVAL), 1, "{bare:?}");
    assert_eq!(filled.end.get(), bare.end.get() + FILL.len() as u64);
}

/// "This cannot be checked" and "this is not an image" are different answers.
#[test]
fn a_progressive_frame_is_reported_unsupported_not_guessed_at() {
    let mut image = photo_jpeg(64, 64, 0xDEAD_BEEF_CAFE_F00D);
    let frame = marker(&image, 0xC0);
    image[frame + 1] = 0xC2;

    assert_eq!(scan(&image).stop, ScanStop::Unsupported);
}

/// Everything the entropy decoder reports, held to a recording.
///
/// Reassembly believes this decoder, so a faster one has to give the same
/// answer for every input and in every field. The recording covers whole
/// photographs, cut ones, single damaged bytes, one photograph continued by
/// another and noise behind a real header, through both ways in: a whole scan
/// and the resumed one a search runs for each hypothesis.
///
/// `UPDATE_GOLDEN=1 cargo test -p argos_engine --test carve` records it again.
/// That is for a deliberate change of what the decoder reports, never for
/// making this test pass.
mod recording {
    use std::fmt::Write as _;
    use std::io::Cursor;

    use argos_engine::carve::Scratch;
    use argos_engine::carve::entropy::{self, ScanOutcome};
    use argos_engine::fixture::images::{
        Disk, photo_jpeg, photo_jpeg_quality, photo_jpeg_rgb, photo_jpeg_with_restarts, truncated,
        with_flipped_byte,
    };

    use super::START;

    const RECORDED: &str = include_str!("entropy.golden");

    fn corpus() -> Vec<(String, Vec<u8>)> {
        let mut cases = vec![
            (
                "luma-640x480".to_owned(),
                photo_jpeg(640, 480, 0x1111_0000_0000_0001),
            ),
            (
                "luma-97x61-odd".to_owned(),
                photo_jpeg(97, 61, 0x1111_0000_0000_0002),
            ),
            (
                "rgb-96x64".to_owned(),
                photo_jpeg_rgb(96, 64, 0x1111_0000_0000_0003),
            ),
            (
                "restarts-320x240".to_owned(),
                photo_jpeg_with_restarts(320, 240, 0x1111_0000_0000_0004, 2),
            ),
            (
                "quality-30".to_owned(),
                photo_jpeg_quality(160, 120, 0x1111_0000_0000_0005, 30),
            ),
            (
                "quality-98".to_owned(),
                photo_jpeg_quality(160, 120, 0x1111_0000_0000_0006, 98),
            ),
        ];

        let whole = photo_jpeg(256, 192, 0x2222_0000_0000_0001);
        for eighths in [1, 2, 3, 7] {
            let cut = truncated(&whole, whole.len() * eighths / 8);
            cases.push((format!("truncated-{eighths}-8"), cut));
        }
        for percent in [55, 70, 85] {
            let damaged = with_flipped_byte(&whole, whole.len() * percent / 100);
            cases.push((format!("flipped-at-{percent}pc"), damaged));
        }

        let head = &whole[..whole.len() / 3];
        let sibling = photo_jpeg(256, 192, 0x2222_0000_0000_0002);
        cases.push((
            "spliced-onto-a-sibling".to_owned(),
            [head, &sibling[head.len()..]].concat(),
        ));
        let noise = Disk::noisy(1 << 15, 0x3333_0000_0000_0001).into_bytes();
        cases.push(("header-then-noise".to_owned(), [head, &noise].concat()));
        cases.push((
            "pure-noise".to_owned(),
            Disk::noisy(1 << 12, 0x3333_0000_0000_0002).into_bytes(),
        ));
        cases.push(("empty".to_owned(), Vec::new()));
        cases
    }

    /// Every field by name, so a difference says which one moved.
    fn render(outcome: &ScanOutcome) -> String {
        let mut line = format!(
            "decoded={} required={} across={} rows={} {}x{} end={} settled={} stop={:?} seams={}",
            outcome.mcus_decoded,
            outcome.mcus_required,
            outcome.mcus_across,
            outcome.mcu_rows,
            outcome.width,
            outcome.height,
            outcome.end.get(),
            outcome.settled.get(),
            outcome.stop,
            outcome.seams,
        );
        for mcu in &outcome.seam_mcus[..outcome.seams] {
            let _ = write!(line, " {mcu}");
        }
        line
    }

    fn observe() -> Vec<String> {
        const MEMORY: &str = "memory has no bad sectors";
        let mut lines = Vec::new();
        let scratch = &mut Scratch::new();

        for (name, image) in corpus() {
            let src = &mut Cursor::new(&image);
            let end = image.len() as u64;

            let whole = entropy::scan(src, START, end, scratch).expect(MEMORY);
            lines.push(format!("{name}\tscan\t{}", render(&whole)));

            // With the splices a reassembly would ask about.
            let mut splices = vec![end / 4, end / 3, end / 2];
            splices.retain(|at| *at > 0);
            let watched = entropy::scan_watching(src, START, end, &splices, scratch).expect(MEMORY);
            lines.push(format!("{name}\twatched\t{}", render(&watched)));

            for part in [4, 2] {
                let resumed = entropy::resume_at(src, START, end / part, scratch).expect(MEMORY);
                let Some(resume) = resumed else {
                    lines.push(format!("{name}\tresume/{part}\tnone"));
                    continue;
                };
                let from = resume.replay_from().get();
                lines.push(format!(
                    "{name}\tresume/{part}\treplay_from={from} decoded={} required={} {:?}",
                    resume.mcus_decoded(),
                    resume.mcus_required(),
                    resume.dimensions(),
                ));

                let rest = &image[usize::try_from(from).expect("inside the image")..];
                let length = rest.len() as u64;
                let (continued, _) =
                    entropy::scan_resumed(&resume, &mut Cursor::new(rest), length, scratch)
                        .expect(MEMORY);
                assert_eq!(
                    (continued.mcus_decoded, continued.stop),
                    (whole.mcus_decoded, whole.stop),
                    "{name} goes on from {from} as it would from the start"
                );
                lines.push(format!("{name}\tcontinued/{part}\t{}", render(&continued)));
            }
        }
        lines
    }

    #[test]
    fn the_entropy_decoder_reports_exactly_what_it_reported_before() {
        let observed = observe();
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/entropy.golden");
            std::fs::write(path, observed.join("\n") + "\n").expect("a file to record into");
            return;
        }

        let recorded: Vec<&str> = RECORDED.lines().collect();
        for (was, now) in recorded.iter().zip(&observed) {
            assert_eq!(was, now, "the decoder answers differently");
        }
        assert_eq!(recorded.len(), observed.len(), "the inputs changed");
    }
}
