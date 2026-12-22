//! The walk that validates a PNG (ISO 15948, RFC 2083).
//!
//! It goes through a candidate as signature, `IHDR`, chunks, `IEND`. The length
//! and the CRC of every chunk are checked, and so are the size and the colour
//! type of `IHDR`. The `IDAT` stream is inflated as it goes by and dropped, up
//! to a limit, so that no crafted stream can fill the memory. The first
//! violation is a [`Verdict::Corrupt`] with its position.

use std::io::{Read, Seek};

use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZFlush, MZStatus};

use super::{Bytes, PNG_SIGNATURE, Scratch, Verdict};
use crate::finding::{ByteOffset, MediumError};

/// Largest chunk the format allows. Source: ISO 15948 §5.3.
const MAX_CHUNK_BYTES: u32 = 0x7FFF_FFFF;

/// Largest width or height taken seriously. Panoramas of gigapixels stay under
/// 200,000 pixels on a side.
const MAX_DIMENSION: u32 = 1_000_000;

/// Most `IDAT` output inflated, more than any photograph decompresses to. It
/// bounds the time a crafted stream can take.
const MAX_DECOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;

/// Bytes of a chunk taken per step: one refill of the reader.
const PIECE_BYTES: usize = 64 * 1024;

/// Validates the PNG at `start`, reading at most `limit - start` bytes.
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
    let Scratch {
        stream,
        seg,
        inflate_out,
    } = scratch;
    let mut bytes = Bytes::new(src, start.get(), limit, stream);

    let corrupt = |at: u64| Verdict::Corrupt {
        at: ByteOffset::new(at),
        thumbnail: None,
    };

    if bytes.array()? != Some(PNG_SIGNATURE) {
        return Ok(corrupt(start.get()));
    }
    let Some(ihdr) = read_ihdr(&mut bytes)? else {
        return Ok(corrupt(bytes.pos()));
    };

    // Twice the size without interlacing covers the filter bytes that Adam7
    // adds.
    let Some(inflate_cap) = ihdr
        .raw_bytes()
        .and_then(|raw| raw.checked_mul(2))
        .map(|cap| cap.min(MAX_DECOMPRESSED_BYTES))
    else {
        return Ok(corrupt(bytes.pos()));
    };

    walk_chunks(&mut bytes, seg, inflate_out, inflate_cap, start)
}

/// Walks the chunk sequence after `IHDR` up to a validated `IEND`.
fn walk_chunks<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    seg: &mut Vec<u8>,
    inflate_out: &mut Vec<u8>,
    inflate_cap: u64,
    start: ByteOffset,
) -> Result<Verdict, MediumError> {
    let corrupt = |at: u64| Verdict::Corrupt {
        at: ByteOffset::new(at),
        thumbnail: None,
    };
    let mut inflater = InflateState::new_boxed(DataFormat::Zlib);
    inflate_out.resize(PIECE_BYTES, 0);
    let mut total_out = 0_u64;
    let mut stream_ended = false;
    let mut idat_seen = false;
    let mut idat_closed = false;

    loop {
        let Some(chunk) = read_chunk_header(bytes)? else {
            return Ok(corrupt(bytes.pos()));
        };
        if chunk.length > MAX_CHUNK_BYTES || !chunk.kind.iter().all(u8::is_ascii_alphabetic) {
            return Ok(corrupt(bytes.pos()));
        }
        let is_idat = &chunk.kind == b"IDAT";
        // IDAT chunks must be consecutive. Source: ISO 15948 §5.6.
        if is_idat && idat_closed {
            return Ok(corrupt(bytes.pos()));
        }
        if !is_idat && idat_seen {
            idat_closed = true;
        }
        idat_seen |= is_idat;

        let mut crc = crc32fast::Hasher::new();
        crc.update(&chunk.kind);
        let data_start = bytes.pos();
        let mut remaining = chunk.length as usize;
        while remaining > 0 {
            let take = remaining.min(PIECE_BYTES);
            seg.clear();
            let at = bytes.pos();
            if !bytes.read_into(seg, take)? {
                return Ok(corrupt(bytes.pos()));
            }
            crc.update(seg);
            if is_idat
                && let Err(consumed) = feed_inflater(
                    &mut inflater,
                    seg,
                    inflate_out,
                    &mut total_out,
                    &mut stream_ended,
                    inflate_cap,
                )
            {
                return Ok(corrupt(at + consumed as u64));
            }
            remaining -= take;
        }
        if !check_crc(bytes, crc)? {
            // A CRC cannot tell where in the chunk the damage is, so it may
            // begin with the data.
            return Ok(corrupt(data_start));
        }

        if &chunk.kind == b"IEND" {
            if chunk.length != 0 || !idat_seen || !stream_ended {
                return Ok(corrupt(bytes.pos()));
            }
            return Ok(Verdict::Complete {
                length: bytes.pos() - start.get(),
                thumbnail: None,
            });
        }
    }
}

/// A chunk's length and type, as read from the stream.
struct ChunkHeader {
    length: u32,
    kind: [u8; 4],
}

fn read_chunk_header<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
) -> Result<Option<ChunkHeader>, MediumError> {
    let (Some(length), Some(kind)) = (bytes.array()?, bytes.array()?) else {
        return Ok(None);
    };
    Ok(Some(ChunkHeader {
        length: u32::from_be_bytes(length),
        kind,
    }))
}

