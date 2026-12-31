use std::collections::HashMap;
use std::str::FromStr;

use serde::de::IntoDeserializer;
use serde::{Deserialize, Serialize};

use crate::finding::{Capture, Digest, PixelImage, composite_over_white, display_as_serialized};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TriageLabel {
    Photograph,
    SyntheticAsset,
    Ambiguous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Decision {
    Transparency,
    Palette,
    FlatFill,
    SensorTexture,
    Inconclusive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TriageScore {
    pub label: TriageLabel,
    pub decided_by: Decision,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Annotation {
    pub sha256: Digest,
    pub standing: Standing,
    pub same_size_neighbours: Option<u32>,
    pub score: Option<TriageScore>,
    pub perceptual_hash: Option<u64>,
    pub near_duplicate_of: Option<Digest>,
}

impl Annotation {
    pub(crate) fn new(sha256: Digest) -> Self {
        Self {
            sha256,
            standing: Standing::default(),
            same_size_neighbours: None,
            score: None,
            perceptual_hash: None,
            near_duplicate_of: None,
        }
    }
}

pub const RULES_VERSION: &str = "rules-v2";

#[must_use]
pub fn decide(image: &PixelImage) -> TriageScore {
    apply_rules(&features(image), image.pixel_count())
}

pub const FLAT_RUN_ASSET_FRACTION: f32 = 0.40;
const MIN_ASSET_TRANSPARENT_FRACTION: f32 = 0.02;
const MAX_ASSET_COLORS: u32 = 256;
const MAX_ASSET_LUMA_LEVELS: u32 = 48;
const MIN_PALETTE_RULE_PIXELS: u64 = 128 * 128;

pub const PHOTOGRAPH_MIN_TEXTURE: f32 = 0.60;
pub const PHOTOGRAPH_MAX_FLAT_RUN: f32 = 0.20;
const PHOTOGRAPH_MIN_LUMA_LEVELS: u32 = 56;

const MAX_SAMPLES: usize = 1 << 20;
const MIN_TEXTURE_DIFFERENCE: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Features {
    pub transparent_fraction: f32,
    pub distinct_colors: u32,
    pub palette_saturated: bool,
    pub distinct_luma: u32,
    pub flat_run_fraction: f32,
    pub textured_fraction: f32,
    pub samples: u64,
}

#[must_use]
pub fn features(image: &PixelImage) -> Features {
    let pixels = image.pixels();
    let width = image.width() as usize;
    let mut colors = DistinctValues::<{ DISTINCT_COLORS / 64 }>::default();
    let mut luma_levels = DistinctValues::<{ 256 / 64 }>::default();
    let mut transparent = Tally::default();
    let mut flat = Tally::default();
    let mut textured = Tally::default();
    for index in (0..pixels.len()).step_by(pixels.len().div_ceil(MAX_SAMPLES).max(1)) {
        let pixel = pixels[index];
        transparent.count(pixel[3] != u8::MAX);
        colors.insert(five_bit_color(pixel));
        luma_levels.insert(luma(&pixel).into());

        let column = index % width;
        if column > 0 {
            let left = pixels[index - 1];
            flat.count(left == pixel);
            if column + 1 < width {
                let right = pixels[index + 1];
                let [left, middle, right] =
                    [left, pixel, right].map(|pixel| i32::from(luma(&pixel)));
                let second_difference = 2 * middle - left - right;
                textured.count(second_difference.unsigned_abs() >= MIN_TEXTURE_DIFFERENCE);
            }
        }
    }
    Features {
        transparent_fraction: transparent.fraction(),
        distinct_colors: colors.count,
        palette_saturated: colors.count as usize >= DISTINCT_COLORS,
        distinct_luma: luma_levels.count,
        flat_run_fraction: flat.fraction(),
        textured_fraction: textured.fraction(),
        samples: transparent.total,
    }
}

const DISTINCT_COLORS: usize = 1 << 15;

struct DistinctValues<const WORDS: usize> {
    seen: [u64; WORDS],
    count: u32,
}

impl<const WORDS: usize> Default for DistinctValues<WORDS> {
    fn default() -> Self {
        Self {
            seen: [0; WORDS],
            count: 0,
        }
    }
}

impl<const WORDS: usize> DistinctValues<WORDS> {
    fn insert(&mut self, value: usize) {
        let (word, bit) = (&mut self.seen[value / 64], 1 << (value % 64));
        if *word & bit == 0 {
            *word |= bit;
            self.count += 1;
        }
    }
}

#[derive(Default)]
struct Tally {
    hits: u64,
    total: u64,
}

impl Tally {
    fn count(&mut self, is_hit: bool) {
        self.hits += u64::from(is_hit);
        self.total += 1;
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "fractions over sample counts need no more than f32 precision"
    )]
    fn fraction(&self) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        self.hits as f32 / self.total as f32
    }
}

fn five_bit_color([red, green, blue, _]: [u8; 4]) -> usize {
    let [red, green, blue] = [red, green, blue].map(|channel| usize::from(channel >> 3));
    red << 10 | green << 5 | blue
}

fn luma(pixel: &[u8]) -> u8 {
    let [red, green, blue] = [pixel[0], pixel[1], pixel[2]].map(u32::from);
    u8::try_from((77 * red + 150 * green + 29 * blue) >> 8).unwrap_or(u8::MAX)
}

fn apply_rules(features: &Features, pixel_count: u64) -> TriageScore {
    let has_small_palette = pixel_count >= MIN_PALETTE_RULE_PIXELS
        && !features.palette_saturated
        && features.distinct_colors <= MAX_ASSET_COLORS
        && features.distinct_luma <= MAX_ASSET_LUMA_LEVELS;
    let has_sensor_texture = features.textured_fraction >= PHOTOGRAPH_MIN_TEXTURE
        && features.flat_run_fraction <= PHOTOGRAPH_MAX_FLAT_RUN
        && features.distinct_luma >= PHOTOGRAPH_MIN_LUMA_LEVELS;
    let (label, decided_by) = if features.transparent_fraction > MIN_ASSET_TRANSPARENT_FRACTION {
        (TriageLabel::SyntheticAsset, Decision::Transparency)
    } else if has_small_palette {
        (TriageLabel::SyntheticAsset, Decision::Palette)
    } else if features.flat_run_fraction > FLAT_RUN_ASSET_FRACTION {
        (TriageLabel::SyntheticAsset, Decision::FlatFill)
    } else if has_sensor_texture {
        (TriageLabel::Photograph, Decision::SensorTexture)
    } else {
        (TriageLabel::Ambiguous, Decision::Inconclusive)
    };
    TriageScore { label, decided_by }
}

pub const NEAR_DUPLICATE_DISTANCE: u32 = 3;
const BLOCKS_PER_SIDE: usize = 8;
const SAMPLES_PER_BLOCK: usize = 32;
const MIN_BLOCK_SPREAD: u64 = 4;

#[must_use]
pub fn perceptual_hash(image: &PixelImage) -> Option<u64> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let stride = |len: usize| len.div_ceil(BLOCKS_PER_SIDE * SAMPLES_PER_BLOCK).max(1);
    let mut blocks = [(0_u64, 0_u64); BLOCKS_PER_SIDE * BLOCKS_PER_SIDE];
    for y in (0..height).step_by(stride(height)) {
        let row = &image.pixels()[y * width..][..width];
        let first_block = y * BLOCKS_PER_SIDE / height * BLOCKS_PER_SIDE;
        for x in (0..width).step_by(stride(width)) {
            let (sum, count) = &mut blocks[first_block + x * BLOCKS_PER_SIDE / width];
            *sum += u64::from(luma(&composite_over_white(row[x])));
            *count += 1;
        }
    }

    let means = blocks.map(|(sum, count)| sum / count.max(1));
    let mut sorted = means;
    sorted.sort_unstable();
    let [darkest, .., lightest] = sorted;
    if lightest - darkest < MIN_BLOCK_SPREAD {
        return None;
    }
    let median = sorted[sorted.len() / 2];
    let bits = means.iter().enumerate();
    Some(bits.fold(0, |hash, (bit, mean)| {
        hash | u64::from(*mean > median) << bit
    }))
}

