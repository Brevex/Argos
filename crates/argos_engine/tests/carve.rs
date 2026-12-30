//! What counts as a whole image, what it says of itself, and how far it decodes.
//!
//! That accepted images come back byte for byte is in `pipeline.rs`, and that
//! no input makes these readers panic, hang or outgrow their bounds is in
//! `hostile.rs`.

use std::io::Cursor;

use argos_engine::carve::entropy::{self, ScanOutcome, ScanStop};
use argos_engine::carve::raster::{self, MAX_RGBA_PIXELS};
use argos_engine::carve::{
    self, BLOCK_BYTES as BLOCK, BlockMap, BrokenImage, Detector, Scratch, Verdict, jpeg,
};
use argos_engine::finding::{ByteOffset, Format};
use argos_engine::fixture::images::{
    Disk, Jpeg, exif_capture, exif_payload, flat_jpeg, idat_payload_offset, photo_jpeg,
    photo_jpeg_non_interleaved, photo_jpeg_rgb, photo_jpeg_with_restarts, photo_png, png,
    png_from_scanlines, update_png_checksums, with_appended_images,
};
use argos_engine::fixture::{NO_BAD_SECTORS, ReadCounter, with_bytes};

const START: ByteOffset = ByteOffset::new(0);

/// What the validator of `format` says of the image at `start` in `bytes`.
fn verdict_at(format: Format, bytes: &[u8], start: usize) -> Verdict {
    let (mut src, end) = (Cursor::new(bytes), bytes.len() as u64);
    let start = ByteOffset::new(start as u64);
    carve::validate(format, &mut src, start, end, &mut Scratch::new()).expect(NO_BAD_SECTORS)
}

/// What the validator of `format` says of `bytes`.
fn verdict(format: Format, bytes: &[u8]) -> Verdict {
    verdict_at(format, bytes, 0)
}

/// Where the image `bytes` begin with breaks off.
fn broken(bytes: &[u8]) -> BrokenImage {
    broken_at(bytes, 0)
}

/// Where the image that begins at `start` breaks off.
fn broken_at(bytes: &[u8], start: usize) -> BrokenImage {
    let format = carve::identify(&bytes[start..]).expect("the beginning of an image");
    match verdict_at(format, bytes, start) {
        Verdict::Broken(broken) => broken,
        verdict => panic!("it does not break off: {verdict:?}"),
    }
}

/// How far the entropy decoder gets in `bytes`.
fn scan(bytes: &[u8]) -> ScanOutcome {
    let (mut src, end) = (Cursor::new(bytes), bytes.len() as u64);
    entropy::scan(&mut src, START, end, &mut Scratch::new()).expect(NO_BAD_SECTORS)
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
    let mut image = png_from_scanlines(1, 1, rows);
    image[16..20].copy_from_slice(&width.to_be_bytes());
    image[20..24].copy_from_slice(&height.to_be_bytes());
    image[24..26].copy_from_slice(&[depth, colour]);
    update_png_checksums(&mut image);
    image
}

/// A small photograph whose header states another frame.
fn jpeg_stating(width: u16, height: u16) -> Vec<u8> {
    let photo = photo_jpeg(64, 48, 0xDECD_0001);
    let frame = marker(&photo, 0xC0);
    with_bytes(
        &with_bytes(&photo, frame + 5, &height.to_be_bytes()),
        frame + 7,
        &width.to_be_bytes(),
    )
}

/// A smooth part of a picture can go on for blocks without the byte that data of
/// a JPEG is known by. Nothing but its place says what such a block is.
#[test]
fn a_block_that_could_be_smooth_counts_beside_the_data_of_a_picture() {
    const SMOOTH_REACH: usize = 64;
    let smooth = |blocks: usize, seed| -> Vec<u8> {
        let noise = Disk::noisy(blocks * BLOCK, seed).into_bytes();
        noise.into_iter().map(|byte| byte.min(0xFE)).collect()
    };
    let photo = photo_jpeg(1024, 768, 0x51ED_5300);
    let data = &photo[2 * BLOCK..][..4 * BLOCK];
    let medium = Disk::noisy(400 * BLOCK, 0x51ED_5302)
        .with(10 * BLOCK, &smooth(5, 1))
        .with(100 * BLOCK, &smooth(3, 2))
        .with(103 * BLOCK, data)
        .with(107 * BLOCK, &smooth(SMOOTH_REACH + 9, 3))
        .into_bytes();
    let mut surface = BlockMap::default();
    surface.add_window(&medium, START);
    surface.normalize();
    let [run] = surface.jpeg[..] else {
        panic!("{:?}", surface.jpeg);
    };
    let block = |at: usize| (at * BLOCK) as u64;
    assert_eq!(
        (run.start.get(), run.len),
        (block(100), block(3 + 4 + SMOOTH_REACH))
    );
}

