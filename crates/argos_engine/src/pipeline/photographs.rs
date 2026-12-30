//! Putting together the photographs that the medium holds in pieces.
//!
//! [`join`] does that for one of them. It has to know what lies on the medium,
//! and what all the others take of it. So the work goes in steps:
//!
//! 1. The first piece of each photograph is followed to its end. That says which
//!    bytes are the photograph's own, and how surely.
//! 2. The data of JPEGs that nobody has is read once for each coding, in the
//!    order of the medium, and what it says is kept in memory ([`DecodableRuns`]).
//! 3. Each photograph is put together as if there were no other. Where two of them
//!    come to the same bytes, the one with the surer joins has them, and the other
//!    is put together again without.
//! 4. Of one that is not whole then, the middle can be gone. Its end is looked for
//!    behind that ([`rebuild`]).
//! 5. What is sure of those that are not whole is reported.
//! 6. What nobody has then are pieces of photographs whose header is gone, or that
//!    have no place in their own. Each is shown as a picture of its own ([`graft`]),
//!    with the header of another photograph of its coding, or with what most cameras
//!    write. A photograph of whose header only the front is gone comes back with the rest
//!    of that.
//!
//! An image that is whole as it lies can be the halves of two photographs all the
//! same. One whose pixels say so ([`find_break`]) is looked at as the others are. It
//! stays what it is when nothing else goes on there and nobody has a surer claim
//! to its bytes.
//!
//! What a thread finds does not depend on what the others are at. So the result
//! is the same with any number of them.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek};
use std::mem;
use std::ops::Range;
use std::sync::Mutex;

use super::reassembly::{grids, grids_around};
use super::{CACHE_BLOCK_BYTES, CachedView, MAX_CACHED_BLOCKS, StageProgress, map_parallel};
use crate::carve::entropy::{JpegHeader, ScanSource};
use crate::carve::graft::{self, HeaderDonor, OrphanData};
use crate::carve::join::{self, Assembly, FirstPiece, Photograph, SearchArea};
use crate::carve::rebuild::{self, Leftovers, Rebuilt};
use crate::carve::runs::{DecodableRuns, ImageEnds, OrphanRun};
use crate::carve::{BLOCK_BYTES, BlockMap, BrokenImage, Cost, MAX_IMAGE_BYTES, Scratch};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Finding, Format, ResumePoint, Spans, Stage,
    meets_min_long_side,
};
use crate::fs::Volume;

/// Codings that the medium is read for at once. Nearly all cameras share a
/// handful, so photographs need it read one time. Programs that make tables of
/// their own for each image have as many as they made images.
const CODINGS_AT_ONCE: usize = 32;

/// Most bytes of memory for what the data of a medium says (`A-BOUNDED-ALLOC`).
/// It takes a thirteenth of that data, so this is enough for 13 GB.
const MAX_INDEX_BYTES: usize = 1024 * 1024 * 1024;

/// Bytes of the medium that one thread reads for the index in one go, and most
/// bytes of memory for what they say. Only a crafted medium says as much as it
/// has bytes.
const STRETCH_BYTES: u64 = 8 * 1024 * 1024;

/// Bytes between two pieces of data that are read for nothing, because a hard
/// disk takes as long to go past them.
const NEAR_BYTES: u64 = 1024 * 1024;

const _: () = assert!((MAX_CACHED_BLOCKS * CACHE_BLOCK_BYTES) as u64 > STRETCH_BYTES);

/// How far a strand is followed out of the stretch that it begins in: further
/// than any piece of a photograph goes.
const FOLLOWED_BYTES: u64 = 16 * 1024 * 1024;

/// How often photographs are put together that another one had an influence on.
const MAX_ROUNDS: usize = 4;

/// Smallest share of a photograph that is worth a file.
///
/// Less than this is a few rows at the top and grey below. The candidate is in
/// the manifest either way.
pub(super) const MIN_PART: f64 = 0.05;

/// What the search goes by.
#[derive(Clone, Copy)]
pub(super) struct Setting<'a> {
    pub(super) counter: &'a StageProgress<'a>,
    /// The volumes there are and were, on whose clusters the pieces begin.
    pub(super) volumes: &'a [Volume],
    /// Where the data of JPEGs lies that nobody has ([`leftovers`]).
    pub(super) leftovers: &'a [ByteRange],
    /// What does not read.
    pub(super) unreadable: &'a Spans,
    /// Those of the photographs that are whole as they lie, by where they begin.
    pub(super) whole: &'a HashMap<ByteOffset, ByteRange>,
    /// Where photographs begin that came back, in the order of the medium. Their headers
    /// read the data of others, and so does the one that was `given`.
    pub(super) lenders: &'a [ByteOffset],
    pub(super) given: Option<&'a HeaderDonor>,
    /// Where the last piece ends at the latest.
    pub(super) end: u64,
}

/// What came of the search.
#[derive(Default)]
pub(super) struct Outcome {
    /// The photographs that are whole again.
    pub(super) whole: Vec<Finding>,
    /// What is sure of others.
    pub(super) parts: Vec<Finding>,
    /// Pieces of photographs whose header is gone.
    pub(super) grafts: Vec<Finding>,
    /// Where those begin that were looked at. Of any other nothing is said.
    pub(super) begun: HashSet<ByteOffset>,
    /// Where those of them begin that are whole as they lie after all.
    pub(super) as_they_lie: HashSet<ByteOffset>,
    /// How many were searched for.
    pub(super) attempted: u64,
    pub(super) cost: Cost,
    /// Whether the medium says more than there was memory for.
    pub(super) is_index_full: bool,
}

