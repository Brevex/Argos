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
//!
//! What pictures and films were on the medium, and which of them did not come
//! back.
//!
//! File systems remember far more files than they left the bytes of. A name, a
//! size and a date say what is worth looking for elsewhere, and that a medium
//! which gave nothing back had something. They also say which file an image was
//! that came back without a name.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::collections::btree_map::{BTreeMap, Entry};
use std::io::{self, Cursor, Read, Seek};
use std::ops::Range;
use std::time::SystemTime;
use std::{mem, thread};

use crossbeam_channel::{Receiver, Sender};
use sha2::{Digest as _, Sha256};

use super::{Monitor, Scan, StageBound, consolidate};
use crate::ScanError;
use crate::carve::compose::compose;
use crate::carve::raster::{self, MAX_DECODE_BYTES};
use crate::carve::{BLOCK_BYTES, ExtentReader, Scratch, jpeg};
use crate::finding::{
    Artifact, ArtifactSink, ByteOffset, ByteRange, Capture, Confidence, Digest, Finding, Format,
    LostFile, PixelImage, Spans, Stage, Timestamps, composite_over_white, days_since_epoch,
    meets_min_long_side, unix_seconds,
};
use crate::fs::{KnownFile, is_media_name};
use crate::manifest::{Balance, Ceiling, TriageRun};
use crate::session::{ProgressSink, ScanConfig, ScanEvent, ScanReport, Unit};
use crate::triage::{self, Annotation, Evidence, Groups, RULES_VERSION};

/// Largest capacity the read buffer keeps between findings. Most artifacts are
/// small, and one large one must not hold its memory for the rest of the run
/// (`M-SHRINK-TO-FIT`).
const MAX_IDLE_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Bytes of a photograph that say when it was taken and with what. The EXIF is its first
/// segment, or the one behind that of JFIF, and none is longer than 64 KiB.
const MAX_HEADER_BYTES: u64 = 2 * 64 * 1024;

/// Bytes read per step when hashing an artifact too large to hold.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

