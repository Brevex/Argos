//! Finding the volumes of which only files are left.
//!
//! An NTFS file record that lies outside of every table counts clusters from the
//! start of its volume, and does not say which that was. The images do. By the
//! layout of a volume that it was not in, a file begins with an image once in
//! some thousands, and never with one of its own length. So a file with an image
//! of its length settles it for the whole piece of a table that its record is
//! in.
//!
//! The volumes that are known are tried first. Once the length of every image
//! is known, the records that are left show where others began: the files of one
//! volume, each with an image of its length, all count from the same place. So do
//! those in a folder of FAT or exFAT, and one of FAT says which cluster it lies in
//! itself.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::mem;
use std::slice;

use super::election::{MAX_LAYOUTS, Vote, elect};
use super::filesystem::{Claims, Fate, Images, Located, Reader, all_ntfs, settle};
use super::sweep::Swept;
use super::{Counter, Run, SECTOR};
use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Spans, Stage};
use crate::fs::fat::{self, Fat, LayoutClue};
use crate::fs::ntfs::{self, Census, FileRecord, FolderCatalog};
use crate::fs::{FsKind, FsStructures, KnownFile, Layout, Volume};
use crate::session::{ScanEvent, Unit};

/// Most orphaned records that are held, or things that FAT folders say, and most
/// places that are looked at for all of them (`A-BOUNDED-ALLOC`). A disk that was
/// in use for years has less than a million pictures.
const MAX_ORPHANS: usize = 1 << 20;
const MAX_PLACES: usize = 1 << 22;

