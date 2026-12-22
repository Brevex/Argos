//! What a recovered image is, which others it repeats, and where it stands.
//!
//! Three annotations on an artifact already persisted, all arithmetic over its
//! own pixels and records. There is no model, no weights and no inference:
//!
//! - [`decide`] labels it photograph, synthetic asset or ambiguous. What
//!   separates the first two is physical rather than semantic: a sensor and a
//!   JPEG quantizer leave a high-frequency floor over every part of a frame,
//!   and drawn art does not, because a designer's fill is exactly flat and a
//!   designer's gradient is exactly smooth.
//! - [`perceptual_hash`] reduces it to a 64-bit blockhash, and copies that were
//!   recompressed, resized or slightly cropped land within
//!   [`NEAR_DUPLICATE_DISTANCE`] of each other.
//! - [`standing`] orders it by the strongest fact recorded about it, so that a
//!   few hundred photographs can be found among hundreds of thousands of
//!   artifacts.
//!
//! The two directions of the label are not symmetric. An *asset* rule fires on
//! what a photograph essentially cannot produce: meaningful transparency, a
//! palette a sensor could not emit, long runs of byte-identical neighbours. A
//! *photograph* needs positive evidence, that high-frequency floor over a rich
//! set of luminance levels, because absence is not evidence. Whatever satisfies
//! neither is [`TriageLabel::Ambiguous`], reported and never treated as an
//! asset.
//!
//! Nothing here filters, skips or deletes anything (A-TRIAGE-NOT-VERDICT): all
//! of it ends in an [`Annotation`], which names an artifact that is already
//! stored and can only add to its record.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use serde::de::IntoDeserializer;
use serde::{Deserialize, Serialize};

use crate::finding::{Capture, Digest, PixelImage, over_white};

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

impl fmt::Display for TriageLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// What settled a label.
///
/// Named rather than scored. A deterministic rule either fired or it did not,
/// and attaching a probability to that would be a number with nothing behind
/// it. What an examiner can act on is *which* property decided, because that
/// is checkable against the image in front of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Decision {
    /// Meaningful transparency. Photographs are opaque; alpha is authoring.
    Transparency,
    /// Too few distinct colours and luminance levels for a sensor's output.
    Palette,
    /// Long runs of byte-identical neighbours: flat fills and drawn edges.
    FlatFill,
    /// A high-frequency floor over the whole frame, which is what a sensor and
    /// a quantizer leave behind and drawn art does not.
    SensorTexture,
    /// No rule fired either way.
    Inconclusive,
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// What the rules conclude about one image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TriageScore {
    /// What the image most likely is.
    pub label: TriageLabel,
    /// The property that settled it.
    pub decided_by: Decision,
}

/// What triage adds to the record of one stored artifact.
///
/// The only thing that comes out of here, and it carries nothing an artifact's
/// existence, extents or confidence could be decided by
/// (A-TRIAGE-NOT-VERDICT).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Annotation {
    /// SHA-256 of the artifact this is about.
    pub sha256: Digest,
    /// Where the artifact stands in a list.
    pub standing: Standing,
    /// How many same-sized neighbours it was found among, itself included,
    /// when it was found among a run of them.
    pub same_size_neighbours: Option<u32>,
    /// The label, when labels were asked for and the image decoded.
    pub score: Option<TriageScore>,
    /// Perceptual hash of the image, on the same terms, when it has enough
    /// structure for one.
    pub perceptual_hash: Option<u64>,
    /// The artifact this one is a near-duplicate of. Both stay in the
    /// manifest, under that one's label.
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

/// Version of the decision procedure, recorded in every manifest it labels.
///
/// Bumped whenever a rule or a threshold changes, because a label is only
/// reproducible against the procedure that produced it (A-MODEL-PINNED).
pub const RULES_VERSION: &str = "rules-v1";

