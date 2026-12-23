//! Recovering deleted files from every volume the sweep located.
//!
//! File system metadata is the strongest evidence there is: it names the file,
//! dates it and says which extents held it. So this runs before anything that
//! has to derive those facts from the bytes.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::mem;
use std::time::SystemTime;

use super::sweep::Swept;
use super::{Counter, Run, read_exact_at};
use crate::carve::reassemble::Assembled;
use crate::carve::{self, Scratch, Verdict, jpeg};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Finding, Format, Spans, Stage, Timestamps,
};
use crate::fs::apfs::Apfs;
use crate::fs::btrfs::Btrfs;
use crate::fs::ext4::Ext4;
use crate::fs::fat::Fat;
use crate::fs::ntfs::{self, Ntfs};
use crate::fs::volumes::{self, Anchor, Sweep};
use crate::fs::{DeletedFile, Files, FsKind, Origin, Volume};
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
        let has_all = self.config.stages.carving && !swept.truncated;
        let starts = Starts {
            found: swept.candidates.iter().map(|image| image.offset).collect(),
            searched: has_all.then_some(self.range),
            damage: self.damage(),
        };
        let (control, progress) = (self.control, self.progress);
        let goes_on = || control.wait_while_paused(progress);

        let view = &mut self.views[0];
        let mut volumes = confirm_volumes(view, sweep, self.medium_len);
        self.report.volumes = volumes.iter().map(|located| located.volume).collect();

        let mut claims = Vec::new();
        let coverage = &mut self.report.coverage;

        // Counted in volumes, the only number known before they are read.
        let counter = Counter::start(
            control,
            progress,
            Stage::Filesystem,
            volumes.len() as u64,
            Unit::Items,
        );
        for located in &mut volumes {
            if !goes_on() {
                break;
            }
            let mut images = Images::new(&located.volume, &starts, &goes_on);
            let mut whole = |view: &mut V, extents: &[ByteRange]| images.at(view, extents)?.whole;
            let journaled = &mut coverage.journal_deletions;
            let files = located.recover_deleted(view, sweep, &starts.found, &mut whole, journaled);
            located.in_use = files.in_use;
            coverage.metadata_unconfirmed +=
                images.confirm(view, files.deleted, &located.in_use, &mut claims);
            counter.step();
        }

        // Orphaned `FILE` records count clusters from the start of their
        // volume, so they are resolved against the volume they belong to.
        for &region in &sweep.ntfs_records {
            if !goes_on() {
                break;
            }
            let census = &mut coverage.residue_census;
            let Some((ntfs, located)) = ntfs_over(&volumes, region) else {
                coverage.unattributed_residue += 1;
                // Without a volume there are no extents, but a record still
                // names its file and says its size and its times.
                let lost = ntfs::orphan_records(view, region, census);
                self.report.lost_files.extend(lost);
                continue;
            };
            let seen = census.seen;
            let files = ntfs.orphan_scan(view, region, census);
            // Most regions are the table of the volume, whose records are its
            // own and no residue.
            coverage.attributed_residue += u64::from(census.seen > seen);
            let images = Images::new(&located.volume, &starts, &goes_on);
            coverage.metadata_unconfirmed +=
                images.confirm(view, files, &located.in_use, &mut claims);
        }

        let (mut found, contradicted) = settle(claims);
        coverage.metadata_unconfirmed += contradicted;
        self.name_from_index_slack(sweep, &volumes, &mut found);
        for located in volumes {
            if located.volume.origin == Origin::Current {
                self.in_use.unite(located.in_use);
            }
        }
        found
    }

    /// Names findings from the entries that directory indexes still have.
    ///
    /// An entry that was removed stays in the slack of the index buffer, so a
    /// name can survive when the record lost its own, which it does when Linux
    /// deletes the file. The name is that of the file whose record it numbers,
    /// when both say the same creation time: a record has one file after
    /// another. In the slack the number can be gone, or be something else by
    /// now. Then the times and the size have to agree, and with one finding
    /// only.
    ///
    /// A finding that has a name keeps it, because its own record is the better
    /// evidence, and nothing here creates an extent (`A-CONFIDENCE-HONEST`).
    fn name_from_index_slack(&mut self, sweep: &Sweep, volumes: &[Located], found: &mut [Finding]) {
        let mut by_record = HashMap::new();
        let mut by_facts = HashMap::new();
        for (index, finding) in found.iter().enumerate() {
            let times = finding.timestamps;
            if finding.name.is_none() && times.created.is_some() {
                by_record.insert((finding.source_object, times.created), index);
                by_facts
                    .entry((times.created, times.modified, finding.declared_size))
                    .and_modify(|only| *only = None)
                    .or_insert(Some(index));
            }
        }
        if by_record.is_empty() {
            return;
        }

        // Of several names, one with a number goes before one without, one that
        // is no alias before one that is, and the last the file got before the
        // ones it had.
        let mut names: HashMap<usize, (bool, bool, Option<SystemTime>, String)> = HashMap::new();
        let view = &mut self.views[0];
        let mut buf = Vec::new();
        for &region in &sweep.ntfs_indexes {
            if !self.control.wait_while_paused(self.progress) {
                break;
            }
            buf.clear();
            buf.resize(usize::try_from(region.len).unwrap_or(0), 0);
            if read_exact_at(view, region.start.get(), &mut buf).is_err() {
                continue;
            }
            let volume = ntfs_over(volumes, region).map(|(volume, _)| volume);
            for entry in ntfs::indx_names(&buf) {
                let times = entry.timestamps;
                let numbered = volume.zip(entry.record);
                let record = numbered.and_then(|(volume, number)| volume.record_offset(number));
                let own = record.and_then(|_| by_record.get(&(record, times.created)));
                let mut alike = || {
                    let facts = (times.created, times.modified, Some(entry.size));
                    let index = by_facts.get(&facts).copied().flatten()?;
                    // The number may lead to another file made at that moment.
                    let created =
                        numbered.and_then(|(volume, number)| volume.created(view, number));
                    (created != times.created).then_some(index)
                };
                if let Some(index) = own.copied().or_else(&mut alike) {
                    let name = (own.is_some(), !entry.is_alias, entry.changed, entry.name);
                    let held = names.entry(index).or_default();
                    *held = mem::take(held).max(name);
                }
            }
        }
        for (index, (.., name)) in names {
            found[index].name = Some(name.into_boxed_str());
        }
    }
}

