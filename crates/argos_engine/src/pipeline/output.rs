//! Merging, hashing and writing what the stages found.
//!
//! An artifact that fits in memory is read once, so the bytes stored are the
//! bytes hashed. One that does not fit is read twice, and the second read must
//! repeat the first, or the scan ends with [`ScanError::UnstableMedium`].
//!
//! The header of a photograph shows it small. When the photograph did not come back whole,
//! that picture can be all that shows it. So it is written whatever its own size.
//!
//! Once it is known which bytes came back, those that were swept are balanced:
//! what looks like the data of a JPEG and belongs to nothing is what a scan can
//! have missed.
//!
//! A thread of its own works out what describes an artifact, its preview and
//! its label, from bytes the sink has already taken. They come back as an
//! [`Annotation`], and no decision here reads one (`A-TRIAGE-NOT-VERDICT`).

use std::cmp::Reverse;
use std::collections::HashSet;
use std::io::{self, Cursor, Read, Seek};
use std::ops::Range;
use std::{mem, thread};

use crossbeam_channel::{Receiver, Sender};
use sha2::{Digest as _, Sha256};

use super::inventory::Inventory;
use super::{Run, consolidate};
use crate::ScanError;
use crate::carve::blocks::BLOCK_BYTES;
use crate::carve::decode::{self, MAX_DECODE_BYTES};
use crate::carve::jpeg;
use crate::carve::reassemble::Assembled;
use crate::carve::{Scratch, compose::compose};
use crate::finding::{
    Artifact, ArtifactSink, ByteOffset, ByteRange, Capture, Confidence, Digest, Finding, Format,
    PixelImage, Spans, Stage, composite_over_white, meets_min_long_side,
};
use crate::manifest::{Balance, Ceiling, TriageRun};
use crate::session::{ProgressSink, ScanConfig, ScanEvent, ScanReport, Unit};
use crate::triage::{self, Annotation, Evidence, Groups, RULES_VERSION};

/// Largest capacity the read buffer keeps between findings. Most artifacts are
/// small, and one large one must not hold its memory for the rest of the run
/// (`M-SHRINK-TO-FIT`).
const KEEP_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Bytes of a photograph that say when it was taken and with what. The EXIF is its first
/// segment, or the one behind that of JFIF, and none is longer than 64 KiB.
const HEADER_BYTES: u64 = 2 * 64 * 1024;

/// Bytes read per step when hashing an artifact too large to hold.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Merges the findings, hashes them and hands them to `sink`.
    ///
    /// One after the other, because this is the order of the manifest, and it
    /// must not depend on how many workers the machine has. Of several with the
    /// same bytes the first is kept. So those come first that a file system
    /// names, then those with the most evidence, and those with as much in medium
    /// order. The last are the thumbnails that are written whatever their size: one
    /// of a photograph that came back elsewhere is not needed.
    pub(super) fn write<S: ArtifactSink>(&mut self, sink: &mut S) -> Result<(), ScanError> {
        let mut findings = mem::take(&mut self.findings);
        let mut inventory = mem::take(&mut self.inventory);
        // Of several names for one image it keeps one, and all of them came back.
        // The broken ones wait: what is there may be another file's.
        for finding in &findings {
            if finding.confidence > Confidence::PartialOrThumbnail {
                inventory.strike(finding);
            }
        }
        self.report.coverage.dropped_unreadable +=
            consolidate(&mut findings, &self.report.unreadable);
        for finding in &findings {
            inventory.strike(finding);
        }
        let is_whole = |finding: &&Finding| finding.confidence > Confidence::PartialOrThumbnail;
        let whole = findings.iter().filter(is_whole).map(Finding::start);
        let whole: HashSet<ByteOffset> = whole.collect();
        findings.sort_by_key(|finding| {
            let evidence = Reverse(finding.confidence);
            let is_last = lost_photograph(finding, &whole).is_some();
            (finding.name.is_none(), evidence, is_last, finding.start())
        });
        if inventory.is_full {
            let ceilings = &mut self.report.coverage.ceilings;
            ceilings.insert(Ceiling::Metadata);
        }

        // Cancelling means to stop searching and write what was found, which on
        // a large medium took hours. A second request, made while the writing
        // runs, stops that too.
        let asked_before = self.control.stops_requested();
        // Counts what was settled and not what was stored, or the bar would
        // never fill.
        let total = findings
            .iter()
            .fold(0_u64, |sum, finding| sum.saturating_add(finding.length()));
        self.progress.emit(ScanEvent::StageStarted {
            stage: Stage::Report,
            unit: Unit::Bytes,
            total,
        });

        let config = self.config;
        let recovered = thread::scope(|scope| {
            // One artifact waits beside the one being looked at: the thread
            // stays busy, and memory stays bounded (`A-BOUNDED-ALLOC`).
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
                inventory: &mut inventory,
                min_long_side: config.min_long_side,
                whole_photographs: &whole,
                jobs: wanted.then_some(jobs),
                described,
                seen: HashSet::with_capacity(findings.len()),
                whole: Vec::new(),
                spare: Vec::new(),
                scratch: Scratch::new(),
                stored_bytes: 0,
                recovered: Spans::default(),
                evidence: Vec::new(),
            };
            let mut done = 0_u64;
            for finding in &findings {
                // Between two artifacts, so that no file is left half written.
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
            Ok::<_, ScanError>(writer.finish())
        })?;
        self.report.coverage.balance = self.balance(&recovered);
        self.report.lost_files = inventory.into_lost_files();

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

    /// What the bytes that were swept are, of which some were `recovered`.
    fn balance(&self, recovered: &Spans) -> Option<Balance> {
        let surface = self.surface.as_ref()?;
        let len = |run: Range<u64>| run.end - run.start;
        let swept = self.report.coverage.bytes_swept;
        let start = self.range.start.get();
        let mut owned = Spans::default();
        let mut claim = |run: Range<u64>| -> u64 {
            let run = run.start.max(start)..run.end.min(start.saturating_add(swept));
            let new = owned.gaps_in(run.clone()).map(len).sum();
            owned.insert(run);
            new
        };
        let unreadable = self.report.unreadable.iter();
        let unreadable = unreadable.map(|&run| claim(run.into())).sum();
        let recovered = recovered.runs().map(&mut claim).sum();
        let in_use = self.in_use.runs().map(&mut claim).sum();

        let free = |runs: &[ByteRange], least: u64| -> u64 {
            let runs = runs.iter().flat_map(|&run| owned.gaps_in(run));
            runs.map(len).filter(|len| *len >= least).sum()
        };
        let blank = free(&surface.blank, 1);
        // Less than a block is what lies behind the end of somebody's picture.
        let orphaned_jpeg = free(&surface.jpeg, BLOCK_BYTES as u64);
        let orphaned_jpeg = orphaned_jpeg.saturating_add(surface.unlisted);
        let known = [unreadable, recovered, in_use, blank, orphaned_jpeg];
        let known = known.into_iter().fold(0, u64::saturating_add);
        Some(Balance {
            unreadable,
            recovered,
            in_use,
            blank,
            orphaned_jpeg,
            other: swept.saturating_sub(known),
        })
    }
}

