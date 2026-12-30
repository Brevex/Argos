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
use std::io::{self, Read, Seek};
use std::mem;
use std::ops::Range;
use std::thread::{self, Scope};
use std::time::SystemTime;

use crossbeam_channel::{Receiver, Sender};
use sha2::{Digest as _, Sha256};

use super::{Monitor, Scan, StageBound, consolidate};
use crate::ScanError;
use crate::carve::compose::compose;
use crate::carve::raster::{self, MAX_DECODE_BYTES};
use crate::carve::{BLOCK_BYTES, ExtentReader, Scratch, jpeg};
use crate::finding::{
    Artifact, ArtifactSink, ByteOffset, ByteRange, Capture, Digest, Finding, Format, LostFile,
    PixelImage, Spans, Stage, Timestamps, composite_over_white, days_since_epoch,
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
    pub(super) fn write<S: ArtifactSink>(&mut self, sink: &mut S) -> Result<(), ScanError> {
        let findings = self.merge_findings();
        let recovered = self.store_findings(&findings, sink)?;
        self.report.coverage.balance = self.balance(&recovered);
        self.report.lost_files = mem::take(&mut self.inventory).into_lost_files();
        if self.config.triage {
            let annotations = &self.report.annotations;
            let scored = annotations.iter().filter(|row| row.score.is_some()).count();
            let unscored = annotations.len() - scored;
            self.report.triage = TriageRun::scored(RULES_VERSION, scored as u64, unscored as u64);
        }
        Ok(())
    }

    fn merge_findings(&mut self) -> Vec<MergedFinding> {
        let mut findings = mem::take(&mut self.findings);
        for finding in findings.iter().filter(|finding| finding.is_whole()) {
            self.inventory.mark_recovered(finding);
        }
        let cut_count = consolidate(&mut findings, &self.report.unreadable);
        self.report.coverage.dropped_unreadable += cut_count;
        for finding in &findings {
            self.inventory.mark_recovered(finding);
        }
        if self.inventory.is_full {
            self.report.coverage.ceilings.insert(Ceiling::Metadata);
        }

        let whole_starts: HashSet<ByteOffset> = findings
            .iter()
            .filter(|finding| finding.is_whole())
            .map(Finding::start)
            .collect();
        let mut merged: Vec<MergedFinding> = findings
            .into_iter()
            .map(|finding| MergedFinding {
                lost_photograph: finding.parent.filter(|start| !whole_starts.contains(start)),
                finding,
            })
            .collect();
        merged.sort_by_key(|merged| {
            let finding = &merged.finding;
            let is_last = merged.lost_photograph.is_some();
            let strength = Reverse(finding.confidence);
            (finding.name.is_none(), strength, is_last, finding.start())
        });
        merged
    }

    fn store_findings<S: ArtifactSink>(
        &mut self,
        findings: &[MergedFinding],
        sink: &mut S,
    ) -> Result<Spans, ScanError> {
        let Monitor { control, progress } = self.monitor;
        let stops_before = control.stops_requested();
        let lengths = findings.iter().map(|merged| merged.finding.length());
        let bound = StageBound::Work {
            total: lengths.fold(0, u64::saturating_add),
            unit: Unit::Bytes,
        };
        let stage = self.monitor.start(Stage::Report, bound);
        let recovered = thread::scope(|scope| {
            let mut writer = ArtifactWriter {
                view: &mut self.medium.views[0],
                sink,
                progress,
                report: &mut self.report,
                inventory: &mut self.inventory,
                min_long_side: self.config.min_long_side,
                annotator: Annotator::start(scope, self.config),
                stored_digests: HashSet::with_capacity(findings.len()),
                stored_bytes: 0,
                recovered: Spans::default(),
                buffer: Vec::new(),
                scratch: Scratch::new(),
            };
            let mut done = 0_u64;
            for merged in findings {
                control.wait_while_paused(progress);
                if control.stops_requested() > stops_before {
                    break;
                }
                writer.store_or_omit(merged)?;
                done = done.saturating_add(merged.finding.length());
                stage.report(done);
            }
            Ok::<_, ScanError>(writer.finish())
        })?;
        stage.finish(self.report.artifacts);
        Ok(recovered)
    }

    fn balance(&self, recovered: &Spans) -> Option<Balance> {
        let block_map = self.block_map.as_ref()?;
        let length = |run: Range<u64>| run.end - run.start;
        let swept = self.report.coverage.bytes_swept;
        let start = self.range.start.get();
        let end = start.saturating_add(swept);
        let mut owned = Spans::default();
        let mut claim = |run: Range<u64>| -> u64 {
            let run = run.start.max(start)..run.end.min(end);
            let claimed = owned.gaps_in(run.clone()).map(length).sum();
            owned.insert(run);
            claimed
        };
        let unreadable = self.report.unreadable.iter();
        let unreadable = unreadable.map(|&run| claim(run.into())).sum();
        let recovered = recovered.runs().map(&mut claim).sum();
        let in_use = self.in_use.runs().map(&mut claim).sum();

        let unowned = |runs: &[ByteRange], min_length: u64| -> u64 {
            let gaps = runs.iter().flat_map(|&run| owned.gaps_in(run));
            gaps.map(length).filter(|len| *len >= min_length).sum()
        };
        let blank = unowned(&block_map.blank, 1);
        let orphaned_jpeg = unowned(&block_map.jpeg, BLOCK_BYTES as u64)
            .saturating_add(block_map.unlisted_jpeg_bytes);
        let known = [unreadable, recovered, in_use, blank, orphaned_jpeg]
            .into_iter()
            .fold(0, u64::saturating_add);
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

struct MergedFinding {
    finding: Finding,
    lost_photograph: Option<ByteOffset>,
}

struct ArtifactWriter<'a, V, S> {
    view: &'a mut V,
    sink: &'a mut S,
    progress: &'a dyn ProgressSink,
    report: &'a mut ScanReport,
    inventory: &'a mut Inventory,
    min_long_side: u32,
    annotator: Annotator,
    stored_digests: HashSet<Digest>,
    stored_bytes: u64,
    recovered: Spans,
    buffer: Vec<u8>,
    scratch: Scratch,
}

struct Content {
    sha256: Digest,
    length: u64,
    missing_rows: Vec<[u32; 2]>,
    is_buffered: bool,
}

impl<V: Read + Seek, S: ArtifactSink> ArtifactWriter<'_, V, S> {
    fn store_or_omit(&mut self, merged: &MergedFinding) -> Result<(), ScanError> {
        let finding = &merged.finding;
        let Some(content) = self.read_content(finding) else {
            self.report.coverage.unrecoverable += 1;
            return Ok(());
        };
        self.recovered.extend(finding.extents.iter().copied());
        if !self.stored_digests.insert(content.sha256) {
            self.report.coverage.duplicates += 1;
            return Ok(());
        }

        let (pixels, mut capture) = if content.is_buffered {
            read_header(finding.format, &self.buffer)
        } else {
            (None, Capture::default())
        };
        let mut is_wanted = meets_min_long_side(pixels, self.min_long_side);
        if let Some(start) = merged.lost_photograph {
            let photograph = self.read_photograph_header(start);
            is_wanted |= meets_min_long_side(photograph.0, self.min_long_side);
            capture = photograph.1;
        }
        let probable_file = self.inventory.find_probable_file(finding, &capture);
        let artifact = Artifact {
            finding,
            length: content.length,
            sha256: content.sha256,
            pixels,
            missing_rows: &content.missing_rows,
            capture: &capture,
            probable_file: probable_file.as_ref(),
        };
        if !is_wanted {
            self.sink.omit(&artifact).map_err(ScanError::sink)?;
            self.report.coverage.omitted_assets += 1;
            return Ok(());
        }
        if content.is_buffered {
            let accepted = self.sink.accept(&artifact, &mut self.buffer.as_slice());
            accepted.map_err(ScanError::sink)?;
        } else {
            self.store_by_second_read(&artifact)?;
        }
        let pixels = pixels.filter(|_| finding.parent.is_none());
        self.record_stored(finding, content, Evidence::measured(pixels, &capture));
        Ok(())
    }

    fn read_content(&mut self, finding: &Finding) -> Option<Content> {
        let length = finding.length();
        let buffered_length = usize::try_from(length)
            .ok()
            .filter(|length| *length <= MAX_DECODE_BYTES);
        let Some(buffered_length) = buffered_length else {
            let sha256 = digest_of(ExtentReader::new(self.view, &finding.extents), length)?;
            return finding.resume_points.is_empty().then_some(Content {
                sha256,
                length,
                missing_rows: Vec::new(),
                is_buffered: false,
            });
        };
        let missing_rows = self.fill_buffer(finding, buffered_length)?;
        Some(Content {
            sha256: Digest::new(Sha256::digest(&self.buffer).into()),
            length: self.buffer.len() as u64,
            missing_rows,
            is_buffered: true,
        })
    }

    fn fill_buffer(&mut self, finding: &Finding, length: usize) -> Option<Vec<[u32; 2]>> {
        let buffer = &mut self.buffer;
        buffer.clear();
        buffer.shrink_to(MAX_IDLE_BUFFER_BYTES.max(length));
        buffer.reserve(length);
        let mut bytes = ExtentReader::new(self.view, &finding.extents);
        let read = bytes.read_to_end(buffer).ok()?;
        if read != length {
            return None;
        }
        if finding.resume_points.is_empty() {
            return Some(Vec::new());
        }
        let header = finding.donated_header.as_ref();
        let composed = compose(
            header.map(|header| &*header.bytes),
            buffer,
            &finding.extents,
            &finding.resume_points,
            &mut self.scratch,
        )?;
        *buffer = composed.bytes;
        Some(composed.missing_rows)
    }

    fn read_photograph_header(&mut self, start: ByteOffset) -> (Option<(u32, u32)>, Capture) {
        let header = ByteRange::new(start, MAX_HEADER_BYTES);
        let mut readable = Vec::new();
        let _ = ExtentReader::new(self.view, &[header]).read_to_end(&mut readable);
        read_header(Format::Jpeg, &readable)
    }

    fn store_by_second_read(&mut self, artifact: &Artifact<'_>) -> Result<(), ScanError> {
        let mut second_read = VerifyingReader {
            inner: ExtentReader::new(self.view, &artifact.finding.extents),
            hasher: Sha256::new(),
            expected: artifact.sha256,
            has_differed: false,
        };
        let accepted = self.sink.accept(artifact, &mut second_read);
        if second_read.has_differed || (accepted.is_ok() && !second_read.matches()) {
            return Err(ScanError::UnstableMedium(artifact.finding.start()));
        }
        accepted.map_err(ScanError::sink)
    }

    fn record_stored(&mut self, finding: &Finding, content: Content, evidence: Evidence) {
        let annotation = Annotation::new(content.sha256);
        let index = self.report.annotations.len();
        self.report.annotations.push(annotation);
        let start = finding.start().get();
        self.annotator.evidence.push((start, evidence));
        if content.is_buffered {
            let job = AnnotationJob {
                index,
                annotation,
                format: finding.format,
                missing_rows: content.missing_rows,
                bytes: mem::take(&mut self.buffer),
                preview: None,
            };
            self.buffer = self.annotator.annotate(job, self.report, self.sink);
        }
        self.report.artifacts += 1;
        self.stored_bytes = self.stored_bytes.saturating_add(content.length);
        self.progress.emit(ScanEvent::ArtifactStored {
            artifacts: self.report.artifacts,
            bytes: self.stored_bytes,
        });
    }

    fn finish(self) -> Spans {
        self.annotator.finish(self.report, self.sink);
        self.recovered
    }
}