/// A volume the sweep located.
struct Located {
    volume: Volume,
    reader: Reader,
    /// Bytes that files of the volume have today. Empty until it has been read.
    in_use: Spans,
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
}

impl Located {
    /// What the metadata of the volume still says about its files.
    ///
    /// FAT does not say where a file went on, so its reader needs to know where
    /// images begin and which extents are `whole`, and leaves out what others
    /// have itself. Of folders that nothing leads to any more, it learns from
    /// the `sweep`, as the one of APFS does of former blocks. NTFS keeps a
    /// journal, whose deletions are added to `journaled`.
    fn recover_deleted<V: Read + Seek>(
        &self,
        view: &mut V,
        sweep: &Sweep,
        starts: &[ByteOffset],
        whole: &mut dyn FnMut(&mut V, &[ByteRange]) -> Option<u64>,
        journaled: &mut u64,
    ) -> Files {
        match &self.reader {
            Reader::Ntfs(fs) => {
                let deletions = fs.change_journal(view);
                *journaled += deletions.len() as u64;
                fs.recover_deleted(view, &deletions)
            }
            Reader::Ext4(fs) => fs.recover_deleted(view),
            Reader::Fat(fs) => fs.recover_deleted(view, &sweep.fat_folders, starts, whole),
            Reader::Apfs(fs) => fs.recover_deleted(view, &sweep.apfs_objects),
            Reader::Btrfs(fs) => fs.recover_deleted(view),
        }
    }
}

/// The NTFS volume `region` lies in, if any.
fn ntfs_over(volumes: &[Located], region: ByteRange) -> Option<(&Ntfs, &Located)> {
    volumes.iter().find_map(|located| match &located.reader {
        Reader::Ntfs(fs) if located.volume.range.contains(region) => Some((fs, located)),
        _ => None,
    })
}

/// The volumes that the anchors of a `sweep` belong to, each once and by where
/// it begins, with what reads them.
///
/// A volume has several anchors, because most systems keep copies of the first.
/// Others are 512 bytes that happen to look like one, of which a terabyte holds
/// many. Nothing in them tells these apart. The readers do, by looking for what
/// an anchor says there is: without that, a scan would open and walk every
/// coincidence, which takes hours on a terabyte (`A-CONFIDENCE-HONEST`).
///
/// An APFS container keeps no copy of a superblock away from its beginning. So
/// one without any is looked for by the rest of what it wrote.
///
/// A volume that begins where the partition table of the medium has a partition
/// is a current one. A size is the volume's own claim, and none reaches past
/// `medium_len`.
fn confirm_volumes<V: Read + Seek>(view: &mut V, sweep: &Sweep, medium_len: u64) -> Vec<Located> {
    let partitions = volumes::partition_tables(view, medium_len);
    let anchors = sweep.anchors.iter();
    let mut readers: Vec<_> = anchors
        .filter_map(|&anchor| Reader::locate(view, anchor))
        .collect();
    let volumes = readers.iter().map(Reader::volume);
    let containers = volumes.filter(|volume| volume.kind == FsKind::Apfs);
    let containers: Spans = containers.map(|container| container.range).collect();
    let without = Apfs::from_objects(view, &sweep.apfs_objects, &containers);
    readers.extend(without.map(Reader::Apfs));
    let mut volumes: Vec<Located> = readers
        .into_iter()
        .map(|reader| {
            let mut volume = reader.volume();
            let start = volume.range.start;
            volume.range.len = volume.range.len.min(medium_len.saturating_sub(start.get()));
            if partitions.iter().any(|partition| partition.start == start) {
                volume.origin = Origin::Current;
            }
            Located {
                volume,
                reader,
                in_use: Spans::default(),
            }
        })
        .collect();
    volumes.sort_by_key(|located| located.volume.range);
    let mut seen = HashSet::new();
    volumes.retain(|located| seen.insert(located.volume));
    volumes
}

