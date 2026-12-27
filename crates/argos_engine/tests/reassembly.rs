//! Putting together what a medium holds in pieces: images in fragments, and
//! fragments that lost their header.
//!
//! Every test plants an image in a layout it chose, so what comes back is held
//! to the planted extents and bytes. How often that works on a disk that was
//! not arranged for it is in `recovery_rate.rs`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{Cursor, Read, Seek};
use std::num::NonZero;

use argos_engine::carve::blocks::BLOCK_BYTES as BLOCK;
use argos_engine::carve::decode::decode_rgba;
use argos_engine::carve::entropy::{self, Header};
use argos_engine::carve::graft::{self, Fault, Grafted, Reference};
use argos_engine::carve::join::{self, Ground, Path, Photograph};
use argos_engine::carve::reassemble::{self, Attempt, Broken, Cost, Grid, Limits};
use argos_engine::carve::strands::Strands;
use argos_engine::carve::{self, Scratch, Verdict};
use argos_engine::finding::{ByteOffset, ByteRange, Confidence, Format, Spans};
use argos_engine::fixture::Reads;
use argos_engine::fixture::images::{
    Camera, Disk, Fragmented, a_little_off, fragmented, icon_png, idat_payload_offset, photo_jpeg,
    photo_jpeg_quality, photo_jpeg_rgb, photo_jpeg_with_restarts, photo_png, png, png_reseal,
};

const MEMORY: &str = "memory has no bad sectors";

/// A photograph of several blocks, so that splitting it means something.
fn photograph() -> Vec<u8> {
    photo_jpeg(320, 240, 0x1234_5678_9ABC_DEF0)
}

/// When all of the photographs below were taken.
const TAKEN: &str = "2008:07:12 15:30:00";

/// What a camera takes, with a thumbnail in its EXIF: 34 blocks or more.
fn picture(seed: u64) -> Vec<u8> {
    Camera::COMPACT.picture(1024, 768, TAKEN, seed)
}

/// `image` without the segment that a camera begins it with.
fn bare(image: &[u8]) -> Vec<u8> {
    assert_eq!(image[2..4], [0xFF, 0xE1], "the EXIF comes first");
    let segment = usize::from(u16::from_be_bytes([image[4], image[5]]));
    [&image[..2], &image[4 + segment..]].concat()
}

/// `image` with a remark in its header, so long that its byte `at` begins a block.
fn moved_to_a_block(image: &[u8], at: usize) -> Vec<u8> {
    let spare = BLOCK - (at + 4) % BLOCK;
    let stated = u16::try_from(spare + 2).expect("less than a segment holds");
    let remark = [&[0xFF, 0xFE], &stated.to_be_bytes()[..], &vec![b' '; spare]].concat();
    [&image[..2], &remark, &image[2..]].concat()
}

/// `image` with so much in its header that its last block holds `tail` bytes.
fn ending_with(image: &[u8], tail: usize) -> Vec<u8> {
    moved_to_a_block(image, image.len() - tail)
}

/// Where the units of `image` end, from the end of its header on.
fn unit_ends(image: &[u8]) -> Vec<usize> {
    let (src, end, scratch) = (
        &mut Cursor::new(image),
        image.len() as u64,
        &mut Scratch::new(),
    );
    let header = Header::read(src, ByteOffset::new(0), end, scratch);
    let (header, data) = header.expect(MEMORY).expect("a header");
    let begins = usize::try_from(data.at()).expect("inside the image");
    let mut ends = vec![begins];
    let (src, end) = (&mut Cursor::new(&image[begins..]), end - data.at());
    let whole = entropy::follow(src, &header, data.moved(0), 0, end, scratch, |unit| {
        ends.push(begins + usize::try_from(unit.behind.at()).expect("inside the image"));
        true
    });
    assert!(whole.expect(MEMORY).is_complete());
    ends
}

/// Two shots of the scene of `seed`: all of the first, and of the second what
/// lies behind the place where the first has filled `held` blocks, or so many
/// units `later`. The camera had `moved` for each by so many pixels to the right
/// and down.
fn shots(
    camera: Camera,
    seed: u64,
    moved: [(usize, usize); 2],
    held: usize,
    later: isize,
) -> (Vec<u8>, Vec<u8>) {
    let [own, other] = moved.map(|moved| camera.picture_moved(1024, 768, TAKEN, seed, moved));
    let filled = unit_ends(&own).partition_point(|end| *end <= held * BLOCK) - 1;
    let from = filled.checked_add_signed(later).expect("a unit");
    // A cluster rarely begins where a unit does.
    let rest = other[unit_ends(&other)[from] + 5..].to_vec();
    (own, rest)
}

fn range(start: usize, len: usize) -> ByteRange {
    ByteRange::new(ByteOffset::new(start as u64), len as u64)
}

/// `image` in pieces, each of as many units of `unit` bytes as told and
/// beginning at the unit told. They are counted from `origin`, and the last
/// piece runs to the end of the image.
fn split(image: &[u8], origin: usize, unit: usize, pieces: &[(usize, usize)]) -> Fragmented {
    let mut disk = Disk::noisy(192 * BLOCK, 0x9A11_0000_0000_0001);
    let (mut extents, mut rest) = (Vec::new(), image);
    for (held, start) in pieces {
        let (piece, after) = rest.split_at((held * unit).min(rest.len()));
        disk = disk.with(origin + start * unit, piece);
        extents.push(range(origin + start * unit, piece.len()));
        rest = after;
    }
    assert!(rest.is_empty(), "every byte of the image is planted");
    Fragmented {
        disk: disk.into_bytes(),
        extents,
        image: image.to_vec(),
    }
}

/// Where the image that begins at `header` stops making sense.
fn break_of(disk: &[u8], header: ByteOffset) -> Broken {
    let (mut src, end) = (Cursor::new(disk), disk.len() as u64);
    let at = usize::try_from(header.get()).expect("inside the disk");
    let format = carve::identify(&disk[at..]).expect("the header of an image");
    match carve::validate(format, &mut src, header, end, &mut Scratch::new()) {
        Ok(Verdict::Broken(broken)) => broken,
        verdict => panic!("no image in pieces: {verdict:?}"),
    }
}

/// Follows the PNG of `layout` from fragment to fragment, over every block that
/// nobody has `claimed`.
fn walk(layout: &Fragmented, claimed: &[ByteRange]) -> Attempt {
    walk_within(layout, claimed, Limits::default())
}

fn walk_within(layout: &Fragmented, claimed: &[ByteRange], limits: Limits) -> Attempt {
    walk_until(layout, claimed, limits, &|| false)
}

fn walk_until(
    layout: &Fragmented,
    claimed: &[ByteRange],
    limits: Limits,
    stop: &dyn Fn() -> bool,
) -> Attempt {
    let broken = break_of(&layout.disk, layout.extents[0].start);
    let claimed = claimed.iter().copied().collect();
    let (src, end) = (&mut layout.source(), layout.disk.len() as u64);
    let scratch = &mut Scratch::new();
    reassemble::follow_chunks(src, broken, &claimed, end, limits, scratch, stop).expect(MEMORY)
}

/// Puts the photograph together that begins at `header`, from all of a medium of
/// `len` bytes that nobody has `claimed`. There is no path when `stop` ended that.
fn join_until(
    src: &mut (impl Read + Seek),
    len: usize,
    header: ByteOffset,
    claimed: &[ByteRange],
    grid: Grid,
    stop: &dyn Fn() -> bool,
) -> (Option<Path>, Cost) {
    let (taken, end): (Spans, _) = (claimed.iter().copied().collect(), len as u64);
    let scratch = &mut Scratch::new();
    let photograph = Photograph::read(src, header, end, grid, scratch);
    let photograph = photograph.expect(MEMORY).expect("a header that says all");
    let mut strands = Strands::default();
    let read = strands.read(src, photograph.header(), 0..end, end, scratch);
    read.expect(MEMORY);
    let ground = Ground {
        strands: &strands,
        taken: &taken,
        medium_len: end,
    };
    join::assemble(src, &photograph, ground, scratch, stop)
}

