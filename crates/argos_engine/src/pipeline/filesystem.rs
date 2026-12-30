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

use super::inventory::Inventory;
use super::orphans::Orphans;
use super::sweep::Swept;
use super::{Counter, Run, judge, read_exact_at};
use crate::carve::{self, ExtentReader, Scratch, Verdict, jpeg};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Finding, Format, Spans, Stage, Timestamps,
};
use crate::fs::apfs::Apfs;
use crate::fs::btrfs::Btrfs;
use crate::fs::ext4::Ext4;
use crate::fs::fat::Fat;
use crate::fs::ntfs::{FolderCatalog, Ntfs};
use crate::fs::{self, Files, FsKind, FsStructures, KnownFile, Origin, Volume, VolumeHeader};
use crate::manifest::Ceiling;
use crate::session::{ScanEvent, Unit};

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Recovers the files that are gone from every volume the sweep located, and
    /// those of the NTFS records that a format left behind and that were in one
    /// of these. Returns the records whose volume is not known. The pictures that
    /// all of these tell of are noted, whether or not they are found.
    pub(super) fn recover_filesystems<'s>(&mut self, swept: &'s Swept) -> Orphans<'s> {
        let sweep = &swept.residue;
        let starts = self.starts(swept);
        let (control, progress) = (self.control, self.progress);
        let view = &mut self.views[0];
        let mut volumes = confirm_volumes(view, sweep, self.medium_len, self.range);
        self.report.volumes = volumes.iter().map(|located| located.volume).collect();

        // Counted in volumes, the only number known before they are read.
        let counter = Counter::start(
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
        let images = Images::new(&starts, &goes_on);
        let mut claims = Claims::new(images, &mut self.inventory);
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
        let mut orphans = Orphans::read(view, sweep, &volumes, folders, &mut claims, census);

        self.in_use = claims.today;
        let (mut found, contradicted) = settle(claims.made);
        coverage.metadata_unconfirmed += claims.unconfirmed + contradicted;
        name_by_facts(&mut orphans.folders, &mut found);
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
    pub(super) fn note_mentioned(&mut self, files: impl IntoIterator<Item = KnownFile>) {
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
    pub(super) fn starts(&self, swept: &Swept) -> Starts {
        let has_all = self.config.stages.carving && !swept.ceilings.contains(&Ceiling::Detection);
        Starts {
            found: swept.candidates.iter().map(|image| image.offset).collect(),
            searched: has_all.then_some(self.range),
            damage: self.damage(),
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
fn name_by_facts(folders: &mut FolderCatalog<'_>, found: &mut [Finding]) {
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
pub(super) struct Located {
    /// The first of the anchors that lead to it. None does when it was put
    /// together from the rest of what it wrote.
    anchor: Option<ByteOffset>,
    pub(super) volume: Volume,
    reader: Reader,
    /// Bytes that the files of a residual volume have which it had in the end.
    /// Empty until it has been read.
    pub(super) in_use: Spans,
}

/// What reads a volume.
pub(super) enum Reader {
    Ntfs(Ntfs),
    Ext4(Ext4),
    Fat(Fat),
    Apfs(Apfs),
    Btrfs(Btrfs),
}

impl Reader {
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
    fn yields_to(&mut self, other: &Self) -> bool {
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

impl Located {
    pub(super) fn new(anchor: Option<ByteOffset>, reader: Reader, medium_len: u64) -> Self {
        let mut volume = reader.volume();
        let left = medium_len.saturating_sub(volume.range.start.get());
        volume.range.len = volume.range.len.min(left);
        Self {
            anchor,
            volume,
            reader,
            in_use: Spans::default(),
        }
    }

    /// Whether the first anchor of the volume is there, which a later format
    /// writes over.
    fn has_first_anchor(&self) -> bool {
        let Volume { kind, range, .. } = self.volume;
        self.anchor.is_some() && self.anchor == range.start.checked_add(kind.header_offset())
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
            Reader::Ntfs(fs) => {
                let deletions = fs.change_journal(view);
                *journaled += deletions.len() as u64;
                fs.recover_deleted(view, &deletions, folders)
            }
            Reader::Ext4(fs) => fs.recover_deleted(view, origin),
            Reader::Fat(fs) => fs.recover_deleted(view, &sweep.fat_folders, starts, whole, origin),
            Reader::Apfs(fs) => fs.recover_deleted(view, &sweep.apfs_objects),
            Reader::Btrfs(fs) => fs.recover_deleted(view, &sweep.btrfs_blocks),
        }
    }
}

/// The NTFS volumes among `volumes`, with what reads them.
pub(super) fn all_ntfs(volumes: &[Located]) -> impl Iterator<Item = (&Located, &Ntfs)> {
    volumes.iter().filter_map(|located| match &located.reader {
        Reader::Ntfs(fs) => Some((located, fs)),
        _ => None,
    })
}

/// What reads each btrfs volume among `volumes`.
fn all_btrfs(volumes: &[Located]) -> impl Iterator<Item = &Btrfs> {
    volumes.iter().filter_map(|located| match &located.reader {
        Reader::Btrfs(fs) => Some(fs),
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
fn confirm_volumes<V: Read + Seek>(
    view: &mut V,
    sweep: &FsStructures,
    medium_len: u64,
    range: ByteRange,
) -> Vec<Located> {
    let swept = Spans::from_iter([range]);
    let mut places = fs::partitions(view, medium_len);
    places.retain(|place| swept.overlaps(*place));
    let first = places.iter();
    let first = first.flat_map(|place| fs::primary_headers(view, place.start));
    let mut anchors: Vec<VolumeHeader> = first.collect();
    anchors.extend(&sweep.headers);
    anchors.sort_unstable();
    anchors.dedup();
    let mut volumes: Vec<Located> = anchors
        .into_iter()
        .filter_map(|anchor| {
            let reader = Reader::locate(view, anchor, sweep)?;
            Some(Located::new(Some(anchor.at), reader, medium_len))
        })
        .collect();
    volumes.sort_by_key(|located| (located.volume.range, located.anchor));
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
    let known: Vec<_> = all_ntfs(&volumes).map(|(_, fs)| fs).collect();
    let tables = Ntfs::from_tables(view, &sweep.ntfs_tables, &known).into_iter();
    let known: Vec<_> = all_btrfs(&volumes).collect();
    let starts: Vec<_> = places.iter().map(|place| place.start).collect();
    let pools = Btrfs::from_blocks(view, &sweep.btrfs_blocks, &known, &starts).into_iter();
    let without = container.map(Reader::Apfs).into_iter();
    let without = without.chain(tables.map(Reader::Ntfs));
    let without = without.chain(pools.map(Reader::Btrfs));
    volumes.extend(without.map(|reader| Located::new(None, reader, medium_len)));
    volumes.sort_by_key(|located| (located.volume.range, located.anchor));

    for place in places {
        let there = volumes.iter_mut().filter(|located| {
            located.volume.range.start == place.start && located.has_first_anchor()
        });
        if let Some(located) = there.min_by_key(|located| located.anchor) {
            located.volume.origin = Origin::Current;
        }
    }
    volumes.sort_by_key(|located| located.volume.origin == Origin::Residual);
    let mut known: Vec<Located> = Vec::with_capacity(volumes.len());
    for mut located in volumes {
        let reader = &mut located.reader;
        if !known.iter().any(|known| reader.yields_to(&known.reader)) {
            known.push(located);
        }
    }
    known
}

/// How files were lost that a volume had.
#[derive(Clone, Copy)]
pub(super) enum Fate<'a> {
    /// Somebody deleted them. The volume may have given their place to one of
    /// those that it had in the end, which have these bytes.
    Deleted(&'a Spans),
    /// Their volume was lost with them. They had their places until this time at
    /// least.
    Formatted(Option<SystemTime>),
    /// They are not lost: a file of today has their volume in it, as the image of
    /// a disk does. What is in there is found all the same.
    Kept(Option<SystemTime>),
}

/// The files that volumes have lost, as far as the bytes bear them out.
pub(super) struct Claims<'a> {
    pub(super) images: Images<'a>,
    /// What each of them is noted in.
    inventory: &'a mut Inventory,
    /// Bytes that files have today.
    pub(super) today: Spans,
    pub(super) made: Vec<Claim>,
    /// Files with the name of an image that none begins where they are said to.
    pub(super) unconfirmed: u64,
}

impl<'a> Claims<'a> {
    pub(super) fn new(images: Images<'a>, inventory: &'a mut Inventory) -> Self {
        Self {
            images,
            inventory,
            today: Spans::default(),
            made: Vec::new(),
            unconfirmed: 0,
        }
    }

    /// Adds the files that the volume `located` has lost. What one of today still
    /// has is noted, by its place and by its name, and added when it lies in
    /// pieces.
    pub(super) fn add_volume<V: Read + Seek>(
        &mut self,
        view: &mut V,
        located: &mut Located,
        sweep: &FsStructures,
        folders: &mut FolderCatalog<'_>,
        journaled: &mut u64,
    ) {
        let images = &mut self.images;
        let starts = &images.starts.found;
        let mut whole = |view: &mut V, extents: &[ByteRange]| images.at(view, extents)?.whole;
        let files = located.recover_deleted(view, sweep, starts, &mut whole, folders, journaled);
        match located.volume.origin {
            Origin::Current => self.today.unite(files.in_use),
            Origin::Residual => located.in_use = files.in_use,
        }
        // What was made last on a volume says how long it was in use, and for
        // that long it had the files it still had in the end.
        let known = files.existing.iter().chain(&files.deleted);
        let last = known.filter_map(|file| file.timestamps.created).max();
        let cluster = located.volume.allocation_bytes;
        let fate = match located.anchor {
            Some(anchor) if self.today.contains(anchor.get()) => Fate::Kept(last),
            _ => Fate::Formatted(last),
        };
        self.add(view, files.deleted, cluster, Fate::Deleted(&located.in_use));
        if located.volume.origin == Origin::Residual {
            self.add(view, files.existing, cluster, fate);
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
        if !self.images.are_known_at(first.start) {
            return;
        }
        let image = self.images.at(view, &file.extents);
        if let Some(image) = image.filter(|image| image.len.is_some()) {
            let last = None;
            self.made.push(Claim { file, image, last });
        }
    }

    /// Ends each claim, unless it is exact, before the first byte that is in
    /// `others`.
    pub(super) fn end_before(&mut self, others: &Spans) {
        for claim in &mut self.made {
            claim.end_before(others);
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
    pub(super) fn add<V: Read + Seek>(
        &mut self,
        view: &mut V,
        mut files: Vec<KnownFile>,
        cluster: u64,
        fate: Fate<'_>,
    ) {
        let (in_use, last) = match fate {
            Fate::Deleted(in_use) => (Some(in_use), None),
            Fate::Formatted(last) | Fate::Kept(last) => (None, last),
        };
        // A hard disk reads them sooner in its own order.
        files.sort_by_key(|file| file.extents.first().copied());
        for file in files {
            let image = self.images.of(view, &file);
            // Nobody looks for any more of them once the run was cancelled.
            if image.is_none() && !self.images.goes_on() {
                continue;
            }
            if !matches!(fate, Fate::Kept(_)) {
                self.inventory.note(&file);
            }
            let Some(image) = image else {
                self.unconfirmed += u64::from(is_named_image(&file));
                continue;
            };
            let mut claim = Claim { file, image, last };
            for others in in_use.into_iter().chain([&self.today]) {
                claim.end_before(others);
            }
            if let Some(next) = self.images.next_file(&claim, cluster) {
                claim.end_before(&Spans::from_iter([ByteRange::new(next, 1)]));
            }
            self.made.push(claim);
        }
    }
}

/// Whether the file has the name of an image that this tool recovers.
fn is_named_image(file: &KnownFile) -> bool {
    let name = file.name.as_deref();
    name.is_some_and(|name| Format::of_name(name).is_some())
}

/// A file that is gone and whose bytes begin with an image.
pub(super) struct Claim {
    file: KnownFile,
    image: Image,
    /// How long it had its place at least, when nobody deleted it.
    last: Option<SystemTime>,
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
            self.file.extents = others.uncovered_prefix(&self.file.extents);
        }
    }

    /// The greater it is, the later the file had its place. A place goes to the
    /// next file when the one before is deleted or its volume is lost, so what
    /// counts is when that was. When the file was made only stands in for it:
    /// one that was moved here from another disk keeps the time it was made
    /// there.
    fn age(&self) -> (Option<SystemTime>, Timestamps, u64) {
        let times = self.file.timestamps;
        (times.deleted.or(self.last), times, self.file.size)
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
pub(super) fn settle(mut claims: Vec<Claim>) -> (Vec<Finding>, u64) {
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
pub(super) struct Starts {
    /// Those that the sweep found, ascending.
    found: Vec<ByteOffset>,
    /// Where it looked and kept all it found, but for the damage.
    searched: Option<ByteRange>,
    damage: Spans,
}

impl Starts {
    /// Whether the sweep found an image at `at`.
    fn has(&self, at: ByteOffset) -> bool {
        self.found.binary_search(&at).is_ok()
    }

    /// Whether an image can begin at `at`. The sweep found one there, or could
    /// not tell.
    fn can_be_at(&self, at: ByteOffset) -> bool {
        let signature = ByteRange::new(at, carve::MAX_SIGNATURE_BYTES as u64);
        let was_searched = self
            .searched
            .is_some_and(|range| range.contains(signature) && !self.damage.overlaps(signature));
        !was_searched || self.has(at)
    }
}

/// What the extents of files hold.
///
/// It keeps the answers, so that a file its reader asked about is not decoded
/// again to be confirmed.
pub(super) struct Images<'a> {
    starts: &'a Starts,
    /// Waits while the run is paused, and says whether it goes on.
    goes_on: &'a dyn Fn() -> bool,
    known: HashMap<Vec<ByteRange>, Option<Image>>,
    scratch: Scratch,
}

/// The image that some extents begin with.
#[derive(Clone)]
pub(super) struct Image {
    format: Format,
    /// Its length, when all of it is there.
    len: Option<u64>,
    /// Where it ends or breaks off.
    end: u64,
    /// Where the images begin that it says a camera appended to it.
    listed: Vec<u64>,
    /// Where the last of these ends, or it does itself when that is not all
    /// there. `None` when it is not either.
    pub(super) whole: Option<u64>,
}

impl<'a> Images<'a> {
    pub(super) fn new(starts: &'a Starts, goes_on: &'a dyn Fn() -> bool) -> Self {
        Self {
            starts,
            goes_on,
            known: HashMap::new(),
            scratch: Scratch::new(),
        }
    }

    /// Waits while the run is paused, and says whether it goes on.
    pub(super) fn goes_on(&self) -> bool {
        (self.goes_on)()
    }

    /// Takes in images that were `carved` whole, so that none is read again.
    pub(super) fn know(&mut self, carved: Vec<&Finding>) {
        for finding in carved {
            let len = finding.length();
            let image = Image {
                format: finding.format,
                len: Some(len),
                end: len,
                listed: Vec::new(),
                whole: Some(len),
            };
            self.known.insert(finding.extents.to_vec(), Some(image));
        }
    }

    /// Whether the sweep found an image at `at`.
    pub(super) fn are_known_at(&self, at: ByteOffset) -> bool {
        self.starts.has(at)
    }

    /// Whether an image can begin at `at`.
    pub(super) fn can_be_at(&self, at: ByteOffset) -> bool {
        self.starts.can_be_at(at)
    }

    /// The image that `file` begins with, if it does with one.
    ///
    /// Where the sweep could not tell, only the name of a file can say that it
    /// is worth to go there. A system has hundreds of thousands of others.
    fn of<V: Read + Seek>(&mut self, view: &mut V, file: &KnownFile) -> Option<Image> {
        let first = file.extents.first()?.start;
        let is_worth_it = file.name.is_none() || is_named_image(file) || self.starts.has(first);
        if is_worth_it {
            self.at(view, &file.extents)
        } else {
            None
        }
    }

    /// Where in the extents of `claim` a file begins that left no metadata.
    ///
    /// An image that begins on a `cluster`, behind the one of the claim, is the
    /// first of another file. Cameras append images to their files as well, but
    /// list them in the first.
    fn next_file(&self, claim: &Claim, cluster: u64) -> Option<ByteOffset> {
        let starts = &self.starts.found;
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
    pub(super) fn at<V: Read + Seek>(
        &mut self,
        view: &mut V,
        extents: &[ByteRange],
    ) -> Option<Image> {
        // Most files are no picture, and there can be hundreds of thousands of
        // them. A hard disk needs about ten milliseconds to go to each.
        if !self.starts.can_be_at(extents.first()?.start) {
            return None;
        }
        if let Some(image) = self.known.get(extents) {
            return image.clone();
        }
        if !self.goes_on() {
            return None;
        }
        let image = self.look(view, extents);
        self.known.insert(extents.to_vec(), image.clone());
        image
    }

    fn look<V: Read + Seek>(&mut self, view: &mut V, extents: &[ByteRange]) -> Option<Image> {
        let start = extents.first()?.start;
        let mut prefix = [0_u8; carve::MAX_SIGNATURE_BYTES];
        read_exact_at(view, start.get(), &mut prefix).ok()?;
        let format = carve::identify(&prefix)?;

        let scratch = &mut self.scratch;
        let mut bytes = ExtentReader::new(view, extents);
        let (start, limit) = (ByteOffset::new(0), bytes.len());
        let sound = self.starts.damage.uncovered_prefix(extents);
        let sound = sound.iter().map(|extent| extent.len).sum();
        let (verdict, _) = judge(format, &mut bytes, start, limit, sound, scratch);
        let (len, end) = match verdict {
            Verdict::Whole(length) => (Some(length), length),
            Verdict::Broken(broken) => (None, broken.decoded_end.get()),
            Verdict::NotAnImage => (None, 0),
        };
        let mut image = Image {
            format,
            len,
            end,
            listed: Vec::new(),
            whole: len,
        };
        if format == Format::Jpeg && end < limit {
            image.listed =
                jpeg::appended_images(&mut bytes, start, limit, scratch).unwrap_or_default();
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
