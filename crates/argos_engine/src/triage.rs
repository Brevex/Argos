//! What a recovered image is, which others it repeats, and where it stands.
//!
//! Three annotations on an artifact already stored, worked out from its pixels
//! and its record. There is no model and no training:
//!
//! - [`decide`] labels it photograph, synthetic asset or ambiguous. A sensor
//!   and a JPEG quantizer leave fine noise over every part of a frame, and in a
//!   drawing the fills are exactly flat and the gradients exactly smooth.
//! - [`perceptual_hash`] reduces it to 64 bits, and copies that were compressed
//!   again, resized or slightly cropped land within [`NEAR_DUPLICATE_DISTANCE`]
//!   of each other.
//! - [`standing`] orders it by the strongest fact recorded about it, so that a
//!   few hundred photographs can be found among hundreds of thousands of
//!   artifacts.
//!
//! A label needs evidence in either direction. An asset has what a photograph
//! hardly ever does: transparency, a tiny palette, long runs of identical
//! pixels. A photograph has that noise over many levels of luminance. What
//! shows neither is [`TriageLabel::Ambiguous`].
//!
//! Nothing here filters, skips or deletes anything (`A-TRIAGE-NOT-VERDICT`).
//! All of it ends in an [`Annotation`], which can only add to the record of an
//! artifact.

use std::collections::HashMap;
use std::str::FromStr;

use serde::de::IntoDeserializer;
use serde::{Deserialize, Serialize};

use crate::finding::{Capture, Digest, PixelImage, composite_over_white, display_as_serialized};

/// What triage concluded an image most likely is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TriageLabel {
    /// A user photograph — what a recovery of personal images is looking for.
    Photograph,
    /// A synthetic asset: icon, sprite, UI chrome, web-cache graphic.
    SyntheticAsset,
    /// Neither signal was strong enough to say. Presented, never hidden.
    Ambiguous,
}

/// What settled a label.
///
/// A property and not a probability: a rule fired or it did not, and which one
/// can be checked against the image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Decision {
    /// Meaningful transparency. Photographs are opaque; alpha is authoring.
    Transparency,
    /// Too few distinct colours and luminance levels for a sensor's output.
    Palette,
    /// Long runs of byte-identical neighbours: flat fills and drawn edges.
    FlatFill,
    /// Fine noise over the whole frame.
    SensorTexture,
    /// No rule fired either way.
    Inconclusive,
}

/// What the rules conclude about one image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TriageScore {
    /// What the image most likely is.
    pub label: TriageLabel,
    /// The property that settled it.
    pub decided_by: Decision,
}

/// What triage adds to the record of one stored artifact. None of it could
/// decide whether the artifact exists, where it lies or how sure it is
/// (`A-TRIAGE-NOT-VERDICT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Annotation {
    /// SHA-256 of the artifact this is about.
    pub sha256: Digest,
    /// Where the artifact stands in a list.
    pub standing: Standing,
    /// How many artifacts of the same size it was found among, itself included,
    /// when it was.
    pub same_size_neighbours: Option<u32>,
    /// The label, when labels were asked for and the image decoded.
    pub score: Option<TriageScore>,
    /// Perceptual hash, on the same terms, when the image is all there and has
    /// enough structure for one.
    pub perceptual_hash: Option<u64>,
    /// The artifact this one is a copy of. Both stay in the manifest, under
    /// that one's label.
    pub near_duplicate_of: Option<Digest>,
}

