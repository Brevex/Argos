//! Putting together the images that a medium holds in pieces.
//!
//! Every test plants an image in a layout it chose, so what comes back is held
//! to the planted extents and bytes. How often that works on a disk that was
//! not arranged for it is in `recovery_rate.rs`.

use std::io::{Cursor, Read, Seek};
use std::num::NonZero;
use std::ops::ControlFlow;

use argos_engine::carve::entropy::{JpegHeader, ScanSource};
use argos_engine::carve::join::{self, Assembly, Photograph, SearchArea};
use argos_engine::carve::png::{Attempt, PieceSearch, SearchLimits};
use argos_engine::carve::raster::decode_rgba;
use argos_engine::carve::runs::DecodableRuns;
use argos_engine::carve::{
    self, BLOCK_BYTES as BLOCK, BrokenImage, ClusterGrid, Cost, Scratch, Verdict,
};
use argos_engine::finding::{ByteOffset, ByteRange, Format, Spans};
use argos_engine::fixture::ReadCounter;
use argos_engine::fixture::images::{
    Camera, Disk, Fragmented, fragmented, icon_png, idat_payload_offset, photo_jpeg,
    photo_jpeg_with_quality, photo_jpeg_with_restarts, photo_png, png, update_png_checksums,
    with_brightness_shift,
};

const MEMORY: &str = "memory has no bad sectors";

/// When all of the photographs below were taken.
const TAKEN: &str = "2008:07:12 15:30:00";

