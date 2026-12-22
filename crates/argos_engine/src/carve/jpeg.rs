//! JPEG segments, and the walk that validates them (ITU-T T.81, Annex B).
//!
//! [`validate`] goes through a candidate as SOI, segments, SOS, picture data,
//! EOI. Every length is checked before use, the picture data has to escape its
//! `0xFF` and count its restart markers, and the first violation is a
//! [`Verdict::Corrupt`] with its position. A progressive JPEG, with several
//! scans, is valid.
//!
//! EXIF segments hold a thumbnail, which can outlive the image around it, and
//! what the camera wrote, which [`metadata`] reads. The grammar of segments is
//! written once, here, for every module that walks a header.

use std::io::{Cursor, Read, Seek};

use super::{Bytes, Scratch, Thumbnail, Verdict};
use crate::finding::{ByteOffset, Capture, MediumError};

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
pub(super) const COM: u8 = 0xFE;

/// How an `APP1` payload with EXIF in it begins. Source: EXIF 2.32 §4.7.2.
const EXIF_HEADER: [u8; 6] = *b"Exif\0\0";

/// Whether `code` opens a frame: `SOF0` to `SOF15`, except `DHT`, `JPG` and
/// `DAC`.
pub(super) const fn is_frame(code: u8) -> bool {
    matches!(code, 0xC0..=0xCF) && !matches!(code, DHT | JPG | DAC)
}

/// Reads the `SOI` every JPEG begins with.
pub(super) fn starts_image<R: Read + Seek>(bytes: &mut Bytes<'_, R>) -> Result<bool, MediumError> {
    Ok(bytes.next()? == Some(0xFF) && bytes.next()? == Some(SOI))
}

/// Reads the marker that must come next. `None` when something else does, or
/// when it is cut short.
pub(super) fn marker<R: Read + Seek>(bytes: &mut Bytes<'_, R>) -> Result<Option<u8>, MediumError> {
    if bytes.next()? != Some(0xFF) {
        return Ok(None);
    }
    marker_code(bytes)
}

/// The code of a marker whose first `0xFF` has been read. More of them may
/// follow as fill. Source: T.81 §B.1.1.2.
pub(super) fn marker_code<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
) -> Result<Option<u8>, MediumError> {
    loop {
        match bytes.next()? {
            Some(0xFF) => {}
            code => return Ok(code),
        }
    }
}

/// Reads a segment's length, which counts its own two bytes, and returns what
/// is left for the payload. Source: T.81 §B.1.1.4.
fn segment_len<R: Read + Seek>(bytes: &mut Bytes<'_, R>) -> Result<Option<u16>, MediumError> {
    let field = bytes.array()?.map(u16::from_be_bytes);
    Ok(field.and_then(|len| len.checked_sub(2)))
}

/// Skips a segment whose marker has been read; `false` when it is cut short.
pub(super) fn skip_segment<R: Read + Seek>(bytes: &mut Bytes<'_, R>) -> Result<bool, MediumError> {
    let len = segment_len(bytes)?;
    Ok(len.is_some_and(|len| bytes.skip(u64::from(len))))
}

/// Reads the payload of a segment whose marker has been read; `false` when it
/// is cut short. The length field bounds it at 65533 bytes.
pub(super) fn read_segment<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    payload: &mut Vec<u8>,
) -> Result<bool, MediumError> {
    payload.clear();
    match segment_len(bytes)? {
        Some(len) => bytes.read_into(payload, usize::from(len)),
        None => Ok(false),
    }
}

/// Validates the JPEG at `start`, reading at most `limit - start` bytes.
///
/// # Errors
///
/// Fails when `src` cannot be read. A violation of the format is a
/// [`Verdict::Corrupt`].
pub fn validate<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<Verdict, MediumError> {
    let Scratch { stream, seg, .. } = scratch;
    let mut bytes = Bytes::new(src, start.get(), limit, stream);
    let mut thumbnail = None;
    Ok(match walk(&mut bytes, limit, seg, &mut thumbnail)? {
        End::Eoi => Verdict::Complete {
            length: bytes.pos() - start.get(),
            thumbnail,
        },
        End::Broken(at) => Verdict::Corrupt {
            at: ByteOffset::new(at),
            thumbnail,
        },
    })
}

/// How a walk over the markers ended.
enum End {
    /// `EOI` reached; the image is complete.
    Eoi,
    /// The structure broke at this absolute offset.
    Broken(u64),
}