impl Annotation {
    /// An artifact of which nothing has been said yet.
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

/// Version of the rules, recorded in every manifest they label. It changes with
/// every rule and threshold, because a label can only be reproduced by the
/// rules that gave it (`A-MODEL-PINNED`).
pub const RULES_VERSION: &str = "rules-v2";

/// The label the rules give one image.
#[must_use]
pub fn decide(image: &PixelImage) -> TriageScore {
    apply_rules(&features(image), image.pixel_count())
}

/// Fraction of transparent pixels above which an image is an asset.
///
/// A JPEG has none, and photographs stored as PNG are opaque. The two percent
/// allow for a stray edge. In the corpus every photograph measures zero and
/// every asset with transparency far more.
const MIN_ASSET_TRANSPARENT_FRACTION: f32 = 0.02;

/// Colours up to which a large image may be an asset. Flat design stays under
/// the 256 of a PNG palette even at the size of a wallpaper, and the noise of a
/// photograph alone makes thousands. Never enough by itself, see
/// [`MAX_ASSET_LUMA_LEVELS`].
const MAX_ASSET_COLORS: u32 = 256;

/// Luminance levels under which the palette rule may fire.
///
/// Colours are counted at five bits per channel, so a greyscale image never has
/// more than 32 however rich it is, and by colours alone every black-and-white
/// photograph would be an asset. Luminance is counted at all eight bits, and
/// both counts have to be small.
///
/// No photograph of the validation range has fewer than 59 levels, which leaves
/// a margin on the side where a mistake costs more. Drawings reach 156, and the
/// ones above this limit are for the rule of flat runs.
const MAX_ASSET_LUMA_LEVELS: u32 = 48;

/// Pixels an image needs before the palette rule may fire. In a small one a
/// small palette proves nothing.
const MIN_PALETTE_RULE_PIXELS: u64 = 128 * 128;

/// Fraction of pixels identical to the one beside them above which an image is
/// an asset.
///
/// Fills and drawn edges are exact repeats, while noise disturbs even a flat
/// sky. Over the validation range (`tests/triage.rs`, 200 samples of each kind)
/// the most repetitive photograph reaches 0.144 and the least repetitive asset
/// 0.522. The threshold leans towards the asset, because a photograph taken for
/// a drawing sinks in the list, and a drawing taken for a photograph is one
/// more to look at.
pub const FLAT_RUN_ASSET_FRACTION: f32 = 0.40;

/// Fraction of textured pixels a photograph needs.
///
/// Over the generated range the least textured photograph measures 0.651.
/// Drawings lie between 0.002 and 0.4, except for dithered sprites, which reach
/// 0.94 and are settled by their flat runs before this is asked.
///
/// **On real photographs this threshold is on the wrong side.** Among images
/// recovered from a 1 TB disk of ten years' use, a camera frame of 1920x2560
/// scores 0.442, one of 768x576 0.411 and a cache entry of 256x192 0.292, so
/// originals come out `Ambiguous`; and 611 of 3,000 images of 300 pixels or
/// less came out `Photograph`. The corpus draws its photographs, and drawn
/// noise is not sensor noise. Until this is set against labelled recoveries
/// (`A-EVAL-GATED`), nothing may rest on the label, and nothing does: the size
/// floor decides what is written.
pub const PHOTOGRAPH_MIN_TEXTURE: f32 = 0.60;

/// Fraction of identical neighbours a photograph may have: above the most
/// repetitive one, far below the least repetitive asset (see
/// [`FLAT_RUN_ASSET_FRACTION`]).
pub const PHOTOGRAPH_MAX_FLAT_RUN: f32 = 0.20;

/// Luminance levels a photograph verdict requires.
///
/// Just under the least varied photograph of the validation range, which has
/// 59. It turns away what has the texture of a photograph in a handful of
/// shades, as a dithered drawing does.
const PHOTOGRAPH_MIN_LUMA_LEVELS: u32 = 56;

/// Most pixels sampled per image (`A-BOUNDED-ALLOC`). The figures settle long
/// before it, and a frame of 64 megapixels costs no more than one of a single
/// one.
const MAX_SAMPLES: usize = 1 << 20;

/// Smallest second difference in luma counted as texture. One level is the
/// quantizer's own step. Three is above that, and far below what an eye would
/// call detail.
const MIN_TEXTURE_DIFFERENCE: u32 = 3;

/// Figures of a whole image, from one pass that allocates nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Features {
    /// Fraction of sampled pixels with alpha below opaque.
    pub transparent_fraction: f32,
    /// Distinct sampled RGB values, quantized to five bits per channel.
    pub distinct_colors: u32,
    /// Whether the distinct-color count hit its cap and stopped counting.
    pub palette_saturated: bool,
    /// Distinct levels of 8-bit luminance. A greyscale photograph has most of
    /// them, and flat design a handful.
    pub distinct_luma: u32,
    /// Fraction of sampled pixels byte-identical to their left neighbour.
    pub flat_run_fraction: f32,
    /// Fraction of sampled pixels whose luma is no even step between its two
    /// neighbours in the row: the grain of a sensor. It is the only figure that
    /// speaks for a photograph; the others speak for an asset.
    pub textured_fraction: f32,
    /// Pixels actually sampled.
    pub samples: u64,
}