/// What lies behind the end of an image in its last block is no part of it, and
/// can look like anything.
#[test]
fn the_block_that_an_image_ends_in_holds_data_of_it() {
    let photo = photo_jpeg(1024, 768, 0x51ED_5301);
    let last = photo.len() / BLOCK * BLOCK;
    assert!(photo.len() - last > BLOCK / 4, "enough to tell by");
    let noise = Disk::noisy(BLOCK, 0x51ED_5303).into_bytes();
    let holds = |end: &[u8], behind: &[u8]| {
        let block = [end, &behind[end.len()..]].concat();
        let mut surface = BlockMap::default();
        surface.add_window(&block, START);
        !surface.jpeg.is_empty()
    };
    let end = &photo[last..];
    let without_end_marker = &end[..end.len() - 2];
    assert!(holds(end, &[0x00; BLOCK]) && holds(end, &[0xFF; BLOCK]) && holds(end, &noise));
    assert!(!holds(without_end_marker, &noise));
}

#[test]
fn a_jpeg_begins_with_a_marker_that_a_segment_follows() {
    let hits = |bytes: &[u8]| {
        let mut hits = Vec::new();
        assert!(Detector::new().find_signatures(bytes, START, usize::MAX, &mut hits));
        hits.iter().map(|hit| hit.offset.get()).collect::<Vec<_>>()
    };
    let segments_and_fill = [0xE0, 0xEF, 0xC4, 0xDB, 0xDD, 0xC0, 0xC2, 0xFE, 0xFF];
    let without_segment = [0x00, 0x01, 0x4A, 0xBF, 0xD0, 0xD7, 0xD8, 0xD9];
    for code in segments_and_fill {
        let bytes = [0xFF, 0xD8, 0xFF, code, 0, 16, 0, 0];
        assert_eq!(carve::identify(&bytes), Some(Format::Jpeg), "{code:#x}");
        assert_eq!(hits(&bytes), [0], "{code:#x}");
    }
    for code in without_segment {
        let bytes = [0xFF, 0xD8, 0xFF, code, 0, 16, 0, 0];
        assert_eq!(carve::identify(&bytes), None, "{code:#x}");
        assert!(hits(&bytes).is_empty(), "{code:#x}");
    }
    let cut_by_the_window = [0, 0xFF, 0xD8, 0xFF];
    assert_eq!(hits(&cut_by_the_window), [1]);

    let photo = photo_jpeg(64, 48, 0xDECD_0002);
    let whole = (0..=0xFF).filter(|&code| {
        let (start, rest) = photo.split_at(2);
        let image = [start, &[0xFF, code, 0, 4, 0, 0], rest].concat();
        let is_whole = matches!(verdict(Format::Jpeg, &image), Verdict::Whole(_));
        assert!(!is_whole || !hits(&image).is_empty(), "{code:#x}");
        is_whole
    });
    assert!(whole.count() > 16, "application data and more");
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
            Verdict::Whole(image.len() as u64),
            "{format:?}"
        );
    }
}

/// Behind a cut there is nothing until a part of the picture is there, and from
/// then on its beginning.
#[test]
fn an_image_cut_at_any_byte_is_not_whole() {
    for (format, image) in [
        (Format::Jpeg, Jpeg::new().with_entropy_bytes(64).build()),
        (Format::Png, png(8, 8)),
    ] {
        let mut has_begun = false;
        for keep in 0..image.len() {
            match verdict(format, &image[..keep]) {
                Verdict::Broken(broken) => {
                    has_begun = true;
                    assert!(broken.break_at.get() <= keep as u64, "{keep}: {broken:?}");
                    assert!(broken.decoded_end <= broken.break_at, "{keep}: {broken:?}");
                }
                verdict => assert_eq!(
                    (verdict, has_begun),
                    (Verdict::NotAnImage, false),
                    "{format:?} cut at byte {keep}"
                ),
            }
        }
        assert!(has_begun, "{format:?}");
    }
}

/// The last bytes can make more than what is taken from the inflater at a time.
#[test]
fn a_png_is_whole_however_much_its_last_bytes_inflate_to() {
    let row = 300 * 3 + 1;
    let mut compressible = Disk::noisy(120 * row, 0xA1B2_C3D4).into_bytes();
    for byte in &mut compressible {
        *byte &= 0x3F;
    }
    for flat in (0..200).step_by(10) {
        let raw = [compressible.clone(), vec![0; flat * row]].concat();
        let rows = u32::try_from(120 + flat).expect("a few hundred");
        let image = png_from_scanlines(300, rows, &raw);
        let whole = Verdict::Whole(image.len() as u64);
        assert_eq!(verdict(Format::Png, &image), whole, "{flat} flat rows");
    }
}

