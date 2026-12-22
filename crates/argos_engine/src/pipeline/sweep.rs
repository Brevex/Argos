//! Stages A, B and D: reading the medium once, and validating what looked
//! like an image.
//!
//! The sweep detects everything a buffer alone can show: image signatures and
//! filesystem anchors. Buffers travel between the reader and the workers
//! through a pool channel, so the queue both bounds memory and applies
//! backpressure (`M-MEM-REUSE`, `M-THROUGHPUT`).
//!
//! A magic-byte hit is not a recovery. Every candidate is then driven through
//! its format's state machine, and only a stream that validates end to end
//! becomes a contiguous-carve finding.

use std::io::{Read, Seek};
use std::panic;
use std::thread;

use crossbeam_channel::{Receiver, Sender};

use super::{Counter, Run, read_exact_at, share_out};
use crate::carve::reassemble::{self, Broken};
use crate::carve::{self, Candidate, Detector, SIGNATURE_OVERLAP_BYTES, Scratch, Verdict};
use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Format, Stage};
use crate::fs::volumes::{self, WINDOW_OVERLAP_BYTES};
use crate::manifest::Ceiling;
use crate::session::{ScanEvent, Unit};

/// Bytes carried between consecutive chunks so a structure straddling the
/// boundary is still found whole: the larger of what the two detectors need.
const CHUNK_OVERLAP_BYTES: usize = if WINDOW_OVERLAP_BYTES > SIGNATURE_OVERLAP_BYTES {
    WINDOW_OVERLAP_BYTES
} else {
    SIGNATURE_OVERLAP_BYTES
};

/// Bytes re-read individually when a whole chunk fails to read, so damage is
/// reported at this granularity instead of a whole chunk's worth.
const RETRY_SPAN_BYTES: usize = 64 * 1024;

/// Cap on signature hits one worker collects during a sweep.
///
/// Candidates are held in memory until validation, so a medium whose free
/// space is a repeated signature would otherwise exhaust memory before the
/// scan could report anything (A-BOUNDED-ALLOC). A 4 TB disk of 3 MB photos
/// holds under two million files, so a worker reaching this has found a
/// pattern, not a library; the overflow is reported, never silently dropped.
const MAX_CANDIDATES_PER_WORKER: usize = 2_000_000;

/// One chunk of the medium on its way from the reader to a worker.
struct Chunk {
    start: ByteOffset,
    buf: Vec<u8>,
}

