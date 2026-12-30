//! JPEG segments, and what makes a candidate a whole image (ITU-T T.81).
//!
//! [`validate`] has the picture data decoded. The markers alone cannot tell an
//! image from one with something else in its middle: whatever holds no marker
//! passes for picture data. They have to do for what no decoder here knows,
//! which is above all the progressive JPEG.
//!
//! EXIF segments hold a [`thumbnail`], which can outlive the image around it,
//! and what the camera wrote, which [`metadata`] reads. The grammar of segments
//! is written once, here, for every module that walks a header.

use std::io::{Cursor, Read, Seek};

use super::entropy::{self, ScanStop};
use super::{BrokenImage, ByteReader, Scratch, Verdict};
use crate::finding::{ByteOffset, ByteRange, Capture, Format, MediumError};

/// Marker codes: the byte that follows an `0xFF`. Source: ITU-T T.81, Table
/// B.1.
pub(super) const SOF0: u8 = 0xC0;
pub(super) const SOF1: u8 = 0xC1;
pub(super) const DHT: u8 = 0xC4;
pub(super) const JPG: u8 = 0xC8;
pub(super) const DAC: u8 = 0xCC;
pub(super) const RST0: u8 = 0xD0;
pub(super) const RST7: u8 = 0xD7;
pub(super) const SOI: u8 = 0xD8;
pub(super) const EOI: u8 = 0xD9;
pub(super) const SOS: u8 = 0xDA;
pub(super) const DQT: u8 = 0xDB;
pub(super) const DNL: u8 = 0xDC;
pub(super) const DRI: u8 = 0xDD;
const APP1: u8 = 0xE1;
const APP2: u8 = 0xE2;
pub(super) const COM: u8 = 0xFE;

/// How an `APP1` payload with EXIF in it begins. Source: EXIF 2.32 §4.7.2.
const EXIF_HEADER: &[u8] = b"Exif\0\0";

/// How an `APP2` payload begins that lists the images of the file. Source: CIPA
/// DC-007 §5.1.
const INDEX_HEADER: &[u8] = b"MPF\0";

/// Whether `code` opens a frame: `SOF0` to `SOF15`, except `DHT`, `JPG` and
/// `DAC`.
pub(super) const fn is_frame(code: u8) -> bool {
    matches!(code, 0xC0..=0xCF) && !matches!(code, DHT | JPG | DAC)
}

/// Whether a segment follows the marker `code`. The others stand alone or mean
/// nothing. Source: T.81, Table B.1.
pub(super) const fn has_segment(code: u8) -> bool {
    matches!(code, 0xC0..=0xCF | SOS..=COM)
}

/// Reads the `SOI` every JPEG begins with.
pub(super) fn read_soi<R: Read + Seek>(bytes: &mut ByteReader<'_, R>) -> Result<bool, MediumError> {
    Ok(bytes.next()? == Some(0xFF) && bytes.next()? == Some(SOI))
}

/// Reads the marker that must come next. `None` when something else does, or
/// when it is cut short.
pub(super) fn read_marker<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
) -> Result<Option<u8>, MediumError> {
    if bytes.next()? != Some(0xFF) {
        return Ok(None);
    }
    read_marker_code(bytes)
}

/// Most fill bytes read in front of a marker.
///
/// Encoders write a few, to begin the marker on an even address. A sector full
/// of them is an erased area, which can go on for as long as the medium does.
const MAX_FILL_BYTES: usize = 256;

/// The code of a marker whose first `0xFF` has been read. More of them may
/// follow as fill. Source: T.81 §B.1.1.2.
pub(super) fn read_marker_code<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
) -> Result<Option<u8>, MediumError> {
    for _ in 0..MAX_FILL_BYTES {
        match bytes.next()? {
            Some(0xFF) => {}
            code => return Ok(code),
        }
    }
    Ok(None)
}

/// Reads a segment's length, which counts its own two bytes, and returns what
/// is left for the payload. Source: T.81 §B.1.1.4.
fn read_payload_len<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
) -> Result<Option<u16>, MediumError> {
    let field = bytes.read_array()?.map(u16::from_be_bytes);
    Ok(field.and_then(|len| len.checked_sub(2)))
}

