//! Recovering deleted files from every volume the sweep located.
//!
//! File system metadata is the strongest evidence there is: it names the file,
//! dates it and says which extents held it. So this runs before anything that
//! has to derive those facts from the bytes.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use super::sweep::Swept;
use super::{Counter, Run, read_exact_at};
use crate::carve::reassemble::Assembled;
use crate::carve::{self, Scratch, Verdict};
use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Format, Stage, Timestamps};
use crate::fs::apfs::Apfs;
use crate::fs::btrfs::Btrfs;
use crate::fs::ext4::Ext4;
use crate::fs::fat::Fat;
use crate::fs::ntfs::{self, Ntfs};
use crate::fs::volumes::{self, Anchor, Sweep};
use crate::fs::{DeletedFile, FsKind, Origin, Volume};
use crate::session::{ScanEvent, Unit};

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Recovers deleted files from every volume the sweep located, and from the
    /// NTFS records a format left without a volume.
    pub(super) fn recover_filesystems(&mut self, swept: &Swept) {
        let found = self.recover_deleted(swept);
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

    fn recover_deleted(&mut self, swept: &Swept) -> Vec<Finding> {
        let sweep = &swept.residue;
        let starts: Vec<ByteOffset> = swept.candidates.iter().map(|image| image.offset).collect();
        let (control, progress) = (self.control, self.progress);
        let goes_on = || control.wait_while_paused(progress);

        let view = &mut self.views[0];
        let volumes = confirm_volumes(view, &sweep.anchors, self.medium_len);
        self.report.volumes = volumes.iter().map(|(volume, _)| *volume).collect();

        let mut found = Vec::new();
        let coverage = &mut self.report.coverage;

        // Counted in volumes, the only number known before they are read.
        let counter = Counter::start(
            control,
            progress,
            Stage::Filesystem,
            volumes.len() as u64,
            Unit::Items,
        );
        for (volume, reader) in &volumes {
            if !goes_on() {
                return found;
            }
            let mut images = Images::new(&goes_on);
            let mut whole = |view: &mut V, extents: &[ByteRange]| images.at(view, extents)?.len;
            let files = reader.recover_deleted(view, volume.range, &starts, &mut whole);
            coverage.metadata_unconfirmed += confirm(view, files, images, &mut found);
            counter.step();
        }

        // Orphaned `FILE` records count clusters from the start of their
        // volume, so they are resolved against the volume they belong to.
        for &region in &sweep.ntfs_records {
            if !goes_on() {
                return found;
            }
            let census = &mut coverage.residue_census;
            let Some(volume) = ntfs_over(&volumes, region) else {
                coverage.unattributed_residue += 1;
                // Without a volume there are no extents, but a record still
                // names its file and says its size and its times.
                let lost = ntfs::orphan_records(view, region, census);
                self.report.lost_files.extend(lost);
                continue;
            };
            coverage.attributed_residue += 1;
            let files = volume.orphan_scan(view, region, census);
            let images = Images::new(&goes_on);
            coverage.metadata_unconfirmed += confirm(view, files, images, &mut found);
        }

        self.name_from_index_slack(sweep, &volumes, &mut found);
        self.name_from_change_journal(&volumes, &mut found);
        found
    }

    /// Names findings from the `$FILE_NAME` copies directory indexes kept.
    ///
    /// An entry removed from a directory stays in the slack of the index
    /// buffer, with the number of the record it belonged to. So a name can
    /// survive when the record lost its own. A finding that has a name keeps
    /// it, because its own record is the better evidence, and nothing here
    /// creates an extent (`A-CONFIDENCE-HONEST`).
    fn name_from_index_slack(
        &mut self,
        sweep: &Sweep,
        volumes: &[(Volume, Reader)],
        found: &mut [Finding],
    ) {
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
            // record. Only the volume of the index relates the two.
            let Some(volume) = ntfs_over(volumes, region) else {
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
                    .checked_mul(u64::from(volume.record_size))
                    .and_then(|offset| volume.mft_offset.checked_add(offset))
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
    fn name_from_change_journal(&mut self, volumes: &[(Volume, Reader)], found: &mut [Finding]) {
        if found.iter().all(|finding| finding.source_object.is_none()) {
            return;
        }
        for (_, reader) in volumes {
            let Reader::Ntfs(volume) = reader else {
                continue;
            };
            if !self.control.wait_while_paused(self.progress) {
                return;
            }
            let events = volume.change_journal(&mut self.views[0]);
            self.report.coverage.journal_deletions += events.len() as u64;
            for event in events {
                for finding in found
                    .iter_mut()
                    .filter(|finding| finding.source_object == Some(event.source_object))
                {
                    if finding.name.is_none() {
                        finding.name = Some(event.event.name.clone().into_boxed_str());
                    }
                    let deleted = &mut finding.timestamps.deleted;
                    *deleted = deleted.or(event.event.timestamp);
                }
            }
        }
    }
}

/// What reads a volume.
enum Reader {
    Ntfs(Ntfs),
    Ext4(Ext4),
    Fat(Fat),
    Apfs(Apfs),
    Btrfs(Btrfs),
}

impl Reader {
    /// The volume an anchor belongs to, if there is one.
    fn locate<V: Read + Seek>(view: &mut V, anchor: Anchor) -> Option<Self> {
        match anchor.kind {
            FsKind::Ntfs => Ntfs::locate(view, anchor.at).map(Self::Ntfs),
            FsKind::Ext4 => Ext4::locate(view, anchor.at).map(Self::Ext4),
            FsKind::Fat32 | FsKind::ExFat => Fat::locate(view, anchor.at).map(Self::Fat),
            FsKind::Apfs => Apfs::locate(view, anchor.at).map(Self::Apfs),
            FsKind::Btrfs => Btrfs::locate(view, anchor.at).map(Self::Btrfs),
        }
    }

    fn volume(&self) -> Volume {
        match self {
            Self::Ntfs(fs) => fs.volume(),
            Self::Ext4(fs) => fs.volume(),
            Self::Fat(fs) => fs.volume(),
            Self::Apfs(fs) => fs.volume(),
            Self::Btrfs(fs) => fs.volume(),
        }
    }

    /// What the metadata of the volume, which covers `range`, still says about
    /// deleted files.
    ///
    /// Only FAT asks for more. It does not say where a file went on, so its
    /// reader needs to know where images begin and which extents are `whole`.
    fn recover_deleted<V: Read + Seek>(
        &self,
        view: &mut V,
        range: ByteRange,
        starts: &[ByteOffset],
        whole: &mut dyn FnMut(&mut V, &[ByteRange]) -> Option<u64>,
    ) -> Vec<DeletedFile> {
        match self {
            Self::Ntfs(fs) => fs.recover_deleted(view),
            Self::Ext4(fs) => fs.recover_deleted(view),
            Self::Fat(fs) => fs.recover_deleted(view, starts, whole),
            Self::Apfs(fs) => fs.recover_deleted(view),
            // Two ways, and on a used volume the second finds more: the backup
            // roots go back four generations, while a stale leaf stays on the
            // medium long after that. Both are compared with the live trees, so
            // no file that still exists is reported.
            Self::Btrfs(fs) => {
                let live = fs.live(view);
                let mut files = fs.recover_deleted(view, &live);
                files.extend(fs.orphan_scan(view, &live, range));
                files
            }
        }
    }
}

/// The NTFS volume `region` lies in, if any.
fn ntfs_over(volumes: &[(Volume, Reader)], region: ByteRange) -> Option<&Ntfs> {
    volumes.iter().find_map(|(volume, reader)| match reader {
        Reader::Ntfs(fs) if volume.range.contains(region) => Some(fs),
        _ => None,
    })
}

/// The volumes that the anchors of a sweep belong to, each once and by where it
/// begins, with what reads them.
///
/// A volume has several anchors, because most systems keep copies of the first.
/// Others are 512 bytes that happen to look like one, of which a terabyte holds
/// many. Nothing in them tells these apart. The readers do, by looking for what
/// an anchor says there is: without that, a scan would open and walk every
/// coincidence, which takes hours on a terabyte (`A-CONFIDENCE-HONEST`).
///
/// A volume that begins where the partition table of the medium has a partition
/// is a current one. A size is the volume's own claim, and none reaches past
/// `medium_len`.
fn confirm_volumes<V: Read + Seek>(
    view: &mut V,
    anchors: &[Anchor],
    medium_len: u64,
) -> Vec<(Volume, Reader)> {
    let partitions = volumes::partition_tables(view, medium_len);
    let readers = anchors
        .iter()
        .filter_map(|&anchor| Reader::locate(view, anchor));
    let mut volumes: Vec<(Volume, Reader)> = readers
        .map(|reader| {
            let mut volume = reader.volume();
            let start = volume.range.start;
            volume.range.len = volume.range.len.min(medium_len.saturating_sub(start.get()));
            if partitions.iter().any(|partition| partition.start == start) {
                volume.origin = Origin::Current;
            }
            (volume, reader)
        })
        .collect();
    volumes.sort_by_key(|(volume, _)| volume.range);
    let mut seen = HashSet::new();
    volumes.retain(|(volume, _)| seen.insert(*volume));
    volumes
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
    mut images: Images<'_>,
    found: &mut Vec<Finding>,
) -> u64 {
    let mut unconfirmed = 0;
    for file in files {
        let Some(image) = images.at(view, &file.extents) else {
            // Nobody looked for it when the run was cancelled before.
            unconfirmed += u64::from((images.goes_on)());
            continue;
        };
        let mut finding = Finding {
            declared_size: Some(file.size),
            timestamps: file.timestamps,
            name: file.name.map(String::into_boxed_str),
            source_object: file.source_object,
            ..Finding::new(
                image.format,
                Stage::Filesystem,
                file.confidence,
                file.extents,
            )
        };
        // Whole when the size the metadata gives was recovered and the bytes
        // are an image. Some cameras append to their files, so what follows the
        // image is no fault.
        if image.len.is_none() || file.size > finding.length() {
            finding.confidence = Confidence::PartialOrThumbnail;
        }
        found.push(finding);
    }
    unconfirmed
}

/// What the extents of the files of one volume hold.
///
/// It keeps the answers, so that a file its reader asked about is not decoded
/// again to be confirmed.
struct Images<'a> {
    /// Waits while the run is paused, and says whether it goes on.
    goes_on: &'a dyn Fn() -> bool,
    known: HashMap<Vec<ByteRange>, Option<Image>>,
    scratch: Scratch,
}

/// The image that some extents begin with.
#[derive(Clone, Copy)]
struct Image {
    format: Format,
    /// Its length, when all of it is there.
    len: Option<u64>,
}

impl<'a> Images<'a> {
    fn new(goes_on: &'a dyn Fn() -> bool) -> Self {
        Self {
            goes_on,
            known: HashMap::new(),
            scratch: Scratch::new(),
        }
    }

    /// The image that `extents` begin with, if they do with one. A run that was
    /// cancelled looks no further than what it knows.
    fn at<V: Read + Seek>(&mut self, view: &mut V, extents: &[ByteRange]) -> Option<Image> {
        if let Some(&image) = self.known.get(extents) {
            return image;
        }
        if !(self.goes_on)() {
            return None;
        }
        let image = self.look(view, extents);
        self.known.insert(extents.to_vec(), image);
        image
    }

    fn look<V: Read + Seek>(&mut self, view: &mut V, extents: &[ByteRange]) -> Option<Image> {
        let mut prefix = [0_u8; carve::MAX_SIGNATURE_BYTES];
        read_exact_at(view, extents.first()?.start.get(), &mut prefix).ok()?;
        let format = carve::identify(&prefix)?;

        let mut bytes = Assembled::new(view, extents);
        let (start, limit) = (ByteOffset::new(0), bytes.len());
        let verdict = carve::validate(format, &mut bytes, start, limit, &mut self.scratch);
        let len = match verdict {
            Ok(Verdict::Complete { length, .. }) => Some(length),
            _ => None,
        };
        Some(Image { format, len })
    }
}
