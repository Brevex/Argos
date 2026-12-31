use std::io::{Cursor, Read, Seek};

use super::entropy::{self, ScanStop};
use super::{BrokenImage, ByteReader, Scratch, Verdict};
use crate::finding::{ByteOffset, ByteRange, Capture, Format, MediumError};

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
const DHP: u8 = 0xDE;
const EXP: u8 = 0xDF;
const APP1: u8 = 0xE1;
const APP2: u8 = 0xE2;
pub(super) const COM: u8 = 0xFE;

struct TiffSegment {
    marker: u8,
    header: &'static [u8],
}

const EXIF: TiffSegment = TiffSegment {
    marker: APP1,
    header: b"Exif\0\0",
};

const IMAGE_INDEX: TiffSegment = TiffSegment {
    marker: APP2,
    header: b"MPF\0",
};

pub(super) const fn is_frame(code: u8) -> bool {
    matches!(code, 0xC0..=0xCF) && !matches!(code, DHT | JPG | DAC)
}

pub(super) const fn has_segment(code: u8) -> bool {
    matches!(code, 0xC0..=0xCF | SOS..=COM)
}

pub(super) fn read_soi<R: Read + Seek>(bytes: &mut ByteReader<'_, R>) -> Result<bool, MediumError> {
    Ok(bytes.next()? == Some(0xFF) && bytes.next()? == Some(SOI))
}

pub(super) fn read_marker<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
) -> Result<Option<u8>, MediumError> {
    if bytes.next()? != Some(0xFF) {
        return Ok(None);
    }
    read_marker_code(bytes)
}

const MAX_FILL_BYTES: usize = 256;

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

fn read_payload_len<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
) -> Result<Option<u16>, MediumError> {
    let len = bytes
        .read_array()?
        .map(u16::from_be_bytes)
        .and_then(|len| len.checked_sub(2));
    Ok(len)
}

pub(super) fn skip_segment<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
) -> Result<bool, MediumError> {
    let len = read_payload_len(bytes)?;
    Ok(len.is_some_and(|len| bytes.skip(u64::from(len))))
}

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

pub(super) fn measure_header(bytes: &[u8], scratch: &mut Scratch) -> Option<(usize, u32)> {
    let src = &mut Cursor::new(bytes);
    let mut src = ByteReader::new(src, 0, bytes.len() as u64, &mut scratch.read_buffer);
    let payload = &mut scratch.payload;
    let mut width = None;
    while let Some(code) = read_marker(&mut src).ok()?
        && has_segment(code)
        && read_segment(&mut src, payload).ok()?
    {
        if code == SOS {
            return Some((usize::try_from(src.position()).ok()?, width?));
        }
        if is_frame(code) {
            let width_field = *payload.get(3..)?.first_chunk()?;
            width = Some(u16::from_be_bytes(width_field).into());
        }
    }
    None
}

pub(super) fn read_restart_interval<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
) -> Result<Option<u16>, MediumError> {
    match read_payload_len(bytes)? {
        Some(2) => Ok(bytes.read_array()?.map(u16::from_be_bytes)),
        _ => Ok(None),
    }
}

const MAX_PADDING_BYTES: u64 = 64;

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
            let limit = limit.min(scan.last_mcu_end.get().saturating_add(MAX_PADDING_BYTES));
            find_end_by_markers(src, scan.last_mcu_end, limit, restarts, scratch)?
        }
        ScanStop::Broke | ScanStop::Short | ScanStop::Long | ScanStop::StoppedByCaller => None,
    };
    Ok(match end {
        Some(end) => Verdict::Whole(end.get() - start.get()),
        None if scan.mcus_decoded > 0 => Verdict::Broken(BrokenImage {
            start,
            break_at: scan.end,
            decoded_end: scan.last_mcu_end,
            format: Format::Jpeg,
            declared_size: Some((scan.width, scan.height)),
            decoded_mcus: scan.mcus_decoded,
            required_mcus: scan.mcus_required,
        }),
        None => Verdict::NotAnImage,
    })
}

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
        let is_whole = match code {
            EOI => return Ok(Some(ByteOffset::new(bytes.position()))),
            DRI => {
                let interval = read_restart_interval(bytes)?;
                restart_interval = interval.unwrap_or(0);
                interval.is_some()
            }
            DHP | EXP => false,
            _ => has_segment(code) && skip_segment(bytes)?,
        };
        next = match code {
            _ if !is_whole => None,
            SOS => skip_scan(bytes, restart_interval)?,
            _ => read_marker(bytes)?,
        };
    }
    Ok(None)
}