#[must_use]
pub fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

#[derive(Debug, Default)]
pub(crate) struct DuplicateGroups {
    groups: Vec<DuplicateGroup>,
    by_band: HashMap<(u32, u16), Vec<usize>>,
}

#[derive(Debug)]
struct DuplicateGroup {
    hash: u64,
    first: Digest,
    score: TriageScore,
}

const BANDS: u32 = 4;
const BAND_BITS: u32 = u64::BITS / BANDS;

#[expect(
    clippy::cast_possible_truncation,
    reason = "a band has as many bits as u16"
)]
const fn band(hash: u64, index: u32) -> u16 {
    (hash >> (index * BAND_BITS)) as u16
}

impl DuplicateGroups {
    pub(crate) fn annotate(&mut self, annotation: &mut Annotation, image: &PixelImage) {
        annotation.perceptual_hash = perceptual_hash(image);
        let known = annotation
            .perceptual_hash
            .and_then(|hash| self.find_group(hash));
        if let Some(position) = known {
            let group = &self.groups[position];
            annotation.near_duplicate_of = Some(group.first);
            annotation.score = Some(group.score);
            return;
        }
        let score = decide(image);
        annotation.score = Some(score);
        if let Some(hash) = annotation.perceptual_hash {
            self.insert(hash, annotation.sha256, score);
        }
    }