/// All of its checksums are right, and it is still no PNG.
#[test]
fn a_png_breaks_off_at_a_chunk_that_the_format_does_not_allow() {
    let image = photo_png(120, 90, 0xA1B2_C3D5, 4 << 10);
    let first = idat_payload_offset(&image) - 8;
    let (second, last) = (first + (4 << 10) + 12, image.len() - 12);
    let chunk = |name: &[u8; 4], data: &[u8]| {
        let length = u32::try_from(data.len()).expect("a short chunk");
        [&length.to_be_bytes(), &name[..], data, &[0; 4]].concat()
    };
    for (what, at, replaced, new) in [
        ("an end with data", last, 12, chunk(b"IEND", b"data")),
        ("a name with a digit", last, 0, chunk(b"t3xt", b"")),
        ("data behind another chunk", second, 0, chunk(b"tEXt", b"")),
        (
            "data behind the end of its stream",
            last,
            0,
            chunk(b"IDAT", b"data"),
        ),
    ] {
        let mut wrong = image.clone();
        wrong.splice(at..at + replaced, new);
        update_png_checksums(&mut wrong);
        assert!(broken(&wrong).break_at.get() > at as u64, "{what}");
    }
}

/// The checksum of a chunk does not tell where in it the damage is. What comes
/// before the chunk is right, and nothing behind it was looked at.
#[test]
fn a_png_breaks_off_inside_the_first_chunk_that_does_not_add_up() {
    let chunk = 8 << 10;
    let image = photo_png(300, 200, 0xA1B2_C3D4, chunk);
    let first = idat_payload_offset(&image) - 8;
    for (index, at) in [(0, 40), (1, 0), (3, chunk - 1)] {
        let begins = first + index * (chunk + 12);
        let damaged_at = begins + 8 + at;
        let broken = broken(&with_bytes(&image, damaged_at, &[!image[damaged_at]]));

        assert_eq!(broken.decoded_end.get(), begins as u64, "{broken:?}");
        let inside = damaged_at as u64..=(begins + chunk + 12) as u64;
        assert!(inside.contains(&broken.break_at.get()), "{broken:?}");
    }
}

#[test]
fn a_header_whose_length_runs_past_the_image_begins_nothing() {
    const APP0_LENGTH_AT: usize = 4;
    const IHDR_LENGTH_AT: usize = 8;
    let longest_chunk = 0x7FFF_FFFF_u32.to_be_bytes();
    let jpeg = with_bytes(&Jpeg::new().build(), APP0_LENGTH_AT, &[0xFF; 2]);
    let png = with_bytes(&png(8, 8), IHDR_LENGTH_AT, &longest_chunk);
    for (format, image) in [(Format::Jpeg, jpeg), (Format::Png, png)] {
        assert_eq!(verdict(format, &image), Verdict::NotAnImage, "{format:?}");
    }
}

#[test]
fn a_frame_that_no_decoder_opens_begins_nothing() {
    let photo = photo_jpeg(64, 48, 0xDECD_0003);
    let frame = marker(&photo, 0xC0);
    let stating = |(code, sample_bits, quantization_table): (u8, u8, u8)| {
        let mut image = photo.clone();
        image[frame + 1] = code;
        image[frame + 4] = sample_bits;
        image[frame + 12] = quantization_table;
        verdict(Format::Jpeg, &image)
    };
    let whole = Verdict::Whole(photo.len() as u64);
    for stated in [(0xC0, 8, 0), (0xC1, 8, 0), (0xC1, 12, 0), (0xC0, 8, 3)] {
        assert_eq!(stating(stated), whole, "{stated:?}");
    }
    for stated in [
        (0xC0, 0, 0),
        (0xC0, 1, 0),
        (0xC0, 12, 0),
        (0xC1, 10, 0),
        (0xC1, 16, 0),
        (0xC0, 8, 4),
        (0xC1, 8, 0x5E),
    ] {
        assert_eq!(stating(stated), Verdict::NotAnImage, "{stated:?}");
    }
}

