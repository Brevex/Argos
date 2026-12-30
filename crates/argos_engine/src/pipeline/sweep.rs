//! Reading the medium once, and validating what looked like an image.
//!
//! The sweep detects everything a buffer alone can show: image signatures, file
//! system structures, and the blocks that are blank or hold the data of a JPEG.
//! Buffers go back and forth between the reader and the workers, so their
//! number bounds both memory and how far the reader runs ahead (`M-MEM-REUSE`,
//! `M-THROUGHPUT`).
//!
//! A signature is not a recovery. Every candidate goes through its format's
//! state machine, and only one that validates to its end becomes a finding.

use std::collections::{BTreeSet, HashSet};
use std::io::{Read, Seek};
use std::ops::Range;
use std::panic;
use std::thread;

use crossbeam_channel::{Receiver, Sender};

use super::{Cached, Counter, Run, judge, photographs, read_exact_at, share_out};
use crate::carve::blocks::{BLOCK_BYTES, Surface};
use crate::carve::reassemble::Broken;
use crate::carve::{self, Candidate, Detector, SIGNATURE_OVERLAP_BYTES, Scratch, Verdict, jpeg};
use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Format, Spans, Stage};
use crate::fs::Volume;
use crate::fs::volumes::{self, WINDOW_OVERLAP_BYTES};
use crate::manifest::Ceiling;
use crate::session::{ScanEvent, Stages, Unit};

/// Bytes two consecutive chunks share, so that what lies across the boundary is
/// whole in one of them.
const CHUNK_OVERLAP_BYTES: usize = WINDOW_OVERLAP_BYTES;
const _: () = assert!(CHUNK_OVERLAP_BYTES >= SIGNATURE_OVERLAP_BYTES);
const _: () = assert!(CHUNK_OVERLAP_BYTES >= BLOCK_BYTES);

/// Bytes of a chunk that every detector looks at before any of them goes on.
///
/// As many fit the cache of one processor, so they come out of memory once and
/// not once for each detector, which is most of what looking at them costs.
const PART_BYTES: usize = 128 * 1024;

/// Bytes read at a time when a whole chunk fails to read, so that damage costs
/// what is around it and not a chunk.
const RETRY_SPAN_BYTES: usize = 64 * 1024;

/// Most signature hits one worker keeps in a sweep.
///
/// They stay in memory until validation, and a medium filled with one repeated
/// signature must not exhaust it (`A-BOUNDED-ALLOC`). A 4 TB disk full of 3 MB
/// photographs holds fewer. The report says when the limit was reached.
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
    pub(super) surface: Surface,
    /// The limits it reached, each of which left out something of what it says.
    pub(super) ceilings: BTreeSet<Ceiling>,
}

