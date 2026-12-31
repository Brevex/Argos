use std::io::{Cursor, Read, Seek};
use std::num::NonZero;
use std::ops::Range;

use argos_engine::carve::entropy::{JpegHeader, ScanSource};
use argos_engine::carve::join::{self, Assembly, Photograph, SearchArea};
use argos_engine::carve::png::{Attempt, PieceSearch, SearchLimits};
use argos_engine::carve::raster::decode_rgba;
use argos_engine::carve::runs::DecodableRuns;
use argos_engine::carve::{
    self, BLOCK_BYTES as BLOCK, BrokenImage, ClusterGrid, Cost, Scratch, Verdict,
};
use argos_engine::finding::{ByteOffset, ByteRange, Format, PixelImage, Spans};
use argos_engine::fixture::images::{
    Camera, Disk, Fragmented, TAKEN, exif_end, fragmented, icon_png, idat_payload_offset,
    mcu_boundaries, photo_jpeg, photo_jpeg_with_quality, photo_jpeg_with_restarts, photo_png, png,
    update_png_checksums, with_brightness_shift, with_comment_aligning, without_exif,
};
use argos_engine::fixture::{NO_BAD_SECTORS, ReadCounter, range};

const REST: usize = usize::MAX / BLOCK;

struct Medium<R> {
    src: R,
    len: u64,
    scratch: Scratch,
}

impl<'a> Medium<Cursor<&'a [u8]>> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            src: Cursor::new(bytes),
            len: bytes.len() as u64,
            scratch: Scratch::new(),
        }
    }
}

impl<R: Read + Seek> Medium<R> {
    fn validate(&mut self, format: Format, start: ByteOffset) -> Verdict {
        carve::validate(format, &mut self.src, start, self.len, &mut self.scratch)
            .expect(NO_BAD_SECTORS)
    }

    fn photograph(&mut self, start: ByteOffset, grid: ClusterGrid) -> Photograph {
        Photograph::read(&mut self.src, start, self.len, grid, &mut self.scratch)
            .expect(NO_BAD_SECTORS)
            .expect("a header that says all")
    }

    fn decodable_runs(&mut self, header: &JpegHeader) -> DecodableRuns {
        let source = ScanSource {
            src: &mut self.src,
            header,
            limit: self.len,
            scratch: &mut self.scratch,
        };
        let mut runs = DecodableRuns::default();
        runs.read(source, 0..self.len).expect(NO_BAD_SECTORS);
        runs
    }

    fn assemble(
        &mut self,
        photograph: &Photograph,
        runs: &DecodableRuns,
        claimed: &[ByteRange],
        must_stop: &dyn Fn() -> bool,
    ) -> (Option<Assembly>, Cost) {
        let area = SearchArea {
            runs,
            taken: &claimed.iter().copied().collect(),
            medium_len: self.len,
        };
        join::assemble(
            &mut self.src,
            photograph,
            area,
            &mut self.scratch,
            must_stop,
        )
    }

    fn reassemble(
        &mut self,
        start: ByteOffset,
        claimed: &[ByteRange],
        grid: ClusterGrid,
        must_stop: &dyn Fn() -> bool,
    ) -> (Option<Assembly>, Cost) {
        let photograph = self.photograph(start, grid);
        let runs = self.decodable_runs(photograph.header());
        self.assemble(&photograph, &runs, claimed, must_stop)
    }
}

fn never() -> bool {
    false
}

fn picture(camera: Camera, seed: u64) -> Vec<u8> {
    camera.picture((1024, 768), TAKEN, seed)
}

fn with_thumbnail_of(own: &[u8], other: &[u8]) -> Vec<u8> {
    [&other[..exif_end(other)], &own[exif_end(own)..]].concat()
}

fn with_bytes_in_last_block(image: &[u8], tail: usize) -> Vec<u8> {
    with_comment_aligning(image, image.len() - tail, BLOCK)
}

fn pixels(jpeg: &[u8]) -> PixelImage {
    decode_rgba(Format::Jpeg, jpeg).expect("a picture")
}

fn shot_and_rest_of_another(
    camera: Camera,
    seed: u64,
    moved: [(usize, usize); 2],
    held_blocks: usize,
    mcus_later: isize,
) -> (Vec<u8>, Vec<u8>) {
    let [own, other] = moved.map(|moved| camera.picture_moved((1024, 768), TAKEN, seed, moved));
    let held_mcus = mcu_boundaries(&own).partition_point(|end| *end <= held_blocks * BLOCK) - 1;
    let first_mcu = held_mcus
        .checked_add_signed(mcus_later)
        .expect("one of the image");
    let inside_that_mcu = mcu_boundaries(&other)[first_mcu] + 5;
    (own, other[inside_that_mcu..].to_vec())
}

fn noisy_disk(blocks: usize, seed: u64) -> Disk {
    Disk::noisy(blocks * BLOCK, 0x9A11_0000_0000_0000 + seed)
}

fn plant(mut disk: Disk, image: &[u8], blocks_at: &[(usize, usize)]) -> Fragmented {
    let mut extents = Vec::new();
    let mut rest = image;
    for &(blocks, at) in blocks_at {
        let (piece, after) = rest.split_at(rest.len().min(blocks * BLOCK));
        disk = disk.with(at * BLOCK, piece);
        extents.push(range(at * BLOCK, piece.len()));
        rest = after;
    }
    Fragmented {
        disk: disk.into_bytes(),
        extents,
        image: image.to_vec(),
    }
}

fn split_evenly(disk_blocks: usize, image: &[u8], start_blocks: &[usize]) -> Fragmented {
    let starts: Vec<usize> = start_blocks.iter().map(|block| block * BLOCK).collect();
    fragmented(disk_blocks * BLOCK, image, &starts, BLOCK)
}

fn broken_image(disk: &[u8], start: ByteOffset) -> BrokenImage {
    let header = &disk[usize::try_from(start.get()).expect("inside the disk")..];
    let format = carve::identify(header).expect("the header of an image");
    match Medium::new(disk).validate(format, start) {
        Verdict::Broken(broken) => broken,
        verdict => panic!("no image in pieces: {verdict:?}"),
    }
}

fn search_png(layout: &Fragmented, claimed: &[ByteRange]) -> Attempt {
    search_png_within(layout, claimed, SearchLimits::default(), &never)
}

fn search_png_within(
    layout: &Fragmented,
    claimed: &[ByteRange],
    limits: SearchLimits,
    must_stop: &dyn Fn() -> bool,
) -> Attempt {
    let broken = broken_image(&layout.disk, layout.extents[0].start);
    let search = PieceSearch {
        src: &mut layout.source(),
        medium_len: layout.disk.len() as u64,
        taken: &claimed.iter().copied().collect(),
        limits,
        must_stop,
        scratch: &mut Scratch::new(),
    };
    search.run(broken).expect(NO_BAD_SECTORS)
}

fn reassemble(layout: &Fragmented, claimed: &[ByteRange]) -> Assembly {
    reassemble_on(layout, claimed, ClusterGrid::default())
}

fn reassemble_on(layout: &Fragmented, claimed: &[ByteRange], grid: ClusterGrid) -> Assembly {
    let mut medium = Medium::new(&layout.disk);
    let (path, _) = medium.reassemble(layout.extents[0].start, claimed, grid, &never);
    path.expect("nothing stopped it")
}

fn reassemble_at_cost(layout: &Fragmented) -> (Assembly, Cost) {
    let mut medium = Medium::new(&layout.disk);
    let start = layout.extents[0].start;
    let (path, cost) = medium.reassemble(start, &[], ClusterGrid::default(), &never);
    (path.expect("nothing stopped it"), cost)
}

fn assert_is_layout(path: &Assembly, layout: &Fragmented) {
    assert!(path.is_whole, "{path:?}");
    assert_eq!(path.extents, layout.extents);
    assert_eq!(layout.planted_bytes(), layout.image);
}

fn assert_comes_back(layout: &Fragmented) {
    assert_is_layout(&reassemble(layout, &[]), layout);
}

fn assert_comes_back_in_part(layout: &Fragmented) {
    let path = reassemble(layout, &[]);
    assert!(!path.is_whole, "{path:?}");
    assert_eq!(path.extents, layout.extents);
}

fn assert_goes_on_at_either(layout: &Fragmented, starts: [ByteOffset; 2]) {
    let path = reassemble(layout, &[]);
    assert!(!path.is_whole, "{path:?}");
    assert_eq!(path.extents, layout.extents[..1]);
    let mut places = path.possible_continuations.expect("two places");
    places.sort_unstable();
    assert_eq!(places, starts);
}

fn assert_png_comes_back(attempt: Attempt, layout: &Fragmented) {
    let found = attempt.reassembly.expect("the whole image");
    assert_eq!(found.extents, layout.extents);
    assert_eq!(found.length, layout.image.len() as u64);
    assert_eq!(layout.planted_bytes(), layout.image);
}

fn assert_is_whole_jpeg(bytes: &[u8]) {
    let verdict = Medium::new(bytes).validate(Format::Jpeg, ByteOffset::new(0));
    assert_eq!(verdict, Verdict::Whole(bytes.len() as u64));
}

#[test]
fn a_photograph_comes_back_from_pieces_in_any_order() {
    let with_thumbnail = picture(Camera::COMPACT, 0x0432_1010);
    let without_thumbnail = photo_jpeg(1600, 1200, 0x0432_1011);
    for image in [with_thumbnail, without_thumbnail] {
        for starts in [
            &[4, 300][..],
            &[300, 8],
            &[4, 200, 400],
            &[400, 4, 200],
            &[200, 400, 4],
            &[4, 400, 100, 250],
        ] {
            assert_comes_back(&split_evenly(600, &image, starts));
        }
    }
}

#[test]
fn a_last_piece_of_a_few_rows_is_known_by_the_number_of_units() {
    for (seed, held) in [(0x0900_0160, 60), (0x0900_0240, 16)] {
        let image = without_exif(&picture(Camera::COMPACT, seed));
        let pieces = [(held, 4), (REST, 300)];
        assert_comes_back(&plant(noisy_disk(400, 9), &image, &pieces));
    }
}

#[test]
fn a_last_cluster_of_a_few_hundred_bytes_comes_back() {
    for tail in [300, 500, 700] {
        for seed in [0x0911_0000, 0x0911_0002] {
            let image = picture(Camera::COMPACT, seed);
            for image in [without_exif(&image), image] {
                let image = with_bytes_in_last_block(&image, tail);
                let pieces = [(image.len() / BLOCK, 4), (REST, 120)];
                assert_comes_back(&plant(noisy_disk(192, 1), &image, &pieces));
            }
        }
    }
}

#[test]
fn a_photograph_whose_last_cluster_is_gone_keeps_all_others() {
    let in_two_pieces = [0x0911_0000, 0x0911_0002].map(|seed| (seed, true));
    let in_one_and_seemingly_torn = [0x0912_000C, 0x0912_001B].map(|seed| (seed, false));
    for (seed, is_split) in in_two_pieces.into_iter().chain(in_one_and_seemingly_torn) {
        let image = with_bytes_in_last_block(&picture(Camera::COMPACT, seed), 1500);
        let left = image.len() / BLOCK;
        let pieces = if is_split {
            vec![(left / 2, 4), (left - left / 2, 100)]
        } else {
            vec![(left, 100)]
        };
        let (last_blocks, last_at) = pieces[pieces.len() - 1];
        let behind = (last_at + last_blocks) * BLOCK;

        let other = picture(Camera::COMPACT, seed + 0x0010_0000);
        let end_with_fewer_units = &other[other.len() - 300..];
        let end_with_more_units = &other[other.len() - 3000..];
        let data_without_end = &other[20 * BLOCK..30 * BLOCK];
        for next in [end_with_fewer_units, end_with_more_units, data_without_end] {
            println!("{seed:x}, {} bytes behind it", next.len());
            let disk = noisy_disk(192, 1).with(behind, next);
            assert_comes_back_in_part(&plant(disk, &image, &pieces));
        }
    }
}

#[test]
fn a_photograph_whose_end_is_gone_keeps_all_that_is_left() {
    let evidence_grows = [
        (Camera::COMPACT, 0x0918_002E, false),
        (Camera::COMPACT, 0x0918_0068, false),
        (Camera::PHONE, 0x0918_002E, true),
    ];
    let evidence_falls_and_recovers = [
        (Camera::COMPACT, 0x0918_002D, false),
        (Camera::PHONE, 0x0918_002C, false),
    ];
    let cases = evidence_grows
        .into_iter()
        .chain(evidence_falls_and_recovers);
    for (camera, seed, has_exif) in cases {
        println!("{} {seed:x}", camera.model);
        let image = picture(camera, seed);
        let image = if has_exif {
            image
        } else {
            without_exif(&image)
        };
        let left = [(image.len() / BLOCK, 4)];
        assert_comes_back_in_part(&plant(noisy_disk(192, 1), &image, &left));
    }
}