/// What one full-surface sweep found.
#[derive(Default)]
pub(super) struct Swept {
    pub(super) candidates: Vec<Candidate>,
    pub(super) residue: volumes::Sweep,
    /// Whether a detector hit its cap and stopped collecting.
    truncated: bool,
}

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Reads the medium once and detects, in parallel, everything detectable
    /// from a buffer alone.
    pub(super) fn sweep(&mut self) -> Swept {
        self.progress.emit(ScanEvent::StageStarted {
            stage: Stage::Carve,
            unit: Unit::Bytes,
            total: self.range.len,
        });

        let depth = self.config.queue_depth();
        let (free_tx, free_rx) = crossbeam_channel::bounded::<Vec<u8>>(depth);
        for _ in 0..depth {
            // A send into a channel with free capacity cannot fail.
            let _ = free_tx.send(Vec::new());
        }
        let (chunk_tx, chunk_rx) = crossbeam_channel::bounded::<Chunk>(depth);

        let mut swept = thread::scope(|scope| {
            let (stages, control, medium_len) = (self.config.stages, self.control, self.medium_len);
            let mut workers = Vec::with_capacity(self.config.workers.get());
            for _ in 0..self.config.workers.get() {
                let (chunks, recycle) = (chunk_rx.clone(), free_tx.clone());
                workers.push(scope.spawn(move || {
                    let detector = Detector::new();
                    let mut found = Swept::default();
                    while let Ok(Chunk { start, buf }) = chunks.recv() {
                        if control.is_cancelled() {
                            break;
                        }
                        if stages.carving {
                            found.truncated |= !detector.hits_in(
                                &buf,
                                start,
                                MAX_CANDIDATES_PER_WORKER,
                                &mut found.candidates,
                            );
                        }
                        if stages.filesystem {
                            let residue = &mut found.residue;
                            found.truncated |=
                                !volumes::scan_window(&buf, start, medium_len, residue);
                        }
                        // Return the buffer to the pool; a closed pool means
                        // the reader is gone and this worker is about to be
                        // too.
                        if recycle.send(buf).is_err() {
                            break;
                        }
                    }
                    found
                }));
            }
            // Only the workers may hold these, or the reader waits on itself.
            drop(chunk_rx);
            drop(free_tx);

            self.read_chunks(&chunk_tx, &free_rx);
            drop(chunk_tx);

            let mut all = Swept::default();
            for worker in workers {
                // A worker that panicked is a bug in a detector, and a bug
                // means stop rather than report a partial surface as complete.
                let found = worker
                    .join()
                    .unwrap_or_else(|bug| panic::resume_unwind(bug));
                all.candidates.extend(found.candidates);
                all.residue.merge(found.residue);
                all.truncated |= found.truncated;
            }
            all
        });

        swept.candidates.sort_unstable();
        swept.candidates.dedup();
        swept.residue.normalize();
        if swept.truncated {
            self.report.coverage.ceilings.insert(Ceiling::Detection);
        }
        self.progress.emit(ScanEvent::StageFinished {
            stage: Stage::Carve,
            findings: swept.candidates.len() as u64,
        });
        swept
    }

    /// The sequential reader: the only thing in the pipeline that touches the
    /// medium during the sweep.
    fn read_chunks(&mut self, chunks: &Sender<Chunk>, pool: &Receiver<Vec<u8>>) {
        let (start, end) = (self.range.start.get(), self.range.end_saturating().get());
        let mut pos = start;
        while pos < end {
            if !self.control.wait_while_paused(self.progress) {
                return;
            }
            let Ok(mut buf) = pool.recv() else {
                return;
            };
            let want = usize::try_from(end - pos)
                .unwrap_or(usize::MAX)
                .min(self.config.chunk_bytes);
            // Deliberately no `clear()` first: a pooled buffer already has the
            // previous chunk's length, so `resize` is a no-op and the reader
            // skips a chunk-sized memset it would immediately overwrite.
            // `fill_chunk` leaves no stale byte behind: every byte is either
            // read from the medium or explicitly zeroed as unreadable.
            buf.resize(want, 0);
            self.fill_chunk(pos, &mut buf);

            let chunk = Chunk {
                start: ByteOffset::new(pos),
                buf,
            };
            if chunks.send(chunk).is_err() {
                return;
            }
            let read_to = pos.saturating_add(want as u64);
            self.report.coverage.bytes_swept = read_to - start;
            self.progress.emit(ScanEvent::StageProgress {
                stage: Stage::Carve,
                unit: Unit::Bytes,
                done: read_to - start,
                total: self.range.len,
            });
            if read_to >= end {
                return;
            }
            // Step back by the overlap so a structure straddling the boundary
            // is whole in the next chunk. The chunk size is validated to
            // exceed it.
            pos = read_to - CHUNK_OVERLAP_BYTES as u64;
        }
    }

    /// Fills `buf` from `at`, recording what the medium refused to give.
    ///
    /// A failed span is zeroed rather than left stale and its range is
    /// recorded; every finding overlapping a recorded range is dropped before
    /// reporting, so no zero ever reaches an artifact.
    fn fill_chunk(&mut self, at: u64, buf: &mut [u8]) {
        let view = &mut self.views[0];
        if read_exact_at(view, at, buf).is_ok() {
            return;
        }
        // Something in this chunk is unreadable. Narrow it down so the damage
        // is reported at retry-span granularity and the readable rest is still
        // swept.
        for (index, span) in buf.chunks_mut(RETRY_SPAN_BYTES).enumerate() {
            let offset = at.saturating_add((index * RETRY_SPAN_BYTES) as u64);
            if read_exact_at(view, offset, span).is_err() {
                span.fill(0);
                let range = ByteRange::new(ByteOffset::new(offset), span.len() as u64);
                self.report.unreadable.push(range);
                self.progress.emit(ScanEvent::RegionUnreadable { range });
            }
        }
    }

    /// Drives every signature hit through its format's state machine.
    ///
    /// Each worker owns one view of the medium, so validation is parallel
    /// without the views ever being shared. A hit that fails to validate is
    /// counted, never reported: a magic number is not evidence.
    pub(super) fn validate(&mut self, candidates: &[Candidate]) {
        // Announced even when there is nothing to do, so the stage order a
        // client sees is the stage order that ran.
        let counter = Counter::start(
            self.control,
            self.progress,
            Stage::Validation,
            candidates.len() as u64,
            Unit::Items,
        );
        let medium_end = self.range.end_saturating().get();
        let workers = self.views.iter_mut().map(Validator::new).collect();
        let workers = share_out(
            candidates,
            workers,
            || !self.control.wait_while_paused(self.progress),
            |worker, _, candidate| {
                worker.validate(*candidate, medium_end);
                counter.step();
            },
        );

        let (mut found, mut broken) = (Vec::new(), Vec::new());
        for worker in workers {
            found.extend(worker.found);
            broken.extend(worker.broken);
            self.report.rejected_candidates += worker.rejected;
        }
        // Deterministic order, so the stage that follows does not depend on
        // which worker finished first.
        broken.sort_unstable_by_key(|entry: &Broken| (entry.header, entry.break_at));
        self.report.fragmentation = broken;
        self.progress.emit(ScanEvent::StageFinished {
            stage: Stage::Validation,
            findings: found.len() as u64,
        });
        self.findings.extend(found);
    }
}