impl Swept {
    /// Adds what `part` of the medium, which begins at `start`, shows of what
    /// the `stages` of the run need.
    fn look_at(&mut self, part: &[u8], start: ByteOffset, detector: &Detector, stages: Stages) {
        let (images, residue) = (&mut self.candidates, &mut self.residue);
        if stages.carving && !detector.hits_in(part, start, MAX_CANDIDATES_PER_WORKER, images) {
            self.ceilings.insert(Ceiling::Detection);
        }
        if stages.filesystem && !volumes::scan_window(part, start, residue) {
            self.ceilings.insert(Ceiling::Metadata);
        }
        self.surface.scan(part, start);
    }
}

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Reads the medium once and detects, in parallel, what a buffer alone can
    /// show.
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
            let (stages, control) = (self.config.stages, self.control);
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
                        for from in (0..buf.len()).step_by(PART_BYTES) {
                            let end = buf.len().min(from + PART_BYTES + CHUNK_OVERLAP_BYTES);
                            let part = &buf[from..end];
                            let start = ByteOffset::new(start.get() + from as u64);
                            found.look_at(part, start, &detector, stages);
                        }
                        // A closed pool means that the reader is gone.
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
                // A worker that panicked met a bug, and a surface searched in
                // part must not pass for a whole one.
                let found = worker
                    .join()
                    .unwrap_or_else(|bug| panic::resume_unwind(bug));
                all.candidates.extend(found.candidates);
                all.residue.merge(found.residue);
                all.surface.merge(found.surface);
                all.ceilings.extend(found.ceilings);
            }
            all
        });

        swept.candidates.sort_unstable();
        swept.candidates.dedup();
        swept.residue.normalize();
        swept.surface.normalize();
        self.report.coverage.ceilings.extend(&swept.ceilings);
        self.progress.emit(ScanEvent::StageFinished {
            stage: Stage::Carve,
            findings: swept.candidates.len() as u64,
        });
        swept
    }

    /// The sequential reader: during the sweep, nothing else touches the
    /// medium.
    fn read_chunks(&mut self, chunks: &Sender<Chunk>, pool: &Receiver<Vec<u8>>) {
        let (start, end) = (self.range.start.get(), self.range.end_saturating().get());
        let mut pos = start;
        // How many of the damaged ranges were told of.
        let mut told = 0;
        while pos < end {
            if !self.control.wait_while_paused(self.progress) {
                break;
            }
            let Ok(mut buf) = pool.recv() else {
                break;
            };
            let want = usize::try_from(end - pos)
                .unwrap_or(usize::MAX)
                .min(self.config.chunk_bytes);
            // Not cleared first: a buffer from the pool has this length
            // already, and clearing it would write a chunk of zeros for
            // nothing. `fill_chunk` writes every byte.
            buf.resize(want, 0);
            self.fill_chunk(pos, &mut buf);

            let chunk = Chunk {
                start: ByteOffset::new(pos),
                buf,
            };
            if chunks.send(chunk).is_err() {
                break;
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
                break;
            }
            // A chunk is larger than the overlap, or this would not advance.
            pos = read_to - CHUNK_OVERLAP_BYTES as u64;
            told = self.tell_of_damage(told, pos);
        }
        self.tell_of_damage(told, u64::MAX);
    }

    /// Fills `buf` from `at`, and records what the medium refused to give.
    ///
    /// That is filled with zeros. No artifact ever holds them, because a finding
    /// ends before the first recorded range it meets.
    fn fill_chunk(&mut self, at: u64, buf: &mut [u8]) {
        let view = &mut self.views[0];
        if read_exact_at(view, at, buf).is_ok() {
            return;
        }
        // Read again in small spans: what can be read is searched.
        let mut failed: Vec<Range<usize>> = Vec::new();
        for start in (0..buf.len()).step_by(RETRY_SPAN_BYTES) {
            let end = buf.len().min(start + RETRY_SPAN_BYTES);
            if read_exact_at(view, at + start as u64, &mut buf[start..end]).is_err() {
                match failed.last_mut() {
                    Some(before) if before.end == start => before.end = end,
                    _ => failed.push(start..end),
                }
            }
        }
        let failed = failed.into_iter();
        let damage: Vec<_> = failed.flat_map(|run| unread(view, at, buf, run)).collect();
        for run in damage {
            buf[run.clone()].fill(0);
            let (start, end) = (at + run.start as u64, at + run.end as u64);
            let unreadable = &mut self.report.unreadable;
            // Of the last chunk its end was read again, and what does not read
            // can go on from there.
            let before = unreadable.pop_if(|before| before.end_saturating().get() >= start);
            let start = before.map_or(start, |before| before.start.get().min(start));
            let end = before.map_or(end, |before| before.end_saturating().get().max(end));
            unreadable.push(ByteRange::new(ByteOffset::new(start), end - start));
        }
    }

    /// Tells of the damaged ranges behind the first `told` that nothing from
    /// `next` on can make any longer, and returns how many were told of by then.
    fn tell_of_damage(&self, told: usize, next: u64) -> usize {
        let new = self.report.unreadable.iter().skip(told);
        let over = new.take_while(|range| range.end_saturating().get() < next);
        over.fold(told, |told, &range| {
            self.progress.emit(ScanEvent::RegionUnreadable { range });
            told + 1
        })
    }

    /// Drives every signature hit through its format's state machine. One that
    /// fails is counted and not reported: a magic number is no evidence.
    pub(super) fn validate(&mut self, candidates: &[Candidate]) {
        // Announced even with nothing to do, so that a client sees every stage.
        let counter = Counter::start(
            self.control,
            self.progress,
            Stage::Validation,
            candidates.len() as u64,
            Unit::Items,
        );
        let medium_end = self.range.end_saturating().get();
        // What a file system gave back whole may lie in pieces. A decoder that
        // reads on past the first breaks off, or ends in what is not its file.
        let whole: HashSet<ByteOffset> = self
            .findings
            .iter()
            .filter(|finding| finding.confidence != Confidence::PartialOrThumbnail)
            .map(Finding::start)
            .collect();
        let damage = self.damage();
        let (volumes, floor) = (&*self.report.volumes, self.config.min_long_side);
        let views = self.views.iter_mut();
        let mut workers: Vec<_> = views
            .map(|view| Validator {
                view: Cached::new(view, &damage),
                whole: &whole,
                damage: &damage,
                volumes,
                floor,
                scratch: Scratch::new(),
                found: Vec::new(),
                broken: Vec::new(),
                torn: Vec::new(),
                cut: Vec::new(),
                rejected: 0,
            })
            .collect();
        share_out(
            candidates,
            &mut workers,
            || !self.control.wait_while_paused(self.progress),
            |worker, _, candidate| {
                worker.validate(*candidate, medium_end);
                counter.step();
            },
        );

        let (mut found, mut broken, mut cut) = (Vec::new(), Vec::new(), Vec::new());
        let mut torn: Vec<ByteRange> = Vec::new();
        for worker in workers {
            found.extend(worker.found);
            broken.extend(worker.broken);
            torn.extend(worker.torn);
            cut.extend(worker.cut);
            self.report.rejected_candidates += worker.rejected;
        }
        self.report.coverage.dropped_unreadable += cut.len() as u64;
        // Damage is no more than a hole in a photograph, whose end can lie behind
        // it. The chunks of a PNG are of no use without those before them.
        let (photographs, others): (Vec<Broken>, Vec<Broken>) = cut
            .into_iter()
            .partition(|broken| broken.format == Format::Jpeg);
        broken.extend(photographs);
        // The stage after this must not depend on which worker finished first.
        broken.sort_unstable_by_key(|entry: &Broken| (entry.header, entry.break_at));
        self.report.fragmentation = broken;
        self.torn = torn.into_iter().map(|image| (image.start, image)).collect();
        self.progress.emit(ScanEvent::StageFinished {
            stage: Stage::Validation,
            findings: found.len() as u64,
        });
        self.findings.extend(found);
        self.keep_beginnings(&others);
    }
}