/// The label the rules give one image.
///
/// Holds no state between images and cannot fail, which is why it is cheap
/// enough to run over every artifact of a whole-disk recovery.
#[must_use]
pub fn decide(image: &PixelImage) -> TriageScore {
    screen(&features(image), image.pixel_count())
}

/// Fraction of non-opaque pixels above which an image is called an asset.
///
/// JPEG has no alpha channel at all, and photographs stored as PNG are opaque
/// scans or screenshots; transparency is an authoring feature. The 2% floor
/// tolerates a decoder emitting a stray translucent edge without letting a
/// mostly-transparent icon through. On the eval corpus every photograph
/// measures 0% and every alpha-using asset measures far above 2%.
const TRANSPARENT_ASSET_FRACTION: f32 = 0.02;

/// Distinct-color ceiling under which a large image may be called an asset.
///
/// A 256-entry palette is the historical PNG-8 authoring limit, and flat
/// design stays well under it even at wallpaper resolutions, while a
/// photograph's noise floor alone produces thousands of distinct colors.
///
/// Never sufficient on its own — see [`PALETTE_LUMA_ASSET_MAX`].
const PALETTE_ASSET_MAX: u32 = 256;

/// Distinct-luminance ceiling the palette rule additionally requires.
///
/// The colour count is quantized to five bits per channel, so a *greyscale*
/// image can never exceed 32 distinct colours however rich it is — which
/// would make every black-and-white photograph fail the colour test by
/// construction, and a monochrome photograph is exactly the kind of evidence
/// that must not be short-circuited away from the model. Distinct 8-bit luma
/// levels are counted unquantized alongside it, and both have to be small
/// before the rule fires.
///
/// Measured over the eval corpus: the least varied photograph of any slice,
/// greyscale included, uses 71 distinct luma levels; the most varied
/// synthetic asset uses 47. The threshold sits in that gap, nearer the asset
/// side, because the two errors do not cost the same: labelling a photograph
/// an asset pushes it down the ordering an examiner reads, while labelling an
/// asset a photograph only leaves it in the pile.
const PALETTE_LUMA_ASSET_MAX: u32 = 48;

/// Pixels an image needs before the palette rule may fire.
///
/// In a small image a small palette is not evidence — a 48x48 icon and a
/// 48x48 photo crop can both fit hundreds of colors — so the rule only speaks
/// when the image is large enough that a photograph would be forced into
/// thousands of distinct values.
const PALETTE_RULE_MIN_PIXELS: u64 = 128 * 128;

/// Fraction of horizontally byte-identical neighbour pixels above which an
/// image is called an asset.
///
/// Flat fills and drawn edges are made of exact repeats; sensor noise and JPEG
/// ringing perturb even a photograph's flat sky. Measured over the validation
/// range (`tests/thresholds.rs`, 1400 samples): the most repetitive photograph
/// of any slice reaches 0.144, the least repetitive synthetic asset 0.522.
///
/// The threshold sits in that gap and deliberately nearer the asset side. It
/// is the asset label that a run may act on by leaving an artifact unwritten,
/// so calling a photograph an asset costs evidence while missing an asset
/// costs a file on disk. When the two errors are that unequal, the threshold
/// belongs on the expensive one's side.
pub const FLAT_RUN_ASSET_FRACTION: f32 = 0.40;

/// Fraction of textured pixels a photograph verdict requires.
///
/// The positive evidence, and the only rule here that points at *photograph*.
/// Over the generated validation corpus the least textured photograph of any
/// slice measures 0.651; drawn art sits at 0.002 to 0.09 except for dithered
/// sprites, which reach 0.94 — and those are settled as assets by their flat
/// runs before this is consulted.
///
/// **This threshold is not calibrated against real media, and against real
/// media it is on the wrong side.** Measured over images recovered from a 1 TB
/// disk of ten years' use: a 1920x2560 camera frame scores 0.442, a 768x576
/// one 0.411, a 256x192 cache entry 0.292 — so the rule calls camera
/// originals `Ambiguous`, and in the same run 611 of 3,000 sampled images of
/// 300 pixels or less were called `Photograph`. The corpus in
/// `crate::fixture` draws its photographs; drawn noise is not sensor noise,
/// and the gap the generated numbers describe does not exist in the world
/// (`A-EVAL-GATED`).
///
/// Until it is recalibrated against a labelled corpus of real recoveries, no
/// decision may rest on the label this produces. Nothing in the engine does:
/// what is written is decided by the size floor a scan is given, and this only
/// orders and labels (`A-TRIAGE-NOT-VERDICT`).
pub const PHOTOGRAPH_MIN_TEXTURE: f32 = 0.60;