/// Puts the photograph of `layout` together, from all that nobody has `claimed`.
fn joined(layout: &Fragmented, claimed: &[ByteRange]) -> Path {
    joined_on(layout, claimed, Grid::default())
}

fn joined_on(layout: &Fragmented, claimed: &[ByteRange], grid: Grid) -> Path {
    let (src, len) = (&mut layout.source(), layout.disk.len());
    let header = layout.extents[0].start;
    let (path, _) = join_until(src, len, header, claimed, grid, &|| false);
    path.expect("nothing stopped it")
}

/// Asserts that `path` is all of the photograph of `layout`, from where it was
/// planted.
fn assert_joined(path: &Path, layout: &Fragmented) {
    assert!(path.is_whole, "{path:?}");
    assert_eq!(path.extents, layout.extents);
    assert_eq!(layout.planted_bytes(), layout.image);
}

/// Asserts that `attempt` named the planted fragments, and that they hold the
/// image.
fn assert_whole(attempt: Attempt, layout: &Fragmented) {
    let found = attempt.reassembly.expect("the whole image");
    assert_eq!(found.extents, layout.extents);
    assert_eq!(found.length, layout.image.len() as u64);
    assert_eq!(layout.planted_bytes(), layout.image);
}

/// A camera's picture is known by its thumbnail, and one without by its rows
/// alone.
#[test]
fn a_photograph_comes_back_from_pieces_in_any_order() {
    for image in [picture(0x0432_1010), photo_jpeg(1600, 1200, 0x0432_1011)] {
        for starts in [
            &[4, 300][..],
            &[300, 8],
            &[4, 200, 400],
            &[400, 4, 200],
            &[200, 400, 4],
            &[4, 400, 100, 250],
        ] {
            let starts: Vec<usize> = starts.iter().map(|block| block * BLOCK).collect();
            let layout = fragmented(600 * BLOCK, &image, &starts, BLOCK);
            assert_joined(&joined(&layout, &[]), &layout);
        }
    }
}

/// A last piece of a few rows tells little. That an image ends in it, and with the
/// last unit of the photograph, tells the rest.
#[test]
fn a_last_piece_of_a_few_rows_is_known_by_the_number_of_units() {
    for (seed, held) in [(0x0900_0160, 60), (0x0900_0240, 16)] {
        let image = bare(&picture(seed));
        let (first, rest) = image.split_at(held * BLOCK);
        let layout = Fragmented {
            disk: Disk::noisy(400 * BLOCK, 0x9A11_0000_0000_0009)
                .with(4 * BLOCK, first)
                .with(300 * BLOCK, rest)
                .into_bytes(),
            extents: vec![
                range(4 * BLOCK, first.len()),
                range(300 * BLOCK, rest.len()),
            ],
            image: image.clone(),
        };
        assert_joined(&joined(&layout, &[]), &layout);
    }
}

/// Of a file that lies in pieces the last is often a cluster of a few hundred
/// bytes, and those show next to nothing. That so few places have as many units
/// left tells most of it, and the pixels some of the rest.
#[test]
fn a_last_cluster_of_a_few_hundred_bytes_comes_back() {
    for tail in [300, 500, 700] {
        for seed in [0x0911_0000, 0x0911_0002] {
            let image = picture(seed);
            for image in [ending_with(&bare(&image), tail), ending_with(&image, tail)] {
                let held = image.len() / BLOCK;
                let layout = split(&image, 0, BLOCK, &[(held, 4), (1, 120)]);
                assert_joined(&joined(&layout, &[]), &layout);
            }
        }
    }
}

/// What lies behind the last cluster that is left has units of its own, and is
/// read as the last ones of the photograph. It ends too soon, or goes on when
/// they are all there, and that says nothing against the pieces in front of it.
#[test]
fn a_photograph_whose_last_cluster_is_gone_keeps_all_others() {
    // The pixels of the last two seem to be torn somewhere.
    for (seed, is_split) in [
        (0x0911_0000, true),
        (0x0911_0002, true),
        (0x0912_000C, false),
        (0x0912_001B, false),
    ] {
        let image = ending_with(&picture(seed), 1500);
        let other = picture(seed + 0x0010_0000);
        let left = image.len() / BLOCK;
        let pieces = if is_split {
            vec![(left / 2, 4), (left - left / 2, 100)]
        } else {
            vec![(left, 100)]
        };
        let layout = split(&image[..left * BLOCK], 0, BLOCK, &pieces);
        let (_, last) = pieces[pieces.len() - 1];
        let behind = (last + pieces[pieces.len() - 1].0) * BLOCK;
        // Another end with fewer units and with more, and what has no end.
        for next in [
            &other[other.len() - 300..],
            &other[other.len() - 3000..],
            &other[20 * BLOCK..30 * BLOCK],
        ] {
            let mut layout = layout.clone();
            layout.disk[behind..][..next.len()].copy_from_slice(next);
            let path = joined(&layout, &[]);
            assert!(!path.is_whole, "{seed:x}: {path:?}");
            assert_eq!(path.extents, layout.extents, "{seed:x}, {}", next.len());
        }
    }
}

/// Noise behind the last cluster that is left is no end of an image, however few
/// units the decoder makes of it.
#[test]
fn a_photograph_whose_end_is_gone_keeps_all_that_is_left() {
    for (camera, seed, has_exif) in [
        (Camera::COMPACT, 0x0918_002E, false),
        (Camera::COMPACT, 0x0918_0068, false),
        (Camera::PHONE, 0x0918_002E, true),
        // In these the evidence falls, and what follows makes up for that.
        (Camera::COMPACT, 0x0918_002D, false),
        (Camera::PHONE, 0x0918_002C, false),
    ] {
        let image = camera.picture(1024, 768, TAKEN, seed);
        let image = if has_exif { image } else { bare(&image) };
        let left = image.len() / BLOCK;
        let layout = split(&image[..left * BLOCK], 0, BLOCK, &[(left, 4)]);
        let path = joined(&layout, &[]);
        assert!(!path.is_whole, "{seed:x}: {path:?}");
        assert_eq!(path.extents, layout.extents, "{seed:x}");
    }
}

/// A picture can carry the thumbnail of another one, which has the same sky. It
/// tells a little of the first units and then speaks against all the others.
#[test]
fn a_thumbnail_that_goes_wrong_early_takes_nothing_from_a_photograph() {
    let [own, other] = [0x0915_001C, 0x0916_001C].map(picture);
    let segment = other.len() - bare(&other).len();
    let image = [&other[..2 + segment], &bare(&own)[2..]].concat();
    let held = image.len() / 2 / BLOCK;
    let layout = split(&image[..held * BLOCK], 0, BLOCK, &[(held, 4)]);
    assert_eq!(joined(&layout, &[]).extents, layout.extents);
}

/// On a hard disk each place that is tried is a movement of its head. No piece
/// ends where its data goes on by itself, so nothing is looked for behind such a
/// place, and nothing is followed that tells little more than chance.
#[test]
fn few_places_are_tried_and_none_is_followed_for_little() {
    let held = |image: &[u8]| image.len() / 2 / BLOCK * BLOCK;
    // The first `held` bytes of `image`, on a disk with the data of `others`.
    let among = |image: &[u8], held: usize, others: std::ops::Range<u64>| {
        let mut disk = Disk::noisy(1300 * BLOCK, 0x9A11_0000_0000_000A);
        for (index, other) in others.enumerate() {
            disk = disk.with((400 + 100 * index) * BLOCK, &picture(other)[3 * BLOCK..]);
        }
        disk.with(4 * BLOCK, &image[..held])
    };
    let search = |disk: Disk| {
        let disk = disk.into_bytes();
        let (src, len) = (&mut Cursor::new(&disk), disk.len());
        let header = ByteOffset::new(4 * BLOCK as u64);
        let (path, cost) = join_until(src, len, header, &[], Grid::default(), &|| false);
        (path.expect("nothing stopped it"), cost)
    };

    let image = picture(0x0900_0000);
    let disk = among(&image, held(&image), 0x0900_0001..0x0900_0005);
    let (path, cost) = search(disk.clone().with(300 * BLOCK, &image[held(&image)..]));
    assert!(path.is_whole, "{path:?}");
    assert!(cost.hypotheses < 15, "{cost:?}");
    let (path, cost) = search(disk);
    assert!(!path.is_whole, "{path:?}");
    assert!(cost.hypotheses < 8, "{cost:?}");
    assert_eq!(cost.path_decodes, 1, "the first piece and no other");

    // Two of these eight tell a little, one behind the other.
    let disk = among(&picture(0x0901_0001), 17 * BLOCK, 0x0900_1001..0x0900_1009);
    let (path, cost) = search(disk);
    assert!(!path.is_whole, "{path:?}");
    assert_eq!(cost.path_decodes, 1, "{cost:?}");
}

