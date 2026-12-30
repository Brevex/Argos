//! Pieces of photographs whose header is gone, shown as pictures of their own.
//!
//! Every test takes a piece out of a photograph that it has whole. So it is known
//! which part of the photograph a picture has to show.

use std::cell::Cell;
use std::io::Cursor;
use std::ops::Range;

use argos_engine::carve::compose::{Composed, compose};
use argos_engine::carve::entropy::ScanSource;
use argos_engine::carve::graft::{self, Graft, HeaderDonor, OrphanData};
use argos_engine::carve::raster::decode_rgba;
use argos_engine::carve::runs::DecodableRuns;
use argos_engine::carve::{
    self, BLOCK_BYTES as BLOCK, ClusterGrid, ClusterGrids, Scratch, Verdict,
};
use argos_engine::finding::{ByteOffset, Format, PixelImage, Spans};
use argos_engine::fixture::images::{self, Camera, Disk};

const MEMORY: &str = "memory has no bad sectors";

/// The least that a disk reads or writes.
const SECTOR: usize = 512;

/// When all of the photographs below were taken.
const TAKEN: &str = "2008:07:12 15:30:00";

/// The cameras whose tables are those that nearly all have, by how their data is laid out.
const CAMERAS: [Camera; 4] = [
    Camera::COMPACT,
    Camera::MARKED,
    Camera::TURNED,
    Camera::PHONE,
];

fn picture(camera: Camera, seed: u64) -> Vec<u8> {
    camera.picture(1024, 768, TAKEN, seed)
}

/// A disk of noise with `parts` on it, each from the block told on.
fn disk_with(parts: &[(usize, &[u8])]) -> Vec<u8> {
    let disk = Disk::noisy(256 * BLOCK, 0x9A11_0000_0000_0001);
    let planted = parts.iter();
    let planted = planted.fold(disk, |disk, (block, bytes)| disk.with(block * BLOCK, bytes));
    planted.into_bytes()
}

/// The blocks of `image` from `first` on and in front of `end`.
fn blocks(image: &[u8], first: usize, end: usize) -> &[u8] {
    &image[first * BLOCK..image.len().min(end * BLOCK)]
}

/// The pictures of all that `disk` has of photographs whose header is gone, read with those
/// of `lenders`, by where they begin.
fn shown_with(disk: &[u8], lenders: &[HeaderDonor]) -> Vec<Graft> {
    shown_until(disk, lenders, &|| false)
}

/// The same up to where the search `is_stopped`.
fn shown_until(disk: &[u8], lenders: &[HeaderDonor], is_stopped: &dyn Fn() -> bool) -> Vec<Graft> {
    let (src, end) = (&mut Cursor::new(disk), disk.len() as u64);
    let scratch = &mut Scratch::new();
    let header = lenders[0].header(scratch).expect("a header");
    let mut strands = DecodableRuns::default();
    let source = ScanSource {
        src,
        header: &header,
        limit: end,
        scratch,
    };
    strands.read(source, 0..end).expect(MEMORY);
    let grids = ClusterGrids::from(ClusterGrid::of_blocks(0));
    let mut grafts: Vec<Graft> = Vec::new();
    for stray in strands.orphans(&Spans::default()) {
        let orphan = OrphanData {
            run: stray,
            grids: &grids,
        };
        let (pieces, _) = graft::find_pieces(src, orphan, lenders, scratch, is_stopped);
        grafts.extend(pieces);
    }
    grafts.sort_by_key(|graft| graft.range.start);
    grafts
}

fn lender(photograph: &[u8]) -> HeaderDonor {
    HeaderDonor::from_reference(photograph).expect("a header that reads others")
}

/// The headers that no photograph lends which read the data of `camera`.
fn typical_for(camera: Camera) -> Vec<HeaderDonor> {
    let scratch = &mut Scratch::new();
    let mut coding = |lender: &HeaderDonor| lender.header(scratch).expect("a header").coding_key();
    let own = coding(&lender(&camera.picture(64, 48, TAKEN, 1)));
    let mut typical = HeaderDonor::typical();
    typical.retain(|typical| coding(typical) == own);
    typical
}

