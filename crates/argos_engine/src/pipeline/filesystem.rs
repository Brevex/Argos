use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::time::SystemTime;
use std::{mem, slice};

use super::output::Inventory;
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
use crate::store::{Ceiling, Coverage};

const MAX_ORPHANS: usize = 1 << 20;
const MAX_CANDIDATES: usize = 1 << 22;
const MAX_IMAGES_OF_LENGTH: usize = 8;
const MAX_LAYOUTS: usize = 64;
const MEDIA_PER_FALSE_VOLUME: u128 = 1000;
const MAX_NEIGHBOURS: usize = 16;

type ImagesByLength = HashMap<u64, Vec<ByteOffset>>;

impl<V: Read + Seek + Send> Scan<'_, V> {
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
        if stage.goes_on() {
            self.note_lost_files(folders.files_without_record());
        }
        stage.finish(found.len() as u64);
        self.findings.extend(found);
        (orphans, folders)
    }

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
        if self.monitor.must_stop() {
            return;
        }
        let records = orphans
            .records
            .into_iter()
            .map(|orphan| orphan.record.into_file(None, &mut folders));
        self.note_lost_files(records);
        let known: Spans = self.report.volumes.iter().filter_map(fat_range).collect();
        let is_known = |file: &KnownFile| file.source_object.is_some_and(|at| known.contains(at));
        self.note_lost_files(listed.into_iter().filter(|file| !is_known(file)));
    }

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
        let layouts: Vec<CandidateLayout<'_>> = volumes
            .ntfs
            .iter()
            .map(|volume| CandidateLayout {
                layout: volume.layout(),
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

    fn signature_index(&self, swept: &SweepResult) -> SignatureIndex {
        let has_all = self.config.stages.carving && !swept.ceilings.contains(&Ceiling::Detection);
        SignatureIndex {
            offsets: swept.candidates.iter().map(|image| image.offset).collect(),
            searched: has_all.then_some(self.range),
            unreadable: self.unreadable(),
        }
    }

    fn note_lost_files(&mut self, files: impl IntoIterator<Item = KnownFile>) {
        for file in files {
            let is_in_use = |at| self.in_use.contains(at);
            if !file.source_object.is_some_and(is_in_use) {
                self.inventory.note(&file);
            }
        }
    }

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

    fn read_fat_folders(&mut self, structures: &FsStructures) -> (Vec<LayoutClue>, Vec<KnownFile>) {
        let view = &mut self.medium.views[0];
        let (mut clues, mut listed) = (Vec::new(), Vec::new());
        for &region in &structures.fat_folders {
            let is_full = clues.len().max(listed.len()) >= MAX_ORPHANS;
            if is_full || self.monitor.must_stop() {
                break;
            }
            for free in self.in_use.gaps_in(region) {
                clues.extend(fat::layout_clues(view, free.into(), &mut listed));
            }
        }
        (clues, listed)
    }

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
                let end = votes
                    .iter()
                    .map(|vote| {
                        let len = clues[vote.witness].size.unwrap_or(SECTOR);
                        ByteRange::new(vote.location, len).end_saturating()
                    })
                    .max()
                    .unwrap_or(layout.start);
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

fn fat_range(volume: &Volume) -> Option<ByteRange> {
    let is_fat = matches!(
        volume.kind,
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat
    );
    is_fat.then_some(volume.range)
}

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

struct LocatedVolume {
    header: Option<ByteOffset>,
    volume: Volume,
    reader: VolumeReader,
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

    fn has_primary_header(&self) -> bool {
        let Volume { kind, range, .. } = self.volume;
        self.header.is_some() && self.header == range.start.checked_add(kind.header_offset())
    }

    fn is_same_volume(&self, other: &Self) -> bool {
        matches!(
            (&self.reader, &other.reader),
            (VolumeReader::Ext4(fs), VolumeReader::Ext4(other)) if fs.is_same_volume(other)
        )
    }
}

enum VolumeReader {
    Ntfs(Ntfs),
    Ext4(Ext4),
    Fat(Fat),
    Apfs(Apfs),
    Btrfs(Btrfs),
}

impl VolumeReader {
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
        seen.insert(Volume {
            formatted: None,
            ..located.volume
        })
    });
    volumes
}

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
    apfs.map(VolumeReader::Apfs)
        .into_iter()
        .chain(ntfs.into_iter().map(VolumeReader::Ntfs))
        .chain(btrfs.into_iter().map(VolumeReader::Btrfs))
        .collect()
}

