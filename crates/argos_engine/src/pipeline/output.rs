//! Stages F and H: merging, hashing and writing what the stages found.
//!
//! The last thing a finding passes through: its bytes are read off the medium,
//! hashed, measured, and handed to the sink with that hash.
//!
//! An artifact that fits in memory is read **once** and everything below works
//! from that buffer, so the digest recorded and the bytes stored are the same
//! bytes by construction rather than by comparing two reads of them. One that
//! does not fit is read twice, and the second read must repeat the first,
//! which is what [`ScanError::unstable_medium`] reports when it does not.
//!
//! What describes an artifact — its preview, its label — is worked out on a
//! thread of its own, from bytes the sink has already taken, and comes back as
//! an [`Annotation`]. No decision here reads one (`A-TRIAGE-NOT-VERDICT`).

use std::collections::HashSet;
use std::io::{self, Cursor, Read, Seek};
use std::{mem, thread};

use crossbeam_channel::{Receiver, Sender};
use sha2::{Digest as _, Sha256};

use super::Run;
use crate::ScanError;
use crate::carve::decode::{self, MAX_DECODE_BYTES};
use crate::carve::jpeg;
use crate::carve::reassemble::Assembled;
use crate::finding::{
    self, Artifact, ArtifactSink, Capture, Digest, Finding, Format, PixelImage, Stage,
    clears_floor, over_white,
};
use crate::manifest::TriageRun;
use crate::session::{ProgressSink, ScanConfig, ScanEvent, ScanReport, Unit};
use crate::triage::{self, Annotation, Evidence, Groups, RULES_VERSION};

/// Largest artifact the read buffer keeps its capacity for between findings.
///
/// A whole-disk recovery is overwhelmingly small artifacts with the occasional
/// large one, and holding the largest one's capacity for the rest of the run
/// would leave tens of megabytes resident to serve a few kilobytes at a time
/// (`M-SHRINK-TO-FIT`).
const KEEP_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Bytes read per step when hashing an artifact too large to hold.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Merges the findings, hashes them in medium order and hands the
    /// survivors to `sink`.
    ///
    /// Sequential on purpose: the order artifacts reach the sink is the order
    /// they appear in the manifest, and that order must not depend on how many
    /// workers the machine had.
    pub(super) fn write<S: ArtifactSink>(&mut self, sink: &mut S) -> Result<(), ScanError> {
        let mut findings = mem::take(&mut self.findings);
        self.report.coverage.dropped_unreadable =
            finding::consolidate(&mut findings, &self.report.unreadable);

        // Cancelling means "stop searching and write what you have": on a large
        // medium the findings are hours of reading, and a stop aimed at the
        // search must not take them with it. Stopping the writing as well takes
        // a second request, made while the writing is what is running — which
        // is why this is a count read on entry rather than a flag.
        let asked_before = self.control.stops_requested();
        // Every finding costs a read of its extents whatever becomes of it, so
        // progress counts findings disposed of rather than findings stored. A
        // bar that counted the stored ones would rest short of the end on a run
        // that did everything it could.
        let total = findings
            .iter()
            .fold(0_u64, |sum, finding| sum.saturating_add(finding.length()));
        self.progress.emit(ScanEvent::StageStarted {
            stage: Stage::Report,
            unit: Unit::Bytes,
            total,
        });

        let config = self.config;
        thread::scope(|scope| {
            // One artifact waiting beside the one being looked at keeps the
            // thread busy, and bounds what is held in memory for it
            // (`A-BOUNDED-ALLOC`).
            let (jobs, queue) = crossbeam_channel::bounded(1);
            let (out, described) = crossbeam_channel::unbounded();
            let wanted = config.previews || config.triage;
            if wanted {
                scope.spawn(move || describe(&queue, &out, config));
            }
            let mut writer = Writer {
                view: &mut self.views[0],
                sink,
                progress: self.progress,
                report: &mut self.report,
                min_long_side: config.min_long_side,
                jobs: wanted.then_some(jobs),
                described,
                seen: HashSet::with_capacity(findings.len()),
                whole: Vec::new(),
                spare: Vec::new(),
                stored_bytes: 0,
                evidence: Vec::new(),
            };
            let mut done = 0_u64;
            for finding in &findings {
                // Between two artifacts, which is the only place this stage can
                // stop without leaving a half-written file.
                self.control.wait_while_paused(self.progress);
                if self.control.stops_requested() > asked_before {
                    break;
                }
                writer.dispose(finding)?;
                done = done.saturating_add(finding.length());
                self.progress.emit(ScanEvent::StageProgress {
                    stage: Stage::Report,
                    unit: Unit::Bytes,
                    done,
                    total,
                });
            }
            writer.finish();
            Ok(())
        })?;

        if config.triage {
            let rows = &self.report.annotations;
            let scored = rows.iter().filter(|row| row.score.is_some()).count();
            let unscored = rows.len() - scored;
            self.report.triage = TriageRun::scored(RULES_VERSION, scored as u64, unscored as u64);
        }
        self.progress.emit(ScanEvent::StageFinished {
            stage: Stage::Report,
            findings: self.report.artifacts,
        });
        Ok(())
    }
}