/// One validating thread: its view of the medium, its working memory, and what
/// it has established.
struct Validator<'a, V> {
    view: &'a mut V,
    scratch: Scratch,
    /// The images that validated, and the thumbnails that did.
    found: Vec<Finding>,
    /// Where each stream that broke stopped being its file. This is what
    /// reassembly starts from, so it comes from the entropy decoder rather
    /// than the marker grammar (see [`reassemble::locate_break`]).
    broken: Vec<Broken>,
    /// Candidates that produced no finding at all.
    rejected: u64,
}

impl<'a, V: Read + Seek> Validator<'a, V> {
    fn new(view: &'a mut V) -> Self {
        Self {
            view,
            scratch: Scratch::new(),
            found: Vec::new(),
            broken: Vec::new(),
            rejected: 0,
        }
    }

    /// Validates one candidate.
    ///
    /// A candidate that breaks is not simply discarded: it may still carry an
    /// embedded thumbnail, and it always carries a fragmentation point, which
    /// is the only thing that makes reassembly tractable.
    fn validate(&mut self, candidate: Candidate, medium_end: u64) {
        let (format, start) = (candidate.format, candidate.offset);
        let limit = medium_end.min(start.get().saturating_add(carve::MAX_IMAGE_BYTES));
        let Ok(verdict) = carve::validate(format, self.view, start, limit, &mut self.scratch)
        else {
            // A candidate we cannot read is a candidate we cannot report.
            self.rejected += 1;
            return;
        };

        let before = self.found.len();
        let thumbnail = match verdict {
            Verdict::Complete { length, thumbnail } => {
                self.found.push(Finding::new(
                    format,
                    Stage::Carve,
                    Confidence::ContiguousCarve,
                    [ByteRange::new(start, length)],
                ));
                thumbnail
            }
            Verdict::Corrupt { thumbnail, .. } => {
                let broken = reassemble::locate_break(
                    self.view,
                    start,
                    format,
                    medium_end,
                    &mut self.scratch,
                );
                self.broken.extend(broken.ok().flatten());
                thumbnail
            }
        };
        if let Some(thumb) = thumbnail
            && let Ok(Some(length)) =
                carve::validate_thumbnail(self.view, thumb, medium_end, &mut self.scratch)
        {
            self.found.push(Finding {
                parent: Some(start),
                ..Finding::new(
                    Format::Jpeg,
                    Stage::Carve,
                    Confidence::PartialOrThumbnail,
                    [ByteRange::new(thumb.offset, length)],
                )
            });
        }
        if self.found.len() == before {
            self.rejected += 1;
        }
    }
}