#[test]
fn a_thumbnail_that_goes_wrong_early_takes_nothing_from_a_photograph() {
    let [own, other] = [0x0915_001C, 0x0916_001C].map(|seed| picture(Camera::COMPACT, seed));
    let image = with_thumbnail_of(&own, &other);
    let held = image.len() / 2 / BLOCK;
    assert_comes_back_in_part(&plant(noisy_disk(192, 1), &image, &[(held, 4)]));
}

#[test]
fn few_places_are_tried_and_none_is_followed_for_little() {
    let disk_with_data_of = |others: Range<u64>| {
        others
            .enumerate()
            .fold(noisy_disk(1300, 10), |disk, (index, seed)| {
                let data = &picture(Camera::COMPACT, seed)[3 * BLOCK..];
                disk.with((400 + 100 * index) * BLOCK, data)
            })
    };

    let image = picture(Camera::COMPACT, 0x0900_0000);
    let held = image.len() / 2 / BLOCK;
    let disk = disk_with_data_of(0x0900_0001..0x0900_0005);
    let whole = plant(disk.clone(), &image, &[(held, 4), (REST, 300)]);
    let (path, cost) = reassemble_at_cost(&whole);
    assert!(path.is_whole, "{path:?}");
    assert!(cost.hypotheses < 15, "{cost:?}");
    let (path, cost) = reassemble_at_cost(&plant(disk, &image, &[(held, 4)]));
    assert!(!path.is_whole, "{path:?}");
    assert!(cost.hypotheses < 8, "{cost:?}");
    assert_eq!(cost.path_decodes, 1, "the first piece and no other");

    let with_two_that_tell_a_little = disk_with_data_of(0x0900_1001..0x0900_1009);
    let image = picture(Camera::COMPACT, 0x0901_0001);
    let torn = plant(with_two_that_tell_a_little, &image, &[(17, 4)]);
    let (path, cost) = reassemble_at_cost(&torn);
    assert!(!path.is_whole, "{path:?}");
    assert_eq!(cost.path_decodes, 1, "{cost:?}");
}

#[test]
fn an_erased_area_behind_a_piece_is_no_part_of_it() {
    let image = picture(Camera::COMPACT, 0x0432_1012);
    for erased in [0x00, 0xFF] {
        for starts in [&[4, 300][..], &[4, 150, 300]] {
            let mut layout = split_evenly(450, &image, starts);
            for piece in &layout.extents[..starts.len() - 1] {
                let end = usize::try_from(piece.end_saturating().get()).expect("inside the disk");
                layout.disk[end..][..16 * BLOCK].fill(erased);
            }
            assert_comes_back(&layout);
        }
    }
}

#[test]
fn a_piece_has_no_byte_behind_the_end_of_the_medium_or_of_what_is_free() {
    let image = picture(Camera::COMPACT, 0x0432_1012);
    let disk = plant(noisy_disk(64, 1), &image, &[(30, 4)]).disk;
    for end in 24 * BLOCK - 9..24 * BLOCK + 9 {
        let claimed = [range(end, disk.len() - end)];
        for (bytes, claimed) in [(&disk[..end], &[][..]), (&disk, &claimed)] {
            let mut medium = Medium::new(bytes);
            let start = ByteOffset::new(4 * BLOCK as u64);
            let (path, _) = medium.reassemble(start, claimed, ClusterGrid::default(), &never);
            let whole_blocks = (end / BLOCK - 4) * BLOCK;
            assert_eq!(
                path.expect("nothing stopped it").extents,
                [range(4 * BLOCK, whole_blocks)],
                "up to {end}"
            );
        }
    }
}

#[test]
fn a_photograph_whose_rest_is_gone_is_given_nothing_else() {
    let [image, other] = [0x0432_1013, 0x0432_1014].map(|seed| picture(Camera::COMPACT, seed));
    let rest_of_other = &other[other.len() / 3 / BLOCK * BLOCK..];
    let disk = noisy_disk(600, 2).with(300 * BLOCK, rest_of_other);
    let held = image.len() / 2 / BLOCK;
    assert_comes_back_in_part(&plant(disk, &image, &[(held, 4)]));
}

#[test]
fn a_bar_over_a_picture_does_not_end_it() {
    let shown = Camera::COMPACT.letterboxed_picture((1024, 768), TAKEN, 0x0B0A_0004, 85);
    let without_thumbnail =
        without_exif(&Camera::PHONE.letterboxed_picture((2048, 1536), TAKEN, 0x0B0A_0005, 256));
    for (image, held) in [(shown, 35), (without_thumbnail, 81)] {
        let whole = plant(noisy_disk(400, 2), &image, &[(held, 4), (REST, 300)]);
        assert_comes_back(&whole);
        assert_comes_back_in_part(&plant(noisy_disk(400, 2), &image, &[(held, 4)]));
    }
}

#[test]
fn a_piece_ends_where_the_data_of_another_photograph_begins() {
    let pair = |seed: u64| [0x0432_2000 + seed, 0x0432_2000 + seed + 1000];
    let alike_where_they_meet = [0x0901_0124, 0x0902_0124];
    let with_exif = [
        (pair(0), 8),
        (pair(0), 12),
        (pair(0), 37),
        (pair(3), 10),
        (pair(3), 40),
        (alike_where_they_meet, 16),
    ];
    let alike_where_they_meet = [0x0901_0144, 0x0902_0144];
    let without = [
        (pair(0), 12),
        (pair(0), 24),
        (pair(1), 9),
        (pair(1), 18),
        (alike_where_they_meet, 17),
    ];
    let with_exif = with_exif.map(|case| (true, case));
    let without = without.map(|case| (false, case));
    for (has_exif, (seeds, held)) in with_exif.into_iter().chain(without) {
        println!("{has_exif} {seeds:x?} {held}");
        let [own, other] = seeds.map(|seed| {
            let image = picture(Camera::COMPACT, seed);
            if has_exif {
                image
            } else {
                without_exif(&image)
            }
        });
        let rest_of_other = &other[other.len() / 3 / BLOCK * BLOCK..];
        let disk = noisy_disk(300, 6).with((4 + held) * BLOCK, rest_of_other);
        assert_comes_back_in_part(&plant(disk, &own, &[(held, 4)]));
    }
}

#[test]
fn a_cluster_of_another_photograph_behind_a_piece_is_left_out() {
    let rest_does_not_go_on = [
        (Camera::COMPACT, (2048, 512), 0x0918_0092, 42),
        (Camera::PHONE, (1024, 768), 0x0918_0023, 21),
        (Camera::PHONE, (2048, 512), 0x0918_000D, 21),
    ];
    let rest_seems_to_go_on = [
        (Camera::COMPACT, (2048, 512), 0x0918_0036, 8),
        (Camera::PHONE, (2048, 512), 0x0918_0092, 43),
    ];
    let cases = rest_does_not_go_on.into_iter().chain(rest_seems_to_go_on);
    for (camera, size, seed, held) in cases {
        println!("{} {seed:x}", camera.model);
        let [own, other] = [seed, seed + 0x0010_0000].map(|seed| camera.picture(size, TAKEN, seed));
        let disk = noisy_disk(192, 9)
            .with((4 + held) * BLOCK, &other[20 * BLOCK..21 * BLOCK])
            .with(100 * BLOCK, &own[(held + 1) * BLOCK..]);
        assert_comes_back_in_part(&plant(disk, &own, &[(held, 4)]));
    }
}

fn assert_ends_behind(start: usize, held: &[u8], other: &[u8]) {
    let first = range(start, held.len());
    let layout = Fragmented {
        disk: noisy_disk(300, 6)
            .with(start, held)
            .with(start + held.len(), other)
            .into_bytes(),
        extents: vec![first],
        image: held.to_vec(),
    };
    let grid = ClusterGrid::of_blocks(start as u64);
    assert_eq!(reassemble_on(&layout, &[], grid).extents, [first]);

    let mut medium = Medium::new(&layout.disk);
    let photograph = medium.photograph(first.start, grid);
    let Medium { src, len, scratch } = &mut medium;
    let (beginning, _) =
        join::follow_first_piece(src, &photograph, &Spans::default(), *len, scratch);
    assert_eq!(beginning.range, first);
}

#[test]
fn a_piece_ends_where_its_pixels_say_so_though_the_rows_go_on() {
    for (has_exif, camera, size, seed, held, skipped) in [
        (true, Camera::COMPACT, (1024, 768), 0x0C0A_001D, 6, 0),
        (true, Camera::PHONE, (2048, 512), 0x0C0A_0051, 6, 5),
        (false, Camera::COMPACT, (1024, 768), 0x0C0A_0036, 6, 5),
        (false, Camera::PHONE, (1024, 768), 0x0C0A_005A, 18, 0),
    ] {
        println!("{} {seed:x}", camera.model);
        let [own, other] = [seed, seed + 0x0010_0000].map(|seed| {
            let image = camera.picture(size, TAKEN, seed);
            if has_exif {
                image
            } else {
                without_exif(&image)
            }
        });
        let rest_of_other = &other[(held + skipped) * BLOCK..];
        assert_ends_behind(4 * BLOCK, &own[..held * BLOCK], rest_of_other);
    }
}

#[test]
fn a_piece_ends_where_only_the_thumbnail_says_so() {
    for (camera, seed, held, skipped) in [
        (Camera::COMPACT, 0x0C0C_0064, 6, 4),
        (Camera::PHONE, 0x0C0C_0087, 6, 4),
    ] {
        println!("{} {seed:x}", camera.model);
        let [own, other] = [seed, seed + 0x0010_0000].map(|seed| picture(camera, seed));
        let rest_of_other = &other[(held + skipped) * BLOCK..];
        assert_ends_behind(4 * BLOCK, &own[..held * BLOCK], rest_of_other);
    }
}

#[test]
fn a_piece_goes_on_where_little_foretells_its_picture() {
    let wide = |camera: Camera, seed| camera.picture((2048, 512), TAKEN, seed);
    let barred = |camera: Camera, seed| camera.letterboxed_picture((1024, 768), TAKEN, seed, 85);
    for image in [
        picture(Camera::COMPACT, 0x0C0E_0318),
        picture(Camera::COMPACT, 0x0C0E_038A),
        wide(Camera::COMPACT, 0x0C0E_00B8),
        wide(Camera::PHONE, 0x0C0E_07E5),
        barred(Camera::PHONE, 0x0C0E_0339),
        barred(Camera::COMPACT, 0x0C0E_016A),
    ] {
        let held = image.len() / BLOCK - 3;
        assert_ends_behind(4 * BLOCK, &image[..held * BLOCK], &[]);
    }
}

#[test]
fn a_piece_ends_where_a_cluster_of_another_volume_begins() {
    let text = b"The quick brown fox jumps over the lazy dog. ".repeat(4096);
    for (camera, seed, behind) in [
        (Camera::COMPACT, 0x0C0D_0001, 1024),
        (Camera::COMPACT, 0x0C0D_0016, 512),
        (Camera::PHONE, 0x0C0D_0003, 1536),
        (Camera::PHONE, 0x0C0D_0004, 2048),
    ] {
        println!("{} {seed:x}", camera.model);
        let [own, other] = [seed, seed + 0x0010_0000].map(|seed| picture(camera, seed));
        let start = 4 * BLOCK + behind;
        let held = &own[..20 * BLOCK - behind];
        assert_ends_behind(start, held, &other[24 * BLOCK..]);
        assert_ends_behind(start, held, &text);
    }
}

#[test]
fn a_photograph_ends_in_front_of_another_wherever_its_pixels_are_torn() {
    for (camera, seed, smaller, other, held) in [
        (Camera::COMPACT, 0x0927_01A3, (640, 480), 0x0928_026B, 24),
        (Camera::PHONE, 0x0927_018B, (512, 384), 0x0928_018B, 23),
    ] {
        println!("{} {seed:x}", camera.model);
        let own = picture(camera, seed);
        let other = camera.picture(smaller, TAKEN, other);
        let end_of_other = &other[(other.len() / BLOCK - 8) * BLOCK..];
        let disk = noisy_disk(400, 1)
            .with((4 + held) * BLOCK, end_of_other)
            .with(300 * BLOCK, &own[26 * BLOCK..]);
        assert_comes_back_in_part(&plant(disk, &own, &[(held, 4)]));
    }
}

#[test]
fn another_shot_of_the_scene_is_no_rest_of_a_photograph() {
    let thumbnail_and_rows_fit_both = (0x5C0E_001B, (0, 2), 14);
    for (seed, moved, held) in [
        (0x5C0E_0001, (6, 4), 14),
        (0x5C0E_0001, (6, 4), 43),
        (0x5C0E_0002, (6, 4), 14),
        (0x5C0E_0002, (6, 4), 19),
        thumbnail_and_rows_fit_both,
    ] {
        println!("{seed:x}, {held}");
        let moved = [(0, 0), moved];
        let (own, other) = shot_and_rest_of_another(Camera::COMPACT, seed, moved, held, 0);
        let disk = noisy_disk(400, 3).with(100 * BLOCK, &other);
        assert_comes_back_in_part(&plant(disk.clone(), &own, &[(held, 4)]));
        assert_comes_back(&plant(disk, &own, &[(held, 4), (REST, 300)]));
    }
}