/// Where nothing was written, or all was erased, a medium gives back one byte.
/// Zeros read as flat blocks of the picture and `0xFF` as fill before a marker,
/// for as long as they last.
#[test]
fn an_erased_area_behind_a_piece_is_no_part_of_it() {
    for byte in [0x00, 0xFF] {
        for starts in [&[4, 300][..], &[4, 150, 300]] {
            let starts: Vec<usize> = starts.iter().map(|block| block * BLOCK).collect();
            let mut layout = fragmented(450 * BLOCK, &picture(0x0432_1012), &starts, BLOCK);
            for piece in 0..starts.len() - 1 {
                let held = usize::try_from(layout.extents[piece].len).expect("a small piece");
                layout.disk[starts[piece] + held..][..16 * BLOCK].fill(byte);
            }
            assert_joined(&joined(&layout, &[]), &layout);
        }
    }
}

/// A copy of a medium that broke off ends at any byte, and a file inside another one
/// begins at any.
#[test]
fn a_piece_has_no_byte_behind_the_end_of_the_medium_or_of_what_is_free() {
    let disk = Disk::noisy(64 * BLOCK, 0x9A11_0000_0000_0001);
    let disk = disk.with(4 * BLOCK, &picture(0x0432_1012)[..30 * BLOCK]);
    let disk = disk.into_bytes();
    let header = ByteOffset::new(4 * BLOCK as u64);
    for end in 24 * BLOCK - 9..24 * BLOCK + 9 {
        let others = [range(end, disk.len() - end)];
        for (medium, claimed) in [(&disk[..end], &[][..]), (&disk, &others)] {
            let (src, grid) = (&mut Cursor::new(medium), Grid::default());
            let (path, _) = join_until(src, medium.len(), header, claimed, grid, &|| false);
            let whole_blocks = (end / BLOCK - 4) * BLOCK;
            let path = path.expect("nothing stopped it");
            assert_eq!(
                path.extents,
                [range(4 * BLOCK, whole_blocks)],
                "up to {end}"
            );
        }
    }
}

/// What is left of a photograph whose rest is gone is its first piece, and
/// nothing beside it.
#[test]
fn a_photograph_whose_rest_is_gone_is_given_nothing_else() {
    let image = picture(0x0432_1013);
    let held = image.len() / 2 / BLOCK * BLOCK;
    let other = picture(0x0432_1014);
    let data = &other[other.len() / 3 / BLOCK * BLOCK..];
    let layout = Fragmented {
        disk: Disk::noisy(600 * BLOCK, 0x9A11_0000_0000_0002)
            .with(4 * BLOCK, &image[..held])
            // The rest of another, on a cluster of its own.
            .with(300 * BLOCK, data)
            .into_bytes(),
        extents: vec![range(4 * BLOCK, held)],
        image,
    };

    let path = joined(&layout, &[]);

    assert!(!path.is_whole);
    let [piece] = path.extents[..] else {
        panic!("pieces of something else: {path:?}");
    };
    let own = layout.extents[0];
    assert_eq!(piece.start, own.start);
    assert_eq!(piece.len, own.len, "to its last cluster and no further");
}

/// A bar that somebody put over a picture foretells itself, and ends in a line across
/// all of it that nothing foretold. Neither ends the piece.
#[test]
fn a_bar_over_a_picture_does_not_end_it() {
    let shown = Camera::COMPACT.picture_in_bars(1024, 768, TAKEN, 0x0B0A_0004, 85);
    let without_thumbnail = Camera::PHONE.picture_in_bars(2048, 1536, TAKEN, 0x0B0A_0005, 256);
    for (image, held) in [(shown, 35), (bare(&without_thumbnail), 81)] {
        let (first, rest) = image.split_at(held * BLOCK);
        let torn = Disk::noisy(400 * BLOCK, 0x9A11_0000_0000_0002).with(4 * BLOCK, first);
        let layout = Fragmented {
            disk: torn.clone().with(300 * BLOCK, rest).into_bytes(),
            extents: vec![
                range(4 * BLOCK, first.len()),
                range(300 * BLOCK, rest.len()),
            ],
            image: image.clone(),
        };
        assert_joined(&joined(&layout, &[]), &layout);

        let alone = Fragmented {
            disk: torn.into_bytes(),
            ..layout
        };
        assert_eq!(joined(&alone, &[]).extents, alone.extents[..1]);
    }
}

/// The data of another photograph right behind it does not break the decoder off,
/// so it is for the picture to say where the piece ends, to the cluster.
#[test]
fn a_piece_ends_where_the_data_of_another_photograph_begins() {
    let pair = |seed: u64| [0x0432_2000 + seed, 0x0432_2000 + seed + 1000];
    // The last of each begins as if it were the photograph's.
    let with_exif = [
        (pair(0), 8),
        (pair(0), 12),
        (pair(0), 37),
        (pair(3), 10),
        (pair(3), 40),
        ([0x0901_0124, 0x0902_0124], 16),
    ];
    let without = [
        (pair(0), 12),
        (pair(0), 24),
        (pair(1), 9),
        (pair(1), 18),
        ([0x0901_0144, 0x0902_0144], 17),
    ];
    let with_exif = with_exif.map(|case| (true, case));
    let without = without.map(|case| (false, case));
    for (has_exif, (seeds, held)) in with_exif.into_iter().chain(without) {
        let [own, other] = seeds.map(|seed| {
            let image = picture(seed);
            if has_exif { image } else { bare(&image) }
        });
        let first = range(4 * BLOCK, held * BLOCK);
        let layout = Fragmented {
            disk: Disk::noisy(300 * BLOCK, 0x9A11_0000_0000_0006)
                .with(4 * BLOCK, &own[..held * BLOCK])
                .with(
                    (4 + held) * BLOCK,
                    &other[other.len() / 3 / BLOCK * BLOCK..],
                )
                .into_bytes(),
            extents: vec![first],
            image: own,
        };
        let path = joined(&layout, &[]);
        assert!(!path.is_whole, "{path:?}");
        assert_eq!(path.extents, [first], "{has_exif} {seeds:x?} {held}");
    }
}

/// A single cluster of another photograph holds a few rows of units, and only a part
/// of the last. That part does not make up for what the others say against it, and
/// a rest that seems to go on behind it does not say that it belongs.
#[test]
fn a_cluster_of_another_photograph_behind_a_piece_is_left_out() {
    for (camera, (width, height), seed, held) in [
        (Camera::COMPACT, (2048, 512), 0x0918_0092, 42),
        (Camera::PHONE, (1024, 768), 0x0918_0023, 21),
        (Camera::PHONE, (2048, 512), 0x0918_000D, 21),
        // Here the rest seems to go on.
        (Camera::COMPACT, (2048, 512), 0x0918_0036, 8),
        (Camera::PHONE, (2048, 512), 0x0918_0092, 43),
    ] {
        let [own, other] =
            [seed, seed + 0x0010_0000].map(|seed| camera.picture(width, height, TAKEN, seed));
        let layout = Fragmented {
            disk: Disk::noisy(192 * BLOCK, 0x9A11_0000_0000_0009)
                .with(4 * BLOCK, &own[..held * BLOCK])
                .with((4 + held) * BLOCK, &other[20 * BLOCK..21 * BLOCK])
                .with(100 * BLOCK, &own[(held + 1) * BLOCK..])
                .into_bytes(),
            extents: vec![range(4 * BLOCK, held * BLOCK)],
            image: own,
        };
        let path = joined(&layout, &[]);
        assert!(!path.is_whole, "{seed:x}: {path:?}");
        assert_eq!(path.extents, layout.extents, "{seed:x}");
    }
}