/// What lies between two pieces of a photograph can decode as a part of it:
/// zeros are flat blocks, and one camera writes all its pictures in one code.
#[test]
fn a_photograph_with_something_else_in_its_middle_is_not_whole() {
    let photo = photo_jpeg(640, 480, 0xA1B2_C3D4_E5F6_0718);
    let other = photo_jpeg(640, 480, 0x0F1E_2D3C_4B5A_6978);
    let text = b"What lies between two pieces of a photograph. ".repeat(100);
    for split in [2 * BLOCK, 5 * BLOCK, 9 * BLOCK] {
        let parted_by =
            |between: &[u8]| broken(&[&photo[..split], between, &photo[split..]].concat());
        let split_at = split as u64;
        for between in [&text[..BLOCK], &other[split..split + BLOCK]] {
            let broken = parted_by(between);
            assert!(broken.break_at.get() >= split_at, "{split}: {broken:?}");
        }
        for never_written_or_erased in [0x00, 0xF6, 0xFF] {
            let broken = parted_by(&[never_written_or_erased; BLOCK]);
            assert_eq!(broken.break_at.get(), split_at, "{broken:?}");
            assert!(broken.decoded_end <= broken.break_at, "{broken:?}");
            assert!(broken.decoded_mcus < broken.required_mcus, "{broken:?}");
        }
    }
}

/// The picture need not begin where a sector does, but what was never written
/// does.
#[test]
fn a_piece_ends_before_the_first_sector_that_was_never_written() {
    let photo = photo_jpeg(640, 480, 0xA1B2_C3D4_E5F6_0718);
    let before = [0x11; 100];
    for gap in (1024..32 * 1024).step_by(512) {
        let (first, second) = photo.split_at(gap - before.len());
        let medium = [&before[..], first, &[0; 512], second].concat();
        let broken = broken_at(&medium, before.len());
        assert_eq!(broken.break_at.get(), gap as u64);
    }
}

/// A picture without any detail is a long row of zeros itself. On the medium
/// that can begin where a sector does, as a gap would.
#[test]
fn a_flat_picture_is_whole_wherever_it_lies() {
    let image = flat_jpeg(1024, 1024);
    for at in 0..512 {
        let medium = [&[0x11; 512][..at], &image].concat();
        let whole = Verdict::Whole(image.len() as u64);
        assert_eq!(verdict_at(Format::Jpeg, &medium, at), whole, "at byte {at}");
    }
}

/// Zeros that began before their sector did are the picture's own, and so are
/// those that fill its header.
#[test]
fn the_zeros_of_a_picture_do_not_end_it() {
    let assert_read_to_its_cut_end = |image: &[u8], at: usize| {
        let medium = [&[0x11; 512][..at], &image[..image.len() - 100]].concat();
        let broken = broken_at(&medium, at);
        assert_eq!(broken.break_at.get(), medium.len() as u64, "at byte {at}");
    };
    let flat = flat_jpeg(1024, 1024);
    let zeros = flat.windows(1024).position(|bytes| bytes == [0; 1024]);
    let zeros_at = zeros.expect("a row of zeros");
    let zeros_begin_amid_a_sector = (256 + 512 - zeros_at % 512) % 512;
    assert_read_to_its_cut_end(&flat, zeros_begin_amid_a_sector);

    let zeros_in_the_header = Jpeg::new().with_exif_thumbnail(&[0; 2048]).build();
    for at in 0..512 {
        assert_read_to_its_cut_end(&zeros_in_the_header, at);
    }
}

/// An erased area reads as fill before a marker, for as long as it goes on.
#[test]
fn an_erased_area_is_not_read_to_its_end() {
    let photo = photo_jpeg(320, 240, 0xA1B2_C3D4_E5F6_0718);
    let mut medium = photo[..4096].to_vec();
    medium.resize(8 << 20, 0xFF);
    let end = medium.len() as u64;
    let counter = ReadCounter::default();
    let mut src = counter.counting(Cursor::new(medium));

    let verdict = jpeg::validate(&mut src, START, end, &mut Scratch::new());

    assert!(matches!(verdict, Ok(Verdict::Broken(_))), "{verdict:?}");
    assert!(counter.bytes() < 64 * 1024, "{counter:?}");
}

/// Encoders leave a few bytes between the picture and its end, and decoders pass
/// over them.
#[test]
fn a_picture_may_have_a_few_bytes_in_front_of_its_end() {
    let image = photo_jpeg_with_restarts(256, 128, 0x2468_ACE0_1357_9BDF, 4);
    let end = image.len() - 2;
    for (what, bytes, is_whole) in [
        ("a zero", &[0][..], true),
        ("a last restart marker", &[0xFF, 0xD3], true),
        ("a comment", &[0xFF, 0xFE, 0, 5, b'a', b'b', b'c'], true),
        ("as many as may be", &[0x5A; 64 - 2], true),
        ("a sector", &[0x5A; 512], false),
    ] {
        let padded = [&image[..end], bytes, &image[end..]].concat();
        if is_whole {
            let whole = Verdict::Whole(padded.len() as u64);
            assert_eq!(verdict(Format::Jpeg, &padded), whole, "{what}");
        } else {
            let broken = broken(&padded);
            assert_eq!(
                broken.decoded_mcus, broken.required_mcus,
                "{what}: {broken:?}"
            );
        }
    }
}