/// The file of `graft`, which any program can open.
fn file_of(disk: &[u8], graft: &Graft) -> Composed {
    let inside = |at: ByteOffset| usize::try_from(at.get()).expect("inside the disk");
    let data = &disk[inside(graft.range.start)..inside(graft.range.end_saturating())];
    let scratch = &mut Scratch::new();
    let made = compose(
        Some(&graft.donated_header.bytes),
        data,
        &[graft.range],
        &[graft.resume_point],
        scratch,
    );
    let made = made.expect("the piece of a photograph");
    let (src, len) = (&mut Cursor::new(&made.bytes), made.bytes.len() as u64);
    let verdict = carve::validate(Format::Jpeg, src, ByteOffset::new(0), len, scratch);
    assert_eq!(verdict.expect(MEMORY), Verdict::Whole(len));
    made
}

fn pixels(jpeg: &[u8]) -> PixelImage {
    decode_rgba(Format::Jpeg, jpeg).expect("a picture")
}

/// How a picture shows a part of a photograph.
#[derive(Debug)]
struct Shown {
    /// Pixel rows that the photograph has above it.
    above: u32,
    /// How much stronger its contrast is.
    contrast: f64,
    /// Levels by which it is brighter on the whole.
    brighter: f64,
    /// Levels by which its pixels are off besides that, on the whole.
    off: f64,
}

/// Which part of `photograph` the picture of `graft` shows.
fn part_of(photograph: &[u8], disk: &[u8], graft: &Graft) -> Shown {
    /// Rows and columns of which one is looked at.
    const EVERY: usize = 4;

    let (own, made) = (pixels(photograph), pixels(&file_of(disk, graft).bytes));
    assert_eq!((made.width(), made.height()), graft.dimensions);
    assert_eq!(made.width(), own.width());
    let header = lender(photograph).header(&mut Scratch::new());
    let (wide, high) = header.expect("a header").mcu_size();
    let grey = graft.resume_point.mcu_index / made.width().div_ceil(wide);
    assert!(grey < 2, "{grey} rows of units with nothing in them");
    // The rows of units that the piece has as a whole.
    let first = (grey + 1) * high;
    let rows = first..made.height() - high;
    let shows = |above: u32| {
        let pairs = rows.clone().step_by(EVERY).flat_map(|row| {
            let columns = (0..made.width()).step_by(EVERY);
            columns.map(move |column| (row, column))
        });
        let pairs = pairs.map(|(row, column)| {
            let was = brightness(&own, row + above, column);
            (was, brightness(&made, row, column))
        });
        // What is black or white can have been anything beyond.
        let is_between = |level: f64| (2.0..=253.0).contains(&level);
        let pairs: Vec<(f64, f64)> = pairs
            .filter(|(was, is)| is_between(*was) && is_between(*is))
            .collect();
        let was = mean(pairs.iter().map(|(was, _)| *was));
        let is = mean(pairs.iter().map(|(_, is)| *is));
        let with = mean(pairs.iter().map(|pair| (pair.0 - was) * (pair.1 - is)));
        let contrast = with / mean(pairs.iter().map(|pair| (pair.0 - was).powi(2)));
        let off = |pair: &(f64, f64)| (is + contrast * (pair.0 - was) - pair.1).abs();
        Shown {
            above,
            contrast,
            brighter: is - was,
            off: mean(pairs.iter().map(off)),
        }
    };
    let places = (0..=own.height() - made.height()).step_by(high as usize);
    let best = places.map(shows);
    let best = best.min_by(|one, other| one.off.total_cmp(&other.off));
    best.expect("a place in the photograph")
}

fn brightness(picture: &PixelImage, row: u32, column: u32) -> f64 {
    let at =
        (row as usize * picture.width() as usize + column as usize) * PixelImage::BYTES_PER_PIXEL;
    let channels = picture.rgba()[at..].iter().zip([0.299, 0.587, 0.114]);
    channels
        .map(|(level, share)| f64::from(*level) * share)
        .sum()
}

