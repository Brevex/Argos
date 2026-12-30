//! Recovering the files that volumes know of and no longer have.
//!
//! File system metadata is the strongest evidence there is: it names the file,
//! dates it and says which extents held it. So this runs before anything that
//! has to derive those facts from the bytes.
//!
//! The volumes of today are read first. What they have in use is what a file of
//! an earlier one cannot have any more. An image of today that lies in pieces is
//! reported as well: its header is on the medium like any other, and the search
//! for the rest of it would take hours for what its volume says at once.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::time::SystemTime;
use std::{mem, slice};

use super::inventory::Inventory;
use super::{SECTOR, Scan, StageProgress, SweepResult, read_exact_at, validate_within_readable};
use crate::carve::{self, ExtentReader, Scratch, Verdict, jpeg};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Finding, Format, Spans, Stage, Timestamps,
};
use crate::fs::apfs::Apfs;
use crate::fs::btrfs::Btrfs;
use crate::fs::ext4::Ext4;
use crate::fs::fat::{self, Fat, LayoutClue};
use crate::fs::ntfs::{self, Census, FileRecord, FolderCatalog, Ntfs};
use crate::fs::{
    self, Files, FsKind, FsStructures, KnownFile, Layout, Origin, Volume, VolumeHeader,
};
use crate::manifest::Ceiling;
use crate::session::{ScanEvent, Unit};

impl<V: Read + Seek + Send> Scan<'_, V> {
    /// Recovers the files that are gone from every volume the sweep located, and
    /// those of the NTFS records that a format left behind and that were in one
    /// of these. Returns the records whose volume is not known. The pictures that
    /// all of these tell of are noted, whether or not they are found.
    pub(super) fn recover_filesystems<'s>(&mut self, swept: &'s SweepResult) -> OrphanRecords<'s> {
        let sweep = &swept.fs_structures;
        let starts = self.starts(swept);
        let (control, progress) = (self.control, self.progress);
        let view = &mut self.views[0];
        let mut volumes = locate_volumes(view, sweep, self.medium_len, self.range);
        self.report.volumes = volumes.iter().map(|located| located.volume).collect();

        // Counted in volumes, the only number known before they are read.
        let counter = StageProgress::start(
            control,
            progress,
            Stage::Filesystem,
            volumes.len() as u64,
            Unit::Items,
        );
        let goes_on = || {
            counter.tick();
            control.wait_while_paused(progress)
        };
        let images = ImageProbe::new(&starts, &goes_on);
        let mut claims = FileRecovery::new(images, &mut self.inventory);
        let mut folders = FolderCatalog::from_index_entries(&sweep.ntfs_index_entries);
        let coverage = &mut self.report.coverage;
        for located in &mut volumes {
            if !goes_on() {
                break;
            }
            let journaled = &mut coverage.journal_deletions;
            claims.add_volume(view, located, sweep, &mut folders, journaled);
            counter.step();
        }
        let census = &mut coverage.residue_census;
        let mut orphans = OrphanRecords::read(view, sweep, &volumes, folders, &mut claims, census);

        self.in_use = claims.in_use;
        let (mut found, contradicted) = resolve_overlaps(claims.claims);
        coverage.metadata_unconfirmed += claims.unconfirmed + contradicted;
        name_by_times_and_size(&mut orphans.folders, &mut found);
        // Any record can be that of a listed file until all have been read.
        if goes_on() {
            self.note_mentioned(orphans.folders.files_without_record());
        }
        self.progress.emit(ScanEvent::StageFinished {
            stage: Stage::Filesystem,
            findings: found.len() as u64,
        });
        self.findings.extend(found);
        orphans
    }

    /// Notes `files` of which only what mentions them is known, and where on the
    /// medium that lies. Within a file of today it can be a part of the image of a
    /// disk, whose files are not lost.
    fn note_mentioned(&mut self, files: impl IntoIterator<Item = KnownFile>) {
        for file in files {
            if !file
                .source_object
                .is_some_and(|at| self.in_use.contains(at))
            {
                self.inventory.note(&file);
            }
        }
    }

    /// Where the images begin that were `swept`.
    fn starts(&self, swept: &SweepResult) -> SignatureIndex {
        let has_all = self.config.stages.carving && !swept.ceilings.contains(&Ceiling::Detection);
        SignatureIndex {
            offsets: swept.candidates.iter().map(|image| image.offset).collect(),
            searched: has_all.then_some(self.range),
            unreadable: self.unreadable(),
        }
    }
}

/// Names what was `found` without one from the entries of directory indexes that
/// have lost the number of their record, and says which of `folders` had it.
///
/// An entry that was removed stays in the slack of the index buffer, and the
/// first of those lost its number to the mark of the end. So the times and the
/// size have to agree, and with one finding only. Nothing here creates an extent
/// (`A-CONFIDENCE-HONEST`).
fn name_by_times_and_size(folders: &mut FolderCatalog<'_>, found: &mut [Finding]) {
    let mut alike: HashMap<_, Vec<&mut Finding>> = HashMap::new();
    for finding in found.iter_mut().filter(|finding| finding.name.is_none()) {
        let times = finding.timestamps;
        let facts = (times.created, times.modified, finding.declared_size);
        alike.entry(facts).or_default().push(finding);
    }
    for alike in alike.into_values() {
        if let Ok([only]) = <[_; 1]>::try_from(alike)
            && let Some(size) = only.declared_size
            && let Some(entry) = folders.entry_by_times_and_size(only.timestamps, size)
        {
            only.name = Some(entry.name.name.as_str().into());
            only.folder = folders.path_of(entry);
        }
    }
}

/// A volume the sweep located.
struct LocatedVolume {
    /// The first of the anchors that lead to it. None does when it was put
    /// together from the rest of what it wrote.
    header: Option<ByteOffset>,
    volume: Volume,
    reader: VolumeReader,
    /// Bytes that the files of a residual volume have which it had in the end.
    /// Empty until it has been read.
    in_use: Spans,
}

/// What reads a volume.
enum VolumeReader {
    Ntfs(Ntfs),
    Ext4(Ext4),
    Fat(Fat),
    Apfs(Apfs),
    Btrfs(Btrfs),
}

impl VolumeReader {
    /// The volume an anchor belongs to, if there is one. `sweep` is what else the
    /// medium has.
    fn locate<V: Read + Seek>(
        view: &mut V,
        anchor: VolumeHeader,
        sweep: &FsStructures,
    ) -> Option<Self> {
        match anchor.kind {
            FsKind::Ntfs => Ntfs::locate(view, anchor.at).map(Self::Ntfs),
            FsKind::Ext4 => Ext4::locate(view, anchor.at).map(Self::Ext4),
            FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat => {
                Fat::locate(view, anchor.at).map(Self::Fat)
            }
            FsKind::Apfs => Apfs::locate(view, anchor.at).map(Self::Apfs),
            FsKind::Btrfs => Btrfs::locate(view, anchor.at, &sweep.btrfs_blocks).map(Self::Btrfs),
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

    /// Whether `other`, which is read before, is the same volume with the size
    /// that it has now. Its files are not lost. Of NTFS only the table tells,
    /// which is then left to `other`.
    fn is_superseded_by(&mut self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ntfs(fs), Self::Ntfs(other)) => {
                fs.release_shared_table(other);
                false
            }
            (Self::Ext4(fs), Self::Ext4(other)) => fs.is_same_volume(other),
            _ => false,
        }
    }
}

