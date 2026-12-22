//! Grafting a surviving header onto fragments that have none.
//!
//! The sweep's contract is narrow and its failure mode is bad: a graft that
//! decodes is not evidence a file was there, so what these assert is that it
//! enters only where a decoder's state is known and reports what it produces
//! as the floor tier it is.

use std::collections::HashSet;
use std::io::Cursor;

use argos_engine::carve::decode::decode_rgba;
use argos_engine::carve::graft::{self, Grafted, Reference};
use argos_engine::finding::{ByteOffset, ByteRange, Confidence, Format};
use argos_engine::fixture::images::{Disk, photo_jpeg, photo_jpeg_with_restarts};

/// Restart interval the fixtures use.
const INTERVAL: u16 = 2;

/// A photograph with its header and first half removed, planted in noise.
fn orphan_disk(photo: &[u8], reference: &Reference, at: usize, len: usize) -> Vec<u8> {
    let scan_start = reference.prefix().len();
    let orphan = &photo[scan_start + (photo.len() - scan_start) / 2..photo.len() - 2];
    Disk::noisy(len, 0x0A0F_0000_0000_0001)
        .with(at, orphan)
        .into_bytes()
}

/// Sweeps all of `disk`: how many runs were entered, and what they decoded to.
fn sweep(disk: &[u8], reference: &Reference) -> (usize, Vec<Grafted>) {
    let mut found = Vec::new();
    let entered = graft::sweep(
        &mut Cursor::new(disk),
        ByteRange::new(ByteOffset::new(0), disk.len() as u64),
        reference,
        |grafted| found.push(grafted),
        &|| false,
    );
    (entered, found)
}

#[test]
fn a_headerless_fragment_is_recovered_as_pixels_at_the_floor_tier() {
    // The capability: bytes from the middle of a photograph, with no header
    // anywhere on the medium, decoded by lending them a sibling's.
    let photo = photo_jpeg_with_restarts(1024, 768, 0x0A0F_0000_0000_0002, INTERVAL);
    let reference = Reference::read(&photo).expect("a fixture photo is a usable reference");
    let disk = orphan_disk(&photo, &reference, 1 << 20, 4 << 20);

    let (entered, found) = sweep(&disk, &reference);

    assert!(entered > 0, "the planted orphan must be entered");
    assert!(
        !found.is_empty(),
        "an orphan entered at a restart marker must decode to a picture"
    );
    for grafted in &found {
        assert_eq!(
            grafted.confidence,
            Confidence::Grafted,
            "the container is this tool's, so the tier is the floor and never rises"
        );
        assert_eq!(
            grafted.dimensions,
            (1024, 768),
            "the frame is the reference's, which is the fact that makes it not a file"
        );
        let pixels = decode_rgba(Format::Jpeg, &grafted.bytes).expect("a graft must decode");
        let shades: HashSet<_> = pixels.rgba().as_chunks::<4>().0.iter().collect();
        assert!(
            shades.len() > 64,
            "a decoded orphan must carry picture, not {} flat colours",
            shades.len()
        );
    }
}

#[test]
fn a_medium_with_no_entropy_data_yields_nothing() {
    // Noise classifies as high entropy, not as a JPEG scan, and high entropy
    // is not offered: entering it would draw a frame the decoder happens to
    // accept out of bytes that were never a picture.
    let disk = Disk::noisy(2 << 20, 0x0A0F_0000_0000_0003).into_bytes();
    let photo = photo_jpeg_with_restarts(128, 96, 0x0A0F_0000_0000_0004, INTERVAL);
    let reference = Reference::read(&photo).expect("reference");

    let (_, found) = sweep(&disk, &reference);
    assert!(
        found.is_empty(),
        "noise must not be grafted into a picture: {} produced",
        found.len()
    );
}

#[test]
fn a_fragment_with_no_restart_marker_is_not_entered() {
    // The bound on the technique. Without a restart marker there is no offset
    // at which the decoder's predictors are known, and none can be invented.
    let photo = photo_jpeg(1024, 768, 0x0A0F_0000_0000_0005);
    let reference = Reference::read(&photo).expect("reference");
    let disk = orphan_disk(&photo, &reference, 1 << 20, 4 << 20);

    let (_, found) = sweep(&disk, &reference);
    assert!(
        found.is_empty(),
        "a photograph encoded without DRI offers no re-entry point"
    );
}

#[test]
fn a_cancelled_sweep_keeps_what_it_found_and_reads_no_further() {
    // Two windows, each with the orphan in it, and a stop between them: a
    // sweep of a disk is hours, and nobody waits for the end of one they
    // stopped.
    let photo = photo_jpeg_with_restarts(1024, 768, 0x0A0F_0000_0000_0002, INTERVAL);
    let reference = Reference::read(&photo).expect("reference");
    let window = orphan_disk(&photo, &reference, 1 << 20, 4 << 20);
    let disk = window.repeat(2);
    let (_, whole) = sweep(&disk, &reference);

    let found = std::cell::RefCell::new(Vec::new());
    graft::sweep(
        &mut Cursor::new(&disk),
        ByteRange::new(ByteOffset::new(0), disk.len() as u64),
        &reference,
        |grafted| found.borrow_mut().push(grafted.at),
        &|| !found.borrow().is_empty(),
    );

    let found = found.into_inner();
    assert!(!found.is_empty(), "the first window holds a fragment");
    assert_eq!(found.len() * 2, whole.len(), "the second was not read");
}

#[test]
fn the_grafted_tier_is_the_floor_of_the_ladder() {
    // Stated as a test because the ladder is the recovery model: a graft must
    // never sort above an artifact whose bytes lay on the medium as reported.
    assert!(Confidence::Grafted < Confidence::PartialOrThumbnail);
    assert!(Confidence::Grafted < Confidence::FsMetadata);
    assert_eq!(Confidence::Grafted.to_string(), "grafted");
}