fn read_header(format: Format, bytes: &[u8]) -> (Option<(u32, u32)>, Capture) {
    (raster::dimensions(format, bytes), jpeg::metadata(bytes))
}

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

struct VerifyingReader<R> {
    inner: R,
    hasher: Sha256,
    expected: Digest,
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

struct Annotator {
    channel: Option<(Sender<AnnotationJob>, Receiver<AnnotationJob>)>,
    spare_buffers: Vec<Vec<u8>>,
    evidence: Vec<(u64, Evidence)>,
}

struct AnnotationJob {
    index: usize,
    annotation: Annotation,
    format: Format,
    missing_rows: Vec<[u32; 2]>,
    bytes: Vec<u8>,
    preview: Option<Vec<u8>>,
}

impl Annotator {
    fn start<'scope>(scope: &'scope Scope<'scope, '_>, config: &'scope ScanConfig) -> Self {
        let channel = (config.previews || config.triage).then(|| {
            let (jobs, queue) = crossbeam_channel::bounded(1);
            let (done, annotated) = crossbeam_channel::unbounded();
            scope.spawn(move || annotate_artifacts(&queue, &done, config));
            (jobs, annotated)
        });
        Self {
            channel,
            spare_buffers: Vec::new(),
            evidence: Vec::new(),
        }
    }