fn skip_scan<R: Read + Seek>(
    bytes: &mut ByteReader<'_, R>,
    restart_interval: u16,
) -> Result<Option<u8>, MediumError> {
    let mut expected = None;
    while let Some(byte) = bytes.next()? {
        if byte != 0xFF {
            continue;
        }
        match read_marker_code(bytes)? {
            Some(0x00) => {}
            Some(code @ RST0..=RST7) => {
                if restart_interval == 0 || expected.is_some_and(|expected| code != expected) {
                    return Ok(None);
                }
                expected = Some(if code == RST7 { RST0 } else { code + 1 });
            }
            code => return Ok(code),
        }
    }
    Ok(None)
}

pub fn thumbnail<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<Option<ByteRange>, MediumError> {
    let mut bytes = ByteReader::new(src, start.get(), limit, &mut scratch.read_buffer);
    let stated = find_in_tiff(&mut bytes, &mut scratch.payload, &EXIF, |tiff, tiff_at| {
        let found = exif::thumbnail(tiff)?;
        let at = tiff_at.checked_add(found.start as u64)?;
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

pub fn appended_images<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<Vec<u64>, MediumError> {
    let mut bytes = ByteReader::new(src, start.get(), limit, &mut scratch.read_buffer);
    let payload = &mut scratch.payload;
    let listed = find_in_tiff(&mut bytes, payload, &IMAGE_INDEX, |tiff, tiff_at| {
        let index_at = tiff_at - start.get();
        let places = exif::appended_images(tiff)?
            .into_iter()
            .map(|place| index_at + u64::from(place))
            .collect();
        Some(places)
    })?;
    Ok(listed.unwrap_or_default())
}

#[must_use]
pub fn metadata(image: &[u8]) -> Capture {
    let scratch = &mut Scratch::new();
    let src = &mut Cursor::new(image);
    let mut bytes = ByteReader::new(src, 0, image.len() as u64, &mut scratch.read_buffer);
    let found = find_in_tiff(&mut bytes, &mut scratch.payload, &EXIF, |tiff, _| {
        let found = exif::metadata(tiff);
        (!found.is_empty()).then_some(found)
    });
    found.ok().flatten().unwrap_or_default()
}

fn find_in_tiff<R: Read + Seek, T>(
    bytes: &mut ByteReader<'_, R>,
    payload: &mut Vec<u8>,
    segment: &TiffSegment,
    read: impl Fn(&[u8], u64) -> Option<T>,
) -> Result<Option<T>, MediumError> {
    if !read_soi(bytes)? {
        return Ok(None);
    }
    while let Some(code) = read_marker(bytes)?
        && code != SOS
        && has_segment(code)
    {
        payload.clear();
        let is_whole = if code == segment.marker {
            read_segment(bytes, payload)?
        } else {
            skip_segment(bytes)?
        };
        if !is_whole {
            break;
        }
        if let Some(tiff) = payload.strip_prefix(segment.header)
            && let Some(found) = read(tiff, bytes.position() - tiff.len() as u64)
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

pub mod exif {
    use std::ops::Range;

    use crate::carve::starts_with_jpeg;
    use crate::finding::Capture;

    const TIFF_MAGIC: u16 = 42;

    const IFD0_AT: usize = 4;

    const TAG_THUMBNAIL_OFFSET: u16 = 0x0201;
    const TAG_THUMBNAIL_LENGTH: u16 = 0x0202;

    const TAG_MAKE: u16 = 0x010F;
    const TAG_MODEL: u16 = 0x0110;
    const TAG_DATETIME: u16 = 0x0132;

    const TAG_EXIF_IFD: u16 = 0x8769;

    const TAG_DATETIME_ORIGINAL: u16 = 0x9003;
    const TAG_PIXEL_WIDTH: u16 = 0xA002;
    const TAG_PIXEL_HEIGHT: u16 = 0xA003;

    const TAG_IMAGES: u16 = 0xB002;
    const IMAGE_BYTES: usize = 16;
    const IMAGE_PLACE_AT: usize = 8;

    const TYPE_ASCII: u16 = 2;
    const TYPE_SHORT: u16 = 3;
    const TYPE_LONG: u16 = 4;

    const ENTRY_BYTES: usize = 12;
    const TYPE_AT: usize = 2;
    const COUNT_AT: usize = 4;
    const VALUE_AT: usize = 8;

    const INLINE_VALUE_BYTES: usize = 4;

    const MAX_TEXT_BYTES: usize = 128;

    const MAX_IFDS: usize = 3;

    #[must_use]
    pub fn thumbnail(tiff: &[u8]) -> Option<Range<usize>> {
        let lies_at = |at: &usize| starts_with_jpeg(&tiff[*at..]);
        stated_thumbnail(tiff).or_else(|| Some((0..tiff.len()).find(lies_at)?..tiff.len()))
    }

    fn stated_thumbnail(tiff: &[u8]) -> Option<Range<usize>> {
        let tiff = Tiff::open(tiff)?;
        let ifd1 = tiff.next_ifd(tiff.usize_at(IFD0_AT)?)?;
        let (mut offset, mut length) = (None, None);
        for entry in tiff.entries(ifd1)? {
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

    #[must_use]
    pub fn appended_images(tiff: &[u8]) -> Option<Vec<u32>> {
        let tiff = Tiff::open(tiff)?;
        let ifd = tiff.usize_at(IFD0_AT)?;
        let is_index = |entry: &usize| tiff.u16_at(*entry) == Some(TAG_IMAGES);
        let entry = tiff.entries(ifd)?.find(is_index)?;
        let len = tiff.usize_at(entry + COUNT_AT)?;
        let start = tiff.usize_at(entry + VALUE_AT)?;
        let rows = tiff.bytes.get(start..start.checked_add(len)?)?;
        let places = rows
            .as_chunks::<IMAGE_BYTES>()
            .0
            .iter()
            .filter_map(|row| tiff.first_u32(&row[IMAGE_PLACE_AT..]))
            .filter(|place| *place > 0)
            .collect();
        Some(places)
    }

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
            for entry in tiff.entries(ifd).into_iter().flatten() {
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
        found.pixels = width
            .zip(height)
            .filter(|(width, height)| *width > 0 && *height > 0);
        found
    }

    fn entry_at(ifd: usize, index: usize) -> Option<usize> {
        index
            .checked_mul(ENTRY_BYTES)?
            .checked_add(2)?
            .checked_add(ifd)
    }

    struct Tiff<'a> {
        bytes: &'a [u8],
        little_endian: bool,
    }

    impl<'a> Tiff<'a> {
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

        fn entry_count(&self, ifd: usize) -> Option<usize> {
            self.u16_at(ifd).map(usize::from)
        }

        fn entries(&self, ifd: usize) -> Option<impl Iterator<Item = usize> + use<>> {
            let count = self.entry_count(ifd)?;
            Some((0..count).map_while(move |index| entry_at(ifd, index)))
        }

        fn next_ifd(&self, ifd: usize) -> Option<usize> {
            let pointer = entry_at(ifd, self.entry_count(ifd)?)?;
            self.usize_at(pointer).filter(|next| *next != 0)
        }

        fn ascii_value(&self, entry: usize) -> Option<String> {
            if self.u16_at(entry + TYPE_AT)? != TYPE_ASCII {
                return None;
            }
            let count = self.usize_at(entry + COUNT_AT)?;
            if count > MAX_TEXT_BYTES {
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
