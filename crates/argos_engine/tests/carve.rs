//! The format validators, and what they read of an image's own description.
//!
//! That the images they accept come back byte for byte is in `pipeline.rs`.

use std::io::Cursor;

use argos_engine::carve::{Scratch, Verdict, jpeg};
use argos_engine::finding::ByteOffset;
use argos_engine::fixture::images::{Jpeg, exif_payload, png, truncated, with_u16_be, with_u32_be};

#[test]
fn validator_reports_the_exact_length_despite_trailing_garbage() {
    let image = Jpeg::new().build();
    let mut buffer = image.clone();
    buffer.extend_from_slice(&[0x11; 4096]);

    let verdict = jpeg::validate(
        &mut Cursor::new(&buffer),
        ByteOffset::new(0),
        buffer.len() as u64,
        &mut Scratch::new(),
    )
    .expect("in-memory validation");

    assert_eq!(
        verdict,
        Verdict::Complete {
            length: image.len() as u64,
            thumbnail: None,
        }
    );
}

#[test]
fn truncation_at_every_segment_boundary_is_corrupt_never_a_panic() {
    let jpeg_bytes = Jpeg::new().with_entropy_bytes(64).build();
    let png_bytes = png(8, 8);
    let mut scratch = Scratch::new();

    for (bytes, is_png) in [(&jpeg_bytes, false), (&png_bytes, true)] {
        for keep in 0..bytes.len() {
            let cut = truncated(bytes, keep);
            let verdict = if is_png {
                argos_engine::carve::png::validate(
                    &mut Cursor::new(&cut),
                    ByteOffset::new(0),
                    cut.len() as u64,
                    &mut scratch,
                )
            } else {
                jpeg::validate(
                    &mut Cursor::new(&cut),
                    ByteOffset::new(0),
                    cut.len() as u64,
                    &mut scratch,
                )
            }
            .expect("in-memory validation never raises I/O errors");
            assert!(
                matches!(verdict, Verdict::Corrupt { .. }),
                "a truncation at byte {keep} must be corrupt, not complete"
            );
        }
    }
}

#[test]
fn overflowed_length_fields_are_corrupt_never_a_hang_or_panic() {
    let mut scratch = Scratch::new();

    // JPEG: APP0 length field (bytes 4..6) claiming the u16 maximum.
    let jpeg_overflow = with_u16_be(&Jpeg::new().build(), 4, u16::MAX);
    let verdict = jpeg::validate(
        &mut Cursor::new(&jpeg_overflow),
        ByteOffset::new(0),
        jpeg_overflow.len() as u64,
        &mut scratch,
    )
    .expect("in-memory validation");
    assert!(matches!(verdict, Verdict::Corrupt { .. }));

    // PNG: IHDR chunk length field (bytes 8..12) claiming the spec maximum.
    let png_overflow = with_u32_be(&png(8, 8), 8, 0x7FFF_FFFF);
    let verdict = argos_engine::carve::png::validate(
        &mut Cursor::new(&png_overflow),
        ByteOffset::new(0),
        png_overflow.len() as u64,
        &mut scratch,
    )
    .expect("in-memory validation");
    assert!(matches!(verdict, Verdict::Corrupt { .. }));
}

#[test]
fn cyclic_exif_ifd_chain_terminates_without_a_thumbnail() {
    let thumb = Jpeg::new().with_entropy_bytes(64).build();
    let payload = exif_payload(&thumb, true);
    // The walker sees the TIFF bytes after the "Exif\0\0" prefix; a chain
    // whose IFD0 next-pointer cycles back to IFD0 must terminate with no
    // thumbnail, because IFD0 carries no thumbnail tags.
    assert_eq!(jpeg::exif::thumbnail(&payload[6..]), None);
}

// what a recovered image says about itself

#[test]
fn a_recovered_image_reports_the_camera_and_the_moment() {
    let jpeg = argos_engine::fixture::images::Jpeg::new()
        .with_capture(
            "NIKON CORPORATION",
            "NIKON D80",
            "2009:07:14 16:22:05",
            (3872, 2592),
        )
        .build();

    let found = jpeg::metadata(&jpeg);

    assert_eq!(found.make.as_deref(), Some("NIKON CORPORATION"));
    assert_eq!(found.model.as_deref(), Some("NIKON D80"));
    assert_eq!(found.taken.as_deref(), Some("2009:07:14 16:22:05"));
    assert_eq!(found.pixels, Some((3872, 2592)));
}

#[test]
fn a_photograph_that_lost_its_picture_still_says_when_it_was_taken() {
    // The reason this is read from the artifact rather than from a whole file:
    // the description sits ahead of the picture data, so it survives a frame
    // whose scan was overwritten — and a partial recovery is exactly the case
    // where a person most needs to know which photograph it was.
    let jpeg = argos_engine::fixture::images::Jpeg::new()
        .with_capture(
            "Canon",
            "Canon PowerShot A590",
            "2011:12:25 09:03:41",
            (3264, 2448),
        )
        .with_entropy_bytes(8192)
        .build();
    let prefix = argos_engine::fixture::images::truncated(&jpeg, jpeg.len() / 3);

    let found = jpeg::metadata(&prefix);

    assert_eq!(found.taken.as_deref(), Some("2011:12:25 09:03:41"));
    assert_eq!(found.model.as_deref(), Some("Canon PowerShot A590"));
}

#[test]
fn truncation_at_every_byte_of_a_described_image_never_panics() {
    let jpeg = argos_engine::fixture::images::Jpeg::new()
        .with_capture("Sony", "DSC-W180", "2010:01:01 00:00:00", (100, 200))
        .build();
    for keep in 0..jpeg.len().min(600) {
        let _ = jpeg::metadata(&jpeg[..keep]);
    }
}

#[test]
fn a_description_whose_offsets_point_outside_it_yields_nothing() {
    // Every offset in a TIFF header comes from the medium. One that points
    // past the payload must read as absent, never as whatever happens to sit
    // there (A-UNTRUSTED-ONDISK).
    let payload =
        argos_engine::fixture::images::exif_capture("Make", "Model", "2009:01:01 00:00:00", (4, 4));
    let overflowing = argos_engine::fixture::images::with_u32_be(&payload, 6 + 4, u32::MAX);

    assert!(jpeg::exif::metadata(&overflowing[6..]).is_empty());
    for at in 0..payload.len() {
        let _ = jpeg::exif::metadata(&payload[..at]);
    }
}

#[test]
fn a_cyclic_ifd_chain_terminates_without_a_description() {
    // IFD0 pointing at itself through the Exif-IFD tag: the walk is bounded by
    // a count, so it stops whatever the pointers say.
    let payload =
        argos_engine::fixture::images::exif_capture("Make", "Model", "2009:01:01 00:00:00", (4, 4));
    let mut cyclic = payload.clone();
    // The Exif-IFD pointer is the third IFD0 entry's value: 6 (Exif header)
    // + 8 (TIFF header) + 2 (count) + 2 * 12 (entries) + 8 (into the entry).
    let at = 6 + 8 + 2 + 24 + 8;
    cyclic[at..at + 4].copy_from_slice(&8_u32.to_le_bytes());

    let found = jpeg::exif::metadata(&cyclic[6..]);

    // It terminates; whatever it read is bounded and no loop occurred.
    assert!(found.taken.is_none(), "a cycle cannot reach the Exif IFD");
}