fn mean(values: impl Iterator<Item = f64>) -> f64 {
    let (sum, count) = values.fold((0.0, 0.0), |(sum, count), value| (sum + value, count + 1.0));
    sum / count
}

/// Asserts that `graft` is a part of `photograph`, whose bytes lie at `planted` on `disk`: all
/// of these but a few clusters at both ends. How it shows it is what this gives back.
fn assert_shows(graft: &Graft, photograph: &[u8], disk: &[u8], planted: Range<usize>) -> Shown {
    const NEAR: u64 = 3 * BLOCK as u64;

    let (first, end) = (planted.start as u64, planted.end as u64);
    let begins = graft.range.start.get();
    assert!(
        (first..first + NEAR).contains(&begins),
        "{begins} of {planted:?}"
    );
    let ends = graft.range.end_saturating().get();
    assert!((end - NEAR..=end).contains(&ends), "{ends} of {planted:?}");
    assert!(!graft.has_own_header);
    let shown = part_of(photograph, disk, graft);
    // At a wrong place, or with a wrong first column, it has next to no contrast.
    assert!(shown.off < 6.0 * shown.contrast, "{shown:?}");
    shown
}

/// Where the bytes `left` lie on a disk that has them from its block `at` on.
fn lying(at: usize, left: &[u8]) -> Range<usize> {
    at * BLOCK..at * BLOCK + left.len()
}

/// The header of one photograph reads the data of every other of its camera. The data itself
/// says how wide the picture is, whether the blocks of a unit lie beside each other or not,
/// and in which column it begins.
#[test]
fn a_piece_is_shown_as_it_was_with_the_header_of_another_photograph() {
    for camera in CAMERAS {
        let image = picture(camera, 0x0C_0002);
        let total = image.len() / BLOCK;
        // Its second half with the end, and a part with neither.
        for (first, end) in [(total / 2, total + 1), (total / 3, total * 3 / 4)] {
            println!("{}, blocks {first} to {end} of {total}", camera.model);
            let left = blocks(&image, first, end);
            let disk = disk_with(&[(40, left)]);
            let grafts = shown_with(&disk, &[lender(&picture(camera, 0x0D_0001))]);
            let [graft] = &*grafts else {
                panic!("not one piece: {grafts:?}");
            };
            let shown = assert_shows(graft, &image, &disk, lying(40, left));
            assert_eq!(
                graft.range.end_saturating().get(),
                lying(40, left).end as u64
            );
            assert!((0.99..1.01).contains(&shown.contrast), "{shown:?}");
            assert!(shown.off < 1.0, "{shown:?}");
            let rows = 768 - graft.dimensions.1;
            assert!(end < total || shown.above == rows, "{shown:?}");
            // Only behind a restart marker does the data say how bright it is, and of
            // which colour.
            let says_it = camera.model == "Marked";
            assert!(!says_it || shown.brighter == 0.0, "{shown:?}");
            let tint = tint(&pixels(&file_of(&disk, graft).bytes), graft);
            println!("tint {tint:?}");
            assert!(
                says_it || tint.iter().all(|off| off.abs() < 2.0),
                "{tint:?}"
            );
        }
    }
}

/// How much redder and bluer than grey the units are together that `graft` has in the
/// `picture` of it.
fn tint(picture: &PixelImage, graft: &Graft) -> [f64; 2] {
    let first = graft.resume_point.mcu_index / 64 * 16 + 16;
    let rows = (first..picture.height()).step_by(4);
    let places = rows.flat_map(|row| (0..picture.width()).step_by(4).map(move |x| (row, x)));
    let off = |channel: usize| {
        let of = places.clone().map(|(row, column)| {
            let at = (row * picture.width() + column) as usize * PixelImage::BYTES_PER_PIXEL;
            f64::from(picture.rgba()[at + channel]) - brightness(picture, row, column)
        });
        mean(of)
    };
    [off(0), off(2)]
}