/// Most images of one length that a file is held against. A photograph is there
/// once, or a few times when it was copied. What is there more often is an icon,
/// and says nothing about where a volume began.
const MAX_ALIKE: usize = 8;

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Recovers the files of the volumes that nothing but these show: those of
    /// `orphans`, and those in FAT folders that were `swept`. The pictures among
    /// what is left are noted. The images are those that were validated, so it
    /// comes after that.
    pub(super) fn place_orphans(&mut self, swept: &Swept, mut orphans: Orphans<'_>) {
        let images = self.images_by_length();
        let volumes = orphans.volumes(&images);
        let (clues, listed) = self.fat_folders(&swept.residue);
        let mut cards = self.fat_volumes(&clues, &images);
        if !volumes.is_empty() || !cards.is_empty() {
            let found = self.recover_from(swept, &volumes, &mut cards, &mut orphans);
            let is_whole = |finding: &&Finding| finding.confidence > Confidence::PartialOrThumbnail;
            let whole = found.iter().filter(is_whole).map(Finding::start);
            let whole: HashSet<ByteOffset> = whole.collect();
            let broken = &mut self.report.fragmentation;
            broken.retain(|broken| !whole.contains(&broken.header));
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
    ) -> Vec<Located> {
        let view = &mut self.views[0];
        let known = self.report.volumes.iter().map(Volume::layout);
        let known: HashSet<Layout> = known.collect();
        let mut found = Vec::new();
        for kind in [FsKind::Fat32, FsKind::ExFat] {
            let mut votes = Vec::new();
            for (witness, clue) in clues.iter().enumerate() {
                let places = match clue.size {
                    _ if clue.kind != kind || votes.len() >= MAX_PLACES => &[],
                    None => slice::from_ref(&clue.folder),
                    Some(size) => places_of(images, size),
                };
                votes.extend(places.iter().flat_map(|&at| {
                    clue.candidate_layouts(at).map(move |layout| Vote {
                        layout,
                        at,
                        witness,
                    })
                }));
            }
            for votes in elect(votes) {
                let layout = votes[0].layout;
                let ends = votes.iter().map(|vote| {
                    let len = clues[vote.witness].size.unwrap_or(SECTOR);
                    ByteRange::new(vote.at, len).end_saturating()
                });
                let end = ends.max().unwrap_or(layout.start);
                if !known.contains(&layout)
                    && let Some(fat) = Fat::from_layout(view, kind, layout, end)
                {
                    found.push(Located::new(None, Reader::Fat(fat), self.medium_len));
                }
            }
        }
        found
    }

    /// The files of `orphans` that were in one of `volumes`, which no longer has
    /// a table, and those of the `cards`.
    fn recover_from(
        &mut self,
        swept: &Swept,
        volumes: &[Volume],
        cards: &mut [Located],
        orphans: &mut Orphans<'_>,
    ) -> Vec<Finding> {
        let (control, progress) = (self.control, self.progress);
        let count = (volumes.len() + cards.len()) as u64;
        let counter = Counter::start(control, progress, Stage::Filesystem, count, Unit::Items);
        let goes_on = || {
            counter.tick();
            control.wait_while_paused(progress)
        };
        let starts = self.starts(swept);
        let mut images = Images::new(&starts, &goes_on);
        let is_whole = |finding: &&Finding| finding.confidence > Confidence::PartialOrThumbnail;
        let (mut recovered, mut carved) = (Spans::default(), Vec::new());
        for finding in self.findings.iter().filter(is_whole) {
            if finding.stage == Stage::Filesystem {
                recovered.extend(finding.extents.iter().copied());
            } else {
                carved.push(finding);
            }
        }
        images.know(carved);
        let mut claims = Claims::new(images, &mut self.inventory);
        claims.today = mem::take(&mut self.in_use);

        let none = Spans::default();
        let tried = volumes.iter().map(|volume| {
            let start = volume.range.start;
            // Nothing says where it ended.
            let left = self.medium_len.saturating_sub(start.get());
            Tried {
                layout: volume.layout(),
                ranges: vec![ByteRange::new(start, left)],
                in_use: &none,
            }
        });
        let view = &mut self.views[0];
        orphans.place(view, &tried.collect::<Vec<_>>(), &mut claims);
        for _ in volumes {
            counter.step();
        }
        let coverage = &mut self.report.coverage;
        for located in cards {
            claims.add_volume(
                view,
                located,
                &swept.residue,
                &mut orphans.folders,
                &mut coverage.journal_deletions,
            );
            counter.step();
        }
        claims.end_before(&recovered);

        self.in_use = claims.today;
        let (found, contradicted) = settle(claims.made);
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
fn places_of(images: &HashMap<u64, Vec<ByteOffset>>, size: u64) -> &[ByteOffset] {
    let alike = images.get(&size).map(Vec::as_slice);
    let alike = alike.filter(|alike| alike.len() <= MAX_ALIKE);
    alike.unwrap_or_default()
}

/// The file records that lie outside of every table.
pub(super) struct Orphans<'a> {
    /// Those that can lead to a picture and whose volume is not known, each with
    /// the region that it is in.
    records: Vec<(usize, FileRecord)>,
    regions: Vec<Region>,
    /// The folders that these and all others may have been in.
    pub(super) folders: FolderCatalog<'a>,
}

/// A region of records that the sweep found.
struct Region {
    range: ByteRange,
    /// Whether any record is outside of every table, and whether it is known
    /// which volume one of these was in.
    has_orphans: bool,
    is_known: bool,
}

/// A layout that records are tried in. That is all they need to know of a
/// volume, and volumes of several formats can have had the same.
pub(super) struct Tried<'a> {
    layout: Layout,
    /// What the volumes laid out so cover.
    ranges: Vec<ByteRange>,
    /// Bytes that others had when the files of these records were gone.
    in_use: &'a Spans,
}