/// From one plain sky to another the row above goes on, and behind that the rows of
/// the other photograph do from each other. Its pixels do not.
#[test]
fn a_piece_ends_where_its_pixels_say_so_though_the_rows_go_on() {
    for (has_exif, camera, (width, height), seed, held, by) in [
        (true, Camera::COMPACT, (1024, 768), 0x0C0A_001D, 6, 0),
        (true, Camera::PHONE, (2048, 512), 0x0C0A_0051, 6, 5),
        (false, Camera::COMPACT, (1024, 768), 0x0C0A_0036, 6, 5),
        (false, Camera::PHONE, (1024, 768), 0x0C0A_005A, 18, 0),
    ] {
        let [own, other] = [seed, seed + 0x0010_0000].map(|seed| {
            let image = camera.picture(width, height, TAKEN, seed);
            if has_exif { image } else { bare(&image) }
        });
        assert_ends_behind(
            4 * BLOCK,
            &own[..held * BLOCK],
            &other[(held + by) * BLOCK..],
        );
    }
}

/// Within a plain sky the pixels say nothing, and nor does the row above. The rows of the
/// other photograph soon make up for what the thumbnail tells against them.
#[test]
fn a_piece_ends_where_only_the_thumbnail_says_so() {
    for (camera, seed, held, by) in [
        (Camera::COMPACT, 0x0C0C_0064, 6, 4),
        (Camera::PHONE, 0x0C0C_0087, 6, 4),
    ] {
        let [own, other] =
            [seed, seed + 0x0010_0000].map(|seed| camera.picture(1024, 768, TAKEN, seed));
        assert_ends_behind(
            4 * BLOCK,
            &own[..held * BLOCK],
            &other[(held + by) * BLOCK..],
        );
    }
}

/// Nothing foretells what lies below a plain sky, or within a bar. But there the evidence
/// does not fall, or the thumbnail makes up for it, or the pixels go on.
#[test]
fn a_piece_goes_on_where_little_foretells_its_picture() {
    let plain = |camera: Camera, seed| camera.picture(1024, 768, TAKEN, seed);
    let wide = |camera: Camera, seed| camera.picture(2048, 512, TAKEN, seed);
    let barred = |camera: Camera, seed| camera.picture_in_bars(1024, 768, TAKEN, seed, 85);
    for image in [
        plain(Camera::COMPACT, 0x0C0E_0318),
        plain(Camera::COMPACT, 0x0C0E_038A),
        wide(Camera::COMPACT, 0x0C0E_00B8),
        wide(Camera::PHONE, 0x0C0E_07E5),
        barred(Camera::PHONE, 0x0C0E_0339),
        barred(Camera::COMPACT, 0x0C0E_016A),
    ] {
        let held = image.len() / BLOCK - 3;
        assert_ends_behind(4 * BLOCK, &image[..held * BLOCK], &[]);
    }
}

/// A file lies on the clusters of its volume, and what was written over it since on those
/// of another. So its beginning can end anywhere within one of its own. A decoder gets over
/// a sector of text as often as not, and over that between two such ends.
#[test]
fn a_piece_ends_where_a_cluster_of_another_volume_begins() {
    let text = b"The quick brown fox jumps over the lazy dog. ".repeat(4096);
    for (camera, seed, behind) in [
        (Camera::COMPACT, 0x0C0D_0001, 1024),
        (Camera::COMPACT, 0x0C0D_0016, 512),
        (Camera::PHONE, 0x0C0D_0003, 1536),
        (Camera::PHONE, 0x0C0D_0004, 2048),
    ] {
        let [own, other] =
            [seed, seed + 0x0010_0000].map(|seed| camera.picture(1024, 768, TAKEN, seed));
        let (start, held) = (4 * BLOCK + behind, &own[..20 * BLOCK - behind]);
        assert_ends_behind(start, held, &other[24 * BLOCK..]);
        assert_ends_behind(start, held, &text);
    }
}

/// Checks that a photograph which begins at `start`, and of which `held` is left, ends
/// there when `other` lies behind that.
#[track_caller]
fn assert_ends_behind(start: usize, held: &[u8], other: &[u8]) {
    let first = range(start, held.len());
    let layout = Fragmented {
        disk: Disk::noisy(300 * BLOCK, 0x9A11_0000_0000_0006)
            .with(start, held)
            .with(start + held.len(), other)
            .into_bytes(),
        extents: vec![first],
        image: held.to_vec(),
    };
    let grid = Grid::of_blocks(start as u64);
    assert_eq!(joined_on(&layout, &[], grid).extents, [first]);

    let (src, end) = (&mut layout.source(), layout.disk.len() as u64);
    let scratch = &mut Scratch::new();
    let photograph = Photograph::read(src, first.start, end, grid, scratch);
    let photograph = photograph.expect(MEMORY).expect("a header that says all");
    let (beginning, _) = join::begin(src, &photograph, &Spans::default(), end, scratch);
    assert_eq!(beginning.range, first);
}

/// The end of a smaller picture lies behind the first piece, and behind that the
/// photograph seems to go on. Too many units say that it does not. The pixels are
/// torn most in the middle of the smaller one, but the photograph ended before it.
#[test]
fn a_photograph_ends_in_front_of_another_wherever_its_pixels_are_torn() {
    for (camera, seed, size, other, held) in [
        (Camera::COMPACT, 0x0927_01A3, (640, 480), 0x0928_026B, 24),
        (Camera::PHONE, 0x0927_018B, (512, 384), 0x0928_018B, 23),
    ] {
        let own = camera.picture(1024, 768, TAKEN, seed);
        let other = camera.picture(size.0, size.1, TAKEN, other);
        let end = &other[(other.len() / BLOCK - 8) * BLOCK..];
        let layout = Fragmented {
            disk: Disk::noisy(400 * BLOCK, 0x9A11_0000_0000_0001)
                .with(4 * BLOCK, &own[..held * BLOCK])
                .with((4 + held) * BLOCK, end)
                .with(300 * BLOCK, &own[26 * BLOCK..])
                .into_bytes(),
            extents: vec![range(4 * BLOCK, held * BLOCK)],
            image: own,
        };
        let path = joined(&layout, &[]);
        assert!(!path.is_whole, "{seed:x}: {path:?}");
        assert_eq!(path.extents, layout.extents, "{seed:x}");
    }
}

/// Whoever takes a scene twice moves in between. What the thumbnail and the row
/// above say of the one shot they say of the other, and here it has the right
/// number of units as well. The lines of its pixels lie elsewhere.
#[test]
fn another_shot_of_the_scene_is_no_rest_of_a_photograph() {
    for (seed, moved, held) in [
        (0x5C0E_0001, (6, 4), 14),
        (0x5C0E_0001, (6, 4), 43),
        (0x5C0E_0002, (6, 4), 14),
        (0x5C0E_0002, (6, 4), 19),
        // Here the picture tells as much of the one as of the other.
        (0x5C0E_001B, (0, 2), 14),
    ] {
        let (own, other) = shots(Camera::COMPACT, seed, [(0, 0), moved], held, 0);
        let (first, rest) = own.split_at(held * BLOCK);
        let torn = Disk::noisy(400 * BLOCK, 0x9A11_0000_0000_0003)
            .with(4 * BLOCK, first)
            .with(100 * BLOCK, &other);
        let whole = torn.clone().with(300 * BLOCK, rest);
        let layout = |disk: Disk| Fragmented {
            disk: disk.into_bytes(),
            extents: vec![
                range(4 * BLOCK, first.len()),
                range(300 * BLOCK, rest.len()),
            ],
            image: own.clone(),
        };

        let torn = layout(torn);
        let path = joined(&torn, &[]);
        assert!(!path.is_whole, "{seed:x}: {path:?}");
        assert_eq!(path.extents, torn.extents[..1], "{seed:x}");
        let whole = layout(whole);
        assert_joined(&joined(&whole, &[]), &whole);
    }
}