/// Where the photograph begins that `finding` is the thumbnail of, when it is not among those
/// that came back `whole`.
fn lost_photograph(finding: &Finding, whole: &HashSet<ByteOffset>) -> Option<ByteOffset> {
    finding.parent.filter(|parent| !whole.contains(parent))
}

/// What the writing stage carries from one finding to the next.
struct Writer<'a, V, S> {
    view: &'a mut V,
    sink: &'a mut S,
    progress: &'a dyn ProgressSink,
    report: &'a mut ScanReport,
    /// What says which file an image without a name was.
    inventory: &'a mut Inventory,
    min_long_side: u32,
    /// Where those photographs begin that came back whole.
    whole_photographs: &'a HashSet<ByteOffset>,
    /// Stored artifacts on their way to be described, if anybody asked for
    /// that.
    jobs: Option<Sender<Described>>,
    /// The same artifacts, coming back.
    described: Receiver<Described>,
    /// Digests already stored, so one file recovered twice is stored once.
    seen: HashSet<Digest>,
    /// One whole artifact, read once for its digest, its size in pixels and the
    /// sink.
    whole: Vec<u8>,
    /// Buffers to be `whole` again, once what they held has been described.
    spare: Vec<Vec<u8>>,
    /// Buffers for the decoder of an image that has to be made of its parts.
    scratch: Scratch,
    /// Bytes handed to the sink so far.
    stored_bytes: u64,
    /// Where the findings lie that could be read back, stored or not.
    recovered: Spans,
    /// Where each stored artifact starts and what is known about it, one for
    /// each of the report's annotations.
    evidence: Vec<(u64, Evidence)>,
}