/// Nearly all cameras write the same tables, so the photographs themselves need not lend any.
#[test]
fn a_piece_is_shown_when_no_photograph_lends_its_header() {
    for camera in CAMERAS {
        let typical = typical_for(camera);
        assert_eq!(typical.len(), 1, "{}", camera.model);
        let image = picture(camera, 0x0C_0002);
        let left = blocks(&image, 24, image.len());
        let disk = disk_with(&[(40, left)]);

        let grafts = shown_with(&disk, &typical);

        let [graft] = &*grafts else {
            panic!("not one piece of {}: {grafts:?}", camera.model);
        };
        assert_eq!(graft.donated_header.donor, None);
        let shown = assert_shows(graft, &image, &disk, lying(40, left));
        assert_reaches_from_black_to_white(&shown);
    }
}

/// How strong the contrast was nothing says then, and the picture is one that can be seen.
fn assert_reaches_from_black_to_white(shown: &Shown) {
    assert!((0.95..2.7).contains(&shown.contrast), "{shown:?}");
}

/// The headers of another camera, whose steps are three times as small or as large, make a
/// picture of nothing but grey, or of black and white.
#[test]
fn a_picture_is_neither_pale_nor_burnt_with_the_steps_of_another_camera() {
    for camera in CAMERAS {
        let image = picture(camera, 0x0C_0002);
        let left = blocks(&image, 24, image.len());
        let disk = disk_with(&[(40, left)]);
        for (times, of) in [(1, 3), (3, 1)] {
            println!("{}, steps times {times}/{of}", camera.model);
            let other = with_steps(&picture(camera, 0x0D_0001), |step| {
                (step * times / of).max(1)
            });
            let grafts = shown_with(&disk, &[lender(&other)]);
            let [graft] = &*grafts else {
                panic!("not one piece: {grafts:?}");
            };
            let shown = assert_shows(graft, &image, &disk, lying(40, left));
            assert_reaches_from_black_to_white(&shown);
        }
    }
}

/// The rows of a picture go on from each other the best with the steps of its camera, and
/// with those the contrast is that of a photograph. Of two that are the same in both the one
/// comes first that is as wide, and of these the nearest.
#[test]
fn the_header_is_that_of_the_camera_that_took_it() {
    let image = picture(Camera::COMPACT, 0x0C_0002);
    let left = blocks(&image, 24, image.len());
    let disk = disk_with(&[(40, left)]);
    let own = picture(Camera::COMPACT, 0x0D_0001);
    let wide = Camera::COMPACT.picture(1280, 960, TAKEN, 0x0D_0002);
    // With one of these the contrast is right, and with the other one it is too strong.
    let even = with_steps(&own, |_| 3);
    let burnt = with_steps(&own, |step| step * 3);
    let lenders = [
        (220, &own),
        (120, &own),
        (60, &wide),
        (45, &burnt),
        (41, &even),
    ];
    let lenders = lenders.map(|(block, photograph)| {
        let start = block * BLOCK;
        let medium = [vec![0; start], photograph.clone()].concat();
        let (at, end) = (ByteOffset::new(start as u64), medium.len() as u64);
        let read = HeaderDonor::read(&mut Cursor::new(medium), at, end, &mut Scratch::new());
        read.expect(MEMORY).expect("a header that reads others")
    });

    let grafts = shown_with(&disk, &lenders);

    let [graft] = &*grafts else {
        panic!("not one piece: {grafts:?}");
    };
    assert_eq!(
        graft.donated_header.donor,
        Some(ByteOffset::new(120 * BLOCK as u64))
    );
}

/// `image` with other numbers in its tables of steps, which are those of one byte.
fn with_steps(image: &[u8], step: impl Fn(u8) -> u8) -> Vec<u8> {
    let mut image = image.to_vec();
    let mut at = 2;
    while image[at + 1] != 0xDA {
        let segment = usize::from(u16::from_be_bytes([image[at + 2], image[at + 3]]));
        if image[at + 1] == 0xDB {
            let (tables, _) = image[at + 4..at + 2 + segment].as_chunks_mut::<65>();
            for [_, steps @ ..] in tables {
                *steps = steps.map(&step);
            }
        }
        at += 2 + segment;
    }
    image
}