/// The same right behind the first piece, where nothing but the number of units
/// says that something is wrong. Then the pixels say where. That number can come
/// out by chance, so they are asked as well when it is right.
#[test]
fn a_piece_that_goes_on_as_another_shot_is_cut_where_that_begins() {
    for (camera, seed, moved, held, later) in [
        (Camera::COMPACT, 0x5C0E_0000, (38, 4), 19, -2),
        (Camera::COMPACT, 0x5C0E_0000, (38, 4), 38, -2),
        (Camera::COMPACT, 0x5C0E_0001, (38, 4), 19, -2),
        // This one is off by some levels, and leaves the range that they have.
        (Camera::PHONE, 0x5C0E_0007, (38, 4), 9, -2),
        (Camera::COMPACT, 0x5C0E_0004, (2, 0), 19, 0),
        (Camera::COMPACT, 0x5C0E_000C, (0, 2), 19, 0),
        (Camera::PHONE, 0x5C0E_0014, (3, 1), 14, 0),
        // Behind the last cluster of the other come its last few units.
        (Camera::COMPACT, 0x5C0E_2002, (0, 2), 7, 1),
    ] {
        let (own, other) = shots(camera, seed, [(0, 0), moved], held, later);
        let (first, rest) = own.split_at(held * BLOCK);
        let layout = Fragmented {
            disk: Disk::noisy(400 * BLOCK, 0x9A11_0000_0000_0004)
                .with(4 * BLOCK, first)
                .with(4 * BLOCK + first.len(), &other)
                .with(300 * BLOCK, rest)
                .into_bytes(),
            extents: vec![
                range(4 * BLOCK, first.len()),
                range(300 * BLOCK, rest.len()),
            ],
            image: own.clone(),
        };
        assert_joined(&joined(&layout, &[]), &layout);
    }
}

/// The other shot can lie in pieces as well, and the second of them joins the first
/// as it should. The pixels are asked where each piece goes on, then, and not only
/// in the last.
#[test]
fn another_shot_in_pieces_is_cut_where_the_first_of_them_begins() {
    for (camera, seed, moved, held, later) in [
        (Camera::COMPACT, 0x5C0E_1001, (3, 1), 25, 0),
        (Camera::COMPACT, 0x5C0E_100B, (2, 0), 34, -2),
        (Camera::COMPACT, 0x5C0E_100D, (0, 2), 15, 0),
        (Camera::PHONE, 0x5C0E_100B, (0, 2), 21, 0),
        (Camera::PHONE, 0x5C0E_100C, (6, 4), 13, -2),
        (Camera::PHONE, 0x5C0E_104D, (2, 0), 12, -2),
    ] {
        let (own, other) = shots(camera, seed, [(0, 0), moved], held, later);
        let (first, rest) = own.split_at(held * BLOCK);
        let (second, third) = other.split_at(4 * BLOCK);
        let gone = Disk::noisy(400 * BLOCK, 0x9A11_0000_0000_0004)
            .with(4 * BLOCK, first)
            .with(4 * BLOCK + first.len(), second)
            .with(200 * BLOCK, third);
        let there = gone.clone().with(300 * BLOCK, rest);
        let layout = |disk: Disk| Fragmented {
            disk: disk.into_bytes(),
            extents: vec![
                range(4 * BLOCK, first.len()),
                range(300 * BLOCK, rest.len()),
            ],
            image: own.clone(),
        };

        let gone = layout(gone);
        let path = joined(&gone, &[]);
        assert!(!path.is_whole, "{seed:x}: {path:?}");
        assert_eq!(path.extents, gone.extents[..1], "{seed:x}");
        let there = layout(there);
        assert_joined(&joined(&there, &[]), &there);
    }
}

/// The halves of two shots that have the right number of units together are an
/// image to every decoder. The pixels say where the second begins, and as they
/// say so of a whole photograph now and then, that alone takes nothing from it.
#[test]
fn a_photograph_whose_pixels_are_torn_stays_whole_when_nothing_else_goes_on() {
    let scratch = &mut Scratch::new();
    let mut torn = |image: &[u8]| {
        let (src, start) = (&mut Cursor::new(image), ByteOffset::new(0));
        let end = image.len() as u64;
        assert_eq!(
            carve::jpeg::validate(src, start, end, scratch).expect(MEMORY),
            Verdict::Whole(end)
        );
        let photograph = Photograph::read(src, start, end, Grid::default(), scratch);
        let photograph = photograph.expect(MEMORY).expect("a header that says all");
        join::torn(src, &photograph, end, scratch)
    };
    for (seed, moved, held) in [(0x5C0E_0004, (2, 0), 19), (0x5C0E_000C, (0, 2), 19)] {
        let (own, other) = shots(Camera::COMPACT, seed, [(0, 0), moved], held, 0);
        assert_eq!(torn(&own), None, "{seed:x}");
        let glued = [&own[..held * BLOCK], &other].concat();
        let broken = torn(&glued).expect("a second shot in it");
        let end = ByteOffset::new((held * BLOCK) as u64);
        assert_eq!(broken.break_at, end, "{seed:x}");

        let all = range(4 * BLOCK, glued.len());
        let layout = Fragmented {
            disk: Disk::noisy(400 * BLOCK, 0x9A11_0000_0000_000B)
                .with(4 * BLOCK, &glued)
                .into_bytes(),
            extents: vec![all],
            image: glued,
        };
        let path = joined(&layout, &[]);
        assert_joined(&path, &layout);
        assert!(path.weakest < 0.0, "{seed:x}: {path:?}");
    }
}

/// In a plain sky the pixels say nothing, and from there on the other shot goes
/// on from piece to piece as well as this one did. The number of its units says
/// that a join is wrong, and least speaks for the first. Where that number never
/// comes out, a join about which the pixels say nothing is none.
#[test]
fn a_join_in_a_plain_sky_stands_by_the_number_of_units_alone() {
    for (seed, moved, held, later) in [
        (0x5C0E_0001, [(38, 0), (0, 4)], 9, 2),
        (0x5C0E_0004, [(0, 0), (38, 4)], 8, -2),
    ] {
        let (own, other) = shots(Camera::COMPACT, seed, moved, held, later);
        let (second, third) = other.split_at(other.len() / 2 / BLOCK * BLOCK);
        let layout = Fragmented {
            disk: Disk::noisy(400 * BLOCK, 0x9A11_0000_0000_0005)
                .with(4 * BLOCK, &own[..held * BLOCK])
                .with(100 * BLOCK, second)
                .with(200 * BLOCK, third)
                .into_bytes(),
            extents: vec![range(4 * BLOCK, held * BLOCK)],
            image: own,
        };
        let (src, len) = (&mut Cursor::new(&layout.disk), layout.disk.len());
        let header = layout.extents[0].start;
        let (path, cost) = join_until(src, len, header, &[], Grid::default(), &|| false);
        let path = path.expect("nothing stopped it");
        assert!(!path.is_whole, "{seed:x}: {path:?}");
        assert_eq!(path.extents, layout.extents, "{seed:x}");
        assert!(cost.path_decodes < 10, "nowhere twice: {seed:x}: {cost:?}");
    }
}