/// Of these only the markers can be checked, up to the end of the image.
#[test]
fn a_picture_the_decoder_does_not_know_is_judged_by_its_markers() {
    let photo = photo_jpeg(64, 64, 0xDEAD_BEEF_CAFE_F00D);
    let as_frame = |code: u8| with_bytes(&photo, marker(&photo, 0xC0) + 1, &[code]);

    for (what, image) in [
        ("progressive", as_frame(0xC2)),
        ("arithmetic", as_frame(0xC9)),
        ("without tables", Jpeg::new().without_tables().build()),
        (
            "a scan for each colour",
            photo_jpeg_non_interleaved(64, 64, 0xDEAD_BEEF_CAFE_F00D),
        ),
    ] {
        assert_eq!(scan(&image).stop, ScanStop::Unsupported, "{what}");
        let whole = Verdict::Whole(image.len() as u64);
        assert_eq!(verdict(Format::Jpeg, &image), whole, "{what}");

        let cut = &image[..image.len() - 2];
        assert_eq!(
            verdict(Format::Jpeg, cut),
            Verdict::NotAnImage,
            "{what}, cut"
        );
        let middle = image.len() * 3 / 4;
        let restart = [&image[..middle], &[0xFF, 0xD0], &image[middle..]].concat();
        assert_eq!(
            verdict(Format::Jpeg, &restart),
            Verdict::NotAnImage,
            "{what}"
        );
    }
}

#[test]
fn restart_markers_of_a_progressive_picture_have_to_be_in_order() {
    let restarted = photo_jpeg_with_restarts(256, 128, 0x2468_ACE0_1357_9BDF, 4);
    let in_order = with_bytes(&restarted, marker(&restarted, 0xC0) + 1, &[0xC2]);
    let whole = Verdict::Whole(in_order.len() as u64);
    assert_eq!(verdict(Format::Jpeg, &in_order), whole);
    let mut one_missing = in_order.clone();
    let third = marker(&one_missing, 0xD2);
    one_missing.drain(third..third + 2);
    assert_eq!(verdict(Format::Jpeg, &one_missing), Verdict::NotAnImage);
}

/// The three last bytes of the scan header mean something in progressive frames
/// alone, and some encoders write anything there.
#[test]
fn what_a_scan_header_says_of_a_progressive_frame_is_passed_over() {
    let photo = photo_jpeg(64, 64, 0xDEAD_BEEF_CAFE_F00D);
    let photo = with_bytes(&photo, marker(&photo, 0xDA) + 7, &[0; 3]);

    let whole = Verdict::Whole(photo.len() as u64);
    assert_eq!(verdict(Format::Jpeg, &photo), whole);
}

#[test]
fn a_thumbnail_is_found_as_long_as_it_is_whole_itself() {
    let thumbnail = Jpeg::new().with_entropy_bytes(256).build();
    let image = Jpeg::new().with_exif_thumbnail(&thumbnail).build();
    let find = |bytes: &[u8]| {
        let end = bytes.len() as u64;
        jpeg::thumbnail(&mut Cursor::new(bytes), START, end, &mut Scratch::new())
            .expect(NO_BAD_SECTORS)
    };

    let found = find(&image).expect("the image carries one");
    let at = usize::try_from(found.start.get()).expect("inside the image");
    assert_eq!(found.len, thumbnail.len() as u64);
    assert!(image[at..].starts_with(&thumbnail));

    let end = at + thumbnail.len();
    assert_eq!(find(&image[..end - 1]), None);
    let mut overwritten = image.clone();
    overwritten[image.len() - 512..].fill(0);
    assert_eq!(find(&overwritten), Some(found));
    overwritten[at + thumbnail.len() / 2..end].fill(0);
    assert_eq!(find(&overwritten), None);
}

#[test]
fn the_images_that_follow_one_are_where_its_index_says() {
    let listed_by = |bytes: &[u8], start: usize| {
        let (mut src, end) = (Cursor::new(bytes), bytes.len() as u64);
        let start = ByteOffset::new(start as u64);
        jpeg::appended_images(&mut src, start, end, &mut Scratch::new()).expect(NO_BAD_SECTORS)
    };
    let (photo, preview) = (photo_jpeg(320, 240, 0xA1B2_C3D4), png(8, 8));
    let file = with_appended_images(&photo, &[&preview; 2], 4096);
    let last = (file.len() - preview.len()) as u64;
    let places = [last - 4096, last];

    let file_at_700 = [&[0x11; 700][..], &file].concat();
    assert_eq!(listed_by(&file, 0), places);
    assert_eq!(listed_by(&file_at_700, 700), places);
    assert_eq!(listed_by(&photo, 0), [0_u64; 0]);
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
    const FIRST_DIRECTORY_FIELD: usize = 6 + 4;
    let payload = exif_capture("Make", "Model", "2009:01:01 00:00:00", (4, 4));
    let outside = with_bytes(&payload, FIRST_DIRECTORY_FIELD, &u32::MAX.to_be_bytes());

    assert!(!jpeg::exif::metadata(&payload[6..]).is_empty());
    assert!(jpeg::exif::metadata(&outside[6..]).is_empty());
}