#[test]
fn a_piece_that_goes_on_as_another_shot_is_cut_where_that_begins() {
    let beyond_the_range_of_levels = (Camera::PHONE, 0x5C0E_0007, (38, 4), 9, -2);
    let ends_in_a_few_units = (Camera::COMPACT, 0x5C0E_2002, (0, 2), 7, 1);
    for (camera, seed, moved, held, later) in [
        (Camera::COMPACT, 0x5C0E_0000, (38, 4), 19, -2),
        (Camera::COMPACT, 0x5C0E_0000, (38, 4), 38, -2),
        (Camera::COMPACT, 0x5C0E_0001, (38, 4), 19, -2),
        beyond_the_range_of_levels,
        (Camera::COMPACT, 0x5C0E_0004, (2, 0), 19, 0),
        (Camera::COMPACT, 0x5C0E_000C, (0, 2), 19, 0),
        (Camera::PHONE, 0x5C0E_0014, (3, 1), 14, 0),
        ends_in_a_few_units,
    ] {
        println!("{} {seed:x}, {held}", camera.model);
        let moved = [(0, 0), moved];
        let (own, other) = shot_and_rest_of_another(camera, seed, moved, held, later);
        let disk = noisy_disk(400, 4).with((4 + held) * BLOCK, &other);
        assert_comes_back(&plant(disk, &own, &[(held, 4), (REST, 300)]));
    }
}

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
        println!("{} {seed:x}", camera.model);
        let moved = [(0, 0), moved];
        let (own, other) = shot_and_rest_of_another(camera, seed, moved, held, later);
        let (second, third) = other.split_at(4 * BLOCK);
        let disk = noisy_disk(400, 4)
            .with((4 + held) * BLOCK, second)
            .with(200 * BLOCK, third);
        assert_comes_back_in_part(&plant(disk.clone(), &own, &[(held, 4)]));
        assert_comes_back(&plant(disk, &own, &[(held, 4), (REST, 300)]));
    }
}

#[test]
fn a_photograph_whose_pixels_are_torn_stays_whole_when_nothing_else_goes_on() {
    let break_in = |image: &[u8]| {
        assert_is_whole_jpeg(image);
        let mut medium = Medium::new(image);
        let photograph = medium.photograph(ByteOffset::new(0), ClusterGrid::default());
        let Medium { src, len, scratch } = &mut medium;
        join::find_break(src, &photograph, *len, scratch)
    };
    for (seed, moved, held) in [(0x5C0E_0004, (2, 0), 19), (0x5C0E_000C, (0, 2), 19)] {
        println!("{seed:x}");
        let moved = [(0, 0), moved];
        let (own, other) = shot_and_rest_of_another(Camera::COMPACT, seed, moved, held, 0);
        assert_eq!(break_in(&own), None);
        let glued = [&own[..held * BLOCK], &other].concat();
        let broken = break_in(&glued).expect("a second shot in it");
        assert_eq!(broken.break_at, ByteOffset::new((held * BLOCK) as u64));

        let layout = plant(noisy_disk(400, 11), &glued, &[(REST, 4)]);
        let path = reassemble(&layout, &[]);
        assert_is_layout(&path, &layout);
        assert!(path.certainty < 0.0, "{path:?}");
    }
}

#[test]
fn a_join_in_a_plain_sky_stands_by_the_number_of_units_alone() {
    for (seed, moved, held, later) in [
        (0x5C0E_0001, [(38, 0), (0, 4)], 9, 2),
        (0x5C0E_0004, [(0, 0), (38, 4)], 8, -2),
    ] {
        println!("{seed:x}");
        let (own, other) = shot_and_rest_of_another(Camera::COMPACT, seed, moved, held, later);
        let (second, third) = other.split_at(other.len() / 2 / BLOCK * BLOCK);
        let disk = noisy_disk(400, 5)
            .with(100 * BLOCK, second)
            .with(200 * BLOCK, third);
        let layout = plant(disk, &own, &[(held, 4)]);
        let (path, cost) = reassemble_at_cost(&layout);
        assert!(!path.is_whole, "{path:?}");
        assert_eq!(path.extents, layout.extents);
        assert!(cost.path_decodes < 10, "nowhere twice: {cost:?}");
    }
}

#[test]
fn of_two_places_that_tell_as_much_neither_is_taken() {
    let image = picture(Camera::COMPACT, 0x0432_1015);
    let layout = split_evenly(700, &image, &[4, 300]);
    let held = usize::try_from(layout.extents[0].len).expect("a small piece");
    let second_rest = range(500 * BLOCK, image.len() - held);
    let with_second_rest_of = |image: &[u8]| {
        let mut layout = layout.clone();
        layout.disk[500 * BLOCK..][..image.len() - held].copy_from_slice(&image[held..]);
        layout
    };

    let brighter = with_brightness_shift(&image, held + 100..image.len());
    let with_brighter_rest = with_second_rest_of(&brighter);
    assert_goes_on_at_either(
        &with_brighter_rest,
        [layout.extents[1].start, second_rest.start],
    );
    let path = reassemble(&with_brighter_rest, &[second_rest]);
    assert_is_layout(&path, &layout);

    let path = reassemble(&with_second_rest_of(&image), &[]);
    assert!(path.is_whole, "{path:?}");
    assert_eq!(path.possible_continuations, None);
}

#[test]
fn of_two_pieces_for_the_middle_neither_is_taken() {
    let image = picture(Camera::COMPACT, 0x0432_1025);
    let mut layout = split_evenly(700, &image, &[4, 300, 150]);
    let [first, middle] =
        [0, 1].map(|piece| usize::try_from(layout.extents[piece].len).expect("a small piece"));
    let brighter = with_brightness_shift(&image, first + 100..first + middle);
    layout.disk[500 * BLOCK..][..middle].copy_from_slice(&brighter[first..][..middle]);

    let second_middle = range(500 * BLOCK, middle);
    assert_goes_on_at_either(&layout, [layout.extents[1].start, second_middle.start]);
    assert_is_layout(&reassemble(&layout, &[second_middle]), &layout);
}

#[test]
fn one_reading_serves_photographs_of_every_quality() {
    let fine = photo_jpeg_with_quality(1600, 1200, 0x0432_1016, 92);
    let coarse = photo_jpeg_with_quality(1600, 1200, 0x0432_1017, 60);
    let layout = split_evenly(700, &coarse, &[4, 300]);
    let mut disk = layout.disk.clone();
    disk[500 * BLOCK..][..fine.len()].copy_from_slice(&fine);

    let mut medium = Medium::new(&disk);
    let [fine, coarse] = [ByteOffset::new(500 * BLOCK as u64), layout.extents[0].start]
        .map(|start| medium.photograph(start, ClusterGrid::default()));
    assert_eq!(fine.header().coding_key(), coarse.header().coding_key());
    let runs = medium.decodable_runs(fine.header());
    let (path, _) = medium.assemble(&coarse, &runs, &[], &never);
    assert_is_layout(&path.expect("nothing stopped it"), &layout);
}

#[test]
fn a_join_that_decodes_but_shows_is_no_file() {
    const MCUS_PER_ROW: usize = 80;
    const RESTART_INTERVAL: u16 = 10;

    let photo = |seed| photo_jpeg_with_restarts(640, 480, seed, RESTART_INTERVAL);
    let (own, other) = (photo(0x5EA7_0001), photo(0x5EA7_0002));
    let [at_the_start_of_a_row, late_in_a_row] = [0, 70];
    for column in [at_the_start_of_a_row, late_in_a_row] {
        let marker = (30 * MCUS_PER_ROW + column) / usize::from(RESTART_INTERVAL);
        let end_of_marker = |image: &[u8]| {
            (0..image.len() - 1)
                .filter(|&at| image[at] == 0xFF && (0xD0..=0xD7).contains(&image[at + 1]))
                .nth(marker - 1)
                .expect("a marker there")
                + 2
        };
        let own = with_comment_aligning(&own, end_of_marker(&own), BLOCK);
        let held = end_of_marker(&own);
        let rest_of_other = &other[end_of_marker(&other)..];
        let two_in_one = [&own[..held], rest_of_other].concat();
        decode_rgba(Format::Jpeg, &two_in_one).expect("a picture, if not a photograph");

        let disk = Disk::noisy(192 * BLOCK, 0x0432_1004).with(64 * BLOCK, rest_of_other);
        let held = held / BLOCK;
        assert_comes_back_in_part(&plant(disk.clone(), &own, &[(held, 4)]));
        assert_comes_back(&plant(disk, &own, &[(held, 4), (REST, 128)]));
    }
}

#[test]
fn a_png_in_pieces_comes_back_wherever_it_was_split() {
    let [chunk_of_libpng, largest_usual_chunk, one_chunk_for_all] = [8 << 10, 64 << 10, usize::MAX];
    for chunk in [chunk_of_libpng, largest_usual_chunk, one_chunk_for_all] {
        let image = photo_png(360, 240, 0x0432_1006, chunk);
        let blocks = image.len().div_ceil(BLOCK);
        assert!(blocks > 16, "larger than the chunks that end inside it");
        for held in 1..blocks {
            for rest in [1, 120] {
                let layout = plant(noisy_disk(192, 1), &image, &[(held, 60), (REST, rest)]);
                assert_png_comes_back(search_png(&layout, &[]), &layout);
            }
        }
    }

    let image = photo_png(300, 200, 0x0432_1007, chunk_of_libpng);
    let pieces = [(5, 60), (4, 20), (3, 90), (REST, 100)];
    let layout = plant(noisy_disk(192, 1), &image, &pieces);
    assert_png_comes_back(search_png(&layout, &[]), &layout);
}

#[test]
fn a_png_cut_inside_a_length_or_a_checksum_is_not_found() {
    let plain = photo_png(120, 90, 0x0432_1009, 8 << 10);
    let ihdr_end = idat_payload_offset(&plain) - 8;
    let with_bytes_in_last_block = |tail: usize| {
        let text = (tail + 2 * BLOCK - (plain.len() + 12) % BLOCK) % BLOCK;
        let length = u32::try_from(text).expect("less than a block");
        let mut chunk = [&length.to_be_bytes(), &b"tEXt"[..]].concat();
        chunk.resize(12 + text, 0);
        let mut image = plain.clone();
        image.splice(ihdr_end..ihdr_end, chunk);
        update_png_checksums(&mut image);
        assert_eq!(image.len() % BLOCK, tail);
        image
    };
    let is_lost = |tail: &usize| {
        let image = with_bytes_in_last_block(*tail);
        let pieces = [(image.len() / BLOCK, 60), (REST, 100)];
        let layout = plant(noisy_disk(192, 1), &image, &pieces);
        let found = search_png(&layout, &[]).reassembly;
        found.is_none_or(|found| {
            assert_eq!(found.extents, layout.extents);
            false
        })
    };
    let lost: Vec<usize> = (1..=20).filter(is_lost).collect();
    let inside_the_last_checksum = 1..=3;
    let inside_the_last_length_or_the_checksum_before_it = 9..=15;
    let cannot_be_proven: Vec<usize> = inside_the_last_checksum
        .chain(inside_the_last_length_or_the_checksum_before_it)
        .collect();
    assert_eq!(lost, cannot_be_proven);
}

#[test]
fn a_png_is_looked_for_in_text_at_little_cost() {
    let sentence = b"Nothing here is a picture or goes on with one. ";
    assert_eq!(sentence.len() % 2, 1, "each letter comes to lie everywhere");
    let mut disk = sentence.repeat(16 << 10);
    let image = photo_png(360, 240, 0x0432_1008, usize::MAX);
    let (header, held, rest) = (90 * BLOCK, 9 * BLOCK, 160 * BLOCK);
    disk[header..][..held].copy_from_slice(&image[..held]);
    let mut layout = Fragmented {
        disk,
        extents: vec![range(header, held), range(rest, image.len() - held)],
        image,
    };

    let attempt = search_png(&layout, &[]);
    assert_eq!(attempt.reassembly, None);
    assert!(attempt.cost.hypotheses > 100, "{:?}", attempt.cost);
    assert_eq!(attempt.cost.probe_bytes, 0, "{:?}", attempt.cost);

    let missing = &layout.image[held..];
    layout.disk[rest..][..missing.len()].copy_from_slice(missing);
    let attempt = search_png(&layout, &[]);
    let length = layout.image.len() as u64;
    assert!((1..=length).contains(&attempt.cost.probe_bytes));
    assert_png_comes_back(attempt, &layout);
}

