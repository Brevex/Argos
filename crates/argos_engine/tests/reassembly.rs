//! Putting together what a medium holds in pieces: images in fragments, and
//! fragments that lost their header.
//!
//! Every test plants an image in a layout it chose, so what comes back is held
//! to the planted extents and bytes. How often that works on a disk that was
//! not arranged for it is in `recovery_rate.rs`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Cursor;

use argos_engine::carve::blocks::{BLOCK_BYTES as BLOCK, BlockClass, classify};
use argos_engine::carve::decode::{decode_jpeg_luma, decode_rgba};
use argos_engine::carve::graft::{self, Fault, Grafted, Reference};
use argos_engine::carve::reassemble::{self, Attempt, Broken, Limits};
use argos_engine::carve::{self, Scratch, Verdict};
use argos_engine::finding::{ByteOffset, ByteRange, Confidence, Format};
use argos_engine::fixture::images::{
    Disk, Fragmented, Jpeg, fragmented, icon_png, idat_payload_offset, noisy_png, photo_jpeg,
    photo_jpeg_rgb, photo_jpeg_with_restarts, photo_png, png, png_reseal,
};

const MEMORY: &str = "memory has no bad sectors";

/// A photograph of several blocks, so that splitting it means something.
fn photograph() -> Vec<u8> {
    photo_jpeg(320, 240, 0x1234_5678_9ABC_DEF0)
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

/// Looks for the one fragment that completes the image of `layout`.
fn across_a_gap(layout: &Fragmented, limits: Limits) -> Attempt {
    let broken = break_of(&layout.disk, layout.extents[0].start);
    let (mut src, end) = (layout.source(), layout.disk.len() as u64);
    reassemble::bifragment(&mut src, broken, end, limits, &mut Scratch::new()).expect(MEMORY)
}

/// Follows the image of `layout` from fragment to fragment, over every
/// block that could hold image data and that nobody has `claimed`.
fn walk(layout: &Fragmented, claimed: &[ByteRange]) -> Attempt {
    walk_within(layout, claimed, Limits::default())
}

fn walk_within(layout: &Fragmented, claimed: &[ByteRange], limits: Limits) -> Attempt {
    let broken = break_of(&layout.disk, layout.extents[0].start);
    reassemble::parallel_unique_path(
        &mut layout.source(),
        broken,
        &layout.candidates(),
        &claimed.iter().copied().collect(),
        layout.disk.len() as u64,
        limits,
        &mut Scratch::new(),
    )
    .expect(MEMORY)
}

/// Asserts that `attempt` named the planted fragments, and that they hold the
/// image.
fn assert_whole(attempt: Attempt, layout: &Fragmented) {
    let found = attempt.reassembly.expect("the whole image");
    assert_eq!(found.extents, layout.extents);
    assert_eq!(found.length, layout.image.len() as u64);
    assert_eq!(layout.planted_bytes(), layout.image);
}

#[test]
fn a_two_fragment_image_is_reassembled_to_the_exact_planted_bytes() {
    let layout = fragmented(64 * BLOCK, &photograph(), &[4 * BLOCK, 20 * BLOCK], BLOCK);
    assert_whole(across_a_gap(&layout, Limits::default()), &layout);
}

#[test]
fn a_fragment_stored_before_its_predecessor_is_still_reassembled_in_file_order() {
    let layout = fragmented(64 * BLOCK, &photograph(), &[40 * BLOCK, 8 * BLOCK], BLOCK);
    assert_whole(across_a_gap(&layout, Limits::default()), &layout);
    assert_whole(walk(&layout, &[]), &layout);
}

#[test]
fn an_n_fragment_image_is_reassembled_by_the_graph_walk() {
    let layout = fragmented(
        96 * BLOCK,
        &photograph(),
        &[4 * BLOCK, 20 * BLOCK, 44 * BLOCK],
        BLOCK,
    );
    assert_whole(walk(&layout, &[]), &layout);
}

/// Where nothing was written, or all was erased, a medium gives back one byte.
/// Zeros read as flat blocks of the picture and `0xFF` as fill before a marker,
/// for as long as they last.
#[test]
fn an_erased_area_behind_a_piece_is_no_part_of_it() {
    for byte in [0x00, 0xFF] {
        for starts in [&[4, 40][..], &[4, 20, 40]] {
            let starts: Vec<usize> = starts.iter().map(|block| block * BLOCK).collect();
            let mut layout = fragmented(64 * BLOCK, &photograph(), &starts, BLOCK);
            for start in &starts[..starts.len() - 1] {
                layout.disk[start + BLOCK..start + 16 * BLOCK].fill(byte);
            }
            if starts.len() == 2 {
                assert_whole(across_a_gap(&layout, Limits::default()), &layout);
            }
            assert_whole(walk(&layout, &[]), &layout);
        }
    }
}

#[test]
fn reassembly_never_claims_an_image_that_is_not_there() {
    let image = photograph()[..2 * BLOCK].to_vec();
    let layout = Fragmented {
        disk: Disk::filled(64 * BLOCK)
            .with(4 * BLOCK, &image)
            .into_bytes(),
        extents: vec![range(4 * BLOCK, image.len())],
        image,
    };
    assert_eq!(across_a_gap(&layout, Limits::default()).reassembly, None);
    assert_eq!(walk(&layout, &[]).reassembly, None);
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
    // A remark in the header lets the first half end where a block does.
    let spare = BLOCK - (half(&own) + 4) % BLOCK;
    let stated = u16::try_from(spare + 2).expect("less than a block");
    let remark = [&[0xFF, 0xFE], &stated.to_be_bytes()[..], &vec![b' '; spare]].concat();
    let own = [&own[..2], &remark, &own[2..]].concat();
    let (held, rest) = own.split_at(half(&own));
    let strange = &other[half(&other)..];
    decode_jpeg_luma(&[held, strange].concat()).expect("a picture, if not a photograph");

    let torn = Disk::noisy(192 * BLOCK, 0x0432_1004)
        .with(4 * BLOCK, held)
        .with(64 * BLOCK, strange);
    let whole = torn.clone().with(128 * BLOCK, rest);
    let layout = |disk: Disk| Fragmented {
        disk: disk.into_bytes(),
        extents: vec![range(4 * BLOCK, held.len()), range(128 * BLOCK, rest.len())],
        image: own.clone(),
    };

    let torn = layout(torn);
    assert_eq!(across_a_gap(&torn, Limits::default()).reassembly, None);
    assert_eq!(walk(&torn, &[]).reassembly, None);
    let whole = layout(whole);
    assert_whole(across_a_gap(&whole, Limits::default()), &whole);
    assert_whole(walk(&whole, &[]), &whole);
}

/// An allocator fills a free run forwards, so pieces that meet on the medium in
/// another order are the right blocks wrongly joined, however well they decode.
#[test]
fn pieces_of_one_run_in_another_order_are_no_file() {
    let image = photo_jpeg(640, 480, 0x0432_1003);
    let piece = image.len() / 3 / BLOCK;
    let tail = image.len().div_ceil(BLOCK) - 2 * piece;
    // The last piece before the second, `gap` blocks behind the first.
    let layout = |gap: usize| {
        let last = 4 + piece + gap;
        let starts = [4, last + tail, last].map(|block| block * BLOCK);
        fragmented(160 * BLOCK, &image, &starts, BLOCK)
    };

    assert_eq!(walk(&layout(0), &[]).reassembly, None);
    assert_whole(walk(&layout(1), &[]), &layout(1));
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
fn bytes_another_recovery_already_claimed_are_not_offered_to_the_walk() {
    for image in [
        photo_jpeg(640, 480, 0x0432_1002),
        photo_png(300, 200, 0x0432_1002, 8 << 10),
    ] {
        let layout = fragmented(160 * BLOCK, &image, &[4 * BLOCK, 60 * BLOCK], BLOCK);

        assert_whole(walk(&layout, &[]), &layout);
        assert_eq!(walk(&layout, &layout.extents[1..]).reassembly, None);
    }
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
    let in_two = |image: &[u8]| fragmented(64 * BLOCK, image, &[4 * BLOCK, 40 * BLOCK], BLOCK);
    let photo = in_two(&photograph());
    let drawing = in_two(&photo_png(300, 200, 0x0432_100A, 8 << 10));
    let one = Limits {
        max_hypotheses: 1,
        ..Limits::default()
    };
    for attempt in [
        across_a_gap(&photo, one),
        walk_within(&photo, &[], one),
        walk_within(&drawing, &[], one),
    ] {
        assert_eq!(attempt.reassembly, None);
        assert_eq!(attempt.cost.hypotheses, 1);
    }
}

/// A filesystem allocates in clusters counted from its own start, so the
/// fragments of a volume that begins between two clusters lie off the grid
/// counted from the start of the medium.
#[test]
fn the_search_steps_on_the_volume_grid_rather_than_the_medium_one() {
    let (volume, cluster) = (BLOCK, 2 * BLOCK);
    let image = photo_jpeg(640, 480, 0x0432_1005);
    let counted_from = |origin: usize| Limits {
        block_bytes: cluster as u64,
        block_origin: origin as u64,
        ..Limits::default()
    };

    let two = split(&image, volume, cluster, &[(1, 0), (32, 6)]);
    assert_eq!(across_a_gap(&two, counted_from(0)).reassembly, None);
    assert_whole(across_a_gap(&two, counted_from(volume)), &two);

    for image in [image, photo_png(300, 200, 0x0432_1005, 8 << 10)] {
        let three = split(&image, volume, cluster, &[(1, 0), (2, 6), (32, 14)]);
        assert_eq!(walk_within(&three, &[], counted_from(0)).reassembly, None);
        assert_whole(walk_within(&three, &[], counted_from(volume)), &three);
    }
}

#[test]
fn a_coarser_grid_costs_proportionally_fewer_hypotheses() {
    // The second fragment is out of reach, so either search tries everything.
    let layout = fragmented(96 * BLOCK, &photograph(), &[4 * BLOCK, 60 * BLOCK], BLOCK);
    let tried = |step: usize| {
        let limits = Limits {
            block_bytes: step as u64,
            max_gap_bytes: 32 * BLOCK as u64,
            ..Limits::default()
        };
        across_a_gap(&layout, limits).cost.hypotheses
    };

    let (fine, coarse) = (tried(BLOCK), tried(8 * BLOCK));
    assert!(coarse * 4 < fine, "{coarse} against {fine}");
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

#[test]
fn a_block_is_classified_by_what_it_could_hold() {
    let scan = Jpeg::new().with_entropy_bytes(8 * BLOCK).build();
    // Noise does not compress, so its chunk is as dense as a photograph's.
    let dense = noisy_png(128, 128, 0xF00D_BEEF);
    let stream = idat_payload_offset(&dense);
    for (block, class) in [
        (&scan[3 * BLOCK..4 * BLOCK], BlockClass::JpegStream),
        (&dense[stream..stream + BLOCK], BlockClass::Deflate),
        (&[0; BLOCK], BlockClass::LowEntropy),
    ] {
        assert_eq!(classify(block).class, class);
    }
    assert!(BlockClass::JpegStream.can_hold_image_data());
    assert!(BlockClass::Deflate.can_hold_image_data());

    let filler = Disk::filled(BLOCK).into_bytes();
    assert_ne!(classify(&filler).class, BlockClass::JpegStream);

    // A smooth area has few bytes that a scan escapes, and one says what it is.
    let noise = Disk::noisy(BLOCK, 0xF00D_BEEF).into_bytes();
    let without: Vec<u8> = noise.iter().map(|byte| (*byte).min(0xFE)).collect();
    let followed_by = |next| {
        let mut block = without.clone();
        block[100..102].copy_from_slice(&[0xFF, next]);
        classify(&block).class
    };
    assert_eq!(followed_by(0x00), BlockClass::JpegStream);
    assert_eq!(followed_by(0x01), BlockClass::HighEntropy);
    for other in [&noise, &without] {
        assert_eq!(classify(other).class, BlockClass::HighEntropy);
    }

    let short = classify(&[0xFF, 0x00, 0xFF, 0x00]);
    assert!(!short.class.can_hold_image_data());
    assert!(short.score.abs() < f32::EPSILON, "{short:?}");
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

    let picture = decode_jpeg_luma(&grafted).expect("a picture");
    assert_eq!((picture.width, picture.height), (160, 120));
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
