//! Telling where volumes began that nothing on the medium shows any more.
//!
//! What a volume leaves behind counts clusters. When the thing itself is found
//! that is said to be in one of them, it shows where the first cluster lay. All
//! that one volume left shows the same place, and what was taken for something
//! else any other.

use std::collections::HashSet;

use crate::finding::ByteOffset;
use crate::fs::Layout;

/// Most volumes that are looked for, and most layouts a record is tried in
/// (`A-BOUNDED-ALLOC`). A disk that was in use for years has had few.
pub(super) const MAX_LAYOUTS: usize = 64;

/// One in how many media chance may show a volume that never was.
const ONE_IN: u128 = 1000;

/// How many of the beginnings on either side of one tell how close to each other
/// chance has put them there. Fewer would tell it less well, and more would take
/// in places where they lie further apart.
const MAX_NEAR: usize = 16;

/// What one witness says of its volume, if the thing at `at` is what it means.
#[derive(Clone, Copy, Debug)]
pub(super) struct Vote {
    pub(super) layout: Layout,
    pub(super) at: ByteOffset,
    /// Which of the witnesses it is.
    pub(super) witness: usize,
}

/// The layouts that more of `votes` agree on than chance would have it, each
/// with its votes, and the one with most first.
pub(super) fn elect(mut votes: Vec<Vote>) -> Vec<Vec<Vote>> {
    votes.sort_unstable_by_key(|vote| {
        let Layout {
            start,
            cluster_bytes,
        } = vote.layout;
        (cluster_bytes, start, vote.at, vote.witness)
    });
    // Of two copies of a witness only one counts.
    votes.dedup_by_key(|vote| (vote.layout, vote.at));
    let mut elected = Vec::new();
    while elected.len() < MAX_LAYOUTS
        && let Some(most) = most_agreed(&votes)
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
/// explain. `votes` are in the order of [`elect`].
fn most_agreed(votes: &[Vote]) -> Option<Vec<Vote>> {
    let is_of_size = |one: &Vote, other: &Vote| {
        let size = |vote: &Vote| vote.layout.cluster_bytes;
        size(one) == size(other)
    };
    let is_agreed = |one: &Vote, other: &Vote| one.layout == other.layout;
    let beginnings = votes.chunk_by(is_agreed).count();
    let mut most: Option<&[Vote]> = None;
    for votes in votes.chunk_by(is_of_size) {
        let agreed: Vec<&[Vote]> = votes.chunk_by(is_agreed).collect();
        for (index, votes) in agreed.iter().enumerate() {
            let is_more = most.is_none_or(|most| votes.len() > most.len());
            if is_more && !is_chance(&agreed, index, beginnings) {
                most = Some(votes);
            }
        }
    }
    most.map(<[Vote]>::to_vec)
}

/// Whether chance can have made the votes at `index` agree, on one of [`ONE_IN`]
/// media. `agreed` are the votes for each layout with clusters of one size, by
/// where the volume began, and there are `beginnings` with clusters of any.
///
/// What is taken for something else shows a beginning anywhere. One that has some
/// votes by chance has one more as often as there are such beginnings to a
/// cluster. They are not everywhere as close to each other: small images lie
/// together, and copies of one picture at equal distances. So what counts is how
/// close they are around this one.
fn is_chance(agreed: &[&[Vote]], index: usize, beginnings: usize) -> bool {
    let layout = |index: usize| agreed[index][0].layout;
    let first = index.saturating_sub(MAX_NEAR);
    let last = (index + MAX_NEAR).min(agreed.len() - 1);
    let near = (last - first) as u128;
    let bytes = layout(last).start.get() - layout(first).start.get();
    let clusters = u128::from(bytes / layout(index).cluster_bytes).max(1);
    // Each vote more at least halves the number, or none would say anything.
    if near * 2 > clusters {
        return true;
    }
    let mut by_chance = beginnings as u128 * ONE_IN;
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
    use super::{Layout, Vote, elect};
    use crate::finding::ByteOffset;
    use crate::fixture::images::Noise;

    const CLUSTER: u64 = 4096;

    /// The vote of a file for the volume that began at a cluster of the medium.
    /// Every file has an image of its own.
    fn vote(began_at: usize, witness: usize) -> Vote {
        Vote {
            layout: Layout {
                start: ByteOffset::new(began_at as u64 * CLUSTER),
                cluster_bytes: CLUSTER,
            },
            at: ByteOffset::new(witness as u64 * CLUSTER),
            witness,
        }
    }

    /// Votes that say nothing: the small images of a browser. Nine in ten lie
    /// together, so that what they show does as well, and the others anywhere on
    /// a terabyte.
    fn chance(noise: &mut Noise, count: usize) -> Vec<Vote> {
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
                !elect(votes).is_empty()
            };
            (1..100).find(agreed)
        };

        assert_eq!(needed(0, 1), Some(2));
        assert_eq!(needed(100, 1), Some(4));
        assert_eq!(needed(100, 17), Some(5));
        assert_eq!(needed(100_000, 1), Some(6));
    }
}