/// Programs that turn a photograph can leave its thumbnail where it was and state
/// nothing of it.
#[test]
fn a_thumbnail_that_no_directory_states_is_found_where_it_lies() {
    let thumbnail = Jpeg::new().with_entropy_bytes(64).build();
    let [stated, not_stated] = [false, true].map(|cyclic| exif_payload(&thumbnail, cyclic));
    for payload in [stated, not_stated] {
        let found = jpeg::exif::thumbnail(&payload[6..]).expect("a thumbnail");
        assert_eq!(payload[6..][found], thumbnail);
    }
}

#[test]
fn directories_that_point_at_themselves_end_without_an_answer() {
    const FIRST_DIRECTORY_AT: u32 = 8;
    const CAPTURE_DIRECTORY_FIELD: usize = 6 + 8 + 2 + 2 * 12 + 8;
    let names_itself_as_the_next = exif_payload(&[0; 64], true);
    let found = jpeg::exif::thumbnail(&names_itself_as_the_next[6..]);
    assert_eq!(found, None);

    let names_itself_as_the_capture = with_bytes(
        &exif_capture("Make", "Model", "2009:01:01 00:00:00", (4, 4)),
        CAPTURE_DIRECTORY_FIELD,
        &FIRST_DIRECTORY_AT.to_le_bytes(),
    );
    let found = jpeg::exif::metadata(&names_itself_as_the_capture[6..]);
    assert_eq!(found.taken, None);
}

#[test]
fn a_real_photograph_decodes_to_its_declared_size() {
    let image = raster::decode_rgba(Format::Jpeg, &photo_jpeg(64, 48, 0xDECD_0002))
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
        let image = raster::decode_rgba(Format::Png, &whole).expect("a whole image");
        assert_eq!(image.rgba(), expected, "colour type {colour}, {depth} bits");

        let lacking_three_of_four_rows = png_stating(2, 4, depth, colour, row);
        if let Some(image) = raster::decode_rgba(Format::Png, &lacking_three_of_four_rows) {
            let (held, lacking) = image.rgba().split_at(expected.len());
            assert_eq!(held, expected, "colour type {colour}, {depth} bits");
            let mut lacking = lacking.as_chunks::<4>().0.iter();
            assert!(
                lacking.all(|[r, g, b, _]| [r, g, b] == [&0; 3]),
                "colour type {colour}, {depth} bits, with one row of four"
            );
        }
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
                raster::dimensions(format, &image),
                taken.then_some(stated),
                "{format:?} of {width}x{height}"
            );
            if !taken {
                assert_eq!(raster::decode_rgba(format, &image), None);
            }
        }
    }
}

/// Refusing a frame is not enough: a decoder that has already made room for it
/// ends the process where that much memory cannot be had.
#[cfg(target_os = "linux")]
#[test]
fn refusing_an_oversized_frame_reserves_no_memory_for_it() {
    fn peak_address_space_kib() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").expect("Linux describes itself");
        status
            .lines()
            .find_map(|line| line.strip_prefix("VmPeak:"))
            .and_then(|value| value.split_whitespace().next()?.parse().ok())
            .expect("a peak in kilobytes")
    }

    let side = 32768;
    let image = png_stating(side, side, 16, 6, &[]);
    let before = peak_address_space_kib();
    assert_eq!(raster::decode_rgba(Format::Png, &image), None);
    let grew = peak_address_space_kib() - before;

    let frame_kib = u64::from(side) * u64::from(side) * 8 / 1024;
    assert!(
        grew < frame_kib / 2,
        "{grew} KiB for a frame that was refused"
    );
}

#[test]
fn a_real_photograph_decodes_every_mcu_it_declares() {
    let image = photo_jpeg(320, 240, 0xA1B2_C3D4_E5F6_0718);

    let outcome = scan(&image);

    assert_eq!(outcome.stop, ScanStop::Complete);
    assert!(outcome.is_complete());
    assert_eq!(outcome.mcus_per_row, 40);
    assert_eq!(outcome.mcus_required, 40 * 30);
    assert_eq!(outcome.mcus_decoded, outcome.mcus_required);
    assert_eq!(outcome.end.get(), image.len() as u64);

    assert_eq!((outcome.mcu_width, outcome.mcu_height), (8, 8));
}