impl LocatedVolume {
    fn new(header: Option<ByteOffset>, reader: VolumeReader, medium_len: u64) -> Self {
        let mut volume = reader.volume();
        let left = medium_len.saturating_sub(volume.range.start.get());
        volume.range.len = volume.range.len.min(left);
        Self {
            header,
            volume,
            reader,
            in_use: Spans::default(),
        }
    }

    /// Whether the first anchor of the volume is there, which a later format
    /// writes over.
    fn has_primary_header(&self) -> bool {
        let Volume { kind, range, .. } = self.volume;
        self.header.is_some() && self.header == range.start.checked_add(kind.header_offset())
    }

    /// What the metadata of the volume still says about its files.
    ///
    /// FAT does not say where a file went on, so its reader needs to know where
    /// images begin and which extents are `whole`, and leaves out what others
    /// have itself. Of folders that nothing leads to any more, it learns from
    /// the `sweep`, as the one of APFS does of former blocks. The one of NTFS
    /// looks for a folder that its table does not have among `folders`. NTFS
    /// keeps a journal as well, whose deletions are added to `journaled`.
    fn recover_deleted<V: Read + Seek>(
        &mut self,
        view: &mut V,
        sweep: &FsStructures,
        starts: &[ByteOffset],
        whole: &mut dyn FnMut(&mut V, &[ByteRange]) -> Option<u64>,
        folders: &mut FolderCatalog<'_>,
        journaled: &mut u64,
    ) -> Files {
        let origin = self.volume.origin;
        match &mut self.reader {
            VolumeReader::Ntfs(fs) => {
                let deletions = fs.change_journal(view);
                *journaled += deletions.len() as u64;
                fs.recover_deleted(view, &deletions, folders)
            }
            VolumeReader::Ext4(fs) => fs.recover_deleted(view, origin),
            VolumeReader::Fat(fs) => {
                fs.recover_deleted(view, &sweep.fat_folders, starts, whole, origin)
            }
            VolumeReader::Apfs(fs) => fs.recover_deleted(view, &sweep.apfs_objects),
            VolumeReader::Btrfs(fs) => fs.recover_deleted(view, &sweep.btrfs_blocks),
        }
    }
}

/// The NTFS volumes among `volumes`, with what reads them.
fn ntfs_volumes(volumes: &[LocatedVolume]) -> impl Iterator<Item = (&LocatedVolume, &Ntfs)> {
    volumes.iter().filter_map(|located| match &located.reader {
        VolumeReader::Ntfs(fs) => Some((located, fs)),
        _ => None,
    })
}

/// What reads each btrfs volume among `volumes`.
fn btrfs_volumes(volumes: &[LocatedVolume]) -> impl Iterator<Item = &Btrfs> {
    volumes.iter().filter_map(|located| match &located.reader {
        VolumeReader::Btrfs(fs) => Some(fs),
        _ => None,
    })
}

/// The volumes that the anchors of a `sweep` belong to, each once, with what
/// reads them: those of today first, and either kind by where they begin.
///
/// A volume has several anchors, because most systems keep copies of the first.
/// Others are 512 bytes that happen to look like one, of which a terabyte holds
/// many. Nothing in them tells these apart. The readers do, by looking for what
/// an anchor says there is: without that, a scan would open and walk every
/// coincidence, which takes hours on a terabyte (`A-CONFIDENCE-HONEST`).
///
/// A volume can have lost all of its anchors. An APFS container keeps no copy of
/// a superblock away from its beginning, and most formats write over both boot
/// sectors of an NTFS volume. So one without any is looked for by the rest of
/// what it wrote.
///
/// Where the partition table of the medium has a partition, one volume is of
/// today. Of those that begin there it is the one whose first anchor is there
/// and nearest to the beginning: every format writes that one, over what it
/// finds, and what lies further on it may leave. A sweep of a `range` that has
/// not that anchor can still have a copy of it. So it is read where it should
/// be, or a volume of today would be taken for one that is gone.
///
/// A size is the volume's own claim, and none reaches past `medium_len`.
fn locate_volumes<V: Read + Seek>(
    view: &mut V,
    sweep: &FsStructures,
    medium_len: u64,
    range: ByteRange,
) -> Vec<LocatedVolume> {
    let swept = Spans::from_iter([range]);
    let mut places = fs::partitions(view, medium_len);
    places.retain(|place| swept.overlaps(*place));
    let first = places.iter();
    let first = first.flat_map(|place| fs::primary_headers(view, place.start));
    let mut anchors: Vec<VolumeHeader> = first.collect();
    anchors.extend(&sweep.headers);
    anchors.sort_unstable();
    anchors.dedup();
    let mut volumes: Vec<LocatedVolume> = anchors
        .into_iter()
        .filter_map(|anchor| {
            let reader = VolumeReader::locate(view, anchor, sweep)?;
            Some(LocatedVolume::new(Some(anchor.at), reader, medium_len))
        })
        .collect();
    volumes.sort_by_key(|located| (located.volume.range, located.header));
    let mut seen = HashSet::new();
    volumes.retain(|located| {
        // An anchor that an earlier format of this size left says of all that is
        // there today that it is that volume's.
        let formatted = None;
        seen.insert(Volume {
            formatted,
            ..located.volume
        })
    });

    let containers = volumes.iter().map(|located| located.volume);
    let containers = containers.filter(|volume| volume.kind == FsKind::Apfs);
    let containers: Spans = containers.map(|container| container.range).collect();
    let container = Apfs::from_objects(view, &sweep.apfs_objects, &containers);
    let known: Vec<_> = ntfs_volumes(&volumes).map(|(_, fs)| fs).collect();
    let tables = Ntfs::from_tables(view, &sweep.ntfs_tables, &known).into_iter();
    let known: Vec<_> = btrfs_volumes(&volumes).collect();
    let starts: Vec<_> = places.iter().map(|place| place.start).collect();
    let pools = Btrfs::from_blocks(view, &sweep.btrfs_blocks, &known, &starts).into_iter();
    let without = container.map(VolumeReader::Apfs).into_iter();
    let without = without.chain(tables.map(VolumeReader::Ntfs));
    let without = without.chain(pools.map(VolumeReader::Btrfs));
    volumes.extend(without.map(|reader| LocatedVolume::new(None, reader, medium_len)));
    volumes.sort_by_key(|located| (located.volume.range, located.header));

    for place in places {
        let there = volumes.iter_mut().filter(|located| {
            located.volume.range.start == place.start && located.has_primary_header()
        });
        if let Some(located) = there.min_by_key(|located| located.header) {
            located.volume.origin = Origin::Current;
        }
    }
    volumes.sort_by_key(|located| located.volume.origin == Origin::Residual);
    let mut known: Vec<LocatedVolume> = Vec::with_capacity(volumes.len());
    for mut located in volumes {
        let reader = &mut located.reader;
        if !known
            .iter()
            .any(|known| reader.is_superseded_by(&known.reader))
        {
            known.push(located);
        }
    }
    known
}