/// Fraction of byte-identical neighbours a photograph verdict tolerates.
///
/// The same measurement as [`FLAT_RUN_ASSET_FRACTION`] read from the other
/// end: above the most repetitive photograph (0.144), far below the least
/// repetitive asset (0.522).
pub const PHOTOGRAPH_MAX_FLAT_RUN: f32 = 0.20;

/// Distinct luminance levels a photograph verdict requires.
///
/// A sensor fills most of the eight-bit scale even in a monochrome frame; flat
/// design uses a handful. Over the validation range the first percentile of
/// photographs is 66 and the most varied asset measured 47. The threshold sits
/// between them.
const PHOTOGRAPH_MIN_LUMA: u32 = 56;

/// Sample budget for the single statistics pass.
///
/// Statistics converge long before this; the cap keeps the pass linear in
/// image size only up to a point, so a 64-megapixel frame does not pay 64
/// million hash insertions for a palette estimate (A-BOUNDED-ALLOC).
const MAX_SAMPLES: u64 = 1 << 20;

/// Smallest horizontal second difference in luma counted as texture.
///
/// One level of the eight-bit scale is the quantizer's own step and says
/// nothing. Three is above it and still far below anything an eye would call
/// detail, so what this counts is the floor a sensor and a JPEG quantizer
/// leave behind rather than the picture drawn on top of it.
const TEXTURE_FLOOR: u32 = 3;

/// Cheap whole-image statistics, one pass, no allocation proportional to the
/// image.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Features {
    /// Fraction of sampled pixels with alpha below opaque.
    pub transparent_fraction: f32,
    /// Distinct sampled RGB values, quantized to five bits per channel.
    pub distinct_colors: u32,
    /// Whether the distinct-color count hit its cap and stopped counting.
    pub palette_saturated: bool,
    /// Distinct sampled 8-bit luminance levels, unquantized. Separates a
    /// greyscale photograph, which fills most of them, from flat design,
    /// which uses a handful.
    pub distinct_luma: u32,
    /// Fraction of sampled pixels byte-identical to their left neighbour.
    pub flat_run_fraction: f32,
    /// Fraction of sampled pixels whose horizontal second difference in luma
    /// reaches [`TEXTURE_FLOOR`].
    ///
    /// The one feature here that points at *photograph*. Every other rule
    /// works by absence — no transparency, no small palette — and absence is
    /// not evidence. A sensor and a JPEG quantizer leave a high-frequency
    /// floor over the whole frame, including flat sky; drawn art does not,
    /// because a gradient a designer laid down is exactly smooth and a fill is
    /// exactly flat.
    pub textured_fraction: f32,
    /// Pixels actually sampled.
    pub samples: u64,
}

