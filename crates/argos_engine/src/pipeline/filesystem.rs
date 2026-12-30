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
use super::{
    RunningStage, SECTOR, Scan, StageBound, SweepResult, read_exact_at, validate_within_readable,
};
use crate::carve::{self, ExtentReader, Scratch, Verdict, jpeg};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Finding, Format, Spans, Stage, Timestamps, total_len,
    truncate_extents,
};
use crate::fs::apfs::Apfs;
use crate::fs::btrfs::Btrfs;
use crate::fs::ext4::Ext4;
use crate::fs::fat::{self, Fat, ImageLookup, LayoutClue};
use crate::fs::ntfs::{self, FileRecord, FolderCatalog, Ntfs};
use crate::fs::{
    self, Files, FsKind, FsStructures, KnownFile, Layout, Origin, Volume, VolumeHeader,
};
use crate::manifest::{Ceiling, Coverage};

/// Most orphaned records that are held, or things that FAT folders say, and most
/// places that are looked at for all of them (`A-BOUNDED-ALLOC`). A disk that was
/// in use for years has less than a million pictures.
const MAX_ORPHANS: usize = 1 << 20;
const MAX_CANDIDATES: usize = 1 << 22;

/// Most images of one length that a file is held against. A photograph is there
/// once, or a few times when it was copied. What is there more often is an icon,
/// and says nothing about where a volume began.
const MAX_IMAGES_OF_LENGTH: usize = 8;

/// Most volumes that are looked for, and most layouts a record is tried in
/// (`A-BOUNDED-ALLOC`). A disk that was in use for years has had few.
const MAX_LAYOUTS: usize = 64;

/// One in how many media chance may show a volume that never was.
const MEDIA_PER_FALSE_VOLUME: u128 = 1000;

/// How many of the beginnings on either side of one tell how close to each other
/// chance has put them there. Fewer would tell it less well, and more would take
/// in places where they lie further apart.
const MAX_NEIGHBOURS: usize = 16;

/// Where the images of each length begin.
type ImagesByLength = HashMap<u64, Vec<ByteOffset>>;