/// Walks a whole image, noting the first thumbnail its `APP1` segments locate.
fn walk<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    limit: u64,
    seg: &mut Vec<u8>,
    thumbnail: &mut Option<Thumbnail>,
) -> Result<End, MediumError> {
    let start = bytes.pos();
    if !starts_image(bytes)? {
        return Ok(End::Broken(start));
    }

    let mut restart_interval = 0_u16;
    let mut seen_frame = false;
    // A marker the entropy scan stopped at, which still needs handling.
    let mut pending = None;
    loop {
        let code = if let Some(code) = pending.take() {
            code
        } else {
            if bytes.next()? != Some(0xFF) {
                return Ok(End::Broken(bytes.pos().saturating_sub(1)));
            }
            let Some(code) = marker_code(bytes)? else {
                return Ok(End::Broken(bytes.pos()));
            };
            code
        };

        let whole = match code {
            SOS => {
                let whole = seen_frame && skip_segment(bytes)?;
                if whole {
                    match scan(bytes, restart_interval)? {
                        ScanEnd::Marker(EOI) => return Ok(End::Eoi),
                        ScanEnd::Marker(code) => pending = Some(code),
                        ScanEnd::Broken(at) => return Ok(End::Broken(at)),
                    }
                }
                whole
            }
            DRI => {
                let interval = match segment_len(bytes)? {
                    Some(2) => bytes.array()?,
                    _ => None,
                };
                restart_interval = interval.map_or(0, u16::from_be_bytes);
                interval.is_some()
            }
            APP1 => {
                let whole = read_segment(bytes, seg)?;
                if whole && thumbnail.is_none() {
                    *thumbnail = embedded(seg, bytes.pos() - seg.len() as u64, limit);
                }
                whole
            }
            _ if is_frame(code) => {
                seen_frame = true;
                skip_segment(bytes)?
            }
            // Tables, comments, application data and the JPEG extensions.
            DHT | JPG | DAC | DQT | DNL | 0xE0..=0xFD | COM => skip_segment(bytes)?,
            // No legal sequence of segments: the `0xFF` of this marker is where
            // it breaks.
            _ => return Ok(End::Broken(bytes.pos().saturating_sub(2))),
        };
        if !whole {
            return Ok(End::Broken(bytes.pos()));
        }
    }
}

/// How an entropy-coded scan ended.
enum ScanEnd {
    /// At a marker that is not part of it.
    Marker(u8),
    /// The stream broke at this absolute offset.
    Broken(u64),
}

/// Walks the picture data. An `0xFF` in it introduces stuffing, a restart
/// marker in order, a fill byte, or the marker that ends the scan.
fn scan<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    restart_interval: u16,
) -> Result<ScanEnd, MediumError> {
    let mut expected = RST0;
    loop {
        let code = match bytes.next()? {
            Some(0xFF) => marker_code(bytes)?,
            Some(_) => continue,
            None => None,
        };
        match code {
            None => return Ok(ScanEnd::Broken(bytes.pos())),
            Some(0x00) => {}
            Some(code @ RST0..=RST7) => {
                if restart_interval == 0 || code != expected {
                    // Point at the 0xFF that introduced the illegal marker.
                    return Ok(ScanEnd::Broken(bytes.pos().saturating_sub(2)));
                }
                // Restart markers cycle RST0..RST7. Source: T.81 §B.2.1.
                expected = if code == RST7 { RST0 } else { code + 1 };
            }
            Some(code) => return Ok(ScanEnd::Marker(code)),
        }
    }
}

/// Where the `APP1` payload that starts at `at` puts an EXIF thumbnail, or
/// `None` when that reaches past the candidate's limit.
fn embedded(payload: &[u8], at: u64, limit: u64) -> Option<Thumbnail> {
    let found = exif::thumbnail(payload.strip_prefix(&EXIF_HEADER)?)?;
    let offset = at
        .checked_add(EXIF_HEADER.len() as u64)?
        .checked_add(found.start as u64)?;
    let length = found.len() as u64;
    (offset.checked_add(length)? <= limit).then_some(Thumbnail {
        offset: ByteOffset::new(offset),
        length,
    })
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
    let mut bytes = Bytes::new(&mut src, 0, image.len() as u64, &mut stream);
    first_capture(&mut bytes, &mut seg).unwrap_or_default()
}

/// What the first `APP1` segment that records anything says.
fn first_capture<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    seg: &mut Vec<u8>,
) -> Result<Capture, MediumError> {
    let mut found = Capture::default();
    if !starts_image(bytes)? {
        return Ok(found);
    }
    while let Some(code) = marker(bytes)? {
        if matches!(code, SOS | EOI) || !read_segment(bytes, seg)? {
            break;
        }
        if code == APP1
            && let Some(tiff) = seg.strip_prefix(&EXIF_HEADER)
        {
            found = exif::metadata(tiff);
            if !found.is_empty() {
                break;
            }
        }
    }
    Ok(found)
}