/// A photograph that is put together.
struct Wanted {
    header: ByteOffset,
    /// Units that all of it has.
    total: u32,
    beginning: FirstPiece,
    /// All of it, when it is whole as it lies.
    as_it_lies: Option<ByteRange>,
    /// As far as it is put together.
    path: Assembly,
    /// What it goes on with behind what is gone of it.
    rebuilt: Option<Rebuilt>,
    /// Whether it is whole and has its bytes.
    is_settled: bool,
}

/// Photographs whose data is read with the same tables.
#[derive(Default)]
struct Coding {
    /// Those that are put together, as places in the list of all.
    photographs: Vec<usize>,
    /// The headers of photographs that have it.
    lenders: Vec<HeaderDonor>,
}

/// One thread of the search.
struct Worker<'a, V> {
    view: CachedView<'a, V>,
    scratch: Scratch,
}

/// Puts the photographs together of which `broken` are the beginnings.
///
/// `taken` are the bytes of which it is known what they are. Those of the
/// photographs are added. Each photograph is three steps for the counter.
pub(super) fn put_together<V: Read + Seek + Send>(
    broken: &[BrokenImage],
    views: &mut [V],
    taken: &mut Spans,
    setting: Setting<'_>,
) -> Outcome {
    let mut outcome = Outcome::default();
    let views = views.iter_mut();
    let mut workers: Vec<_> = views
        .map(|view| Worker {
            view: CachedView::new(view, setting.unreadable),
            scratch: Scratch::new(),
        })
        .collect();

    let (mut wanted, codings) = begin(broken, &mut workers, taken, setting, &mut outcome);
    for codings in codings.chunks(CODINGS_AT_ONCE) {
        if setting.counter.must_stop() {
            break;
        }
        search(
            codings,
            &mut wanted,
            &mut workers,
            taken,
            setting,
            &mut outcome,
        );
    }
    // One that nobody could search for to the end is what it was.
    setting.counter.step();
    let left = wanted.iter().enumerate();
    let left = left.filter(|(_, photograph)| {
        !photograph.is_settled
            && photograph.path.is_whole
            && photograph.is_free(&photograph.path, taken)
    });
    let whole = left.map(|(which, _)| which).collect();
    let new = settle(whole, &mut wanted, &mut outcome);
    taken.unite(new);
    wanted.retain(|photograph| !photograph.is_settled);
    outcome.parts = parts_of(wanted, taken);
    // Whoever turned out to have the bytes of one has them.
    let mut grafts = mem::take(&mut outcome.grafts);
    grafts.retain(|graft| graft.extents.iter().all(|&extent| taken.insert(extent)));
    outcome.grafts = grafts;
    outcome
}

/// Where the JPEG that is whole as `image` breaks all the same ([`join::find_break`]).
/// One smaller than `floor` on its long side is not looked at.
pub(super) fn find_break<V: Read + Seek>(
    view: &mut V,
    image: ByteRange,
    volumes: &[Volume],
    floor: u32,
    scratch: &mut Scratch,
) -> Option<BrokenImage> {
    let (grids, end) = (grids(volumes, image.start), image.end_saturating().get());
    let photograph = Photograph::read(view, image.start, end, grids, scratch).ok()??;
    if !meets_min_long_side(Some(photograph.header().dimensions()), floor) {
        return None;
    }
    join::find_break(view, &photograph, end, scratch)
}