/// How files were lost that a volume had.
#[derive(Clone, Copy)]
enum LossReason<'a> {
    /// Somebody deleted them. The volume may have given their place to one of
    /// those that it had in the end, which have these bytes.
    Deleted(&'a Spans),
    /// Their volume was lost with them. They had their places until this time at
    /// least.
    Formatted(Option<SystemTime>),
    /// They are not lost: a file of today has their volume in it, as the image of
    /// a disk does. What is in there is found all the same.
    NotLost(Option<SystemTime>),
}

/// The files that volumes have lost, as far as the bytes bear them out.
struct FileRecovery<'a> {
    probe: ImageProbe<'a>,
    /// What each of them is noted in.
    inventory: &'a mut Inventory,
    /// Bytes that files have today.
    in_use: Spans,
    claims: Vec<Claim>,
    /// Files with the name of an image that none begins where they are said to.
    unconfirmed: u64,
}

impl<'a> FileRecovery<'a> {
    fn new(probe: ImageProbe<'a>, inventory: &'a mut Inventory) -> Self {
        Self {
            probe,
            inventory,
            in_use: Spans::default(),
            claims: Vec::new(),
            unconfirmed: 0,
        }
    }

    /// Adds the files that the volume `located` has lost. What one of today still
    /// has is noted, by its place and by its name, and added when it lies in
    /// pieces.
    fn add_volume<V: Read + Seek>(
        &mut self,
        view: &mut V,
        located: &mut LocatedVolume,
        sweep: &FsStructures,
        folders: &mut FolderCatalog<'_>,
        journaled: &mut u64,
    ) {
        let images = &mut self.probe;
        let starts = &images.signatures.offsets;
        let mut whole =
            |view: &mut V, extents: &[ByteRange]| images.probe(view, extents)?.whole_len;
        let files = located.recover_deleted(view, sweep, starts, &mut whole, folders, journaled);
        match located.volume.origin {
            Origin::Current => self.in_use.unite(files.in_use),
            Origin::Residual => located.in_use = files.in_use,
        }
        // What was made last on a volume says how long it was in use, and for
        // that long it had the files it still had in the end.
        let known = files.existing.iter().chain(&files.deleted);
        let last = known.filter_map(|file| file.timestamps.created).max();
        let cluster = located.volume.allocation_bytes;
        let fate = match located.header {
            Some(anchor) if self.in_use.contains(anchor.get()) => LossReason::NotLost(last),
            _ => LossReason::Formatted(last),
        };
        self.add_files(
            view,
            files.deleted,
            cluster,
            LossReason::Deleted(&located.in_use),
        );
        if located.volume.origin == Origin::Residual {
            self.add_files(view, files.existing, cluster, fate);
            return;
        }
        for file in files.existing {
            self.inventory.note_today(&file);
            self.add_in_pieces(view, file);
        }
    }

    /// Adds a file that a volume of today has in pieces, when it is an image and
    /// all of it is there. One that is in a single piece is found without its
    /// volume.
    fn add_in_pieces<V: Read + Seek>(&mut self, view: &mut V, file: KnownFile) {
        let [first, _, ..] = file.extents[..] else {
            return;
        };
        if !self.probe.has_signature_at(first.start) {
            return;
        }
        let image = self.probe.probe(view, &file.extents);
        if let Some(image) = image.filter(|image| image.len.is_some()) {
            let last = None;
            self.claims.push(Claim {
                file,
                image,
                volume_last_used: last,
            });
        }
    }

    /// Ends each claim, unless it is exact, before the first byte that is in
    /// `others`.
    fn end_before(&mut self, others: &Spans) {
        for claim in &mut self.claims {
            claim.truncate_before(others);
        }
    }

    /// Notes each of `files`, and adds those that begin with an image, up to what
    /// others have today or seem to have. `cluster` is the least that a file was
    /// given.
    ///
    /// Metadata that survives a format can point anywhere. So the signature must
    /// be there, and the assembled extents must pass the format's state machine,
    /// as a carved candidate must: the strongest tier cannot be the least
    /// checked one (`A-CONFIDENCE-HONEST`).
    fn add_files<V: Read + Seek>(
        &mut self,
        view: &mut V,
        mut files: Vec<KnownFile>,
        cluster: u64,
        fate: LossReason<'_>,
    ) {
        let (in_use, last) = match fate {
            LossReason::Deleted(in_use) => (Some(in_use), None),
            LossReason::Formatted(last) | LossReason::NotLost(last) => (None, last),
        };
        // A hard disk reads them sooner in its own order.
        files.sort_by_key(|file| file.extents.first().copied());
        for file in files {
            let image = self.probe.probe_file(view, &file);
            // Nobody looks for any more of them once the run was cancelled.
            if image.is_none() && !self.probe.goes_on() {
                continue;
            }
            if !matches!(fate, LossReason::NotLost(_)) {
                self.inventory.note(&file);
            }
            let Some(image) = image else {
                self.unconfirmed += u64::from(is_named_image(&file));
                continue;
            };
            let mut claim = Claim {
                file,
                image,
                volume_last_used: last,
            };
            for others in in_use.into_iter().chain([&self.in_use]) {
                claim.truncate_before(others);
            }
            if let Some(next) = self.probe.find_next_file_start(&claim, cluster) {
                claim.truncate_before(&Spans::from_iter([ByteRange::new(next, 1)]));
            }
            self.claims.push(claim);
        }
    }
}

/// Whether the file has the name of an image that this tool recovers.
fn is_named_image(file: &KnownFile) -> bool {
    let name = file.name.as_deref();
    name.is_some_and(|name| Format::of_name(name).is_some())
}

/// A file that is gone and whose bytes begin with an image.
struct Claim {
    file: KnownFile,
    image: ProbedImage,
    /// How long it had its place at least, when nobody deleted it.
    volume_last_used: Option<SystemTime>,
}

impl Claim {
    /// Whether the images end exactly where the file did. One of them is in the
    /// metadata and the other in the bytes, so these are the file's own, whoever
    /// else had their place before or was given it since.
    fn has_exact_length(&self) -> bool {
        self.image.whole_len == Some(self.file.size)
    }

    /// Ends the file before the first byte that is in `others`, unless it is
    /// exact.
    fn truncate_before(&mut self, others: &Spans) {
        if !self.has_exact_length() {
            self.file.extents = others.uncovered_prefix(&self.file.extents);
        }
    }

    /// The greater it is, the later the file had its place. A place goes to the
    /// next file when the one before is deleted or its volume is lost, so what
    /// counts is when that was. When the file was made only stands in for it:
    /// one that was moved here from another disk keeps the time it was made
    /// there.
    fn recency(&self) -> (Option<SystemTime>, Timestamps, u64) {
        let times = self.file.timestamps;
        (
            times.deleted.or(self.volume_last_used),
            times,
            self.file.size,
        )
    }

