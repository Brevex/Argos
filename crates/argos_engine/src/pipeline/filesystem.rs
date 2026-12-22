//! Stage C: recovering deleted files from every volume the sweep located.
//!
//! Filesystem metadata is the strongest evidence a scan has — it names the
//! file, dates it and says which extents held it — so this stage runs before
//! anything that has to re-derive those facts from the bytes.

use std::collections::HashSet;
use std::io::{Read, Seek};

use super::{Counter, Run, read_exact_at};
use crate::carve::reassemble::Assembled;
use crate::carve::{self, Scratch, Verdict};
use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Stage, Timestamps};
use crate::fs::apfs::Apfs;
use crate::fs::btrfs::Btrfs;
use crate::fs::ext4::Ext4;
use crate::fs::fat::Fat;
use crate::fs::ntfs::{self, Ntfs};
use crate::fs::volumes::{self, Sweep};
use crate::fs::{DeletedFile, FsKind, Volume};
use crate::session::{ScanEvent, Unit};

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Recovers deleted files from every volume the sweep located, current and
    /// residual, plus the orphaned NTFS records left behind by a re-format.
    pub(super) fn recover_filesystems(&mut self, mut residue: Sweep) {
        let found = self.recover_deleted(&mut residue);
        self.report.volumes = residue.volumes;
        self.report
            .coverage
            .residue_census
            .count_instants(&self.report.lost_files);
        self.progress.emit(ScanEvent::StageFinished {
            stage: Stage::Filesystem,
            findings: found.len() as u64,
        });
        self.findings.extend(found);
    }

    fn recover_deleted(&mut self, sweep: &mut Sweep) -> Vec<Finding> {
        let view = &mut self.views[0];
        // Before anything is resolved against them: an anchor is a sector that
        // parsed, and the sweep cannot tell the boot sector at a volume's
        // start from the copy at its end, or either from 512 bytes that
        // satisfied the checks by chance.
        let geometries = confirm_volumes(view, &mut sweep.volumes, self.medium_len);
        let current = volumes::partition_tables(view, self.medium_len);
        sweep.mark_current(&current.unwrap_or_default());

        // One scratch for the whole stage: structural validation of a recovered
        // file reuses the same working memory as every other validation.
        let mut scratch = Scratch::new();
        let mut found = Vec::new();
        let coverage = &mut self.report.coverage;
        let geometry_of = |volume: &Volume| {
            geometries
                .iter()
                .find(|geometry| geometry.volume_offset == volume.range.start)
        };

        // Counted in volumes: one volume's metadata can take minutes to walk,
        // and a count of volumes is the only honest denominator this stage has
        // before it opens them.
        let counter = Counter::start(
            self.control,
            self.progress,
            Stage::Filesystem,
            sweep.volumes.len() as u64,
            Unit::Items,
        );
        for volume in &sweep.volumes {
            if !self.control.wait_while_paused(self.progress) {
                return found;
            }
            let files = deleted_files(view, *volume, geometry_of(volume));
            coverage.metadata_unconfirmed += confirm(view, files, &mut scratch, &mut found);
            counter.step();
        }

        // Orphaned `FILE` records store volume-relative cluster numbers, so
        // they can only be resolved against the volume they belong to.
        for &region in &sweep.ntfs_records {
            if !self.control.wait_while_paused(self.progress) {
                return found;
            }
            let census = &mut coverage.residue_census;
            let Some(geometry) = ntfs_over(&sweep.volumes, region).and_then(geometry_of) else {
                coverage.unattributed_residue += 1;
                // No geometry means no extents, and that is the whole of what
                // is missing: a record still names its file, states its size
                // and carries its times, none of which depend on where the
                // volume began.
                if let Ok(lost) = ntfs::orphan_records(view, region, census) {
                    self.report.lost_files.extend(lost);
                }
                continue;
            };
            coverage.attributed_residue += 1;
            let files = geometry.orphan_scan(view, region, census);
            coverage.metadata_unconfirmed +=
                confirm(view, files.unwrap_or_default(), &mut scratch, &mut found);
        }

        self.name_from_index_slack(sweep, &mut found);
        self.name_from_change_journal(&geometries, &mut found);
        found
    }

    /// Names findings from the `$FILE_NAME` copies a directory index kept.
    ///
    /// A directory that removes an entry leaves it in the index buffer's
    /// slack, so a file's name can survive when its own record's `$FILE_NAME`
    /// did not. The entry carries the MFT record number, which is what ties a
    /// name to a recovery — nothing here creates an extent, and a finding that
    /// already has a name keeps it, because its own record is the better
    /// evidence (`A-CONFIDENCE-HONEST`).
    fn name_from_index_slack(&mut self, sweep: &Sweep, found: &mut [Finding]) {
        let mut nameless: Vec<&mut Finding> = found
            .iter_mut()
            .filter(|finding| finding.name.is_none() && finding.source_object.is_some())
            .collect();
        if nameless.is_empty() {
            return;
        }

        let view = &mut self.views[0];
        let mut buf = Vec::new();
        for &region in &sweep.ntfs_indexes {
            if !self.control.wait_while_paused(self.progress) {
                return;
            }
            // An index entry numbers a record; a finding is identified by where
            // its record sat. The two meet only through the geometry of the
            // volume the index belongs to, so an index no located volume covers
            // names nothing rather than naming by coincidence.
            let Some(geometry) = ntfs_over(&sweep.volumes, region)
                .and_then(|volume| Ntfs::open(view, volume.range.start).ok().flatten())
            else {
                continue;
            };
            let len = usize::try_from(region.len).unwrap_or(0);
            buf.clear();
            buf.resize(len, 0);
            if len == 0 || read_exact_at(view, region.start.get(), &mut buf).is_err() {
                continue;
            }
            for ghost in ntfs::indx_names(&buf) {
                // Where that record number sits, for an unfragmented `$MFT`. A
                // fragmented one puts it elsewhere, and then this names nothing
                // — a miss, never a wrong name.
                let Some(at) = ghost
                    .mft_record
                    .checked_mul(u64::from(geometry.record_size))
                    .and_then(|offset| geometry.mft_offset.checked_add(offset))
                else {
                    continue;
                };
                for finding in &mut nameless {
                    if finding.name.is_none() && finding.source_object == Some(at.get()) {
                        finding.name = Some(ghost.name.clone().into_boxed_str());
                        if finding.timestamps == Timestamps::default() {
                            finding.timestamps = ghost.timestamps;
                        }
                    }
                }
            }
        }
    }

    /// Names and dates findings from what each volume's change journal
    /// recorded.
    ///
    /// The `$UsnJrnl:$J` stream is the only place an NTFS volume records
    /// *when* a file stopped existing — a `FILE` record keeps the times the
    /// file was made and last written, not the moment it was removed. So a
    /// batch of files deleted in one action is recognisable here and nowhere
    /// else, as a run of entries sharing a timestamp.
    ///
    /// Nothing here creates an extent or raises a tier. An event is evidence
    /// that a file was deleted, which is not evidence that its bytes survived,
    /// and a finding that already carries a name from its own record keeps it
    /// (`A-CONFIDENCE-HONEST`).
    fn name_from_change_journal(&mut self, geometries: &[Ntfs], found: &mut [Finding]) {
        if found.iter().all(|finding| finding.source_object.is_none()) {
            return;
        }
        for geometry in geometries {
            if !self.control.wait_while_paused(self.progress) {
                return;
            }
            let Ok(events) = geometry.change_journal(&mut self.views[0]) else {
                continue;
            };
            self.report.coverage.journal_deletions += events.len() as u64;
            for event in events {
                for finding in found
                    .iter_mut()
                    .filter(|finding| finding.source_object == Some(event.source_object))
                {
                    if finding.name.is_none() {
                        finding.name = Some(event.event.name.clone().into_boxed_str());
                    }
                    // The deletion time is a fact about the event, not about
                    // the file's own timestamps, so it never overwrites one.
                    if finding.deleted.is_none() {
                        finding.deleted = event.event.timestamp;
                    }
                }
            }
        }
    }
}