pub mod exif {
    //! Minimal TIFF/IFD walker for EXIF blocks (EXIF 2.32 §4.6).
    //!
    //! Reads exactly enough of the TIFF structure inside a JPEG `APP1` payload
    //! to locate the thumbnail of IFD1, and to say what IFD0 and the Exif IFD
    //! record about the picture. All offsets come from the medium and are
    //! validated against the payload before use, and a walk visits a fixed
    //! number of IFDs, so a crafted chain cannot loop.

    use std::ops::Range;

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
    /// `None` for anything malformed, out of range or absent.
    #[must_use]
    pub fn thumbnail(tiff: &[u8]) -> Option<Range<usize>> {
        let tiff = Tiff::open(tiff)?;
        let ifd0 = tiff.offset(IFD0_AT)?;
        // The pointer to IFD1 stands where a further entry of IFD0 would.
        let ifd1 = tiff.offset(entry_at(ifd0, tiff.entries(ifd0)?)?)?;
        if ifd1 == 0 {
            return None;
        }
        let (mut offset, mut length) = (None, None);
        for index in 0..tiff.entries(ifd1)? {
            let entry = entry_at(ifd1, index)?;
            match tiff.u16(entry)? {
                TAG_THUMBNAIL_OFFSET => offset = Some(tiff.offset(entry + VALUE_AT)?),
                TAG_THUMBNAIL_LENGTH => length = Some(tiff.offset(entry + VALUE_AT)?),
                _ => {}
            }
        }
        let start = offset?;
        let end = start.checked_add(length?)?;
        (start < end && end <= tiff.bytes.len()).then_some(start..end)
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
        let mut next = tiff.offset(IFD0_AT);
        for _ in 0..MAX_IFDS {
            let Some(ifd) = next.take() else {
                break;
            };
            for index in 0..tiff.entries(ifd).unwrap_or(0) {
                let Some(entry) = entry_at(ifd, index) else {
                    break;
                };
                let Some(tag) = tiff.u16(entry) else {
                    break;
                };
                match tag {
                    TAG_MAKE => found.make = tiff.text(entry),
                    TAG_MODEL => found.model = tiff.text(entry),
                    TAG_DATETIME => found.modified = tiff.text(entry),
                    TAG_DATETIME_ORIGINAL => found.taken = tiff.text(entry),
                    TAG_PIXEL_WIDTH => width = tiff.number(entry).or(width),
                    TAG_PIXEL_HEIGHT => height = tiff.number(entry).or(height),
                    TAG_EXIF_IFD => next = tiff.offset(entry + VALUE_AT),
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
            (tiff.u16(2)? == TIFF_MAGIC).then_some(tiff)
        }

        /// How many entries the IFD at `ifd` declares.
        fn entries(&self, ifd: usize) -> Option<usize> {
            self.u16(ifd).map(usize::from)
        }

        /// Reads an entry's `ASCII` value, without the `NUL`s at its end. It
        /// goes into the manifest, so a value with anything unprintable in it
        /// is no value.
        fn text(&self, entry: usize) -> Option<String> {
            if self.u16(entry + TYPE_AT)? != TYPE_ASCII {
                return None;
            }
            let count = self.offset(entry + COUNT_AT)?;
            if count == 0 || count > MAX_TEXT_BYTES {
                return None;
            }
            let at = if count <= INLINE_VALUE_BYTES {
                entry + VALUE_AT
            } else {
                self.offset(entry + VALUE_AT)?
            };
            let raw = self.bytes.get(at..at.checked_add(count)?)?;
            let text = raw.split(|byte| *byte == 0).next().unwrap_or_default();
            if text.is_empty() || !text.iter().all(|byte| (0x20..0x7F).contains(byte)) {
                return None;
            }
            Some(String::from_utf8_lossy(text).into_owned())
        }

        /// Reads an entry's single `SHORT` or `LONG` value.
        fn number(&self, entry: usize) -> Option<u32> {
            if self.u32(entry + COUNT_AT)? != 1 {
                return None;
            }
            match self.u16(entry + TYPE_AT)? {
                TYPE_SHORT => self.u16(entry + VALUE_AT).map(u32::from),
                TYPE_LONG => self.u32(entry + VALUE_AT),
                _ => None,
            }
        }

        fn offset(&self, at: usize) -> Option<usize> {
            usize::try_from(self.u32(at)?).ok()
        }

        fn u16(&self, at: usize) -> Option<u16> {
            let raw = *self.bytes.get(at..)?.first_chunk()?;
            Some(if self.little_endian {
                u16::from_le_bytes(raw)
            } else {
                u16::from_be_bytes(raw)
            })
        }

        fn u32(&self, at: usize) -> Option<u32> {
            let raw = *self.bytes.get(at..)?.first_chunk()?;
            Some(if self.little_endian {
                u32::from_le_bytes(raw)
            } else {
                u32::from_be_bytes(raw)
            })
        }
    }
}
