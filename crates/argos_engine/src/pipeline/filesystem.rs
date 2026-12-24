//! Recovering the files that volumes know of and no longer have.
//!
//! File system metadata is the strongest evidence there is: it names the file,
//! dates it and says which extents held it. So this runs before anything that
//! has to derive those facts from the bytes.
//!
//! The volumes of today are read first. What they have in use is what a file of
//! an earlier one cannot have any more.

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
use crate::fs::ntfs::{self, Census, LostFile, Ntfs, Orphan};
use crate::fs::volumes::{self, Anchor, Sweep};
use crate::fs::{DeletedFile, Files, FsKind, Origin, Volume};
use crate::manifest::Coverage;
use crate::session::{ScanEvent, Unit};

/// Most orphaned records that are held, most layouts of a volume each is tried
/// in, and most places that are looked at for all of them (`A-BOUNDED-ALLOC`). A
/// disk that was in use for years has had few volumes, and less than a million
/// pictures.
const MAX_ORPHANS: usize = 1 << 20;
const MAX_LAYOUTS: usize = 64;
const MAX_PLACES: usize = 1 << 22;

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Recovers the files that are gone from every volume the sweep located, and
    /// those of the NTFS records that a format left without a volume.
    pub(super) fn recover_filesystems(&mut self, swept: &Swept) {
        let found = self.recover_gone(swept);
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

    fn recover_gone(&mut self, swept: &Swept) -> Vec<Finding> {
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
        let mut claims = Claims::new(Images::new(&starts, &goes_on));
        let coverage = &mut self.report.coverage;
        for located in &mut volumes {
            if !goes_on() {
                break;
            }
            let images = &mut claims.images;
            let mut whole = |view: &mut V, extents: &[ByteRange]| images.at(view, extents)?.whole;
            let journaled = &mut coverage.journal_deletions;
            let files = located.recover_deleted(view, sweep, &starts.found, &mut whole, journaled);
            match located.volume.origin {
                Origin::Current => claims.today.unite(files.in_use),
                Origin::Residual => located.in_use = files.in_use,
            }
            // What was made last on a volume says how long it was in use, and
            // for that long it had the files it still had in the end.
            let known = files.lost.iter().chain(&files.deleted);
            let last = known.filter_map(|file| file.timestamps.created).max();
            let cluster = located.volume.allocation_bytes;
            claims.add(view, files.deleted, cluster, Some(&located.in_use), None);
            claims.add(view, files.lost, cluster, None, last);
            counter.step();
        }
        let census = &mut coverage.residue_census;
        let orphans = Orphans::read(view, sweep, &volumes, &claims.images, census);
        let lost = orphans.place(view, &mut claims, coverage);
        self.report.lost_files.extend(lost);

        coverage.metadata_unconfirmed += claims.unconfirmed;
        self.in_use = claims.today;
        let (mut found, contradicted) = settle(claims.made);
        coverage.metadata_unconfirmed += contradicted;
        self.name_from_index_slack(sweep, &volumes, &mut found);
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
            let volume = ntfs_over(volumes, region).map(|(_, volume)| volume);
            for entry in ntfs::indx_names(&buf) {
                let times = entry.timestamps;
                let numbered = volume.zip(entry.record);
                let record = numbered.and_then(|(volume, number)| volume.record_offset(number));
                let own = record.and_then(|_| by_record.get(&(record, times.created)));
                let mut alike = || {
                    let facts = (times.created, times.modified, Some(entry.size));
                    let index = by_facts.get(&facts).copied().flatten()?;
                    // The number may lead to another file made at that moment.
                    let created = numbered.and_then(|(volume, number)| volume.created(number));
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
    /// The first of the anchors that lead to it. None does when it was put
    /// together from the rest of what it wrote.
    anchor: Option<ByteOffset>,
    volume: Volume,
    reader: Reader,
    /// Bytes that the files of a residual volume have which it had in the end.
    /// Empty until it has been read.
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

    /// Whether `other`, which is read before, is the same volume with the size
    /// that it has now. Its files are not lost. Of NTFS only the table tells,
    /// which is then left to `other`.
    fn yields_to(&mut self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ntfs(fs), Self::Ntfs(other)) => {
                fs.yield_to(other);
                false
            }
            (Self::Ext4(fs), Self::Ext4(other)) => fs.is_same(other),
            _ => false,
        }
    }
}

impl Located {
    fn new(anchor: Option<ByteOffset>, reader: Reader, medium_len: u64) -> Self {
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

    /// Where the volume begins and the bytes of its clusters, which say where
    /// each of these is.
    fn layout(&self) -> (ByteOffset, u64) {
        (self.volume.range.start, self.volume.allocation_bytes)
    }

    /// Whether the first anchor of the volume is there, which a later format
    /// writes over.
    fn has_first_anchor(&self) -> bool {
        let Volume { kind, range, .. } = self.volume;
        self.anchor.is_some() && self.anchor == range.start.checked_add(kind.anchor_offset())
    }

    /// What the metadata of the volume still says about its files.
    ///
    /// FAT does not say where a file went on, so its reader needs to know where
    /// images begin and which extents are `whole`, and leaves out what others
    /// have itself. Of folders that nothing leads to any more, it learns from
    /// the `sweep`, as the one of APFS does of former blocks. NTFS keeps a
    /// journal, whose deletions are added to `journaled`.
    fn recover_deleted<V: Read + Seek>(
        &mut self,
        view: &mut V,
        sweep: &Sweep,
        starts: &[ByteOffset],
        whole: &mut dyn FnMut(&mut V, &[ByteRange]) -> Option<u64>,
        journaled: &mut u64,
    ) -> Files {
        let origin = self.volume.origin;
        match &mut self.reader {
            Reader::Ntfs(fs) => {
                let deletions = fs.change_journal(view);
                *journaled += deletions.len() as u64;
                fs.recover_deleted(view, &deletions, origin)
            }
            Reader::Ext4(fs) => fs.recover_deleted(view, origin),
            Reader::Fat(fs) => fs.recover_deleted(view, &sweep.fat_folders, starts, whole, origin),
            Reader::Apfs(fs) => fs.recover_deleted(view, &sweep.apfs_objects, origin),
            Reader::Btrfs(fs) => fs.recover_deleted(view, origin),
        }
    }
}

/// The NTFS volumes among `volumes`, with what reads them.
fn all_ntfs(volumes: &[Located]) -> impl Iterator<Item = (&Located, &Ntfs)> {
    volumes.iter().filter_map(|located| match &located.reader {
        Reader::Ntfs(fs) => Some((located, fs)),
        _ => None,
    })
}

/// The first NTFS volume that `region` lies in, if any.
fn ntfs_over(volumes: &[Located], region: ByteRange) -> Option<(&Located, &Ntfs)> {
    all_ntfs(volumes).find(|(located, _)| located.volume.range.contains(region))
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
    sweep: &Sweep,
    medium_len: u64,
    range: ByteRange,
) -> Vec<Located> {
    let swept = Spans::from_iter([range]);
    let mut places = volumes::partitions(view, medium_len);
    places.retain(|place| swept.overlaps(*place));
    let first = places.iter();
    let first = first.flat_map(|place| volumes::first_anchors(view, place.start));
    let mut anchors: Vec<Anchor> = first.collect();
    anchors.extend(&sweep.anchors);
    anchors.sort_unstable();
    anchors.dedup();
    let mut volumes: Vec<Located> = anchors
        .into_iter()
        .filter_map(|anchor| {
            let reader = Reader::locate(view, anchor)?;
            Some(Located::new(Some(anchor.at), reader, medium_len))
        })
        .collect();
    volumes.sort_by_key(|located| (located.volume.range, located.anchor));
    let mut seen = HashSet::new();
    volumes.retain(|located| seen.insert(located.volume));

    let containers = volumes.iter().map(|located| located.volume);
    let containers = containers.filter(|volume| volume.kind == FsKind::Apfs);
    let containers: Spans = containers.map(|container| container.range).collect();
    let container = Apfs::from_objects(view, &sweep.apfs_objects, &containers);
    let known: Vec<_> = all_ntfs(&volumes).map(|(_, fs)| fs).collect();
    let tables = Ntfs::from_tables(view, &sweep.ntfs_tables, &known).into_iter();
    let without = container.map(Reader::Apfs).into_iter();
    let without = without.chain(tables.map(Reader::Ntfs));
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

/// The files that volumes have lost, as far as the bytes bear them out.
struct Claims<'a> {
    images: Images<'a>,
    /// Bytes that files have today.
    today: Spans,
    made: Vec<Claim>,
    /// Files with the name of an image that none begins where they are said to.
    unconfirmed: u64,
}

impl<'a> Claims<'a> {
    fn new(images: Images<'a>) -> Self {
        Self {
            images,
            today: Spans::default(),
            made: Vec::new(),
            unconfirmed: 0,
        }
    }

    /// Adds each of `files` that begins with an image, up to what others have
    /// today or seem to have. `cluster` is the least that a file was given.
    ///
    /// The volume may have given the place of a deleted file to one of those it
    /// had in the end, which have `in_use`. These had theirs until `last`.
    ///
    /// Metadata that survives a format can point anywhere. So the signature must
    /// be there, and the assembled extents must pass the format's state machine,
    /// as a carved candidate must: the strongest tier cannot be the least
    /// checked one (`A-CONFIDENCE-HONEST`).
    fn add<V: Read + Seek>(
        &mut self,
        view: &mut V,
        mut files: Vec<DeletedFile>,
        cluster: u64,
        in_use: Option<&Spans>,
        last: Option<SystemTime>,
    ) {
        // A hard disk reads them sooner in its own order.
        files.sort_by_key(|file| file.extents.first().copied());
        for file in files {
            let Some(image) = self.images.of(view, &file) else {
                // Nobody looked for it when the run was cancelled before.
                let is_missing = is_named_image(&file) && (self.images.goes_on)();
                self.unconfirmed += u64::from(is_missing);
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
fn is_named_image(file: &DeletedFile) -> bool {
    let name = file.name.as_deref();
    name.is_some_and(|name| Format::of_name(name).is_some())
}

/// The file records that lie outside of every table.
///
/// Such a record counts clusters from the start of its volume, and does not say
/// which that was. The images do. By the layout of a volume that it was not in,
/// a file begins with an image once in some thousands, and never with one of its
/// own length. So a file with an image of its length settles it for the whole
/// piece of a table that its record is in.
///
/// A piece without one is taken to be of a volume that it lies in, when half of
/// its images are where that says.
struct Orphans<'a> {
    /// The volumes that they are tried in: one for each start and cluster size,
    /// which is all that they need to know of it.
    layouts: Vec<(&'a Located, &'a Ntfs)>,
    /// Those that can lead to a picture, each with the region that it is in.
    records: Vec<(usize, Orphan)>,
    regions: Vec<Region>,
}

/// A region of records that the sweep found.
#[derive(Default)]
struct Region {
    /// The layouts of the volumes that it lies in. An earlier one can have had
    /// the same part of the medium as that of today, and have begun elsewhere.
    over: Vec<usize>,
    /// Whether any record is outside of every table, and whether it is known
    /// which volume one of these was in.
    has_orphans: bool,
    is_known: bool,
}

impl<'a> Orphans<'a> {
    /// Reads those in the regions that the `sweep` found, but for the copies of
    /// records that a table still has.
    fn read<V: Read + Seek>(
        view: &mut V,
        sweep: &Sweep,
        volumes: &'a [Located],
        images: &Images<'_>,
        census: &mut Census,
    ) -> Self {
        let tables: Spans = all_ntfs(volumes).flat_map(|(_, fs)| fs.records()).collect();
        let mut seen = HashSet::new();
        let layouts = all_ntfs(volumes).filter(|(located, _)| seen.insert(located.layout()));
        let layouts: Vec<_> = layouts.take(MAX_LAYOUTS).collect();
        let mut records = Vec::new();
        let mut regions = Vec::with_capacity(sweep.ntfs_records.len());
        for &region in &sweep.ntfs_records {
            let over = all_ntfs(volumes).map(|(located, _)| located);
            let over = over.filter(|located| located.volume.range.contains(region));
            let over: HashSet<_> = over.map(Located::layout).collect();
            let is_over = |layout: &usize| over.contains(&layouts[*layout].0.layout());
            let mut found = Region {
                over: (0..layouts.len()).filter(is_over).collect(),
                ..Region::default()
            };
            for range in tables.outside(region) {
                if !(images.goes_on)() {
                    break;
                }
                let range = ByteRange::new(ByteOffset::new(range.start), range.end - range.start);
                ntfs::orphans(view, range, census, |orphan| {
                    found.has_orphans = true;
                    if all_ntfs(volumes).any(|(_, fs)| orphan.is_copy_in(fs)) {
                        found.is_known = true;
                        return;
                    }
                    let begins_in = |(_, fs): &(_, &Ntfs)| {
                        let extents = orphan.extents(fs);
                        extents
                            .first()
                            .is_some_and(|first| images.starts.has(first.start))
                    };
                    let is_picture = orphan.is_picture() || layouts.iter().any(begins_in);
                    if is_picture && records.len() < MAX_ORPHANS {
                        records.push((regions.len(), orphan));
                    }
                });
            }
            regions.push(found);
        }
        Self {
            layouts,
            records,
            regions,
        }
    }

    /// Adds the files to `claims`, each as one of the volume that it was in, and
    /// returns the pictures for which that is not known.
    fn place<V: Read + Seek>(
        mut self,
        view: &mut V,
        claims: &mut Claims<'_>,
        coverage: &mut Coverage,
    ) -> Vec<LostFile> {
        let there = self.images(view, &mut claims.images);
        let of_piece = self.volumes_of_pieces(&there);
        let mut files: Vec<Vec<DeletedFile>> = self.layouts.iter().map(|_| Vec::new()).collect();
        let mut lost = Vec::new();
        for ((region, orphan), there) in self.records.into_iter().zip(there) {
            let exact = there.iter().find(|(_, is_exact)| *is_exact);
            let of_piece = || of_piece.get(&orphan.piece()).copied();
            if let Some(layout) = exact.map(|(layout, _)| *layout).or_else(of_piece) {
                self.regions[region].is_known = true;
                files[layout].push(orphan.into_deleted_file(self.layouts[layout].1));
            } else if orphan.is_picture() {
                lost.push(orphan.into_lost_file());
            }
        }
        for (files, (located, _)) in files.into_iter().zip(self.layouts) {
            let cluster = located.volume.allocation_bytes;
            claims.add(view, files, cluster, Some(&located.in_use), None);
        }
        for region in self.regions {
            coverage.attributed_residue += u64::from(region.is_known);
            coverage.unattributed_residue += u64::from(region.has_orphans && !region.is_known);
        }
        // Of those that nobody looked for, none is known to be lost.
        if !(claims.images.goes_on)() {
            lost.clear();
        }
        lost
    }

    /// Of each record, the layouts by which its file begins with an image, and
    /// whether that is one of its length.
    fn images<V: Read + Seek>(
        &self,
        view: &mut V,
        images: &mut Images<'_>,
    ) -> Vec<Vec<(usize, bool)>> {
        let starts = images.starts;
        let records = self.records.iter().enumerate();
        let places = records.flat_map(|(index, (_, orphan))| {
            let layouts = self.layouts.iter().enumerate();
            layouts.filter_map(move |(layout, (_, fs))| {
                let extents = orphan.extents(fs);
                let first = extents.first()?.start;
                starts.can_be_at(first).then_some((extents, index, layout))
            })
        });
        let mut places: Vec<_> = places.take(MAX_PLACES).collect();
        // A hard disk reads them sooner in its own order.
        places.sort_unstable();
        let mut there = vec![Vec::new(); self.records.len()];
        for (extents, index, layout) in places {
            if let Some(image) = images.at(view, &extents) {
                let is_exact = image.whole == Some(self.records[index].1.size());
                there[index].push((layout, is_exact));
            }
        }
        there
    }

    /// The layout of the volume that each piece of a table was in, as far as the
    /// images say. `there` is what [`Orphans::images`] found.
    fn volumes_of_pieces(&self, there: &[Vec<(usize, bool)>]) -> HashMap<u64, usize> {
        /// The images of a piece: how many there are, and by each layout how
        /// many of them are where it says, and how many have the length of their
        /// file.
        struct Piece<'a> {
            over: &'a [usize],
            images: usize,
            there: Vec<usize>,
            exact: Vec<usize>,
        }

        let none = vec![0; self.layouts.len()];
        let mut pieces: HashMap<u64, Piece<'_>> = HashMap::new();
        for ((region, orphan), there) in self.records.iter().zip(there) {
            // What a record holds itself is there by every layout.
            if !orphan.is_in_clusters() {
                continue;
            }
            let piece = pieces.entry(orphan.piece()).or_insert_with(|| Piece {
                over: &self.regions[*region].over,
                images: 0,
                there: none.clone(),
                exact: none.clone(),
            });
            let is_picture = usize::from(orphan.is_picture());
            piece.images += is_picture;
            for &(layout, is_exact) in there {
                piece.there[layout] += is_picture;
                piece.exact[layout] += usize::from(is_exact);
            }
        }
        let of_piece = |piece: &Piece<'_>| {
            let exact = (0..none.len()).max_by_key(|layout| piece.exact[*layout]);
            let over = piece.over.iter().copied();
            let over = over.max_by_key(|layout| piece.there[*layout]);
            let is_there = |layout: &usize| {
                let there = piece.there[*layout];
                there > 0 && there * 2 >= piece.images
            };
            exact
                .filter(|layout| piece.exact[*layout] > 0)
                .or_else(|| over.filter(is_there))
        };
        let pieces = pieces.iter();
        pieces
            .filter_map(|(at, piece)| Some((*at, of_piece(piece)?)))
            .collect()
    }
}

/// A file that is gone and whose bytes begin with an image.
struct Claim {
    file: DeletedFile,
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
            self.file.extents = others.before(&self.file.extents);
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
    fn into_finding(self) -> Finding {
        let Self { file, image, .. } = self;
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
struct Images<'a> {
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
    fn new(starts: &'a Starts, goes_on: &'a dyn Fn() -> bool) -> Self {
        Self {
            starts,
            goes_on,
            known: HashMap::new(),
            scratch: Scratch::new(),
        }
    }

    /// The image that `file` begins with, if it does with one.
    ///
    /// Where the sweep could not tell, only the name of a file can say that it
    /// is worth to go there. A system has hundreds of thousands of others.
    fn of<V: Read + Seek>(&mut self, view: &mut V, file: &DeletedFile) -> Option<Image> {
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
    fn at<V: Read + Seek>(&mut self, view: &mut V, extents: &[ByteRange]) -> Option<Image> {
        // Most files are no picture, and there can be hundreds of thousands of
        // them. A hard disk needs about ten milliseconds to go to each.
        if !self.starts.can_be_at(extents.first()?.start) {
            return None;
        }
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
