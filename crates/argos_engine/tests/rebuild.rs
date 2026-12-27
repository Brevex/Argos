//! Photographs of which a part is gone, put together around it.
//!
//! Every test writes over a part of a photograph that it chose. So it is known
//! where the end of that begins, and what each of its pixels was.

use std::io::Cursor;
use std::ops::Range;

use argos_engine::carve::blocks::BLOCK_BYTES as BLOCK;
use argos_engine::carve::compose::{Composed, compose};
use argos_engine::carve::decode::decode_rgba;
use argos_engine::carve::entropy::Header;
use argos_engine::carve::join::Photograph;
use argos_engine::carve::reassemble::Grid;
use argos_engine::carve::rebuild::{self, Tail};
use argos_engine::carve::strands::Strands;
use argos_engine::carve::{self, Scratch, Verdict};
use argos_engine::finding::{ByteOffset, ByteRange, Format, PixelImage, Rest, Spans};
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
    gone: Range<usize>,
}

impl Holed {
    /// `image` with `written` in place of the blocks `gone`.
    fn new(image: Vec<u8>, gone: Range<usize>, written: &[u8]) -> Self {
        Self::lying(0, image, gone, written)
    }

    /// The same when the image begins so many bytes `behind` a block of the disk. What
    /// was written over it lies on the blocks all the same.
    fn lying(behind: usize, image: Vec<u8>, gone: Range<usize>, written: &[u8]) -> Self {
        let at = AT + behind;
        let gone = gone.start * BLOCK - behind..gone.end * BLOCK - behind;
        let disk = Disk::noisy(at + image.len() + 64 * BLOCK, 0x9A11_0000_0000_0001)
            .with(at, &image)
            .with(at + gone.start, &written[..gone.len()]);
        Self {
            disk: disk.into_bytes(),
            at,
            image,
            gone,
        }
    }

    /// The end that is found when only the bytes in front of what is gone are known.
    fn tail(&self) -> Option<Tail> {
        self.tail_with(self.gone.start, &[])
    }

    /// The end that is found when the first `held` bytes are known, and nobody has any
    /// but those `taken`.
    fn tail_with(&self, held: usize, taken: &[ByteRange]) -> Option<Tail> {
        let (src, end) = (&mut Cursor::new(&self.disk), self.disk.len() as u64);
        let (scratch, start) = (&mut Scratch::new(), ByteOffset::new(self.at as u64));
        let grid = Grid::of_blocks(start.get());
        let photograph = Photograph::read(src, start, end, grid, scratch);
        let photograph = photograph.expect(MEMORY).expect("a header that says all");
        let mut strands = Strands::default();
        let read = strands.read(src, photograph.header(), 0..end, end, scratch);
        read.expect(MEMORY);
        let taken: Spans = taken.iter().copied().collect();
        let (known, endings) = ([range(self.at, held)], strands.endings());
        rebuild::tail(src, &photograph, &known, &endings, &taken, scratch).0
    }

    /// The file made of the beginning and of `tail`.
    fn composed(&self, tail: &Tail) -> Composed {
        let (data, extents) = self.parts(tail);
        let composed = compose(None, &data, &extents, &[tail.rest], &mut Scratch::new());
        composed.expect("two parts of a photograph")
    }

    /// The bytes of the beginning and of `tail`, and where they lie.
    fn parts(&self, tail: &Tail) -> (Vec<u8>, [ByteRange; 2]) {
        let inside = |at: u64| usize::try_from(at).expect("inside the disk");
        let extents = [range(self.at, inside(tail.beginning)), tail.range];
        let data = extents.map(|extent| {
            &self.disk[inside(extent.start.get())..inside(extent.end_saturating().get())]
        });
        (data.concat(), extents)
    }

    /// Asserts that the photograph has no end on its disk.
    fn assert_without_end(&self, what: &str) {
        let tail = self.tail();
        assert!(tail.is_none(), "{what}: {tail:?}");
    }