/// The data of one goes on in that of another without a fault, so only the pixels say where
/// one ends.
#[test]
fn photographs_that_lie_behind_each_other_are_shown_one_by_one() {
    // The seeds of the photographs, and which blocks are left of each.
    let three = [
        (0x0C_0002, 12, 30),
        (0x0C_0003, 20, 40),
        (0x0C_0004, 23, 43),
    ];
    for (camera, parts) in [
        (Camera::COMPACT, &three[..]),
        (Camera::MARKED, &three),
        (Camera::MARKED, &three[1..]),
    ] {
        println!("{} of {}", parts.len(), camera.model);
        let images: Vec<Vec<u8>> = (parts.iter())
            .map(|(seed, ..)| picture(camera, *seed))
            .collect();
        let mut at = 40;
        let planted = images.iter().zip(parts).map(|(image, (_, first, end))| {
            let (from, part) = (at, blocks(image, *first, *end));
            at += part.len().div_ceil(BLOCK);
            (from, part)
        });
        let planted: Vec<(usize, &[u8])> = planted.collect();
        let disk = disk_with(&planted);

        let grafts = shown_with(&disk, &[lender(&picture(camera, 0x0D_0001))]);

        assert_eq!(grafts.len(), parts.len(), "{grafts:?}");
        for ((graft, image), (at, part)) in grafts.iter().zip(&images).zip(planted) {
            assert_shows(graft, image, &disk, lying(at, part));
        }
    }
}

/// Where one is of another width, its rows do not go on in those of the others.
#[test]
fn photographs_of_other_widths_are_shown_each_with_its_own() {
    let images = [
        (1024, 768, 0x0C_0002),
        (1280, 960, 0x0C_0005),
        (1024, 768, 0x0C_0003),
    ];
    let images = images.map(|(wide, high, seed)| Camera::COMPACT.picture(wide, high, TAKEN, seed));
    let parts = [
        blocks(&images[0], 12, 45),
        blocks(&images[1], 30, 50),
        blocks(&images[2], 40, 100),
    ];
    let planted = [(40, parts[0]), (73, parts[1]), (93, parts[2])];
    let disk = disk_with(&planted);

    let grafts = shown_with(&disk, &[lender(&images[0])]);

    assert_eq!(grafts.len(), 3, "{grafts:?}");
    for ((graft, image), (at, part)) in grafts.iter().zip(&images).zip(planted) {
        assert_shows(graft, image, &disk, lying(at, part));
    }
}

/// A plain bar says nothing itself of how wide it is, and what lies above it does.
#[test]
fn a_piece_is_shown_that_ends_in_a_plain_bar() {
    let image = Camera::COMPACT.picture_in_bars(1024, 768, TAKEN, 0x0C_0002, 160);
    let left = blocks(&image, 14, image.len());
    let disk = disk_with(&[(40, left)]);

    let grafts = shown_with(&disk, &[lender(&picture(Camera::COMPACT, 0x0D_0001))]);

    let [graft] = &*grafts else {
        panic!("not one piece: {grafts:?}");
    };
    assert_shows(graft, &image, &disk, lying(40, left));
}

/// Something has to lead up to where the levels of a piece go on from. So one that begins
/// with a row lends its first unit for that.
#[test]
fn a_piece_that_begins_with_a_row_is_shown() {
    for (seed, first) in [(0x0C_0003, 21), (0x0C_0004, 22), (0x0C_0004, 38)] {
        println!("{seed:x} from block {first} on");
        let image = picture(Camera::COMPACT, seed);
        let left = blocks(&image, first, first + 12);
        let disk = disk_with(&[(40, left)]);
        let grafts = shown_with(&disk, &[lender(&image)]);
        let [graft] = &*grafts else {
            panic!("not one piece: {grafts:?}");
        };
        assert_eq!(graft.resume_point.mcu_index, 1);
        assert_shows(graft, &image, &disk, lying(40, left));
    }
}