/// What does not read of the `failed` part of `buf`, which lies at `at` on the
/// medium. The rest of it is read into `buf`.
///
/// It is read a block at a time. Behind one that fails the next is tried, then the
/// one two further, then four, and from the first that reads it goes back to where
/// the damage ends. So a thousand bad blocks in a row cost no more than eleven failed
/// reads, each of which can take a disk seconds. What reads between two bad places is
/// found unless it is shorter than the first of them.
fn unread<V: Read + Seek>(
    view: &mut V,
    at: u64,
    buf: &mut [u8],
    failed: Range<usize>,
) -> Vec<Range<usize>> {
    // Blocks as a disk counts them, which writes and loses them whole.
    let into = usize::try_from(at % BLOCK_BYTES as u64).unwrap_or(0);
    let start_of = |block: usize| {
        let start = (block * BLOCK_BYTES).saturating_sub(into);
        start.clamp(failed.start, failed.end)
    };
    let mut reads = |block: usize| {
        let part = start_of(block)..start_of(block + 1);
        read_exact_at(view, at + part.start as u64, &mut buf[part]).is_ok()
    };
    let end = (into + failed.end).div_ceil(BLOCK_BYTES);
    let mut block = (into + failed.start) / BLOCK_BYTES;
    let mut damage = Vec::new();
    while block < end {
        if reads(block) {
            block += 1;
            continue;
        }
        let (mut last, mut step) = (block, 1);
        while last + step < end && !reads(last + step) {
            last += step;
            step *= 2;
        }
        let ahead = end.min(last + step);
        let mut behind = ahead;
        while behind > last + 1 && reads(behind - 1) {
            behind -= 1;
        }
        damage.push(start_of(block)..start_of(behind));
        block = ahead + 1;
    }
    damage
}