    fn annotate(
        &mut self,
        job: AnnotationJob,
        report: &mut ScanReport,
        sink: &mut impl ArtifactSink,
    ) -> Vec<u8> {
        let Some((jobs, annotated)) = &self.channel else {
            return job.bytes;
        };
        let _ = jobs.send(job);
        for job in annotated.try_iter() {
            self.spare_buffers
                .push(record_annotation(job, report, sink));
        }
        self.spare_buffers.pop().unwrap_or_default()
    }

    fn finish(self, report: &mut ScanReport, sink: &mut impl ArtifactSink) {
        if let Some((jobs, annotated)) = self.channel {
            drop(jobs);
            for job in annotated {
                record_annotation(job, report, sink);
            }
        }
        assign_standings(&mut report.annotations, self.evidence);
    }
}

fn assign_standings(annotations: &mut [Annotation], evidence: Vec<(u64, Evidence)>) {
    let mut in_medium_order: Vec<_> = annotations.iter_mut().zip(evidence).collect();
    in_medium_order.sort_by_key(|(_, (start, _))| *start);
    let (annotations, mut evidence): (Vec<_>, Vec<_>) = in_medium_order.into_iter().unzip();
    triage::count_neighbours(&mut evidence);
    for (annotation, (_, evidence)) in annotations.into_iter().zip(&evidence) {
        annotation.same_size_neighbours = evidence.same_size_neighbours;
        annotation.standing = triage::standing(evidence);
    }
}