/// Computes [`Features`] by sampling at most [`MAX_SAMPLES`] pixels
/// stride-uniformly.
///
/// Measured at 1.00 ms for a 0.3-megapixel frame, which is what makes running
/// this over every artifact of a whole-disk recovery proportionate
/// (`M-HOTPATH`). Counting luminance levels alongside colours costs about a
/// third of that pass; it is what keeps greyscale
/// photographs out of the asset label, which is worth more than the time.
#[must_use]
pub fn features(image: &PixelImage) -> Features {
    let total = image.pixel_count();
    let stride = usize::try_from(total.div_ceil(MAX_SAMPLES))
        .unwrap_or(usize::MAX)
        .max(1);
    let rgba = image.rgba();
    let width = image.width() as usize;

    // Distinct colors via a fixed-size occupancy table over a 15-bit
    // quantization (5 bits per channel): 32768 slots, one bit each. Exact
    // enough to separate "hundreds" from "thousands", and its memory does not
    // depend on the image (A-BOUNDED-ALLOC). Quantization only ever merges
    // colors, so a count over the table never exceeds the true count and the
    // asset rule can only under-fire, never over-fire.
    let mut seen = [0_u64; 32768 / 64];
    let mut distinct = 0_u32;
    let mut luma_seen = [0_u64; 256 / 64];
    let mut distinct_luma = 0_u32;
    let mut transparent = 0_u64;
    let mut flat = 0_u64;
    let mut flat_eligible = 0_u64;
    let mut textured = 0_u64;
    let mut textured_eligible = 0_u64;
    let mut samples = 0_u64;

    let mut index = 0_usize;
    let pixel_count = usize::try_from(total).unwrap_or(usize::MAX);
    while index < pixel_count {
        let at = index * PixelImage::BYTES_PER_PIXEL;
        let px = &rgba[at..at + PixelImage::BYTES_PER_PIXEL];
        samples += 1;
        if px[3] != u8::MAX {
            transparent += 1;
        }
        let key = (usize::from(px[0] >> 3) << 10)
            | (usize::from(px[1] >> 3) << 5)
            | usize::from(px[2] >> 3);
        let (slot, bit) = (key / 64, key % 64);
        if seen[slot] & (1 << bit) == 0 {
            seen[slot] |= 1 << bit;
            distinct += 1;
        }
        let luma = luma_of(px) as usize;
        let (luma_slot, luma_bit) = (luma / 64, luma % 64);
        if luma_seen[luma_slot] & (1 << luma_bit) == 0 {
            luma_seen[luma_slot] |= 1 << luma_bit;
            distinct_luma += 1;
        }
        // Compare with the pixel immediately to the left, when the sample is
        // not on the left edge.
        if !index.is_multiple_of(width) {
            flat_eligible += 1;
            let left = &rgba[at - PixelImage::BYTES_PER_PIXEL..at];
            if left == px {
                flat += 1;
            }
            // With a right neighbour as well, the second difference across the
            // three is the local high-frequency content: zero on a flat fill
            // *and* on a perfectly linear gradient, non-zero wherever a sensor
            // or a quantizer has been.
            if !(index + 1).is_multiple_of(width) && index + 1 < pixel_count {
                textured_eligible += 1;
                let right =
                    &rgba[at + PixelImage::BYTES_PER_PIXEL..at + 2 * PixelImage::BYTES_PER_PIXEL];
                let second_difference = 2 * i32::from(luma_of(px))
                    - i32::from(luma_of(left))
                    - i32::from(luma_of(right));
                if second_difference.unsigned_abs() >= TEXTURE_FLOOR {
                    textured += 1;
                }
            }
        }
        index += stride;
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "fractions over sample counts need no more than f32 precision"
    )]
    Features {
        transparent_fraction: if samples == 0 {
            0.0
        } else {
            transparent as f32 / samples as f32
        },
        distinct_colors: distinct,
        palette_saturated: distinct as usize >= 32768,
        distinct_luma,
        flat_run_fraction: if flat_eligible == 0 {
            0.0
        } else {
            flat as f32 / flat_eligible as f32
        },
        textured_fraction: if textured_eligible == 0 {
            0.0
        } else {
            textured as f32 / textured_eligible as f32
        },
        samples,
    }
}

/// Integer BT.601 luma of one RGBA pixel, at full eight-bit resolution.
fn luma_of(px: &[u8]) -> u8 {
    // The weights sum to 256, so the shift already lands inside a byte. The
    // clamp is there so the conversion is total rather than resting on that
    // arithmetic staying true through an edit.
    let luma = (77 * u32::from(px[0]) + 150 * u32::from(px[1]) + 29 * u32::from(px[2])) >> 8;
    u8::try_from(luma.min(255)).unwrap_or(u8::MAX)
}