#[test]
fn a_colour_photograph_with_subsampling_decodes_completely() {
    let outcome = scan(&photo_jpeg_rgb(160, 128, 0x0F1E_2D3C_4B5A_6978));

    assert!(outcome.is_complete(), "{outcome:?}");
    assert_eq!((outcome.mcu_width, outcome.mcu_height), (16, 16));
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

    let without_a_frame = [&[0xFF, 0xD8], noise.as_slice()].concat();
    let outcome = scan(&without_a_frame);
    assert!(!outcome.is_complete(), "{outcome:?}");
}

#[test]
fn restart_markers_out_of_order_break_the_scan() {
    let image = photo_jpeg_with_restarts(256, 128, 0x2468_ACE0_1357_9BDF, 4);
    assert!(scan(&image).is_complete());

    let disordered = with_bytes(&image, marker(&image, 0xD0) + 1, &[0xD1]);

    let outcome = scan(&disordered);
    assert_eq!(outcome.stop, ScanStop::Broke);
    assert!(!outcome.is_complete());
}

/// What was written over the middle of a photograph can decode as a few units more
/// than were there. Where the picture ends in a plain bar, they take no more room than
/// some encoders leave in front of the end.
#[test]
fn an_image_that_goes_on_behind_its_last_unit_is_not_whole() {
    let whole = flat_jpeg(64, 80);
    let verdict = verdict(Format::Jpeg, &whole);
    assert_eq!(verdict, Verdict::Whole(whole.len() as u64));
    let height_at = marker(&whole, 0xC0) + 5;
    let one_row_of_units_less = 72_u16.to_be_bytes();
    let image = with_bytes(&whole, height_at, &one_row_of_units_less);

    let outcome = scan(&image);
    assert_eq!(outcome.stop, ScanStop::Long);
    assert!(!outcome.is_complete());
    assert_eq!(outcome.mcus_decoded, outcome.mcus_required);
    assert!(outcome.end.get() < image.len() as u64, "{outcome:?}");
    let broken = broken(&image);
    assert_eq!((broken.decoded_mcus, broken.required_mcus), (72, 72));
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

    let mut foreign_without_markers = Disk::noisy(4096, 0x1357_9BDF_2468_ACE0).into_bytes();
    for byte in &mut foreign_without_markers {
        *byte &= 0x7F;
    }
    let [bare, filled] = [&[][..], &FILL].map(|fill| {
        let marker = &image[restart..restart + 2];
        scan(&[&image[..restart], fill, marker, &foreign_without_markers].concat())
    });
    assert_eq!(bare.mcus_decoded / u32::from(INTERVAL), 1, "{bare:?}");
    assert_eq!(filled.end.get(), bare.end.get() + FILL.len() as u64);
}

/// Everything the entropy decoder reports, held to a recording.
///
/// Reassembly believes this decoder, so a faster one has to give the same
/// answer for every input and in every field. The recording covers whole
/// photographs, cut ones, single damaged bytes, one photograph continued by
/// another and noise behind a real header, through both ways in: a whole scan
/// and the one that goes on from a place in the picture, as a search does.
///
/// `UPDATE_GOLDEN=1 cargo test -p argos_engine --test carve` records it again.
/// That is for a deliberate change of what the decoder reports, never for
/// making this test pass.
mod recording {
    use std::io::Cursor;
    use std::ops::ControlFlow;

    use argos_engine::carve::Scratch;
    use argos_engine::carve::entropy::{
        self, DecoderPosition, JpegHeader, ScanOutcome, ScanSource,
    };
    use argos_engine::fixture::images::{
        Disk, photo_jpeg, photo_jpeg_rgb, photo_jpeg_with_quality, photo_jpeg_with_restarts,
    };
    use argos_engine::fixture::{NO_BAD_SECTORS, with_bytes};

    use super::START;

    const RECORDED: &str = include_str!("entropy.golden");