/// One validating thread: its view of the medium, its working memory and what
/// it found.
struct Validator<'a, V> {
    view: Cached<'a, V>,
    /// Where the images begin that are recovered already.
    whole: &'a HashSet<ByteOffset>,
    /// What the sweep could not read.
    damage: &'a Spans,
    /// The volumes there are and were, on whose clusters files begin.
    volumes: &'a [Volume],
    /// Pixels on the long side of the smallest image that is searched for.
    floor: u32,
    scratch: Scratch,
    /// The images that validated, and the thumbnails that did.
    found: Vec<Finding>,
    /// The images that broke off, for reassembly to look for the rest.
    broken: Vec<Broken>,
    /// The whole ones that are among them all the same.
    torn: Vec<ByteRange>,
    /// The images that end at bytes that do not read. What comes next of them
    /// lies there.
    cut: Vec<Broken>,
    /// Candidates that produced no finding at all.
    rejected: u64,
}

impl<V: Read + Seek> Validator<'_, V> {
    /// Validates one candidate. One that breaks off is left for reassembly, and
    /// may still carry a thumbnail.
    fn validate(&mut self, candidate: Candidate, medium_end: u64) {
        let Candidate {
            offset: start,
            format,
        } = candidate;
        let mut limit = medium_end.min(start.get().saturating_add(carve::MAX_IMAGE_BYTES));
        let is_recovered = self.whole.contains(&start);
        let before = self.found.len();
        if !is_recovered {
            let known = self.damage.next_covered(start.get());
            let (view, scratch) = (&mut self.view, &mut self.scratch);
            let (verdict, readable) = judge(format, view, start, limit, known, scratch);
            match verdict {
                Verdict::Whole(length) => {
                    let image = ByteRange::new(start, length);
                    if format == Format::Jpeg {
                        let (view, scratch) = (&mut self.view, &mut self.scratch);
                        let torn =
                            photographs::torn(view, image, self.volumes, self.floor, scratch);
                        self.torn.extend(torn.map(|_| image));
                        self.broken.extend(torn);
                    }
                    self.found.push(Finding::new(
                        format,
                        Stage::Carve,
                        Confidence::ContiguousCarve,
                        [image],
                    ));
                }
                Verdict::Broken(broken)
                    if readable < limit && broken.break_at.get() == readable =>
                {
                    self.cut.push(broken);
                }
                Verdict::Broken(broken) => self.broken.push(broken),
                Verdict::Nothing => {}
            }
            limit = readable;
        }
        if format == Format::Jpeg
            && let Ok(Some(thumbnail)) =
                jpeg::thumbnail(&mut self.view, start, limit, &mut self.scratch)
        {
            self.found.push(Finding {
                parent: Some(start),
                ..Finding::new(
                    Format::Jpeg,
                    Stage::Carve,
                    Confidence::PartialOrThumbnail,
                    [thumbnail],
                )
            });
        }
        if self.found.len() == before && !is_recovered {
            self.rejected += 1;
        }
    }
}