/// What the writing stage carries from one finding to the next.
struct Writer<'a, V, S> {
    view: &'a mut V,
    sink: &'a mut S,
    progress: &'a dyn ProgressSink,
    report: &'a mut ScanReport,
    min_long_side: u32,
    /// Stored artifacts on their way to be described, when anything is wanted
    /// of them.
    jobs: Option<Sender<Described>>,
    /// The same artifacts, coming back.
    described: Receiver<Described>,
    /// Digests already stored, so one file recovered twice is stored once.
    seen: HashSet<Digest>,
    /// One whole artifact, read once and used for the digest, the measurement
    /// and the bytes handed to the sink.
    whole: Vec<u8>,
    /// Buffers to be `whole` again, once what they held has been described.
    spare: Vec<Vec<u8>>,
    /// Bytes handed to the sink so far.
    stored_bytes: u64,
    /// Where each stored artifact starts and what is known about it, one per
    /// row of the report's annotations.
    evidence: Vec<(u64, Evidence)>,
}

impl<V: Read + Seek, S: ArtifactSink> Writer<'_, V, S> {
    /// Settles one finding: stores it, records it unwritten, or drops it, and
    /// counts which of those it was.
    ///
    /// The error cases are a sink that refused and a medium that changed
    /// underneath the run; both end the scan.
    fn dispose(&mut self, finding: &Finding) -> Result<(), ScanError> {
        let length = finding.length();
        // Which of the two shapes this artifact takes. Both are bounded by a
        // constant of this engine's own, never by a length the medium stated
        // (`A-BOUNDED-ALLOC`).
        let held = usize::try_from(length)
            .ok()
            .filter(|length| *length <= MAX_DECODE_BYTES);
        let bytes = Assembled::new(self.view, &finding.extents);
        let digest = match held {
            Some(length) => read_whole(bytes, length, &mut self.whole),
            None => digest_of(bytes, length),
        };
        let coverage = &mut self.report.coverage;
        let Some(sha256) = digest else {
            // The bytes this finding claims cannot be read back. It is not
            // reported, and nothing is invented in its place.
            coverage.unrecoverable += 1;
            return Ok(());
        };
        if !self.seen.insert(sha256) {
            coverage.duplicates += 1;
            return Ok(());
        }

        // Both answers come from the header: the frame declares its own size,
        // and the metadata walk stops at the start of the scan. Past the decode
        // bound no header is read, so nothing is claimed about the picture.
        let (pixels, capture) = if held.is_some() {
            let pixels = decode::dimensions(finding.format, &self.whole);
            (pixels, jpeg::metadata(&self.whole))
        } else {
            (None, Capture::default())
        };
        let artifact = Artifact {
            finding,
            sha256,
            pixels,
            capture: &capture,
        };
        // Settled before anything is written, and from the frame header alone.
        // What is not written is recorded with its dimensions and extents, so
        // the manifest describes the medium whole and a rerun with a lower
        // floor finds the bytes exactly.
        if !clears_floor(pixels, self.min_long_side) {
            self.sink.omit(&artifact).map_err(ScanError::sink)?;
            coverage.omitted_assets += 1;
            return Ok(());
        }

        if held.is_some() {
            // The sink is handed the very bytes the digest was taken over, so
            // there is no window between the two for the medium to answer
            // differently.
            self.sink
                .accept(&artifact, &mut Cursor::new(&self.whole))
                .map_err(ScanError::sink)?;
        } else {
            let mut again = Repeat {
                inner: Assembled::new(self.view, &finding.extents),
                hasher: Sha256::new(),
                expected: sha256,
                differed: false,
            };
            let taken = self.sink.accept(&artifact, &mut again);
            // Nothing recovered from a medium that answers differently can be
            // trusted, so the run stops rather than record a hash that does not
            // describe the stored bytes.
            if again.differed || (taken.is_ok() && !again.matches()) {
                return Err(ScanError::unstable_medium(finding.start()));
            }
            taken.map_err(ScanError::sink)?;
        }

        let at = self.report.annotations.len();
        self.report.annotations.push(Annotation::new(sha256));
        self.evidence
            .push((finding.start().get(), Evidence::measured(pixels, &capture)));
        if held.is_some() {
            self.send(at, finding.format);
        }

        self.report.artifacts += 1;
        self.stored_bytes = self.stored_bytes.saturating_add(length);
        self.progress.emit(ScanEvent::ArtifactStored {
            artifacts: self.report.artifacts,
            bytes: self.stored_bytes,
        });
        Ok(())
    }

    /// Sends the artifact just stored to be described, with the buffer that
    /// holds it, and takes in whatever has come back meanwhile.
    fn send(&mut self, at: usize, format: Format) {
        let Some(jobs) = &self.jobs else { return };
        let job = Described {
            at,
            row: self.report.annotations[at],
            format,
            bytes: mem::replace(&mut self.whole, self.spare.pop().unwrap_or_default()),
            preview: None,
        };
        // A thread that is gone panicked, and the scope that owns it says so.
        let _ = jobs.send(job);
        while let Ok(described) = self.described.try_recv() {
            self.take_in(described);
        }
    }

    /// Records what the pixels of one artifact said, and stores its preview.
    fn take_in(&mut self, described: Described) {
        self.report.annotations[described.at] = described.row;
        self.spare.push(described.bytes);
        if let Some(jpeg) = described.preview {
            match self.sink.preview(described.row.sha256, &jpeg) {
                Ok(()) => self.report.previews_written += 1,
                // The artifact is stored, hashed and recorded already. A full
                // output directory costs its thumbnail and nothing else, and
                // the count is what says so.
                Err(_) => self.report.previews_failed += 1,
            }
        }
    }

    /// Waits for what is still being described, then places every artifact by
    /// the evidence about it — which includes the artifacts around it, and so
    /// is only known once they have all been written.
    fn finish(mut self) {
        if self.jobs.take().is_some() {
            while let Ok(described) = self.described.recv() {
                self.take_in(described);
            }
        }
        triage::count_neighbours(&mut self.evidence);
        for (row, (_, evidence)) in self.report.annotations.iter_mut().zip(&self.evidence) {
            row.same_size_neighbours = evidence.same_size_neighbours;
            row.standing = triage::standing(evidence);
        }
    }
}