/// The confirmed NTFS volume `region` lies in, if any.
fn ntfs_over(volumes: &[Volume], region: ByteRange) -> Option<&Volume> {
    volumes
        .iter()
        .find(|volume| volume.kind == FsKind::Ntfs && volume.range.contains(region))
}

/// Confirms every anchor that can be confirmed against the volume it claims,
/// in place, and returns the geometry of each NTFS volume.
///
/// The residue sweep reports a volume for any sector that parses as an NTFS
/// boot sector, and three different things do:
///
/// - the boot sector at a volume's first sector, which is what it looks like;
/// - the copy NTFS keeps in the volume's **last** sector, byte-identical, which
///   read as a start puts the volume and its `$MFT` almost a volume's length
///   past where they are;
/// - 512 bytes that satisfied the structural checks by coincidence, which a
///   sweep of a terabyte produces in quantity.
///
/// Only the first is usable as it stands, and nothing in the bytes tells them
/// apart. [`Ntfs::locate`] settles it by reading the `$MFT` each
/// interpretation implies: the one with a real record behind it is the volume.
/// A copy is corrected to the volume it belongs to — so the two ends of one
/// volume name one volume — and a coincidence is dropped rather than offered
/// to the stages that resolve extents against a volume's geometry
/// (`A-CONFIDENCE-HONEST`).
///
/// The same reasoning applies to an ext superblock, which is a sixteen-bit
/// magic and some numbers: [`Ext4::locate`] confirms one by reading the root
/// directory the anchor implies, and an anchor with no filesystem behind it is
/// dropped rather than opened and journal-walked. On a terabyte that is the
/// difference between minutes and hours.
///
/// The geometries are handed on rather than re-derived from each volume's
/// start, because the case this exists for is a primary boot sector a later
/// format overwrote: reading it again would read the sector that is gone.
fn confirm_volumes<V: Read + Seek>(
    view: &mut V,
    volumes: &mut Vec<Volume>,
    medium_len: u64,
) -> Vec<Ntfs> {
    let mut geometries = Vec::new();
    // Unreadable counts as unconfirmed: nothing may be resolved against a
    // geometry that cannot be checked.
    volumes.retain_mut(|volume| match volume.kind {
        FsKind::Ntfs => {
            let Ok(Some(geometry)) = Ntfs::locate(view, volume.range.start) else {
                return false;
            };
            let remaining = medium_len.saturating_sub(geometry.volume_offset.get());
            volume.range =
                ByteRange::new(geometry.volume_offset, geometry.volume_bytes.min(remaining));
            volume.allocation_bytes = geometry.cluster_bytes;
            geometries.push(geometry);
            true
        }
        FsKind::Ext4 => matches!(Ext4::locate(view, volume.range.start), Ok(Some(_))),
        FsKind::Fat32 | FsKind::ExFat | FsKind::Apfs | FsKind::Btrfs => true,
    });
    // Stable: of the volumes over one range, the one found at its own start stays
    // ahead of those a copy elsewhere led to.
    volumes.sort_by_key(|volume| volume.range);
    let mut seen = HashSet::new();
    volumes.retain(|volume| seen.insert(*volume));
    geometries.sort_by_key(|geometry| geometry.volume_offset);
    geometries.dedup();
    geometries
}