    fn corpus() -> Vec<(&'static str, Vec<u8>)> {
        let photo = photo_jpeg(640, 480, 0x1111_0000_0000_0001);
        let whole = photo_jpeg(256, 192, 0x2222_0000_0000_0001);
        let sibling = photo_jpeg(256, 192, 0x2222_0000_0000_0002);
        let noise = |len, seed| Disk::noisy(len, seed).into_bytes();
        let head = &whole[..whole.len() / 3];
        let truncated = |eighths: usize| whole[..whole.len() * eighths / 8].to_vec();
        let flipped = |percent: usize| {
            let at = whole.len() * percent / 100;
            with_bytes(&whole, at, &[!whole[at]])
        };
        vec![
            ("luma-640x480", photo.clone()),
            ("luma-97x61-odd", photo_jpeg(97, 61, 0x1111_0000_0000_0002)),
            ("rgb-96x64", photo_jpeg_rgb(96, 64, 0x1111_0000_0000_0003)),
            (
                "restarts-320x240",
                photo_jpeg_with_restarts(320, 240, 0x1111_0000_0000_0004, 2),
            ),
            (
                "quality-30",
                photo_jpeg_with_quality(160, 120, 0x1111_0000_0000_0005, 30),
            ),
            (
                "quality-98",
                photo_jpeg_with_quality(160, 120, 0x1111_0000_0000_0006, 98),
            ),
            ("truncated-1-8", truncated(1)),
            ("truncated-2-8", truncated(2)),
            ("truncated-3-8", truncated(3)),
            ("truncated-7-8", truncated(7)),
            ("flipped-at-55pc", flipped(55)),
            ("flipped-at-70pc", flipped(70)),
            ("flipped-at-85pc", flipped(85)),
            (
                "spliced-onto-a-sibling",
                [head, &sibling[head.len()..]].concat(),
            ),
            (
                "header-then-noise",
                [head, &noise(1 << 15, 0x3333_0000_0000_0001)].concat(),
            ),
            (
                "sectors-of-zeros-inside",
                [&photo[..16384], &[0; 4096], &photo[16384..]].concat(),
            ),
            ("pure-noise", noise(1 << 12, 0x3333_0000_0000_0002)),
            ("empty", Vec::new()),
        ]
    }

    /// Every field by name, so a difference says which one moved.
    fn render(outcome: &ScanOutcome) -> String {
        format!(
            "decoded={} required={} across={} rows={} {}x{} end={} settled={} stop={:?}",
            outcome.mcus_decoded,
            outcome.mcus_required,
            outcome.mcus_per_row,
            outcome.mcu_height,
            outcome.width,
            outcome.height,
            outcome.end.get(),
            outcome.last_mcu_end.get(),
            outcome.stop,
        )
    }

    struct Followed {
        outcome: ScanOutcome,
        positions: Vec<DecoderPosition>,
        dc_digest: u64,
    }

    fn follow(
        header: &JpegHeader,
        data: &[u8],
        data_at: u64,
        from: DecoderPosition,
        scratch: &mut Scratch,
    ) -> Followed {
        let mut positions = Vec::new();
        let mut dc_digest = 0xCBF2_9CE4_8422_2325_u64;
        let source = ScanSource {
            src: &mut Cursor::new(data),
            header,
            limit: data.len() as u64,
            scratch,
        };
        let outcome = source.follow(from, data_at.wrapping_neg() % 512, |mcu| {
            positions.push(mcu.next);
            for sum in mcu.dc_sums {
                let bits = u64::from(sum.cast_unsigned());
                dc_digest = (dc_digest ^ bits).wrapping_mul(0x0100_0000_01B3);
            }
            ControlFlow::Continue(())
        });
        Followed {
            outcome: outcome.expect(NO_BAD_SECTORS),
            positions,
            dc_digest,
        }
    }

    fn observe() -> Vec<String> {
        let mut lines = Vec::new();
        let scratch = &mut Scratch::new();
        for (name, image) in corpus() {
            let (src, end) = (&mut Cursor::new(&image), image.len() as u64);
            let whole = entropy::scan(src, START, end, scratch).expect(NO_BAD_SECTORS);
            lines.push(format!("{name}\tscan\t{}", render(&whole)));

            let header = JpegHeader::read(src, START, end, scratch).expect(NO_BAD_SECTORS);
            let Some((header, first)) = header else {
                lines.push(format!("{name}\tfollow\tnone"));
                continue;
            };
            let mut follow_at = |at: u64, from| {
                let data = &image[usize::try_from(at).expect("inside the image")..];
                follow(&header, data, at, from, scratch)
            };
            let data_at = first.byte_offset();
            let all = follow_at(data_at, first);
            lines.push(format!(
                "{name}\tfollow\t{} sums={:016x}",
                render(&all.outcome),
                all.dc_digest
            ));

            let half = all.positions[all.positions.len() / 2];
            let rest = follow_at(data_at + half.byte_offset(), half).outcome;
            let rest_end = rest.end.get() + half.byte_offset();
            assert_eq!(
                (rest.mcus_decoded, rest.stop, rest_end),
                (
                    all.outcome.mcus_decoded,
                    all.outcome.stop,
                    all.outcome.end.get()
                ),
                "{name} goes on from unit {} as it would from the start",
                half.mcu_index()
            );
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