/// Skips a segment whose marker has been read; `false` when it is cut short.
pub(super) fn skip_segment<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
) -> Result<bool, MediumError> {
    let len = read_payload_len(bytes)?;
    Ok(len.is_some_and(|len| bytes.skip(u64::from(len))))
}

/// Reads the payload of a segment whose marker has been read; `false` when it
/// is cut short. The length field bounds it at 65533 bytes.
pub(super) fn read_segment<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    payload: &mut Vec<u8>,
) -> Result<bool, MediumError> {
    payload.clear();
    match read_payload_len(bytes)? {
        Some(len) => bytes.read_into(payload, usize::from(len)),
        None => Ok(false),
    }
}

/// How many bytes the segments have that `bytes` begin with, up to the data behind them,
/// and how many pixel columns the picture has by them. `None` when no data comes, or no
/// frame before it.
pub(super) fn measure_header(bytes: &[u8], scratch: &mut Scratch) -> Option<(usize, u32)> {
    let Scratch {
        read_buffer: stream,
        payload: seg,
        ..
    } = scratch;
    let (src, end) = (&mut Cursor::new(bytes), bytes.len() as u64);
    let mut src = ByteReader::new(src, 0, end, stream);
    let mut width = None;
    while let Some(code) = read_marker(&mut src).ok()?
        && has_segment(code)
        && read_segment(&mut src, seg).ok()?
    {
        if code == SOS {
            return Some((usize::try_from(src.position()).ok()?, width?));
        }
        if is_frame(code) {
            let field = seg.get(3..5)?;
            width = Some(
                field
                    .iter()
                    .fold(0, |all, byte| all << 8 | u32::from(*byte)),
            );
        }
    }
    None
}

/// Reads what a `DRI` segment says whose marker has been read: how many MCUs lie
/// between two restart markers. Source: T.81 §B.2.4.4.
pub(super) fn read_restart_interval<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
) -> Result<Option<u16>, MediumError> {
    match read_payload_len(bytes)? {
        Some(2) => Ok(bytes.read_array()?.map(u16::from_be_bytes)),
        _ => Ok(None),
    }
}

/// Most bytes that may lie between the picture data and the end of the image.
///
/// None should, and none do in 1,840 images of cameras and programs. Some encoders
/// leave a few there, and decoders pass over them. When something else in the
/// middle was decoded in place of the picture, what is left over of that lies there
/// as well. Measured with blocks of other photographs that is 1,300 bytes and more,
/// but less between two shots of one scene or where the picture ends in a plain bar,
/// for 64 bytes hold 25 MCUs of that. An image with more MCUs there is
/// [`ScanStop::Long`].
const MAX_PADDING_BYTES: u64 = 64;

/// Validates the JPEG at `start`, reading at most `limit - start` bytes.
///
/// It is whole when every MCU its frame requires decodes and the image ends
/// behind the last. Of a coding the decoder does not know, the markers have to
/// be in order up to the end.
///
/// # Errors
///
/// Fails when `src` cannot be read. A violation of the format is no error but a
/// [`Verdict`].
pub fn validate<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<Verdict, MediumError> {
    let scan = entropy::scan(src, start, limit, scratch)?;
    let restarts = scan.restart_interval;
    let end = match scan.stop {
        ScanStop::Complete => Some(scan.end),
        ScanStop::Unsupported => find_end_by_markers(src, scan.end, limit, restarts, scratch)?,
        ScanStop::Broke if scan.mcus_decoded > 0 && scan.mcus_decoded == scan.mcus_required => {
            let limit = limit.min(scan.settled.get().saturating_add(MAX_PADDING_BYTES));
            find_end_by_markers(src, scan.settled, limit, restarts, scratch)?
        }
        ScanStop::Broke | ScanStop::Short | ScanStop::Long | ScanStop::Left => None,
    };
    Ok(match end {
        Some(end) => Verdict::Whole(end.get() - start.get()),
        None if scan.mcus_decoded > 0 => Verdict::Broken(BrokenImage {
            start,
            break_at: scan.end,
            decoded_end: scan.settled,
            format: Format::Jpeg,
            declared_size: Some((scan.width, scan.height)),
            decoded_units: scan.mcus_decoded,
            required_units: scan.mcus_required,
        }),
        None => Verdict::NotAnImage,
    })
}