fn record_annotation(
    job: AnnotationJob,
    report: &mut ScanReport,
    sink: &mut impl ArtifactSink,
) -> Vec<u8> {
    report.annotations[job.index] = job.annotation;
    if let Some(jpeg) = job.preview {
        match sink.preview(job.annotation.sha256, &jpeg) {
            Ok(()) => report.previews_written += 1,
            Err(_) => report.previews_failed += 1,
        }
    }
    job.bytes
}

fn annotate_artifacts(
    queue: &Receiver<AnnotationJob>,
    done: &Sender<AnnotationJob>,
    config: &ScanConfig,
) {
    let mut groups = Groups::default();
    for mut job in queue {
        if let Some(image) = raster::decode_rgba(job.format, &job.bytes) {
            if config.previews {
                job.preview = encode_preview(&image);
            }
            if config.triage {
                label(&mut job, &image, &mut groups);
            }
        }
        if done.send(job).is_err() {
            return;
        }
    }
}

fn label(job: &mut AnnotationJob, image: &PixelImage, groups: &mut Groups) {
    let held_rows = raster::rows_held(job.format, image);
    if held_rows < image.height() {
        job.missing_rows.push([held_rows, image.height()]);
    }
    if job.missing_rows.is_empty() {
        groups.describe(&mut job.annotation, image);
    } else {
        let shown = image.without_rows(&job.missing_rows);
        job.annotation.score = Some(triage::decide(&shown));
    }
}