fn mark_current(volumes: &mut [LocatedVolume], partitions: &[ByteRange]) {
    for partition in partitions {
        let at_start = volumes
            .iter_mut()
            .filter(|located| {
                located.volume.range.start == partition.start && located.has_primary_header()
            })
            .min_by_key(|located| located.header);
        if let Some(located) = at_start {
            located.volume.origin = Origin::Current;
        }
    }
}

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

fn ntfs_readers(volumes: &[LocatedVolume]) -> impl Iterator<Item = &Ntfs> {
    volumes.iter().filter_map(|located| match &located.reader {
        VolumeReader::Ntfs(fs) => Some(fs),
        _ => None,
    })
}

struct FileRecovery<'a, 's, V> {
    view: &'a mut V,
    structures: &'s FsStructures,
    folders: &'a mut FolderCatalog<'s>,
    probe: ImageProbe<'a>,
    inventory: &'a mut Inventory,
    in_use: &'a mut Spans,
    coverage: &'a mut Coverage,
    claims: Vec<Claim>,
}

#[derive(Clone, Copy)]
enum LossReason<'a> {
    Deleted { in_use: &'a Spans },
    Formatted { last_used: Option<SystemTime> },
    NotLost { last_used: Option<SystemTime> },
}

impl<V: Read + Seek> FileRecovery<'_, '_, V> {
    fn add_volume(&mut self, located: &mut LocatedVolume) {
        let files = self.read_files(located);
        let is_current = located.volume.origin == Origin::Current;
        if is_current {
            self.in_use.unite(files.in_use);
        } else {
            located.in_use = files.in_use;
        }
        let last_used = files
            .existing
            .iter()
            .chain(&files.deleted)
            .filter_map(|file| file.timestamps.created)
            .max();
        let cluster = located.volume.allocation_bytes;
        let in_use = &located.in_use;
        self.add_files(files.deleted, cluster, LossReason::Deleted { in_use });
        if is_current {
            for file in files.existing {
                self.inventory.note_current(&file);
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

    fn read_files(&mut self, located: &mut LocatedVolume) -> Files {
        let view = &mut *self.view;
        let structures = self.structures;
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

    fn add_files(&mut self, mut files: Vec<KnownFile>, cluster: u64, reason: LossReason<'_>) {
        let (in_use, volume_last_used) = match reason {
            LossReason::Deleted { in_use } => (Some(in_use), None),
            LossReason::Formatted { last_used } | LossReason::NotLost { last_used } => {
                (None, last_used)
            }
        };
        files.sort_by_key(|file| file.extents.first().copied());
        for file in files {
            let image = self.probe.probe_file(self.view, &file);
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

    fn finish(self) -> Vec<Finding> {
        let claim_count = self.claims.len();
        let found = resolve_overlaps(self.claims);
        self.coverage.metadata_unconfirmed += (claim_count - found.len()) as u64;
        found
    }
}

fn has_image_name(file: &KnownFile) -> bool {
    let name = file.name.as_deref();
    name.is_some_and(|name| Format::of_name(name).is_some())
}

struct Claim {
    file: KnownFile,
    image: ProbedImage,
    volume_last_used: Option<SystemTime>,
}

impl Claim {
    fn has_exact_length(&self) -> bool {
        self.image.whole_len == Some(self.file.size)
    }

    fn truncate_before(&mut self, others: &Spans) {
        if !self.has_exact_length() {
            self.file.extents = others.uncovered_prefix(&self.file.extents);
        }
    }

    fn recency(&self) -> (Option<SystemTime>, Timestamps, u64) {
        let times = self.file.timestamps;
        let had_until = times.deleted.or(self.volume_last_used);
        (had_until, times, self.file.size)
    }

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

struct SignatureIndex {
    offsets: Vec<ByteOffset>,
    searched: Option<ByteRange>,
    unreadable: Spans,
}

impl SignatureIndex {
    fn contains(&self, at: ByteOffset) -> bool {
        self.offsets.binary_search(&at).is_ok()
    }

    fn is_possible_at(&self, at: ByteOffset) -> bool {
        let signature = ByteRange::new(at, carve::MAX_SIGNATURE_BYTES as u64);
        let was_searched = self
            .searched
            .is_some_and(|range| range.contains(signature) && !self.unreadable.overlaps(signature));
        !was_searched || self.contains(at)
    }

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

    fn remember(&mut self, carved: &Finding) {
        let image = ProbedImage::new(carved.format, Verdict::Whole(carved.length()));
        self.cache.insert(carved.extents.to_vec(), Some(image));
    }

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

    fn probe<V: Read + Seek>(
        &mut self,
        view: &mut V,
        extents: &[ByteRange],
    ) -> Option<ProbedImage> {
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

#[derive(Clone)]
struct ProbedImage {
    format: Format,
    len: Option<u64>,
    end: u64,
    appended: Vec<u64>,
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

struct InferredVolumes {
    ntfs: Vec<Volume>,
    fat: Vec<LocatedVolume>,
}

impl InferredVolumes {
    fn count(&self) -> usize {
        self.ntfs.len() + self.fat.len()
    }
}

#[derive(Default)]
pub(super) struct OrphanRecords {
    records: Vec<OrphanRecord>,
    regions: Vec<RecordRegion>,
}

struct OrphanRecord {
    record: FileRecord,
    region: usize,
}

struct RecordRegion {
    range: ByteRange,
    has_orphans: bool,
    is_known: bool,
}

struct CandidateLayout<'a> {
    layout: Layout,
    ranges: Vec<ByteRange>,
    in_use: &'a Spans,
}

impl<'a> CandidateLayout<'a> {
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

    fn covers(&self, region: ByteRange) -> bool {
        self.ranges.iter().any(|range| range.contains(region))
    }
}

#[derive(Clone, Copy)]
struct LayoutMatch {
    candidate: usize,
    is_exact: bool,
}

impl OrphanRecords {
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
            record.has_media_name()
                || candidates
                    .iter()
                    .any(|layout| begins_with_image(record, layout))
        };

        let mut orphans = Self::default();
        for (region, &range) in recovery.structures.ntfs_records.iter().enumerate() {
            let (mut has_orphans, mut is_known) = (false, false);
            for outside in tables.gaps_in(range) {
                if !stage.goes_on() {
                    break;
                }
                let census = &mut recovery.coverage.residue_census;
                let view = &mut *recovery.view;
                let folders = &mut *recovery.folders;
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

    fn match_tables(
        &self,
        candidates: &[CandidateLayout<'_>],
        matches: &[Vec<LayoutMatch>],
    ) -> HashMap<u64, usize> {
        let mut pieces: HashMap<u64, TablePiece> = HashMap::new();
        for (OrphanRecord { record, region }, matches) in self.records.iter().zip(matches) {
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
        let len = votes
            .iter()
            .map(|vote| {
                let OrphanRecord { record, region } = &self.records[vote.witness];
                let file = ByteRange::new(vote.location, record.size());
                let records = self.regions[*region].range;
                file.end_saturating().max(records.end_saturating())
            })
            .max()
            .map_or(0, |end| end.get() - start.get());
        Volume::residual(FsKind::Ntfs, start, len, cluster_bytes)
    }
}

struct TablePiece {
    region: ByteRange,
    image_count: usize,
    support: Vec<LayoutSupport>,
}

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

#[derive(Clone, Copy, Debug)]
struct LayoutVote {
    layout: Layout,
    location: ByteOffset,
    witness: usize,
}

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

fn find_agreed_layouts(mut votes: Vec<LayoutVote>) -> Vec<Vec<LayoutVote>> {
    votes.sort_unstable_by_key(|vote| {
        let Layout {
            start,
            cluster_bytes,
        } = vote.layout;
        (cluster_bytes, start, vote.location, vote.witness)
    });
    votes.dedup_by_key(|vote| (vote.layout, vote.location));
    let mut elected = Vec::new();
    while elected.len() < MAX_LAYOUTS
        && let Some(most) = most_agreed_layout(&votes)
    {
        let witnesses: HashSet<usize> = most.iter().map(|vote| vote.witness).collect();
        votes.retain(|vote| !witnesses.contains(&vote.witness));
        elected.push(most);
    }
    elected
}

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

fn is_coincidence(by_layout: &[&[LayoutVote]], index: usize, layout_count: usize) -> bool {
    let first = index.saturating_sub(MAX_NEIGHBOURS);
    let last = (index + MAX_NEIGHBOURS).min(by_layout.len() - 1);
    let neighbours = (last - first) as u128;
    let layout = |index: usize| by_layout[index][0].layout;
    let distance = layout(last).start.get() - layout(first).start.get();
    let clusters = u128::from(distance / layout(index).cluster_bytes).max(1);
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

    fn vote(start: usize, witness: usize) -> LayoutVote {
        LayoutVote {
            layout: Layout {
                start: ByteOffset::new(start as u64 * CLUSTER),
                cluster_bytes: CLUSTER,
            },
            location: ByteOffset::new(witness as u64 * CLUSTER),
            witness,
        }
    }

    fn random_votes(noise: &mut Noise, count: usize) -> Vec<LayoutVote> {
        (0..count)
            .map(|witness| {
                let end = if witness % 10 == 0 {
                    1 << 28
                } else {
                    2_500_000
                };
                vote(noise.below(end), witness)
            })
            .collect()
    }

    fn starts_and_votes(agreed: &[Vec<LayoutVote>]) -> Vec<(u64, usize)> {
        agreed
            .iter()
            .map(|votes| (votes[0].layout.start.get() / CLUSTER, votes.len()))
            .collect()
    }

    #[test]
    fn random_votes_agree_on_nothing_however_close_they_are() {
        let mut noise = Noise::new(0x51ED_2A11);
        for count in [2, 30, 1000, 20_000, 300_000] {
            for _ in 0..10 {
                let agreed = find_agreed_layouts(random_votes(&mut noise, count));
                assert_eq!(starts_and_votes(&agreed), [], "{count} votes");
            }
        }
    }

    #[test]
    fn volumes_are_told_from_random_votes_and_from_each_other() {
        let mut votes = random_votes(&mut Noise::new(7), 20_000);
        for (start, files) in [(8, 40), (256, 25)] {
            votes.extend((0..files).map(|file| vote(start, 100_000 * start + file)));
        }

        let agreed = find_agreed_layouts(votes);

        assert_eq!(starts_and_votes(&agreed), [(8, 40), (256, 25)]);
    }

    #[test]
    fn as_many_have_to_agree_as_there_are_that_do_not() {
        let needed = |others: usize, sizes: u32| {
            let is_agreed_on = |files: &usize| {
                let votes = (0..others)
                    .flat_map(|other| (0..sizes).map(move |size| (other, size)))
                    .map(|(other, size)| {
                        let mut vote = vote(1000 + 37 * other, other);
                        vote.layout.cluster_bytes <<= size;
                        vote
                    })
                    .chain((0..*files).map(|file| vote(8, others + file)))
                    .collect();
                !find_agreed_layouts(votes).is_empty()
            };
            (1..100).find(is_agreed_on)
        };

        assert_eq!(needed(0, 1), Some(2));
        assert_eq!(needed(100, 1), Some(4));
        assert_eq!(needed(100, 17), Some(5));
        assert_eq!(needed(100_000, 1), Some(6));
    }
}