    fn find_group(&self, hash: u64) -> Option<usize> {
        (0..BANDS)
            .filter_map(|index| self.by_band.get(&(index, band(hash, index))))
            .filter_map(|positions| {
                let is_near =
                    |at: usize| hamming(hash, self.groups[at].hash) <= NEAR_DUPLICATE_DISTANCE;
                positions.iter().copied().find(|&at| is_near(at))
            })
            .min()
    }

    fn insert(&mut self, hash: u64, first: Digest, score: TriageScore) {
        let position = self.groups.len();
        self.groups.push(DuplicateGroup { hash, first, score });
        for index in 0..BANDS {
            let positions = self.by_band.entry((index, band(hash, index)));
            positions.or_default().push(position);
        }
    }
}

const PHOTOGRAPH_MIN_LONG_SIDE: u32 = 640;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Evidence {
    pub pixels: Option<(u32, u32)>,
    pub camera_named: bool,
    pub dated: bool,
    pub same_size_neighbours: Option<u32>,
}

impl Evidence {
    #[must_use]
    pub fn new(pixels: Option<(u32, u32)>, capture: &Capture) -> Self {
        Self {
            pixels,
            camera_named: capture.make.is_some() || capture.model.is_some(),
            dated: capture.taken.is_some(),
            same_size_neighbours: None,
        }
    }