    /// Whole when all of the image is there. Some cameras append to their
    /// files, so what follows the image is no fault. Nor is it one that some of
    /// that is gone, which the size says. A file whose bytes are there and whose
    /// structure breaks is the partial recovery it is.
    ///
    /// Where the volume does not say how a file went on, the break shows that it
    /// did not go on like that. So what lies behind is left out.
    fn into_finding(self) -> Finding {
        let Self { file, image, .. } = self;
        let mut finding = Finding {
            declared_size: Some(file.size),
            timestamps: file.timestamps,
            name: file.name.map(String::into_boxed_str),
            folder: file.folder,
            source_object: file.source_object,
            ..Finding::new(
                image.format,
                Stage::Filesystem,
                file.confidence,
                file.extents,
            )
        };
        if image.len.is_none_or(|len| len > finding.length()) {
            if finding.confidence < Confidence::JournalResidue {
                finding.extents = beginning(&finding.extents, image.end).into();
            }
            finding.confidence = Confidence::PartialOrThumbnail;
        }
        finding
    }
}

/// The first `len` bytes of what `extents` hold.
fn beginning(extents: &[ByteRange], mut len: u64) -> Vec<ByteRange> {
    let mut kept = Vec::with_capacity(extents.len());
    for extent in extents {
        let part = ByteRange::new(extent.start, extent.len.min(len));
        len -= part.len;
        if part.len > 0 {
            kept.push(part);
        }
    }
    kept
}

/// The findings that `claims` come to, and how many come to none.
///
/// Files that were deleted one after another can have had the same place, and it
/// holds what the last of them wrote. An exact one has its bytes, so any other
/// ends before those. Of the others that begin at one byte only the last has
/// what is there.
fn resolve_overlaps(mut claims: Vec<Claim>) -> (Vec<Finding>, u64) {
    let exact = claims.iter().filter(|claim| claim.has_exact_length());
    let theirs: Spans = exact.flat_map(|claim| claim.file.extents.clone()).collect();
    let mut last = HashMap::new();
    for claim in &mut claims {
        claim.truncate_before(&theirs);
        if let Some(first) = claim.file.extents.first() {
            let last = last.entry(first.start).or_default();
            *last = claim.recency().max(*last);
        }
    }
    let made = claims.len();
    claims.retain(|claim| {
        let first = claim.file.extents.first();
        first.is_some_and(|first| claim.has_exact_length() || last[&first.start] == claim.recency())
    });
    let contradicted = (made - claims.len()) as u64;
    let found = claims.into_iter().map(Claim::into_finding).collect();
    (found, contradicted)
}

/// Where the images of the medium begin.
struct SignatureIndex {
    /// Those that the sweep found, ascending.
    offsets: Vec<ByteOffset>,
    /// Where it looked and kept all it found, but for the damage.
    searched: Option<ByteRange>,
    unreadable: Spans,
}

impl SignatureIndex {
    /// Whether the sweep found an image at `at`.
    fn contains(&self, at: ByteOffset) -> bool {
        self.offsets.binary_search(&at).is_ok()
    }

    /// Whether an image can begin at `at`. The sweep found one there, or could
    /// not tell.
    fn is_possible_at(&self, at: ByteOffset) -> bool {
        let signature = ByteRange::new(at, carve::MAX_SIGNATURE_BYTES as u64);
        let was_searched = self
            .searched
            .is_some_and(|range| range.contains(signature) && !self.unreadable.overlaps(signature));
        !was_searched || self.contains(at)
    }
}

/// What the extents of files hold.
///
/// It keeps the answers, so that a file its reader asked about is not decoded
/// again to be confirmed.
struct ImageProbe<'a> {
    signatures: &'a SignatureIndex,
    /// Waits while the run is paused, and says whether it goes on.
    goes_on: &'a dyn Fn() -> bool,
    cache: HashMap<Vec<ByteRange>, Option<ProbedImage>>,
    scratch: Scratch,
}

/// The image that some extents begin with.
#[derive(Clone)]
struct ProbedImage {
    format: Format,
    /// Its length, when all of it is there.
    len: Option<u64>,
    /// Where it ends or breaks off.
    end: u64,
    /// Where the images begin that it says a camera appended to it.
    appended: Vec<u64>,
    /// Where the last of these ends, or it does itself when that is not all
    /// there. `None` when it is not either.
    whole_len: Option<u64>,
}

impl<'a> ImageProbe<'a> {
    fn new(signatures: &'a SignatureIndex, goes_on: &'a dyn Fn() -> bool) -> Self {
        Self {
            signatures,
            goes_on,
            cache: HashMap::new(),
            scratch: Scratch::new(),
        }
    }

    /// Waits while the run is paused, and says whether it goes on.
    fn goes_on(&self) -> bool {
        (self.goes_on)()
    }

    /// Takes in images that were `carved` whole, so that none is read again.
    fn remember(&mut self, carved: Vec<&Finding>) {
        for finding in carved {
            let len = finding.length();
            let image = ProbedImage {
                format: finding.format,
                len: Some(len),
                end: len,
                appended: Vec::new(),
                whole_len: Some(len),
            };
            self.cache.insert(finding.extents.to_vec(), Some(image));
        }
    }

    /// Whether the sweep found an image at `at`.
    fn has_signature_at(&self, at: ByteOffset) -> bool {
        self.signatures.contains(at)
    }

    /// Whether an image can begin at `at`.
    fn is_possible_at(&self, at: ByteOffset) -> bool {
        self.signatures.is_possible_at(at)
    }

    /// The image that `file` begins with, if it does with one.
    ///
    /// Where the sweep could not tell, only the name of a file can say that it
    /// is worth to go there. A system has hundreds of thousands of others.
    fn probe_file<V: Read + Seek>(
        &mut self,
        view: &mut V,
        file: &KnownFile,
    ) -> Option<ProbedImage> {
        let first = file.extents.first()?.start;
        let is_worth_it =
            file.name.is_none() || is_named_image(file) || self.signatures.contains(first);
        if is_worth_it {
            self.probe(view, &file.extents)
        } else {
            None
        }
    }

    /// Where in the extents of `claim` a file begins that left no metadata.
    ///
    /// An image that begins on a `cluster`, behind the one of the claim, is the
    /// first of another file. Cameras append images to their files as well, but
    /// list them in the first.
    fn find_next_file_start(&self, claim: &Claim, cluster: u64) -> Option<ByteOffset> {
        let starts = &self.signatures.offsets;
        let mut before = 0_u64;
        for extent in &claim.file.extents {
            let end = extent.end_saturating();
            let first = starts.partition_point(|start| *start < extent.start);
            let after = starts.partition_point(|start| *start < end);
            for &start in &starts[first..after] {
                let within = start.get() - extent.start.get();
                let at = before.saturating_add(within);
                let is_behind = at > 0 && at.saturating_add(cluster) > claim.image.end;
                let is_first = within.is_multiple_of(cluster) && is_behind;
                if is_first && !claim.image.appended.contains(&at) {
                    return Some(start);
                }
            }
            before = before.saturating_add(extent.len);
        }
        None
    }