/// Two pictures can be one but for how bright they are in part. When the image
/// ends with the right number of units by way of either, that does not choose
/// between them.
#[test]
fn of_two_places_that_tell_as_much_neither_is_taken() {
    let image = picture(0x0432_1015);
    let layout = fragmented(700 * BLOCK, &image, &[4 * BLOCK, 300 * BLOCK], BLOCK);
    let held = usize::try_from(layout.extents[0].len).expect("a small piece");
    let other = a_little_off(&image, held + 100..image.len());
    let with = |rest: &[u8]| {
        let mut layout = layout.clone();
        layout.disk[500 * BLOCK..][..rest.len()].copy_from_slice(rest);
        layout
    };
    let there = range(500 * BLOCK, image.len() - held);

    let torn = with(&other[held..]);
    let path = joined(&torn, &[]);
    assert!(!path.is_whole, "{path:?}");
    assert_eq!(path.extents, layout.extents[..1]);
    let mut places = path.undecided.expect("two places");
    places.sort_unstable();
    assert_eq!(places, [layout.extents[1].start, there.start]);

    // One of them is another file's, or both have the same bytes.
    assert_joined(&joined(&torn, &[there]), &layout);
    let path = joined(&with(&image[held..]), &[]);
    assert!(path.is_whole && path.undecided.is_none(), "{path:?}");
}

/// The same of a piece in the middle, behind which the photograph goes on alike.
#[test]
fn of_two_pieces_for_the_middle_neither_is_taken() {
    let image = picture(0x0432_1025);
    let starts = [4 * BLOCK, 300 * BLOCK, 150 * BLOCK];
    let mut layout = fragmented(700 * BLOCK, &image, &starts, BLOCK);
    let [first, middle] =
        [0, 1].map(|piece| usize::try_from(layout.extents[piece].len).expect("a small piece"));
    let other = a_little_off(&image, first + 100..first + middle);
    layout.disk[500 * BLOCK..][..middle].copy_from_slice(&other[first..][..middle]);

    let path = joined(&layout, &[]);
    assert!(!path.is_whole, "{path:?}");
    assert_eq!(path.extents, layout.extents[..1]);
    let mut places = path.undecided.expect("two places");
    places.sort_unstable();
    let there = range(500 * BLOCK, middle);
    assert_eq!(places, [layout.extents[1].start, there.start]);
    assert_joined(&joined(&layout, &[there]), &layout);
}

/// What the index keeps does not depend on how fine an encoder was, so a medium
/// is read once for all photographs with the same tables of codes.
#[test]
fn one_reading_serves_photographs_of_every_quality() {
    let fine = photo_jpeg_quality(1600, 1200, 0x0432_1016, 92);
    let coarse = photo_jpeg_quality(1600, 1200, 0x0432_1017, 60);
    let layout = fragmented(700 * BLOCK, &coarse, &[4 * BLOCK, 300 * BLOCK], BLOCK);
    let mut disk = layout.disk.clone();
    disk[500 * BLOCK..][..fine.len()].copy_from_slice(&fine);

    let (src, end) = (&mut Cursor::new(&disk), disk.len() as u64);
    let (grid, scratch, taken) = (Grid::default(), &mut Scratch::new(), Spans::default());
    let [reader, photograph] =
        [ByteOffset::new(500 * BLOCK as u64), layout.extents[0].start].map(|at| {
            Photograph::read(src, at, end, grid, scratch)
                .expect(MEMORY)
                .expect("a header")
        });
    assert_eq!(reader.header().coding(), photograph.header().coding());
    let mut strands = Strands::default();
    strands
        .read(src, reader.header(), 0..end, end, scratch)
        .expect(MEMORY);
    let ground = Ground {
        strands: &strands,
        taken: &taken,
        medium_len: end,
    };
    let (path, _) = join::assemble(src, &photograph, ground, scratch, &|| false);
    assert_joined(&path.expect("nothing stopped it"), &layout);
}

/// Another photograph of the same camera can carry the decoder on exactly where
/// one breaks off: the same tables, and as many blocks as are missing. Only the
/// picture shows that they are two.
#[test]
fn a_join_that_decodes_but_shows_is_no_file() {
    // Eighty blocks across, and a restart marker behind every ten. A join late
    // in a row shows below most of that row, and next to nothing beside it.
    for column in [0, 70] {
        a_join_is_judged_by_the_picture(30 * 80 + column);
    }
}

/// Two photographs, each split after `blocks` of its blocks: the first half of
/// one completes with its own second half and not with that of the other.
fn a_join_is_judged_by_the_picture(blocks: usize) {
    let photo = |seed| photo_jpeg_with_restarts(640, 480, seed, 10);
    let half = |image: &[u8]| {
        let mut markers = (0..image.len() - 1)
            .filter(|&at| image[at] == 0xFF && (0xD0..=0xD7).contains(&image[at + 1]));
        markers.nth(blocks / 10 - 1).expect("a marker there") + 2
    };
    let (own, other) = (photo(0x5EA7_0001), photo(0x5EA7_0002));
    let own = moved_to_a_block(&own, half(&own));
    let (held, rest) = own.split_at(half(&own));
    let strange = &other[half(&other)..];
    decode_rgba(Format::Jpeg, &[held, strange].concat()).expect("a picture, if not a photograph");

    let torn = Disk::noisy(192 * BLOCK, 0x0432_1004)
        .with(4 * BLOCK, held)
        .with(64 * BLOCK, strange);
    let whole = torn.clone().with(128 * BLOCK, rest);
    let layout = |disk: Disk| Fragmented {
        disk: disk.into_bytes(),
        extents: vec![range(4 * BLOCK, held.len()), range(128 * BLOCK, rest.len())],
        image: own.clone(),
    };

    let path = joined(&layout(torn), &[]);
    assert!(!path.is_whole && path.extents.len() == 1, "{path:?}");
    let whole = layout(whole);
    assert_joined(&joined(&whole, &[]), &whole);
}

/// The checksum of the chunk that goes across a join covers both sides of it,
/// so a PNG comes back wherever it was split and whichever way it went on.
#[test]
fn a_png_in_pieces_comes_back_wherever_it_was_split() {
    // What libpng writes, the most that encoders do, and one chunk for it all.
    for chunk in [8 << 10, 64 << 10, usize::MAX] {
        let image = photo_png(360, 240, 0x0432_1006, chunk);
        let blocks = image.len().div_ceil(BLOCK);
        assert!(blocks > 16, "larger than the chunks that end inside it");
        for held in 1..blocks {
            for rest in [1, 120] {
                let pieces = [(held, 60), (blocks - held, rest)];
                let layout = split(&image, 0, BLOCK, &pieces);
                assert_whole(walk(&layout, &[]), &layout);
            }
        }
    }

    let image = photo_png(300, 200, 0x0432_1007, 8 << 10);
    let layout = split(&image, 0, BLOCK, &[(5, 60), (4, 20), (3, 90), (64, 100)]);
    assert_whole(walk(&layout, &[]), &layout);
}

/// The join is proven by a length on one side of it and a whole checksum on
/// the other.
#[test]
fn a_png_cut_inside_a_length_or_a_checksum_is_not_found() {
    let plain = photo_png(120, 90, 0x0432_1009, 8 << 10);
    let ihdr_end = idat_payload_offset(&plain) - 8;
    let is_lost = |tail: &usize| {
        // As much text as leaves `tail` bytes behind the last place of the grid.
        let text = (tail + 2 * BLOCK - (plain.len() + 12) % BLOCK) % BLOCK;
        let length = u32::try_from(text).expect("less than a block");
        let mut chunk = [&length.to_be_bytes(), &b"tEXt"[..]].concat();
        chunk.resize(12 + text, 0);
        let mut image = plain.clone();
        image.splice(ihdr_end..ihdr_end, chunk);
        png_reseal(&mut image);

        let held = image.len() / BLOCK;
        assert_eq!(image.len() % BLOCK, *tail);
        let layout = split(&image, 0, BLOCK, &[(held, 60), (1, 100)]);
        let found = walk(&layout, &[]).reassembly;
        found.is_none_or(|found| {
            assert_eq!(found.extents, layout.extents);
            false
        })
    };
    // At the end of the file: a checksum and, behind it, the last chunk, which
    // is a length, four letters and a checksum.
    let lost: Vec<usize> = (1..=20).filter(is_lost).collect();
    assert_eq!(lost, [1, 2, 3, 9, 10, 11, 12, 13, 14, 15]);
}