impl<V: Read + Seek, S: ArtifactSink> Writer<'_, V, S> {
    /// Settles one finding: stores it, records it unwritten or drops it, and
    /// counts which.
    ///
    /// Fails when the sink refuses or the medium changed under the run. Both
    /// end the scan.
    fn dispose(&mut self, finding: &Finding) -> Result<(), ScanError> {
        let length = finding.length();
        // Whether it fits in memory. The bound is the engine's own and not a
        // length the medium gives (`A-BOUNDED-ALLOC`).
        let held = usize::try_from(length)
            .ok()
            .filter(|length| *length <= MAX_DECODE_BYTES);
        let bytes = Assembled::new(self.view, &finding.extents);
        let mut digest = match held {
            Some(length) => read_whole(bytes, length, &mut self.whole),
            None => digest_of(bytes, length),
        };
        let mut missing_rows = None;
        if !finding.resume_points.is_empty() {
            // The file is what is made of these bytes.
            let is_held = digest.is_some() && held.is_some();
            let composed = is_held.then(|| self.compose(finding)).flatten();
            (digest, missing_rows) = composed.unzip();
        }
        let missing_rows = missing_rows.unwrap_or_default();
        let coverage = &mut self.report.coverage;
        let Some(sha256) = digest else {
            // The bytes cannot be read back, so nothing is reported.
            coverage.unrecoverable += 1;
            return Ok(());
        };
        self.recovered.extend(finding.extents.iter().copied());
        if !self.seen.insert(sha256) {
            coverage.duplicates += 1;
            return Ok(());
        }

        // Both come from the header. An artifact too large to hold has none
        // read, and nothing is said about its picture.
        let (pixels, mut capture) = if held.is_some() {
            let pixels = decode::dimensions(finding.format, &self.whole);
            (pixels, jpeg::metadata(&self.whole))
        } else {
            (None, Capture::default())
        };
        let mut is_wanted = meets_min_long_side(pixels, self.min_long_side);
        if let Some(photograph) = lost_photograph(finding, self.whole_photographs) {
            let size;
            (size, capture) = self.header_at(photograph);
            is_wanted |= meets_min_long_side(size, self.min_long_side);
        }
        let probable_file = self.inventory.probable(finding, &capture);
        let length = if finding.resume_points.is_empty() {
            length
        } else {
            self.whole.len() as u64
        };
        let artifact = Artifact {
            finding,
            length,
            sha256,
            pixels,
            missing_rows: &missing_rows,
            capture: &capture,
            probable_file: probable_file.as_ref(),
        };
        // Settled before anything is written. What is left out is recorded with
        // its extents, and a scan with a lower floor finds the same bytes.
        if !is_wanted {
            self.sink.omit(&artifact).map_err(ScanError::sink)?;
            self.report.coverage.omitted_assets += 1;
            return Ok(());
        }

        if held.is_some() {
            // The very bytes the digest was taken over.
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
            // A medium that gives other bytes the second time cannot be trusted
            // with anything, so the run stops.
            if again.differed || (taken.is_ok() && !again.matches()) {
                return Err(ScanError::UnstableMedium(finding.start()));
            }
            taken.map_err(ScanError::sink)?;
        }

        let at = self.report.annotations.len();
        self.report.annotations.push(Annotation::new(sha256));
        // What lies in a photograph is no entry of a cache, however many of its size there
        // are around.
        let pixels = pixels.filter(|_| finding.parent.is_none());
        self.evidence
            .push((finding.start().get(), Evidence::measured(pixels, &capture)));
        if held.is_some() {
            self.send(at, finding.format, missing_rows);
        }

        self.report.artifacts += 1;
        self.stored_bytes = self.stored_bytes.saturating_add(length);
        self.progress.emit(ScanEvent::ArtifactStored {
            artifacts: self.report.artifacts,
            bytes: self.stored_bytes,
        });
        Ok(())
    }

    /// Makes the file that `finding` is of its parts, which are held. This gives back its
    /// digest and the rows of it that show nothing.
    fn compose(&mut self, finding: &Finding) -> Option<(Digest, Vec<[u32; 2]>)> {
        let lent = finding.donated_header.as_ref().map(|lent| &*lent.bytes);
        let (extents, rests) = (&finding.extents, &finding.resume_points);
        let composed = compose(lent, &self.whole, extents, rests, &mut self.scratch)?;
        self.whole = composed.bytes;
        let digest = Digest::new(Sha256::digest(&self.whole).into());
        Some((digest, composed.missing_rows))
    }

    /// How large the photograph is that begins at `start`, and when and with what it was
    /// taken, as far as what is left of its header says it.
    fn header_at(&mut self, start: ByteOffset) -> (Option<(u32, u32)>, Capture) {
        let header = ByteRange::new(start, HEADER_BYTES);
        let mut bytes = Vec::new();
        // What lies in front of a place that does not read is kept.
        let _ = Assembled::new(self.view, &[header]).read_to_end(&mut bytes);
        let size = decode::dimensions(Format::Jpeg, &bytes);
        (size, jpeg::metadata(&bytes))
    }

    /// Sends the artifact just stored to be described, with the buffer that
    /// holds it, and takes in what has come back.
    fn send(&mut self, at: usize, format: Format, missing_rows: Vec<[u32; 2]>) {
        let Some(jobs) = &self.jobs else { return };
        let job = Described {
            at,
            row: self.report.annotations[at],
            format,
            missing_rows,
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
                // The artifact is stored and recorded. Only its preview is
                // lost.
                Err(_) => self.report.previews_failed += 1,
            }
        }
    }

    /// Waits for what is still being described, then gives every artifact its
    /// standing. It depends on the artifacts around it, so it is known only
    /// now. Returns where the medium held what was recovered.
    fn finish(mut self) -> Spans {
        if self.jobs.take().is_some() {
            while let Ok(described) = self.described.recv() {
                self.take_in(described);
            }
        }
        let rows = self.report.annotations.iter_mut().zip(self.evidence);
        let mut rows: Vec<_> = rows.collect();
        rows.sort_by_key(|(_, (at, _))| *at);
        let (rows, mut evidence): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
        triage::count_neighbours(&mut evidence);
        for (row, (_, evidence)) in rows.into_iter().zip(&evidence) {
            row.same_size_neighbours = evidence.same_size_neighbours;
            row.standing = triage::standing(evidence);
        }
        self.recovered
    }
}