    /// The image that `extents` begin with, if they do with one. A run that was
    /// cancelled looks no further than what it knows.
    fn probe<V: Read + Seek>(
        &mut self,
        view: &mut V,
        extents: &[ByteRange],
    ) -> Option<ProbedImage> {
        // Most files are no picture, and there can be hundreds of thousands of
        // them. A hard disk needs about ten milliseconds to go to each.
        if !self.signatures.is_possible_at(extents.first()?.start) {
            return None;
        }
        if let Some(image) = self.cache.get(extents) {
            return image.clone();
        }
        if !self.goes_on() {
            return None;
        }
        let image = self.decode(view, extents);
        self.cache.insert(extents.to_vec(), image.clone());
        image
    }

    fn decode<V: Read + Seek>(
        &mut self,
        view: &mut V,
        extents: &[ByteRange],
    ) -> Option<ProbedImage> {
        let start = extents.first()?.start;
        let mut prefix = [0_u8; carve::MAX_SIGNATURE_BYTES];
        read_exact_at(view, start.get(), &mut prefix).ok()?;
        let format = carve::identify(&prefix)?;

        let scratch = &mut self.scratch;
        let mut bytes = ExtentReader::new(view, extents);
        let (start, limit) = (ByteOffset::new(0), bytes.len());
        let sound = self.signatures.unreadable.uncovered_prefix(extents);
        let sound = sound.iter().map(|extent| extent.len).sum();
        let (verdict, _) =
            validate_within_readable(format, &mut bytes, start, limit, sound, scratch);
        let (len, end) = match verdict {
            Verdict::Whole(length) => (Some(length), length),
            Verdict::Broken(broken) => (None, broken.decoded_end.get()),
            Verdict::NotAnImage => (None, 0),
        };
        let mut image = ProbedImage {
            format,
            len,
            end,
            appended: Vec::new(),
            whole_len: len,
        };
        if format == Format::Jpeg && end < limit {
            image.appended =
                jpeg::appended_images(&mut bytes, start, limit, scratch).unwrap_or_default();
            let last = image.appended.iter().copied().max();
            if let Some(at) = last.filter(|at| len.is_some() && (end..limit).contains(at)) {
                let last = jpeg::validate(&mut bytes, ByteOffset::new(at), limit, scratch);
                if let Ok(Verdict::Whole(length)) = last {
                    image.whole_len = at.checked_add(length);
                }
            }
        }
        Some(image)
    }
}

/// Most orphaned records that are held, or things that FAT folders say, and most
/// places that are looked at for all of them (`A-BOUNDED-ALLOC`). A disk that was
/// in use for years has less than a million pictures.
const MAX_ORPHANS: usize = 1 << 20;
const MAX_CANDIDATES: usize = 1 << 22;

/// Most images of one length that a file is held against. A photograph is there
/// once, or a few times when it was copied. What is there more often is an icon,
/// and says nothing about where a volume began.
const MAX_IMAGES_OF_LENGTH: usize = 8;

impl<V: Read + Seek + Send> Scan<'_, V> {
    /// Recovers the files of the volumes that nothing but these show: those of
    /// `orphans`, and those in FAT folders that were `swept`. The pictures among
    /// what is left are noted. The images are those that were validated, so it
    /// comes after that.
    pub(super) fn place_orphans(&mut self, swept: &SweepResult, mut orphans: OrphanRecords<'_>) {
        let images = self.images_by_length();
        let volumes = orphans.infer_volumes(&images);
        let (clues, listed) = self.fat_folders(&swept.fs_structures);
        let mut cards = self.fat_volumes(&clues, &images);
        if !volumes.is_empty() || !cards.is_empty() {
            let found = self.recover_from(swept, &volumes, &mut cards, &mut orphans);
            let is_whole = |finding: &&Finding| finding.confidence > Confidence::PartialOrThumbnail;
            let whole = found.iter().filter(is_whole).map(Finding::start);
            let whole: HashSet<ByteOffset> = whole.collect();
            let broken = &mut self.report.fragmentation;
            broken.retain(|broken| !whole.contains(&broken.start));
            self.findings.extend(found);
            self.report.volumes.extend(volumes);
            let cards = cards.iter().map(|located| located.volume);
            self.report.volumes.extend(cards);
        }

        let coverage = &mut self.report.coverage;
        for region in orphans.regions {
            coverage.attributed_residue += u64::from(region.is_known);
            coverage.unattributed_residue += u64::from(region.has_orphans && !region.is_known);
        }
        // Of what a cancelled run did not look for, none is known to be lost.
        if !self.control.wait_while_paused(self.progress) {
            return;
        }
        let mut folders = orphans.folders;
        let records = orphans.records.into_iter();
        self.note_mentioned(records.map(|(_, orphan)| orphan.into_file(None, &mut folders)));
        // A volume that is known has read the folders in it itself, and knows which
        // of these files it still had.
        let known: Spans = self.report.volumes.iter().filter_map(fat_range).collect();
        let is_known = |file: &KnownFile| file.source_object.is_some_and(|at| known.contains(at));
        self.note_mentioned(listed.into_iter().filter(|file| !is_known(file)));
    }

    /// Where the images begin that were carved whole and that nothing of today
    /// has, by their length. An image that begins within a sector is a part of
    /// some file.
    fn images_by_length(&self) -> HashMap<u64, Vec<ByteOffset>> {
        let mut images: HashMap<u64, Vec<ByteOffset>> = HashMap::new();
        for finding in &self.findings {
            if finding.confidence == Confidence::ContiguousCarve
                && let [image] = *finding.extents
                && image.start.get().is_multiple_of(SECTOR)
                && !self.in_use.overlaps(image)
            {
                images.entry(image.len).or_default().push(image.start);
            }
        }
        images
    }

    /// What the FAT folders that the `sweep` found say of the clusters of their
    /// volumes, and the pictures that they list.
    fn fat_folders(&mut self, sweep: &FsStructures) -> (Vec<LayoutClue>, Vec<KnownFile>) {
        let view = &mut self.views[0];
        let (mut clues, mut listed) = (Vec::new(), Vec::new());
        for &region in &sweep.fat_folders {
            let is_full = clues.len().max(listed.len()) >= MAX_ORPHANS;
            if is_full || !self.control.wait_while_paused(self.progress) {
                break;
            }
            // A file of today can be the image of a card.
            for free in self.in_use.gaps_in(region) {
                let len = free.end - free.start;
                let free = ByteRange::new(ByteOffset::new(free.start), len);
                clues.extend(fat::layout_clues(view, free, &mut listed));
            }
        }
        (clues, listed)
    }

    /// The FAT volumes that have lost both copies of their boot sector, by the
    /// `clues` that their folders give: which cluster these are in, and in which a
    /// file begins. `images` says where those of each length are.
    fn fat_volumes(
        &mut self,
        clues: &[LayoutClue],
        images: &HashMap<u64, Vec<ByteOffset>>,
    ) -> Vec<LocatedVolume> {
        let view = &mut self.views[0];
        let known = self.report.volumes.iter().map(Volume::layout);
        let known: HashSet<Layout> = known.collect();
        let mut found = Vec::new();
        for kind in [FsKind::Fat32, FsKind::ExFat] {
            let mut votes = Vec::new();
            for (witness, clue) in clues.iter().enumerate() {
                let places = match clue.size {
                    _ if clue.kind != kind || votes.len() >= MAX_CANDIDATES => &[],
                    None => slice::from_ref(&clue.folder),
                    Some(size) => images_of_length(images, size),
                };
                votes.extend(places.iter().flat_map(|&at| {
                    clue.candidate_layouts(at).map(move |layout| LayoutVote {
                        layout,
                        location: at,
                        witness,
                    })
                }));
            }
            for votes in find_agreed_layouts(votes) {
                let layout = votes[0].layout;
                let ends = votes.iter().map(|vote| {
                    let len = clues[vote.witness].size.unwrap_or(SECTOR);
                    ByteRange::new(vote.location, len).end_saturating()
                });
                let end = ends.max().unwrap_or(layout.start);
                if !known.contains(&layout)
                    && let Some(fat) = Fat::from_layout(view, kind, layout, end)
                {
                    found.push(LocatedVolume::new(
                        None,
                        VolumeReader::Fat(fat),
                        self.medium_len,
                    ));
                }
            }
        }
        found
    }

    /// The files of `orphans` that were in one of `volumes`, which no longer has
    /// a table, and those of the `cards`.
    fn recover_from(
        &mut self,
        swept: &SweepResult,
        volumes: &[Volume],
        cards: &mut [LocatedVolume],
        orphans: &mut OrphanRecords<'_>,
    ) -> Vec<Finding> {
        let (control, progress) = (self.control, self.progress);
        let count = (volumes.len() + cards.len()) as u64;
        let counter =
            StageProgress::start(control, progress, Stage::Filesystem, count, Unit::Items);
        let goes_on = || {
            counter.tick();
            control.wait_while_paused(progress)
        };
        let starts = self.starts(swept);
        let mut images = ImageProbe::new(&starts, &goes_on);
        let is_whole = |finding: &&Finding| finding.confidence > Confidence::PartialOrThumbnail;
        let (mut recovered, mut carved) = (Spans::default(), Vec::new());
        for finding in self.findings.iter().filter(is_whole) {
            if finding.stage == Stage::Filesystem {
                recovered.extend(finding.extents.iter().copied());
            } else {
                carved.push(finding);
            }
        }
        images.remember(carved);
        let mut claims = FileRecovery::new(images, &mut self.inventory);
        claims.in_use = mem::take(&mut self.in_use);

        let none = Spans::default();
        let tried = volumes.iter().map(|volume| {
            let start = volume.range.start;
            // Nothing says where it ended.
            let left = self.medium_len.saturating_sub(start.get());
            CandidateLayout {
                layout: volume.layout(),
                ranges: vec![ByteRange::new(start, left)],
                in_use: &none,
            }
        });
        let view = &mut self.views[0];
        orphans.assign_to_volumes(view, &tried.collect::<Vec<_>>(), &mut claims);
        for _ in volumes {
            counter.step();
        }
        let coverage = &mut self.report.coverage;
        for located in cards {
            claims.add_volume(
                view,
                located,
                &swept.fs_structures,
                &mut orphans.folders,
                &mut coverage.journal_deletions,
            );
            counter.step();
        }
        claims.end_before(&recovered);

        self.in_use = claims.in_use;
        let (found, contradicted) = resolve_overlaps(claims.claims);
        coverage.metadata_unconfirmed += claims.unconfirmed + contradicted;
        progress.emit(ScanEvent::StageFinished {
            stage: Stage::Filesystem,
            findings: found.len() as u64,
        });
        found
    }
}