/// What a camera takes, with a thumbnail in its EXIF: 34 blocks or more.
fn picture(seed: u64) -> Vec<u8> {
    Camera::COMPACT.picture((1024, 768), TAKEN, seed)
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
    let header = JpegHeader::read(src, ByteOffset::new(0), end, scratch);
    let (header, data) = header.expect(MEMORY).expect("a header");
    let begins = usize::try_from(data.byte_offset()).expect("inside the image");
    let mut ends = vec![begins];
    let source = ScanSource {
        src: &mut Cursor::new(&image[begins..]),
        header: &header,
        limit: end - data.byte_offset(),
        scratch,
    };
    let whole = source.follow(data, 0, |unit| {
        ends.push(begins + usize::try_from(unit.next.byte_offset()).expect("inside the image"));
        ControlFlow::Continue(())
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
    let [own, other] = moved.map(|moved| camera.picture_moved((1024, 768), TAKEN, seed, moved));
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
fn break_of(disk: &[u8], header: ByteOffset) -> BrokenImage {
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
    walk_within(layout, claimed, SearchLimits::default())
}

fn walk_within(layout: &Fragmented, claimed: &[ByteRange], limits: SearchLimits) -> Attempt {
    walk_until(layout, claimed, limits, &|| false)
}

fn walk_until(
    layout: &Fragmented,
    claimed: &[ByteRange],
    limits: SearchLimits,
    stop: &dyn Fn() -> bool,
) -> Attempt {
    let broken = break_of(&layout.disk, layout.extents[0].start);
    let search = PieceSearch {
        src: &mut layout.source(),
        medium_len: layout.disk.len() as u64,
        taken: &claimed.iter().copied().collect(),
        limits,
        must_stop: stop,
        scratch: &mut Scratch::new(),
    };
    search.run(broken).expect(MEMORY)
}

/// Puts the photograph together that begins at `header`, from all of a medium of
/// `len` bytes that nobody has `claimed`. There is no path when `stop` ended that.
fn join_until(
    src: &mut (impl Read + Seek),
    len: usize,
    header: ByteOffset,
    claimed: &[ByteRange],
    grid: ClusterGrid,
    stop: &dyn Fn() -> bool,
) -> (Option<Assembly>, Cost) {
    let (taken, end): (Spans, _) = (claimed.iter().copied().collect(), len as u64);
    let scratch = &mut Scratch::new();
    let photograph = Photograph::read(src, header, end, grid, scratch);
    let photograph = photograph.expect(MEMORY).expect("a header that says all");
    let mut strands = DecodableRuns::default();
    let source = ScanSource {
        src,
        header: photograph.header(),
        limit: end,
        scratch,
    };
    strands.read(source, 0..end).expect(MEMORY);
    let ground = SearchArea {
        runs: &strands,
        taken: &taken,
        medium_len: end,
    };
    join::assemble(src, &photograph, ground, scratch, stop)
}

/// Puts the photograph of `layout` together, from all that nobody has `claimed`.
fn joined(layout: &Fragmented, claimed: &[ByteRange]) -> Assembly {
    joined_on(layout, claimed, ClusterGrid::default())
}

fn joined_on(layout: &Fragmented, claimed: &[ByteRange], grid: ClusterGrid) -> Assembly {
    let (src, len) = (&mut layout.source(), layout.disk.len());
    let header = layout.extents[0].start;
    let (path, _) = join_until(src, len, header, claimed, grid, &|| false);
    path.expect("nothing stopped it")
}

/// Asserts that `path` is all of the photograph of `layout`, from where it was
/// planted.
fn assert_joined(path: &Assembly, layout: &Fragmented) {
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
        let image = camera.picture((1024, 768), TAKEN, seed);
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
        let (path, cost) = join_until(src, len, header, &[], ClusterGrid::default(), &|| false);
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
            let (src, grid) = (&mut Cursor::new(medium), ClusterGrid::default());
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
    let shown = Camera::COMPACT.letterboxed_picture((1024, 768), TAKEN, 0x0B0A_0004, 85);
    let without_thumbnail =
        Camera::PHONE.letterboxed_picture((2048, 1536), TAKEN, 0x0B0A_0005, 256);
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
            [seed, seed + 0x0010_0000].map(|seed| camera.picture((width, height), TAKEN, seed));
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
            let image = camera.picture((width, height), TAKEN, seed);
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
            [seed, seed + 0x0010_0000].map(|seed| camera.picture((1024, 768), TAKEN, seed));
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
    let plain = |camera: Camera, seed| camera.picture((1024, 768), TAKEN, seed);
    let wide = |camera: Camera, seed| camera.picture((2048, 512), TAKEN, seed);
    let barred = |camera: Camera, seed| camera.letterboxed_picture((1024, 768), TAKEN, seed, 85);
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
            [seed, seed + 0x0010_0000].map(|seed| camera.picture((1024, 768), TAKEN, seed));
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
    let grid = ClusterGrid::of_blocks(start as u64);
    assert_eq!(joined_on(&layout, &[], grid).extents, [first]);

    let (src, end) = (&mut layout.source(), layout.disk.len() as u64);
    let scratch = &mut Scratch::new();
    let photograph = Photograph::read(src, first.start, end, grid, scratch);
    let photograph = photograph.expect(MEMORY).expect("a header that says all");
    let (beginning, _) =
        join::follow_first_piece(src, &photograph, &Spans::default(), end, scratch);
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
        let own = camera.picture((1024, 768), TAKEN, seed);
        let other = camera.picture(size, TAKEN, other);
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
        let photograph = Photograph::read(src, start, end, ClusterGrid::default(), scratch);
        let photograph = photograph.expect(MEMORY).expect("a header that says all");
        join::find_break(src, &photograph, end, scratch)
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
        assert!(path.certainty < 0.0, "{seed:x}: {path:?}");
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
        let (path, cost) = join_until(src, len, header, &[], ClusterGrid::default(), &|| false);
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
    let other = with_brightness_shift(&image, held + 100..image.len());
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
    let mut places = path.possible_continuations.expect("two places");
    places.sort_unstable();
    assert_eq!(places, [layout.extents[1].start, there.start]);

    // One of them is another file's, or both have the same bytes.
    assert_joined(&joined(&torn, &[there]), &layout);
    let path = joined(&with(&image[held..]), &[]);
    assert!(
        path.is_whole && path.possible_continuations.is_none(),
        "{path:?}"
    );
}

/// The same of a piece in the middle, behind which the photograph goes on alike.
#[test]
fn of_two_pieces_for_the_middle_neither_is_taken() {
    let image = picture(0x0432_1025);
    let starts = [4 * BLOCK, 300 * BLOCK, 150 * BLOCK];
    let mut layout = fragmented(700 * BLOCK, &image, &starts, BLOCK);
    let [first, middle] =
        [0, 1].map(|piece| usize::try_from(layout.extents[piece].len).expect("a small piece"));
    let other = with_brightness_shift(&image, first + 100..first + middle);
    layout.disk[500 * BLOCK..][..middle].copy_from_slice(&other[first..][..middle]);

    let path = joined(&layout, &[]);
    assert!(!path.is_whole, "{path:?}");
    assert_eq!(path.extents, layout.extents[..1]);
    let mut places = path.possible_continuations.expect("two places");
    places.sort_unstable();
    let there = range(500 * BLOCK, middle);
    assert_eq!(places, [layout.extents[1].start, there.start]);
    assert_joined(&joined(&layout, &[there]), &layout);
}

/// What the index keeps does not depend on how fine an encoder was, so a medium
/// is read once for all photographs with the same tables of codes.
#[test]
fn one_reading_serves_photographs_of_every_quality() {
    let fine = photo_jpeg_with_quality(1600, 1200, 0x0432_1016, 92);
    let coarse = photo_jpeg_with_quality(1600, 1200, 0x0432_1017, 60);
    let layout = fragmented(700 * BLOCK, &coarse, &[4 * BLOCK, 300 * BLOCK], BLOCK);
    let mut disk = layout.disk.clone();
    disk[500 * BLOCK..][..fine.len()].copy_from_slice(&fine);

    let (src, end) = (&mut Cursor::new(&disk), disk.len() as u64);
    let (grid, scratch, taken) = (
        ClusterGrid::default(),
        &mut Scratch::new(),
        Spans::default(),
    );
    let [reader, photograph] =
        [ByteOffset::new(500 * BLOCK as u64), layout.extents[0].start].map(|at| {
            Photograph::read(src, at, end, grid, scratch)
                .expect(MEMORY)
                .expect("a header")
        });
    assert_eq!(
        reader.header().coding_key(),
        photograph.header().coding_key()
    );
    let mut strands = DecodableRuns::default();
    let source = ScanSource {
        src,
        header: reader.header(),
        limit: end,
        scratch,
    };
    strands.read(source, 0..end).expect(MEMORY);
    let ground = SearchArea {
        runs: &strands,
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
        update_png_checksums(&mut image);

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
    let reads = ReadCounter::default();
    let (src, len) = (&mut reads.counting(Cursor::new(&disk)), disk.len());
    let header = ByteOffset::new(0);
    let (path, cost) = join_until(src, len, header, &[], ClusterGrid::default(), &|| false);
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
    let one = SearchLimits {
        max_hypotheses: 1,
        ..SearchLimits::default()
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
        ClusterGrid::new(unit, origin as u64)
    };
    let pieces = [(1, 0), (2, 6), (32, 14)];

    let drawing = photo_png(300, 200, 0x0432_1005, 8 << 10);
    let drawing = split(&drawing, volume, cluster, &pieces);
    let within = |origin| SearchLimits {
        grid: counted_from(origin),
        ..SearchLimits::default()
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
    assert_eq!(icon.declared_size, Some((48, 48)));
    assert!(!icon.meets_min_long_side(300));
    assert!(icon.meets_min_long_side(0), "no floor leaves nothing out");

    let picture = half_of(&png(1600, 40));
    assert_eq!(picture.declared_size, Some((1600, 40)));
    assert!(picture.meets_min_long_side(300));
}

/// What a search is told to stop with keeps it from going on.
#[test]
fn a_search_ends_when_it_is_told_to() {
    let starts = [4 * BLOCK, 300 * BLOCK];
    let in_two = |image: &[u8]| fragmented(450 * BLOCK, image, &starts, BLOCK);

    let drawing = in_two(&photo_png(300, 200, 0x0432_100B, 8 << 10));
    let attempt = walk_until(&drawing, &[], SearchLimits::default(), &|| true);
    assert_eq!(attempt.reassembly, None);
    assert_eq!(attempt.cost.hypotheses, 0);

    let photo = in_two(&picture(0x0432_100B));
    let (src, len) = (&mut photo.source(), photo.disk.len());
    let header = photo.extents[0].start;
    let (stopped, _) = join_until(src, len, header, &[], ClusterGrid::default(), &|| true);
    assert_eq!(stopped, None);
}

/// Photographs of which some is gone, put together around that.
///
/// Every test writes over the parts of a photograph that it chose. So it is known
/// where on the disk the others lie, and what each of its pixels was.
mod rebuild {
    use std::io::Cursor;
    use std::ops::Range;
    use std::slice;

    use argos_engine::carve::compose::{Composed, compose};
    use argos_engine::carve::entropy::{JpegHeader, ScanSource};
    use argos_engine::carve::join::Photograph;
    use argos_engine::carve::raster::decode_rgba;
    use argos_engine::carve::rebuild::{self, Leftovers, Rebuilt};
    use argos_engine::carve::runs::DecodableRuns;
    use argos_engine::carve::{self, BLOCK_BYTES as BLOCK, ClusterGrid, Scratch, Verdict};
    use argos_engine::finding::{ByteOffset, ByteRange, Format, PixelImage, ResumePoint, Spans};
    use argos_engine::fixture::images::{Camera, Disk, Noise};

    const MEMORY: &str = "memory has no bad sectors";

    /// When all of the photographs below were taken.
    const TAKEN: &str = "2008:07:12 15:30:00";

    /// The block of its disk that a photograph begins in.
    const AT: usize = 4 * BLOCK;

    /// A photograph on a disk, and which of its bytes were written over.
    struct Holed {
        disk: Vec<u8>,
        /// Where on the disk it begins.
        at: usize,
        image: Vec<u8>,
        /// In the order of the photograph.
        gone: Vec<Range<usize>>,
    }

    impl Holed {
        /// `image` with `written` in place of the blocks `gone`.
        fn new(image: Vec<u8>, gone: Range<usize>, written: &[u8]) -> Self {
            Self::lying(0, image, gone, written)
        }

        /// `image` with the bytes of `written`, one after the other, in place of the blocks of
        /// each of the holes.
        fn with_holes(image: Vec<u8>, gone: &[Range<usize>], written: &[u8]) -> Self {
            Self::on_a_disk(0, image, gone, written)
        }

        /// `image` that begins so many bytes `behind` a block of the disk. What was written over
        /// it lies on the blocks all the same.
        fn lying(behind: usize, image: Vec<u8>, gone: Range<usize>, written: &[u8]) -> Self {
            Self::on_a_disk(behind, image, &[gone], written)
        }

        fn on_a_disk(behind: usize, image: Vec<u8>, gone: &[Range<usize>], written: &[u8]) -> Self {
            let at = AT + behind;
            let mut disk = Disk::noisy(at + image.len() + 64 * BLOCK, 0x9A11_0000_0000_0001);
            disk = disk.with(at, &image);
            let (mut written, mut holes) = (written, Vec::new());
            for gone in gone {
                let gone = gone.start * BLOCK - behind..gone.end * BLOCK - behind;
                let (here, rest) = written.split_at(gone.len());
                disk = disk.with(at + gone.start, here);
                holes.push(gone);
                written = rest;
            }
            Self {
                disk: disk.into_bytes(),
                at,
                image,
                gone: holes,
            }
        }

        /// What is found when only the bytes in front of the first hole are known.
        fn rebuilt(&self) -> Option<Rebuilt> {
            self.rebuilt_with(self.gone[0].start, &[])
        }

        /// What is found when the first `held` bytes are known, and nobody has any but those
        /// `taken`.
        fn rebuilt_with(&self, held: usize, taken: &[ByteRange]) -> Option<Rebuilt> {
            let (src, end) = (&mut Cursor::new(&self.disk), self.disk.len() as u64);
            let (scratch, start) = (&mut Scratch::new(), ByteOffset::new(self.at as u64));
            let grid = ClusterGrid::of_blocks(start.get());
            let photograph = Photograph::read(src, start, end, grid, scratch);
            let photograph = photograph.expect(MEMORY).expect("a header that says all");
            let mut strands = DecodableRuns::default();
            let source = ScanSource {
                src,
                header: photograph.header(),
                limit: end,
                scratch,
            };
            strands.read(source, 0..end).expect(MEMORY);
            let known = [range(self.at, held)];
            let taken: Spans = taken.iter().chain(&known).copied().collect();
            let leftovers = Leftovers {
                image_ends: &strands.image_ends(),
                orphans: &strands.orphans(&taken),
                taken: &taken,
            };
            rebuild::find_remaining_parts(src, &photograph, &known, leftovers, scratch).0
        }

        /// The file made of the beginning and of what the photograph goes on with.
        fn composed(&self, rebuilt: &Rebuilt) -> Composed {
            let (data, extents) = self.parts(rebuilt);
            let rests: Vec<ResumePoint> =
                rebuilt.parts.iter().map(|part| part.resume_point).collect();
            let composed = compose(None, &data, &extents, &rests, &mut Scratch::new());
            composed.expect("parts of a photograph")
        }

        /// The bytes of the beginning and of what the photograph goes on with, and where they
        /// lie.
        fn parts(&self, rebuilt: &Rebuilt) -> (Vec<u8>, Vec<ByteRange>) {
            let inside = |at: u64| usize::try_from(at).expect("inside the disk");
            let beginning = range(self.at, inside(rebuilt.first_piece_len));
            let extents = [beginning].into_iter();
            let extents: Vec<ByteRange> = extents
                .chain(rebuilt.parts.iter().map(|part| part.range))
                .collect();
            let data = extents.iter().flat_map(|extent| {
                &self.disk[inside(extent.start.get())..inside(extent.end_saturating().get())]
            });
            (data.copied().collect(), extents)
        }

        /// Asserts that the photograph has nothing but its beginning on its disk.
        fn assert_without_end(&self, what: &str) {
            let rebuilt = self.rebuilt();
            assert!(rebuilt.is_none(), "{what}: {rebuilt:?}");
        }

        /// The bytes of the photograph behind each hole and in front of the next one.
        fn left(&self) -> Vec<Range<usize>> {
            let ends = self.gone[1..].iter().map(|gone| gone.start);
            let left = self.gone.iter().zip(ends.chain([self.image.len()]));
            let left = left.map(|(gone, end)| gone.end..end);
            left.filter(|left| !left.is_empty()).collect()
        }

        /// Asserts that `rebuilt` has all that is left of the photograph but a few units, and
        /// that the file made of it shows what the photograph did.
        fn assert_rebuilt(&self, rebuilt: &Rebuilt) {
            self.assert_made_of(rebuilt, &self.left());
        }

        /// Asserts that the photograph goes on with these bytes of it but a few, and that the
        /// file made of them shows what it did.
        fn assert_made_of(&self, rebuilt: &Rebuilt, left: &[Range<usize>]) {
            /// Pixels that take some of their colour from those beside them.
            const BLURRED: u32 = 2;
            /// How far off the brightness may be, which follows from a thumbnail.
            const LEVELS: u8 = 8;

            assert!(
                rebuilt.first_piece_len <= self.gone[0].start as u64,
                "{rebuilt:?}"
            );
            assert_eq!(rebuilt.parts.len(), left.len(), "{rebuilt:?}");
            for (part, left) in rebuilt.parts.iter().zip(left) {
                let Range { start, end } = Range::from(part.range);
                let own = [start, end].map(|at| usize::try_from(at).expect("inside the disk"));
                let [start, end] = own.map(|at| at - self.at);
                // What something was written over ends with a cluster.
                let cluster = (self.at + left.start).next_multiple_of(BLOCK) - self.at;
                let begins = left.start..cluster + BLOCK;
                assert!(begins.contains(&start), "{start} of {left:?}");
                assert_eq!(end, left.end, "the end of {left:?}");
            }

            let made = self.composed(rebuilt);
            let (src, len) = (&mut Cursor::new(&made.bytes), made.bytes.len() as u64);
            let start = ByteOffset::new(0);
            let verdict = carve::validate(Format::Jpeg, src, start, len, &mut Scratch::new());
            assert_eq!(verdict.expect(MEMORY), Verdict::Whole(len));

            // No bit of the beginning is another one.
            let [own, new] = [&self.image, &made.bytes].map(|jpeg| pixels(jpeg));
            let (all, first) = (0..own.width(), made.missing_rows[0][0]);
            let above = furthest_off(&own, &new, 0..first.saturating_sub(BLURRED), all.clone());
            assert_eq!(above, 0, "above row {first}");
            // The first and the last units of a part lie in rows of which some are missing.
            let (across, (wide, high)) = unit_size(&self.image);
            for part in &rebuilt.parts {
                let (first, behind) = (
                    part.resume_point.mcu_index,
                    part.resume_point.mcu_index + part.mcus,
                );
                let rows =
                    |rows: Range<u32>| rows.start * high + BLURRED..rows.end * high - BLURRED;
                let row = |unit: u32| rows(unit / across..unit / across + 1);
                let column = |unit: u32| unit % across * wide;
                for (rows, columns) in [
                    (row(first), column(first) + BLURRED..all.end),
                    (rows(first.div_ceil(across)..behind / across), all.clone()),
                    (row(behind), 0..column(behind).saturating_sub(BLURRED)),
                ] {
                    if columns.is_empty() {
                        continue;
                    }
                    let off = furthest_off(&own, &new, rows.clone(), columns.clone());
                    assert!(off <= LEVELS, "{off} levels in {rows:?}, {columns:?}");
                }
            }
        }
    }

    /// How many levels the channels of the pixels in `rows` and `columns` differ at the most.
    fn furthest_off(
        one: &PixelImage,
        other: &PixelImage,
        rows: Range<u32>,
        columns: Range<u32>,
    ) -> u8 {
        let size = (one.width(), one.height());
        assert_eq!(size, (other.width(), other.height()));
        let at = |row: u32, column: u32| {
            (row as usize * size.0 as usize + column as usize) * PixelImage::BYTES_PER_PIXEL
        };
        let lines = rows.map(|row| at(row, columns.start)..at(row, columns.end));
        let off = lines.flat_map(|line| {
            let pairs = one.rgba()[line.clone()].iter().zip(&other.rgba()[line]);
            pairs.map(|(a, b)| a.abs_diff(*b))
        });
        off.max().unwrap_or(0)
    }

    fn picture(camera: Camera, seed: u64) -> Vec<u8> {
        camera.picture((1024, 768), TAKEN, seed)
    }

    /// `own` with the EXIF of `other`, which holds the thumbnail.
    fn with_thumbnail_of(own: &[u8], other: &[u8]) -> Vec<u8> {
        [&other[..exif_end(other)], &own[exif_end(own)..]].concat()
    }

    /// `own` without its EXIF.
    fn without_thumbnail(own: &[u8]) -> Vec<u8> {
        [&own[..2], &own[exif_end(own)..]].concat()
    }

    /// Where the EXIF of `image` ends, which lies behind the first marker with its length.
    fn exif_end(image: &[u8]) -> usize {
        4 + usize::from(u16::from_be_bytes([image[4], image[5]]))
    }

    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut noise = Noise::new(seed);
        let bytes = (0..len).map(|_| u8::try_from(noise.below(256)).expect("below 256"));
        bytes.collect()
    }

    /// How many bytes the header of `image` has.
    fn header_len(image: &[u8]) -> usize {
        usize::try_from(header(image).1).expect("inside the image")
    }

    /// How many units a row of `image` has, and how many pixels one is wide and high.
    fn unit_size(image: &[u8]) -> (u32, (u32, u32)) {
        let (header, _) = header(image);
        (header.mcus_per_row(), header.mcu_size())
    }

    /// The header of `image`, and where its data begins.
    fn header(image: &[u8]) -> (JpegHeader, u64) {
        let (src, end) = (&mut Cursor::new(image), image.len() as u64);
        let header = JpegHeader::read(src, ByteOffset::new(0), end, &mut Scratch::new());
        let (header, data) = header.expect(MEMORY).expect("a header");
        (header, data.byte_offset())
    }

    fn range(start: usize, len: usize) -> ByteRange {
        ByteRange::new(ByteOffset::new(start as u64), len as u64)
    }

    fn pixels(jpeg: &[u8]) -> PixelImage {
        decode_rgba(Format::Jpeg, jpeg).expect("a picture")
    }

    /// Whatever was written over the middle, the end is known by its thumbnail and by
    /// the number of units. The data of another photograph decodes as well as its own.
    #[test]
    fn a_photograph_whose_middle_is_gone_is_put_together_around_it() {
        let text = b"The quick brown fox jumps over the lazy dog. ".repeat(4096);
        let written = [
            ("noise", noise(1, 128 * 1024)),
            ("nothing", vec![0; 128 * 1024]),
            ("text", text),
            (
                "a photograph",
                picture(Camera::COMPACT, 0x0E_0001)[77 * 1024 + 1..].to_vec(),
            ),
        ];
        for (camera, seed, gone) in [
            (Camera::COMPACT, 0x0A_0001, 10..30),
            (Camera::COMPACT, 0x0A_0002, 20..21),
            (Camera::PHONE, 0x0A_0002, 10..30),
            (Camera::PHONE, 0x0A_0003, 21..38),
            (Camera::MARKED, 0x0A_0003, 10..30),
            (Camera::MARKED, 0x0A_0002, 33..63),
        ] {
            for (what, written) in &written {
                println!("{} {seed:x}, {gone:?} with {what}", camera.model);
                let holed = Holed::new(picture(camera, seed), gone.clone(), written);
                holed.assert_rebuilt(&holed.rebuilt().expect("the end of the photograph"));
            }
        }
    }

    /// A file lies on the clusters of its volume, and what was written over it since on those
    /// of another. So its end can begin anywhere within one of its own.
    #[test]
    fn an_end_begins_where_a_cluster_of_another_volume_ends() {
        for (camera, seed, behind) in [
            (Camera::COMPACT, 0x0A_0001, 3584),
            (Camera::COMPACT, 0x0A_0002, 512),
            (Camera::PHONE, 0x0A_0002, 3584),
            (Camera::PHONE, 0x0A_0003, 2048),
        ] {
            println!("{} {seed:x}, {behind} bytes behind", camera.model);
            let written = &picture(camera, 0x0E_0001)[37 * 1024 + 1..];
            let holed = Holed::lying(behind, picture(camera, seed), 12..24, written);
            holed.assert_rebuilt(&holed.rebuilt().expect("the end of the photograph"));
        }
    }

    /// In the first row nothing but a fault says where the beginning ends. So what lies
    /// there counts for nothing, and the photograph has its end alone.
    #[test]
    fn a_beginning_of_less_than_two_rows_is_not_believed() {
        let image = picture(Camera::COMPACT, 0x0A_0002);
        let other = picture(Camera::COMPACT, 0x0E_0001);
        let first = header_len(&image);
        let block = first.div_ceil(BLOCK);
        // The data of the other one goes on from the first cluster of this one.
        let holed = Holed::new(image, block..30, &other[block * BLOCK..]);
        let rebuilt = holed.rebuilt_with(block * BLOCK + 2048, &[]);
        let rebuilt = rebuilt.expect("the end of the photograph");
        assert_eq!(rebuilt.first_piece_len, first as u64);
        holed.assert_rebuilt(&rebuilt);
    }

    /// Decoders pass over fill in the data, and no encoder puts any there. So the end is
    /// what lies behind it.
    #[test]
    fn an_end_has_no_fill_in_its_data() {
        let mut image = picture(Camera::COMPACT, 0x0A_0001);
        let gone = 10..30;
        let from = gone.end * BLOCK + 1024;
        let stuffed = image[from..]
            .windows(2)
            .position(|pair| pair == [0xFF, 0x00]);
        let filled = from + stuffed.expect("a stuffed byte");
        image.insert(filled, 0xFF);
        let (src, len) = (&mut Cursor::new(&image), image.len() as u64);
        let start = ByteOffset::new(0);
        let verdict = carve::validate(Format::Jpeg, src, start, len, &mut Scratch::new());
        assert_eq!(verdict.expect(MEMORY), Verdict::Whole(len));

        let holed = Holed::new(image, gone, &noise(3, 128 * 1024));
        let rebuilt = holed.rebuilt().expect("the end of the photograph");
        let begins = rebuilt.parts[0].range.start.get();
        assert!(begins > (AT + filled) as u64, "{rebuilt:?}");
        holed.assert_rebuilt(&rebuilt);
    }

    /// The thumbnail of a picture of another shape has bars. The beginning says whether
    /// this one has, and when none is left the end does.
    #[test]
    fn an_end_says_how_the_thumbnail_lies_when_the_beginning_does_not() {
        let image = Camera::COMPACT.picture((1152, 648), TAKEN, 0x0A_0011);
        let first = header_len(&image).div_ceil(BLOCK);
        let holed = Holed::new(image, first..24, &noise(2, 128 * 1024));
        holed.assert_rebuilt(&holed.rebuilt().expect("the end of the photograph"));
    }

    /// What another photograph has from the same byte on lies as far away as the end of
    /// this one did. The thumbnail alone knows better.
    #[test]
    fn the_end_of_another_scene_is_refused() {
        for (camera, seed, gone) in [
            (Camera::COMPACT, 0x0A_0001, 10..30),
            (Camera::COMPACT, 0x0A_0002, 10..20),
            (Camera::PHONE, 0x0A_0002, 10..30),
            (Camera::MARKED, 0x0A_0003, 10..30),
        ] {
            for other in [0x0E_0001, 0x0E_0002, 0x0E_0003] {
                let (image, other) = (picture(camera, seed), picture(camera, other));
                let own = &image[..gone.start * BLOCK];
                let holed = Holed::new(
                    [own, &other[own.len()..]].concat(),
                    gone.clone(),
                    &noise(1, 1 << 17),
                );
                holed.assert_without_end(&format!("{} {seed:x}", camera.model));
            }
        }
    }

    /// What is left above and below says how many bytes a unit takes. So too few or too many
    /// between the two are not those of what is missing, however much the end shows.
    #[test]
    fn an_end_lies_as_far_behind_as_its_units_take() {
        let gone = 12..32;
        for (camera, seed) in [
            (Camera::COMPACT, 0x0A_0001),
            (Camera::PHONE, 0x0A_0003),
            (Camera::MARKED, 0x0A_0002),
        ] {
            let image = picture(camera, seed);
            let [own, end] = [&image[..gone.start * BLOCK], &image[gone.end * BLOCK..]];
            for (between, is_its) in [(8, false), (16, true), (23, true), (40, false)] {
                let written = noise(1, between * BLOCK);
                let lying = [own, &written, end].concat();
                let holed = Holed::new(lying, gone.start..gone.start + between, &written);
                assert_eq!(
                    holed.rebuilt().is_some(),
                    is_its,
                    "{} {seed:x}: {between}",
                    camera.model
                );
            }
        }
    }

    /// Two pictures can have the same bars. What lies between these tells them apart, and
    /// an end that is nothing but bar is anyone's.
    #[test]
    fn a_bar_is_no_picture() {
        let picture = |seed| Camera::COMPACT.letterboxed_picture((1024, 768), TAKEN, seed, 85);
        let image = picture(0x0B0A_0001);
        let holed = Holed::new(image.clone(), 12..24, &noise(1, 1 << 17));
        holed.assert_rebuilt(&holed.rebuilt().expect("the end of the photograph"));

        let bar = image.len() / BLOCK;
        let holed = Holed::new(image.clone(), 12..bar, &noise(1, 1 << 18));
        holed.assert_without_end("a bar");
        for other in [0x0B0A_0002, 0x0B0A_0003, 0x0B0A_0004] {
            let other = [&image[..12 * BLOCK], &picture(other)[12 * BLOCK..]].concat();
            let holed = Holed::new(other, 12..24, &noise(1, 1 << 17));
            holed.assert_without_end("another picture");
        }
    }

    /// Its thumbnail shows another shot of the scene as well. Nothing was written over
    /// between the two when that begins where this one ends, and too much was when all of
    /// the other one lies between them.
    #[test]
    fn the_end_of_another_shot_of_the_scene_is_refused() {
        let camera = Camera::COMPACT;
        for seed in [0x0A_0001, 0x0A_0002, 0x0A_0003] {
            let image = picture(camera, seed);
            let other = camera.picture_moved((1024, 768), TAKEN, seed, (3, 2));
            let held = 20 * BLOCK;
            let goes_on = [&image[..held], &other[held..]].concat();
            Holed::new(goes_on, 20..20, &[]).assert_without_end("right behind");

            let blocks = image.len().div_ceil(BLOCK);
            let mut behind = image[..held].to_vec();
            behind.resize(blocks * BLOCK, 0);
            behind.extend(&other);
            let holed = Holed::new(behind, 20..blocks, &noise(1, blocks * BLOCK));
            holed.assert_without_end("with all of itself in between");
        }
    }

    /// In front of its end lies data of another shot of the scene, whose units decode as
    /// well and which its thumbnail shows as well.
    #[test]
    fn what_another_shot_of_the_scene_has_in_front_of_an_end_is_left_out() {
        for (camera, seed, moved) in [
            (Camera::COMPACT, 0x0A_0103, (0, 5)),
            (Camera::COMPACT, 0x0A_0101, (3, 2)),
            (Camera::PHONE, 0x0A_0116, (3, 2)),
            (Camera::PHONE, 0x0A_0117, (3, 2)),
        ] {
            println!("{} {seed:x}, moved by {moved:?}", camera.model);
            let image = picture(camera, seed);
            let other = camera.picture_moved((1024, 768), TAKEN, seed, moved);
            let gone = 10..image.len() / BLOCK - 14;
            let mut written = noise(3, gone.len() * BLOCK);
            let theirs = (gone.end - 8) * BLOCK..gone.end * BLOCK;
            let at = written.len() - theirs.len();
            written[at..].copy_from_slice(&other[theirs]);
            let holed = Holed::new(image, gone, &written);
            holed.assert_rebuilt(&holed.rebuilt().expect("the end of the photograph"));
        }
    }

    /// Behind the hole the picture is plain, and the thumbnail tells nothing of that.
    #[test]
    fn an_end_begins_where_its_data_does_and_not_where_the_thumbnail_shows_it() {
        for (seed, gone) in [(0x0A_0113, 12..24), (0x0A_011F, 8..12)] {
            let holed = Holed::new(picture(Camera::COMPACT, seed), gone, &noise(3, 1 << 17));
            holed.assert_rebuilt(&holed.rebuilt().expect("the end of the photograph"));
        }
    }

    /// Nothing smaller than a cluster is written over, but a sector can go bad. Then the
    /// rows above and below it touch, and say that both are of one picture.
    #[test]
    fn a_photograph_goes_on_behind_a_bad_sector() {
        for (camera, seed) in [
            (Camera::COMPACT, 0x0A_0002),
            (Camera::PHONE, 0x0A_0002),
            (Camera::PHONE, 0x0A_0003),
        ] {
            println!("{} {seed:x}", camera.model);
            let mut holed = Holed::new(picture(camera, seed), 30..30, &[]);
            holed.gone[0].end += 512;
            let gone = AT + holed.gone[0].start..AT + holed.gone[0].end;
            holed.disk[gone].fill(0);
            holed.assert_rebuilt(&holed.rebuilt().expect("the end of the photograph"));
        }
    }

    #[test]
    fn an_end_that_somebody_has_is_not_taken() {
        let holed = Holed::new(
            picture(Camera::COMPACT, 0x0A_0001),
            10..30,
            &noise(1, 1 << 17),
        );
        let (left, len) = (30 * BLOCK, holed.image.len());
        let last = len / BLOCK * BLOCK;
        let taken = range(holed.at + last, len - last);
        let rebuilt = holed.rebuilt_with(holed.gone[0].start, &[taken]);
        // What is in front of that is another part of it.
        let rebuilt = rebuilt.expect("a part of the photograph");
        holed.assert_made_of(&rebuilt, slice::from_ref(&(left..last)));
    }

    /// Nothing counts the units of what lies between two holes from either side. The thumbnail,
    /// the bytes of the holes and the pixels say together where it belongs, to the unit.
    #[test]
    fn what_lies_between_two_holes_has_its_place() {
        for (camera, seed, gone) in [
            (Camera::COMPACT, 0x0A_0001, &[10..20, 30..38][..]),
            (Camera::COMPACT, 0x0A_0002, &[8..10, 20..24, 36..40]),
            (Camera::PHONE, 0x0A_0002, &[10..18, 26..32]),
            (Camera::PHONE, 0x0A_0003, &[8..9, 16..17, 24..28]),
            (Camera::TURNED, 0x0A_0001, &[10..20, 30..38]),
            (Camera::MARKED, 0x0A_0003, &[10..20, 30..38]),
        ] {
            println!("{} {seed:x}, {gone:?}", camera.model);
            let holed = Holed::with_holes(picture(camera, seed), gone, &noise(1, 1 << 17));
            holed.assert_rebuilt(&holed.rebuilt().expect("what is left of the photograph"));
        }
    }

    /// Clusters of two volumes can end a sector apart, and a decoder goes on through one that is
    /// something else's. So a part ends with the first of the two.
    #[test]
    fn a_part_ends_where_a_cluster_of_another_volume_does() {
        for (camera, seed, behind) in [
            (Camera::COMPACT, 0x0A_0001, 512),
            (Camera::COMPACT, 0x0A_0002, 1024),
            (Camera::PHONE, 0x0A_0002, 512),
            (Camera::PHONE, 0x0A_0003, 1024),
        ] {
            println!("{} {seed:x}, {behind} bytes behind", camera.model);
            // Without markers in it.
            let written = noise(seed, 1 << 17).into_iter().map(|byte| byte & 0x7F);
            let written: Vec<u8> = written.collect();
            let holed = Holed::on_a_disk(behind, picture(camera, seed), &[8..12, 24..28], &written);
            holed.assert_rebuilt(&holed.rebuilt().expect("what is left of the photograph"));
        }
    }

    /// Cameras make the thumbnail of what they like. So that lies a little too low at the top of
    /// the picture and too high at its bottom, and all of the parts say together by how much.
    #[test]
    fn a_thumbnail_can_show_a_little_more_than_the_picture() {
        for (camera, seed, rows) in [
            (Camera::COMPACT, 0x0A_0002, 8),
            (Camera::PHONE, 0x0A_0003, 8),
            (Camera::COMPACT, 0x0A_0004, 12),
            (Camera::MARKED, 0x0A_0001, 24),
        ] {
            println!("{} {seed:x}, {rows} rows more", camera.model);
            let image = camera.picture_with_wider_thumbnail((1024, 768), TAKEN, seed, rows);
            let gone = [6..8, 14..22, 30..36];
            let holed = Holed::with_holes(image, &gone, &noise(1, 1 << 17));
            holed.assert_rebuilt(&holed.rebuilt().expect("what is left of the photograph"));
        }
    }

    /// It can also lie a unit or more beside the picture. The left side of that meets its right
    /// one where a row begins, whatever the thumbnail shows, and a restart marker counts.
    #[test]
    fn the_pixels_and_the_markers_say_in_which_column_a_part_begins() {
        for (camera, seed, right) in [
            (Camera::COMPACT, 0x0A_0001, 16),
            (Camera::COMPACT, 0x0A_0005, 48),
            (Camera::TURNED, 0x0A_0005, 16),
            (Camera::MARKED, 0x0A_0006, 24),
        ] {
            println!("{} {seed:x}, {right} pixels beside", camera.model);
            let beside = camera.picture_moved((1024, 768), TAKEN, seed, (right, 0));
            let image = with_thumbnail_of(&picture(camera, seed), &beside);
            let gone = [10..20, 30..image.len().div_ceil(BLOCK)];
            let holed = Holed::with_holes(image, &gone, &noise(1, 1 << 19));
            holed.assert_rebuilt(&holed.rebuilt().expect("what is left of the photograph"));
        }
    }

    /// The parts come back when the end of the photograph is gone as well, and when nothing is
    /// left in front of them but its header. They say then whether the thumbnail has bars, as
    /// one of a picture has that is wider than it.
    #[test]
    fn parts_need_no_end_and_no_beginning() {
        for (camera, width, seed) in [
            (Camera::COMPACT, 1024, 0x0A_0001),
            (Camera::PHONE, 1024, 0x0A_0003),
            (Camera::MARKED, 1024, 0x0A_0002),
            (Camera::PHONE, 1152, 0x0A_0003),
        ] {
            let image = camera.picture((width, 768), TAKEN, seed);
            let (first, all) = (
                header_len(&image).div_ceil(BLOCK),
                image.len().div_ceil(BLOCK),
            );
            for before in [10..18, first..18] {
                println!("{} {seed:x}, {width} wide, {before:?}", camera.model);
                let gone = [before, 30..32, 40..all];
                let holed = Holed::with_holes(image.clone(), &gone, &noise(1, 1 << 19));
                holed.assert_rebuilt(&holed.rebuilt().expect("what is left of the photograph"));
            }
        }
    }

    /// Something else lies in a hole, as wide as the photograph and in its coding. When the
    /// thumbnail shows none of it, or when the bytes in front of it say that it cannot have the
    /// place that the thumbnail shows, it has none.
    #[test]
    fn a_piece_that_is_not_the_photographs_has_no_place() {
        for (camera, seed) in [
            (Camera::COMPACT, 0x0A_0001),
            (Camera::COMPACT, 0x0A_0006),
            (Camera::PHONE, 0x0A_0002),
            (Camera::MARKED, 0x0A_0004),
        ] {
            let image = picture(camera, seed);
            let gone = 10..image.len() / BLOCK - 12;
            let of_it = |blocks: Range<usize>| blocks.start * BLOCK..blocks.end * BLOCK;
            let other_shot = || camera.picture_moved((1024, 768), TAKEN, seed, (3, 2));
            for (what, theirs, at) in [
                ("another scene", picture(camera, 0x0E_0001), 18),
                ("one more", picture(camera, 0x0E_0002), 18),
                ("the scene once more", other_shot(), gone.start),
                ("the scene a little early", other_shot(), 13),
            ] {
                println!("{} {seed:x} and {what}", camera.model);
                let mut written = noise(1, gone.len() * BLOCK);
                let into = at - gone.start;
                written[of_it(into..into + 12)].copy_from_slice(&theirs[of_it(18..30)]);
                let holed = Holed::new(image.clone(), gone.clone(), &written);
                holed.assert_rebuilt(&holed.rebuilt().expect("the end of the photograph"));
            }
        }
    }

    /// A part can end in a plain picture, and what was written over the next one begin with
    /// another. Then the pixels say nothing where the two meet, but the row above does.
    #[test]
    fn a_part_ends_where_another_plain_picture_begins() {
        let (early, late) = ([4..7, 14..24], [14..17, 24..34]);
        for (camera, seed, gone, other, from) in [
            (Camera::COMPACT, 0x0A_0001, &late, 0x0E_0003, 4),
            (Camera::COMPACT, 0x0A_0002, &early, 0x0E_0003, 4),
            (Camera::PHONE, 0x0A_0001, &early, 0x0E_0002, 4),
            (Camera::PHONE, 0x0A_0005, &late, 0x0E_0004, 4),
            (Camera::TURNED, 0x0A_0001, &early, 0x0E_0004, 4),
            (Camera::TURNED, 0x0A_0013, &early, 0x0E_0002, 20),
        ] {
            println!("{} {seed:x}, {gone:?} with {other:x}", camera.model);
            let mut written = noise(1, 3 * BLOCK);
            written.extend(&picture(camera, other)[from * BLOCK..(from + 10) * BLOCK]);
            let holed = Holed::with_holes(picture(camera, seed), gone, &written);
            holed.assert_rebuilt(&holed.rebuilt().expect("what is left of the photograph"));
        }
    }

    /// A camera that is set to finer steps writes the same tables of codes. What it writes then
    /// reads as the photograph's, with more contrast than there is between black and white.
    #[test]
    fn a_photograph_with_finer_steps_is_no_part() {
        for (camera, seed, other, quality) in [
            (Camera::COMPACT, 0x0A_0013, 0x0A_0013, 96),
            (Camera::COMPACT, 0x0A_0016, 0x0E_0002, 98),
            (Camera::COMPACT, 0x0A_0006, 0x0A_0006, 96),
            (Camera::COMPACT, 0x0A_000C, 0x0E_0002, 98),
            (Camera::PHONE, 0x0A_0006, 0x0E_0001, 96),
            (Camera::PHONE, 0x0A_0008, 0x0E_0001, 96),
            (Camera::TURNED, 0x0A_0006, 0x0A_0006, 98),
            (Camera::TURNED, 0x0A_000C, 0x0A_000C, 98),
        ] {
            println!("{} {seed:x} and {other:x} at {quality}", camera.model);
            let image = picture(camera, seed);
            let theirs = picture(camera.with_quality(quality), other);
            let mut written = noise(1, 12 * BLOCK);
            written.extend(&theirs[10 * BLOCK..]);
            // As far as the photograph goes and some more, and no further than its disk.
            let all = image.len().div_ceil(BLOCK);
            written.truncate((all + 30) * BLOCK);
            let len = written.len().next_multiple_of(BLOCK);
            written.resize(len.max((all - 20) * BLOCK), 0);
            let gone = [10..20, 30..20 + written.len() / BLOCK];
            let holed = Holed::with_holes(image, &gone, &written);
            holed.assert_rebuilt(&holed.rebuilt().expect("what is left of the photograph"));
        }
    }

    /// Fewer than two rows say too little of whose they are, and which column they begin in.
    #[test]
    fn less_than_two_rows_have_no_place() {
        for (camera, seed) in [
            (Camera::PHONE, 0x0A_0004),
            (Camera::PHONE, 0x0A_0007),
            (Camera::TURNED, 0x0A_0003),
        ] {
            println!("{} {seed:x}", camera.model);
            let gone = [10..19, 21..30];
            let holed = Holed::with_holes(picture(camera, seed), &gone, &noise(1, 1 << 17));
            let rebuilt = holed.rebuilt().expect("the end of the photograph");
            holed.assert_made_of(&rebuilt, &holed.left()[1..]);
        }
    }

    /// In a wide picture a block takes less than a row. What lies below the hole touches what lies
    /// above it then, and the lines at which they do say how many units are gone and how bright
    /// the part is. No thumbnail has to show it.
    #[test]
    fn less_than_a_row_gone_is_counted_by_the_lines_that_touch() {
        for (camera, seed) in [
            (Camera::COMPACT, 0x0A_0002),
            (Camera::PHONE, 0x0A_0005),
            (Camera::TURNED, 0x0A_0002),
            (Camera::MARKED, 0x0A_000A),
        ] {
            println!("{} {seed:x}", camera.model);
            let image = without_thumbnail(&camera.picture((6144, 512), TAKEN, seed));
            let last = image.len() / BLOCK - 20;
            let gone = [54..55, 78..79, 114..115, last..last + 1];
            let holed = Holed::with_holes(image, &gone, &noise(1, 1 << 17));
            holed.assert_rebuilt(&holed.rebuilt().expect("what is left of the photograph"));
        }
    }

    /// What lies behind the hole can be another photograph's.
    #[test]
    fn what_does_not_go_on_from_the_lines_above_it_is_no_part() {
        for (camera, seed) in [
            (Camera::COMPACT, 0x0A_0001),
            (Camera::PHONE, 0x0A_0002),
            (Camera::TURNED, 0x0A_0003),
            (Camera::MARKED, 0x0A_0004),
        ] {
            let wide = |seed| without_thumbnail(&camera.picture((6144, 512), TAKEN, seed));
            let image = wide(seed);
            for other in [0x0E_0001, 0x0E_0002, 0x0E_0003] {
                println!("{} {seed:x} and {other:x}", camera.model);
                let mut written = noise(1, BLOCK);
                written.extend(&wide(other)[41 * BLOCK..]);
                let len = image.len().div_ceil(BLOCK) * BLOCK - 40 * BLOCK;
                written.resize(len.max(written.len()), 0);
                let gone = 40..40 + written.len() / BLOCK;
                written.truncate(gone.len() * BLOCK);
                Holed::new(image.clone(), gone, &written).assert_without_end("another photograph");
            }
        }
    }

    /// Parts that touch have one place in the picture together. So a short one has it with the one
    /// behind it, or with the one in front of it when the thumbnail does not show it at all.
    #[test]
    fn a_short_part_has_its_place_with_the_one_that_it_touches() {
        for (camera, seed) in [(Camera::PHONE, 0x0A_0001), (Camera::TURNED, 0x0A_0003)] {
            let picture = camera.picture((4096, 3072), TAKEN, seed);
            let in_bars = camera.letterboxed_picture((4096, 3072), TAKEN, seed, 128);
            let below_a_bar = with_thumbnail_of(&picture, &in_bars);
            let all = picture.len() / BLOCK;
            for (what, image, gone) in [
                ("in front", &picture, [100..200, 214..215]),
                (
                    "in front of the end",
                    &picture,
                    [100..all - 100, all - 86..all - 85],
                ),
                (
                    "the end, which is a bar in the thumbnail",
                    &below_a_bar,
                    [100..200, all - 13..all - 12],
                ),
            ] {
                println!("{} {seed:x}, {what}", camera.model);
                let holed = Holed::with_holes(image.clone(), &gone, &noise(1, all * BLOCK));
                holed.assert_rebuilt(&holed.rebuilt().expect("what is left of the photograph"));
            }
        }
    }

    /// Some cameras make the thumbnail of another part of what they saw than the picture. Then no
    /// part has its place by it, and the beginning says so.
    #[test]
    fn a_thumbnail_that_the_beginning_speaks_against_places_nothing() {
        let camera = Camera::COMPACT;
        for seed in [0x0A_000C, 0x0A_0017] {
            let picture = |moved| camera.picture_moved((1152, 768), TAKEN, seed, moved);
            let own = picture((0, 0));
            let image = with_thumbnail_of(&own, &picture((96, 0)));
            let gone = [12..20, 32..image.len().div_ceil(BLOCK)];
            for (image, is_its) in [(own, true), (image, false)] {
                let holed = Holed::with_holes(image, &gone, &noise(1, 1 << 19));
                assert_eq!(holed.rebuilt().is_some(), is_its, "{seed:x}");
            }
        }
    }

    /// A manifest of another program can state anything of the parts of a photograph.
    #[test]
    fn a_part_that_cannot_be_the_photographs_makes_no_file() {
        for (camera, has_markers) in [(Camera::COMPACT, false), (Camera::MARKED, true)] {
            let holed = Holed::new(picture(camera, 0x0A_0003), 10..30, &noise(1, 1 << 17));
            let rebuilt = holed.rebuilt().expect("the end of the photograph");
            let (data, extents) = holed.parts(&rebuilt);
            let compose =
                |rests: &[ResumePoint]| compose(None, &data, &extents, rests, &mut Scratch::new());
            let found = rebuilt.parts[0].resume_point;
            assert!(compose(&[found]).is_some(), "as it was found");
            assert!(compose(&[]).is_some(), "as one piece that breaks off");
            for (what, rest) in [
                ("no such extent", ResumePoint { extent: 2, ..found }),
                (
                    "no extent of all",
                    ResumePoint {
                        extent: u32::MAX,
                        ..found
                    },
                ),
                (
                    "a unit of the beginning",
                    ResumePoint {
                        mcu_index: 0,
                        ..found
                    },
                ),
                (
                    "a unit behind the last one",
                    ResumePoint {
                        mcu_index: 6144,
                        ..found
                    },
                ),
                (
                    "a unit far behind that",
                    ResumePoint {
                        mcu_index: u32::MAX,
                        ..found
                    },
                ),
                (
                    "more than a byte skipped",
                    ResumePoint {
                        skipped_bits: 9,
                        ..found
                    },
                ),
            ] {
                assert_eq!(compose(&[rest]), None, "{}: {what}", camera.model);
            }
            assert_eq!(compose(&[found; 2]), None, "the same twice");
            if has_markers {
                let mcu_index = found.mcu_index + 1;
                assert_eq!(
                    compose(&[ResumePoint { mcu_index, ..found }]),
                    None,
                    "no marker there"
                );
                let skipped_bits = 1;
                assert_eq!(
                    compose(&[ResumePoint {
                        skipped_bits,
                        ..found
                    }]),
                    None,
                    "a part of one"
                );
            }
        }
    }
}

/// Pieces of photographs whose header is gone, shown as pictures of their own.
///
/// Every test takes a piece out of a photograph that it has whole. So it is known
/// which part of the photograph a picture has to show.
mod graft {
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
        camera.picture((1024, 768), TAKEN, seed)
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
    fn shown_until(
        disk: &[u8],
        lenders: &[HeaderDonor],
        is_stopped: &dyn Fn() -> bool,
    ) -> Vec<Graft> {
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
        let mut coding =
            |lender: &HeaderDonor| lender.header(scratch).expect("a header").coding_key();
        let own = coding(&lender(&camera.picture((64, 48), TAKEN, 1)));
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
        let at = (row as usize * picture.width() as usize + column as usize)
            * PixelImage::BYTES_PER_PIXEL;
        let channels = picture.rgba()[at..].iter().zip([0.299, 0.587, 0.114]);
        channels
            .map(|(level, share)| f64::from(*level) * share)
            .sum()
    }

    fn mean(values: impl Iterator<Item = f64>) -> f64 {
        let (sum, count) =
            values.fold((0.0, 0.0), |(sum, count), value| (sum + value, count + 1.0));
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
        let wide = Camera::COMPACT.picture((1280, 960), TAKEN, 0x0D_0002);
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
        let images =
            images.map(|(wide, high, seed)| Camera::COMPACT.picture((wide, high), TAKEN, seed));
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
        let image = Camera::COMPACT.letterboxed_picture((1024, 768), TAKEN, 0x0C_0002, 160);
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
        let small = Camera::COMPACT.picture((320, 240), TAKEN, 0x0E_0001);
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
            [0x0C_0002, 0x0D_0001].map(|seed| Camera::COMPACT.picture((1020, 765), TAKEN, seed));
        let disk = disk_with(&[(40, blocks(&image, 24, image.len()))]);
        let grafts = shown_with(&disk, &[lender(&other)]);
        let widths: Vec<u32> = grafts.iter().map(|graft| graft.dimensions.0).collect();
        assert_eq!(widths, [1020]);
    }

    /// Of a small picture a part shows nothing, and web pages have thousands of them.
    #[test]
    fn a_piece_of_a_small_picture_is_not_shown() {
        let small = Camera::COMPACT.picture((560, 420), TAKEN, 0x0C_0002);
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
        let wide = Camera::COMPACT.picture((1280, 960), TAKEN, 0x0C_0005);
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
}