/// Follows the first piece of each photograph, and groups them by the coding of
/// their data. In both orders those come first of which the most is there, and
/// those last that are whole as they lie. Behind them come the codings that others have,
/// first the common ones: that of the header that was given and those that cameras use.
fn begin<V: Read + Seek + Send>(
    broken: &[BrokenImage],
    workers: &mut [Worker<'_, V>],
    taken: &Spans,
    setting: Setting<'_>,
    outcome: &mut Outcome,
) -> (Vec<Wanted>, Vec<Coding>) {
    let begun = map_parallel(broken, workers, setting.counter, |worker, broken| {
        let header = broken.start;
        setting.counter.step();
        let Some(photograph) = worker.photograph(header, setting) else {
            // Nobody searches for it either.
            setting.counter.step();
            setting.counter.step();
            return None;
        };
        let Worker { view, scratch } = worker;
        let (beginning, cost) =
            join::follow_first_piece(view, &photograph, taken, setting.end, scratch);
        let mut wanted = Wanted {
            header,
            total: photograph.header().mcu_count(),
            path: Assembly {
                extents: vec![beginning.range],
                mcus: beginning.mcus,
                is_whole: false,
                certainty: f32::MAX,
                possible_continuations: None,
            },
            beginning,
            rebuilt: None,
            as_it_lies: setting.whole.get(&header).copied(),
            is_settled: false,
        };
        wanted.stays_whole(taken);
        let lender = worker.lender(header, setting);
        Some((wanted, photograph.header().coding_key(), lender, cost))
    });

    // Some headers have another one in them, for the same data. The outer one
    // comes first, and has all that the inner one has. But when only the
    // thumbnail of the inner one shows the picture, the outer header broke off in
    // front of that and led into it by chance.
    let mut of_data: BTreeMap<u64, (Wanted, Box<[u8]>)> = BTreeMap::new();
    let mut codings: BTreeMap<Box<[u8]>, Coding> = BTreeMap::new();
    for (photograph, coding, lender, cost) in begun.into_iter().flatten().flatten() {
        let known = codings.entry(coding.clone()).or_default();
        known.lenders.extend(lender);
        // One that breaks off before its first cluster ends was cut short as a file,
        // and has nowhere to go on. What decodes of it is all that is said.
        if photograph.beginning.mcus > 0 {
            outcome.begun.insert(photograph.header);
        }
        outcome.cost.merge(cost);
        let data = photograph.header.get() + photograph.beginning.header_len;
        let is_better = of_data.get(&data).is_none_or(|(outer, _)| {
            photograph.beginning.matches_thumbnail && !outer.beginning.matches_thumbnail
        });
        if is_better {
            of_data.insert(data, (photograph, coding));
        }
    }
    let mut wanted = Vec::with_capacity(of_data.len());
    for (photograph, coding) in of_data.into_values() {
        let coding = codings.entry(coding).or_default();
        coding.photographs.push(wanted.len());
        wanted.push(photograph);
    }
    let lent = map_parallel(
        setting.lenders,
        workers,
        setting.counter,
        |worker, &start| worker.lender(start, setting),
    );
    let not_found = setting
        .given
        .cloned()
        .into_iter()
        .chain(HeaderDonor::typical());
    let scratch = &mut Scratch::new();
    for lender in lent.into_iter().flatten().flatten().chain(not_found) {
        if let Some(header) = lender.header(scratch) {
            let known = codings.entry(header.coding_key()).or_default();
            known.lenders.push(lender);
        }
    }
    let codings = codings.into_values();
    let (mut codings, mut others): (Vec<_>, Vec<_>) =
        codings.partition(|coding| !coding.photographs.is_empty());
    for coding in &mut codings {
        most_first(&mut coding.photographs, &wanted, |which| *which);
    }
    most_first(&mut codings, &wanted, |coding| coding.photographs[0]);
    // A program that makes tables for each image makes them for that alone.
    let is_common =
        |coding: &Coding| (coding.lenders.iter()).any(|donor| donor.start_on_medium().is_none());
    others.retain(|coding| coding.lenders.len() > 1 || is_common(coding));
    others.sort_by_key(|coding| Reverse((is_common(coding), coding.lenders.len())));
    others.truncate(CODINGS_AT_ONCE);
    codings.append(&mut others);
    (wanted, codings)
}

/// Sorts `items` by how much there is of the photograph that each stands for.
/// Those with as much stay in the order of the medium. One that is whole as it
/// lies has nothing to gain in most cases, so it comes behind all others.
fn most_first<T>(items: &mut [T], wanted: &[Wanted], which: impl Fn(&T) -> usize) {
    items.sort_unstable_by_key(|item| {
        let which = which(item);
        let photograph = &wanted[which];
        let units = photograph.beginning.mcus;
        (photograph.as_it_lies.is_some(), Reverse(units), which)
    });
}

/// Puts together the photographs of a few `codings`, for which the medium is
/// read once.
fn search<V: Read + Seek + Send>(
    codings: &[Coding],
    wanted: &mut [Wanted],
    workers: &mut [Worker<'_, V>],
    taken: &mut Spans,
    setting: Setting<'_>,
    outcome: &mut Outcome,
) {
    let counter = setting.counter;
    let scratch = &mut Scratch::new();
    let codings = codings.iter().filter_map(|coding| {
        // Any of them has the header for the data of all.
        Some((coding.lenders.first()?.header(scratch)?, coding))
    });
    let codings: Vec<(JpegHeader, &Coding)> = codings.collect();
    let (index, is_full) = read_index(&codings, workers, taken, setting);
    outcome.is_index_full |= is_full;

    let of_coding = codings.iter().zip(&index);
    let mut open: Vec<(usize, &DecodableRuns)> = of_coding
        .flat_map(|((_, coding), strands)| {
            coding
                .photographs
                .iter()
                .map(move |&which| (which, strands))
        })
        .collect();
    most_first(&mut open, wanted, |(which, _)| *which);
    for round in 0..MAX_ROUNDS {
        let found = map_parallel(&open, workers, counter, |worker, &(which, strands)| {
            if round == 0 {
                counter.step();
            }
            let photograph = worker.photograph(wanted[which].header, setting)?;
            let ground = SearchArea {
                runs: strands,
                taken,
                medium_len: setting.end,
            };
            let Worker { view, scratch } = worker;
            let stop = || counter.must_stop();
            Some(join::assemble(view, &photograph, ground, scratch, &stop))
        });

        let mut whole = Vec::new();
        for (&(which, _), found) in open.iter().zip(found) {
            let Some((path, cost)) = found.flatten() else {
                continue;
            };
            outcome.cost.merge(cost);
            // One that was told to stop was not searched for to the end.
            let Some(path) = path else { continue };
            outcome.attempted += u64::from(round == 0);
            let photograph = &mut wanted[which];
            photograph.path = path;
            photograph.stays_whole(taken);
            if photograph.path.is_whole {
                whole.push(which);
            }
        }
        let new = settle(whole, wanted, outcome);
        open.retain(|(which, _)| wanted[*which].is_open_after(&new));
        taken.unite(new);
        if open.is_empty() || counter.must_stop() {
            break;
        }
    }

    let of_coding = codings.iter().enumerate();
    let mut broken: Vec<(usize, usize)> = of_coding
        .flat_map(|(of, (_, coding))| coding.photographs.iter().map(move |&which| (which, of)))
        .collect();
    most_first(&mut broken, wanted, |(which, _)| *which);
    let known = go_around(broken, &index, wanted, workers, taken, setting, outcome);

    // Data that reads as that of two codings is there for each of them.
    let mut alike: BTreeMap<Box<[u8]>, (&DecodableRuns, Vec<HeaderDonor>)> = BTreeMap::new();
    for ((header, coding), strands) in codings.iter().zip(&index) {
        let (_, lenders) = alike
            .entry(header.coding_key_without_layout())
            .or_insert_with(|| (strands, Vec::new()));
        lenders.extend(coding.lenders.iter().cloned());
    }
    let strays: Vec<(OrphanRun, &[HeaderDonor])> = alike
        .values()
        .flat_map(|(strands, lenders)| {
            let strays = strands.orphans(&known).into_iter();
            strays.map(|stray| (stray, &**lenders))
        })
        .collect();
    show(&strays, workers, setting, outcome);
}

/// Shows the pieces of photographs in `strays`, each with one of the headers beside it.
fn show<V: Read + Seek + Send>(
    strays: &[(OrphanRun, &[HeaderDonor])],
    workers: &mut [Worker<'_, V>],
    setting: Setting<'_>,
    outcome: &mut Outcome,
) {
    let counter = setting.counter;
    let turn = Mutex::new(());
    let shown = map_parallel(strays, workers, counter, |worker, &(stray, lenders)| {
        let Worker { view, scratch } = worker;
        // The last of its pieces is looked at first.
        let Range { start, end } = stray.range.into();
        view.fetch_exclusively(&turn, start.max(end.saturating_sub(STRETCH_BYTES))..end);
        let grids = grids_around(setting.volumes, stray.range.start);
        let orphan = OrphanData {
            run: stray,
            grids: &grids,
        };
        graft::find_pieces(view, orphan, lenders, scratch, &|| counter.must_stop())
    });
    for (grafts, cost) in shown.into_iter().flatten() {
        outcome.cost.merge(cost);
        outcome.grafts.extend(grafts.into_iter().map(|graft| {
            let confidence = if graft.has_own_header {
                Confidence::Rebuilt
            } else {
                Confidence::Grafted
            };
            Finding {
                resume_points: Box::new([graft.resume_point]),
                donated_header: Some(graft.donated_header),
                ..Finding::new(Format::Jpeg, Stage::Reassembly, confidence, [graft.range])
            }
        }));
    }
}

/// Looks for what is left of the `broken` photographs behind what is gone of them,
/// each in the data of its coding, of which it has the place in the `index`.
///
/// Of two that come to the same bytes those are the ones of the photograph that they lie
/// nearest to. The other looks again. Returns what is `taken` then, with what is known of
/// all.
fn go_around<V: Read + Seek + Send>(
    mut broken: Vec<(usize, usize)>,
    index: &[DecodableRuns],
    wanted: &mut [Wanted],
    workers: &mut [Worker<'_, V>],
    taken: &mut Spans,
    setting: Setting<'_>,
    outcome: &mut Outcome,
) -> Spans {
    let counter = setting.counter;
    // What is known of the others is theirs, and of what two claim the one with the
    // surer joins has it.
    let mut surest: Vec<usize> = (0..wanted.len()).collect();
    surest.retain(|which| !wanted[*which].path.is_whole);
    surest.sort_by(|one, other| {
        let [one, other] = [one, other].map(|which| wanted[*which].path.certainty);
        other.total_cmp(&one)
    });
    let mut known = Spans::default();
    for which in surest {
        let photograph = &mut wanted[which];
        photograph.keep_free(taken);
        photograph.keep_free(&known);
        known.extend(photograph.path.extents.iter().copied());
    }
    let endings: Vec<ImageEnds<'_>> = index.iter().map(DecodableRuns::image_ends).collect();
    for round in 0..MAX_ROUNDS {
        let mut claimed = taken.clone();
        claimed.unite(known.clone());
        let strays = index.iter().map(|strands| strands.orphans(&claimed));
        let strays: Vec<Vec<OrphanRun>> = strays.collect();
        let found = map_parallel(&broken, workers, counter, |worker, &(which, of)| {
            if round == 0 {
                counter.step();
            }
            let wanted = &wanted[which];
            if wanted.path.is_whole {
                return None;
            }
            let photograph = worker.photograph(wanted.header, setting)?;
            let Worker { view, scratch } = worker;
            let leftovers = Leftovers {
                image_ends: &endings[of],
                orphans: &strays[of],
                taken: &claimed,
            };
            let first_piece = &wanted.path.extents;
            Some(rebuild::find_remaining_parts(
                view,
                &photograph,
                first_piece,
                leftovers,
                scratch,
            ))
        });
        let mut all = Vec::new();
        for (&(which, _), found) in broken.iter().zip(found) {
            let Some((rebuilt, cost)) = found.flatten() else {
                continue;
            };
            outcome.cost.merge(cost);
            all.extend(rebuilt.map(|rebuilt| (which, rebuilt)));
        }
        all.sort_by_key(|(which, rebuilt)| (rebuilt.gap_len, *which));
        let (mut new, mut refused) = (Spans::default(), HashSet::new());
        for (which, rebuilt) in all {
            if rebuilt.parts.iter().any(|part| new.overlaps(part.range)) {
                refused.insert(which);
            } else {
                new.extend(rebuilt.parts.iter().map(|part| part.range));
                wanted[which].rebuilt = Some(rebuilt);
            }
        }
        taken.unite(new);
        broken.retain(|(which, _)| refused.contains(which));
        if broken.is_empty() || counter.must_stop() {
            break;
        }
    }
    known.unite(taken.clone());
    known
}

impl Wanted {
    /// Lets one that is whole as it lies be that when nothing better came of it,
    /// unless some of it is `taken` by now.
    fn stays_whole(&mut self, taken: &Spans) {
        let Some(image) = self.as_it_lies.filter(|_| !self.path.is_whole) else {
            return;
        };
        let path = Assembly {
            extents: vec![image],
            mcus: self.total,
            is_whole: true,
            // It would not be here if nothing spoke against it.
            certainty: f32::MIN,
            possible_continuations: None,
        };
        if self.is_free(&path, taken) {
            self.path = path;
        }
    }

    /// Whether nobody has any of the bytes that `path` gives it.
    fn is_free(&self, path: &Assembly, taken: &Spans) -> bool {
        free_of(&path.extents, self.beginning.header_len, taken) == path.extents
    }

    /// Leaves it what nobody has of the pieces that were put together, up to the
    /// first byte that is `taken`.
    fn keep_free(&mut self, taken: &Spans) {
        let length = |extents: &[ByteRange]| extents.iter().map(|extent| extent.len).sum::<u64>();
        let free = free_of(&self.path.extents, self.beginning.header_len, taken);
        let (left, held) = (length(&free), length(&self.path.extents));
        if left == held {
            return;
        }
        let units = u128::from(self.path.mcus) * u128::from(left) / u128::from(held);
        self.path.mcus = u32::try_from(units).unwrap_or(self.path.mcus);
        self.path.extents = free;
        // These were found behind all of it.
        self.path.possible_continuations = None;
        self.rebuilt = None;
    }

    /// Whether it can turn out otherwise now that `new` bytes have an owner: some of
    /// its own, or one of two places between which it could not choose.
    fn is_open_after(&self, new: &Spans) -> bool {
        let Assembly {
            extents,
            possible_continuations,
            ..
        } = &self.path;
        let mut places = possible_continuations.iter().flatten();
        let has_changed = extents.iter().any(|&extent| new.overlaps(extent))
            || places.any(|place| new.contains(place.get()));
        !self.is_settled && has_changed
    }
}

/// Gives the photographs that are `whole` their bytes, and returns these. The one
/// with the surest joins comes first, and one that has bytes of those before it
/// stays as it is.
fn settle(mut whole: Vec<usize>, wanted: &mut [Wanted], outcome: &mut Outcome) -> Spans {
    whole.sort_by(|&one, &other| {
        let [a, b] = [one, other].map(|which| wanted[which].path.certainty);
        b.total_cmp(&a).then(one.cmp(&other))
    });
    let mut new = Spans::default();
    for which in whole {
        let photograph = &mut wanted[which];
        let extents = &photograph.path.extents;
        if extents.iter().any(|&extent| new.overlaps(extent)) {
            continue;
        }
        new.extend(extents.iter().copied());
        photograph.is_settled = true;
        if extents.len() == 1 && photograph.as_it_lies.is_some() {
            outcome.as_they_lie.insert(photograph.header);
            continue;
        }
        // One in a single piece did not read the first time.
        let (stage, confidence) = if extents.len() == 1 {
            (Stage::Carve, Confidence::ContiguousCarve)
        } else {
            (Stage::Reassembly, Confidence::Reassembled)
        };
        let whole = Finding::new(Format::Jpeg, stage, confidence, extents.clone());
        outcome.whole.push(whole);
    }
    new
}

/// What is sure of photographs that are not whole, up to the first byte that is
/// `taken`. Of two that come to the same bytes the one with the surer joins has
/// them.
fn parts_of(mut wanted: Vec<Wanted>, taken: &mut Spans) -> Vec<Finding> {
    // The sort is stable, so those that are as sure stay in the order of the medium.
    wanted.sort_by(|one, other| other.path.certainty.total_cmp(&one.path.certainty));
    let mut parts = Vec::new();
    for mut photograph in wanted {
        photograph.keep_free(taken);
        let Wanted {
            total,
            path,
            rebuilt,
            ..
        } = photograph;
        let mut extents = path.extents;
        let behind = rebuilt.iter().flat_map(|rebuilt| &rebuilt.parts);
        let behind: f64 = behind.map(|part| f64::from(part.mcus)).sum();
        let there = f64::from(path.mcus) + behind;
        if there < MIN_PART * f64::from(total) || extents.is_empty() {
            continue;
        }
        taken.extend(extents.iter().copied());
        let (stage, confidence) = match rebuilt {
            Some(_) => (Stage::Reassembly, Confidence::Rebuilt),
            None if extents.len() > 1 => (Stage::Reassembly, Confidence::PartialOrThumbnail),
            None => (Stage::Carve, Confidence::PartialOrThumbnail),
        };
        let mut rests = Vec::new();
        if let Some(Rebuilt {
            first_piece_len: beginning,
            parts,
            ..
        }) = &rebuilt
        {
            extents = first_bytes(&extents, *beginning);
            for part in parts {
                let extent = u32::try_from(extents.len()).unwrap_or(u32::MAX);
                extents.push(part.range);
                rests.push(ResumePoint {
                    extent,
                    ..part.resume_point
                });
            }
        }
        parts.push(Finding {
            possible_continuations: path.possible_continuations,
            resume_points: rests.into(),
            ..Finding::new(Format::Jpeg, stage, confidence, extents)
        });
    }
    parts
}

/// The first `length` bytes in `extents`, or all when they are fewer.
fn first_bytes(extents: &[ByteRange], length: u64) -> Vec<ByteRange> {
    let mut left = length;
    let cut = extents.iter().map(|extent| {
        let len = extent.len.min(left);
        left -= len;
        ByteRange::new(extent.start, len)
    });
    cut.filter(|extent| extent.len > 0).collect()
}

/// What nobody has of the pieces of a photograph, up to the first byte that is
/// `taken`. The first `header_len` bytes are its own.
fn free_of(extents: &[ByteRange], header_len: u64, taken: &Spans) -> Vec<ByteRange> {
    let mut data = extents.to_vec();
    if let Some(first) = data.first_mut() {
        let start = first.start.get().saturating_add(header_len);
        let len = first.len.saturating_sub(header_len);
        *first = ByteRange::new(ByteOffset::new(start), len);
    }
    let mut free = taken.uncovered_prefix(&data);
    if let Some(first) = free.first_mut() {
        *first = ByteRange::new(extents[0].start, first.len + header_len);
    }
    free
}

/// Where a photograph that begins at `start` ends at the latest.
fn limit_of(start: ByteOffset, end: u64) -> u64 {
    end.min(start.get().saturating_add(MAX_IMAGE_BYTES))
}

impl<V: Read + Seek> Worker<'_, V> {
    /// The photograph at `start`, when it reads up to its data and there is a
    /// decoder for that.
    fn photograph(&mut self, start: ByteOffset, setting: Setting<'_>) -> Option<Photograph> {
        let Self { view, scratch } = self;
        let (limit, grids) = (limit_of(start, setting.end), grids(setting.volumes, start));
        Photograph::read(view, start, limit, grids, scratch).ok()?
    }

    /// The header of the photograph at `start`, for the data of others.
    fn lender(&mut self, start: ByteOffset, setting: Setting<'_>) -> Option<HeaderDonor> {
        let Self { view, scratch } = self;
        HeaderDonor::read(view, start, limit_of(start, setting.end), scratch).ok()?
    }
}

/// What the data says that is left, read as that of each of the `codings`, and
/// whether there was more than fits in memory. Of one that no photograph is put
/// together for it is only where its data lies.
fn read_index<V: Read + Seek + Send>(
    codings: &[(JpegHeader, &Coding)],
    workers: &mut [Worker<'_, V>],
    taken: &Spans,
    setting: Setting<'_>,
) -> (Vec<DecodableRuns>, bool) {
    /// Stretches that each thread reads before what they said is counted.
    const AT_ONCE: usize = 8;

    let memory = |strands: &[DecodableRuns]| {
        strands
            .iter()
            .map(DecodableRuns::memory_bytes)
            .sum::<usize>()
    };
    let counter = setting.counter;
    let left = setting.leftovers.iter();
    let stretches = stretches(left.flat_map(|&run| taken.gaps_in(run)));
    let mut index: Vec<DecodableRuns> = codings.iter().map(|_| DecodableRuns::default()).collect();
    let mut held = 0;
    let turn = Mutex::new(());
    for stretches in stretches.chunks(AT_ONCE * workers.len().max(1)) {
        let read = map_parallel(stretches, workers, counter, |worker, stretch| {
            let Worker { view, scratch } = worker;
            view.fetch_exclusively(&turn, stretch.range.clone());
            let mut said: Vec<DecodableRuns> = Vec::with_capacity(codings.len());
            for (header, coding) in codings {
                let room = STRETCH_BYTES.saturating_sub(memory(&said) as u64);
                let mut strands = DecodableRuns::default();
                for run in &stretch.runs {
                    if counter.must_stop() || strands.memory_bytes() as u64 >= room {
                        break;
                    }
                    let limit = taken.next_covered(run.start).min(setting.end);
                    let limit = limit.min(run.end.saturating_add(FOLLOWED_BYTES));
                    // What lies before a place that does not read is kept.
                    let source = ScanSource {
                        src: view,
                        header,
                        limit,
                        scratch,
                    };
                    let _ = strands.read(source, run.clone());
                }
                if coding.photographs.is_empty() {
                    strands.keep_only_ranges();
                }
                strands.shrink_to_fit();
                said.push(strands);
            }
            said
        });
        // In the order of the medium, so that chance has no part in what is left
        // out.
        for said in read.into_iter().flatten() {
            held += memory(&said);
            if held > MAX_INDEX_BYTES {
                return (index, true);
            }
            for (all, more) in index.iter_mut().zip(said) {
                all.append(more);
            }
        }
    }
    (index, false)
}

/// A part of the medium that is read in one go.
#[derive(Debug, PartialEq, Eq)]
struct Stretch {
    range: Range<u64>,
    /// The leftovers in it.
    runs: Vec<Range<u64>>,
}

/// Divides `runs`, which are in the order of the medium, into stretches.
fn stretches(runs: impl Iterator<Item = Range<u64>>) -> Vec<Stretch> {
    let mut stretches: Vec<Stretch> = Vec::new();
    for Range { mut start, end } in runs {
        while start < end {
            let last = stretches.last_mut().filter(|last| {
                let is_near = start - last.range.end <= NEAR_BYTES;
                is_near && start - last.range.start < STRETCH_BYTES
            });
            let from = last.as_ref().map_or(start, |last| last.range.start);
            let until = end.min(from.saturating_add(STRETCH_BYTES));
            let run = start..until;
            if let Some(last) = last {
                last.runs.push(run);
                last.range.end = until;
            } else {
                stretches.push(Stretch {
                    range: run.clone(),
                    runs: Vec::from([run]),
                });
            }
            start = until;
        }
    }
    stretches
}

/// Where the pieces of photographs can lie that nobody has: the blocks of the
/// `surface` that hold the data of a JPEG and are not `taken`, with those next to
/// them.
///
/// The clusters of a volume need not begin where the blocks do, so the first
/// block of a piece and the last one can be half another file's. A flat part of a
/// picture does not look like the data of one, and neither does its end.
pub(super) fn leftovers(surface: &BlockMap, taken: &Spans) -> Vec<ByteRange> {
    const BLOCK: u64 = BLOCK_BYTES as u64;
    /// Bytes between two pieces that pass for a flat part of one.
    const FLAT: u64 = 16 * BLOCK;

    let is_blank = |gap: Range<u64>| {
        let is_before = |run: &ByteRange| run.end_saturating().get() <= gap.start;
        let next = surface.blank.partition_point(is_before);
        let next = surface.blank.get(next);
        next.is_some_and(|run| run.start.get() < gap.end)
    };
    let free = surface.jpeg.iter().flat_map(|&run| taken.gaps_in(run));
    let mut runs: Vec<Range<u64>> = Vec::new();
    // What is left of a block that somebody has a part of is seldom a piece.
    for free in free.filter(|run| run.end - run.start >= BLOCK) {
        match runs.last_mut() {
            Some(last) if free.start - last.end <= FLAT && !is_blank(last.end..free.start) => {
                last.end = free.end;
            }
            _ => runs.push(free),
        }
    }
    let mut end = 0;
    let runs = runs.into_iter().map(|run| {
        let start = run.start.saturating_sub(BLOCK).max(end);
        end = run.end.saturating_add(BLOCK);
        start..end
    });
    runs.flat_map(|run| taken.gaps_in(run))
        .map(range_of)
        .collect()
}

/// `run` as a range of the medium.
pub(super) fn range_of(run: Range<u64>) -> ByteRange {
    ByteRange::new(ByteOffset::new(run.start), run.end - run.start)
}

#[cfg(test)]
#[expect(
    clippy::single_range_in_vec_init,
    reason = "a list of runs can have one, and none of them means its numbers"
)]
mod tests {
    use std::ops::Range;

    use super::{
        Assembly, FirstPiece, NEAR_BYTES, Rebuilt, ResumePoint, STRETCH_BYTES, Wanted, free_of,
        leftovers, most_first, parts_of, range_of, stretches,
    };
    use crate::carve::rebuild::Part;
    use crate::carve::{BLOCK_BYTES, BlockMap};
    use crate::finding::{ByteOffset, ByteRange, Confidence, Finding, Spans, Stage};

    const BLOCK: u64 = BLOCK_BYTES as u64;

    /// Runs of blocks, given by the first and the one behind the last.
    fn blocks(runs: &[Range<u64>]) -> Vec<ByteRange> {
        let runs = runs.iter();
        runs.map(|run| range_of(run.start * BLOCK..run.end * BLOCK))
            .collect()
    }

    #[test]
    fn a_medium_is_read_in_stretches_that_leave_nothing_out() {
        let runs = [
            0..10,
            // As near as a disk goes past, and a little further.
            10 + NEAR_BYTES..20 + NEAR_BYTES,
            21 + 2 * NEAR_BYTES..3 * STRETCH_BYTES,
        ];
        let divided = stretches(runs.iter().cloned());
        for stretch in &divided {
            let Range { start, end } = stretch.range;
            assert!(end - start <= STRETCH_BYTES, "{stretch:?}");
            assert_eq!(Some(start), stretch.runs.first().map(|run| run.start));
            assert_eq!(Some(end), stretch.runs.last().map(|run| run.end));
        }
        assert_eq!(divided[0].runs, runs[..2]);
        let read: Spans = divided
            .into_iter()
            .flat_map(|stretch| stretch.runs)
            .map(range_of)
            .collect();
        assert_eq!(read, runs.into_iter().map(range_of).collect());
        assert_eq!(stretches(std::iter::empty()), []);
    }

    /// The clusters of a file need not begin where the blocks do, and a flat part
    /// of a picture does not look like one.
    #[test]
    fn what_is_left_reaches_into_the_blocks_beside_it() {
        let surface = |jpeg: &[Range<u64>], blank: &[Range<u64>]| {
            let mut surface = BlockMap::default();
            (surface.jpeg, surface.blank) = (blocks(jpeg), blocks(blank));
            surface
        };
        let nobody = Spans::default();
        let left = |surface: &BlockMap| leftovers(surface, &nobody);

        assert_eq!(left(&surface(&[10..12], &[])), blocks(&[9..13]));
        assert_eq!(
            left(&surface(&[0..2], &[])),
            blocks(&[0..3]),
            "nothing is in front"
        );
        assert_eq!(
            left(&surface(&[10..12, 28..30], &[])),
            blocks(&[9..31]),
            "a flat part"
        );
        assert_eq!(
            left(&surface(&[10..12, 29..30], &[])),
            blocks(&[9..13, 28..31])
        );
        assert_eq!(
            left(&surface(&[10..12, 28..30], &[15..16])),
            blocks(&[9..13, 27..31])
        );

        // What somebody has is not left, nor what remains of a block they have a
        // part of.
        let taken: Spans = [range_of(11 * BLOCK..12 * BLOCK + 100)]
            .into_iter()
            .collect();
        let mostly = surface(&[10..13], &[]);
        assert_eq!(leftovers(&mostly, &taken), blocks(&[9..11]));
    }

    /// A photograph of 1,000 units of which the search has put these `pieces`
    /// together, with so many `units` in them.
    fn left(pieces: &[Range<u64>], units: u32, weakest: f32) -> Wanted {
        let extents = blocks(pieces);
        let header = extents[0].start;
        Wanted {
            header,
            total: 1000,
            beginning: FirstPiece {
                range: extents[0],
                header_len: 100,
                mcus: units,
                matches_thumbnail: true,
            },
            path: Assembly {
                extents,
                mcus: units,
                is_whole: false,
                certainty: weakest,
                possible_continuations: Some([80, 90].map(|block| ByteOffset::new(block * BLOCK))),
            },
            rebuilt: None,
            as_it_lies: None,
            is_settled: false,
        }
    }

    /// Whoever has most of a photograph gains most by the rest of it. One that is
    /// whole as it lies has all there is in most cases.
    #[test]
    fn those_with_most_to_gain_are_searched_for_first() {
        let mut wanted = [(300, 0), (500, 10), (1000, 20), (500, 30)]
            .map(|(units, start)| left(&[start..start + 4], units, f32::MAX));
        wanted[2].as_it_lies = Some(wanted[2].path.extents[0]);
        let mut order = [0, 1, 2, 3];
        most_first(&mut order, &wanted, |which| *which);
        assert_eq!(order, [1, 3, 0, 2]);
    }

    /// Another photograph that became whole says something new of one that went on
    /// into its bytes, and of one that could not choose between them and others.
    #[test]
    fn a_photograph_is_looked_at_again_when_what_it_went_by_has_an_owner() {
        let mut photograph = left(&[10..14, 40..44], 500, 31.0);
        let is_open = |photograph: &Wanted, new: Range<u64>| {
            photograph.is_open_after(&blocks(&[new]).into_iter().collect())
        };
        assert!(is_open(&photograph, 43..50));
        assert!(is_open(&photograph, 80..81), "one of the two places");
        assert!(is_open(&photograph, 85..95), "the other");
        assert!(!is_open(&photograph, 14..40), "nothing that it went by");
        assert!(!is_open(&photograph, 81..90));
        photograph.is_settled = true;
        assert!(!is_open(&photograph, 43..50));
    }

    /// Two photographs that are not whole can come to the same bytes. The one
    /// whose joins are surer has them, and the other ends in front of them. So it
    /// no longer says where it may go on behind them.
    #[test]
    fn a_part_has_no_byte_of_one_that_is_surer() {
        let doubtful = left(&[10..14, 40..44], 500, 31.0);
        let sure = left(&[20..24, 40..46], 600, 90.0);
        let taken = &mut Spans::default();
        let parts = parts_of(Vec::from([doubtful, sure]), taken);
        let of = |part: &Finding| {
            (
                part.extents.to_vec(),
                part.stage,
                part.possible_continuations.is_some(),
            )
        };
        let parts: Vec<_> = parts.iter().map(of).collect();
        assert_eq!(
            parts,
            [
                (blocks(&[20..24, 40..46]), Stage::Reassembly, true),
                (blocks(&[10..14]), Stage::Carve, false),
            ]
        );
        assert_eq!(
            *taken,
            blocks(&[10..14, 20..24, 40..46]).into_iter().collect()
        );
    }

    /// Less than a twentieth of a picture is a few rows and grey below.
    #[test]
    fn a_part_that_shows_next_to_nothing_is_none() {
        let count = |units, taken: &[Range<u64>]| {
            let taken = &mut blocks(taken).into_iter().collect();
            parts_of(Vec::from([left(&[10..20], units, f32::MAX)]), taken).len()
        };
        assert_eq!(count(50, &[]), 1);
        assert_eq!(count(49, &[]), 0);
        // What is left of it counts, and not what the search came to.
        assert_eq!(count(100, &[15..30]), 1);
        assert_eq!(count(100, &[14..30]), 0);
    }

    /// What lies behind a hole was found by where the beginning ends. So it is reported
    /// behind that, and not at all when somebody else has some of the beginning.
    #[test]
    fn what_was_found_by_a_beginning_goes_with_it() {
        let parts = |units, taken: &[Range<u64>]| {
            let part = |run: Range<u64>, unit, units| Part {
                range: blocks(&[run])[0],
                resume_point: ResumePoint {
                    extent: 0,
                    mcu_index: unit,
                    skipped_bits: 3,
                    dc_values: [7, 0, 0, 0],
                },
                mcus: units,
            };
            let rebuilt = Rebuilt {
                first_piece_len: 6 * BLOCK,
                gap_len: 18 * BLOCK,
                parts: [part(40..44, 600, 10), part(60..70, 980, 20)].into(),
            };
            let photograph = Wanted {
                rebuilt: Some(rebuilt),
                ..left(&[10..14, 20..24], units, 31.0)
            };
            parts_of(
                Vec::from([photograph]),
                &mut blocks(taken).into_iter().collect(),
            )
        };
        let [part] = &*parts(20, &[]) else {
            panic!("50 units of 1,000 are enough");
        };
        assert_eq!(*part.extents, blocks(&[10..14, 20..22, 40..44, 60..70]));
        assert_eq!(part.confidence, Confidence::Rebuilt);
        let rests = part.resume_points.iter();
        let rests = rests.map(|rest| (rest.extent, rest.mcu_index, rest.skipped_bits));
        assert_eq!(rests.collect::<Vec<_>>(), [(2, 600, 3), (3, 980, 3)]);
        assert_eq!(parts(19, &[]), []);

        let [part] = &*parts(500, &[22..30]) else {
            panic!("the beginning is there");
        };
        assert_eq!(*part.extents, blocks(&[10..14, 20..22]));
        assert_eq!(part.confidence, Confidence::PartialOrThumbnail);
        assert_eq!(*part.resume_points, []);
    }

    #[test]
    fn a_part_ends_where_somebody_else_has_the_next_byte() {
        let pieces = blocks(&[10..12, 20..24]);
        let taken = |run: Range<u64>| -> Spans { blocks(&[run]).into_iter().collect() };
        assert_eq!(free_of(&pieces, 100, &Spans::default()), pieces);
        assert_eq!(
            free_of(&pieces, 100, &taken(22..23)),
            blocks(&[10..12, 20..22])
        );
        // The thumbnail in the header can have been found by itself.
        let thumbnail: Spans = [range_of(10 * BLOCK + 20..10 * BLOCK + 80)]
            .into_iter()
            .collect();
        assert_eq!(free_of(&pieces, 100, &thumbnail), pieces);
        assert_eq!(free_of(&pieces, 100, &taken(10..11)), []);
    }
}