/// Goes from `from`, inside the data of a scan, to the end of the image by its
/// markers alone, over further scans if there are any. `None` when they are not
/// those of an image.
fn find_end_by_markers<R: Read + Seek>(
    src: &mut R,
    from: ByteOffset,
    limit: u64,
    mut restart_interval: u16,
    scratch: &mut Scratch,
) -> Result<Option<ByteOffset>, MediumError> {
    let bytes = &mut ByteReader::new(src, from.get(), limit, &mut scratch.read_buffer);
    let mut next = skip_scan(bytes, restart_interval)?;
    while let Some(code) = next {
        let whole = match code {
            EOI => return Ok(Some(ByteOffset::new(bytes.position()))),
            DRI => {
                let interval = read_restart_interval(bytes)?;
                restart_interval = interval.unwrap_or(0);
                interval.is_some()
            }
            // Tables, comments, application data and the JPEG extensions.
            SOS | DHT | JPG | DAC | DQT | DNL | 0xE0..=0xFD | COM => skip_segment(bytes)?,
            _ => is_frame(code) && skip_segment(bytes)?,
        };
        next = match (whole, code) {
            (false, _) => None,
            (true, SOS) => skip_scan(bytes, restart_interval)?,
            (true, _) => read_marker(bytes)?,
        };
    }
    Ok(None)
}

/// Skips picture data and returns the marker that ends it. `None` when the data
/// is cut short, or holds a restart marker that does not belong there.
fn skip_scan<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    restart_interval: u16,
) -> Result<Option<u8>, MediumError> {
    // The first says which the next has to be.
    let mut expected = None;
    loop {
        match bytes.next()? {
            // It introduces stuffing, a restart marker, a fill byte, or the
            // marker that ends the scan.
            Some(0xFF) => {}
            Some(_) => continue,
            None => return Ok(None),
        }
        match read_marker_code(bytes)? {
            Some(0x00) => {}
            Some(code @ RST0..=RST7) => {
                if restart_interval == 0 || expected.is_some_and(|expected| code != expected) {
                    return Ok(None);
                }
                // They cycle. Source: T.81 §B.2.1.
                expected = Some(if code == RST7 { RST0 } else { code + 1 });
            }
            code => return Ok(code),
        }
    }
}

/// Finds the thumbnail in the EXIF of the JPEG at `start`, reading at most
/// `limit - start` bytes.
///
/// It has to be a whole image itself, however whole the EXIF that points at it
/// is. The JPEG around it need not be.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn thumbnail<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<Option<ByteRange>, MediumError> {
    let Scratch {
        read_buffer: stream,
        payload: seg,
        ..
    } = scratch;
    let mut bytes = ByteReader::new(src, start.get(), limit, stream);
    let stated = find_in_tiff(&mut bytes, seg, (APP1, EXIF_HEADER), |tiff, at| {
        let found = exif::thumbnail(tiff)?;
        let at = at.checked_add(found.start as u64)?;
        let end = at.checked_add(found.len() as u64)?;
        (end <= limit).then_some((ByteOffset::new(at), end))
    })?;
    let Some((at, end)) = stated else {
        return Ok(None);
    };
    Ok(match validate(src, at, end, scratch)? {
        Verdict::Whole(length) => Some(ByteRange::new(at, length)),
        Verdict::Broken(_) | Verdict::NotAnImage => None,
    })
}

/// Where the images begin that the JPEG at `start` says follow it in its file,
/// counted from its own first byte.
///
/// Cameras append previews and further views, and list them in a segment of the
/// first image.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn appended_images<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<Vec<u64>, MediumError> {
    let Scratch {
        read_buffer: stream,
        payload: seg,
        ..
    } = scratch;
    let mut bytes = ByteReader::new(src, start.get(), limit, stream);
    let listed = find_in_tiff(&mut bytes, seg, (APP2, INDEX_HEADER), |tiff, at| {
        let places = exif::appended_images(tiff)?.into_iter();
        let from = at - start.get();
        Some(places.map(|place| from + u64::from(place)).collect())
    })?;
    Ok(listed.unwrap_or_default())
}