    fn long_side(self) -> u32 {
        self.pixels.map_or(0, |(width, height)| width.max(height))
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Standing {
    CacheNeighbour,
    #[default]
    Unremarkable,
    PhotographSized,
    Dated,
    CameraNamed,
}

display_as_serialized!(TriageLabel, Decision, Standing);

impl FromStr for Standing {
    type Err = serde::de::value::Error;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::deserialize(name.into_deserializer())
    }
}

#[must_use]
pub fn standing(evidence: &Evidence) -> Standing {
    if evidence.same_size_neighbours.is_some() {
        return Standing::CacheNeighbour;
    }
    if evidence.camera_named {
        return Standing::CameraNamed;
    }
    if evidence.dated {
        return Standing::Dated;
    }
    if evidence.long_side() >= PHOTOGRAPH_MIN_LONG_SIDE {
        return Standing::PhotographSized;
    }
    Standing::Unremarkable
}

const MIN_CACHE_ENTRIES: usize = 8;
const MAX_CACHE_GAP_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) fn count_neighbours(stored: &mut [(u64, Evidence)]) {
    let same_run = |(before, a): &(u64, Evidence), (after, b): &(u64, Evidence)| {
        a.pixels.is_some()
            && a.pixels == b.pixels
            && after.saturating_sub(*before) <= MAX_CACHE_GAP_BYTES
    };
    for run in stored.chunk_by_mut(same_run) {
        if run.len() >= MIN_CACHE_ENTRIES {
            let neighbours = u32::try_from(run.len()).unwrap_or(u32::MAX);
            for (_, evidence) in run {
                evidence.same_size_neighbours = Some(neighbours);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BAND_BITS, BANDS, Decision, DuplicateGroups, Evidence, MIN_CACHE_ENTRIES,
        NEAR_DUPLICATE_DISTANCE, TriageLabel, TriageScore, band, count_neighbours, hamming,
    };
    use crate::finding::Digest;

    fn entry(offset: u64, pixels: Option<(u32, u32)>) -> (u64, Evidence) {
        let evidence = Evidence {
            pixels,
            ..Evidence::default()
        };
        (offset, evidence)
    }

    fn runs(entries: &[(u64, Evidence)]) -> Vec<u32> {
        let mut entries = entries.to_vec();
        count_neighbours(&mut entries);
        entries
            .iter()
            .map(|(_, evidence)| evidence.same_size_neighbours.unwrap_or(0))
            .collect()
    }

    #[test]
    fn a_run_of_identical_sizes_is_named_with_its_length() {
        let entries: Vec<_> = (0..40)
            .map(|index| entry(1_000_000 + index * 8_000, Some((256, 192))))
            .collect();
        assert_eq!(
            runs(&entries),
            vec![40; 40],
            "every entry of the run is named"
        );
    }

    #[test]
    fn a_handful_of_one_size_is_not_a_cache() {
        let entries: Vec<_> = (0..MIN_CACHE_ENTRIES as u64 - 1)
            .map(|index| entry(index * 5_000, Some((640, 480))))
            .collect();
        assert!(
            runs(&entries).iter().all(|&neighbours| neighbours == 0),
            "a few photographs of one size are a coincidence, not a cache"
        );
    }

    #[test]
    fn photographs_between_two_caches_are_left_alone() {
        let mut entries: Vec<_> = (0..12)
            .map(|index| entry(index * 4_000, Some((258, 258))))
            .collect();
        entries.push(entry(60_000, Some((4128, 3096))));
        entries.extend((0..10).map(|index| entry(80_000 + index * 4_000, Some((258, 258)))));

        let found = runs(&entries);
        assert_eq!(
            found[12], 0,
            "the camera frame between two caches is not part of either"
        );
        assert!(found[..12].iter().all(|&run| run == 12));
        assert!(found[13..].iter().all(|&run| run == 10));
    }

    #[test]
    fn a_distant_neighbour_starts_a_new_run() {
        let mut entries: Vec<_> = (0..10)
            .map(|index| entry(index * 1_000, Some((96, 96))))
            .collect();
        entries
            .extend((0..3).map(|index| entry(500 * 1024 * 1024 + index * 1_000, Some((96, 96)))));
        let found = runs(&entries);
        assert!(found[..10].iter().all(|&run| run == 10));
        assert_eq!(
            &found[10..],
            [0, 0, 0],
            "the three on their own are not a run: {found:?}"
        );
    }

    #[test]
    fn an_artifact_that_did_not_decode_belongs_to_no_run() {
        let mut entries: Vec<_> = (0..10)
            .map(|index| entry(index * 1_000, Some((64, 64))))
            .collect();
        entries.insert(5, entry(4_500, None));
        assert_eq!(
            runs(&entries)[5],
            0,
            "a size nobody measured cannot match a size"
        );
    }

    fn exhaustive(groups: &[u64], hash: u64) -> Option<usize> {
        groups
            .iter()
            .position(|other| hamming(hash, *other) <= NEAR_DUPLICATE_DISTANCE)
    }

    fn hashes(count: usize) -> Vec<u64> {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut out = Vec::with_capacity(count);
        for index in 0..count {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push(match index % 7 {
                1 if !out.is_empty() => out[index / 7] ^ 0b111,
                2 if !out.is_empty() => out[index / 7] ^ 0b1,
                3 if !out.is_empty() => out[index / 7] ^ 0b1111,
                _ => state,
            });
        }
        out
    }

    #[test]
    fn the_banded_lookup_finds_exactly_what_comparing_against_everything_found() {
        let mut groups = DuplicateGroups::default();
        let mut mirror: Vec<u64> = Vec::new();
        let score = TriageScore {
            label: TriageLabel::Ambiguous,
            decided_by: Decision::Inconclusive,
        };

        for (at, hash) in hashes(4000).into_iter().enumerate() {
            let indexed = groups.find_group(hash);
            let scanned = exhaustive(&mirror, hash);
            assert_eq!(
                indexed, scanned,
                "the index and the exhaustive scan disagreed at {at} on {hash:#018x}"
            );
            if indexed.is_none() {
                groups.insert(hash, Digest::new([0; Digest::LEN]), score);
                mirror.push(hash);
            }
        }
        assert!(
            mirror.len() > 1000,
            "a test whose hashes all collapse into one group proves nothing"
        );
    }

    #[test]
    fn every_band_of_a_hash_is_a_distinct_slice_of_it() {
        let hash = 0x0123_4567_89AB_CDEF_u64;
        let rebuilt = (0..BANDS).fold(0_u64, |acc, index| {
            acc | (u64::from(band(hash, index)) << (index * BAND_BITS))
        });
        assert_eq!(rebuilt, hash);
    }

    #[test]
    fn two_hashes_at_the_distance_limit_always_share_a_band() {
        for a in 0..u64::BITS {
            for b in 0..u64::BITS {
                for c in 0..u64::BITS {
                    let other = (1 << a) | (1 << b) | (1 << c);
                    assert!(hamming(0, other) <= NEAR_DUPLICATE_DISTANCE);
                    assert!(
                        (0..BANDS).any(|index| band(0, index) == band(other, index)),
                        "bits {a},{b},{c} spoiled every band"
                    );
                }
            }
        }
    }
}