    /// Asserts that `tail` is the end of the photograph, all but a few units, and
    /// that the file made with it shows what the photograph did.
    fn assert_rebuilt(&self, tail: &Tail) {
        /// Pixels that take some of their colour from those beside them.
        const BLURRED: u32 = 2;

        let end = self.at + self.image.len();
        assert_eq!(tail.range.end_saturating().get(), end as u64);
        let begins = usize::try_from(tail.range.start.get()).expect("inside the disk");
        let lost = begins.checked_sub(self.at + self.gone.end);
        assert!(lost.is_some_and(|lost| lost < 2 * BLOCK), "{lost:?}");
        assert!(tail.beginning <= self.gone.start as u64, "{tail:?}");

        let made = self.composed(tail);
        let (src, len) = (&mut Cursor::new(&made.bytes), made.bytes.len() as u64);
        let start = ByteOffset::new(0);
        let verdict = carve::validate(Format::Jpeg, src, start, len, &mut Scratch::new());
        assert_eq!(verdict.expect(MEMORY), Verdict::Whole(len));

        let [own, new] = [&self.image, &made.bytes].map(|jpeg| pixels(jpeg));
        let [[first, behind]] = made.missing_rows[..] else {
            panic!("one gap: {:?}", made.missing_rows);
        };
        // No bit of the beginning is another one. How bright the end is follows from
        // a thumbnail.
        let all = 0..own.width();
        let above = furthest_off(&own, &new, 0..first.saturating_sub(BLURRED), all.clone());
        let below = furthest_off(&own, &new, behind + BLURRED..own.height(), all.clone());
        assert_eq!(above, 0, "above row {first}");
        assert!(below <= 8, "{below} levels below row {behind}");

        // Its first units lie in a row of which some are missing.
        let (across, (wide, high)) = unit_size(&self.image);
        let [unit, row] = [tail.rest.unit % across, tail.rest.unit / across];
        let rows = row * high + BLURRED..(row + 1) * high - BLURRED;
        let beside = furthest_off(&own, &new, rows, unit * wide + BLURRED..all.end);
        assert!(
            beside <= 8,
            "{beside} levels behind unit {}",
            tail.rest.unit
        );
    }
}

/// How many levels the channels of the pixels in `rows` and `columns` differ at the most.
fn furthest_off(one: &PixelImage, other: &PixelImage, rows: Range<u32>, columns: Range<u32>) -> u8 {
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
    camera.picture(1024, 768, TAKEN, seed)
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
    (header.across(), header.unit_size())
}

/// The header of `image`, and where its data begins.
fn header(image: &[u8]) -> (Header, u64) {
    let (src, end) = (&mut Cursor::new(image), image.len() as u64);
    let header = Header::read(src, ByteOffset::new(0), end, &mut Scratch::new());
    let (header, data) = header.expect(MEMORY).expect("a header");
    (header, data.at())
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
            holed.assert_rebuilt(&holed.tail().expect("the end of the photograph"));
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
        holed.assert_rebuilt(&holed.tail().expect("the end of the photograph"));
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
    let tail = holed.tail_with(block * BLOCK + 2048, &[]);
    let tail = tail.expect("the end of the photograph");
    assert_eq!(tail.beginning, first as u64);
    holed.assert_rebuilt(&tail);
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
    let tail = holed.tail().expect("the end of the photograph");
    assert!(tail.range.start.get() > (AT + filled) as u64, "{tail:?}");
    holed.assert_rebuilt(&tail);
}

/// The thumbnail of a picture of another shape has bars. The beginning says whether
/// this one has, and when none is left the end does.
#[test]
fn an_end_says_how_the_thumbnail_lies_when_the_beginning_does_not() {
    let image = Camera::COMPACT.picture(1152, 648, TAKEN, 0x0A_0011);
    let first = header_len(&image).div_ceil(BLOCK);
    let holed = Holed::new(image, first..24, &noise(2, 128 * 1024));
    let tail = holed.tail().expect("the end of the photograph");
    holed.assert_rebuilt(&tail);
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
            let tail = holed.tail();
            assert_eq!(
                tail.is_some(),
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
    let picture = |seed| Camera::COMPACT.picture_in_bars(1024, 768, TAKEN, seed, 85);
    let image = picture(0x0B0A_0001);
    let holed = Holed::new(image.clone(), 12..24, &noise(1, 1 << 17));
    holed.assert_rebuilt(&holed.tail().expect("the end of the photograph"));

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
        let other = camera.picture_moved(1024, 768, TAKEN, seed, (3, 2));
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
        let other = camera.picture_moved(1024, 768, TAKEN, seed, moved);
        let gone = 10..image.len() / BLOCK - 14;
        let mut written = noise(3, gone.len() * BLOCK);
        let theirs = (gone.end - 8) * BLOCK..gone.end * BLOCK;
        let at = written.len() - theirs.len();
        written[at..].copy_from_slice(&other[theirs]);
        let holed = Holed::new(image, gone, &written);
        holed.assert_rebuilt(&holed.tail().expect("the end of the photograph"));
    }
}

