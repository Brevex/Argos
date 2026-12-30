//! Photographs of which some is gone, put together around that.
//!
//! Every test writes over the parts of a photograph that it chose. So it is known
//! where on the disk the others lie, and what each of its pixels was.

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
        let rests: Vec<ResumePoint> = rebuilt.parts.iter().map(|part| part.resume_point).collect();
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
            let rows = |rows: Range<u32>| rows.start * high + BLURRED..rows.end * high - BLURRED;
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
    let image = Camera::COMPACT.picture(1152, 648, TAKEN, 0x0A_0011);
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
    let picture = |seed| Camera::COMPACT.picture_in_bars(1024, 768, TAKEN, seed, 85);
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
        let image = camera.picture_within(1024, 768, TAKEN, seed, rows);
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
        let beside = camera.picture_moved(1024, 768, TAKEN, seed, (right, 0));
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
        let image = camera.picture(width, 768, TAKEN, seed);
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
        let other_shot = || camera.picture_moved(1024, 768, TAKEN, seed, (3, 2));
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
        let theirs = picture(camera.set_to(quality), other);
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
        let image = without_thumbnail(&camera.picture(6144, 512, TAKEN, seed));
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
        let wide = |seed| without_thumbnail(&camera.picture(6144, 512, TAKEN, seed));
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
        let picture = camera.picture(4096, 3072, TAKEN, seed);
        let in_bars = camera.picture_in_bars(4096, 3072, TAKEN, seed, 128);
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
        let picture = |moved| camera.picture_moved(1152, 768, TAKEN, seed, moved);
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