/// Applies the rules to `features` for an image of `pixel_count` pixels.
///
/// Asset rules are consulted first and photograph rules only after none of
/// them fired. The order is the point: a dithered sprite can carry as much
/// high-frequency content as a photograph, and what separates it is the flat
/// runs around the dithering — so the flat-run rule has to be asked before the
/// texture rule is.
#[must_use]
pub fn screen(features: &Features, pixel_count: u64) -> TriageScore {
    let label = |label, decided_by| TriageScore { label, decided_by };

    if features.transparent_fraction > TRANSPARENT_ASSET_FRACTION {
        return label(TriageLabel::SyntheticAsset, Decision::Transparency);
    }
    let palette_poor = pixel_count >= PALETTE_RULE_MIN_PIXELS
        && !features.palette_saturated
        && features.distinct_colors <= PALETTE_ASSET_MAX
        && features.distinct_luma <= PALETTE_LUMA_ASSET_MAX;
    if palette_poor {
        return label(TriageLabel::SyntheticAsset, Decision::Palette);
    }
    if features.flat_run_fraction > FLAT_RUN_ASSET_FRACTION {
        return label(TriageLabel::SyntheticAsset, Decision::FlatFill);
    }

    let photographic = features.textured_fraction >= PHOTOGRAPH_MIN_TEXTURE
        && features.flat_run_fraction <= PHOTOGRAPH_MAX_FLAT_RUN
        && features.distinct_luma >= PHOTOGRAPH_MIN_LUMA;
    if photographic {
        return label(TriageLabel::Photograph, Decision::SensorTexture);
    }

    label(TriageLabel::Ambiguous, Decision::Inconclusive)
}

/// Grid edge of the hash: 8x8 blocks, one bit each.
const GRID: usize = 8;

/// Hamming distance at or under which two hashes are treated as the same
/// picture.
///
/// The blockhash literature operates at ~4% of the hash width for
/// re-encodings; 4% of 64 bits is 2.6. Rounding up to 3 keeps re-encoded and
/// resized copies together (the fixture suite checks this) while unrelated
/// images, which disagree on ~32 bits, stay far outside it. Collapsing is an
/// annotation either way: a near-duplicate shares its group's score, it is
/// never removed (A-TRIAGE-NOT-VERDICT).
pub const NEAR_DUPLICATE_DISTANCE: u32 = 3;

/// Samples each block is reduced from, along each axis.
///
/// A block mean converges long before every pixel in the block is read, so
/// the pass strides to at most this many rows and columns per block rather
/// than touching the whole image. It bounds the hash's cost by the hash's own
/// size instead of by the frame's: a 64-megapixel image costs what a
/// 256x256 one does. Sampling only ever perturbs a mean slightly, and the
/// dedup distance already tolerates far more than that.
const SAMPLES_PER_BLOCK: usize = 32;

/// Spread of block means below which an image has no structure to hash.
///
/// Bits are set by comparing each block mean against the median, so an image
/// whose blocks are all the same brightness produces a hash of zero whatever
/// colour it is: a blank scan page, a solid-black frame and a spacer graphic
/// would collapse into one group and share one score. That is not a
/// near-duplicate relationship — it is the hash having nothing to say — so
/// the spread is checked and a flat image gets no hash at all. Four levels
/// out of 256 is under the noise floor of any photograph.
const MIN_BLOCK_SPREAD: u64 = 4;