/// Computes [`Features`] from a bounded number of pixels, evenly spaced.
/// About a millisecond for a frame of 0.3 megapixels (`M-HOTPATH`).
#[must_use]
pub fn features(image: &PixelImage) -> Features {
    let (pixels, width) = (image.pixels(), image.width() as usize);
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

/// Integer BT.601 luma of one RGBA pixel, at full eight-bit resolution.
fn luma(pixel: &[u8]) -> u8 {
    // The weights add up to 256, so this fits a byte.
    let [red, green, blue] = [pixel[0], pixel[1], pixel[2]].map(u32::from);
    u8::try_from((77 * red + 150 * green + 29 * blue) >> 8).unwrap_or(u8::MAX)
}

/// Applies the rules to `features` of an image of `pixel_count` pixels.
///
/// The asset rules come first. A dithered sprite has as much noise as a
/// photograph, and only the flat runs around the dithering tell.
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

/// Grid edge of the hash: 8x8 blocks, one bit each.
const BLOCKS_PER_SIDE: usize = 8;

/// Most bits in which two hashes differ and are still of one picture.
///
/// The literature works at 4% of the hash, which is 2.6 of 64 bits. Copies stay
/// within three, and unrelated images differ in about 32.
pub const NEAR_DUPLICATE_DISTANCE: u32 = 3;

/// Samples each block is reduced from, along each axis: a mean settles long
/// before every pixel is read, and a large image costs what a small one does.
const SAMPLES_PER_BLOCK: usize = 32;

/// Spread of block means under which an image has no structure to hash.
///
/// Each bit compares a block with the median, so every blank image hashes to
/// zero, and a white page, a black frame and a spacer would be copies of each
/// other. Four levels of 256 are less than the noise of any photograph.
const MIN_BLOCK_SPREAD: u64 = 4;

/// The 64-bit blockhash of an image, as it looks over white. `None` when there
/// is not enough light and shade in it to tell it from any blank page.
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

/// Number of differing bits between two hashes.
#[must_use]
pub fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// The distinct pictures seen so far, so that a copy of one can be told: a
/// thumbnail and its original, or a file found in two places. The first one
/// speaks for its group.
#[derive(Debug, Default)]
pub(crate) struct DuplicateGroups {
    /// In the order they were met.
    groups: Vec<DuplicateGroup>,
    /// Positions of the groups by band and its value. Comparing each hash with
    /// every group would be quadratic.
    by_band: HashMap<(u32, u16), Vec<usize>>,
}

/// The artifacts that look alike, of which the first speaks for all.
#[derive(Debug)]
struct DuplicateGroup {
    hash: u64,
    first: Digest,
    score: TriageScore,
}

/// Bands the hash is split into for that. Two hashes that differ in three bits
/// at most agree in one of four bands, so the lookup finds every pair a full
/// search would.
const BANDS: u32 = 4;

/// Bits per band. Sixteen, and it follows from [`BANDS`].
const BAND_BITS: u32 = u64::BITS / BANDS;

/// The value of one band of a hash.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a band has as many bits as u16"
)]
const fn band(hash: u64, index: u32) -> u16 {
    (hash >> (index * BAND_BITS)) as u16
}

impl DuplicateGroups {
    /// Fills in what the pixels of `image` say about the artifact `row` names.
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

    /// The earliest group within the distance of `hash`. The earliest, so that
    /// two runs record the same copies of the same original.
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

/// Smallest long side of a frame that counts as evidence of a photograph:
/// 640x480 was the least consumer cameras took. A smaller one may still be a
/// photograph and is never hidden.
const PHOTOGRAPH_MIN_LONG_SIDE: u32 = 640;

/// What is known about one artifact, as far as order goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Evidence {
    /// Decoded pixel dimensions, or `None` when the picture did not decode.
    pub pixels: Option<(u32, u32)>,
    /// Whether the picture names the camera that took it.
    pub camera_named: bool,
    /// Whether the picture records when it was taken.
    pub dated: bool,
    /// How many artifacts of the same size it was found among, when it was.
    pub same_size_neighbours: Option<u32>,
}

