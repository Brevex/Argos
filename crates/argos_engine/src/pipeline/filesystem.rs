//! Recovering deleted files from every volume the sweep located.
//!
//! File system metadata is the strongest evidence there is: it names the file,
//! dates it and says which extents held it. So this runs before anything that
//! has to derive those facts from the bytes.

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
    /// Recovers deleted files from every volume the sweep located, and from the
    /// NTFS records a format left without a volume.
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
        // First, because everything below resolves offsets against these
        // volumes.
        let geometries = confirm_volumes(view, &mut sweep.volumes, self.medium_len);
        let current = volumes::partition_tables(view, self.medium_len);
        sweep.mark_current(&current.unwrap_or_default());

        let mut scratch = Scratch::new();
        let mut found = Vec::new();
        let coverage = &mut self.report.coverage;
        let geometry_of = |volume: &Volume| {
            geometries
                .iter()
                .find(|geometry| geometry.volume_offset == volume.range.start)
        };

        // Counted in volumes, the only number known before they are opened.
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

        // Orphaned `FILE` records count clusters from the start of their
        // volume, so they are resolved against the volume they belong to.
        for &region in &sweep.ntfs_records {
            if !self.control.wait_while_paused(self.progress) {
                return found;
            }
            let census = &mut coverage.residue_census;
            let Some(geometry) = ntfs_over(&sweep.volumes, region).and_then(geometry_of) else {
                coverage.unattributed_residue += 1;
                // Without a geometry there are no extents, but a record still
                // names its file and says its size and its times.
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

    /// Names findings from the `$FILE_NAME` copies directory indexes kept.
    ///
    /// An entry removed from a directory stays in the slack of the index
    /// buffer, with the number of the record it belonged to. So a name can
    /// survive when the record lost its own. A finding that has a name keeps
    /// it, because its own record is the better evidence, and nothing here
    /// creates an extent (`A-CONFIDENCE-HONEST`).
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
            // An entry gives a record number and a finding the place of its
            // record. Only the geometry of the index's own volume relates the
            // two.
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
                // Where that record lies when `$MFT` is in one piece. When it
                // is not, this names nothing, and never the wrong file.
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

    /// Names and dates findings from the change journal of each volume.
    ///
    /// `$UsnJrnl:$J` is the only place where NTFS records when a file was
    /// deleted. A `FILE` record keeps when it was made and last written.
    ///
    /// An event proves that a file was deleted and not that its bytes survive,
    /// so nothing here creates an extent or raises a tier, and a finding that
    /// has a name keeps it (`A-CONFIDENCE-HONEST`).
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

/// Checks every volume of the sweep against the structures it implies, corrects
/// or drops it, and returns the geometry of each NTFS volume.
///
/// Three things parse as an NTFS boot sector: the one at the start of a volume,
/// the copy at its end, and 512 bytes that happen to look like one, of which a
/// terabyte holds many. Nothing in them tells them apart. [`Ntfs::locate`]
/// does, by reading the `$MFT` each reading implies: a copy is corrected to the
/// volume it belongs to, and a coincidence is dropped (`A-CONFIDENCE-HONEST`).
/// [`Ext4::locate`] does the same for a superblock, through the root directory.
/// Without it, a scan would open and walk every coincidence, which takes hours
/// on a terabyte.
///
/// The geometries are handed on because the boot sector at the start may be
/// gone, written over by a later format.
fn confirm_volumes<V: Read + Seek>(
    view: &mut V,
    volumes: &mut Vec<Volume>,
    medium_len: u64,
) -> Vec<Ntfs> {
    let mut geometries = Vec::new();
    // What cannot be read is not confirmed.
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
    // Stable: a volume found at its own start stays ahead of the same one found
    // through a copy.
    volumes.sort_by_key(|volume| volume.range);
    let mut seen = HashSet::new();
    volumes.retain(|volume| seen.insert(*volume));
    geometries.sort_by_key(|geometry| geometry.volume_offset);
    geometries.dedup();
    geometries
}

/// What the metadata of one volume still says about deleted files. `ntfs` is
/// what [`confirm_volumes`] established for an NTFS one.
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
        // Two ways, and on a used volume the second finds more: the backup
        // roots go back four generations, while a stale leaf stays on the
        // medium long after that. Both are compared with the live trees, so no
        // file that still exists is reported.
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

/// Turns what a file system says about deleted files into findings, and returns
/// how many of its claims the medium did not confirm.
///
/// Metadata that survives a format can point anywhere. So the signature must be
/// there, and the assembled extents must pass the format's state machine, as a
/// carved candidate must: the strongest tier cannot be the least checked one
/// (`A-CONFIDENCE-HONEST`). A file whose bytes are there and whose structure
/// breaks is reported as the partial recovery it is.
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
        // Whole when the size the metadata gives was recovered and the bytes
        // are an image. Some cameras append to their files, so what follows the
        // image is no fault.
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