/// What `volume` covers, if it is one of FAT or exFAT.
fn fat_range(volume: &Volume) -> Option<ByteRange> {
    let is_fat = matches!(
        volume.kind,
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat
    );
    is_fat.then_some(volume.range)
}

/// Where the images of `size` bytes are, if one of them can be a file of that
/// size.
fn images_of_length(images: &HashMap<u64, Vec<ByteOffset>>, size: u64) -> &[ByteOffset] {
    let alike = images.get(&size).map(Vec::as_slice);
    let alike = alike.filter(|alike| alike.len() <= MAX_IMAGES_OF_LENGTH);
    alike.unwrap_or_default()
}

/// The file records that lie outside of every table.
pub(super) struct OrphanRecords<'a> {
    /// Those that can lead to a picture and whose volume is not known, each with
    /// the region that it is in.
    records: Vec<(usize, FileRecord)>,
    regions: Vec<RecordRegion>,
    /// The folders that these and all others may have been in.
    folders: FolderCatalog<'a>,
}

/// A region of records that the sweep found.
struct RecordRegion {
    range: ByteRange,
    /// Whether any record is outside of every table, and whether it is known
    /// which volume one of these was in.
    has_orphans: bool,
    is_known: bool,
}

/// A layout that records are tried in. That is all they need to know of a
/// volume, and volumes of several formats can have had the same.
struct CandidateLayout<'a> {
    layout: Layout,
    /// What the volumes laid out so cover.
    ranges: Vec<ByteRange>,
    /// Bytes that others had when the files of these records were gone.
    in_use: &'a Spans,
}

impl<'a> CandidateLayout<'a> {
    /// The layouts of the NTFS volumes among `volumes`, each once.
    fn of_volumes(volumes: &'a [LocatedVolume]) -> Vec<Self> {
        let mut tried: Vec<Self> = Vec::new();
        for (located, _) in ntfs_volumes(volumes) {
            let LocatedVolume { volume, in_use, .. } = located;
            let (layout, range) = (volume.layout(), volume.range);
            if let Some(same) = tried.iter_mut().find(|tried| tried.layout == layout) {
                same.ranges.push(range);
            } else if tried.len() < MAX_LAYOUTS {
                tried.push(Self {
                    layout,
                    ranges: vec![range],
                    in_use,
                });
            }
        }
        tried
    }

    /// Whether any of the volumes has all of `region`.
    fn covers(&self, region: ByteRange) -> bool {
        self.ranges.iter().any(|range| range.contains(region))
    }
}