/// The 64-bit blockhash of an image.
///
/// `None` when the image has no spatial structure to hash (see
/// [`MIN_BLOCK_SPREAD`]); such an image is scored on its own rather than
/// grouped, because grouping it would attribute one image's score to another.
///
/// Transparent pixels are composited over white first, so a logo on a
/// transparent canvas hashes as it is displayed rather than as black.
#[must_use]
pub fn perceptual_hash(image: &PixelImage) -> Option<u64> {
    let width = image.width() as usize;
    let height = image.height() as usize;
    let rgba = image.rgba();
    let stride_y = height.div_ceil(GRID * SAMPLES_PER_BLOCK).max(1);
    let stride_x = width.div_ceil(GRID * SAMPLES_PER_BLOCK).max(1);

    let mut sums = [0_u64; GRID * GRID];
    let mut counts = [0_u64; GRID * GRID];
    let mut y = 0;
    while y < height {
        let cell_y = y * GRID / height;
        let row = &rgba[y * width * PixelImage::BYTES_PER_PIXEL..];
        let mut x = 0;
        while x < width {
            let cell_x = x * GRID / width;
            let px = &row[x * PixelImage::BYTES_PER_PIXEL..][..PixelImage::BYTES_PER_PIXEL];
            let shown = over_white([px[0], px[1], px[2], px[3]]);
            let cell = cell_y * GRID + cell_x;
            sums[cell] += u64::from(luma_of(&shown));
            counts[cell] += 1;
            x += stride_x;
        }
        y += stride_y;
    }

    let mut means = [0_u64; GRID * GRID];
    for (mean, (sum, count)) in means.iter_mut().zip(sums.iter().zip(&counts)) {
        *mean = if *count == 0 { 0 } else { sum / count };
    }
    let mut sorted = means;
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2];
    // A picture with no light and shade across it cannot be told from any
    // other such picture by this hash.
    let spread = sorted.last()?.saturating_sub(*sorted.first()?);
    if spread < MIN_BLOCK_SPREAD {
        return None;
    }

    let mut hash = 0_u64;
    for (bit, mean) in means.iter().enumerate() {
        if *mean > median {
            hash |= 1 << bit;
        }
    }
    Some(hash)
}

/// Number of differing bits between two hashes.
#[must_use]
pub fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// The distinct pictures seen so far, so that a copy of one can be told.
///
/// Two artifacts whose perceptual hashes are within
/// [`NEAR_DUPLICATE_DISTANCE`] are the same picture as far as a label is
/// concerned — a thumbnail and its parent, or one file recovered twice from
/// two places on the medium. The first of them speaks for the group.
#[derive(Debug, Default)]
pub(crate) struct Groups {
    /// Who speaks for each group, in the order they were met.
    first: Vec<(u64, Digest, TriageScore)>,
    /// Group positions by (band, band value).
    ///
    /// Comparing a new hash against every group is quadratic, and a disk of
    /// distinct images makes every artifact a new group.
    index: HashMap<(u32, u16), Vec<usize>>,
}

/// Bands the 64-bit perceptual hash is split into for the lookup above.
///
/// Two hashes within [`NEAR_DUPLICATE_DISTANCE`] differ in at most that
/// many bits, so with strictly more bands than that distance at least one band
/// has to be identical. Four bands cover a distance of three, so the index
/// finds every pair an exhaustive search would.
const BANDS: u32 = 4;

/// Bits per band. Sixteen, and it follows from [`BANDS`].
const BAND_BITS: u32 = u64::BITS / BANDS;

/// The value of one band of a hash.
const fn band(hash: u64, band: u32) -> u16 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "masked to BAND_BITS, which is exactly u16's width"
    )]
    let value = (hash >> (band * BAND_BITS)) as u16;
    value
}

impl Groups {
    /// Fills in what the pixels of `image` say about the artifact `row` names.
    pub(crate) fn describe(&mut self, row: &mut Annotation, image: &PixelImage) {
        // An image with no structure gets no hash, and therefore no group:
        // sharing a label between two pictures the hash cannot tell apart
        // would attribute one image's to another.
        row.perceptual_hash = perceptual_hash(image);
        let group = row.perceptual_hash.and_then(|hash| self.nearest(hash));
        if let Some(at) = group {
            let (_, first, score) = self.first[at];
            row.near_duplicate_of = Some(first);
            row.score = Some(score);
            return;
        }
        let score = decide(image);
        row.score = Some(score);
        if let Some(hash) = row.perceptual_hash {
            self.add(hash, row.sha256, score);
        }
    }