/// Clusters end wherever the data of something else begins, and nothing in front of there is
/// lost. That is a marker, with fill in front of it or without, or codes that no table has.
#[test]
fn a_piece_goes_on_to_the_byte_at_which_its_data_breaks() {
    let codes = [[0xFF, 0x00].repeat(4), vec![0x55; 8]].concat();
    let image = picture(Camera::COMPACT, 0x0C_0001);
    let header = lender(&image).header(&mut Scratch::new());
    let header = header.expect("a header");
    // A last byte of the data that begins a marker is taken for fill.
    let cuts = 20 * BLOCK..20 * BLOCK + 64;
    let cuts: Vec<usize> = cuts.filter(|cut| image[cut - 1] != 0xFF).collect();
    assert!(cuts.len() > 32, "{cuts:?}");
    for (what, written, most) in [
        ("a marker", &[0xFF, 0xD8, 0xFF, 0xE1][..], 0),
        ("fill", &[0xFF, 0xFF, 0xFF, 0xD8], 0),
        ("no code", &codes, 8),
    ] {
        for &cut in &cuts {
            let mut image = image.clone();
            image[cut..cut + written.len()].copy_from_slice(written);
            let (src, end) = (&mut Cursor::new(&image), image.len() as u64);
            let mut strands = DecodableRuns::default();
            let source = ScanSource {
                src,
                header: &header,
                limit: end,
                scratch: &mut Scratch::new(),
            };
            strands.read(source, 0..end).expect(MEMORY);
            let strays = strands.orphans(&Spans::default()).into_iter();
            let ends = strays.map(|stray| stray.range.end_saturating().get());
            let end = ends.min_by_key(|end| end.abs_diff(cut as u64));
            let end = end.expect("a piece of the photograph");
            let breaks = cut as u64..=(cut + most) as u64;
            assert!(breaks.contains(&end), "{what} at {cut}: {end}");
        }
    }
}

/// A decoder reads zeroes as units, and goes on in what lies behind them. No image has as
/// many in its data.
#[test]
fn a_piece_ends_where_nothing_was_written() {
    let image = picture(Camera::COMPACT, 0x0C_0002);
    let left = blocks(&image, 12, 60);
    let first = 17 * BLOCK + SECTOR;
    for blank in [SECTOR, BLOCK, 5 * BLOCK, 16 * BLOCK] {
        println!("{blank} bytes of zeroes");
        let mut torn = left.to_vec();
        torn[first..first + blank].fill(0);
        let disk = disk_with(&[(40, &torn)]);
        let planted = lying(40, left);
        let blank = planted.start + first..planted.start + first + blank;

        let grafts = shown_with(&disk, &[lender(&image)]);

        assert_eq!(grafts.len(), 2, "{grafts:?}");
        assert_shows(&grafts[0], &image, &disk, planted.start..blank.start);
        assert_shows(&grafts[1], &image, &disk, blank.end..planted.end);
    }
}

/// What shows nothing itself does not hide what lies in front of it.
#[test]
fn a_piece_is_shown_that_lies_in_front_of_what_shows_nothing() {
    let image = picture(Camera::COMPACT, 0x0C_0002);
    let left = blocks(&image, 20, 45);
    let small = Camera::COMPACT.picture(320, 240, TAKEN, 0x0E_0001);
    let small = blocks(&small, 3, small.len());
    for (what, behind) in [("a small picture", small), ("nothing", &[0; 4 * BLOCK])] {
        println!("{what} behind it");
        let disk = disk_with(&[(40, left), (65, behind)]);
        let grafts = shown_with(&disk, &[lender(&image)]);
        let [graft] = &*grafts else {
            panic!("not one piece: {grafts:?}");
        };
        assert_shows(graft, &image, &disk, lying(40, left));
    }
}