/// Four letters name a chunk, and in text most places have four.
#[test]
fn a_png_is_looked_for_in_text_at_little_cost() {
    let image = photo_png(360, 240, 0x0432_1008, usize::MAX);
    let (header, held, rest) = (90 * BLOCK, 9 * BLOCK, 160 * BLOCK);
    // Of an odd length, so that every letter comes to stand on every place.
    let mut disk = b"Nothing here is a picture or goes on with one. ".repeat(16 << 10);
    disk[header..][..held].copy_from_slice(&image[..held]);
    let mut layout = Fragmented {
        disk,
        extents: vec![range(header, held), range(rest, image.len() - held)],
        image,
    };

    let attempt = walk(&layout, &[]);
    assert_eq!(attempt.reassembly, None);
    assert!(attempt.cost.hypotheses > 100, "{:?}", attempt.cost);
    assert_eq!(attempt.cost.probe_bytes, 0, "{:?}", attempt.cost);

    let missing = &layout.image[held..];
    layout.disk[rest..][..missing.len()].copy_from_slice(missing);
    let attempt = walk(&layout, &[]);
    let length = layout.image.len() as u64;
    assert!((1..=length).contains(&attempt.cost.probe_bytes));
    assert_whole(attempt, &layout);
}

/// Two artifacts over the same bytes would be two reports of one file, which
/// no merge can join because their hashes differ.
#[test]
fn bytes_another_recovery_already_claimed_are_not_offered_to_a_search() {
    let starts = [4 * BLOCK, 300 * BLOCK];
    let drawing = photo_png(300, 200, 0x0432_1002, 8 << 10);
    let drawing = fragmented(450 * BLOCK, &drawing, &starts, BLOCK);
    assert_whole(walk(&drawing, &[]), &drawing);
    assert_eq!(walk(&drawing, &drawing.extents[1..]).reassembly, None);

    let photo = fragmented(450 * BLOCK, &picture(0x0432_1002), &starts, BLOCK);
    assert_joined(&joined(&photo, &[]), &photo);
    let path = joined(&photo, &photo.extents[1..]);
    assert!(!path.is_whole && path.extents.len() == 1, "{path:?}");
}

/// An erased area decodes as flat blocks for as long as it lasts, and most of a
/// disk can be one.
#[test]
fn a_search_does_not_decode_its_way_through_an_erased_area() {
    const ERASED: usize = 64 * BLOCK;
    let [torn, other] = [0x0432_100C, 0x0432_100D].map(|seed| photo_jpeg(640, 480, seed));
    let mut disk = vec![0; 32 * ERASED];
    disk[..4 * BLOCK].copy_from_slice(&torn[..4 * BLOCK]);
    // A block of another photograph in front of each.
    for start in (ERASED..disk.len()).step_by(ERASED) {
        disk[start..][..BLOCK].copy_from_slice(&other[4 * BLOCK..5 * BLOCK]);
    }
    let reads = Reads::new();
    let (src, len) = (&mut reads.watching(Cursor::new(&disk)), disk.len());
    let header = ByteOffset::new(0);
    let (path, cost) = join_until(src, len, header, &[], Grid::default(), &|| false);
    assert!(!path.expect("nothing stopped it").is_whole);
    assert!(cost.hypotheses > 0, "{cost:?}");
    // The index reads all of it once, and the search but a few blocks of it.
    let read = reads.bytes();
    assert!(read < 2 * len as u64, "{read} bytes of {len}");
}

/// A fragment behind the header runs forward from there and can reach back over
/// it. This PNG is made to decode whole that way: what follows its first three
/// blocks is one more block and then its own beginning again.
#[test]
fn no_byte_is_reported_twice_in_one_image() {
    let remark = |data: &[u8]| {
        let length = u32::try_from(data.len()).expect("a small chunk");
        let named = [&b"noTe"[..], data].concat();
        let checksum = crc32fast::hash(&named);
        [
            &length.to_be_bytes(),
            named.as_slice(),
            &checksum.to_be_bytes(),
        ]
        .concat()
    };
    let small = png(8, 8);
    let (header, picture) = small.split_at(33);
    let noise = Disk::noisy(4 * BLOCK, 0x0432_1001).into_bytes();
    let (extra, noise) = noise.split_at(BLOCK);

    // The first remark ends where the data of the second begin, three blocks in,
    // and holds the end of the file behind its first 64 bytes.
    let room = 3 * BLOCK - header.len() - 12 - 8;
    let beginning = [header, &remark(&noise[..room])[..8 + 64]].concat();
    let repeated = [extra, &beginning].concat();
    let rest = [&remark(&repeated), picture].concat();
    let ending = &rest[8 + repeated.len()..];
    let first = [&noise[..64], ending, &noise[64 + ending.len()..room]].concat();
    let image = [header, &remark(&first), &rest].concat();

    let (held, missing) = image.split_at(3 * BLOCK);
    assert!([extra, held].concat().starts_with(missing));
    let layout = |disk: Disk| Fragmented {
        disk: disk.into_bytes(),
        extents: vec![
            range(8 * BLOCK, held.len()),
            range(20 * BLOCK, missing.len()),
        ],
        image: image.clone(),
    };
    let torn = Disk::filled(64 * BLOCK)
        .with(7 * BLOCK, extra)
        .with(8 * BLOCK, held);

    let whole = layout(torn.clone().with(20 * BLOCK, missing));
    assert_whole(walk(&whole, &[]), &whole);
    assert_eq!(walk(&layout(torn), &[]).reassembly, None);
}

#[test]
fn the_hypothesis_budget_bounds_the_search() {
    let drawing = photo_png(300, 200, 0x0432_100A, 8 << 10);
    let drawing = fragmented(64 * BLOCK, &drawing, &[4 * BLOCK, 40 * BLOCK], BLOCK);
    let one = Limits {
        max_hypotheses: 1,
        ..Limits::default()
    };
    let attempt = walk_within(&drawing, &[], one);
    assert_eq!(attempt.reassembly, None);
    assert_eq!(attempt.cost.hypotheses, 1);
}

/// A filesystem allocates in clusters counted from its own start, so the
/// fragments of a volume that begins between two clusters lie off the grid
/// counted from the start of the medium.
#[test]
fn the_search_steps_on_the_volume_grid_rather_than_the_medium_one() {
    let (volume, cluster) = (BLOCK, 2 * BLOCK);
    let counted_from = |origin: usize| {
        let unit = NonZero::new(cluster as u64).expect("a cluster has bytes");
        Grid::new(unit, origin as u64)
    };
    let pieces = [(1, 0), (2, 6), (32, 14)];

    let drawing = photo_png(300, 200, 0x0432_1005, 8 << 10);
    let drawing = split(&drawing, volume, cluster, &pieces);
    let within = |origin| Limits {
        grid: counted_from(origin),
        ..Limits::default()
    };
    assert_eq!(walk_within(&drawing, &[], within(0)).reassembly, None);
    assert_whole(walk_within(&drawing, &[], within(volume)), &drawing);

    let pieces = [(12, 0), (12, 26), (64, 50)];
    let photo = split(&picture(0x0432_1005), volume, cluster, &pieces);
    assert!(!joined_on(&photo, &[], counted_from(0)).is_whole);
    assert_joined(&joined_on(&photo, &[], counted_from(volume)), &photo);
}