#[test]
fn bytes_another_recovery_already_claimed_are_not_offered_to_a_search() {
    let drawing = photo_png(300, 200, 0x0432_1002, 8 << 10);
    let drawing = split_evenly(450, &drawing, &[4, 300]);
    assert_png_comes_back(search_png(&drawing, &[]), &drawing);
    let attempt = search_png(&drawing, &drawing.extents[1..]);
    assert_eq!(attempt.reassembly, None);

    let photo = split_evenly(450, &picture(Camera::COMPACT, 0x0432_1002), &[4, 300]);
    assert_comes_back(&photo);
    let path = reassemble(&photo, &photo.extents[1..]);
    assert!(!path.is_whole && path.extents.len() == 1, "{path:?}");
}

#[test]
fn a_search_does_not_decode_its_way_through_an_erased_area() {
    const ERASED: usize = 64 * BLOCK;
    let [torn, other] = [0x0432_100C, 0x0432_100D].map(|seed| photo_jpeg(640, 480, seed));
    let block_of_other = &other[4 * BLOCK..5 * BLOCK];
    let mut disk = vec![0; 32 * ERASED];
    disk[..4 * BLOCK].copy_from_slice(&torn[..4 * BLOCK]);
    for start in (ERASED..disk.len()).step_by(ERASED) {
        disk[start..][..BLOCK].copy_from_slice(block_of_other);
    }

    let reads = ReadCounter::default();
    let mut medium = Medium {
        src: reads.counting(Cursor::new(&disk)),
        len: disk.len() as u64,
        scratch: Scratch::new(),
    };
    let start = ByteOffset::new(0);
    let (path, cost) = medium.reassemble(start, &[], ClusterGrid::default(), &never);
    assert!(!path.expect("nothing stopped it").is_whole);
    assert!(cost.hypotheses > 0, "{cost:?}");
    let (once_for_the_index, all_reads) = (medium.len, reads.bytes());
    assert!(
        all_reads < 2 * once_for_the_index,
        "{all_reads} bytes of {once_for_the_index}"
    );
}

#[test]
fn no_byte_is_reported_twice_in_one_image() {
    let chunk = |data: &[u8]| {
        let length = u32::try_from(data.len()).expect("a small chunk");
        let named = [&b"noTe"[..], data].concat();
        let checksum = crc32fast::hash(&named).to_be_bytes();
        [&length.to_be_bytes(), named.as_slice(), &checksum].concat()
    };
    let small = png(8, 8);
    let (header, picture) = small.split_at(33);
    let noise = Disk::noisy(4 * BLOCK, 0x0432_1001).into_bytes();
    let (block_in_front, noise) = noise.split_at(BLOCK);

    let (chunk_overhead, chunk_header) = (12, 8);
    let first_len = 3 * BLOCK - header.len() - chunk_overhead - chunk_header;
    let beginning = [header, &chunk(&noise[..first_len])[..chunk_header + 64]].concat();
    let second = [block_in_front, &beginning].concat();
    let rest = [&chunk(&second), picture].concat();
    let ending = &rest[chunk_header + second.len()..];
    let first = [&noise[..64], ending, &noise[64 + ending.len()..first_len]].concat();
    let image = [header, &chunk(&first), &rest].concat();

    let (held, missing) = image.split_at(3 * BLOCK);
    assert!([block_in_front, held].concat().starts_with(missing));
    let disk = Disk::filled(64 * BLOCK).with(7 * BLOCK, block_in_front);
    let whole = plant(disk.clone(), &image, &[(3, 8), (REST, 20)]);
    assert_png_comes_back(search_png(&whole, &[]), &whole);
    let torn = plant(disk, &image, &[(3, 8)]);
    assert_eq!(search_png(&torn, &[]).reassembly, None);
}

#[test]
fn the_hypothesis_budget_bounds_the_search() {
    let drawing = photo_png(300, 200, 0x0432_100A, 8 << 10);
    let drawing = split_evenly(64, &drawing, &[4, 40]);
    let one = SearchLimits {
        max_hypotheses: 1,
        ..SearchLimits::default()
    };
    let attempt = search_png_within(&drawing, &[], one, &never);
    assert_eq!(attempt.reassembly, None);
    assert_eq!(attempt.cost.hypotheses, 1);
}

#[test]
fn the_search_steps_on_the_volume_grid_rather_than_the_medium_one() {
    const VOLUME: usize = 1;
    const CLUSTER: usize = 2;
    let on_clusters = |pieces: [(usize, usize); 2], rest: usize| {
        let of_volume = |cluster| VOLUME + cluster * CLUSTER;
        let [first, second] = pieces.map(|(held, at)| (held * CLUSTER, of_volume(at)));
        [first, second, (REST, of_volume(rest))]
    };
    let [from_the_medium, from_the_volume] = [0, VOLUME * BLOCK].map(|origin| {
        let cluster = NonZero::new((CLUSTER * BLOCK) as u64).expect("a cluster has bytes");
        ClusterGrid::new(cluster, origin as u64)
    });

    let drawing = photo_png(300, 200, 0x0432_1005, 8 << 10);
    let pieces = on_clusters([(1, 0), (2, 6)], 14);
    let drawing = plant(noisy_disk(192, 1), &drawing, &pieces);
    let search_on = |grid| {
        let limits = SearchLimits {
            grid,
            ..SearchLimits::default()
        };
        search_png_within(&drawing, &[], limits, &never)
    };
    assert_eq!(search_on(from_the_medium).reassembly, None);
    assert_png_comes_back(search_on(from_the_volume), &drawing);

    let photo = picture(Camera::COMPACT, 0x0432_1005);
    let pieces = on_clusters([(12, 0), (12, 26)], 50);
    let photo = plant(noisy_disk(192, 1), &photo, &pieces);
    assert!(!reassemble_on(&photo, &[], from_the_medium).is_whole);
    assert_is_layout(&reassemble_on(&photo, &[], from_the_volume), &photo);
}

#[test]
fn a_fragmented_png_declares_its_size_so_a_search_can_skip_the_small_ones() {
    let half_of = |image: &[u8]| {
        let disk = Disk::filled(64 * BLOCK).with(4 * BLOCK, &image[..image.len() / 2]);
        broken_image(&disk.into_bytes(), ByteOffset::new(4 * BLOCK as u64))
    };

    let icon = half_of(&icon_png(48, 0x51CE));
    assert_eq!(icon.declared_size, Some((48, 48)));
    assert!(!icon.meets_min_long_side(300));
    assert!(icon.meets_min_long_side(0), "no floor leaves nothing out");

    let picture = half_of(&png(1600, 40));
    assert_eq!(picture.declared_size, Some((1600, 40)));
    assert!(picture.meets_min_long_side(300));
}

#[test]
fn a_search_ends_when_it_is_told_to() {
    let at_once = || true;
    let drawing = photo_png(300, 200, 0x0432_100B, 8 << 10);
    let drawing = split_evenly(450, &drawing, &[4, 300]);
    let attempt = search_png_within(&drawing, &[], SearchLimits::default(), &at_once);
    assert_eq!(attempt.reassembly, None);
    assert_eq!(attempt.cost.hypotheses, 0);

    let photo = split_evenly(450, &picture(Camera::COMPACT, 0x0432_100B), &[4, 300]);
    let mut medium = Medium::new(&photo.disk);
    let start = photo.extents[0].start;
    let (path, _) = medium.reassemble(start, &[], ClusterGrid::default(), &at_once);
    assert_eq!(path, None);
}

mod rebuild {
    use std::ops::Range;
    use std::{iter, slice};

    use argos_engine::carve::compose::{Composed, compose};
    use argos_engine::carve::rebuild::{self, Leftovers, Rebuilt};
    use argos_engine::carve::{BLOCK_BYTES as BLOCK, ClusterGrid, Scratch};
    use argos_engine::finding::{ByteOffset, ByteRange, PixelImage, ResumePoint, Spans};
    use argos_engine::fixture::images::{Camera, Disk, TAKEN, jpeg_header, noise, without_exif};

    use super::{Medium, assert_is_whole_jpeg, picture, pixels, range, with_thumbnail_of};

    struct PhotographWithGaps {
        disk: Vec<u8>,
        start: usize,
        image: Vec<u8>,
        gaps: Vec<Range<usize>>,
    }

    impl PhotographWithGaps {
        fn new(image: Vec<u8>, gap: Range<usize>, written: &[u8]) -> Self {
            Self::with_gaps(image, &[gap], written)
        }

        fn with_gaps(image: Vec<u8>, gaps: &[Range<usize>], written: &[u8]) -> Self {
            Self::behind_a_block(0, image, gaps, written)
        }

        fn behind_a_block(
            bytes: usize,
            image: Vec<u8>,
            gaps_in_blocks: &[Range<usize>],
            mut written: &[u8],
        ) -> Self {
            let start = 4 * BLOCK + bytes;
            let noise = Disk::noisy(start + image.len() + 64 * BLOCK, 0x9A11_0000_0000_0001);
            let mut disk = noise.with(start, &image);
            let mut gaps = Vec::new();
            for blocks in gaps_in_blocks {
                let gap = blocks.start * BLOCK - bytes..blocks.end * BLOCK - bytes;
                let (here, rest) = written.split_at(gap.len());
                disk = disk.with(start + gap.start, here);
                gaps.push(gap);
                written = rest;
            }
            Self {
                disk: disk.into_bytes(),
                start,
                image,
                gaps,
            }
        }

        fn rebuild(&self) -> Option<Rebuilt> {
            self.rebuild_from(self.gaps[0].start, &[])
        }

        fn rebuild_from(&self, held_bytes: usize, claimed: &[ByteRange]) -> Option<Rebuilt> {
            let mut medium = Medium::new(&self.disk);
            let start = ByteOffset::new(self.start as u64);
            let photograph = medium.photograph(start, ClusterGrid::of_blocks(start.get()));
            let runs = medium.decodable_runs(photograph.header());
            let known = [range(self.start, held_bytes)];
            let taken: Spans = claimed.iter().chain(&known).copied().collect();
            let leftovers = Leftovers {
                image_ends: &runs.image_ends(),
                orphans: &runs.orphans(&taken),
                taken: &taken,
            };
            let Medium { src, scratch, .. } = &mut medium;
            let (rebuilt, _) =
                rebuild::find_remaining_parts(src, &photograph, &known, leftovers, scratch);
            rebuilt
        }

        fn data_and_extents(&self, rebuilt: &Rebuilt) -> (Vec<u8>, Vec<ByteRange>) {
            let inside = |at: u64| usize::try_from(at).expect("inside the disk");
            let beginning = range(self.start, inside(rebuilt.first_piece_len));
            let parts = rebuilt.parts.iter().map(|part| part.range);
            let extents: Vec<ByteRange> = iter::once(beginning).chain(parts).collect();
            let data = extents
                .iter()
                .flat_map(|extent| {
                    &self.disk[inside(extent.start.get())..inside(extent.end_saturating().get())]
                })
                .copied()
                .collect();
            (data, extents)
        }

        fn compose(&self, rebuilt: &Rebuilt) -> Composed {
            let (data, extents) = self.data_and_extents(rebuilt);
            let parts = rebuilt.parts.iter();
            let resume_points: Vec<ResumePoint> = parts.map(|part| part.resume_point).collect();
            compose(None, &data, &extents, &resume_points, &mut Scratch::new())
                .expect("parts of a photograph")
        }

        fn left_behind_gaps(&self) -> Vec<Range<usize>> {
            let ends = self.gaps[1..]
                .iter()
                .map(|gap| gap.start)
                .chain([self.image.len()]);
            iter::zip(&self.gaps, ends)
                .map(|(gap, end)| gap.end..end)
                .filter(|left| !left.is_empty())
                .collect()
        }

        fn assert_comes_back(&self) {
            self.assert_rebuilt(&self.rebuild().expect("what is left of the photograph"));
        }

        fn assert_has_no_other_part(&self) {
            let rebuilt = self.rebuild();
            assert!(rebuilt.is_none(), "{rebuilt:?}");
        }

        fn assert_rebuilt(&self, rebuilt: &Rebuilt) {
            self.assert_rebuilt_from(&self.left_behind_gaps(), rebuilt);
        }

        fn assert_rebuilt_from(&self, left: &[Range<usize>], rebuilt: &Rebuilt) {
            self.assert_parts_lie_in(left, rebuilt);
            let made = self.compose(rebuilt);
            assert_is_whole_jpeg(&made.bytes);
            self.assert_shows_the_photograph(&made, rebuilt);
        }

        fn assert_parts_lie_in(&self, left: &[Range<usize>], rebuilt: &Rebuilt) {
            let beginning = usize::try_from(rebuilt.first_piece_len).expect("inside the disk");
            assert!(beginning <= self.gaps[0].start, "{rebuilt:?}");
            assert_eq!(rebuilt.parts.len(), left.len(), "{rebuilt:?}");
            for (part, left) in rebuilt.parts.iter().zip(left) {
                let Range { start, end } = Range::from(part.range);
                let [start, end] = [start, end]
                    .map(|at| usize::try_from(at).expect("inside the disk") - self.start);
                let next_cluster = (self.start + left.start).next_multiple_of(BLOCK) - self.start;
                let begins = left.start..next_cluster + BLOCK;
                assert!(begins.contains(&start), "{start} of {left:?}");
                assert_eq!(end, left.end, "the end of {left:?}");
            }
        }