/// Reads all of `bytes` into `buf` and returns their digest.
///
/// `None` when the medium refuses a part of them or does not hold `length`: the
/// finding describes something that is not there.
fn read_whole(mut bytes: impl Read, length: usize, buf: &mut Vec<u8>) -> Option<Digest> {
    buf.clear();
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
/// It fails otherwise, so a sink never keeps a file that its digest does not
/// describe.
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
    /// Its rows of pixels that show nothing.
    missing_rows: Vec<[u32; 2]>,
    /// The bytes it was stored from.
    bytes: Vec<u8>,
    /// Its preview, encoded, once rendered.
    preview: Option<Vec<u8>>,
}

/// Decodes each stored artifact once, for its preview and for its label.
///
/// One that does not decode goes back as it came. It is still an artifact, and
/// the manifest says that it was not scored.
fn describe(queue: &Receiver<Described>, out: &Sender<Described>, config: &ScanConfig) {
    let mut groups = Groups::default();
    for mut artifact in queue {
        if let Some(image) = decode::decode_rgba(artifact.format, &artifact.bytes) {
            if config.previews {
                artifact.preview = encode_preview(&image);
            }
            if config.triage {
                let held = decode::rows_held(artifact.format, &image);
                let missing = &mut artifact.missing_rows;
                if held < image.height() {
                    missing.push([held, image.height()]);
                }
                if missing.is_empty() {
                    groups.describe(&mut artifact.row, &image);
                } else {
                    // What it lost is no part of the picture. Nor can what is
                    // left be told from the top of another: skies look alike.
                    artifact.row.score = Some(triage::decide(&image.without_rows(missing)));
                }
            }
        }
        if out.send(artifact).is_err() {
            return;
        }
    }
}

/// Longest edge of a preview, in pixels: enough to recognise a photograph, and
/// thousands of them cost less than one recovered image.
const MAX_EDGE: u32 = 256;

/// JPEG quality of a preview. At this size more of it cannot be seen.
const QUALITY: u8 = 80;

/// Channels in the encoder's input.
const RGB_CHANNELS: usize = 3;

/// A small JPEG of `image`, or `None` when it has no pixels to show.
///
/// Transparency is laid over white, as a file manager shows it. A black square
/// would look like an overwritten region.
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

/// `width`×`height` scaled to fit [`MAX_EDGE`], never enlarged and never zero.
/// `None` for an image with no pixels.
fn fit(width: u32, height: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let longest = width.max(height);
    if longest <= MAX_EDGE {
        return Some((width, height));
    }
    // In `u64`: the medium gives these numbers, and their product can exceed
    // `u32` (`A-UNTRUSTED-ONDISK`).
    let scale = |edge: u32| -> u32 {
        let scaled = u64::from(edge) * u64::from(MAX_EDGE) / u64::from(longest);
        u32::try_from(scaled).unwrap_or(MAX_EDGE).max(1)
    };
    Some((scale(width), scale(height)))
}

/// Averages each pixel of the preview over the part of the source it covers.
///
/// A photograph reduced by taking single pixels gets hard edges it does not
/// have, and can look like a drawing.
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
                    let shown = composite_over_white(*pixel);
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
            // No part is empty, but a preview must not panic over one.
            let mean = |sum: u64| u8::try_from(sum / count.max(1)).unwrap_or(u8::MAX);
            target[0] = mean(red);
            target[1] = mean(green);
            target[2] = mean(blue);
        }
    }
}

/// The half-open part of a source of `source_len` pixels that pixel `at` of
/// `target_len` covers. Never empty, never past the source.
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
        // More pixels than the artifact has would say something false about it.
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
        let clear = encode_preview(&solid(64, 64, [0, 0, 0, 0])).expect("a clear image encodes");
        let black = encode_preview(&solid(64, 64, [0, 0, 0, 255])).expect("a black image encodes");
        assert_ne!(clear, black);
    }
}