/// Behind the hole the picture is plain, and the thumbnail tells nothing of that.
#[test]
fn an_end_begins_where_its_data_does_and_not_where_the_thumbnail_shows_it() {
    for (seed, gone) in [(0x0A_0113, 12..24), (0x0A_011F, 8..12)] {
        let holed = Holed::new(picture(Camera::COMPACT, seed), gone, &noise(3, 1 << 17));
        holed.assert_rebuilt(&holed.tail().expect("the end of the photograph"));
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
        holed.gone.end += 512;
        let gone = AT + holed.gone.start..AT + holed.gone.end;
        holed.disk[gone].fill(0);
        holed.assert_rebuilt(&holed.tail().expect("the end of the photograph"));
    }
}

#[test]
fn an_end_that_somebody_has_is_not_taken() {
    let holed = Holed::new(
        picture(Camera::COMPACT, 0x0A_0001),
        10..30,
        &noise(1, 1 << 17),
    );
    let tail = holed.tail().expect("the end of the photograph");
    let end = usize::try_from(tail.range.end_saturating().get()).expect("inside the disk");
    let last = range(end - BLOCK, BLOCK);
    assert_eq!(holed.tail_with(holed.gone.start, &[last]), None);
}

/// A manifest of another program can state anything of the parts of a photograph.
#[test]
fn a_part_that_cannot_be_the_photographs_makes_no_file() {
    for (camera, has_markers) in [(Camera::COMPACT, false), (Camera::MARKED, true)] {
        let holed = Holed::new(picture(camera, 0x0A_0003), 10..30, &noise(1, 1 << 17));
        let tail = holed.tail().expect("the end of the photograph");
        let (data, extents) = holed.parts(&tail);
        let compose = |rests: &[Rest]| compose(None, &data, &extents, rests, &mut Scratch::new());
        let Rest { unit, .. } = tail.rest;
        assert!(compose(&[tail.rest]).is_some(), "as it was found");
        assert!(compose(&[]).is_some(), "as one piece that breaks off");
        for (what, rest) in [
            (
                "no such extent",
                Rest {
                    extent: 2,
                    ..tail.rest
                },
            ),
            (
                "no extent of all",
                Rest {
                    extent: u32::MAX,
                    ..tail.rest
                },
            ),
            (
                "a unit of the beginning",
                Rest {
                    unit: 0,
                    ..tail.rest
                },
            ),
            (
                "a unit behind the last one",
                Rest {
                    unit: 6144,
                    ..tail.rest
                },
            ),
            (
                "a unit far behind that",
                Rest {
                    unit: u32::MAX,
                    ..tail.rest
                },
            ),
            (
                "more than a byte skipped",
                Rest {
                    skipped_bits: 9,
                    ..tail.rest
                },
            ),
        ] {
            assert_eq!(compose(&[rest]), None, "{}: {what}", camera.model);
        }
        assert_eq!(compose(&[tail.rest; 2]), None, "the same twice");
        if has_markers {
            let unit = unit + 1;
            assert_eq!(
                compose(&[Rest { unit, ..tail.rest }]),
                None,
                "no marker there"
            );
            let skipped_bits = 1;
            assert_eq!(
                compose(&[Rest {
                    skipped_bits,
                    ..tail.rest
                }]),
                None,
                "a part of one"
            );
        }
    }
}