        fn assert_shows_the_photograph(&self, made: &Composed, rebuilt: &Rebuilt) {
            const BLURRED: u32 = 2;
            const MAX_LEVELS_OFF: u8 = 8;

            let [own, new] = [&self.image, &made.bytes].map(|jpeg| pixels(jpeg));
            let all = 0..own.width();
            let first_missing = made.missing_rows[0][0];
            let above = 0..first_missing.saturating_sub(BLURRED);
            let off = max_difference(&own, &new, above, all.clone());
            assert_eq!(off, 0, "above row {first_missing}");

            let (header, _) = jpeg_header(&self.image);
            let per_row = header.mcus_per_row();
            let (width, height) = header.mcu_size();
            let rows = |mcu_rows: Range<u32>| {
                mcu_rows.start * height + BLURRED..mcu_rows.end * height - BLURRED
            };
            let row_of = |mcu: u32| rows(mcu / per_row..mcu / per_row + 1);
            let column_of = |mcu: u32| mcu % per_row * width;
            for part in &rebuilt.parts {
                let first = part.resume_point.mcu_index;
                let end = first + part.mcus;
                let first_row = (row_of(first), column_of(first) + BLURRED..all.end);
                let full_rows = (rows(first.div_ceil(per_row)..end / per_row), all.clone());
                let last_row = (row_of(end), 0..column_of(end).saturating_sub(BLURRED));
                for (rows, columns) in [first_row, full_rows, last_row] {
                    if columns.is_empty() {
                        continue;
                    }
                    let off = max_difference(&own, &new, rows.clone(), columns.clone());
                    assert!(
                        off <= MAX_LEVELS_OFF,
                        "{off} levels in {rows:?}, {columns:?}"
                    );
                }
            }
        }
    }