impl<V: Read + Seek + Send> Scan<'_, V> {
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
                inventory.mark_recovered(finding);
            }
        }
        self.report.coverage.dropped_unreadable +=
            consolidate(&mut findings, &self.report.unreadable);
        for finding in &findings {
            inventory.mark_recovered(finding);
        }
        let is_whole = |finding: &&Finding| finding.confidence > Confidence::PartialOrThumbnail;
        let whole = findings.iter().filter(is_whole).map(Finding::start);
        let whole: HashSet<ByteOffset> = whole.collect();
        findings.sort_by_key(|finding| {
            let evidence = Reverse(finding.confidence);
            let is_last = unrecovered_parent(finding, &whole).is_some();
            (finding.name.is_none(), evidence, is_last, finding.start())
        });
        if inventory.is_full {
            let ceilings = &mut self.report.coverage.ceilings;
            ceilings.insert(Ceiling::Metadata);
        }

        // Cancelling means to stop searching and write what was found, which on
        // a large medium took hours. A second request, made while the writing
        // runs, stops that too.
        let Monitor { control, progress } = self.monitor;
        let asked_before = control.stops_requested();
        // Counts what was settled and not what was stored, or the bar would
        // never fill.
        let total = findings
            .iter()
            .fold(0_u64, |sum, finding| sum.saturating_add(finding.length()));
        let unit = Unit::Bytes;
        let stage = self
            .monitor
            .start(Stage::Report, StageBound::Work { total, unit });

        let config = self.config;
        let recovered = thread::scope(|scope| {
            // One artifact waits beside the one being looked at: the thread
            // stays busy, and memory stays bounded (`A-BOUNDED-ALLOC`).
            let (jobs, queue) = crossbeam_channel::bounded(1);
            let (out, described) = crossbeam_channel::unbounded();
            let wanted = config.previews || config.triage;
            if wanted {
                scope.spawn(move || annotate_artifacts(&queue, &out, config));
            }
            let mut writer = ArtifactWriter {
                view: &mut self.medium.views[0],
                sink,
                progress,
                report: &mut self.report,
                inventory: &mut inventory,
                min_long_side: config.min_long_side,
                whole_starts: &whole,
                to_annotate: wanted.then_some(jobs),
                annotated: described,
                stored_digests: HashSet::with_capacity(findings.len()),
                content: Vec::new(),
                spare_buffers: Vec::new(),
                scratch: Scratch::new(),
                stored_bytes: 0,
                recovered: Spans::default(),
                evidence: Vec::new(),
            };
            let mut done = 0_u64;
            for finding in &findings {
                // Between two artifacts, so that no file is left half written.
                control.wait_while_paused(progress);
                if control.stops_requested() > asked_before {
                    break;
                }
                writer.store_or_omit(finding)?;
                done = done.saturating_add(finding.length());
                stage.report(done);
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
        stage.finish(self.report.artifacts);
        Ok(())
    }

    /// What the bytes that were swept are, of which some were `recovered`.
    fn balance(&self, recovered: &Spans) -> Option<Balance> {
        let surface = self.block_map.as_ref()?;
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
        let orphaned_jpeg = orphaned_jpeg.saturating_add(surface.unlisted_jpeg_bytes);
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
fn unrecovered_parent(finding: &Finding, whole: &HashSet<ByteOffset>) -> Option<ByteOffset> {
    finding.parent.filter(|parent| !whole.contains(parent))
}

/// What the writing stage carries from one finding to the next.
struct ArtifactWriter<'a, V, S> {
    view: &'a mut V,
    sink: &'a mut S,
    progress: &'a dyn ProgressSink,
    report: &'a mut ScanReport,
    /// What says which file an image without a name was.
    inventory: &'a mut Inventory,
    min_long_side: u32,
    /// Where those photographs begin that came back whole.
    whole_starts: &'a HashSet<ByteOffset>,
    /// Stored artifacts on their way to be described, if anybody asked for
    /// that.
    to_annotate: Option<Sender<AnnotationJob>>,
    /// The same artifacts, coming back.
    annotated: Receiver<AnnotationJob>,
    /// Digests already stored, so one file recovered twice is stored once.
    stored_digests: HashSet<Digest>,
    /// One whole artifact, read once for its digest, its size in pixels and the
    /// sink.
    content: Vec<u8>,
    /// Buffers to be `whole` again, once what they held has been described.
    spare_buffers: Vec<Vec<u8>>,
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

impl<V: Read + Seek, S: ArtifactSink> ArtifactWriter<'_, V, S> {
    /// Settles one finding: stores it, records it unwritten or drops it, and
    /// counts which.
    ///
    /// Fails when the sink refuses or the medium changed under the run. Both
    /// end the scan.
    fn store_or_omit(&mut self, finding: &Finding) -> Result<(), ScanError> {
        let length = finding.length();
        // Whether it fits in memory. The bound is the engine's own and not a
        // length the medium gives (`A-BOUNDED-ALLOC`).
        let held = usize::try_from(length)
            .ok()
            .filter(|length| *length <= MAX_DECODE_BYTES);
        let bytes = ExtentReader::new(self.view, &finding.extents);
        let mut digest = match held {
            Some(length) => read_whole(bytes, length, &mut self.content),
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
        if !self.stored_digests.insert(sha256) {
            coverage.duplicates += 1;
            return Ok(());
        }

        // Both come from the header. An artifact too large to hold has none
        // read, and nothing is said about its picture.
        let (pixels, mut capture) = if held.is_some() {
            let pixels = raster::dimensions(finding.format, &self.content);
            (pixels, jpeg::metadata(&self.content))
        } else {
            (None, Capture::default())
        };
        let mut is_wanted = meets_min_long_side(pixels, self.min_long_side);
        if let Some(photograph) = unrecovered_parent(finding, self.whole_starts) {
            let size;
            (size, capture) = self.read_photograph_header(photograph);
            is_wanted |= meets_min_long_side(size, self.min_long_side);
        }
        let probable_file = self.inventory.find_probable_file(finding, &capture);
        let length = if finding.resume_points.is_empty() {
            length
        } else {
            self.content.len() as u64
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
                .accept(&artifact, &mut Cursor::new(&self.content))
                .map_err(ScanError::sink)?;
        } else {
            let mut again = VerifyingReader {
                inner: ExtentReader::new(self.view, &finding.extents),
                hasher: Sha256::new(),
                expected: sha256,
                has_differed: false,
            };
            let taken = self.sink.accept(&artifact, &mut again);
            // A medium that gives other bytes the second time cannot be trusted
            // with anything, so the run stops.
            if again.has_differed || (taken.is_ok() && !again.matches()) {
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
            self.queue_for_annotation(at, finding.format, missing_rows);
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
        let composed = compose(lent, &self.content, extents, rests, &mut self.scratch)?;
        self.content = composed.bytes;
        let digest = Digest::new(Sha256::digest(&self.content).into());
        Some((digest, composed.missing_rows))
    }

    /// How large the photograph is that begins at `start`, and when and with what it was
    /// taken, as far as what is left of its header says it.
    fn read_photograph_header(&mut self, start: ByteOffset) -> (Option<(u32, u32)>, Capture) {
        let header = ByteRange::new(start, MAX_HEADER_BYTES);
        let mut bytes = Vec::new();
        // What lies in front of a place that does not read is kept.
        let _ = ExtentReader::new(self.view, &[header]).read_to_end(&mut bytes);
        let size = raster::dimensions(Format::Jpeg, &bytes);
        (size, jpeg::metadata(&bytes))
    }

    /// Sends the artifact just stored to be described, with the buffer that
    /// holds it, and takes in what has come back.
    fn queue_for_annotation(&mut self, at: usize, format: Format, missing_rows: Vec<[u32; 2]>) {
        let Some(jobs) = &self.to_annotate else {
            return;
        };
        let job = AnnotationJob {
            index: at,
            annotation: self.report.annotations[at],
            format,
            missing_rows,
            bytes: mem::replace(
                &mut self.content,
                self.spare_buffers.pop().unwrap_or_default(),
            ),
            preview: None,
        };
        // A thread that is gone panicked, and the scope that owns it says so.
        let _ = jobs.send(job);
        while let Ok(described) = self.annotated.try_recv() {
            self.record_annotation(described);
        }
    }

    /// Records what the pixels of one artifact said, and stores its preview.
    fn record_annotation(&mut self, described: AnnotationJob) {
        self.report.annotations[described.index] = described.annotation;
        self.spare_buffers.push(described.bytes);
        if let Some(jpeg) = described.preview {
            match self.sink.preview(described.annotation.sha256, &jpeg) {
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
        if self.to_annotate.take().is_some() {
            while let Ok(described) = self.annotated.recv() {
                self.record_annotation(described);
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
    buf.shrink_to(MAX_IDLE_BUFFER_BYTES.max(length));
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
struct VerifyingReader<R> {
    inner: R,
    hasher: Sha256,
    expected: Digest,
    /// Whether the bytes ended without being the ones expected.
    has_differed: bool,
}

impl<R> VerifyingReader<R> {
    fn matches(&self) -> bool {
        Digest::new(self.hasher.clone().finalize().into()) == self.expected
    }
}

impl<R: Read> Read for VerifyingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.hasher.update(&buf[..read]);
        if read == 0 && !buf.is_empty() && !self.matches() {
            self.has_differed = true;
            return Err(io::Error::other(
                "the medium returned different bytes the second time",
            ));
        }
        Ok(read)
    }
}

/// One stored artifact, on its way to be described and back.
struct AnnotationJob {
    /// Its row in the report's annotations, by position and as it stands.
    index: usize,
    annotation: Annotation,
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
fn annotate_artifacts(
    queue: &Receiver<AnnotationJob>,
    out: &Sender<AnnotationJob>,
    config: &ScanConfig,
) {
    let mut groups = Groups::default();
    for mut artifact in queue {
        if let Some(image) = raster::decode_rgba(artifact.format, &artifact.bytes) {
            if config.previews {
                artifact.preview = encode_preview(&image);
            }
            if config.triage {
                let held = raster::rows_held(artifact.format, &image);
                let missing = &mut artifact.missing_rows;
                if held < image.height() {
                    missing.push([held, image.height()]);
                }
                if missing.is_empty() {
                    groups.describe(&mut artifact.annotation, &image);
                } else {
                    // What it lost is no part of the picture. Nor can what is
                    // left be told from the top of another: skies look alike.
                    artifact.annotation.score = Some(triage::decide(&image.without_rows(missing)));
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
const MAX_PREVIEW_EDGE: u32 = 256;

/// JPEG quality of a preview. At this size more of it cannot be seen.
const PREVIEW_QUALITY: u8 = 80;

/// Channels in the encoder's input.
const RGB_CHANNELS: usize = 3;

/// A small JPEG of `image`, or `None` when it has no pixels to show.
///
/// Transparency is laid over white, as a file manager shows it. A black square
/// would look like an overwritten region.
fn encode_preview(image: &PixelImage) -> Option<Vec<u8>> {
    let (width, height) = (image.width(), image.height());
    let (target_width, target_height) = preview_size(width, height)?;

    let mut rgb = vec![
        0_u8;
        usize::try_from(target_width)
            .ok()?
            .checked_mul(usize::try_from(target_height).ok()?)?
            .checked_mul(RGB_CHANNELS)?
    ];
    resample(image, target_width, target_height, &mut rgb);

    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, PREVIEW_QUALITY)
        .encode(
            &rgb,
            u16::try_from(target_width).ok()?,
            u16::try_from(target_height).ok()?,
            jpeg_encoder::ColorType::Rgb,
        )
        .ok()?;
    Some(out)
}

/// `width`×`height` scaled to fit [`MAX_PREVIEW_EDGE`], never enlarged and never zero.
/// `None` for an image with no pixels.
fn preview_size(width: u32, height: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let longest = width.max(height);
    if longest <= MAX_PREVIEW_EDGE {
        return Some((width, height));
    }
    // In `u64`: the medium gives these numbers, and their product can exceed
    // `u32` (`A-UNTRUSTED-ONDISK`).
    let scale = |edge: u32| -> u32 {
        let scaled = u64::from(edge) * u64::from(MAX_PREVIEW_EDGE) / u64::from(longest);
        u32::try_from(scaled).unwrap_or(MAX_PREVIEW_EDGE).max(1)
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
        let (top, bottom) = source_span(ty, target_height, height);
        for tx in 0..target_width {
            let (left, right) = source_span(tx, target_width, width);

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
fn source_span(at: u32, target_len: u32, source_len: u32) -> (u32, u32) {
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

/// Most files that are noted, and most of those that are there today
/// (`A-BOUNDED-ALLOC`). A disk that was in use for years has had fewer pictures.
const MAX_NOTED_FILES: usize = 1 << 20;

/// Steps between the times that the clock of FAT can state, in seconds. It drops
/// what is less, so a file can seem a little older than its picture.
const FAT_CLOCK_STEP_SECONDS: i64 = 2;

/// Longest that a camera takes from a picture to the end of its file, in seconds.
/// The last of a burst waits for all others to be written.
const MAX_WRITE_DELAY_SECONDS: i64 = 60;

/// What the clocks of two places differ by is a whole number of these, in
/// seconds, and it is no more than fourteen hours.
const TIME_ZONE_STEP_SECONDS: i64 = 15 * 60;
const MAX_TIME_ZONE_SECONDS: i64 = 14 * 60 * 60;

/// The pictures and films that file systems say were on the medium.
///
/// A name and a size are one file here, whatever the folder: several places tell
/// of the same one, and people keep a photograph in several folders.
#[derive(Default)]
pub(super) struct Inventory {
    files: BTreeMap<FileKey, NotedFile>,
    /// Those that a volume of today has.
    current: HashSet<FileKey>,
    /// Whether there were more than there is room for.
    pub(super) is_full: bool,
}

/// What tells one file from the next: its size, and its name in lower case. Those
/// of one size are side by side.
type FileKey = (u64, Box<str>);

/// A file that was there.
struct NotedFile {
    file: LostFile,
    /// Whether some finding is of it.
    is_recovered: bool,
}

impl Inventory {
    /// What an earlier run had not found, for a search that goes on from it.
    pub(super) fn from_lost_files(lost: &[LostFile]) -> Self {
        let mut inventory = Self::default();
        for file in lost {
            inventory.insert(file_key(&file.name, file.size), file.clone());
        }
        inventory
    }

    /// Notes that a volume of today has `file`. Then it is not lost, wherever else
    /// it was.
    pub(super) fn note_current(&mut self, file: &KnownFile) {
        let Some((_, key)) = media_name_and_key(file) else {
            return;
        };
        if self.current.len() < MAX_NOTED_FILES {
            self.current.insert(key);
        } else {
            self.is_full |= !self.current.contains(&key);
        }
    }

    /// Notes that `file` was there, unless it was no picture and no film, or had
    /// no content.
    pub(super) fn note(&mut self, file: &KnownFile) {
        let Some((name, key)) = media_name_and_key(file) else {
            return;
        };
        let file = LostFile {
            name: name.to_owned(),
            folder: file.folder.clone(),
            size: file.size,
            timestamps: file.timestamps,
            source_object: file.source_object,
        };
        self.insert(key, file);
    }

    fn insert(&mut self, key: FileKey, file: LostFile) {
        let is_full = self.files.len() >= MAX_NOTED_FILES;
        match self.files.entry(key) {
            Entry::Vacant(_) if is_full => self.is_full = true,
            Entry::Vacant(free) => {
                let is_back = false;
                free.insert(NotedFile {
                    file,
                    is_recovered: is_back,
                });
            }
            Entry::Occupied(held) => {
                let held = &mut held.into_mut().file;
                if informativeness(held) < informativeness(&file) {
                    *held = file;
                }
            }
        }
    }

    /// Strikes off the file that `finding` is.
    pub(super) fn mark_recovered(&mut self, finding: &Finding) {
        if let (Some(name), Some(size)) = (finding.name.as_deref(), finding.declared_size)
            && let Some(noted) = self.files.get_mut(&file_key(name, size))
        {
            noted.is_recovered = true;
        }
    }

    /// The file that `finding` probably is, when it has no name and its bytes say
    /// how long that was. It is then struck off, under every name it had.
    ///
    /// It has the same size, to the byte, and it was last written when
    /// the image says that it was taken or changed, by the clock of some place. An
    /// image that states no date gets no name, because the size alone would be too
    /// little on a disk with thousands of both.
    pub(super) fn find_probable_file(
        &mut self,
        finding: &Finding,
        capture: &Capture,
    ) -> Option<LostFile> {
        if finding.name.is_some() {
            return None;
        }
        let size = finding.file_length()?;
        let stated = [&capture.taken, &capture.modified].into_iter().flatten();
        let stated = stated.filter_map(|text| parse_calendar_seconds(text));
        let own = finding.timestamps.modified.map(unix_seconds);
        let times: Vec<i64> = stated.chain(own).collect();

        let mut best: Option<&LostFile> = None;
        let of_size = self.files.range_mut((size, Box::default())..);
        for (_, noted) in of_size.take_while(|((held, _), _)| *held == size) {
            let file = &noted.file;
            let is_named_for_it = Format::of_name(&file.name) == Some(finding.format);
            let written = file.timestamps.modified;
            let is_of_its_time =
                |&time: &i64| written.is_some_and(|at| matches_capture_time(at, time));
            if is_named_for_it && times.iter().any(is_of_its_time) {
                noted.is_recovered = true;
                if best.is_none_or(|best| informativeness(best) < informativeness(file)) {
                    best = Some(file);
                }
            }
        }
        best.cloned()
    }

    /// What is left, folder by folder. Those of which no folder is known come
    /// last.
    pub(super) fn into_lost_files(self) -> Vec<LostFile> {
        let Self {
            files: noted,
            current: today,
            ..
        } = self;
        let lost = noted
            .into_iter()
            .filter(|(key, noted)| !noted.is_recovered && !today.contains(key));
        let mut lost: Vec<LostFile> = lost.map(|(_, noted)| noted.file).collect();
        lost.sort_unstable_by(|one, other| listing_order(one).cmp(&listing_order(other)));
        lost
    }
}

/// Whether a file last written at `written` can be of a picture that was taken, or
/// changed, at `time`. That is in seconds from 1970 by the clock of the camera,
/// which may be in any time zone.
fn matches_capture_time(written: SystemTime, time: i64) -> bool {
    let after = unix_seconds(written).saturating_sub(time);
    let within = -MAX_TIME_ZONE_SECONDS - FAT_CLOCK_STEP_SECONDS
        ..=MAX_TIME_ZONE_SECONDS + MAX_WRITE_DELAY_SECONDS;
    within.contains(&after)
        && (after + FAT_CLOCK_STEP_SECONDS).rem_euclid(TIME_ZONE_STEP_SECONDS)
            <= FAT_CLOCK_STEP_SECONDS + MAX_WRITE_DELAY_SECONDS
}

/// The seconds from 1970 to a moment stated as `YYYY:MM:DD HH:MM:SS`, by the clock
/// that states it. `None` for anything else, and for a date before 1970.
fn parse_calendar_seconds(text: &str) -> Option<i64> {
    // Some cameras have a blank where others have a zero.
    let parts = text.split(|letter: char| !letter.is_ascii_digit());
    let mut parts = parts.filter(|part| !part.is_empty());
    // In sixteen bits nothing below can overflow (`A-UNTRUSTED-ONDISK`).
    let mut next = || parts.next()?.parse::<u16>().ok();
    let days = days_since_epoch(next()?, next()?, next()?)?;
    let [hours, minutes, seconds] = [next()?, next()?, next()?].map(i64::from);
    let days = i64::try_from(days).ok()?;
    Some(((days * 24 + hours) * 60 + minutes) * 60 + seconds)
}

/// The name and the key of `file`, when it is a picture or a film with any
/// content.
fn media_name_and_key(file: &KnownFile) -> Option<(&str, FileKey)> {
    let name = file.name.as_deref().filter(|name| is_media_name(name))?;
    (file.size > 0).then(|| (name, file_key(name, file.size)))
}

/// Windows does not tell letters by their case, and an old copy of a name can have
/// others.
fn file_key(name: &str, size: u64) -> FileKey {
    (size, name.to_lowercase().into_boxed_str())
}

/// Where a file stands in a list of all.
fn listing_order(file: &LostFile) -> (bool, Option<&str>, &str, u64) {
    let folder = file.folder.as_deref();
    (folder.is_none(), folder, &file.name, file.size)
}

/// Of what is known of one file, the greatest says most: a path from the root,
/// then the longest, then one with times. The rest only makes two runs choose the
/// same.
fn informativeness(file: &LostFile) -> (bool, usize, &str, Timestamps, Option<u64>, &str) {
    let folder = file.folder.as_deref().unwrap_or_default();
    (
        folder.starts_with('/'),
        folder.len(),
        folder,
        file.timestamps,
        file.source_object,
        &file.name,
    )
}

#[cfg(test)]
mod tests {
    use super::{MAX_PREVIEW_EDGE, encode_preview, preview_size};
    use crate::finding::PixelImage;
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    use super::{Inventory, MAX_NOTED_FILES};
    use crate::finding::{
        ByteOffset, ByteRange, Capture, Confidence, Finding, Format, ResumePoint, Stage, Timestamps,
    };
    use crate::fs::KnownFile;

    fn solid(width: u32, height: u32, rgba: [u8; 4]) -> PixelImage {
        let count = (width as usize) * (height as usize);
        PixelImage::new(width, height, rgba.repeat(count))
    }

    #[test]
    fn a_preview_never_enlarges_a_small_image() {
        // More pixels than the artifact has would say something false about it.
        assert_eq!(preview_size(32, 32), Some((32, 32)));
        assert_eq!(
            preview_size(MAX_PREVIEW_EDGE, MAX_PREVIEW_EDGE),
            Some((MAX_PREVIEW_EDGE, MAX_PREVIEW_EDGE))
        );
    }

    #[test]
    fn a_large_image_keeps_its_aspect_ratio() {
        assert_eq!(preview_size(4000, 3000), Some((256, 192)));
        assert_eq!(preview_size(3000, 4000), Some((192, 256)));
        // An extreme panorama still has a visible edge rather than none.
        let (width, height) = preview_size(100_000, 10).expect("a panorama has pixels");
        assert_eq!(width, MAX_PREVIEW_EDGE);
        assert!(height >= 1, "an edge must not round away to nothing");
    }

    #[test]
    fn an_empty_image_has_no_preview() {
        assert_eq!(preview_size(0, 100), None);
        assert_eq!(preview_size(100, 0), None);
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

    /// 2008-07-12 15:33:20 in UTC.
    const WRITTEN: Duration = Duration::from_secs(1_215_876_800);

    fn file(name: &str, size: u64) -> KnownFile {
        KnownFile {
            name: Some(name.to_owned()),
            folder: None,
            timestamps: Timestamps::default(),
            size,
            extents: Vec::new(),
            confidence: Confidence::FsMetadata,
            source_object: None,
        }
    }

    /// One that was last written at that time.
    fn written(name: &str, size: u64) -> KnownFile {
        let modified = Some(UNIX_EPOCH + WRITTEN);
        KnownFile {
            timestamps: Timestamps {
                modified,
                ..Timestamps::default()
            },
            ..file(name, size)
        }
    }

    /// A whole JPEG of 900 bytes of which nothing else is known.
    fn image() -> Finding {
        let extent = ByteRange::new(ByteOffset::new(4096), 900);
        let confidence = Confidence::ContiguousCarve;
        Finding::new(Format::Jpeg, Stage::Carve, confidence, [extent])
    }

    fn taken(text: &str) -> Capture {
        Capture {
            taken: Some(text.to_owned()),
            ..Capture::default()
        }
    }

    fn lost(inventory: Inventory) -> Vec<String> {
        let lost = inventory.into_lost_files().into_iter();
        lost.map(|file| file.name).collect()
    }

    #[test]
    fn an_image_is_the_file_written_when_it_was_taken_by_the_clock_of_some_place() {
        for (text, is_its) in [
            ("2008:07:12 15:33:20", true),
            // The clock of FAT leaves out one second in two.
            ("2008:07:12 15:33:22", true),
            ("2008:07:12 15:33:23", false),
            // The end of a burst.
            ("2008:07:12 15:32:20", true),
            ("2008:07:12 15:32:19", false),
            // Three hours behind, as in São Paulo, and then not quite.
            ("2008:07:12 12:33:15", true),
            ("2008:07:12 12:40:15", false),
            // Nepal is five hours and three quarters ahead.
            ("2008:07:12 21:18:15", true),
            // No place is farther ahead than fourteen hours.
            ("2008:07:13 05:33:22", true),
            ("2008:07:13 05:48:20", false),
            ("2008:07:12 01:32:20", true),
            ("2008:07:12 01:18:20", false),
            ("2007:07:12 15:33:20", false),
            // Not every program knows how a date is stated.
            ("2008-07-12T15:33:20Z", true),
            ("2008: 7:12 15:33:20", true),
            ("2008:07:12 15:33", false),
            ("2008:07:12", false),
            ("0000:00:00 00:00:00", false),
            ("1601:01:01 00:00:00", false),
            ("65535:12:31 65535:65535:65535", false),
            ("4294967296:07:12 15:33:20", false),
            ("", false),
        ] {
            let mut inventory = Inventory::default();
            inventory.note(&written("beach.jpg", 900));

            let file = inventory.find_probable_file(&image(), &taken(text));

            let expected = is_its.then_some("beach.jpg");
            assert_eq!(file.as_ref().map(|file| &*file.name), expected, "{text}");
            assert_eq!(lost(inventory).is_empty(), is_its, "{text}");
        }
    }

    #[test]
    fn only_a_whole_image_without_a_name_is_probably_a_file() {
        let text = "2008:07:12 12:33:15";
        let changed = Capture {
            modified: Some(text.to_owned()),
            ..Capture::default()
        };
        let modified = Some(UNIX_EPOCH + WRITTEN);
        let with = |change: fn(&mut Finding)| {
            let mut finding = image();
            change(&mut finding);
            finding
        };
        for (case, finding, capture, name, is_its) in [
            ("taken", image(), taken(text), "beach.jpg", true),
            ("changed then", image(), changed, "beach.jpg", true),
            ("undated", image(), Capture::default(), "beach.jpg", false),
            ("a film", image(), taken(text), "beach.mov", false),
            (
                "named",
                with(|finding| finding.name = Some("other.jpg".into())),
                taken(text),
                "beach.jpg",
                false,
            ),
            (
                "a part",
                with(|finding| finding.confidence = Confidence::PartialOrThumbnail),
                taken(text),
                "beach.jpg",
                false,
            ),
            (
                "of another format",
                with(|finding| finding.format = Format::Png),
                taken(text),
                "beach.jpg",
                false,
            ),
            // The record of a file that lost its name still has its times.
            (
                "with times of its own",
                Finding {
                    timestamps: Timestamps {
                        modified,
                        ..Timestamps::default()
                    },
                    ..image()
                },
                Capture::default(),
                "beach.jpg",
                true,
            ),
        ] {
            let mut inventory = Inventory::default();
            inventory.note(&written(name, 900));
            for size in [899, 901] {
                inventory.note(&written("near.jpg", size));
            }

            let file = inventory.find_probable_file(&finding, &capture);

            assert_eq!(file.is_some(), is_its, "{case}");
            let expected = if is_its { 2 } else { 3 };
            assert_eq!(lost(inventory).len(), expected, "{case}");
        }
    }

    /// Its file has the bytes that are gone as well, and lay in one piece.
    #[test]
    fn a_photograph_with_a_gap_is_as_long_as_its_file() {
        for (case, end, declared_size, is_its) in [
            ("400 bytes are gone", (4_796, 200), None, true),
            ("401 bytes are gone", (4_797, 200), None, false),
            ("the end lies in front", (100, 200), None, false),
            ("damage cut the end", (4_796, 150), Some(900), true),
        ] {
            let mut inventory = Inventory::default();
            inventory.note(&written("beach.jpg", 900));
            let parts = [(4_096, 300), end];
            let extents = parts.map(|(at, len)| ByteRange::new(ByteOffset::new(at), len));
            let rest = ResumePoint {
                extent: 1,
                mcu_index: 70,
                skipped_bits: 0,
                dc_values: [0; 4],
            };
            let finding = Finding {
                declared_size,
                resume_points: Box::new([rest]),
                ..Finding::new(
                    Format::Jpeg,
                    Stage::Reassembly,
                    Confidence::Rebuilt,
                    extents,
                )
            };

            let file = inventory.find_probable_file(&finding, &taken("2008:07:12 12:33:15"));

            assert_eq!(file.is_some(), is_its, "{case}");
        }
    }

    #[test]
    fn an_image_that_had_several_names_is_struck_off_under_each() {
        let mut inventory = Inventory::default();
        for (folder, name) in [
            (None, "a.jpg"),
            (Some("/Photos/2008"), "beach.jpg"),
            (Some("/"), "copy of beach.jpg"),
        ] {
            inventory.note(&KnownFile {
                folder: folder.map(Arc::from),
                ..written(name, 900)
            });
        }
        inventory.note(&KnownFile {
            timestamps: Timestamps {
                modified: Some(UNIX_EPOCH + 2 * WRITTEN),
                ..Timestamps::default()
            },
            ..file("another.jpg", 900)
        });

        // And again, for one with the same date and other bytes.
        for _ in 0..2 {
            let file = inventory.find_probable_file(&image(), &taken("2008:07:12 12:33:15"));
            let file = file.expect("one of them");
            assert_eq!(file.name, "beach.jpg");
            assert_eq!(file.folder.as_deref(), Some("/Photos/2008"));
        }
        assert_eq!(lost(inventory), ["another.jpg"]);
    }

    #[test]
    fn an_inventory_that_is_full_says_so_and_keeps_what_it_has() {
        let mut inventory = Inventory::default();
        for size in 1..=MAX_NOTED_FILES as u64 {
            inventory.note(&file("a.jpg", size));
        }
        inventory.note(&file("A.JPG", 1));
        assert!(!inventory.is_full, "it has that one");
        inventory.note(&file("b.jpg", 1));
        assert!(inventory.is_full);
        assert_eq!(inventory.into_lost_files().len(), MAX_NOTED_FILES);
    }

    #[test]
    fn one_that_is_full_of_what_is_there_today_says_so_as_well() {
        let mut inventory = Inventory::default();
        for size in 1..=MAX_NOTED_FILES as u64 {
            inventory.note_current(&file("a.jpg", size));
        }
        inventory.note_current(&file("A.JPG", 1));
        assert!(!inventory.is_full, "it has that one");
        inventory.note_current(&file("b.jpg", 1));
        assert!(inventory.is_full);
    }

    #[test]
    fn of_several_folders_the_path_that_says_most_is_listed() {
        let mut inventory = Inventory::default();
        for (folder, name) in [
            (None, "a.jpg"),
            (Some("somewhere/below/the root"), "b.jpg"),
            (Some("/DCIM"), "b.jpg"),
            (Some("/"), "b.jpg"),
            (Some("trip"), "c.jpg"),
            (None, "c.jpg"),
        ] {
            inventory.note(&KnownFile {
                folder: folder.map(Arc::from),
                ..file(name, 1)
            });
        }
        let lost = inventory.into_lost_files();
        let lost: Vec<_> = lost
            .iter()
            .map(|file| (file.folder.as_deref(), &*file.name))
            .collect();
        let expected = [
            (Some("/DCIM"), "b.jpg"),
            (Some("trip"), "c.jpg"),
            (None, "a.jpg"),
        ];
        assert_eq!(lost, expected);
    }
}