/// A used disk holds far more icons than photographs, and the header of a PNG
/// states its size before any data.
#[test]
fn a_fragmented_png_declares_its_size_so_a_search_can_skip_the_small_ones() {
    let half_of = |image: &[u8]| {
        let disk = Disk::filled(64 * BLOCK)
            .with(4 * BLOCK, &image[..image.len() / 2])
            .into_bytes();
        break_of(&disk, ByteOffset::new(4 * BLOCK as u64))
    };

    let icon = half_of(&icon_png(48, 0x51CE));
    assert_eq!(icon.declared, Some((48, 48)));
    assert!(!icon.clears(300));
    assert!(icon.clears(0), "no floor leaves nothing out");

    let picture = half_of(&png(1600, 40));
    assert_eq!(picture.declared, Some((1600, 40)));
    assert!(picture.clears(300));
}

/// How many broken photographs declare restart markers is how many a graft
/// could ever enter, and the report counts them from here.
#[test]
fn a_broken_candidate_reports_whether_its_frame_declares_restart_markers() {
    let marked = photo_jpeg_with_restarts(320, 240, 0x5EED_0000_0000_0007, 4);
    for (image, expected) in [(marked, true), (photograph(), false)] {
        let layout = fragmented(96 * BLOCK, &image, &[4 * BLOCK, 24 * BLOCK], BLOCK);
        let broken = break_of(&layout.disk, layout.extents[0].start);
        assert_eq!(broken.restarts > 0, expected, "{broken:?}");
    }
}

/// What a search is told to stop with keeps it from going on.
#[test]
fn a_search_ends_when_it_is_told_to() {
    let starts = [4 * BLOCK, 300 * BLOCK];
    let in_two = |image: &[u8]| fragmented(450 * BLOCK, image, &starts, BLOCK);

    let drawing = in_two(&photo_png(300, 200, 0x0432_100B, 8 << 10));
    let attempt = walk_until(&drawing, &[], Limits::default(), &|| true);
    assert_eq!(attempt.reassembly, None);
    assert_eq!(attempt.cost.hypotheses, 0);

    let photo = in_two(&picture(0x0432_100B));
    let (src, len) = (&mut photo.source(), photo.disk.len());
    let header = photo.extents[0].start;
    let (stopped, _) = join_until(src, len, header, &[], Grid::default(), &|| true);
    assert_eq!(stopped, None);
}

#[test]
fn a_reference_lends_a_header_that_reproduces_its_own_file() {
    for (photo, stated) in [
        (photo_jpeg(160, 120, 0x5EED_0000_0000_0001), (160, 120)),
        // Three components, two of them sampled at half the size.
        (photo_jpeg_rgb(96, 64, 0x5EED_0000_0000_0008), (96, 64)),
    ] {
        let reference = Reference::read(&photo).expect("a usable reference");
        assert_eq!(reference.dimensions(), stated);

        let picture = &photo[reference.prefix().len()..photo.len() - 2];
        assert_eq!(reference.graft(picture), photo);
    }
}

#[test]
fn a_reference_decodes_a_siblings_entropy_data() {
    let reference = photo_jpeg(160, 120, 0x5EED_0000_0000_0002);
    let sibling = photo_jpeg(160, 120, 0x5EED_0000_0000_0003);
    let reference = Reference::read(&reference).expect("a usable reference");
    let header = Reference::read(&sibling)
        .expect("a photograph")
        .prefix()
        .len();

    let grafted = reference.graft(&sibling[header..sibling.len() - 2]);

    let picture = decode_rgba(Format::Jpeg, &grafted).expect("a picture");
    assert_eq!((picture.width(), picture.height()), (160, 120));
}

#[test]
fn a_reference_reports_what_is_wrong_with_it_rather_than_guessing() {
    let photo = photo_jpeg(64, 64, 0x5EED_0000_0000_0007);
    let marker = |kind: u8| {
        photo
            .windows(2)
            .position(|pair| pair == [0xFF, kind])
            .expect("the fixture holds this marker")
    };
    // Each scan of a progressive frame has tables of its own, so the header of
    // one decodes nothing of another.
    let mut progressive = photo.clone();
    progressive[marker(0xC0) + 1] = 0xC2;

    for (bytes, fault) in [
        (progressive.as_slice(), Fault::NotSequential),
        (b"not a jpeg at all", Fault::NotJpeg),
        (&photo[..2], Fault::NoScan),
        (&photo[..marker(0xDA)], Fault::NoScan),
        (&photo[..marker(0xC4) + 10], Fault::Truncated),
    ] {
        assert_eq!(
            Reference::read(bytes).expect_err("no reference").fault,
            fault
        );
    }
}

/// Four megabytes of noise with the second half of `photo` in them, and no
/// header.
fn headerless(photo: &[u8], reference: &Reference) -> Vec<u8> {
    let picture = &photo[reference.prefix().len()..photo.len() - 2];
    Disk::noisy(4 << 20, 0x0A0F_0000_0000_0001)
        .with(1 << 20, &picture[picture.len() / 2..])
        .into_bytes()
}

/// Sweeps all of `disk`: how many runs were entered, and what they gave.
fn sweep(disk: &[u8], reference: &Reference) -> (usize, Vec<Grafted>) {
    let mut found = Vec::new();
    let entered = graft::sweep(
        &mut Cursor::new(disk),
        range(0, disk.len()),
        reference,
        |grafted| found.push(grafted),
        &|| false,
    );
    (entered, found)
}

#[test]
fn a_headerless_fragment_is_recovered_as_pixels_at_the_floor_tier() {
    let photo = photo_jpeg_with_restarts(1024, 768, 0x0A0F_0000_0000_0002, 2);
    let reference = Reference::read(&photo).expect("a usable reference");

    let (entered, found) = sweep(&headerless(&photo, &reference), &reference);

    assert!(entered > 0);
    assert!(!found.is_empty());
    for grafted in &found {
        assert_eq!(grafted.dimensions, (1024, 768), "the reference's frame");
        let picture = decode_rgba(Format::Jpeg, &grafted.bytes).expect("a picture");
        let shades: HashSet<_> = picture.rgba().as_chunks::<4>().0.iter().collect();
        assert!(shades.len() > 64, "{} colours are no picture", shades.len());

        // Below everything whose bytes lay on the medium as they are reported.
        assert_eq!(grafted.confidence, Confidence::Grafted);
        assert!(grafted.confidence < Confidence::PartialOrThumbnail);
    }
}

#[test]
fn a_medium_with_no_entropy_data_yields_nothing() {
    let photo = photo_jpeg_with_restarts(128, 96, 0x0A0F_0000_0000_0004, 2);
    let reference = Reference::read(&photo).expect("a usable reference");
    let noise = Disk::noisy(2 << 20, 0x0A0F_0000_0000_0003).into_bytes();

    let (_, found) = sweep(&noise, &reference);

    assert_eq!(found.len(), 0, "a picture made of noise");
}

/// Only at a restart marker is the decoder's state known without the bytes
/// before it.
#[test]
fn a_fragment_with_no_restart_marker_is_not_entered() {
    let photo = photo_jpeg(1024, 768, 0x0A0F_0000_0000_0005);
    let reference = Reference::read(&photo).expect("a usable reference");

    let (_, found) = sweep(&headerless(&photo, &reference), &reference);

    assert_eq!(found.len(), 0, "a picture entered nowhere in particular");
}

#[test]
fn a_cancelled_sweep_keeps_what_it_found_and_reads_no_further() {
    let photo = photo_jpeg_with_restarts(1024, 768, 0x0A0F_0000_0000_0002, 2);
    let reference = Reference::read(&photo).expect("a usable reference");
    // Two windows of the sweep, with the same fragment in each.
    let disk = headerless(&photo, &reference).repeat(2);
    let (_, whole) = sweep(&disk, &reference);

    let found = RefCell::new(Vec::new());
    graft::sweep(
        &mut Cursor::new(&disk),
        range(0, disk.len()),
        &reference,
        |grafted| found.borrow_mut().push(grafted.at),
        &|| !found.borrow().is_empty(),
    );

    let found = found.into_inner();
    assert_ne!(whole.len(), 0, "there is nothing to find");
    assert_eq!(found.len() * 2, whole.len(), "the second was not read");
}