    fn max_difference(
        one: &PixelImage,
        other: &PixelImage,
        rows: Range<u32>,
        columns: Range<u32>,
    ) -> u8 {
        assert_eq!((one.width(), one.height()), (other.width(), other.height()));
        let at = |row: u32, column: u32| {
            (row as usize * one.width() as usize + column as usize) * PixelImage::BYTES_PER_PIXEL
        };
        rows.map(|row| at(row, columns.start)..at(row, columns.end))
            .flat_map(|line| iter::zip(&one.rgba()[line.clone()], &other.rgba()[line]))
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0)
    }

    fn header_len(image: &[u8]) -> usize {
        let (_, data) = jpeg_header(image);
        usize::try_from(data.byte_offset()).expect("inside the image")
    }

    #[test]
    fn a_photograph_whose_middle_is_gone_is_put_together_around_it() {
        let text = b"The quick brown fox jumps over the lazy dog. ".repeat(4096);
        let other = picture(Camera::COMPACT, 0x0E_0001);
        let written = [
            ("noise", noise(1, 128 * 1024)),
            ("nothing", vec![0; 128 * 1024]),
            ("text", text),
            ("a photograph", other[77 * 1024 + 1..].to_vec()),
        ];
        for (camera, seed, gap) in [
            (Camera::COMPACT, 0x0A_0001, 10..30),
            (Camera::COMPACT, 0x0A_0002, 20..21),
            (Camera::PHONE, 0x0A_0002, 10..30),
            (Camera::PHONE, 0x0A_0003, 21..38),
            (Camera::MARKED, 0x0A_0003, 10..30),
            (Camera::MARKED, 0x0A_0002, 33..63),
        ] {
            for (what, written) in &written {
                println!("{} {seed:x}, {gap:?} with {what}", camera.model);
                PhotographWithGaps::new(picture(camera, seed), gap.clone(), written)
                    .assert_comes_back();
            }
        }
    }

    #[test]
    fn an_end_begins_where_a_cluster_of_another_volume_ends() {
        let gap = 12..24;
        for (camera, seed, behind) in [
            (Camera::COMPACT, 0x0A_0001, 3584),
            (Camera::COMPACT, 0x0A_0002, 512),
            (Camera::PHONE, 0x0A_0002, 3584),
            (Camera::PHONE, 0x0A_0003, 2048),
        ] {
            println!("{} {seed:x}, {behind} bytes behind", camera.model);
            let image = picture(camera, seed);
            let gaps = slice::from_ref(&gap);
            let written = &picture(camera, 0x0E_0001)[37 * 1024 + 1..];
            PhotographWithGaps::behind_a_block(behind, image, gaps, written).assert_comes_back();
        }
    }

    #[test]
    fn a_beginning_of_less_than_two_rows_is_not_believed() {
        let image = picture(Camera::COMPACT, 0x0A_0002);
        let other = picture(Camera::COMPACT, 0x0E_0001);
        let header_len = header_len(&image);
        let first_block_of_data = header_len.div_ceil(BLOCK);
        let data_of_other = &other[first_block_of_data * BLOCK..];
        let photo = PhotographWithGaps::new(image, first_block_of_data..30, data_of_other);
        let held = first_block_of_data * BLOCK + 2048;
        let rebuilt = photo.rebuild_from(held, &[]).expect("its end");
        assert_eq!(rebuilt.first_piece_len, header_len as u64);
        photo.assert_rebuilt(&rebuilt);
    }

    #[test]
    fn an_end_has_no_fill_in_its_data() {
        const FILL: u8 = 0xFF;
        let mut image = picture(Camera::COMPACT, 0x0A_0001);
        let gap = 10..30;
        let from = gap.end * BLOCK + 1024;
        let stuffed_byte = image[from..]
            .windows(2)
            .position(|pair| pair == [0xFF, 0x00]);
        let filled = from + stuffed_byte.expect("a stuffed byte");
        image.insert(filled, FILL);
        assert_is_whole_jpeg(&image);

        let photo = PhotographWithGaps::new(image, gap, &noise(3, 128 * 1024));
        let rebuilt = photo.rebuild().expect("the end of the photograph");
        let begins = rebuilt.parts[0].range.start.get();
        assert!(begins > (photo.start + filled) as u64, "{rebuilt:?}");
        photo.assert_rebuilt(&rebuilt);
    }

    #[test]
    fn an_end_says_how_the_thumbnail_lies_when_the_beginning_does_not() {
        let image = Camera::COMPACT.picture((1152, 648), TAKEN, 0x0A_0011);
        let first_block_of_data = header_len(&image).div_ceil(BLOCK);
        PhotographWithGaps::new(image, first_block_of_data..24, &noise(2, 128 * 1024))
            .assert_comes_back();
    }

    #[test]
    fn the_end_of_another_scene_is_refused() {
        for (camera, seed, gap) in [
            (Camera::COMPACT, 0x0A_0001, 10..30),
            (Camera::COMPACT, 0x0A_0002, 10..20),
            (Camera::PHONE, 0x0A_0002, 10..30),
            (Camera::MARKED, 0x0A_0003, 10..30),
        ] {
            for other in [0x0E_0001, 0x0E_0002, 0x0E_0003] {
                println!("{} {seed:x} and {other:x}", camera.model);
                let (image, other) = (picture(camera, seed), picture(camera, other));
                let own = &image[..gap.start * BLOCK];
                let two_in_one = [own, &other[own.len()..]].concat();
                PhotographWithGaps::new(two_in_one, gap.clone(), &noise(1, 1 << 17))
                    .assert_has_no_other_part();
            }
        }
    }

    #[test]
    fn an_end_lies_as_far_behind_as_its_units_take() {
        let gap = 12..32;
        for (camera, seed) in [
            (Camera::COMPACT, 0x0A_0001),
            (Camera::PHONE, 0x0A_0003),
            (Camera::MARKED, 0x0A_0002),
        ] {
            let image = picture(camera, seed);
            let [own, end] = [&image[..gap.start * BLOCK], &image[gap.end * BLOCK..]];
            for (blocks, is_its_end) in [(8, false), (16, true), (23, true), (40, false)] {
                println!("{} {seed:x}: {blocks}", camera.model);
                let written = noise(1, blocks * BLOCK);
                let moved = [own, &written, end].concat();
                let photo = PhotographWithGaps::new(moved, gap.start..gap.start + blocks, &written);
                assert_eq!(photo.rebuild().is_some(), is_its_end);
            }
        }
    }

    #[test]
    fn a_bar_is_no_picture() {
        let picture = |seed| Camera::COMPACT.letterboxed_picture((1024, 768), TAKEN, seed, 85);
        let image = picture(0x0B0A_0001);
        PhotographWithGaps::new(image.clone(), 12..24, &noise(1, 1 << 17)).assert_comes_back();

        let up_to_the_bar = 12..image.len() / BLOCK;
        PhotographWithGaps::new(image.clone(), up_to_the_bar, &noise(1, 1 << 18))
            .assert_has_no_other_part();
        for other in [0x0B0A_0002, 0x0B0A_0003, 0x0B0A_0004] {
            println!("{other:x}");
            let two_in_one = [&image[..12 * BLOCK], &picture(other)[12 * BLOCK..]].concat();
            PhotographWithGaps::new(two_in_one, 12..24, &noise(1, 1 << 17))
                .assert_has_no_other_part();
        }
    }

    #[test]
    fn the_end_of_another_shot_of_the_scene_is_refused() {
        let camera = Camera::COMPACT;
        for seed in [0x0A_0001, 0x0A_0002, 0x0A_0003] {
            println!("{seed:x}");
            let image = picture(camera, seed);
            let other = camera.picture_moved((1024, 768), TAKEN, seed, (3, 2));
            let held = 20 * BLOCK;
            let end_of_other_right_behind = [&image[..held], &other[held..]].concat();
            PhotographWithGaps::new(end_of_other_right_behind, 20..20, &[])
                .assert_has_no_other_part();

            let blocks = image.len().div_ceil(BLOCK);
            let mut all_of_other_behind = image[..held].to_vec();
            all_of_other_behind.resize(blocks * BLOCK, 0);
            all_of_other_behind.extend(&other);
            let written = noise(1, blocks * BLOCK);
            PhotographWithGaps::new(all_of_other_behind, 20..blocks, &written)
                .assert_has_no_other_part();
        }
    }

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
            let gap = 10..image.len() / BLOCK - 14;
            let mut written = noise(3, gap.len() * BLOCK);
            let of_other = (gap.end - 8) * BLOCK..gap.end * BLOCK;
            let at = written.len() - of_other.len();
            written[at..].copy_from_slice(&other[of_other]);
            PhotographWithGaps::new(image, gap, &written).assert_comes_back();
        }
    }

    #[test]
    fn an_end_begins_where_its_data_does_and_not_where_the_thumbnail_shows_it() {
        for (seed, gap) in [(0x0A_0113, 12..24), (0x0A_011F, 8..12)] {
            println!("{seed:x}");
            PhotographWithGaps::new(picture(Camera::COMPACT, seed), gap, &noise(3, 1 << 17))
                .assert_comes_back();
        }
    }

    #[test]
    fn a_photograph_goes_on_behind_a_bad_sector() {
        const SECTOR: usize = 512;
        for (camera, seed) in [
            (Camera::COMPACT, 0x0A_0002),
            (Camera::PHONE, 0x0A_0002),
            (Camera::PHONE, 0x0A_0003),
        ] {
            println!("{} {seed:x}", camera.model);
            let mut photo = PhotographWithGaps::new(picture(camera, seed), 30..30, &[]);
            let bad_sector = 30 * BLOCK..30 * BLOCK + SECTOR;
            photo.disk[photo.start + bad_sector.start..][..SECTOR].fill(0);
            photo.gaps = vec![bad_sector];
            photo.assert_comes_back();
        }
    }

    #[test]
    fn an_end_that_somebody_has_is_not_taken() {
        let image = picture(Camera::COMPACT, 0x0A_0001);
        let last_block = image.len() / BLOCK * BLOCK;
        let photo = PhotographWithGaps::new(image, 10..30, &noise(1, 1 << 17));
        let claimed = range(photo.start + last_block, photo.image.len() - last_block);
        let rebuilt = photo.rebuild_from(photo.gaps[0].start, &[claimed]);
        let in_front_of_it = 30 * BLOCK..last_block;
        let rebuilt = rebuilt.expect("a part of the photograph");
        photo.assert_rebuilt_from(slice::from_ref(&in_front_of_it), &rebuilt);
    }

    #[test]
    fn what_lies_between_two_holes_has_its_place() {
        for (camera, seed, gaps) in [
            (Camera::COMPACT, 0x0A_0001, &[10..20, 30..38][..]),
            (Camera::COMPACT, 0x0A_0002, &[8..10, 20..24, 36..40]),
            (Camera::PHONE, 0x0A_0002, &[10..18, 26..32]),
            (Camera::PHONE, 0x0A_0003, &[8..9, 16..17, 24..28]),
            (Camera::TURNED, 0x0A_0001, &[10..20, 30..38]),
            (Camera::MARKED, 0x0A_0003, &[10..20, 30..38]),
        ] {
            println!("{} {seed:x}, {gaps:?}", camera.model);
            PhotographWithGaps::with_gaps(picture(camera, seed), gaps, &noise(1, 1 << 17))
                .assert_comes_back();
        }
    }

    #[test]
    fn a_part_ends_where_a_cluster_of_another_volume_does() {
        for (camera, seed, behind) in [
            (Camera::COMPACT, 0x0A_0001, 512),
            (Camera::COMPACT, 0x0A_0002, 1024),
            (Camera::PHONE, 0x0A_0002, 512),
            (Camera::PHONE, 0x0A_0003, 1024),
        ] {
            println!("{} {seed:x}, {behind} bytes behind", camera.model);
            let mut without_markers = noise(seed, 1 << 17);
            for byte in &mut without_markers {
                *byte &= 0x7F;
            }
            let image = picture(camera, seed);
            let gaps = [8..12, 24..28];
            PhotographWithGaps::behind_a_block(behind, image, &gaps, &without_markers)
                .assert_comes_back();
        }
    }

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
            let gaps = [6..8, 14..22, 30..36];
            PhotographWithGaps::with_gaps(image, &gaps, &noise(1, 1 << 17)).assert_comes_back();
        }
    }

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
            let gaps = [10..20, 30..image.len().div_ceil(BLOCK)];
            PhotographWithGaps::with_gaps(image, &gaps, &noise(1, 1 << 19)).assert_comes_back();
        }
    }

    #[test]
    fn parts_need_no_end_and_no_beginning() {
        for (camera, width, seed) in [
            (Camera::COMPACT, 1024, 0x0A_0001),
            (Camera::PHONE, 1024, 0x0A_0003),
            (Camera::MARKED, 1024, 0x0A_0002),
            (Camera::PHONE, 1152, 0x0A_0003),
        ] {
            let image = camera.picture((width, 768), TAKEN, seed);
            let first_block_of_data = header_len(&image).div_ceil(BLOCK);
            let end = image.len().div_ceil(BLOCK);
            for first_gap in [10..18, first_block_of_data..18] {
                println!("{} {seed:x}, {width} wide, {first_gap:?}", camera.model);
                let gaps = [first_gap, 30..32, 40..end];
                PhotographWithGaps::with_gaps(image.clone(), &gaps, &noise(1, 1 << 19))
                    .assert_comes_back();
            }
        }
    }

    #[test]
    fn a_piece_that_is_not_the_photographs_has_no_place() {
        for (camera, seed) in [
            (Camera::COMPACT, 0x0A_0001),
            (Camera::COMPACT, 0x0A_0006),
            (Camera::PHONE, 0x0A_0002),
            (Camera::MARKED, 0x0A_0004),
        ] {
            let image = picture(camera, seed);
            let gap = 10..image.len() / BLOCK - 12;
            let other_shot = || camera.picture_moved((1024, 768), TAKEN, seed, (3, 2));
            for (what, other, at) in [
                ("another scene", picture(camera, 0x0E_0001), 18),
                ("one more", picture(camera, 0x0E_0002), 18),
                ("the scene once more", other_shot(), gap.start),
                ("the scene a little early", other_shot(), 13),
            ] {
                println!("{} {seed:x} and {what}", camera.model);
                let mut written = noise(1, gap.len() * BLOCK);
                written[(at - gap.start) * BLOCK..][..12 * BLOCK]
                    .copy_from_slice(&other[18 * BLOCK..30 * BLOCK]);
                PhotographWithGaps::new(image.clone(), gap.clone(), &written).assert_comes_back();
            }
        }
    }

    #[test]
    fn a_part_ends_where_another_plain_picture_begins() {
        let (early, late) = ([4..7, 14..24], [14..17, 24..34]);
        for (camera, seed, gaps, other, from) in [
            (Camera::COMPACT, 0x0A_0001, &late, 0x0E_0003, 4),
            (Camera::COMPACT, 0x0A_0002, &early, 0x0E_0003, 4),
            (Camera::PHONE, 0x0A_0001, &early, 0x0E_0002, 4),
            (Camera::PHONE, 0x0A_0005, &late, 0x0E_0004, 4),
            (Camera::TURNED, 0x0A_0001, &early, 0x0E_0004, 4),
            (Camera::TURNED, 0x0A_0013, &early, 0x0E_0002, 20),
        ] {
            println!("{} {seed:x}, {gaps:?} with {other:x}", camera.model);
            let mut written = noise(1, 3 * BLOCK);
            written.extend(&picture(camera, other)[from * BLOCK..(from + 10) * BLOCK]);
            PhotographWithGaps::with_gaps(picture(camera, seed), gaps, &written)
                .assert_comes_back();
        }
    }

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
            let finer = picture(camera.with_quality(quality), other);
            let mut written = noise(1, 12 * BLOCK);
            written.extend(&finer[10 * BLOCK..]);
            let image_blocks = image.len().div_ceil(BLOCK);
            let (least, most) = (image_blocks - 20, image_blocks + 30);
            let blocks = written.len().div_ceil(BLOCK).clamp(least, most);
            written.resize(blocks * BLOCK, 0);
            let gaps = [10..20, 30..20 + blocks];
            PhotographWithGaps::with_gaps(image, &gaps, &written).assert_comes_back();
        }
    }

    #[test]
    fn less_than_two_rows_have_no_place() {
        for (camera, seed) in [
            (Camera::PHONE, 0x0A_0004),
            (Camera::PHONE, 0x0A_0007),
            (Camera::TURNED, 0x0A_0003),
        ] {
            println!("{} {seed:x}", camera.model);
            let image = picture(camera, seed);
            let gaps = [10..19, 21..30];
            let photo = PhotographWithGaps::with_gaps(image, &gaps, &noise(1, 1 << 17));
            let rebuilt = photo.rebuild().expect("the end of the photograph");
            photo.assert_rebuilt_from(&photo.left_behind_gaps()[1..], &rebuilt);
        }
    }

    #[test]
    fn less_than_a_row_gone_is_counted_by_the_lines_that_touch() {
        for (camera, seed) in [
            (Camera::COMPACT, 0x0A_0002),
            (Camera::PHONE, 0x0A_0005),
            (Camera::TURNED, 0x0A_0002),
            (Camera::MARKED, 0x0A_000A),
        ] {
            println!("{} {seed:x}", camera.model);
            let image = without_exif(&camera.picture((6144, 512), TAKEN, seed));
            let last = image.len() / BLOCK - 20;
            let gaps = [54..55, 78..79, 114..115, last..last + 1];
            PhotographWithGaps::with_gaps(image, &gaps, &noise(1, 1 << 17)).assert_comes_back();
        }
    }

    #[test]
    fn what_does_not_go_on_from_the_lines_above_it_is_no_part() {
        for (camera, seed) in [
            (Camera::COMPACT, 0x0A_0001),
            (Camera::PHONE, 0x0A_0002),
            (Camera::TURNED, 0x0A_0003),
            (Camera::MARKED, 0x0A_0004),
        ] {
            let wide = |seed| without_exif(&camera.picture((6144, 512), TAKEN, seed));
            let image = wide(seed);
            for other in [0x0E_0001, 0x0E_0002, 0x0E_0003] {
                println!("{} {seed:x} and {other:x}", camera.model);
                let mut written = noise(1, BLOCK);
                written.extend(&wide(other)[41 * BLOCK..]);
                let up_to_the_end = image.len().div_ceil(BLOCK) * BLOCK - 40 * BLOCK;
                written.resize(up_to_the_end.max(written.len()), 0);
                let gap = 40..40 + written.len() / BLOCK;
                written.truncate(gap.len() * BLOCK);
                PhotographWithGaps::new(image.clone(), gap, &written).assert_has_no_other_part();
            }
        }
    }

    #[test]
    fn a_short_part_has_its_place_with_the_one_that_it_touches() {
        for (camera, seed) in [(Camera::PHONE, 0x0A_0001), (Camera::TURNED, 0x0A_0003)] {
            let picture = camera.picture((4096, 3072), TAKEN, seed);
            let in_bars = camera.letterboxed_picture((4096, 3072), TAKEN, seed, 128);
            let ends_in_a_bar = with_thumbnail_of(&picture, &in_bars);
            let all = picture.len() / BLOCK;
            for (short_part, image, gaps) in [
                ("in front", &picture, [100..200, 214..215]),
                (
                    "in front of the end",
                    &picture,
                    [100..all - 100, all - 86..all - 85],
                ),
                (
                    "the end, which is a bar in the thumbnail",
                    &ends_in_a_bar,
                    [100..200, all - 13..all - 12],
                ),
            ] {
                println!("{} {seed:x}, {short_part}", camera.model);
                PhotographWithGaps::with_gaps(image.clone(), &gaps, &noise(1, all * BLOCK))
                    .assert_comes_back();
            }
        }
    }

    #[test]
    fn a_thumbnail_that_the_beginning_speaks_against_places_nothing() {
        for seed in [0x0A_000C, 0x0A_0017] {
            let picture = |moved| Camera::COMPACT.picture_moved((1152, 768), TAKEN, seed, moved);
            let own = picture((0, 0));
            let with_shifted_thumbnail = with_thumbnail_of(&own, &picture((96, 0)));
            let gaps = [12..20, 32..with_shifted_thumbnail.len().div_ceil(BLOCK)];
            for (image, has_parts) in [(own, true), (with_shifted_thumbnail, false)] {
                println!("{seed:x}, {has_parts}");
                let photo = PhotographWithGaps::with_gaps(image, &gaps, &noise(1, 1 << 19));
                assert_eq!(photo.rebuild().is_some(), has_parts);
            }
        }
    }

    #[test]
    fn a_part_that_cannot_be_the_photographs_makes_no_file() {
        type Change = (&'static str, fn(&mut ResumePoint));
        let impossible: [Change; 6] = [
            ("no such extent", |point| point.extent = 2),
            ("no extent of all", |point| point.extent = u32::MAX),
            ("a unit of the beginning", |point| point.mcu_index = 0),
            ("a unit behind the last one", |point| point.mcu_index = 6144),
            ("a unit far behind that", |point| point.mcu_index = u32::MAX),
            ("more than a byte skipped", |point| point.skipped_bits = 9),
        ];
        let impossible_with_markers: [Change; 2] = [
            ("no marker there", |point| point.mcu_index += 1),
            ("a part of one", |point| point.skipped_bits = 1),
        ];
        for (camera, impossible) in [
            (Camera::COMPACT, impossible.to_vec()),
            (
                Camera::MARKED,
                [&impossible[..], &impossible_with_markers].concat(),
            ),
        ] {
            let image = picture(camera, 0x0A_0003);
            let photo = PhotographWithGaps::new(image, 10..30, &noise(1, 1 << 17));
            let rebuilt = photo.rebuild().expect("the end of the photograph");
            let (data, extents) = photo.data_and_extents(&rebuilt);
            let compose = |resume_points: &[ResumePoint]| {
                compose(None, &data, &extents, resume_points, &mut Scratch::new())
            };
            let found = rebuilt.parts[0].resume_point;
            assert!(compose(&[found]).is_some(), "as it was found");
            assert!(compose(&[]).is_some(), "as one piece that breaks off");
            assert_eq!(compose(&[found; 2]), None, "the same twice");
            for (what, change) in impossible {
                let mut point = found;
                change(&mut point);
                assert_eq!(compose(&[point]), None, "{}: {what}", camera.model);
            }
        }
    }
}

mod graft {
    use std::cell::Cell;
    use std::io::Cursor;
    use std::ops::Range;

    use argos_engine::carve::compose::{Composed, compose};
    use argos_engine::carve::graft::{self, Graft, HeaderDonor, OrphanData};
    use argos_engine::carve::{BLOCK_BYTES as BLOCK, ClusterGrid, ClusterGrids, Scratch};
    use argos_engine::finding::{ByteOffset, PixelImage, Spans};
    use argos_engine::fixture::NO_BAD_SECTORS;
    use argos_engine::fixture::images::{Camera, TAKEN, jpeg_header, photo_jpeg};

    use super::{Medium, assert_is_whole_jpeg, never, noisy_disk, picture, pixels};

    const SECTOR: usize = 512;

    const CAMERAS_WITH_TYPICAL_TABLES: [Camera; 4] = [
        Camera::COMPACT,
        Camera::MARKED,
        Camera::TURNED,
        Camera::PHONE,
    ];

    fn disk_with(parts_at_blocks: &[(usize, &[u8])]) -> Vec<u8> {
        parts_at_blocks
            .iter()
            .fold(noisy_disk(256, 1), |disk, (block, bytes)| {
                disk.with(block * BLOCK, bytes)
            })
            .into_bytes()
    }

    fn blocks(image: &[u8], first: usize, end: usize) -> &[u8] {
        &image[first * BLOCK..image.len().min(end * BLOCK)]
    }