/// Reads what a recovered image records about itself and its camera.
///
/// Anything but a JPEG with a whole EXIF segment before its first scan records
/// nothing. It reads the bytes of the artifact and not the medium, so that one
/// carved whole and one put together are described the same way.
#[must_use]
pub fn metadata(image: &[u8]) -> Capture {
    let (mut stream, mut seg) = (Vec::new(), Vec::new());
    let mut src = Cursor::new(image);
    let mut bytes = ByteReader::new(&mut src, 0, image.len() as u64, &mut stream);
    let found = find_in_tiff(&mut bytes, &mut seg, (APP1, EXIF_HEADER), |tiff, _| {
        let found = exif::metadata(tiff);
        (!found.is_empty()).then_some(found)
    });
    found.ok().flatten().unwrap_or_default()
}

/// What `read` finds in the first segment of an image that holds it. It is given
/// the TIFF structure in those of this marker code and header, and where that
/// begins.
fn find_in_tiff<R: Read + Seek, T>(
    bytes: &mut ByteReader<'_, R>,
    seg: &mut Vec<u8>,
    (kind, header): (u8, &[u8]),
    read: impl Fn(&[u8], u64) -> Option<T>,
) -> Result<Option<T>, MediumError> {
    if !read_soi(bytes)? {
        return Ok(None);
    }
    while let Some(code) = read_marker(bytes)?.filter(|code| *code != SOS && has_segment(*code)) {
        // Of the other kinds nothing is read, and the payload stays empty.
        seg.clear();
        let is_whole = if code == kind {
            read_segment(bytes, seg)?
        } else {
            skip_segment(bytes)?
        };
        if !is_whole {
            break;
        }
        if let Some(tiff) = seg.strip_prefix(header) {
            let found = read(tiff, bytes.position() - tiff.len() as u64);
            if found.is_some() {
                return Ok(found);
            }
        }
    }
    Ok(None)
}

pub mod exif {
    //! Minimal TIFF/IFD walker for EXIF blocks (EXIF 2.32 §4.6).
    //!
    //! Reads exactly enough of the TIFF structure inside a JPEG `APP1` payload
    //! to locate the thumbnail of IFD1, and to say what IFD0 and the Exif IFD
    //! record about the picture. The index of a file with several images has the
    //! same structure in an `APP2` payload. All offsets come from the medium and
    //! are validated against the payload before use, and a walk visits a fixed
    //! number of IFDs, so a crafted chain cannot loop.

    use std::ops::Range;

    use crate::carve::starts_with_jpeg;
    use crate::finding::Capture;

    /// TIFF magic number following the byte-order mark. Source: TIFF 6.0 §2.
    const TIFF_MAGIC: u16 = 42;

    /// Where the header holds the offset of IFD0. Source: TIFF 6.0 §2.
    const IFD0_AT: usize = 4;

    /// IFD1 tags with the thumbnail's offset from the TIFF header and its
    /// length. Source: EXIF 2.32, Table 17.
    const TAG_THUMBNAIL_OFFSET: u16 = 0x0201;
    const TAG_THUMBNAIL_LENGTH: u16 = 0x0202;

    /// IFD0 tags that name the equipment and date the file. Source: EXIF 2.32,
    /// Table 4.
    const TAG_MAKE: u16 = 0x010F;
    const TAG_MODEL: u16 = 0x0110;
    const TAG_DATETIME: u16 = 0x0132;

    /// IFD0 tag pointing at the Exif private IFD. Source: EXIF 2.32, Table 4.
    const TAG_EXIF_IFD: u16 = 0x8769;

    /// Exif IFD tags with when the picture was taken and its size in pixels.
    /// Source: EXIF 2.32, Table 8.
    const TAG_DATETIME_ORIGINAL: u16 = 0x9003;
    const TAG_PIXEL_WIDTH: u16 = 0xA002;
    const TAG_PIXEL_HEIGHT: u16 = 0xA003;

    /// Index IFD tag with one row for each image of the file, the bytes of a
    /// row, and where in it the image is said to begin. Source: CIPA DC-007
    /// §5.2.3.
    const TAG_IMAGES: u16 = 0xB002;
    const IMAGE_BYTES: usize = 16;
    const IMAGE_PLACE_AT: usize = 8;

    /// TIFF field types this walker reads. Source: TIFF 6.0 §2, Table 2.
    const TYPE_ASCII: u16 = 2;
    const TYPE_SHORT: u16 = 3;
    const TYPE_LONG: u16 = 4;

    /// Bytes of an IFD entry: a tag, a type, a count and a value. Source: TIFF
    /// 6.0 §2.
    const ENTRY_BYTES: usize = 12;
    /// Where in an entry each of them starts, after the tag.
    const TYPE_AT: usize = 2;
    const COUNT_AT: usize = 4;
    const VALUE_AT: usize = 8;