/// Reads all of `bytes` into `buf` and returns their digest.
///
/// `None` when the medium refuses part of them or holds a different number
/// than `length` — in both cases the finding describes something that is not
/// there.
fn read_whole(mut bytes: impl Read, length: usize, buf: &mut Vec<u8>) -> Option<Digest> {
    buf.clear();
    // One large artifact leaves a large buffer behind it. Hand the capacity
    // back before the next finding, unless that one needs it too.
    buf.shrink_to(KEEP_BUFFER_BYTES.max(length));
    buf.reserve(length);
    bytes.read_to_end(buf).ok()?;
    (buf.len() == length).then(|| Digest::new(Sha256::digest(&*buf).into()))
}

/// The digest of `bytes`, on the same terms, without holding them.
fn digest_of(mut bytes: impl Read, length: u64) -> Option<Digest> {
    let mut chunk = vec![0_u8; STREAM_CHUNK_BYTES];
    let mut hasher = Sha256::new();
    let mut total = 0_u64;
    loop {
        let read = bytes.read(&mut chunk).ok()?;
        if read == 0 {
            return (total == length).then(|| Digest::new(hasher.finalize().into()));
        }
        hasher.update(&chunk[..read]);
        total += read as u64;
    }
}

/// The second read of an artifact too large to hold, which has to give the
/// bytes the first one did.
///
/// It fails rather than end on other bytes, so a sink that stores what it reads
/// never keeps a file the digest does not describe.
struct Repeat<R> {
    inner: R,
    hasher: Sha256,
    expected: Digest,
    /// Whether the bytes ended without being the ones expected.
    differed: bool,
}