    fn bytes_at_block(block: usize, bytes: &[u8]) -> Range<usize> {
        block * BLOCK..block * BLOCK + bytes.len()
    }

    fn donor(photograph: &[u8]) -> HeaderDonor {
        HeaderDonor::from_reference(photograph).expect("a header that reads others")
    }

    fn typical_donors_for(camera: Camera) -> Vec<HeaderDonor> {
        let scratch = &mut Scratch::new();
        let mut coding =
            |donor: &HeaderDonor| donor.header(scratch).expect("a header").coding_key();
        let own = coding(&donor(&camera.picture((64, 48), TAKEN, 1)));
        let mut typical = HeaderDonor::typical();
        typical.retain(|donor| coding(donor) == own);
        typical
    }

    fn grafts_of(disk: &[u8], donors: &[HeaderDonor]) -> Vec<Graft> {
        grafts_until(disk, donors, &never)
    }

    fn grafts_until(
        disk: &[u8],
        donors: &[HeaderDonor],
        must_stop: &dyn Fn() -> bool,
    ) -> Vec<Graft> {
        let mut medium = Medium::new(disk);
        let header = donors[0].header(&mut medium.scratch).expect("a header");
        let runs = medium.decodable_runs(&header);
        let grids = ClusterGrids::from(ClusterGrid::of_blocks(0));
        let Medium { src, scratch, .. } = &mut medium;
        let mut grafts = Vec::new();
        for run in runs.orphans(&Spans::default()) {
            let orphan = OrphanData { run, grids: &grids };
            let (pieces, _) = graft::find_pieces(src, orphan, donors, scratch, must_stop);
            grafts.extend(pieces);
        }
        grafts.sort_by_key(|graft| graft.range.start);
        grafts
    }

    fn only_graft(disk: &[u8], donors: &[HeaderDonor]) -> Graft {
        let [graft] = <[Graft; 1]>::try_from(grafts_of(disk, donors)).expect("one piece");
        graft
    }

    fn file_of(disk: &[u8], graft: &Graft) -> Composed {
        let inside = |at: ByteOffset| usize::try_from(at.get()).expect("inside the disk");
        let data = &disk[inside(graft.range.start)..inside(graft.range.end_saturating())];
        let made = compose(
            Some(&graft.donated_header.bytes),
            data,
            &[graft.range],
            &[graft.resume_point],
            &mut Scratch::new(),
        )
        .expect("the piece of a photograph");
        assert_is_whole_jpeg(&made.bytes);
        made
    }

    #[derive(Debug)]
    struct Likeness {
        rows_above: u32,
        contrast: f64,
        brighter_by: f64,
        error: f64,
    }

    impl Likeness {
        fn of(levels: &[(f64, f64)], rows_above: u32) -> Self {
            let was = mean(levels.iter().map(|(was, _)| *was));
            let is = mean(levels.iter().map(|(_, is)| *is));
            let covariance = mean(levels.iter().map(|pair| (pair.0 - was) * (pair.1 - is)));
            let variance = mean(levels.iter().map(|pair| (pair.0 - was).powi(2)));
            let contrast = covariance / variance;
            let error = |pair: &(f64, f64)| (is + contrast * (pair.0 - was) - pair.1).abs();
            Self {
                rows_above,
                contrast,
                brighter_by: is - was,
                error: mean(levels.iter().map(error)),
            }
        }

        fn assert_reaches_from_black_to_white(&self) {
            assert!((0.95..2.7).contains(&self.contrast), "{self:?}");
        }
    }

    fn compare(photograph: &[u8], disk: &[u8], graft: &Graft) -> Likeness {
        const SAMPLED_EVERY: usize = 4;

        let (own, made) = (pixels(photograph), pixels(&file_of(disk, graft).bytes));
        assert_eq!((made.width(), made.height()), graft.dimensions);
        assert_eq!(made.width(), own.width());
        let (mcu_width, mcu_height) = jpeg_header(photograph).0.mcu_size();
        let empty_rows = graft.resume_point.mcu_index / made.width().div_ceil(mcu_width);
        assert!(empty_rows < 2, "{empty_rows} rows of units without data");

        let full_rows = (empty_rows + 1) * mcu_height..made.height() - mcu_height;
        let sampled = full_rows.step_by(SAMPLED_EVERY).flat_map(|row| {
            (0..made.width())
                .step_by(SAMPLED_EVERY)
                .map(move |column| (row, column))
        });
        let is_neither_black_nor_white = |level: f64| (2.0..=253.0).contains(&level);
        let compare_below = |rows_above: u32| {
            let levels: Vec<(f64, f64)> = sampled
                .clone()
                .map(|(row, column)| {
                    let was = brightness(&own, row + rows_above, column);
                    (was, brightness(&made, row, column))
                })
                .filter(|(was, is)| {
                    is_neither_black_nor_white(*was) && is_neither_black_nor_white(*is)
                })
                .collect();
            Likeness::of(&levels, rows_above)
        };
        (0..=own.height() - made.height())
            .step_by(mcu_height as usize)
            .map(compare_below)
            .min_by(|one, other| one.error.total_cmp(&other.error))
            .expect("a place in the photograph")
    }

    fn brightness(picture: &PixelImage, row: u32, column: u32) -> f64 {
        let at = (row as usize * picture.width() as usize + column as usize)
            * PixelImage::BYTES_PER_PIXEL;
        picture.rgba()[at..]
            .iter()
            .zip([0.299, 0.587, 0.114])
            .map(|(level, share)| f64::from(*level) * share)
            .sum()
    }

    fn mean(values: impl Iterator<Item = f64>) -> f64 {
        let (sum, count) =
            values.fold((0.0, 0.0), |(sum, count), value| (sum + value, count + 1.0));
        sum / count
    }

    fn redder_and_bluer_than_grey(picture: &PixelImage, graft: &Graft) -> [f64; 2] {
        let first_full_row = graft.resume_point.mcu_index / 64 * 16 + 16;
        let sampled = (first_full_row..picture.height())
            .step_by(4)
            .flat_map(|row| (0..picture.width()).step_by(4).map(move |x| (row, x)));
        [0, 2].map(|channel| {
            mean(sampled.clone().map(|(row, column)| {
                let at = (row * picture.width() + column) as usize * PixelImage::BYTES_PER_PIXEL;
                f64::from(picture.rgba()[at + channel]) - brightness(picture, row, column)
            }))
        })
    }

    fn assert_shows(
        graft: &Graft,
        photograph: &[u8],
        disk: &[u8],
        planted: Range<usize>,
    ) -> Likeness {
        const LOST_AT_AN_END: u64 = 3 * BLOCK as u64;

        let (first, end) = (planted.start as u64, planted.end as u64);
        let begins = graft.range.start.get();
        assert!(
            (first..first + LOST_AT_AN_END).contains(&begins),
            "{begins} of {planted:?}"
        );
        let ends = graft.range.end_saturating().get();
        assert!(
            (end - LOST_AT_AN_END..=end).contains(&ends),
            "{ends} of {planted:?}"
        );
        assert!(!graft.has_own_header);
        let shown = compare(photograph, disk, graft);
        assert!(shown.error < 6.0 * shown.contrast, "{shown:?}");
        shown
    }

    #[test]
    fn a_piece_is_shown_as_it_was_with_the_header_of_another_photograph() {
        for camera in CAMERAS_WITH_TYPICAL_TABLES {
            let image = picture(camera, 0x0C_0002);
            let total = image.len() / BLOCK;
            let second_half_with_the_end = (total / 2, total + 1);
            let middle = (total / 3, total * 3 / 4);
            for (first, end) in [second_half_with_the_end, middle] {
                println!("{}, blocks {first} to {end} of {total}", camera.model);
                let left = blocks(&image, first, end);
                let planted = bytes_at_block(40, left);
                let disk = disk_with(&[(40, left)]);
                let graft = only_graft(&disk, &[donor(&picture(camera, 0x0D_0001))]);
                let shown = assert_shows(&graft, &image, &disk, planted.clone());
                assert_eq!(graft.range.end_saturating().get(), planted.end as u64);
                assert!((0.99..1.01).contains(&shown.contrast), "{shown:?}");
                assert!(shown.error < 1.0, "{shown:?}");
                let rows_above_the_end = 768 - graft.dimensions.1;
                assert!(
                    end < total || shown.rows_above == rows_above_the_end,
                    "{shown:?}"
                );

                let has_restart_markers = camera.model == Camera::MARKED.model;
                if has_restart_markers {
                    assert!(shown.brighter_by == 0.0, "{shown:?}");
                } else {
                    let made = pixels(&file_of(&disk, &graft).bytes);
                    let tint = redder_and_bluer_than_grey(&made, &graft);
                    assert!(tint.iter().all(|off| off.abs() < 2.0), "{tint:?}");
                }
            }
        }
    }

    #[test]
    fn a_piece_is_shown_when_no_photograph_lends_its_header() {
        for camera in CAMERAS_WITH_TYPICAL_TABLES {
            println!("{}", camera.model);
            let typical = typical_donors_for(camera);
            assert_eq!(typical.len(), 1);
            let image = picture(camera, 0x0C_0002);
            let left = blocks(&image, 24, image.len());
            let disk = disk_with(&[(40, left)]);

            let graft = only_graft(&disk, &typical);

            assert_eq!(graft.donated_header.donor, None);
            assert_shows(&graft, &image, &disk, bytes_at_block(40, left))
                .assert_reaches_from_black_to_white();
        }
    }

    #[test]
    fn a_picture_is_neither_pale_nor_burnt_with_the_steps_of_another_camera() {
        for camera in CAMERAS_WITH_TYPICAL_TABLES {
            let image = picture(camera, 0x0C_0002);
            let left = blocks(&image, 24, image.len());
            let disk = disk_with(&[(40, left)]);
            for (times, of) in [(1, 3), (3, 1)] {
                println!("{}, steps times {times}/{of}", camera.model);
                let other = with_quantizers(&picture(camera, 0x0D_0001), |step| {
                    (step * times / of).max(1)
                });
                let graft = only_graft(&disk, &[donor(&other)]);
                assert_shows(&graft, &image, &disk, bytes_at_block(40, left))
                    .assert_reaches_from_black_to_white();
            }
        }
    }

    #[test]
    fn the_header_is_that_of_the_camera_that_took_it() {
        let image = picture(Camera::COMPACT, 0x0C_0002);
        let disk = disk_with(&[(40, blocks(&image, 24, image.len()))]);
        let own = picture(Camera::COMPACT, 0x0D_0001);
        let of_another_width = Camera::COMPACT.picture((1280, 960), TAKEN, 0x0D_0002);
        let with_uneven_rows = with_quantizers(&own, |_| 3);
        let with_too_much_contrast = with_quantizers(&own, |step| step * 3);
        let nearest_as_wide = 120;
        let donors = [
            (220, &own),
            (nearest_as_wide, &own),
            (60, &of_another_width),
            (45, &with_too_much_contrast),
            (41, &with_uneven_rows),
        ];
        let donors = donors.map(|(block, photograph)| {
            let start = block * BLOCK;
            let medium = [vec![0; start], photograph.clone()].concat();
            let at = ByteOffset::new(start as u64);
            let end = medium.len() as u64;
            HeaderDonor::read(&mut Cursor::new(medium), at, end, &mut Scratch::new())
                .expect(NO_BAD_SECTORS)
                .expect("a header that reads others")
        });

        let graft = only_graft(&disk, &donors);

        let expected = ByteOffset::new((nearest_as_wide * BLOCK) as u64);
        assert_eq!(graft.donated_header.donor, Some(expected));
    }

    fn with_quantizers(image: &[u8], change: impl Fn(u8) -> u8) -> Vec<u8> {
        let mut image = image.to_vec();
        let mut at = 2;
        while image[at + 1] != 0xDA {
            let segment = usize::from(u16::from_be_bytes([image[at + 2], image[at + 3]]));
            if image[at + 1] == 0xDB {
                let (tables, _) = image[at + 4..at + 2 + segment].as_chunks_mut::<65>();
                for [_, quantizers @ ..] in tables {
                    *quantizers = quantizers.map(&change);
                }
            }
            at += 2 + segment;
        }
        image
    }

    #[test]
    fn photographs_that_lie_behind_each_other_are_shown_one_by_one() {
        let three = [
            (0x0C_0002, 12..30),
            (0x0C_0003, 20..40),
            (0x0C_0004, 23..43),
        ];
        for (camera, photographs) in [
            (Camera::COMPACT, &three[..]),
            (Camera::MARKED, &three),
            (Camera::MARKED, &three[1..]),
        ] {
            println!("{} of {}", photographs.len(), camera.model);
            let images: Vec<Vec<u8>> = photographs
                .iter()
                .map(|(seed, _)| picture(camera, *seed))
                .collect();
            let mut planted = Vec::new();
            let mut at = 40;
            for (image, (_, left)) in images.iter().zip(photographs) {
                let part = blocks(image, left.start, left.end);
                planted.push((at, part));
                at += part.len().div_ceil(BLOCK);
            }
            let disk = disk_with(&planted);

            let grafts = grafts_of(&disk, &[donor(&picture(camera, 0x0D_0001))]);

            assert_eq!(grafts.len(), planted.len(), "{grafts:?}");
            for ((graft, image), (at, part)) in grafts.iter().zip(&images).zip(planted) {
                assert_shows(graft, image, &disk, bytes_at_block(at, part));
            }
        }
    }