    /// Bytes of a value stored in the entry itself. For a longer one the entry
    /// holds its offset. Source: TIFF 6.0 §2.
    const INLINE_VALUE_BYTES: usize = 4;

    /// Longest text kept from a record (`A-BOUNDED-ALLOC`). A date takes twenty
    /// bytes, and the names of cameras are short.
    const MAX_TEXT_BYTES: usize = 128;

    /// IFDs one walk may visit: IFD0, the Exif IFD and one to spare. It ends a
    /// chain that loops.
    const MAX_IFDS: usize = 3;

    /// Finds the thumbnail in `tiff`, an `APP1` payload after `Exif\0\0`.
    ///
    /// It is the one that IFD1 states, or else the first JPEG that lies in there.
    /// Software that turns a photograph can leave it behind and state nothing of it.
    #[must_use]
    pub fn thumbnail(tiff: &[u8]) -> Option<Range<usize>> {
        let lies_at = |at: &usize| starts_with_jpeg(&tiff[*at..]);
        stated_thumbnail(tiff).or_else(|| Some((0..tiff.len()).find(lies_at)?..tiff.len()))
    }

    /// The thumbnail that IFD1 states. `None` for anything malformed, out of range
    /// or absent.
    fn stated_thumbnail(tiff: &[u8]) -> Option<Range<usize>> {
        let tiff = Tiff::open(tiff)?;
        let ifd0 = tiff.usize_at(IFD0_AT)?;
        // The pointer to IFD1 stands where a further entry of IFD0 would.
        let ifd1 = tiff.usize_at(entry_at(ifd0, tiff.entry_count(ifd0)?)?)?;
        if ifd1 == 0 {
            return None;
        }
        let (mut offset, mut length) = (None, None);
        for index in 0..tiff.entry_count(ifd1)? {
            let entry = entry_at(ifd1, index)?;
            match tiff.u16_at(entry)? {
                TAG_THUMBNAIL_OFFSET => offset = Some(tiff.usize_at(entry + VALUE_AT)?),
                TAG_THUMBNAIL_LENGTH => length = Some(tiff.usize_at(entry + VALUE_AT)?),
                _ => {}
            }
        }
        let start = offset?;
        let end = start.checked_add(length?)?;
        (start < end && end <= tiff.bytes.len()).then_some(start..end)
    }

    /// Where the images begin that `tiff`, an `APP2` payload after `MPF\0`,
    /// lists behind the first, counted from its own first byte. `None` when it
    /// lists nothing.
    #[must_use]
    pub fn appended_images(tiff: &[u8]) -> Option<Vec<u32>> {
        let tiff = Tiff::open(tiff)?;
        let ifd = tiff.usize_at(IFD0_AT)?;
        let mut entries = (0..tiff.entry_count(ifd)?).map_while(|index| entry_at(ifd, index));
        let entry = entries.find(|&entry| tiff.u16_at(entry) == Some(TAG_IMAGES))?;
        let len = tiff.usize_at(entry + COUNT_AT)?;
        let rows = tiff.usize_at(entry + VALUE_AT)?;
        let rows = tiff.bytes.get(rows..rows.checked_add(len)?)?;
        let rows = rows.as_chunks::<IMAGE_BYTES>().0.iter();
        let places = rows.filter_map(|row| tiff.first_u32(&row[IMAGE_PLACE_AT..]));
        // The first image is the one the index stands in, and its place is zero.
        Some(places.filter(|place| *place > 0).collect())
    }