const MAX_PREVIEW_EDGE: u32 = 256;
const PREVIEW_QUALITY: u8 = 80;

fn encode_preview(image: &PixelImage) -> Option<Vec<u8>> {
    let (width, height) = preview_size(image.width(), image.height())?;
    let rgb = resample(image, width, height);
    let (width, height) = (u16::try_from(width).ok()?, u16::try_from(height).ok()?);
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, PREVIEW_QUALITY)
        .encode(&rgb, width, height, jpeg_encoder::ColorType::Rgb)
        .ok()?;
    Some(jpeg)
}

fn preview_size(width: u32, height: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let longest = width.max(height).max(MAX_PREVIEW_EDGE);
    let scale = |edge: u32| {
        let scaled = u64::from(edge) * u64::from(MAX_PREVIEW_EDGE) / u64::from(longest);
        u32::try_from(scaled).unwrap_or(MAX_PREVIEW_EDGE).max(1)
    };
    Some((scale(width), scale(height)))
}

fn resample(image: &PixelImage, width: u32, height: u32) -> Vec<u8> {
    let columns: Vec<Range<usize>> = (0..width)
        .map(|column| source_span(column, width, image.width()))
        .collect();
    let mut rgb = Vec::new();
    for row in 0..height {
        let rows = source_span(row, height, image.height());
        for columns in &columns {
            rgb.extend(mean_color(image, columns, &rows));
        }
    }
    rgb
}

fn source_span(index: u32, target_len: u32, source_len: u32) -> Range<usize> {
    let [index, target_len, source_len] = [index, target_len, source_len].map(|len| len as usize);
    let start = index * source_len / target_len;
    let end = (index + 1) * source_len / target_len;
    start..end.max(start + 1)
}

fn mean_color(image: &PixelImage, columns: &Range<usize>, rows: &Range<usize>) -> [u8; 3] {
    let all_rows = image.pixels().chunks(image.width() as usize);
    let mut sums = [0_u64; 3];
    for row in all_rows.skip(rows.start).take(rows.len()) {
        for pixel in &row[columns.clone()] {
            for (sum, value) in sums.iter_mut().zip(composite_over_white(*pixel)) {
                *sum += u64::from(value);
            }
        }
    }
    let count = (columns.len() * rows.len()) as u64;
    sums.map(|sum| u8::try_from(sum / count).unwrap_or(u8::MAX))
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
                free.insert(NotedFile {
                    file,
                    is_recovered: false,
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
        let times: Vec<i64> = [&capture.taken, &capture.modified]
            .into_iter()
            .flatten()
            .filter_map(|text| parse_calendar_seconds(text))
            .chain(finding.timestamps.modified.map(unix_seconds))
            .collect();
        let is_probable = |file: &LostFile| {
            Format::of_name(&file.name) == Some(finding.format)
                && file.timestamps.modified.is_some_and(|written| {
                    times
                        .iter()
                        .any(|&time| matches_capture_time(written, time))
                })
        };

        let mut best: Option<&LostFile> = None;
        let from_size = self.files.range_mut((size, Box::default())..);
        for (_, noted) in from_size.take_while(|((held, _), _)| *held == size) {
            let file = &noted.file;
            if is_probable(file) {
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
        let mut lost: Vec<LostFile> = self
            .files
            .into_iter()
            .filter(|(key, noted)| !noted.is_recovered && !self.current.contains(key))
            .map(|(_, noted)| noted.file)
            .collect();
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