/// Nothing in a picture without any detail says how wide it is. A wrong width would show
/// what never was.
#[test]
fn a_piece_that_does_not_say_how_wide_it_is_is_not_shown() {
    let lenders = [lender(&images::photo_jpeg(1024, 768, 0x0D_0001))];
    let mut shown = 0;
    for seed in 0..12 {
        let image = images::photo_jpeg(1024, 768, 0x0E_0100 + seed);
        let disk = disk_with(&[(40, blocks(&image, 10, image.len()))]);
        let grafts = shown_with(&disk, &lenders);
        let widths: Vec<u32> = grafts.iter().map(|graft| graft.dimensions.0).collect();
        println!("{seed}: {widths:?}");
        assert!(widths.iter().all(|width| *width == 1024), "{widths:?}");
        shown += widths.len();
    }
    assert!(shown < 12, "each of them says it");
}

/// The last units of a row can be wider than what is left of the picture. Its header says
/// how much that is.
#[test]
fn a_picture_has_no_more_columns_than_that_of_its_camera() {
    let [image, other] =
        [0x0C_0002, 0x0D_0001].map(|seed| Camera::COMPACT.picture(1020, 765, TAKEN, seed));
    let disk = disk_with(&[(40, blocks(&image, 24, image.len()))]);
    let grafts = shown_with(&disk, &[lender(&other)]);
    let widths: Vec<u32> = grafts.iter().map(|graft| graft.dimensions.0).collect();
    assert_eq!(widths, [1020]);
}

/// Of a small picture a part shows nothing, and web pages have thousands of them.
#[test]
fn a_piece_of_a_small_picture_is_not_shown() {
    let small = Camera::COMPACT.picture(560, 420, TAKEN, 0x0C_0002);
    let disk = disk_with(&[(40, blocks(&small, 3, small.len()))]);
    assert_eq!(shown_with(&disk, &[lender(&small)]), []);

    // Nor does a narrow strip of a large one.
    let image = picture(Camera::COMPACT, 0x0C_0002);
    let disk = disk_with(&[(40, blocks(&image, 24, 28))]);
    assert_eq!(shown_with(&disk, &[lender(&image)]), []);
}

/// A camera writes its EXIF first and the tables behind it. When only that is written over,
/// what is left of the header says all that there is to say, and nothing is guessed.
#[test]
fn a_photograph_that_lost_the_front_of_its_header_comes_back_as_it_was() {
    for camera in CAMERAS {
        println!("{}", camera.model);
        let image = picture(camera, 0x0C_0002);
        let own = pixels(&image);
        // Once with its end, and once without.
        for end in [image.len(), 40 * BLOCK] {
            let left = &image[BLOCK..end];
            let disk = disk_with(&[(40, left)]);
            // Whatever else there is to read it with, its own header is the one.
            let grafts = shown_with(&disk, &typical_for(camera));
            let [graft] = &*grafts else {
                panic!("not one piece: {grafts:?}");
            };
            assert!(graft.has_own_header);
            assert_eq!(graft.dimensions, (1024, 768));
            let by = graft
                .donated_header
                .donor
                .expect("a place on the medium")
                .get();
            let first = usize::try_from(by).expect("inside the disk");
            assert!((40 * BLOCK..42 * BLOCK).contains(&first), "{by}");
            assert_eq!(graft.donated_header.bytes[2..6], disk[first..first + 4]);
            assert_eq!(graft.resume_point.mcu_index, 0);

            let made = file_of(&disk, graft);
            let gone = made.missing_rows.first().map_or(768, |[first, _]| *first);
            assert!(gone == 768 || (end < image.len() && gone > 400), "{gone}");
            let shown = (gone - 8) as usize * 1024 * PixelImage::BYTES_PER_PIXEL;
            let new = pixels(&made.bytes);
            assert!(new.rgba()[..shown] == own.rgba()[..shown], "other pixels");
        }
    }
}

/// A damaged header can still read its data when no decoder of pictures takes it.
#[test]
fn a_header_with_which_no_picture_opens_is_not_kept() {
    let mut image = picture(Camera::COMPACT, 0x0C_0002);
    let typical = typical_for(Camera::COMPACT);
    // The last of the levels that the second table has a code for is none.
    let tables = position(&image, 0xDA);
    let table = image[..tables]
        .windows(3)
        .rposition(|begin| begin == [9, 10, 11]);
    image[table.expect("the last levels") + 2] = 0xC8;

    let disk = disk_with(&[(40, &image[BLOCK..])]);
    let grafts = shown_with(&disk, &typical);
    let [graft] = &*grafts else {
        panic!("not one piece: {grafts:?}");
    };
    assert!(!graft.has_own_header);
    assert_eq!(graft.dimensions, (1024, 768));
    assert!(pixels(&file_of(&disk, graft).bytes).height() > 700);
}