impl<V: Read + Seek + Send> Scan<'_, V> {
    /// Recovers the files that are gone from every volume the sweep located, and
    /// those of the NTFS records that a format left behind and that were in one
    /// of these. Returns the records whose volume is not known, and the folders that
    /// these may have been in. The pictures that all of these tell of are noted,
    /// whether or not they are found.
    pub(super) fn recover_filesystems<'s>(
        &mut self,
        swept: &'s SweepResult,
    ) -> (OrphanRecords, FolderCatalog<'s>) {
        let structures = &swept.fs_structures;
        let signatures = self.signature_index(swept);
        let view = &mut self.medium.views[0];
        let mut volumes = locate_volumes(view, structures, self.medium.len, self.range);
        self.report.volumes = volumes.iter().map(|located| located.volume).collect();

        let bound = StageBound::items(volumes.len());
        let stage = self.monitor.start(Stage::Filesystem, bound);
        let mut folders = FolderCatalog::from_index_entries(&structures.ntfs_index_entries);
        let probe = ImageProbe::new(&signatures, &stage);
        let mut recovery = self.file_recovery(structures, &mut folders, probe);
        for located in &mut volumes {
            if !stage.goes_on() {
                break;
            }
            recovery.add_volume(located);
            stage.step();
        }
        let orphans = OrphanRecords::read(&mut recovery, &volumes);
        let mut found = recovery.finish();

        name_by_times_and_size(&mut folders, &mut found);
        // Any record can be that of a listed file until all have been read.
        if stage.goes_on() {
            self.note_lost_files(folders.files_without_record());
        }
        stage.finish(found.len() as u64);
        self.findings.extend(found);
        (orphans, folders)
    }

    /// Recovers the files of the volumes that nothing but these show: those of
    /// `orphans`, and those in FAT folders that were `swept`. The pictures among
    /// what is left are noted. The images are those that were validated, so it
    /// comes after that.
    pub(super) fn recover_orphans<'s>(
        &mut self,
        swept: &'s SweepResult,
        mut orphans: OrphanRecords,
        mut folders: FolderCatalog<'s>,
    ) {
        let images = self.images_by_length();
        let (clues, listed) = self.read_fat_folders(&swept.fs_structures);
        let mut volumes = InferredVolumes {
            ntfs: orphans.infer_volumes(&images),
            fat: self.locate_fat_volumes(&clues, &images),
        };
        if volumes.count() > 0 {
            let found = self.recover_inferred(swept, &mut volumes, &mut orphans, &mut folders);
            let whole: HashSet<ByteOffset> = found
                .iter()
                .filter(|finding| finding.is_whole())
                .map(Finding::start)
                .collect();
            let broken = &mut self.report.fragmentation;
            broken.retain(|broken| !whole.contains(&broken.start));
            self.findings.extend(found);
            let fat = volumes.fat.iter().map(|located| located.volume);
            self.report
                .volumes
                .extend(volumes.ntfs.into_iter().chain(fat));
        }

        let coverage = &mut self.report.coverage;
        for region in orphans.regions {
            coverage.attributed_residue += u64::from(region.is_known);
            coverage.unattributed_residue += u64::from(region.has_orphans && !region.is_known);
        }
        // Of what a cancelled run did not look for, none is known to be lost.
        if self.monitor.must_stop() {
            return;
        }
        let records = orphans.records.into_iter();
        self.note_lost_files(records.map(|orphan| orphan.record.into_file(None, &mut folders)));
        // A volume that is known has read the folders in it itself, and knows which
        // of these files it still had.
        let known: Spans = self.report.volumes.iter().filter_map(fat_range).collect();
        let is_known = |file: &KnownFile| file.source_object.is_some_and(|at| known.contains(at));
        self.note_lost_files(listed.into_iter().filter(|file| !is_known(file)));
    }

    /// The files of `orphans` that were in one of `volumes`, of which none has a
    /// table any more, and those that the FAT volumes among these list.
    fn recover_inferred<'s>(
        &mut self,
        swept: &'s SweepResult,
        volumes: &mut InferredVolumes,
        orphans: &mut OrphanRecords,
        folders: &mut FolderCatalog<'s>,
    ) -> Vec<Finding> {
        let bound = StageBound::items(volumes.count());
        let stage = self.monitor.start(Stage::Filesystem, bound);
        let signatures = self.signature_index(swept);
        let mut probe = ImageProbe::new(&signatures, &stage);
        let mut recovered = Spans::default();
        for finding in self.findings.iter().filter(|finding| finding.is_whole()) {
            if finding.stage == Stage::Filesystem {
                recovered.extend(finding.extents.iter().copied());
            } else {
                probe.remember(finding);
            }
        }

        let nothing = Spans::default();
        let layouts: Vec<CandidateLayout<'_>> = (volumes.ntfs.iter())
            .map(|volume| CandidateLayout {
                layout: volume.layout(),
                // Nothing says where it ended.
                ranges: vec![(volume.range.start.get()..self.medium.len).into()],
                in_use: &nothing,
            })
            .collect();
        let mut recovery = self.file_recovery(&swept.fs_structures, folders, probe);
        orphans.assign_to_volumes(&mut recovery, &layouts);
        for _ in &volumes.ntfs {
            stage.step();
        }
        for located in &mut volumes.fat {
            recovery.add_volume(located);
            stage.step();
        }
        for claim in &mut recovery.claims {
            claim.truncate_before(&recovered);
        }
        let found = recovery.finish();
        stage.finish(found.len() as u64);
        found
    }

    fn file_recovery<'a, 's>(
        &'a mut self,
        structures: &'s FsStructures,
        folders: &'a mut FolderCatalog<'s>,
        probe: ImageProbe<'a>,
    ) -> FileRecovery<'a, 's, V> {
        FileRecovery {
            view: &mut self.medium.views[0],
            structures,
            folders,
            probe,
            inventory: &mut self.inventory,
            in_use: &mut self.in_use,
            coverage: &mut self.report.coverage,
            claims: Vec::new(),
        }
    }

    /// Where the images begin that were `swept`.
    fn signature_index(&self, swept: &SweepResult) -> SignatureIndex {
        let has_all = self.config.stages.carving && !swept.ceilings.contains(&Ceiling::Detection);
        SignatureIndex {
            offsets: swept.candidates.iter().map(|image| image.offset).collect(),
            searched: has_all.then_some(self.range),
            unreadable: self.unreadable(),
        }
    }

    /// Notes `files` of which only what mentions them is known, and where on the
    /// medium that lies. Within a file of today it can be a part of the image of a
    /// disk, whose files are not lost.
    fn note_lost_files(&mut self, files: impl IntoIterator<Item = KnownFile>) {
        for file in files {
            let is_in_use = |at| self.in_use.contains(at);
            if !file.source_object.is_some_and(is_in_use) {
                self.inventory.note(&file);
            }
        }
    }

    /// Where the images begin that were carved whole and that nothing of today
    /// has, by their length. An image that begins within a sector is a part of
    /// some file.
    fn images_by_length(&self) -> ImagesByLength {
        let mut images = ImagesByLength::new();
        for finding in &self.findings {
            if finding.confidence == Confidence::ContiguousCarve
                && let [image] = *finding.extents
                && image.start.get().is_multiple_of(SECTOR)
                && !self.in_use.overlaps(image)
            {
                images.entry(image.len).or_default().push(image.start);
            }
        }
        images.retain(|_, starts| starts.len() <= MAX_IMAGES_OF_LENGTH);
        images
    }

    /// What the FAT folders among the `structures` say of the clusters of their
    /// volumes, and the pictures that they list.
    fn read_fat_folders(&mut self, structures: &FsStructures) -> (Vec<LayoutClue>, Vec<KnownFile>) {
        let view = &mut self.medium.views[0];
        let (mut clues, mut listed) = (Vec::new(), Vec::new());
        for &region in &structures.fat_folders {
            let is_full = clues.len().max(listed.len()) >= MAX_ORPHANS;
            if is_full || self.monitor.must_stop() {
                break;
            }
            // A file of today can be the image of a card.
            for free in self.in_use.gaps_in(region) {
                clues.extend(fat::layout_clues(view, free.into(), &mut listed));
            }
        }
        (clues, listed)
    }

    /// The FAT volumes that have lost both copies of their boot sector, by the
    /// `clues` that their folders give: which cluster these are in, and in which a
    /// file begins. `images` says where those of each length are.
    fn locate_fat_volumes(
        &mut self,
        clues: &[LayoutClue],
        images: &ImagesByLength,
    ) -> Vec<LocatedVolume> {
        let view = &mut self.medium.views[0];
        let known: HashSet<Layout> = self.report.volumes.iter().map(Volume::layout).collect();
        let mut found = Vec::new();
        for kind in [FsKind::Fat32, FsKind::ExFat] {
            for votes in find_agreed_layouts(votes_of_clues(clues, kind, images)) {
                let layout = votes[0].layout;
                let ends = votes.iter().map(|vote| {
                    let len = clues[vote.witness].size.unwrap_or(SECTOR);
                    ByteRange::new(vote.location, len).end_saturating()
                });
                let end = ends.max().unwrap_or(layout.start);
                if !known.contains(&layout)
                    && let Some(fat) = Fat::from_layout(view, kind, layout, end)
                {
                    let reader = VolumeReader::Fat(fat);
                    found.push(LocatedVolume::new(None, reader, self.medium.len));
                }
            }
        }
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

/// Names what was `found` without one from the entries of directory indexes that
/// have lost the number of their record, and says which of `folders` had it.
///
/// An entry that was removed stays in the slack of the index buffer, and the
/// first of those lost its number to the mark of the end. So the times and the
/// size have to agree, and with one finding only. Nothing here creates an extent
/// (`A-CONFIDENCE-HONEST`).
fn name_by_times_and_size(folders: &mut FolderCatalog<'_>, found: &mut [Finding]) {
    let mut unnamed: HashMap<_, Vec<&mut Finding>> = HashMap::new();
    for finding in found.iter_mut().filter(|finding| finding.name.is_none()) {
        let Timestamps {
            created, modified, ..
        } = finding.timestamps;
        let facts = (created, modified, finding.declared_size);
        unnamed.entry(facts).or_default().push(finding);
    }
    for findings in unnamed.into_values() {
        if let Ok([only]) = <[_; 1]>::try_from(findings)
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

    /// Whether `other` is the same volume with another size.
    fn is_same_volume(&self, other: &Self) -> bool {
        matches!(
            (&self.reader, &other.reader),
            (VolumeReader::Ext4(fs), VolumeReader::Ext4(other)) if fs.is_same_volume(other)
        )
    }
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
    /// The volume a `header` belongs to, if there is one. `structures` are what
    /// else the medium has.
    fn locate<V: Read + Seek>(
        view: &mut V,
        header: VolumeHeader,
        structures: &FsStructures,
    ) -> Option<Self> {
        let VolumeHeader { kind, at } = header;
        match kind {
            FsKind::Ntfs => Ntfs::locate(view, at).map(Self::Ntfs),
            FsKind::Ext4 => Ext4::locate(view, at).map(Self::Ext4),
            FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat => {
                Fat::locate(view, at).map(Self::Fat)
            }
            FsKind::Apfs => Apfs::locate(view, at).map(Self::Apfs),
            FsKind::Btrfs => Btrfs::locate(view, at, &structures.btrfs_blocks).map(Self::Btrfs),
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

/// The volumes that the anchors of a `sweep` belong to, each once, with what
/// reads them: those of today first, and either kind by where they begin.
///
/// A volume has several anchors, because most systems keep copies of the first.
/// Others are 512 bytes that happen to look like one, of which a terabyte holds
/// many. Nothing in them tells these apart. The readers do, by looking for what
/// an anchor says there is: without that, a scan would open and walk every
/// coincidence, which takes hours on a terabyte (`A-CONFIDENCE-HONEST`).
///
/// A size is the volume's own claim, and none reaches past `medium_len`.
fn locate_volumes<V: Read + Seek>(
    view: &mut V,
    structures: &FsStructures,
    medium_len: u64,
    range: ByteRange,
) -> Vec<LocatedVolume> {
    let swept = Spans::from_iter([range]);
    let mut partitions = fs::partitions(view, medium_len);
    partitions.retain(|partition| swept.overlaps(*partition));

    let mut volumes = volumes_with_header(view, structures, &partitions, medium_len);
    let without_header = volumes_without_header(view, structures, &partitions, &volumes);
    volumes.extend(
        without_header
            .into_iter()
            .map(|reader| LocatedVolume::new(None, reader, medium_len)),
    );
    volumes.sort_by_key(|located| (located.volume.range, located.header));
    mark_current(&mut volumes, &partitions);
    volumes.sort_by_key(|located| located.volume.origin == Origin::Residual);
    without_superseded(volumes)
}

/// Those that the headers which were found belong to, and the first ones of the `partitions`.
///
/// A sweep of a range that has not that anchor can still have a copy of it. So it is read where it should
/// be, or a volume of today would be taken for one that is gone.
fn volumes_with_header<V: Read + Seek>(
    view: &mut V,
    structures: &FsStructures,
    partitions: &[ByteRange],
    medium_len: u64,
) -> Vec<LocatedVolume> {
    let mut headers: Vec<VolumeHeader> = partitions
        .iter()
        .flat_map(|partition| fs::primary_headers(view, partition.start))
        .collect();
    headers.extend(&structures.headers);
    headers.sort_unstable();
    headers.dedup();
    let mut volumes: Vec<LocatedVolume> = headers
        .into_iter()
        .filter_map(|header| {
            let reader = VolumeReader::locate(view, header, structures)?;
            Some(LocatedVolume::new(Some(header.at), reader, medium_len))
        })
        .collect();
    volumes.sort_by_key(|located| (located.volume.range, located.header));
    let mut seen = HashSet::new();
    volumes.retain(|located| {
        // An anchor that an earlier format of this size left says of all that is
        // there today that it is that volume's.
        seen.insert(Volume {
            formatted: None,
            ..located.volume
        })
    });
    volumes
}

/// A volume can have lost all of its anchors. An APFS container keeps no copy of
/// a superblock away from its beginning, and most formats write over both boot
/// sectors of an NTFS volume. So one without any is looked for by the rest of
/// what it wrote.
fn volumes_without_header<V: Read + Seek>(
    view: &mut V,
    structures: &FsStructures,
    partitions: &[ByteRange],
    known: &[LocatedVolume],
) -> Vec<VolumeReader> {
    let mut containers = Spans::default();
    let (mut known_ntfs, mut known_btrfs) = (Vec::new(), Vec::new());
    for located in known {
        match &located.reader {
            VolumeReader::Apfs(_) => containers.extend([located.volume.range]),
            VolumeReader::Ntfs(fs) => known_ntfs.push(fs),
            VolumeReader::Btrfs(fs) => known_btrfs.push(fs),
            VolumeReader::Ext4(_) | VolumeReader::Fat(_) => {}
        }
    }
    let starts: Vec<ByteOffset> = partitions.iter().map(|partition| partition.start).collect();
    let apfs = Apfs::from_objects(view, &structures.apfs_objects, &containers);
    let ntfs = Ntfs::from_tables(view, &structures.ntfs_tables, &known_ntfs);
    let btrfs = Btrfs::from_blocks(view, &structures.btrfs_blocks, &known_btrfs, &starts);
    (apfs.map(VolumeReader::Apfs).into_iter())
        .chain(ntfs.into_iter().map(VolumeReader::Ntfs))
        .chain(btrfs.into_iter().map(VolumeReader::Btrfs))
        .collect()
}

/// Where the partition table of the medium has a partition, one volume is of
/// today. Of those that begin there it is the one whose first anchor is there
/// and nearest to the beginning: every format writes that one, over what it
/// finds, and what lies further on it may leave.
fn mark_current(volumes: &mut [LocatedVolume], partitions: &[ByteRange]) {
    for partition in partitions {
        let at_start = volumes.iter_mut().filter(|located| {
            located.volume.range.start == partition.start && located.has_primary_header()
        });
        if let Some(located) = at_start.min_by_key(|located| located.header) {
            located.volume.origin = Origin::Current;
        }
    }
}

/// `volumes` but for those that are one before them with the size that it has now. Its files are not lost. Of NTFS only the table tells,
/// which is then left to the first.
fn without_superseded(volumes: Vec<LocatedVolume>) -> Vec<LocatedVolume> {
    let mut kept: Vec<LocatedVolume> = Vec::with_capacity(volumes.len());
    for mut located in volumes {
        if let VolumeReader::Ntfs(fs) = &mut located.reader {
            for other in ntfs_readers(&kept) {
                fs.release_shared_table(other);
            }
        }
        if !kept.iter().any(|other| located.is_same_volume(other)) {
            kept.push(located);
        }
    }
    kept
}

/// What reads each NTFS volume among `volumes`.
fn ntfs_readers(volumes: &[LocatedVolume]) -> impl Iterator<Item = &Ntfs> {
    volumes.iter().filter_map(|located| match &located.reader {
        VolumeReader::Ntfs(fs) => Some(fs),
        _ => None,
    })
}

/// The files that volumes have lost, as far as the bytes bear them out.
struct FileRecovery<'a, 's, V> {
    view: &'a mut V,
    /// What the sweep found.
    structures: &'s FsStructures,
    folders: &'a mut FolderCatalog<'s>,
    probe: ImageProbe<'a>,
    /// What each of them is noted in.
    inventory: &'a mut Inventory,
    /// Bytes that files have today.
    in_use: &'a mut Spans,
    coverage: &'a mut Coverage,
    claims: Vec<Claim>,
}

/// How files were lost that a volume had.
#[derive(Clone, Copy)]
enum LossReason<'a> {
    /// Somebody deleted them. The volume may have given their place to one of
    /// those that it had in the end, which have these bytes.
    Deleted { in_use: &'a Spans },
    /// Their volume was lost with them. They had their places until this time at
    /// least.
    Formatted { last_used: Option<SystemTime> },
    /// They are not lost: a file of today has their volume in it, as the image of
    /// a disk does. What is in there is found all the same.
    NotLost { last_used: Option<SystemTime> },
}

impl<V: Read + Seek> FileRecovery<'_, '_, V> {
    /// Adds the files that the volume `located` has lost. What one of today still
    /// has is noted, by its place and by its name, and added when it lies in
    /// pieces.
    fn add_volume(&mut self, located: &mut LocatedVolume) {
        let files = self.read_files(located);
        let is_current = located.volume.origin == Origin::Current;
        if is_current {
            self.in_use.unite(files.in_use);
        } else {
            located.in_use = files.in_use;
        }
        // What was made last on a volume says how long it was in use, and for
        // that long it had the files it still had in the end.
        let known = files.existing.iter().chain(&files.deleted);
        let last_used = known.filter_map(|file| file.timestamps.created).max();
        let cluster = located.volume.allocation_bytes;
        let in_use = &located.in_use;
        self.add_files(files.deleted, cluster, LossReason::Deleted { in_use });
        if is_current {
            for file in files.existing {
                self.inventory.note_today(&file);
                self.add_in_pieces(file);
            }
            return;
        }
        let is_within_file = |header: ByteOffset| self.in_use.contains(header.get());
        let reason = if located.header.is_some_and(is_within_file) {
            LossReason::NotLost { last_used }
        } else {
            LossReason::Formatted { last_used }
        };
        self.add_files(files.existing, cluster, reason);
    }

    /// What the metadata of the volume still says about its files.
    ///
    /// FAT does not say where a file went on, so its reader needs to know where
    /// images begin and which extents are whole ones, and leaves out what others
    /// have itself. Of folders that nothing leads to any more, it learns from
    /// the sweep, as the one of APFS does of former blocks. The one of NTFS
    /// looks for a folder that its table does not have among all of those. NTFS
    /// keeps a journal as well.
    fn read_files(&mut self, located: &mut LocatedVolume) -> Files {
        let (view, structures) = (&mut *self.view, self.structures);
        let origin = located.volume.origin;
        match &mut located.reader {
            VolumeReader::Ntfs(fs) => {
                let deletions = fs.change_journal(view);
                self.coverage.journal_deletions += deletions.len() as u64;
                fs.recover_deleted(view, &deletions, self.folders)
            }
            VolumeReader::Ext4(fs) => fs.recover_deleted(view, origin),
            VolumeReader::Fat(fs) => {
                let probe = &mut self.probe;
                let images = ImageLookup {
                    starts: &probe.signatures.offsets,
                    whole_len: |view: &mut V, extents: &[ByteRange]| {
                        probe.probe(view, extents)?.whole_len
                    },
                };
                fs.recover_deleted(view, &structures.fat_folders, images, origin)
            }
            VolumeReader::Apfs(fs) => fs.recover_deleted(view, &structures.apfs_objects),
            VolumeReader::Btrfs(fs) => fs.recover_deleted(view, &structures.btrfs_blocks),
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
    fn add_files(&mut self, mut files: Vec<KnownFile>, cluster: u64, reason: LossReason<'_>) {
        let (in_use, volume_last_used) = match reason {
            LossReason::Deleted { in_use } => (Some(in_use), None),
            LossReason::Formatted { last_used } | LossReason::NotLost { last_used } => {
                (None, last_used)
            }
        };
        // A hard disk reads them sooner in its own order.
        files.sort_by_key(|file| file.extents.first().copied());
        for file in files {
            let image = self.probe.probe_file(self.view, &file);
            // Nobody looks for any more of them once the run was cancelled.
            if image.is_none() && !self.probe.stage.goes_on() {
                continue;
            }
            if !matches!(reason, LossReason::NotLost { .. }) {
                self.inventory.note(&file);
            }
            let Some(image) = image else {
                self.coverage.metadata_unconfirmed += u64::from(has_image_name(&file));
                continue;
            };
            let mut claim = Claim {
                file,
                image,
                volume_last_used,
            };
            for others in in_use.into_iter().chain([&*self.in_use]) {
                claim.truncate_before(others);
            }
            if let Some(next) = self.probe.signatures.next_file_start(&claim, cluster) {
                claim.truncate_before(&Spans::from_iter([ByteRange::new(next, 1)]));
            }
            self.claims.push(claim);
        }
    }

    /// Adds a file that a volume of today has in pieces, when it is an image and
    /// all of it is there. One that is in a single piece is found without its
    /// volume.
    fn add_in_pieces(&mut self, file: KnownFile) {
        if let [first, _, ..] = file.extents[..]
            && self.probe.signatures.contains(first.start)
            && let Some(image) = self.probe.probe(self.view, &file.extents)
            && image.len.is_some()
        {
            self.claims.push(Claim {
                file,
                image,
                volume_last_used: None,
            });
        }
    }

    /// What the claims come to. Those that come to nothing are counted.
    fn finish(self) -> Vec<Finding> {
        let claim_count = self.claims.len();
        let found = resolve_overlaps(self.claims);
        self.coverage.metadata_unconfirmed += (claim_count - found.len()) as u64;
        found
    }
}

/// Whether the file has the name of an image that this tool recovers.
fn has_image_name(file: &KnownFile) -> bool {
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
        let had_until = times.deleted.or(self.volume_last_used);
        (had_until, times, self.file.size)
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
        let is_whole = image.len.is_some_and(|len| len <= total_len(&file.extents));
        let (confidence, extents) = if is_whole {
            (file.confidence, file.extents)
        } else if file.confidence < Confidence::JournalResidue {
            let decoded = truncate_extents(&file.extents, image.end);
            (Confidence::PartialOrThumbnail, decoded)
        } else {
            (Confidence::PartialOrThumbnail, file.extents)
        };
        Finding {
            declared_size: Some(file.size),
            timestamps: file.timestamps,
            name: file.name.map(String::into_boxed_str),
            folder: file.folder,
            source_object: file.source_object,
            ..Finding::new(image.format, Stage::Filesystem, confidence, extents)
        }
    }
}

/// The findings that `claims` come to.
///
/// Files that were deleted one after another can have had the same place, and it
/// holds what the last of them wrote. An exact one has its bytes, so any other
/// ends before those. Of the others that begin at one byte only the last has
/// what is there.
fn resolve_overlaps(mut claims: Vec<Claim>) -> Vec<Finding> {
    let exact: Spans = claims
        .iter()
        .filter(|claim| claim.has_exact_length())
        .flat_map(|claim| claim.file.extents.iter().copied())
        .collect();
    let mut latest = HashMap::new();
    for claim in &mut claims {
        claim.truncate_before(&exact);
        if let Some(first) = claim.file.extents.first() {
            let latest = latest.entry(first.start).or_default();
            *latest = claim.recency().max(*latest);
        }
    }
    claims.retain(|claim| {
        let first = claim.file.extents.first();
        first.is_some_and(|first| {
            claim.has_exact_length() || latest[&first.start] == claim.recency()
        })
    });
    claims.into_iter().map(Claim::into_finding).collect()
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

    /// Where in the extents of `claim` a file begins that left no metadata.
    ///
    /// An image that begins on a `cluster`, behind the one of the claim, is the
    /// first of another file. Cameras append images to their files as well, but
    /// list them in the first.
    fn next_file_start(&self, claim: &Claim, cluster: u64) -> Option<ByteOffset> {
        let image = &claim.image;
        let mut before = 0_u64;
        for extent in &claim.file.extents {
            let first = self.offsets.partition_point(|at| *at < extent.start);
            let after = self
                .offsets
                .partition_point(|at| *at < extent.end_saturating());
            let next = self.offsets[first..after].iter().find(|start| {
                let within = start.get() - extent.start.get();
                let at = before.saturating_add(within);
                let is_behind = at > 0 && at.saturating_add(cluster) > image.end;
                within.is_multiple_of(cluster) && is_behind && !image.appended.contains(&at)
            });
            if next.is_some() {
                return next.copied();
            }
            before = before.saturating_add(extent.len);
        }
        None
    }
}

/// What the extents of files hold.
///
/// It keeps the answers, so that a file its reader asked about is not decoded
/// again to be confirmed.
struct ImageProbe<'a> {
    signatures: &'a SignatureIndex,
    stage: &'a RunningStage<'a>,
    cache: HashMap<Vec<ByteRange>, Option<ProbedImage>>,
    scratch: Scratch,
}

impl<'a> ImageProbe<'a> {
    fn new(signatures: &'a SignatureIndex, stage: &'a RunningStage<'a>) -> Self {
        Self {
            signatures,
            stage,
            cache: HashMap::new(),
            scratch: Scratch::new(),
        }
    }

    /// Takes in an image that was `carved` whole, so that it is not read again.
    fn remember(&mut self, carved: &Finding) {
        let image = ProbedImage::new(carved.format, Verdict::Whole(carved.length()));
        self.cache.insert(carved.extents.to_vec(), Some(image));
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
        if file.name.is_some() && !has_image_name(file) && !self.signatures.contains(first) {
            return None;
        }
        self.probe(view, &file.extents)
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
        if !self.stage.goes_on() {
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
        let mut prefix = [0_u8; carve::MAX_SIGNATURE_BYTES];
        read_exact_at(view, extents.first()?.start.get(), &mut prefix).ok()?;
        let format = carve::identify(&prefix)?;

        let scratch = &mut self.scratch;
        let mut bytes = ExtentReader::new(view, extents);
        let len = bytes.len();
        let readable = total_len(&self.signatures.unreadable.uncovered_prefix(extents));
        let (verdict, _) = validate_within_readable(format, &mut bytes, 0..len, readable, scratch);
        let mut image = ProbedImage::new(format, verdict);
        if format == Format::Jpeg && image.end < len {
            image.find_appended(&mut bytes, scratch);
        }
        Some(image)
    }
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

impl ProbedImage {
    fn new(format: Format, verdict: Verdict) -> Self {
        let (len, end) = match verdict {
            Verdict::Whole(len) => (Some(len), len),
            Verdict::Broken(broken) => (None, broken.decoded_end.get()),
            Verdict::NotAnImage => (None, 0),
        };
        Self {
            format,
            len,
            end,
            appended: Vec::new(),
            whole_len: len,
        }
    }

    fn find_appended<V: Read + Seek>(
        &mut self,
        bytes: &mut ExtentReader<'_, V>,
        scratch: &mut Scratch,
    ) {
        let limit = bytes.len();
        let appended = jpeg::appended_images(bytes, ByteOffset::new(0), limit, scratch);
        self.appended = appended.unwrap_or_default();
        if self.len.is_some()
            && let Some(&last) = self.appended.iter().max()
            && (self.end..limit).contains(&last)
            && let Ok(Verdict::Whole(len)) =
                jpeg::validate(bytes, ByteOffset::new(last), limit, scratch)
        {
            self.whole_len = last.checked_add(len);
        }
    }
}

/// Volumes that only the files which they had show.
struct InferredVolumes {
    ntfs: Vec<Volume>,
    fat: Vec<LocatedVolume>,
}

impl InferredVolumes {
    fn count(&self) -> usize {
        self.ntfs.len() + self.fat.len()
    }
}

/// The file records that lie outside of every table.
#[derive(Default)]
pub(super) struct OrphanRecords {
    /// Those that can lead to a picture and whose volume is not known.
    records: Vec<OrphanRecord>,
    regions: Vec<RecordRegion>,
}

struct OrphanRecord {
    record: FileRecord,
    /// Which of the regions it is in.
    region: usize,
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
        let mut candidates: Vec<Self> = Vec::new();
        for LocatedVolume { volume, in_use, .. } in volumes {
            if volume.kind != FsKind::Ntfs {
                continue;
            }
            let layout = volume.layout();
            let mut same = candidates.iter_mut();
            if let Some(same) = same.find(|candidate| candidate.layout == layout) {
                same.ranges.push(volume.range);
            } else if candidates.len() < MAX_LAYOUTS {
                candidates.push(Self {
                    layout,
                    ranges: vec![volume.range],
                    in_use,
                });
            }
        }
        candidates
    }

    /// Whether any of the volumes has all of `region`.
    fn covers(&self, region: ByteRange) -> bool {
        self.ranges.iter().any(|range| range.contains(region))
    }
}

/// A layout by which the file of a record begins with an image.
#[derive(Clone, Copy)]
struct LayoutMatch {
    candidate: usize,
    /// Whether the image is as long as the file.
    is_exact: bool,
}

impl OrphanRecords {
    /// Reads those in the regions that the sweep found, but for the copies of
    /// records that a table still has, and gives `recovery` the files of those
    /// that were in one of `volumes`.
    fn read<V: Read + Seek>(
        recovery: &mut FileRecovery<'_, '_, V>,
        volumes: &[LocatedVolume],
    ) -> Self {
        let tables: Spans = ntfs_readers(volumes).flat_map(Ntfs::table_ranges).collect();
        let candidates = CandidateLayout::of_volumes(volumes);
        let ImageProbe {
            signatures, stage, ..
        } = recovery.probe;
        let begins_with_image = |record: &FileRecord, candidate: &CandidateLayout<'_>| {
            let extents = record.extents_in(candidate.layout);
            extents
                .first()
                .is_some_and(|first| signatures.contains(first.start))
        };
        let may_be_picture = |record: &FileRecord| {
            let mut candidates = candidates.iter();
            record.has_media_name() || candidates.any(|layout| begins_with_image(record, layout))
        };

        let mut orphans = Self::default();
        for (region, &range) in recovery.structures.ntfs_records.iter().enumerate() {
            let (mut has_orphans, mut is_known) = (false, false);
            for outside in tables.gaps_in(range) {
                if !stage.goes_on() {
                    break;
                }
                let census = &mut recovery.coverage.residue_census;
                let (view, folders) = (&mut *recovery.view, &mut *recovery.folders);
                ntfs::for_each_orphan(view, outside.into(), census, folders, |record| {
                    has_orphans = true;
                    if ntfs_readers(volumes).any(|fs| record.is_copy_in(fs)) {
                        is_known = true;
                    } else if may_be_picture(&record) && orphans.records.len() < MAX_ORPHANS {
                        orphans.records.push(OrphanRecord { record, region });
                    }
                });
            }
            orphans.regions.push(RecordRegion {
                range,
                has_orphans,
                is_known,
            });
        }
        orphans.assign_to_volumes(recovery, &candidates);
        orphans
    }

    /// Gives `recovery` the file of each record that was in a volume with one of
    /// the layouts in `candidates`, and keeps the pictures for which that is not
    /// known.
    fn assign_to_volumes<V: Read + Seek>(
        &mut self,
        recovery: &mut FileRecovery<'_, '_, V>,
        candidates: &[CandidateLayout<'_>],
    ) {
        let matches = self.probe_images(recovery, candidates);
        let candidate_by_table = self.match_tables(candidates, &matches);
        let mut files: Vec<Vec<KnownFile>> = candidates.iter().map(|_| Vec::new()).collect();
        for (orphan, matches) in mem::take(&mut self.records).into_iter().zip(matches) {
            let exact = matches.iter().find(|found| found.is_exact);
            let of_table = || {
                candidate_by_table
                    .get(&orphan.record.table_start())
                    .copied()
            };
            if let Some(index) = exact.map(|found| found.candidate).or_else(of_table) {
                self.regions[orphan.region].is_known = true;
                let layout = Some(candidates[index].layout);
                files[index].push(orphan.record.into_file(layout, recovery.folders));
            } else if orphan.record.has_media_name() {
                self.records.push(orphan);
            }
        }
        for (files, candidate) in files.into_iter().zip(candidates) {
            let in_use = candidate.in_use;
            let cluster = candidate.layout.cluster_bytes;
            recovery.add_files(files, cluster, LossReason::Deleted { in_use });
        }
    }

    /// Of each record, the layouts by which its file begins with an image.
    fn probe_images<V: Read + Seek>(
        &self,
        recovery: &mut FileRecovery<'_, '_, V>,
        candidates: &[CandidateLayout<'_>],
    ) -> Vec<Vec<LayoutMatch>> {
        let signatures = recovery.probe.signatures;
        let mut places = Vec::new();
        'all: for (index, orphan) in self.records.iter().enumerate() {
            for (candidate, CandidateLayout { layout, .. }) in candidates.iter().enumerate() {
                let extents = orphan.record.extents_in(*layout);
                let first = extents.first();
                if first.is_some_and(|first| signatures.is_possible_at(first.start)) {
                    places.push((extents, index, candidate));
                }
                if places.len() >= MAX_CANDIDATES {
                    break 'all;
                }
            }
        }
        // A hard disk reads them sooner in its own order.
        places.sort_unstable();
        let mut matches = vec![Vec::new(); self.records.len()];
        for (extents, index, candidate) in places {
            if let Some(image) = recovery.probe.probe(recovery.view, &extents) {
                let is_exact = image.whole_len == Some(self.records[index].record.size());
                matches[index].push(LayoutMatch {
                    candidate,
                    is_exact,
                });
            }
        }
        matches
    }

    /// Which of the `candidates` is the layout of the volume that each piece of a table
    /// was in, as far as the images say. `matches` is what [`OrphanRecords::probe_images`]
    /// found.
    fn match_tables(
        &self,
        candidates: &[CandidateLayout<'_>],
        matches: &[Vec<LayoutMatch>],
    ) -> HashMap<u64, usize> {
        let mut pieces: HashMap<u64, TablePiece> = HashMap::new();
        for (OrphanRecord { record, region }, matches) in self.records.iter().zip(matches) {
            // What a record holds itself is there by every layout.
            if !record.is_in_clusters() {
                continue;
            }
            let piece = pieces
                .entry(record.table_start())
                .or_insert_with(|| TablePiece {
                    region: self.regions[*region].range,
                    image_count: 0,
                    support: vec![LayoutSupport::default(); candidates.len()],
                });
            let is_image = usize::from(record.format().is_some());
            piece.image_count += is_image;
            for found in matches {
                let support = &mut piece.support[found.candidate];
                support.found += is_image;
                support.exact += usize::from(found.is_exact);
            }
        }
        pieces
            .into_iter()
            .filter_map(|(start, piece)| Some((start, piece.best_of(candidates)?)))
            .collect()
    }

    /// The volumes that nothing else shows and that the records count from, the
    /// one that most of them do first. `images` says where those of each length
    /// are.
    ///
    /// Each file in one run with an image of its length says where its volume
    /// began, if that image is the file. Those of one volume say the same.
    fn infer_volumes(&self, images: &ImagesByLength) -> Vec<Volume> {
        let mut votes = Vec::new();
        for (witness, OrphanRecord { record, .. }) in self.records.iter().enumerate() {
            let size = record.size();
            for &location in images.get(&size).into_iter().flatten() {
                if let Some(layout) = record.layout_with_content_at(location)
                    && record.extents_in(layout) == [ByteRange::new(location, size)]
                {
                    votes.push(LayoutVote {
                        layout,
                        location,
                        witness,
                    });
                }
            }
            if votes.len() >= MAX_CANDIDATES {
                break;
            }
        }
        let elected = find_agreed_layouts(votes);
        elected.iter().map(|votes| self.volume_of(votes)).collect()
    }

    fn volume_of(&self, votes: &[LayoutVote]) -> Volume {
        let Layout {
            start,
            cluster_bytes,
        } = votes[0].layout;
        // It went as far as its files and their records at least.
        let ends = votes.iter().map(|vote| {
            let OrphanRecord { record, region } = &self.records[vote.witness];
            let file = ByteRange::new(vote.location, record.size());
            let records = self.regions[*region].range;
            file.end_saturating().max(records.end_saturating())
        });
        let len = ends.max().map_or(0, |end| end.get() - start.get());
        Volume::residual(FsKind::Ntfs, start, len, cluster_bytes)
    }
}

/// What the images say of the layout of the volume that a piece of a table was in.
struct TablePiece {
    /// One of the regions that it is in.
    region: ByteRange,
    image_count: usize,
    /// By each candidate.
    support: Vec<LayoutSupport>,
}

/// How many of the images are where a layout says, and how many files have an image of their length there.
#[derive(Clone, Default)]
struct LayoutSupport {
    found: usize,
    exact: usize,
}

impl TablePiece {
    fn best_of(&self, candidates: &[CandidateLayout<'_>]) -> Option<usize> {
        let support = || self.support.iter().enumerate();
        let most_exact = support().max_by_key(|(_, support)| support.exact);
        let most_found = support()
            .filter(|(index, _)| candidates[*index].covers(self.region))
            .max_by_key(|(_, support)| support.found);
        most_exact
            .filter(|(_, support)| support.exact > 0)
            .or_else(|| {
                most_found.filter(|(_, support)| {
                    support.found > 0 && support.found * 2 >= self.image_count
                })
            })
            .map(|(index, _)| index)
    }
}

/// What one witness says of its volume, if the thing at `at` is what it means.
#[derive(Clone, Copy, Debug)]
struct LayoutVote {
    layout: Layout,
    location: ByteOffset,
    /// Which of the witnesses it is.
    witness: usize,
}

/// What those of the `clues` that a volume of `kind` can have say of its layout.
fn votes_of_clues(clues: &[LayoutClue], kind: FsKind, images: &ImagesByLength) -> Vec<LayoutVote> {
    let mut votes = Vec::new();
    for (witness, clue) in clues.iter().enumerate() {
        if votes.len() >= MAX_CANDIDATES {
            break;
        }
        if clue.kind != kind {
            continue;
        }
        let locations = match clue.size {
            None => slice::from_ref(&clue.folder),
            Some(size) => images.get(&size).map_or(&[][..], Vec::as_slice),
        };
        votes.extend(locations.iter().flat_map(|&location| {
            let layouts = clue.candidate_layouts(location);
            layouts.map(move |layout| LayoutVote {
                layout,
                location,
                witness,
            })
        }));
    }
    votes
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
    let is_same_layout = |one: &LayoutVote, other: &LayoutVote| one.layout == other.layout;
    let is_same_cluster_size = |one: &LayoutVote, other: &LayoutVote| {
        one.layout.cluster_bytes == other.layout.cluster_bytes
    };
    let layout_count = votes.chunk_by(is_same_layout).count();
    let mut most: Option<&[LayoutVote]> = None;
    for votes in votes.chunk_by(is_same_cluster_size) {
        let by_layout: Vec<&[LayoutVote]> = votes.chunk_by(is_same_layout).collect();
        for (index, votes) in by_layout.iter().enumerate() {
            let is_more = most.is_none_or(|most| votes.len() > most.len());
            if is_more && !is_coincidence(&by_layout, index, layout_count) {
                most = Some(votes);
            }
        }
    }
    most.map(<[LayoutVote]>::to_vec)
}

/// Whether chance can have made the votes at `index` agree, on one of [`MEDIA_PER_FALSE_VOLUME`]
/// media. `by_layout` are the votes for each layout with clusters of one size, by
/// where the volume began, and there are `layout_count` with clusters of any.
///
/// What is taken for something else shows a beginning anywhere. One that has some
/// votes by chance has one more as often as there are such beginnings to a
/// cluster. They are not everywhere as close to each other: small images lie
/// together, and copies of one picture at equal distances. So what counts is how
/// close they are around this one.
fn is_coincidence(by_layout: &[&[LayoutVote]], index: usize, layout_count: usize) -> bool {
    let first = index.saturating_sub(MAX_NEIGHBOURS);
    let last = (index + MAX_NEIGHBOURS).min(by_layout.len() - 1);
    let neighbours = (last - first) as u128;
    let layout = |index: usize| by_layout[index][0].layout;
    let distance = layout(last).start.get() - layout(first).start.get();
    let clusters = u128::from(distance / layout(index).cluster_bytes).max(1);
    // Each vote more at least halves the number, or none would say anything.
    if neighbours * 2 > clusters {
        return true;
    }
    let mut by_chance = layout_count as u128 * MEDIA_PER_FALSE_VOLUME;
    for _ in 1..by_layout[index].len() {
        by_chance = by_chance * neighbours / clusters;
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
