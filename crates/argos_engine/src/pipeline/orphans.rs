//! Finding the volume that each orphaned NTFS file record was in.
//!
//! A record that lies outside of every table counts clusters from the start of
//! its volume, and does not say which that was. The images do. By the layout of
//! a volume that it was not in, a file begins with an image once in some
//! thousands, and never with one of its own length. So a file with an image of
//! its length settles it for the whole piece of a table that its record is in.
//!
//! The volumes that are known are tried first. Once the length of every image
//! is known, the records that are left show where others began: the files of one
//! volume, each with an image of its length, all count from the same place.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::mem;

use super::filesystem::{Claims, Images, Located, all_ntfs, settle};
use super::sweep::Swept;
use super::{Counter, Run, SECTOR};
use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Spans, Stage};
use crate::fs::ntfs::{self, Census, Layout, Orphan};
use crate::fs::volumes::Sweep;
use crate::fs::{DeletedFile, FsKind, Volume};
use crate::session::{ScanEvent, Unit};

/// Most orphaned records that are held, most layouts of a volume each is tried
/// in, and most places that are looked at for all of them (`A-BOUNDED-ALLOC`). A
/// disk that was in use for years has had few volumes, and less than a million
/// pictures.
const MAX_ORPHANS: usize = 1 << 20;
const MAX_LAYOUTS: usize = 64;
const MAX_PLACES: usize = 1 << 22;

/// Most images of one length that a file is held against. A photograph is there
/// once, or a few times when it was copied. What is there more often is an icon,
/// and says nothing about where a volume began.
const MAX_ALIKE: usize = 8;

/// One in how many media chance may show a volume that never was.
const ONE_IN: u128 = 1000;

/// How many of the beginnings on either side of one tell how close to each other
/// chance has put them there. Fewer would tell it less well, and more would take
/// in places where they lie further apart.
const MAX_NEAR: usize = 16;

impl<V: Read + Seek + Send> Run<'_, V> {
    /// Gives the files of `orphans` to the volumes that their images show, and
    /// reports those that are left as lost. The images are those that were
    /// validated, so it comes after that.
    pub(super) fn place_orphans(&mut self, swept: &Swept, mut orphans: Orphans) {
        let volumes = orphans.volumes(&self.images_by_length());
        if !volumes.is_empty() {
            let found = self.recover_from(swept, &volumes, &mut orphans);
            let is_whole = |finding: &&Finding| finding.confidence > Confidence::PartialOrThumbnail;
            let whole = found.iter().filter(is_whole).map(Finding::start);
            let whole: HashSet<ByteOffset> = whole.collect();
            let broken = &mut self.report.fragmentation;
            broken.retain(|broken| !whole.contains(&broken.header));
            self.findings.extend(found);
            self.report.volumes.extend(volumes);
        }

        let coverage = &mut self.report.coverage;
        for region in orphans.regions {
            coverage.attributed_residue += u64::from(region.is_known);
            coverage.unattributed_residue += u64::from(region.has_orphans && !region.is_known);
        }
        let lost = orphans.records.into_iter();
        let lost = lost.map(|(_, orphan)| orphan.into_lost_file());
        self.report.lost_files.extend(lost);
        coverage
            .residue_census
            .count_instants(&self.report.lost_files);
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

    /// The files of `orphans` that were in one of `volumes`, which no longer has
    /// a table.
    fn recover_from(
        &mut self,
        swept: &Swept,
        volumes: &[Volume],
        orphans: &mut Orphans,
    ) -> Vec<Finding> {
        let (control, progress) = (self.control, self.progress);
        let count = volumes.len() as u64;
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
        let mut claims = Claims::new(images);
        claims.today = mem::take(&mut self.in_use);

        let tried = volumes.iter().map(|volume| {
            let start = volume.range.start;
            // Nothing says where it ended.
            let left = self.medium_len.saturating_sub(start.get());
            Tried {
                layout: Layout {
                    start,
                    cluster_bytes: volume.allocation_bytes,
                },
                ranges: vec![ByteRange::new(start, left)],
                in_use: &recovered,
            }
        });
        orphans.place(&mut self.views[0], &tried.collect::<Vec<_>>(), &mut claims);
        for _ in volumes {
            counter.step();
        }

        self.in_use = claims.today;
        let (found, contradicted) = settle(claims.made);
        self.report.coverage.metadata_unconfirmed += claims.unconfirmed + contradicted;
        progress.emit(ScanEvent::StageFinished {
            stage: Stage::Filesystem,
            findings: found.len() as u64,
        });
        found
    }
}