impl<'a> OrphanRecords<'a> {
    /// Reads those in the regions that the `sweep` found, but for the copies of
    /// records that a table still has, and gives `claims` the files of those
    /// that were in one of `volumes`. What they say of folders joins `folders`.
    fn read<V: Read + Seek>(
        view: &mut V,
        sweep: &FsStructures,
        volumes: &[LocatedVolume],
        mut folders: FolderCatalog<'a>,
        claims: &mut FileRecovery<'_>,
        census: &mut Census,
    ) -> Self {
        let tables: Spans = ntfs_volumes(volumes)
            .flat_map(|(_, fs)| fs.table_ranges())
            .collect();
        let tried = CandidateLayout::of_volumes(volumes);
        let images = &claims.probe;
        let mut records = Vec::new();
        let mut regions = Vec::with_capacity(sweep.ntfs_records.len());
        for &range in &sweep.ntfs_records {
            let mut region = RecordRegion {
                range,
                has_orphans: false,
                is_known: false,
            };
            for outside in tables.gaps_in(range) {
                if !images.goes_on() {
                    break;
                }
                let len = outside.end - outside.start;
                let outside = ByteRange::new(ByteOffset::new(outside.start), len);
                ntfs::for_each_orphan(view, outside, census, &mut folders, |orphan| {
                    region.has_orphans = true;
                    if ntfs_volumes(volumes).any(|(_, fs)| orphan.is_copy_in(fs)) {
                        region.is_known = true;
                        return;
                    }
                    let begins_in = |tried: &CandidateLayout<'_>| {
                        let extents = orphan.extents_in(tried.layout);
                        let first = extents.first();
                        first.is_some_and(|first| images.has_signature_at(first.start))
                    };
                    let is_picture = orphan.has_media_name() || tried.iter().any(begins_in);
                    if is_picture && records.len() < MAX_ORPHANS {
                        records.push((regions.len(), orphan));
                    }
                });
            }
            regions.push(region);
        }
        let mut orphans = Self {
            records,
            regions,
            folders,
        };
        orphans.assign_to_volumes(view, &tried, claims);
        orphans
    }

    /// Gives `claims` the file of each record that was in a volume with one of
    /// the layouts in `tried`, and keeps the pictures for which that is not
    /// known.
    fn assign_to_volumes<V: Read + Seek>(
        &mut self,
        view: &mut V,
        tried: &[CandidateLayout<'_>],
        claims: &mut FileRecovery<'_>,
    ) {
        let there = self.probe_images(view, tried, &mut claims.probe);
        let of_piece = self.match_tables(tried, &there);
        let mut files: Vec<Vec<KnownFile>> = tried.iter().map(|_| Vec::new()).collect();
        let records = mem::take(&mut self.records);
        for ((region, orphan), there) in records.into_iter().zip(there) {
            let exact = there.iter().find(|(_, is_exact)| *is_exact);
            let of_piece = || of_piece.get(&orphan.table_start()).copied();
            if let Some(index) = exact.map(|(index, _)| *index).or_else(of_piece) {
                self.regions[region].is_known = true;
                let layout = tried[index].layout;
                files[index].push(orphan.into_file(Some(layout), &mut self.folders));
            } else if orphan.has_media_name() {
                self.records.push((region, orphan));
            }
        }
        for (files, tried) in files.into_iter().zip(tried) {
            let cluster = tried.layout.cluster_bytes;
            claims.add_files(view, files, cluster, LossReason::Deleted(tried.in_use));
        }
    }

    /// Of each record, the layouts by which its file begins with an image, and
    /// whether that is one of its length.
    fn probe_images<V: Read + Seek>(
        &self,
        view: &mut V,
        tried: &[CandidateLayout<'_>],
        images: &mut ImageProbe<'_>,
    ) -> Vec<Vec<(usize, bool)>> {
        let mut places = Vec::new();
        'all: for (record, (_, orphan)) in self.records.iter().enumerate() {
            for (index, tried) in tried.iter().enumerate() {
                let extents = orphan.extents_in(tried.layout);
                let first = extents.first();
                if first.is_some_and(|first| images.is_possible_at(first.start)) {
                    places.push((extents, record, index));
                }
                if places.len() >= MAX_CANDIDATES {
                    break 'all;
                }
            }
        }
        // A hard disk reads them sooner in its own order.
        places.sort_unstable();
        let mut there = vec![Vec::new(); self.records.len()];
        for (extents, record, index) in places {
            if let Some(image) = images.probe(view, &extents) {
                let is_exact = image.whole_len == Some(self.records[record].1.size());
                there[record].push((index, is_exact));
            }
        }
        there
    }

    /// Which of `tried` is the layout of the volume that each piece of a table
    /// was in, as far as the images say. `there` is what [`OrphanRecords::probe_images`]
    /// found.
    fn match_tables(
        &self,
        tried: &[CandidateLayout<'_>],
        there: &[Vec<(usize, bool)>],
    ) -> HashMap<u64, usize> {
        /// The images of a piece: how many there are, and by each layout how
        /// many of them are where it says, and how many have the length of their
        /// file.
        struct Piece {
            /// One of the regions that it is in.
            region: ByteRange,
            images: usize,
            there: Vec<usize>,
            exact: Vec<usize>,
        }

        let mut pieces: HashMap<u64, Piece> = HashMap::new();
        for ((region, orphan), there) in self.records.iter().zip(there) {
            // What a record holds itself is there by every layout.
            if !orphan.is_in_clusters() {
                continue;
            }
            let piece = pieces.entry(orphan.table_start()).or_insert_with(|| Piece {
                region: self.regions[*region].range,
                images: 0,
                there: vec![0; tried.len()],
                exact: vec![0; tried.len()],
            });
            let is_image = usize::from(orphan.format().is_some());
            piece.images += is_image;
            for &(index, is_exact) in there {
                piece.there[index] += is_image;
                piece.exact[index] += usize::from(is_exact);
            }
        }
        let of_piece = |piece: &Piece| {
            let exact = (0..tried.len()).max_by_key(|index| piece.exact[*index]);
            let over = (0..tried.len()).filter(|index| tried[*index].covers(piece.region));
            let over = over.max_by_key(|index| piece.there[*index]);
            let is_there = |index: &usize| {
                let there = piece.there[*index];
                there > 0 && there * 2 >= piece.images
            };
            exact
                .filter(|index| piece.exact[*index] > 0)
                .or_else(|| over.filter(is_there))
        };
        let pieces = pieces.iter();
        pieces
            .filter_map(|(at, piece)| Some((*at, of_piece(piece)?)))
            .collect()
    }

    /// The volumes that nothing else shows and that the records count from, the
    /// one that most of them do first. `images` says where those of each length
    /// are.
    ///
    /// Each file in one run with an image of its length says where its volume
    /// began, if that image is the file. Those of one volume say the same.
    fn infer_volumes(&self, images: &HashMap<u64, Vec<ByteOffset>>) -> Vec<Volume> {
        let mut votes = Vec::new();
        for (record, (_, orphan)) in self.records.iter().enumerate() {
            for &image in images_of_length(images, orphan.size()) {
                if let Some(layout) = orphan.layout_with_content_at(image)
                    && orphan.extents_in(layout) == [ByteRange::new(image, orphan.size())]
                {
                    votes.push(LayoutVote {
                        layout,
                        location: image,
                        witness: record,
                    });
                }
            }
            if votes.len() >= MAX_CANDIDATES {
                break;
            }
        }
        let volume = |votes: Vec<LayoutVote>| {
            let Layout {
                start,
                cluster_bytes,
            } = votes[0].layout;
            // It went as far as its files and their records at least.
            let ends = votes.iter().map(|vote| {
                let (region, orphan) = &self.records[vote.witness];
                let file = ByteRange::new(vote.location, orphan.size());
                let records = self.regions[*region].range;
                file.end_saturating().max(records.end_saturating())
            });
            let bytes = ends.max().map_or(0, |end| end.get() - start.get());
            Volume::residual(FsKind::Ntfs, start, bytes, cluster_bytes)
        };
        find_agreed_layouts(votes).into_iter().map(volume).collect()
    }
}

/// Most volumes that are looked for, and most layouts a record is tried in
/// (`A-BOUNDED-ALLOC`). A disk that was in use for years has had few.
const MAX_LAYOUTS: usize = 64;

/// One in how many media chance may show a volume that never was.
const MEDIA_PER_FALSE_VOLUME: u128 = 1000;

/// How many of the beginnings on either side of one tell how close to each other
/// chance has put them there. Fewer would tell it less well, and more would take
/// in places where they lie further apart.
const MAX_NEIGHBOURS: usize = 16;

/// What one witness says of its volume, if the thing at `at` is what it means.
#[derive(Clone, Copy, Debug)]
struct LayoutVote {
    layout: Layout,
    location: ByteOffset,
    /// Which of the witnesses it is.
    witness: usize,
}

/// The layouts that more of `votes` agree on than chance would have it, each
/// with its votes, and the one with most first.
fn find_agreed_layouts(mut votes: Vec<LayoutVote>) -> Vec<Vec<LayoutVote>> {
    votes.sort_unstable_by_key(|vote| {
        let Layout {
            start,
            cluster_bytes,
        } = vote.layout;
        (cluster_bytes, start, vote.location, vote.witness)
    });
    // Of two copies of a witness only one counts.
    votes.dedup_by_key(|vote| (vote.layout, vote.location));
    let mut elected = Vec::new();
    while elected.len() < MAX_LAYOUTS
        && let Some(most) = most_agreed_layout(&votes)
    {
        // A file was in one volume. A folder that was copied agrees with itself
        // on others as well, as far from this one as the copy was.
        let witnesses: HashSet<usize> = most.iter().map(|vote| vote.witness).collect();
        votes.retain(|vote| !witnesses.contains(&vote.witness));
        elected.push(most);
    }
    elected
}

/// The votes for the layout with most of them, of those that chance does not
/// explain. `votes` are in the order of [`find_agreed_layouts`].
fn most_agreed_layout(votes: &[LayoutVote]) -> Option<Vec<LayoutVote>> {
    let is_of_size = |one: &LayoutVote, other: &LayoutVote| {
        let size = |vote: &LayoutVote| vote.layout.cluster_bytes;
        size(one) == size(other)
    };
    let is_agreed = |one: &LayoutVote, other: &LayoutVote| one.layout == other.layout;
    let beginnings = votes.chunk_by(is_agreed).count();
    let mut most: Option<&[LayoutVote]> = None;
    for votes in votes.chunk_by(is_of_size) {
        let agreed: Vec<&[LayoutVote]> = votes.chunk_by(is_agreed).collect();
        for (index, votes) in agreed.iter().enumerate() {
            let is_more = most.is_none_or(|most| votes.len() > most.len());
            if is_more && !is_coincidence(&agreed, index, beginnings) {
                most = Some(votes);
            }
        }
    }
    most.map(<[LayoutVote]>::to_vec)
}

/// Whether chance can have made the votes at `index` agree, on one of [`MEDIA_PER_FALSE_VOLUME`]
/// media. `agreed` are the votes for each layout with clusters of one size, by
/// where the volume began, and there are `beginnings` with clusters of any.
///
/// What is taken for something else shows a beginning anywhere. One that has some
/// votes by chance has one more as often as there are such beginnings to a
/// cluster. They are not everywhere as close to each other: small images lie
/// together, and copies of one picture at equal distances. So what counts is how
/// close they are around this one.
fn is_coincidence(agreed: &[&[LayoutVote]], index: usize, beginnings: usize) -> bool {
    let layout = |index: usize| agreed[index][0].layout;
    let first = index.saturating_sub(MAX_NEIGHBOURS);
    let last = (index + MAX_NEIGHBOURS).min(agreed.len() - 1);
    let near = (last - first) as u128;
    let bytes = layout(last).start.get() - layout(first).start.get();
    let clusters = u128::from(bytes / layout(index).cluster_bytes).max(1);
    // Each vote more at least halves the number, or none would say anything.
    if near * 2 > clusters {
        return true;
    }
    let mut by_chance = beginnings as u128 * MEDIA_PER_FALSE_VOLUME;
    for _ in 1..agreed[index].len() {
        by_chance = by_chance * near / clusters;
        if by_chance == 0 {
            break;
        }
    }
    by_chance > 0
}

#[cfg(test)]
mod tests {
    use super::{Layout, LayoutVote, find_agreed_layouts};
    use crate::finding::ByteOffset;
    use crate::fixture::images::Noise;

    const CLUSTER: u64 = 4096;

    /// The vote of a file for the volume that began at a cluster of the medium.
    /// Every file has an image of its own.
    fn vote(began_at: usize, witness: usize) -> LayoutVote {
        LayoutVote {
            layout: Layout {
                start: ByteOffset::new(began_at as u64 * CLUSTER),
                cluster_bytes: CLUSTER,
            },
            location: ByteOffset::new(witness as u64 * CLUSTER),
            witness,
        }
    }

    /// Votes that say nothing: the small images of a browser. Nine in ten lie
    /// together, so that what they show does as well, and the others anywhere on
    /// a terabyte.
    fn chance(noise: &mut Noise, count: usize) -> Vec<LayoutVote> {
        (0..count)
            .map(|witness| {
                let within = if witness % 10 == 0 {
                    1 << 28
                } else {
                    2_500_000
                };
                vote(noise.below(within), witness)
            })
            .collect()
    }

    fn began_at(elected: &[Vec<LayoutVote>]) -> Vec<(u64, usize)> {
        let at = |votes: &Vec<LayoutVote>| votes[0].layout.start.get() / CLUSTER;
        elected
            .iter()
            .map(|votes| (at(votes), votes.len()))
            .collect()
    }

    #[test]
    fn chance_elects_nothing_however_close_it_puts_its_votes() {
        let mut noise = Noise::new(0x51ED_2A11);
        for count in [2, 30, 1000, 20_000, 300_000] {
            for _ in 0..10 {
                let elected = find_agreed_layouts(chance(&mut noise, count));
                assert_eq!(began_at(&elected), [], "{count} votes");
            }
        }
    }

    /// The first partition of Windows XP and of later systems, each with the
    /// files of a folder or two.
    #[test]
    fn volumes_are_told_from_chance_and_from_each_other() {
        let mut votes = chance(&mut Noise::new(7), 20_000);
        for (began_at, files) in [(8, 40), (256, 25)] {
            votes.extend((0..files).map(|file| vote(began_at, 100_000 * began_at + file)));
        }

        let elected = find_agreed_layouts(votes);

        assert_eq!(began_at(&elected), [(8, 40), (256, 25)]);
    }

    /// Two files that say the same are enough where nothing says otherwise.
    #[test]
    fn as_many_have_to_agree_as_there_are_that_do_not() {
        // How many files have to, when so many others show a volume each with
        // clusters of any of so many sizes.
        let needed = |others: usize, sizes: u32| {
            let agreed = |files: &usize| {
                let mut votes: Vec<_> = (0..others)
                    .flat_map(|other| (0..sizes).map(move |size| (other, size)))
                    .map(|(other, size)| {
                        let mut vote = vote(1000 + 37 * other, other);
                        vote.layout.cluster_bytes <<= size;
                        vote
                    })
                    .collect();
                votes.extend((0..*files).map(|file| vote(8, others + file)));
                !find_agreed_layouts(votes).is_empty()
            };
            (1..100).find(agreed)
        };

        assert_eq!(needed(0, 1), Some(2));
        assert_eq!(needed(100, 1), Some(4));
        assert_eq!(needed(100, 17), Some(5));
        assert_eq!(needed(100_000, 1), Some(6));
    }
}