/// A deleted file whose bytes begin with an image.
struct Claim {
    file: DeletedFile,
    image: Image,
}

impl Claim {
    /// Whether the images end exactly where the file did. One of them is in the
    /// metadata and the other in the bytes, so these are the file's own, whoever
    /// else had their place before or was given it since.
    fn is_exact(&self) -> bool {
        self.image.whole == Some(self.file.size)
    }

    /// Ends the file before the first byte that is in `others`, unless it is
    /// exact.
    fn end_before(&mut self, others: &Spans) {
        if !self.is_exact() {
            self.file.extents = others.before(&self.file.extents);
        }
    }

    /// The greater it is, the later the file had its place. A place goes to the
    /// next file when the one before is deleted, so what counts is when that
    /// was. When the file was made only stands in for it: one that was moved
    /// here from another disk keeps the time it was made there.
    fn age(&self) -> (Option<SystemTime>, Timestamps, u64) {
        let times = self.file.timestamps;
        (times.deleted, times, self.file.size)
    }

    /// Whole when all of the image is there. Some cameras append to their
    /// files, so what follows the image is no fault. Nor is it one that some of
    /// that is gone, which the size says. A file whose bytes are there and whose
    /// structure breaks is the partial recovery it is.
    fn into_finding(self) -> Finding {
        let Self { file, image } = self;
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
        if image.len.is_none_or(|len| len > finding.length()) {
            finding.confidence = Confidence::PartialOrThumbnail;
        }
        finding
    }
}

/// The findings that `claims` come to, and how many come to none.
///
/// Files that were deleted one after another can have had the same place, and it
/// holds what the last of them wrote. An exact one has its bytes, so any other
/// ends before those. Of the others that begin at one byte only the last has
/// what is there.
fn settle(mut claims: Vec<Claim>) -> (Vec<Finding>, u64) {
    let exact = claims.iter().filter(|claim| claim.is_exact());
    let theirs: Spans = exact.flat_map(|claim| claim.file.extents.clone()).collect();
    let mut last = HashMap::new();
    for claim in &mut claims {
        claim.end_before(&theirs);
        if let Some(first) = claim.file.extents.first() {
            let last = last.entry(first.start).or_default();
            *last = claim.age().max(*last);
        }
    }
    let made = claims.len();
    claims.retain(|claim| {
        let first = claim.file.extents.first();
        first.is_some_and(|first| claim.is_exact() || last[&first.start] == claim.age())
    });
    let contradicted = (made - claims.len()) as u64;
    let found = claims.into_iter().map(Claim::into_finding).collect();
    (found, contradicted)
}

/// Where the images of the medium begin.
struct Starts {
    /// Those that the sweep found, ascending.
    found: Vec<ByteOffset>,
    /// Where it looked and kept all it found, but for the damage.
    searched: Option<ByteRange>,
    damage: Spans,
}

impl Starts {
    /// Whether an image can begin at `at`. The sweep found one there, or could
    /// not tell.
    fn can_be_at(&self, at: ByteOffset) -> bool {
        let signature = ByteRange::new(at, carve::MAX_SIGNATURE_BYTES as u64);
        let was_searched = self
            .searched
            .is_some_and(|range| range.contains(signature) && !self.damage.overlaps(signature));
        !was_searched || self.found.binary_search(&at).is_ok()
    }
}

/// What the extents of the files of one volume hold.
///
/// It keeps the answers, so that a file its reader asked about is not decoded
/// again to be confirmed.
struct Images<'a> {
    /// Bytes of a cluster, the least a file is given.
    cluster: u64,
    starts: &'a Starts,
    /// Waits while the run is paused, and says whether it goes on.
    goes_on: &'a dyn Fn() -> bool,
    known: HashMap<Vec<ByteRange>, Option<Image>>,
    scratch: Scratch,
}

/// The image that some extents begin with.
#[derive(Clone)]
struct Image {
    format: Format,
    /// Its length, when all of it is there.
    len: Option<u64>,
    /// Where it ends or breaks off.
    end: u64,
    /// Where the images begin that it says a camera appended to it.
    listed: Vec<u64>,
    /// Where the last of these ends, or it does itself when that is not all
    /// there. `None` when it is not either.
    whole: Option<u64>,
}