/// Inflates one piece of `IDAT` data and drops the output. On failure returns
/// the offset within the piece where it stopped.
fn feed_inflater(
    inflater: &mut InflateState,
    mut input: &[u8],
    out: &mut [u8],
    total_out: &mut u64,
    stream_ended: &mut bool,
    cap: u64,
) -> Result<(), usize> {
    let mut consumed_total = 0_usize;
    while !input.is_empty() {
        if *stream_ended {
            // Trailing garbage after the zlib stream inside IDAT.
            return Err(consumed_total);
        }
        let result = inflate(inflater, input, out, MZFlush::None);
        *total_out += result.bytes_written as u64;
        if *total_out > cap {
            return Err(consumed_total);
        }
        match result.status {
            Ok(MZStatus::StreamEnd) => *stream_ended = true,
            Ok(_) => {
                if result.bytes_consumed == 0 && result.bytes_written == 0 {
                    // No progress: corrupt stream state.
                    return Err(consumed_total);
                }
            }
            Err(_) => return Err(consumed_total),
        }
        consumed_total += result.bytes_consumed;
        input = &input[result.bytes_consumed..];
    }
    Ok(())
}

/// Pixel dimensions the `IHDR` declares, without validating the rest.
///
/// It costs thirty-three bytes, which lets a search spend its budget on frames
/// the size of photographs: a used disk holds two orders of magnitude more
/// icons and cache entries. `None` when the signature or the CRC of the `IHDR`
/// does not match.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub(super) fn header_dimensions<R: Read + Seek>(
    src: &mut R,
    start: ByteOffset,
    limit: u64,
    scratch: &mut Scratch,
) -> Result<Option<(u32, u32)>, MediumError> {
    let mut bytes = Bytes::new(src, start.get(), limit, &mut scratch.stream);
    if bytes.array()? != Some(PNG_SIGNATURE) {
        return Ok(None);
    }
    let ihdr = read_ihdr(&mut bytes)?;
    Ok(ihdr.map(|ihdr| (ihdr.width, ihdr.height)))
}

/// Reads the `IHDR` chunk, which must follow the signature. `None` when it is
/// anything else, declares an image the format does not allow, or does not
/// match its CRC.
fn read_ihdr<R: Read + Seek>(bytes: &mut Bytes<'_, R>) -> Result<Option<Ihdr>, MediumError> {
    match read_chunk_header(bytes)? {
        Some(ChunkHeader { length, kind }) if &kind == b"IHDR" && length == IHDR_BYTES => {}
        _ => return Ok(None),
    }
    let Some(payload) = bytes.array()? else {
        return Ok(None);
    };
    let Some(ihdr) = Ihdr::parse(payload) else {
        return Ok(None);
    };
    let mut crc = crc32fast::Hasher::new();
    crc.update(b"IHDR");
    crc.update(&payload);
    Ok(check_crc(bytes, crc)?.then_some(ihdr))
}

/// Reads the stored chunk CRC and compares it to the computed one.
fn check_crc<R: Read + Seek>(
    bytes: &mut Bytes<'_, R>,
    crc: crc32fast::Hasher,
) -> Result<bool, MediumError> {
    let stored = bytes.array()?.map(u32::from_be_bytes);
    Ok(stored == Some(crc.finalize()))
}

/// Length of the `IHDR` payload. Source: ISO 15948 §11.2.2.
const IHDR_BYTES: u32 = 13;

/// The `IHDR` fields the validator checks. Source: ISO 15948 §11.2.2.
struct Ihdr {
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
}

impl Ihdr {
    fn parse(payload: [u8; IHDR_BYTES as usize]) -> Option<Self> {
        let [
            w0,
            w1,
            w2,
            w3,
            h0,
            h1,
            h2,
            h3,
            bit_depth,
            color_type,
            compression,
            filter,
            interlace,
        ] = payload;
        let width = u32::from_be_bytes([w0, w1, w2, w3]);
        let height = u32::from_be_bytes([h0, h1, h2, h3]);

        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return None;
        }
        // Legal bit-depth/colour-type combinations. Source: ISO 15948 §11.2.2.
        let depth_ok = match color_type {
            0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
            2 | 4 | 6 => matches!(bit_depth, 8 | 16),
            3 => matches!(bit_depth, 1 | 2 | 4 | 8),
            _ => false,
        };
        if !depth_ok || compression != 0 || filter != 0 || interlace > 1 {
            return None;
        }
        Some(Self {
            width,
            height,
            bit_depth,
            color_type,
        })
    }

    /// Samples per pixel for the colour type. Source: ISO 15948 §6.1.
    fn channels(&self) -> u64 {
        match self.color_type {
            2 => 3,
            4 => 2,
            6 => 4,
            _ => 1,
        }
    }

    /// Size of the image decompressed: per row, one filter byte and the bits of
    /// the pixels rounded up to bytes.
    fn raw_bytes(&self) -> Option<u64> {
        let row_bits = u64::from(self.width)
            .checked_mul(self.channels())?
            .checked_mul(u64::from(self.bit_depth))?;
        let row_bytes = row_bits.div_ceil(8).checked_add(1)?;
        u64::from(self.height).checked_mul(row_bytes)
    }
}