impl<R> Repeat<R> {
    fn matches(&self) -> bool {
        Digest::new(self.hasher.clone().finalize().into()) == self.expected
    }
}

impl<R: Read> Read for Repeat<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.hasher.update(&buf[..read]);
        if read == 0 && !buf.is_empty() && !self.matches() {
            self.differed = true;
            return Err(io::Error::other(
                "the medium returned different bytes the second time",
            ));
        }
        Ok(read)
    }
}

/// One stored artifact, on its way to be described and back.
struct Described {
    /// Its row in the report's annotations, by position and as it stands.
    at: usize,
    row: Annotation,
    format: Format,
    /// The bytes it was stored from.
    bytes: Vec<u8>,
    /// Its preview, encoded, once rendered.
    preview: Option<Vec<u8>>,
}

/// Looks at each stored artifact, for its preview and for its label.
///
/// Both want the picture decoded, which is most of what either costs, so they
/// share one decode of the bytes the writing stage already held. An artifact
/// whose pixels will not come back goes back as it came: it is still an
/// artifact, and the manifest says it was not scored.
fn describe(queue: &Receiver<Described>, out: &Sender<Described>, config: &ScanConfig) {
    let mut groups = Groups::default();
    for mut artifact in queue {
        if let Some(image) = decode::decode_rgba(artifact.format, &artifact.bytes) {
            if config.previews {
                artifact.preview = encode_preview(&image);
            }
            if config.triage {
                groups.describe(&mut artifact.row, &image);
            }
        }
        if out.send(artifact).is_err() {
            return;
        }
    }
}

/// Longest edge of a preview, in pixels.
///
/// Large enough to recognise a photograph in a gallery, small enough that a
/// directory of thousands costs less than one recovered image.
const MAX_EDGE: u32 = 256;

/// JPEG quality of a preview. Previews are looked at, never analysed, and past
/// this the extra bytes stop being visible at this size.
const QUALITY: u8 = 80;

/// Channels in the encoder's input.
const RGB_CHANNELS: usize = 3;

/// A downscaled JPEG of `image`, or `None` when it has no pixels to show.
///
/// Transparency is composited over white, so an icon with an alpha channel
/// looks in a gallery the way it looks in a file manager rather than as a
/// black square.
fn encode_preview(image: &PixelImage) -> Option<Vec<u8>> {
    let (width, height) = (image.width(), image.height());
    let (target_width, target_height) = fit(width, height)?;

    let mut rgb = vec![
        0_u8;
        usize::try_from(target_width)
            .ok()?
            .checked_mul(usize::try_from(target_height).ok()?)?
            .checked_mul(RGB_CHANNELS)?
    ];
    resample(image, target_width, target_height, &mut rgb);

    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, QUALITY)
        .encode(
            &rgb,
            u16::try_from(target_width).ok()?,
            u16::try_from(target_height).ok()?,
            jpeg_encoder::ColorType::Rgb,
        )
        .ok()?;
    Some(out)
}

/// The preview's dimensions: `width`×`height` scaled to fit [`MAX_EDGE`],
/// never enlarged, never collapsed to zero.
///
/// `None` for an image with no pixels — there is nothing to show, and the
/// division below would have no defined answer.
fn fit(width: u32, height: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let longest = width.max(height);
    if longest <= MAX_EDGE {
        return Some((width, height));
    }
    // In `u64`: the products below exceed `u32` for any image wider than
    // 16 megapixels on one edge, and the medium decides these numbers
    // (A-UNTRUSTED-ONDISK).
    let scale = |edge: u32| -> u32 {
        let scaled = u64::from(edge) * u64::from(MAX_EDGE) / u64::from(longest);
        u32::try_from(scaled).unwrap_or(MAX_EDGE).max(1)
    };
    Some((scale(width), scale(height)))
}