impl<'a> Images<'a> {
    fn new(volume: &Volume, starts: &'a Starts, goes_on: &'a dyn Fn() -> bool) -> Self {
        Self {
            cluster: volume.allocation_bytes,
            starts,
            goes_on,
            known: HashMap::new(),
            scratch: Scratch::new(),
        }
    }

    /// Adds each of `files` that begins with an image to `claims`, up to what is
    /// `in_use` by others or seems to be, and returns how many do not.
    ///
    /// Metadata that survives a format can point anywhere. So the signature must
    /// be there, and the assembled extents must pass the format's state machine,
    /// as a carved candidate must: the strongest tier cannot be the least
    /// checked one (`A-CONFIDENCE-HONEST`).
    fn confirm<V: Read + Seek>(
        mut self,
        view: &mut V,
        files: Vec<DeletedFile>,
        in_use: &Spans,
        claims: &mut Vec<Claim>,
    ) -> u64 {
        let mut unconfirmed = 0;
        for file in files {
            let Some(image) = self.at(view, &file.extents) else {
                // Nobody looked for it when the run was cancelled before.
                unconfirmed += u64::from((self.goes_on)());
                continue;
            };
            let mut claim = Claim { file, image };
            claim.end_before(in_use);
            if let Some(next) = self.next_file(&claim) {
                claim.end_before(&Spans::from_iter([ByteRange::new(next, 1)]));
            }
            claims.push(claim);
        }
        unconfirmed
    }

    /// Where in the extents of `claim` a file begins that left no metadata.
    ///
    /// An image that begins on a cluster, behind the one of the claim, is the
    /// first of another file. Cameras append images to their files as well, but
    /// list them in the first.
    fn next_file(&self, claim: &Claim) -> Option<ByteOffset> {
        let starts = &self.starts.found;
        let mut before = 0_u64;
        for extent in &claim.file.extents {
            let end = extent.end_saturating();
            let first = starts.partition_point(|start| *start < extent.start);
            let after = starts.partition_point(|start| *start < end);
            for &start in &starts[first..after] {
                let within = start.get() - extent.start.get();
                let at = before.saturating_add(within);
                let is_behind = at > 0 && at.saturating_add(self.cluster) > claim.image.end;
                let is_first = within.is_multiple_of(self.cluster) && is_behind;
                if is_first && !claim.image.listed.contains(&at) {
                    return Some(start);
                }
            }
            before = before.saturating_add(extent.len);
        }
        None
    }

    /// The image that `extents` begin with, if they do with one. A run that was
    /// cancelled looks no further than what it knows.
    fn at<V: Read + Seek>(&mut self, view: &mut V, extents: &[ByteRange]) -> Option<Image> {
        if let Some(image) = self.known.get(extents) {
            return image.clone();
        }
        if !(self.goes_on)() {
            return None;
        }
        let image = self.look(view, extents);
        self.known.insert(extents.to_vec(), image.clone());
        image
    }

    fn look<V: Read + Seek>(&mut self, view: &mut V, extents: &[ByteRange]) -> Option<Image> {
        let start = extents.first()?.start;
        // Most deleted files are no picture, and there can be a hundred thousand
        // of them. A hard disk needs about ten milliseconds to go to each.
        if !self.starts.can_be_at(start) {
            return None;
        }
        let mut prefix = [0_u8; carve::MAX_SIGNATURE_BYTES];
        read_exact_at(view, start.get(), &mut prefix).ok()?;
        let format = carve::identify(&prefix)?;

        let scratch = &mut self.scratch;
        let mut bytes = Assembled::new(view, extents);
        let (start, limit) = (ByteOffset::new(0), bytes.len());
        let verdict = carve::validate(format, &mut bytes, start, limit, scratch);
        let (len, end) = match verdict {
            Ok(Verdict::Whole(length)) => (Some(length), length),
            Ok(Verdict::Broken(broken)) => (None, broken.decoded_end.get()),
            Ok(Verdict::Nothing) | Err(_) => (None, 0),
        };
        let mut image = Image {
            format,
            len,
            end,
            listed: Vec::new(),
            whole: len,
        };
        if format == Format::Jpeg && end < limit {
            image.listed = jpeg::appended(&mut bytes, start, limit, scratch).unwrap_or_default();
            let last = image.listed.iter().copied().max();
            if let Some(at) = last.filter(|at| len.is_some() && (end..limit).contains(at)) {
                let last = jpeg::validate(&mut bytes, ByteOffset::new(at), limit, scratch);
                if let Ok(Verdict::Whole(length)) = last {
                    image.whole = at.checked_add(length);
                }
            }
        }
        Some(image)
    }
}