    /// Reads what `tiff` records about the picture and the camera. Whatever is
    /// malformed, out of range or absent stays empty.
    #[must_use]
    pub fn metadata(tiff: &[u8]) -> Capture {
        let mut found = Capture::default();
        let Some(tiff) = Tiff::open(tiff) else {
            return found;
        };
        let (mut width, mut height) = (None, None);
        let mut next = tiff.usize_at(IFD0_AT);
        for _ in 0..MAX_IFDS {
            let Some(ifd) = next.take() else {
                break;
            };
            for index in 0..tiff.entry_count(ifd).unwrap_or(0) {
                let Some(entry) = entry_at(ifd, index) else {
                    break;
                };
                let Some(tag) = tiff.u16_at(entry) else {
                    break;
                };
                match tag {
                    TAG_MAKE => found.make = tiff.ascii_value(entry),
                    TAG_MODEL => found.model = tiff.ascii_value(entry),
                    TAG_DATETIME => found.modified = tiff.ascii_value(entry),
                    TAG_DATETIME_ORIGINAL => found.taken = tiff.ascii_value(entry),
                    TAG_PIXEL_WIDTH => width = tiff.integer_value(entry).or(width),
                    TAG_PIXEL_HEIGHT => height = tiff.integer_value(entry).or(height),
                    TAG_EXIF_IFD => next = tiff.usize_at(entry + VALUE_AT),
                    _ => {}
                }
            }
        }
        // A dimension pair is only meaningful whole.
        found.pixels = width
            .zip(height)
            .filter(|(width, height)| *width > 0 && *height > 0);
        found
    }

    /// Where the entry `index` of the IFD at `ifd` starts, after its count.
    fn entry_at(ifd: usize, index: usize) -> Option<usize> {
        index
            .checked_mul(ENTRY_BYTES)?
            .checked_add(2)?
            .checked_add(ifd)
    }

    /// A TIFF block, read in the byte order it declares.
    struct Tiff<'a> {
        bytes: &'a [u8],
        little_endian: bool,
    }

    impl<'a> Tiff<'a> {
        /// `None` when `bytes` does not begin as a TIFF block does.
        fn open(bytes: &'a [u8]) -> Option<Self> {
            let little_endian = match bytes.get(..2)? {
                b"II" => true,
                b"MM" => false,
                _ => return None,
            };
            let tiff = Self {
                bytes,
                little_endian,
            };
            (tiff.u16_at(2)? == TIFF_MAGIC).then_some(tiff)
        }

        /// How many entries the IFD at `ifd` declares.
        fn entry_count(&self, ifd: usize) -> Option<usize> {
            self.u16_at(ifd).map(usize::from)
        }

        /// Reads an entry's `ASCII` value, without the `NUL`s at its end. It
        /// goes into the manifest, so a value with anything unprintable in it
        /// is no value.
        fn ascii_value(&self, entry: usize) -> Option<String> {
            if self.u16_at(entry + TYPE_AT)? != TYPE_ASCII {
                return None;
            }
            let count = self.usize_at(entry + COUNT_AT)?;
            if count == 0 || count > MAX_TEXT_BYTES {
                return None;
            }
            let at = if count <= INLINE_VALUE_BYTES {
                entry + VALUE_AT
            } else {
                self.usize_at(entry + VALUE_AT)?
            };
            let raw = self.bytes.get(at..at.checked_add(count)?)?;
            let text = raw.split(|byte| *byte == 0).next().unwrap_or_default();
            if text.is_empty() || !text.iter().all(|byte| (0x20..0x7F).contains(byte)) {
                return None;
            }
            Some(String::from_utf8_lossy(text).into_owned())
        }

        /// Reads an entry's single `SHORT` or `LONG` value.
        fn integer_value(&self, entry: usize) -> Option<u32> {
            if self.u32_at(entry + COUNT_AT)? != 1 {
                return None;
            }
            match self.u16_at(entry + TYPE_AT)? {
                TYPE_SHORT => self.u16_at(entry + VALUE_AT).map(u32::from),
                TYPE_LONG => self.u32_at(entry + VALUE_AT),
                _ => None,
            }
        }

        fn usize_at(&self, at: usize) -> Option<usize> {
            usize::try_from(self.u32_at(at)?).ok()
        }

        fn u16_at(&self, at: usize) -> Option<u16> {
            let raw = *self.bytes.get(at..)?.first_chunk()?;
            Some(if self.little_endian {
                u16::from_le_bytes(raw)
            } else {
                u16::from_be_bytes(raw)
            })
        }

        fn u32_at(&self, at: usize) -> Option<u32> {
            self.first_u32(self.bytes.get(at..)?)
        }

        /// The number `bytes` begins with.
        fn first_u32(&self, bytes: &[u8]) -> Option<u32> {
            let raw = *bytes.first_chunk()?;
            Some(if self.little_endian {
                u32::from_le_bytes(raw)
            } else {
                u32::from_be_bytes(raw)
            })
        }
    }
}