/// What one located volume's metadata still says about deleted files.
///
/// `ntfs` is the geometry [`confirm_volumes`] established for an NTFS volume.
fn deleted_files<V: Read + Seek>(
    view: &mut V,
    volume: Volume,
    ntfs: Option<&Ntfs>,
) -> Vec<DeletedFile> {
    let at = volume.range.start;
    let files = match volume.kind {
        FsKind::Ntfs => ntfs.and_then(|fs| fs.recover_deleted(view).ok()),
        FsKind::Ext4 => Ext4::open(view, at)
            .ok()
            .flatten()
            .and_then(|fs| fs.recover_from_journal(view).ok()),
        FsKind::Fat32 | FsKind::ExFat => Fat::open(view, at)
            .ok()
            .flatten()
            .and_then(|fs| fs.recover_deleted(view).ok()),
        FsKind::Apfs => Apfs::open(view, at)
            .ok()
            .flatten()
            .and_then(|fs| fs.recover_deleted(view).ok()),
        // Two paths, and the second is the one that pays on a used volume: the
        // backup-root ring reaches four generations, while copy-on-write leaves
        // a deleted file's leaf on the surface long after the ring has rotated
        // past it. Both are diffed against the live trees, so a file that still
        // exists is never reported as deleted.
        FsKind::Btrfs => Btrfs::open(view, at).ok().flatten().and_then(|fs| {
            let live = fs.live(view).ok()?;
            let mut files = fs.recover_deleted(view, &live).ok()?;
            files.extend(
                fs.orphan_scan(view, &live, volume.range)
                    .unwrap_or_default(),
            );
            Some(files)
        }),
    };
    files.unwrap_or_default()
}

/// Turns what a filesystem claims about deleted files into findings, and
/// returns how many claims the medium did not confirm.
///
/// Metadata that survives a format can point anywhere: at a boot sector, at
/// clusters since reallocated, at nothing. So each claim is checked twice. The
/// signature must be there, and the *assembled* extents must pass the format's
/// state machine — the same validation a carved candidate has to pass. A tier
/// is a statement about evidence, so the strongest tier cannot be the least
/// checked one (A-CONFIDENCE-HONEST).
///
/// A file whose bytes are there but whose structure breaks — the shape a
/// spliced hole or a reallocated run produces — is still reported, because the
/// metadata is real evidence that a file lived here, but it is reported as the
/// partial recovery it is.
///
/// The count is what separates "the clusters were reused" from "the metadata
/// is gone".
fn confirm<V: Read + Seek>(
    view: &mut V,
    files: Vec<DeletedFile>,
    scratch: &mut Scratch,
    found: &mut Vec<Finding>,
) -> u64 {
    let (before, claims) = (found.len(), files.len());
    found.extend(files.into_iter().filter_map(|file| {
        let mut prefix = [0_u8; carve::MAX_SIGNATURE_BYTES];
        let first = file.extents.first()?.start.get();
        read_exact_at(view, first, &mut prefix).ok()?;
        let format = carve::identify(&prefix)?;

        let mut finding = Finding {
            declared_size: Some(file.size),
            timestamps: file.timestamps,
            name: file.name.map(String::into_boxed_str),
            source_object: file.source_object,
            ..Finding::new(format, Stage::Filesystem, file.confidence, file.extents)
        };
        // Whole means: the metadata's own size fits in what was recovered, and
        // the assembled bytes really are an image. Trailing slack past the
        // image's end is not a truncation — some cameras append to their own
        // files — so any complete verdict counts.
        let recovered = finding.length();
        let whole = file.size <= recovered && {
            let mut bytes = Assembled::new(view, &finding.extents);
            let start = ByteOffset::new(0);
            matches!(
                carve::validate(format, &mut bytes, start, recovered, scratch),
                Ok(Verdict::Complete { .. })
            )
        };
        if !whole {
            finding.confidence = Confidence::PartialOrThumbnail;
        }
        Some(finding)
    }));
    (claims - (found.len() - before)) as u64
}