/// The file records that lie outside of every table.
pub(super) struct Orphans {
    /// Those that can lead to a picture and whose volume is not known, each with
    /// the region that it is in.
    records: Vec<(usize, Orphan)>,
    regions: Vec<Region>,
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
        for (located, fs) in all_ntfs(volumes) {
            let (layout, range) = (fs.layout(), located.volume.range);
            if let Some(same) = tried.iter_mut().find(|tried| tried.layout == layout) {
                same.ranges.push(range);
            } else if tried.len() < MAX_LAYOUTS {
                tried.push(Self {
                    layout,
                    ranges: vec![range],
                    in_use: &located.in_use,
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

impl Orphans {
    /// Reads those in the regions that the `sweep` found, but for the copies of
    /// records that a table still has, and gives `claims` the files of those
    /// that were in one of `volumes`.
    pub(super) fn read<V: Read + Seek>(
        view: &mut V,
        sweep: &Sweep,
        volumes: &[Located],
        claims: &mut Claims<'_>,
        census: &mut Census,
    ) -> Self {
        let tables: Spans = all_ntfs(volumes).flat_map(|(_, fs)| fs.records()).collect();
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
            for outside in tables.outside(range) {
                if !images.goes_on() {
                    break;
                }
                let len = outside.end - outside.start;
                let outside = ByteRange::new(ByteOffset::new(outside.start), len);
                ntfs::orphans(view, outside, census, |orphan| {
                    region.has_orphans = true;
                    if all_ntfs(volumes).any(|(_, fs)| orphan.is_copy_in(fs)) {
                        region.is_known = true;
                        return;
                    }
                    let begins_in = |tried: &Tried<'_>| {
                        let extents = orphan.extents(tried.layout);
                        let first = extents.first();
                        first.is_some_and(|first| images.are_known_at(first.start))
                    };
                    let is_picture = orphan.is_picture() || tried.iter().any(begins_in);
                    if is_picture && records.len() < MAX_ORPHANS {
                        records.push((regions.len(), orphan));
                    }
                });
            }
            regions.push(region);
        }
        let mut orphans = Self { records, regions };
        orphans.place(view, &tried, claims);
        orphans
    }

    /// Gives `claims` the file of each record that was in a volume with one of
    /// the layouts in `tried`, and keeps the pictures for which that is not
    /// known. Of those that nobody looked for, none is known to be lost.
    fn place<V: Read + Seek>(
        &mut self,
        view: &mut V,
        tried: &[Tried<'_>],
        claims: &mut Claims<'_>,
    ) {
        let there = self.images(view, tried, &mut claims.images);
        let of_piece = self.volumes_of_pieces(tried, &there);
        let mut files: Vec<Vec<DeletedFile>> = tried.iter().map(|_| Vec::new()).collect();
        let records = mem::take(&mut self.records);
        for ((region, orphan), there) in records.into_iter().zip(there) {
            let exact = there.iter().find(|(_, is_exact)| *is_exact);
            let of_piece = || of_piece.get(&orphan.piece()).copied();
            if let Some(index) = exact.map(|(index, _)| *index).or_else(of_piece) {
                self.regions[region].is_known = true;
                files[index].push(orphan.into_deleted_file(tried[index].layout));
            } else if orphan.is_picture() {
                self.records.push((region, orphan));
            }
        }
        for (files, tried) in files.into_iter().zip(tried) {
            let cluster = tried.layout.cluster_bytes;
            claims.add(view, files, cluster, Some(tried.in_use), None);
        }
        if !claims.images.goes_on() {
            self.records.clear();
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
                let extents = orphan.extents(tried.layout);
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
            let piece = pieces.entry(orphan.piece()).or_insert_with(|| Piece {
                region: self.regions[*region].range,
                images: 0,
                there: vec![0; tried.len()],
                exact: vec![0; tried.len()],
            });
            let is_picture = usize::from(orphan.is_picture());
            piece.images += is_picture;
            for &(index, is_exact) in there {
                piece.there[index] += is_picture;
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
            let alike = images.get(&orphan.size()).map(Vec::as_slice);
            let alike = alike.filter(|alike| alike.len() <= MAX_ALIKE);
            for &image in alike.unwrap_or_default() {
                if let Some(layout) = orphan.layout_from(image)
                    && orphan.extents(layout) == [ByteRange::new(image, orphan.size())]
                {
                    votes.push(Vote {
                        layout,
                        image,
                        record,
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
                let (region, orphan) = &self.records[vote.record];
                let file = ByteRange::new(vote.image, orphan.size());
                let records = self.regions[*region].range;
                file.end_saturating().max(records.end_saturating())
            });
            let bytes = ends.max().map_or(0, |end| end.get() - start.get());
            Volume::residual(FsKind::Ntfs, start, bytes, cluster_bytes)
        };
        elect(votes).into_iter().map(volume).collect()
    }
}

/// A record and the image that is its file, if its volume had this layout.
#[derive(Clone, Copy, Debug)]
struct Vote {
    layout: Layout,
    image: ByteOffset,
    record: usize,
}

/// The layouts that more of `votes` agree on than chance would have it, each
/// with its votes, and the one with most first.
fn elect(mut votes: Vec<Vote>) -> Vec<Vec<Vote>> {
    votes.sort_unstable_by_key(|vote| {
        let Layout {
            start,
            cluster_bytes,
        } = vote.layout;
        (cluster_bytes, start, vote.image, vote.record)
    });
    // Of two copies of a record only one counts.
    votes.dedup_by_key(|vote| (vote.layout, vote.image));
    let mut elected = Vec::new();
    while elected.len() < MAX_LAYOUTS
        && let Some(most) = most_agreed(&votes)
    {
        // A file was in one volume. A folder that was copied agrees with itself
        // on others as well, as far from this one as the copy was.
        let records: HashSet<usize> = most.iter().map(|vote| vote.record).collect();
        votes.retain(|vote| !records.contains(&vote.record));
        elected.push(most);
    }
    elected
}

/// The votes for the layout with most of them, of those that chance does not
/// explain. `votes` are in the order of [`elect`].
fn most_agreed(votes: &[Vote]) -> Option<Vec<Vote>> {
    let is_of_size = |one: &Vote, other: &Vote| {
        let size = |vote: &Vote| vote.layout.cluster_bytes;
        size(one) == size(other)
    };
    let mut most: Option<&[Vote]> = None;
    for votes in votes.chunk_by(is_of_size) {
        let agreed = votes.chunk_by(|one, other| one.layout == other.layout);
        let agreed: Vec<&[Vote]> = agreed.collect();
        for (index, votes) in agreed.iter().enumerate() {
            if most.is_none_or(|most| votes.len() > most.len()) && !is_chance(&agreed, index) {
                most = Some(votes);
            }
        }
    }
    most.map(<[Vote]>::to_vec)
}

/// Whether chance can have made the votes at `index` agree, on one of [`ONE_IN`]
/// media. `agreed` are the votes for each layout with clusters of one size, by
/// where the volume began.
///
/// A file shares its length with the image of another now and then, and the two
/// show a beginning anywhere. One that has some votes by chance has one more as
/// often as there are such beginnings to a cluster. They are not everywhere as
/// close to each other: small images lie together, and copies of one picture at
/// equal distances. So what counts is how close they are around this one.
fn is_chance(agreed: &[&[Vote]], index: usize) -> bool {
    let layout = |index: usize| agreed[index][0].layout;
    let first = index.saturating_sub(MAX_NEAR);
    let last = (index + MAX_NEAR).min(agreed.len() - 1);
    let beginnings = (last - first) as u128;
    let bytes = layout(last).start.get() - layout(first).start.get();
    let clusters = u128::from(bytes / layout(index).cluster_bytes).max(1);
    // Each vote more at least halves the number, or none would say anything.
    if beginnings * 2 > clusters {
        return true;
    }
    let mut by_chance = agreed.len() as u128 * ONE_IN;
    for _ in 1..agreed[index].len() {
        by_chance = by_chance * beginnings / clusters;
        if by_chance == 0 {
            break;
        }
    }
    by_chance > 0
}

#[cfg(test)]
mod tests {
    use super::{Layout, Vote, elect};
    use crate::finding::ByteOffset;
    use crate::fixture::images::Noise;

    const CLUSTER: u64 = 4096;

    /// The vote of a file for the volume that began at a cluster of the medium.
    /// Every file has an image of its own.
    fn vote(began_at: usize, record: usize) -> Vote {
        Vote {
            layout: Layout {
                start: ByteOffset::new(began_at as u64 * CLUSTER),
                cluster_bytes: CLUSTER,
            },
            image: ByteOffset::new(record as u64 * CLUSTER),
            record,
        }
    }

    /// Votes that say nothing: the small images of a browser. Nine in ten lie
    /// together, so that what they show does as well, and the others anywhere on
    /// a terabyte.
    fn chance(noise: &mut Noise, count: usize) -> Vec<Vote> {
        (0..count)
            .map(|record| {
                let within = if record % 10 == 0 { 1 << 28 } else { 2_500_000 };
                vote(noise.below(within), record)
            })
            .collect()
    }

    fn began_at(elected: &[Vec<Vote>]) -> Vec<(u64, usize)> {
        let at = |votes: &Vec<Vote>| votes[0].layout.start.get() / CLUSTER;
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
                let elected = elect(chance(&mut noise, count));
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

        let elected = elect(votes);

        assert_eq!(began_at(&elected), [(8, 40), (256, 25)]);
    }

    /// Two files that say the same are enough where nothing says otherwise.
    #[test]
    fn as_many_have_to_agree_as_there_are_that_do_not() {
        let needed = |others: usize| {
            let agreed = |files: &usize| {
                let mut votes: Vec<_> = (0..others)
                    .map(|other| vote(1000 + 37 * other, other))
                    .collect();
                votes.extend((0..*files).map(|file| vote(8, others + file)));
                !elect(votes).is_empty()
            };
            (1..100).find(agreed)
        };

        assert_eq!(needed(0), Some(2));
        assert_eq!(needed(100), Some(4));
        assert_eq!(needed(100_000), Some(6));
    }
}