impl<'a> Tried<'a> {
    /// The layouts of the NTFS volumes among `volumes`, each once.
    fn known(volumes: &'a [Located]) -> Vec<Self> {
        let mut tried: Vec<Self> = Vec::new();
        for (located, _) in all_ntfs(volumes) {
            let Located { volume, in_use, .. } = located;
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

impl<'a> Orphans<'a> {
    /// Reads those in the regions that the `sweep` found, but for the copies of
    /// records that a table still has, and gives `claims` the files of those
    /// that were in one of `volumes`. What they say of folders joins `folders`.
    pub(super) fn read<V: Read + Seek>(
        view: &mut V,
        sweep: &FsStructures,
        volumes: &[Located],
        mut folders: FolderCatalog<'a>,
        claims: &mut Claims<'_>,
        census: &mut Census,
    ) -> Self {
        let tables: Spans = all_ntfs(volumes)
            .flat_map(|(_, fs)| fs.table_ranges())
            .collect();
        let tried = Tried::known(volumes);
        let images = &claims.images;
        let mut records = Vec::new();
        let mut regions = Vec::with_capacity(sweep.ntfs_records.len());
        for &range in &sweep.ntfs_records {
            let mut region = Region {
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
                    if all_ntfs(volumes).any(|(_, fs)| orphan.is_copy_in(fs)) {
                        region.is_known = true;
                        return;
                    }
                    let begins_in = |tried: &Tried<'_>| {
                        let extents = orphan.extents_in(tried.layout);
                        let first = extents.first();
                        first.is_some_and(|first| images.are_known_at(first.start))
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
        orphans.place(view, &tried, claims);
        orphans
    }

    /// Gives `claims` the file of each record that was in a volume with one of
    /// the layouts in `tried`, and keeps the pictures for which that is not
    /// known.
    fn place<V: Read + Seek>(
        &mut self,
        view: &mut V,
        tried: &[Tried<'_>],
        claims: &mut Claims<'_>,
    ) {
        let there = self.images(view, tried, &mut claims.images);
        let of_piece = self.volumes_of_pieces(tried, &there);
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
            claims.add(view, files, cluster, Fate::Deleted(tried.in_use));
        }
    }

    /// Of each record, the layouts by which its file begins with an image, and
    /// whether that is one of its length.
    fn images<V: Read + Seek>(
        &self,
        view: &mut V,
        tried: &[Tried<'_>],
        images: &mut Images<'_>,
    ) -> Vec<Vec<(usize, bool)>> {
        let mut places = Vec::new();
        'all: for (record, (_, orphan)) in self.records.iter().enumerate() {
            for (index, tried) in tried.iter().enumerate() {
                let extents = orphan.extents_in(tried.layout);
                let first = extents.first();
                if first.is_some_and(|first| images.can_be_at(first.start)) {
                    places.push((extents, record, index));
                }
                if places.len() >= MAX_PLACES {
                    break 'all;
                }
            }
        }
        // A hard disk reads them sooner in its own order.
        places.sort_unstable();
        let mut there = vec![Vec::new(); self.records.len()];
        for (extents, record, index) in places {
            if let Some(image) = images.at(view, &extents) {
                let is_exact = image.whole == Some(self.records[record].1.size());
                there[record].push((index, is_exact));
            }
        }
        there
    }

    /// Which of `tried` is the layout of the volume that each piece of a table
    /// was in, as far as the images say. `there` is what [`Orphans::images`]
    /// found.
    fn volumes_of_pieces(
        &self,
        tried: &[Tried<'_>],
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
    fn volumes(&self, images: &HashMap<u64, Vec<ByteOffset>>) -> Vec<Volume> {
        let mut votes = Vec::new();
        for (record, (_, orphan)) in self.records.iter().enumerate() {
            for &image in places_of(images, orphan.size()) {
                if let Some(layout) = orphan.layout_with_content_at(image)
                    && orphan.extents_in(layout) == [ByteRange::new(image, orphan.size())]
                {
                    votes.push(Vote {
                        layout,
                        at: image,
                        witness: record,
                    });
                }
            }
            if votes.len() >= MAX_PLACES {
                break;
            }
        }
        let volume = |votes: Vec<Vote>| {
            let Layout {
                start,
                cluster_bytes,
            } = votes[0].layout;
            // It went as far as its files and their records at least.
            let ends = votes.iter().map(|vote| {
                let (region, orphan) = &self.records[vote.witness];
                let file = ByteRange::new(vote.at, orphan.size());
                let records = self.regions[*region].range;
                file.end_saturating().max(records.end_saturating())
            });
            let bytes = ends.max().map_or(0, |end| end.get() - start.get());
            Volume::residual(FsKind::Ntfs, start, bytes, cluster_bytes)
        };
        elect(votes).into_iter().map(volume).collect()
    }
}