/// Averages each target pixel over the source box it covers.
///
/// Box sampling rather than point sampling: a photograph point-sampled to a
/// sixteenth of its width aliases into something that can look like a
/// synthetic asset, and a preview that misrepresents what was recovered is
/// worse than no preview.
fn resample(image: &PixelImage, target_width: u32, target_height: u32, out: &mut [u8]) {
    let (width, height) = (image.width(), image.height());
    let pixels = image.rgba();
    let stride = usize::try_from(width).unwrap_or(0) * PixelImage::BYTES_PER_PIXEL;

    for ty in 0..target_height {
        let (top, bottom) = box_edges(ty, target_height, height);
        for tx in 0..target_width {
            let (left, right) = box_edges(tx, target_width, width);

            let (mut red, mut green, mut blue, mut count) = (0_u64, 0_u64, 0_u64, 0_u64);
            for y in top..bottom {
                let row = usize::try_from(y).unwrap_or(0) * stride;
                for x in left..right {
                    let at = row + usize::try_from(x).unwrap_or(0) * PixelImage::BYTES_PER_PIXEL;
                    let Some(pixel) = pixels.get(at..).and_then(|rest| rest.first_chunk()) else {
                        continue;
                    };
                    let shown = over_white(*pixel);
                    red += u64::from(shown[0]);
                    green += u64::from(shown[1]);
                    blue += u64::from(shown[2]);
                    count += 1;
                }
            }

            let at = (usize::try_from(ty).unwrap_or(0)
                * usize::try_from(target_width).unwrap_or(0)
                + usize::try_from(tx).unwrap_or(0))
                * RGB_CHANNELS;
            let Some(target) = out.get_mut(at..at + RGB_CHANNELS) else {
                continue;
            };
            // A box with no samples cannot happen — `box_edges` never returns
            // an empty span — but a preview must not panic over a thumbnail.
            let mean = |sum: u64| u8::try_from(sum / count.max(1)).unwrap_or(u8::MAX);
            target[0] = mean(red);
            target[1] = mean(green);
            target[2] = mean(blue);
        }
    }
}

/// The half-open source span target index `at` of `target_len` covers in a
/// source of `source_len` pixels. Never empty, never past the source.
fn box_edges(at: u32, target_len: u32, source_len: u32) -> (u32, u32) {
    let span = |index: u64| -> u32 {
        let scaled = index * u64::from(source_len) / u64::from(target_len.max(1));
        u32::try_from(scaled).unwrap_or(source_len).min(source_len)
    };
    let start = span(u64::from(at));
    let end = span(u64::from(at) + 1)
        .max(start.saturating_add(1))
        .min(source_len);
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::{MAX_EDGE, encode_preview, fit};
    use crate::finding::PixelImage;

    fn solid(width: u32, height: u32, rgba: [u8; 4]) -> PixelImage {
        let count = (width as usize) * (height as usize);
        PixelImage::new(width, height, rgba.repeat(count))
    }

    #[test]
    fn a_preview_never_enlarges_a_small_image() {
        // Upscaling a 32×32 icon to 256 would put more pixels in the preview
        // than the artifact has, which says something false about it.
        assert_eq!(fit(32, 32), Some((32, 32)));
        assert_eq!(fit(MAX_EDGE, MAX_EDGE), Some((MAX_EDGE, MAX_EDGE)));
    }

    #[test]
    fn a_large_image_keeps_its_aspect_ratio() {
        assert_eq!(fit(4000, 3000), Some((256, 192)));
        assert_eq!(fit(3000, 4000), Some((192, 256)));
        // An extreme panorama still has a visible edge rather than none.
        let (width, height) = fit(100_000, 10).expect("a panorama has pixels");
        assert_eq!(width, MAX_EDGE);
        assert!(height >= 1, "an edge must not round away to nothing");
    }

    #[test]
    fn an_empty_image_has_no_preview() {
        assert_eq!(fit(0, 100), None);
        assert_eq!(fit(100, 0), None);
        assert!(encode_preview(&solid(0, 0, [0; 4])).is_none());
    }

    #[test]
    fn a_preview_is_a_decodable_jpeg() {
        let bytes =
            encode_preview(&solid(300, 200, [200, 40, 40, 255])).expect("a solid image encodes");
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "a JPEG starts with SOI");
        assert_eq!(
            &bytes[bytes.len() - 2..],
            &[0xFF, 0xD9],
            "and ends with EOI"
        );
    }

    #[test]
    fn transparency_is_composited_over_white_not_over_black() {
        // A fully transparent asset must not preview as a black rectangle:
        // that is what an overwritten region looks like, and confusing the two
        // in a gallery is exactly the wrong mistake for this tool to make.
        let clear = encode_preview(&solid(64, 64, [0, 0, 0, 0])).expect("a clear image encodes");
        let black = encode_preview(&solid(64, 64, [0, 0, 0, 255])).expect("a black image encodes");
        assert_ne!(clear, black);
    }
}