    /// The earliest group within the near-duplicate distance of `hash`.
    ///
    /// Earliest, not any: which artifact speaks for a group decides which
    /// content hash every later copy is recorded against, and that has to be
    /// the same on two runs over the same medium.
    fn nearest(&self, hash: u64) -> Option<usize> {
        (0..BANDS)
            .filter_map(|at| self.index.get(&(at, band(hash, at))))
            // Buckets are appended in group order, so the first match in one
            // is the earliest it holds.
            .filter_map(|bucket| {
                bucket
                    .iter()
                    .copied()
                    .find(|&at| hamming(hash, self.first[at].0) <= NEAR_DUPLICATE_DISTANCE)
            })
            .min()
    }

    /// Records a new group and files it under each of its bands.
    fn add(&mut self, hash: u64, sha256: Digest, score: TriageScore) {
        let position = self.first.len();
        self.first.push((hash, sha256, score));
        for at in 0..BANDS {
            self.index
                .entry((at, band(hash, at)))
                .or_default()
                .push(position);
        }
    }
}

/// Smallest long side, in pixels, that a frame of a photograph has.
///
/// 640x480 is the smallest resolution the consumer cameras of the target era
/// produced, and it is what the oldest capture on the measured disk records —
/// a `Canon PowerShot` frame from 2007. Below it a frame may still be a
/// photograph, and it is never hidden; it simply carries no evidence of being
/// one from its size alone (`M-DOCUMENTED-MAGIC`).
const PHOTOGRAPH_MIN_LONG_SIDE: u32 = 640;

/// What is known about one recovered artifact, as far as ordering cares.
///
/// Every field is something the report stage already established: the decode
/// it performs to measure the picture, the `APP1` segment it reads for the
/// manifest, and the layout of the artifacts around it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Evidence {
    /// Decoded pixel dimensions, or `None` when the picture did not decode.
    pub pixels: Option<(u32, u32)>,
    /// Whether the picture names the camera that took it.
    pub camera_named: bool,
    /// Whether the picture records when it was taken.
    pub dated: bool,
    /// How many same-sized neighbours the artifact was found among, when it
    /// was found among a run of them.
    pub same_size_neighbours: Option<u32>,
}

impl Evidence {
    /// The evidence in `capture` and `pixels`. The run of neighbours around
    /// an artifact is only known once every one has been written.
    #[must_use]
    pub fn measured(pixels: Option<(u32, u32)>, capture: &Capture) -> Self {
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

/// Where an artifact stands, named by the strongest fact that put it there.
///
/// Ordered weakest first, so sorting descending puts what a person is looking
/// for at the top. The order is a claim about *evidence*, not about worth: an
/// [`Standing::Unremarkable`] artifact may well be a photograph whose metadata
/// did not survive, which is why nothing is ever hidden by it.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Standing {
    /// Found among a run of same-sized neighbours: the layout a thumbnail
    /// cache has, and what a used disk holds most of.
    CacheNeighbour,
    /// Nothing recorded about it suggests a photograph either way.
    #[default]
    Unremarkable,
    /// Its frame is at least `PHOTOGRAPH_MIN_LONG_SIDE` on the long side.
    PhotographSized,
    /// It records when it was taken.
    Dated,
    /// It names the camera that took it — the one property a cache entry, an
    /// icon and a sprite never have.
    CameraNamed,
}

impl fmt::Display for Standing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// Reads the name a manifest records, which is how a person asks for one.
impl FromStr for Standing {
    type Err = serde::de::value::Error;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::deserialize(name.into_deserializer())
    }
}