impl Evidence {
    /// The evidence in `capture` and `pixels`. The neighbours are known once
    /// every artifact has been written.
    #[must_use]
    pub fn new(pixels: Option<(u32, u32)>, capture: &Capture) -> Self {
        Self {
            pixels,
            camera_named: capture.make.is_some() || capture.model.is_some(),
            dated: capture.taken.is_some(),
            same_size_neighbours: None,
        }
    }

    /// Long side of the decoded picture, zero when it did not decode.
    fn long_side(self) -> u32 {
        self.pixels.map_or(0, |(width, height)| width.max(height))
    }
}

/// Where an artifact stands, by the strongest fact about it, the weakest first.
///
/// It orders by evidence and not by worth: an [`Standing::Unremarkable`]
/// artifact may be a photograph whose metadata did not survive.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Standing {
    /// Found among a run of the same size, as the entries of a thumbnail cache
    /// are, which a used disk holds most of.
    CacheNeighbour,
    /// Nothing recorded about it suggests a photograph either way.
    #[default]
    Unremarkable,
    /// Its frame is at least `PHOTOGRAPH_MIN_LONG_SIDE` on the long side.
    PhotographSized,
    /// It records when it was taken.
    Dated,
    /// It names the camera that took it, which icons and sprites never do.
    CameraNamed,
}

display_as_serialized!(TriageLabel, Decision, Standing);

/// Reads the name a manifest records, which is how a person asks for one.
impl FromStr for Standing {
    type Err = serde::de::value::Error;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::deserialize(name.into_deserializer())
    }
}

/// Where `evidence` places an artifact.
///
/// The strongest fact wins, except that an entry of a cache is one whatever
/// else it carries, because caches keep the camera of the pictures they show.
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

/// Artifacts of one size in a row that make a cache. Two are a coincidence and
/// a cache has hundreds. A burst from one camera varies in orientation and does
/// not get here.
const MIN_CACHE_ENTRIES: usize = 8;

/// How far apart two entries of one cache may lie, to allow for what is between
/// them and for entries that did not come back.
const MAX_CACHE_GAP_BYTES: u64 = 4 * 1024 * 1024;

/// Tells each stored artifact how many of the same size it was found among,
/// when it was.
///
/// A desktop keeps previews of every picture it has shown in one file, which
/// survives the pictures. Each entry looks like a small photograph, because it
/// is a copy of one. The run gives them away: one size, one after the other.
/// Saying so keeps a report from presenting the preview of a lost photograph as
/// the photograph (`A-CONFIDENCE-HONEST`).
///
/// `stored` holds where each artifact starts and what is known about it, in
/// medium order.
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

    /// The size of the run each entry belongs to, zero for none.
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
        // The shape measured on a real disk: a stretch of one size, packed.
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
        // Far enough away to be another file entirely.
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

    /// What the index stands for: compare against every group, earliest wins.
    fn exhaustive(groups: &[u64], hash: u64) -> Option<usize> {
        groups
            .iter()
            .position(|other| hamming(hash, *other) <= NEAR_DUPLICATE_DISTANCE)
    }

    /// A deterministic spread of hashes, with deliberate near-misses.
    fn hashes(count: usize) -> Vec<u64> {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut out = Vec::with_capacity(count);
        for index in 0..count {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push(match index % 7 {
                // Now and then a hash close to an earlier one: at the limit,
                // one bit inside it and one outside.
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
        // The lookup must not change which artifact speaks for a group.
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
        // The argument in `BANDS` holds only when the bands share no bit and
        // leave none out.
        let hash = 0x0123_4567_89AB_CDEF_u64;
        let rebuilt = (0..BANDS).fold(0_u64, |acc, index| {
            acc | (u64::from(band(hash, index)) << (index * BAND_BITS))
        });
        assert_eq!(rebuilt, hash);
    }

    #[test]
    fn two_hashes_at_the_distance_limit_always_share_a_band() {
        // Every way of spreading three different bits over the sixty-four.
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