    #[test]
    fn photographs_of_other_widths_are_shown_each_with_its_own() {
        let images = [
            ((1024, 768), 0x0C_0002),
            ((1280, 960), 0x0C_0005),
            ((1024, 768), 0x0C_0003),
        ]
        .map(|(size, seed)| Camera::COMPACT.picture(size, TAKEN, seed));
        let planted = [
            (40, blocks(&images[0], 12, 45)),
            (73, blocks(&images[1], 30, 50)),
            (93, blocks(&images[2], 40, 100)),
        ];
        let disk = disk_with(&planted);

        let grafts = grafts_of(&disk, &[donor(&images[0])]);

        assert_eq!(grafts.len(), 3, "{grafts:?}");
        for ((graft, image), (at, part)) in grafts.iter().zip(&images).zip(planted) {
            assert_shows(graft, image, &disk, bytes_at_block(at, part));
        }
    }

    #[test]
    fn a_piece_is_shown_that_ends_in_a_plain_bar() {
        let image = Camera::COMPACT.letterboxed_picture((1024, 768), TAKEN, 0x0C_0002, 160);
        let left = blocks(&image, 14, image.len());
        let disk = disk_with(&[(40, left)]);
        let graft = only_graft(&disk, &[donor(&picture(Camera::COMPACT, 0x0D_0001))]);
        assert_shows(&graft, &image, &disk, bytes_at_block(40, left));
    }

    #[test]
    fn a_piece_that_begins_with_a_row_is_shown() {
        for (seed, first) in [(0x0C_0003, 21), (0x0C_0004, 22), (0x0C_0004, 38)] {
            println!("{seed:x} from block {first} on");
            let image = picture(Camera::COMPACT, seed);
            let left = blocks(&image, first, first + 12);
            let disk = disk_with(&[(40, left)]);
            let graft = only_graft(&disk, &[donor(&image)]);
            assert_eq!(graft.resume_point.mcu_index, 1);
            assert_shows(&graft, &image, &disk, bytes_at_block(40, left));
        }
    }

    #[test]
    fn a_piece_goes_on_to_the_byte_at_which_its_data_breaks() {
        let marker = [0xFF, 0xD8, 0xFF, 0xE1];
        let fill_and_marker = [0xFF, 0xFF, 0xFF, 0xD8];
        let no_code = [[0xFF, 0x00].repeat(4), vec![0x55; 8]].concat();
        let image = picture(Camera::COMPACT, 0x0C_0001);
        let (header, _) = jpeg_header(&image);
        let begins_a_marker = |byte: u8| byte == 0xFF;
        let cuts: Vec<usize> = (20 * BLOCK..20 * BLOCK + 64)
            .filter(|cut| !begins_a_marker(image[cut - 1]))
            .collect();
        assert!(cuts.len() > 32, "{cuts:?}");
        for (what, written, most_read) in [
            ("a marker", &marker[..], 0),
            ("fill", &fill_and_marker, 0),
            ("no code", &no_code, 8),
        ] {
            for &cut in &cuts {
                let mut image = image.clone();
                image[cut..cut + written.len()].copy_from_slice(written);
                let runs = Medium::new(&image).decodable_runs(&header);
                let end = runs
                    .orphans(&Spans::default())
                    .into_iter()
                    .map(|run| run.range.end_saturating().get())
                    .min_by_key(|end| end.abs_diff(cut as u64))
                    .expect("a piece of the photograph");
                let breaks = cut as u64..=(cut + most_read) as u64;
                assert!(breaks.contains(&end), "{what} at {cut}: {end}");
            }
        }
    }

    #[test]
    fn a_piece_ends_where_nothing_was_written() {
        let image = picture(Camera::COMPACT, 0x0C_0002);
        let left = blocks(&image, 12, 60);
        let planted = bytes_at_block(40, left);
        let first = 17 * BLOCK + SECTOR;
        for len in [SECTOR, BLOCK, 5 * BLOCK, 16 * BLOCK] {
            println!("{len} bytes of zeroes");
            let mut disk = disk_with(&[(40, left)]);
            let blank = planted.start + first..planted.start + first + len;
            disk[blank.clone()].fill(0);

            let grafts = grafts_of(&disk, &[donor(&image)]);

            assert_eq!(grafts.len(), 2, "{grafts:?}");
            assert_shows(&grafts[0], &image, &disk, planted.start..blank.start);
            assert_shows(&grafts[1], &image, &disk, blank.end..planted.end);
        }
    }

    #[test]
    fn a_piece_is_shown_that_lies_in_front_of_what_shows_nothing() {
        let image = picture(Camera::COMPACT, 0x0C_0002);
        let left = blocks(&image, 20, 45);
        let small = Camera::COMPACT.picture((320, 240), TAKEN, 0x0E_0001);
        let small = blocks(&small, 3, small.len());
        for (what, behind) in [("a small picture", small), ("nothing", &[0; 4 * BLOCK])] {
            println!("{what} behind it");
            let disk = disk_with(&[(40, left), (65, behind)]);
            let graft = only_graft(&disk, &[donor(&image)]);
            assert_shows(&graft, &image, &disk, bytes_at_block(40, left));
        }
    }

    #[test]
    fn a_piece_that_does_not_say_how_wide_it_is_is_not_shown() {
        let donors = [donor(&photo_jpeg(1024, 768, 0x0D_0001))];
        let mut shown = 0;
        for seed in 0..12 {
            let image = photo_jpeg(1024, 768, 0x0E_0100 + seed);
            let disk = disk_with(&[(40, blocks(&image, 10, image.len()))]);
            let widths = widths_of(&grafts_of(&disk, &donors));
            assert!(widths.iter().all(|width| *width == 1024), "{widths:?}");
            shown += widths.len();
        }
        assert!(shown < 12, "each of them says it");
    }

    fn widths_of(grafts: &[Graft]) -> Vec<u32> {
        grafts.iter().map(|graft| graft.dimensions.0).collect()
    }

    #[test]
    fn a_picture_has_no_more_columns_than_that_of_its_camera() {
        let [image, other] =
            [0x0C_0002, 0x0D_0001].map(|seed| Camera::COMPACT.picture((1020, 765), TAKEN, seed));
        let disk = disk_with(&[(40, blocks(&image, 24, image.len()))]);
        assert_eq!(widths_of(&grafts_of(&disk, &[donor(&other)])), [1020]);
    }

    #[test]
    fn a_piece_of_a_small_picture_is_not_shown() {
        let small = Camera::COMPACT.picture((560, 420), TAKEN, 0x0C_0002);
        let disk = disk_with(&[(40, blocks(&small, 3, small.len()))]);
        assert_eq!(grafts_of(&disk, &[donor(&small)]), []);

        let large = picture(Camera::COMPACT, 0x0C_0002);
        let narrow_strip = blocks(&large, 24, 28);
        let disk = disk_with(&[(40, narrow_strip)]);
        assert_eq!(grafts_of(&disk, &[donor(&large)]), []);
    }

    #[test]
    fn a_photograph_that_lost_the_front_of_its_header_comes_back_as_it_was() {
        for camera in CAMERAS_WITH_TYPICAL_TABLES {
            let image = picture(camera, 0x0C_0002);
            let own = pixels(&image);
            for (has_end, end) in [(true, image.len()), (false, 40 * BLOCK)] {
                println!("{}, with its end: {has_end}", camera.model);
                let disk = disk_with(&[(40, &image[BLOCK..end])]);
                let graft = only_graft(&disk, &typical_donors_for(camera));
                assert!(graft.has_own_header);
                assert_eq!(graft.dimensions, (1024, 768));
                assert_eq!(graft.resume_point.mcu_index, 0);
                let donor = graft.donated_header.donor.expect("a place on the disk");
                let donor = usize::try_from(donor.get()).expect("inside the disk");
                assert!((40 * BLOCK..42 * BLOCK).contains(&donor), "{donor}");
                assert_eq!(graft.donated_header.bytes[2..6], disk[donor..donor + 4]);

                let made = file_of(&disk, &graft);
                let missing = made.missing_rows.first().map_or(768, |[first, _]| *first);
                assert!(missing == 768 || (!has_end && missing > 400), "{missing}");
                let shown = (missing - 8) as usize * 1024 * PixelImage::BYTES_PER_PIXEL;
                let new = pixels(&made.bytes);
                assert!(new.rgba()[..shown] == own.rgba()[..shown], "other pixels");
            }
        }
    }

    #[test]
    fn a_header_with_which_no_picture_opens_is_not_kept() {
        const LEVELS_WITH_A_CODE: [u8; 3] = [9, 10, 11];
        const NO_LEVEL: u8 = 0xC8;
        let mut image = picture(Camera::COMPACT, 0x0C_0002);
        let last_levels = image[..last_marker(&image, 0xDA)]
            .windows(3)
            .rposition(|levels| levels == LEVELS_WITH_A_CODE)
            .expect("the end of the second table");
        image[last_levels + 2] = NO_LEVEL;

        let disk = disk_with(&[(40, &image[BLOCK..])]);
        let graft = only_graft(&disk, &typical_donors_for(Camera::COMPACT));
        assert!(!graft.has_own_header);
        assert_eq!(graft.dimensions, (1024, 768));
        assert!(pixels(&file_of(&disk, &graft).bytes).height() > 700);
    }

    #[test]
    fn data_behind_its_own_whole_header_is_not_shown_with_another() {
        let image = picture(Camera::COMPACT, 0x0C_0002);
        let (tables, scan) = (last_marker(&image, 0xC4), last_marker(&image, 0xDA));
        let frame_of_a_film = [&image[..tables], &image[scan..]].concat();
        let typical = typical_donors_for(Camera::COMPACT);

        let disk = disk_with(&[(40, &frame_of_a_film)]);
        assert_eq!(grafts_of(&disk, &typical), []);
        let disk = disk_with(&[(40, &frame_of_a_film[3 * BLOCK..])]);
        assert_eq!(grafts_of(&disk, &typical).len(), 1);
    }

    #[test]
    fn a_piece_is_shown_whatever_header_lies_in_front_of_it() {
        let image = picture(Camera::COMPACT, 0x0C_0002);
        let wide = Camera::COMPACT.picture((1280, 960), TAKEN, 0x0C_0005);
        for (in_front, gap) in [(&image, 1), (&wide, 0)] {
            println!("{gap} blocks in front of it are gone");
            let data = last_marker(in_front, 0xDA) / BLOCK;
            let left = blocks(&image, data + 2, image.len());
            let at = 41 + data + gap;
            let disk = disk_with(&[(40, blocks(in_front, 0, data + 1)), (at, left)]);
            let graft = only_graft(&disk, &[donor(&image)]);
            assert_shows(&graft, &image, &disk, bytes_at_block(at, left));
        }
    }

    fn last_marker(image: &[u8], kind: u8) -> usize {
        image
            .windows(2)
            .rposition(|pair| pair == [0xFF, kind])
            .expect("such a marker")
    }

    #[test]
    fn a_search_shows_no_more_when_it_is_told_to_stop() {
        let images = [0x0C_0002, 0x0C_0005].map(|seed| picture(Camera::COMPACT, seed));
        let parts = [blocks(&images[0], 20, 45), blocks(&images[1], 20, 45)];
        let disk = disk_with(&[(40, parts[0]), (65, parts[1])]);
        for most in 0..=2 {
            let asked = Cell::new(0);
            let must_stop = || asked.replace(asked.get() + 1) >= most;
            let grafts = grafts_until(&disk, &[donor(&images[0])], &must_stop);
            assert_eq!(grafts.len(), most);
        }
    }

    #[test]
    fn a_header_that_reads_no_other_data_is_not_lent() {
        let image = picture(Camera::COMPACT, 0x0C_0002);
        assert!(HeaderDonor::from_reference(&image).is_some());
        let mut with_tables_for_each_scan = image.clone();
        with_tables_for_each_scan[last_marker(&image, 0xC0) + 1] = 0xC2;
        let others: [(&str, &[u8]); 6] = [
            ("progressive", &with_tables_for_each_scan),
            ("no image", b"not a jpeg at all"),
            ("nothing", &[]),
            ("no segment", &image[..2]),
            ("no scan", &image[..last_marker(&image, 0xDA)]),
            ("half a table", &image[..last_marker(&image, 0xC4) + 10]),
        ];
        for (what, bytes) in others {
            assert_eq!(HeaderDonor::from_reference(bytes), None, "{what}");
        }
    }
}