/// Of an image whose header is all there it is known where it begins. It broke off, or no
/// decoder knows it, and it has no use for the header of another.
#[test]
fn data_behind_its_own_whole_header_is_not_shown_with_another() {
    let image = picture(Camera::COMPACT, 0x0C_0002);
    // The frames of a film leave out the tables, because they are the same in each.
    let tables = position(&image, 0xC4);
    let frame = position(&image, 0xDA);
    let bare = [&image[..tables], &image[frame..]].concat();
    let typical = typical_for(Camera::COMPACT);

    let disk = disk_with(&[(40, &bare)]);
    assert_eq!(shown_with(&disk, &typical), []);

    // The same without the front of it.
    let disk = disk_with(&[(40, &bare[3 * BLOCK..])]);
    assert_eq!(shown_with(&disk, &typical).len(), 1);
}

/// The header in front of a piece can be its own, and what lay behind it is gone. Or it is
/// that of a picture of another width. Nobody has the piece then.
#[test]
fn a_piece_is_shown_whatever_header_lies_in_front_of_it() {
    let image = picture(Camera::COMPACT, 0x0C_0002);
    let wide = Camera::COMPACT.picture(1280, 960, TAKEN, 0x0C_0005);
    for (before, gap) in [(&image, 1), (&wide, 0)] {
        println!("{gap} blocks in front of it are gone");
        let data = position(before, 0xDA) / BLOCK;
        let left = blocks(&image, data + 2, image.len());
        let at = 41 + data + gap;
        let disk = disk_with(&[(40, blocks(before, 0, data + 1)), (at, left)]);
        let grafts = shown_with(&disk, &[lender(&image)]);
        let [graft] = &*grafts else {
            panic!("not one piece: {grafts:?}");
        };
        assert_shows(graft, &image, &disk, lying(at, left));
    }
}

/// Where the last marker of this kind is in `image`: in front of it can be a thumbnail.
fn position(image: &[u8], kind: u8) -> usize {
    let is_marker = |pair: &[u8]| pair == [0xFF, kind];
    image
        .windows(2)
        .rposition(is_marker)
        .expect("such a marker")
}

#[test]
fn a_search_shows_no_more_when_it_is_told_to_stop() {
    let images = [0x0C_0002, 0x0C_0005].map(|seed| picture(Camera::COMPACT, seed));
    let parts = [blocks(&images[0], 20, 45), blocks(&images[1], 20, 45)];
    let disk = disk_with(&[(40, parts[0]), (65, parts[1])]);
    let lenders = [lender(&images[0])];
    for most in 0..=2 {
        let asked = Cell::new(0);
        let is_stopped = || asked.replace(asked.get() + 1) >= most;
        assert_eq!(shown_until(&disk, &lenders, &is_stopped).len(), most);
    }
}

#[test]
fn a_header_that_reads_no_other_data_is_not_lent() {
    let image = picture(Camera::COMPACT, 0x0C_0002);
    assert!(HeaderDonor::from_reference(&image).is_some());
    // Each scan of a progressive photograph has tables of its own.
    let mut progressive = image.clone();
    progressive[position(&image, 0xC0) + 1] = 0xC2;
    let others: [(&str, &[u8]); 6] = [
        ("progressive", &progressive),
        ("no image", b"not a jpeg at all"),
        ("nothing", &[]),
        ("no segment", &image[..2]),
        ("no scan", &image[..position(&image, 0xDA)]),
        ("half a table", &image[..position(&image, 0xC4) + 10]),
    ];
    for (what, bytes) in others {
        assert_eq!(HeaderDonor::from_reference(bytes), None, "{what}");
    }
}