/// Where `evidence` places an artifact.
///
/// The strongest recorded fact wins, with one exception that runs the other
/// way: an artifact found among same-sized neighbours is a cache entry
/// whatever else it carries, because a cache of photographs still keeps the
/// camera metadata of the pictures it previews. The run of identical
/// dimensions is the stronger statement, and it is a fact about the medium's
/// layout rather than about the picture.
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

/// Artifacts that must share dimensions in a row before the run is a cache.
///
/// Two pictures of one size are a coincidence and three are a set; a cache
/// holds hundreds. The threshold sits low enough to catch a small one and high
/// enough that a burst of photographs from one camera — which vary in
/// orientation, and whose sizes therefore alternate — never reaches it.
const MIN_RUN: usize = 8;

/// How far apart two entries of one cache may sit and still be one run.
///
/// Entries of a cache file are consecutive; the slack is for the records
/// between them and for entries a scan could not recover.
const MAX_GAP_BYTES: u64 = 4 * 1024 * 1024;

/// Tells each stored artifact how many same-sized neighbours it was found
/// among, when it was found among a run of them.
///
/// A desktop or a phone keeps previews of every picture it has shown, in one
/// file, written once. That file survives long after the photographs it
/// describes are overwritten, so a recovery of a used disk turns up far more
/// cache entries than photographs — and each one looks, on its own, exactly
/// like a small photograph, because that is what it is a copy of. What gives a
/// cache away is the run: a cache writes one size, so its entries share
/// dimensions to the pixel and sit next to each other.
///
/// Naming it is what stops the report from presenting a preview of a lost
/// photograph as the photograph (`A-CONFIDENCE-HONEST`). Nothing here removes
/// or reclassifies anything.
///
/// `stored` holds where each artifact starts and what is known about it, in
/// medium order.
pub(crate) fn count_neighbours(stored: &mut [(u64, Evidence)]) {
    let same_run = |(before, a): &(u64, Evidence), (after, b): &(u64, Evidence)| {
        a.pixels.is_some() && a.pixels == b.pixels && after.saturating_sub(*before) <= MAX_GAP_BYTES
    };
    for run in stored.chunk_by_mut(same_run) {
        if run.len() >= MIN_RUN {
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
        BAND_BITS, BANDS, Decision, Evidence, Groups, MIN_RUN, NEAR_DUPLICATE_DISTANCE,
        TriageLabel, TriageScore, band, count_neighbours, hamming,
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
        let entries: Vec<_> = (0..MIN_RUN as u64 - 1)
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
                // Every so often, a hash a hair away from an earlier one: at
                // the distance limit, one bit inside it, and one bit outside.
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
        // The index is an optimisation, and an optimisation that changes which
        // artifact speaks for a group changes the manifest. The pigeonhole
        // argument in `BANDS` says it cannot; this checks it.
        let mut groups = Groups::default();
        let mut mirror: Vec<u64> = Vec::new();
        let score = TriageScore {
            label: TriageLabel::Ambiguous,
            decided_by: Decision::Inconclusive,
        };

        for (at, hash) in hashes(4000).into_iter().enumerate() {
            let indexed = groups.nearest(hash);
            let scanned = exhaustive(&mirror, hash);
            assert_eq!(
                indexed, scanned,
                "the index and the exhaustive scan disagreed at {at} on {hash:#018x}"
            );
            if indexed.is_none() {
                groups.add(hash, Digest::new([0; Digest::LEN]), score);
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
        // The pigeonhole holds only if the bands partition the hash. A band
        // that overlapped another would leave bits unaccounted for.
        let hash = 0x0123_4567_89AB_CDEF_u64;
        let rebuilt = (0..BANDS).fold(0_u64, |acc, index| {
            acc | (u64::from(band(hash, index)) << (index * BAND_BITS))
        });
        assert_eq!(rebuilt, hash);
    }

    #[test]
    fn two_hashes_at_the_distance_limit_always_share_a_band() {
        // The property the whole lookup rests on, checked over every way of
        // spreading three differing bits across the sixty-four.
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
