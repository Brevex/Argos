//! Fragment reassembly: images whose bytes do not lie in one piece.
//!
//! A file is split when the filesystem finds no free run long enough for it.
//! Its signature and its footer are still there, and the pieces between them
//! have to be found.
//!
//! Both searches propose a list of extents, hand it to the format's own decoder
//! through [`Assembled`], and keep only what decodes from end to end and looks
//! like one picture at every join.
//!
//! - [`bifragment`] looks for two fragments with a gap between them, by far the
//!   most common case (Garfinkel, "Carving contiguous and fragmented files with
//!   fast object validation", DFRWS 2007).
//! - [`parallel_unique_path`] looks for more, growing the best path from a
//!   header through blocks no other recovery has claimed (Pal, Sencar & Memon,
//!   DFRWS 2008; Pal & Memon, IEEE SPM 2009).
//!
//! What they find is [`Confidence::Reassembled`], below a contiguous carve:
//! that its bytes belong together is what the decoder accepted, not how the
//! medium stored them. The extents are recorded, so that anyone can put it
//! together again (`A-PROVENANCE`).
//!
//! [`Confidence::Reassembled`]: crate::finding::Confidence

use std::io::{self, Read, Seek, SeekFrom};
use std::iter::successors;

use serde::{Deserialize, Serialize};

use super::{Scratch, Verdict, blocks, decode, entropy, png};
use crate::finding::{ByteOffset, ByteRange, Format, MediumError, clears_floor};

/// Step between the places where a fragment may begin or end.
///
/// Filesystems allocate in clusters, and 4 KiB is the smallest in ordinary use.
/// A larger step would pass over real boundaries.
pub const BLOCK_BYTES: u64 = blocks::BLOCK_BYTES as u64;

/// Largest gap [`bifragment`] searches between two fragments.
///
/// An allocator that splits a file takes the nearest free run, so gaps are
/// small, and every step further is one more decode.
pub const MAX_GAP_BYTES: u64 = 64 * 1024 * 1024;

/// Largest number of fragments [`parallel_unique_path`] assembles.
///
/// Real ones run to a handful. The bound keeps a crafted medium from driving
/// the search (`A-BOUNDED-ALLOC`).
pub const MAX_FRAGMENTS: usize = entropy::MAX_SEAMS + 1;

/// Largest number of decode attempts one reassembly makes.
///
/// It is what a complete search proposes, so nothing is missed for want of it:
/// `MAX_PREFIX_CANDIDATES` ends of the first fragment, each with
/// [`MAX_GAP_BYTES`] on either side of the header in steps of [`BLOCK_BYTES`],
/// is 8 x 2 x 16,384.
pub const MAX_HYPOTHESES: u64 = 262_144;

/// How far from the end of a path the walk looks for what follows.
///
/// Beyond it the candidates are blocks of other files, and testing them takes
/// the budget the near ones need.
const SEARCH_RADIUS_BYTES: u64 = MAX_GAP_BYTES;

/// How far the picture may stand out at a join before an assembly is refused.
///
/// Two photographs from one camera share their Huffman tables, so a splice
/// between them decodes cleanly. The picture tells them apart: in a real one
/// each row is close to the row above, and after a wrong splice every column
/// moves at once.
///
/// A picture without a join measures 1.0 by construction. Over 2,264 block
/// boundaries of whole pictures (eight subjects at four qualities, and
/// subsampled frames) none reached 1.3. Two leaves room for photographs more
/// varied than the fixtures, and the measured recovery rates hold at it with
/// nothing fabricated.
pub(super) const MAX_SEAM_RATIO: f32 = 2.0;

/// Ends of the first fragment tried per header.
///
/// The real one is a block boundary at or below the point where the decoder
/// stopped, and not always the nearest: the bytes of the next fragment can have
/// parsed for a while.
const MAX_PREFIX_CANDIDATES: usize = 8;

/// Continuations one step keeps, because the best one may be wrong.
///
/// In a photograph of camera size the file's own later fragments often look
/// better than the next one. Measured on such frames, keeping three recovers
/// 62% of the images in three fragments and 25% of those in four; five recovers
/// 87% of both, with nothing fabricated. More would cost hypotheses, and those
/// are what the time budget rations.
const MAX_BRANCH: usize = 5;

/// Fragments a path may hold and still have its steps reconsidered.
///
/// Every branch is one more chance for a wrong assembly that decodes and whose
/// joins look right. Against planted originals, three fragments is as far as
/// the joins can tell: branching at four produced an assembly of the right
/// length whose three joins all passed and which was not the planted bytes, and
/// no value of [`MAX_SEAM_RATIO`] refuses it without refusing true ones. Past
/// this depth the walk takes its best candidate and does not look back.
const MAX_BRANCHING_FRAGMENTS: usize = 3;

/// How hard a reassembly is allowed to try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Largest gap between two fragments.
    pub max_gap_bytes: u64,
    /// Largest number of fragments in one assembly.
    pub max_fragments: usize,
    /// Largest number of decode attempts.
    pub max_hypotheses: u64,
    /// Fragment boundary granularity.
    pub block_bytes: u64,
    /// How far from a path's end the graph walk considers a continuation.
    pub search_radius_bytes: u64,
    /// Lowest offset a fragment may begin at, as `medium_len` is the highest. A
    /// caller that holds a region in memory sets both to the region, so that
    /// nothing is asked of bytes it does not have.
    pub search_floor: u64,
    /// Offset the block grid is counted from: the start of the volume. A
    /// filesystem counts its clusters from there, and a volume need not begin
    /// on a multiple of its cluster size.
    pub block_origin: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_gap_bytes: MAX_GAP_BYTES,
            max_fragments: MAX_FRAGMENTS,
            max_hypotheses: MAX_HYPOTHESES,
            block_bytes: BLOCK_BYTES,
            search_radius_bytes: SEARCH_RADIUS_BYTES,
            search_floor: 0,
            block_origin: 0,
        }
    }
}

impl Limits {
    /// The block boundary at or below `at`. An offset before the grid's origin
    /// is on no grid, and is its own answer.
    fn floor(self, at: u64) -> u64 {
        at.checked_sub(self.block_origin)
            .map_or(at, |into| at - into % self.block_bytes.max(1))
    }

    /// The block boundary at or above `at`.
    fn ceil(self, at: u64) -> u64 {
        let below = self.floor(at);
        if below == at {
            at
        } else {
            below.saturating_add(self.block_bytes.max(1))
        }
    }
}

/// A candidate image that broke mid-stream, with what the decoder learned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Broken {
    /// Where the image starts on the medium.
    #[serde(rename = "offset")]
    pub header: ByteOffset,
    /// Earliest offset at which the stream stopped being this file: where the
    /// fragment ends, as far as the decoder can tell.
    pub break_at: ByteOffset,
    /// First byte past the last unit that decoded whole, at or below
    /// [`Broken::break_at`]. `[header, decoded_end)` is what the medium still
    /// holds of the image, and what is reported when the rest is not found.
    pub decoded_end: ByteOffset,
    /// Format the header claimed.
    pub format: Format,
    /// Size the frame header declares, when the format states one before its
    /// data.
    ///
    /// Known without decoding anything, so that the search can spend its budget
    /// on photographs and not on cache entries.
    #[serde(flatten, with = "declared")]
    pub declared: Option<(u32, u32)>,
    /// Units of the image the decoder accounted for: MCUs for a JPEG, and zero
    /// for a format that does not count in them.
    pub decoded: u32,
    /// Units the whole image takes, in the same counting.
    pub required: u32,
    /// MCUs between the restart markers the frame declares, zero when it
    /// declares none.
    ///
    /// After a restart marker the DC predictors start over, so a fragment can
    /// be decoded from there without the one before it, and the number of the
    /// marker narrows down where in the picture it belongs (Uzun & Sencar,
    /// 2015).
    #[serde(default)]
    pub restarts: u16,
}

/// The two fields a manifest states [`Broken::declared`] in.
mod declared {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Frame {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declared_width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declared_height: Option<u32>,
    }

    #[expect(clippy::ref_option, reason = "the signature serde calls")]
    pub(super) fn serialize<S: Serializer>(
        size: &Option<(u32, u32)>,
        out: S,
    ) -> Result<S::Ok, S::Error> {
        let (declared_width, declared_height) = size.unzip();
        Frame {
            declared_width,
            declared_height,
        }
        .serialize(out)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> Result<Option<(u32, u32)>, D::Error> {
        let frame = Frame::deserialize(from)?;
        Ok(frame.declared_width.zip(frame.declared_height))
    }
}

impl Broken {
    /// Whether the frame declares a picture at least `floor` pixels on its
    /// long side. A frame that declares nothing clears every floor.
    #[must_use]
    pub fn clears(&self, floor: u32) -> bool {
        clears_floor(self.declared, floor)
    }

    /// How much of the image the decoder reached, from 0 to 1. Zero when its
    /// size is unknown.
    #[must_use]
    pub fn progress(&self) -> f64 {
        if self.required == 0 {
            return 0.0;
        }
        f64::from(self.decoded) / f64::from(self.required)
    }
}

/// A reassembled image: which bytes, in which order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reassembly {
    /// Source extents in file order. Concatenating them yields the image.
    pub extents: Vec<ByteRange>,
    /// Image length in bytes, as the decoder confirmed it.
    pub length: u64,
}

/// What one search found and what it cost.
///
/// The cost is there whether or not anything was found, because the budget all
/// the broken images of a medium share is charged for both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    /// The image, when the decoder and the picture confirmed one.
    pub reassembly: Option<Reassembly>,
    /// What the search spent.
    pub cost: Cost,
}

/// What a search spent, by kind of work.
///
/// [`Cost::hypotheses`] is what [`Limits::max_hypotheses`] rations. Each costs
/// the bytes of the continuation it tries. The other kinds grow with the image
/// itself, and on photographs of camera size they are most of the cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    /// Continuations put to the decoder.
    pub hypotheses: u64,
    /// Bytes those continuations decoded before the decoder stopped. Among
    /// scans from one encoder a wrong continuation goes on for long, and then
    /// the number of hypotheses says little about the work.
    pub probe_bytes: u64,
    /// Paths decoded from their start, or carried on over a new fragment.
    pub path_decodes: u64,
    /// Bytes those path decodes covered.
    pub path_bytes: u64,
    /// Complete assemblies decoded again from `SOI`, to judge every join and
    /// not only the last.
    pub exact_decodes: u64,
    /// Bytes those exact decodes covered.
    pub exact_bytes: u64,
    /// Assemblies rendered to a luma plane to judge their joins.
    pub pixel_decodes: u64,
    /// Pixels those renders produced.
    pub pixels: u64,
}

impl Cost {
    /// Adds what another search spent. The sums saturate: a total that wrapped
    /// would misreport a long run.
    pub fn merge(&mut self, other: Self) {
        self.hypotheses = self.hypotheses.saturating_add(other.hypotheses);
        self.probe_bytes = self.probe_bytes.saturating_add(other.probe_bytes);
        self.path_decodes = self.path_decodes.saturating_add(other.path_decodes);
        self.path_bytes = self.path_bytes.saturating_add(other.path_bytes);
        self.exact_decodes = self.exact_decodes.saturating_add(other.exact_decodes);
        self.exact_bytes = self.exact_bytes.saturating_add(other.exact_bytes);
        self.pixel_decodes = self.pixel_decodes.saturating_add(other.pixel_decodes);
        self.pixels = self.pixels.saturating_add(other.pixels);
    }
}

/// Finds where an image that failed to carve stopped being itself.
///
/// The decoder of the image data has to say, not the grammar of the segments:
/// given unknown bytes, the grammar reads a length out of them and skips up to
/// 65,533 at a time, which can put the answer tens of kilobytes past the real
/// splice.
///
/// `None` when the image is whole, when nothing of it decoded, or when its
/// coding is one the entropy decoder cannot check.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn locate_break<R: Read + Seek>(
    src: &mut R,
    header: ByteOffset,
    format: Format,
    medium_len: u64,
    scratch: &mut Scratch,
) -> Result<Option<Broken>, MediumError> {
    let limit = medium_len.min(header.get().saturating_add(super::MAX_IMAGE_BYTES));
    let broken = match format {
        Format::Jpeg => {
            let outcome = entropy::scan(src, header, limit, scratch)?;
            if outcome.is_complete()
                || outcome.stop == entropy::ScanStop::Unsupported
                || outcome.mcus_decoded == 0
            {
                return Ok(None);
            }
            Broken {
                header,
                break_at: outcome.end,
                decoded_end: outcome.settled,
                format,
                declared: (outcome.width > 0 && outcome.height > 0)
                    .then_some((outcome.width, outcome.height)),
                decoded: outcome.mcus_decoded,
                required: outcome.mcus_required,
                restarts: outcome.restart_interval,
            }
        }
        Format::Png => {
            // What lets the search skip the icons and cache entries that
            // outnumber photographs on a used disk.
            let declared = png::header_dimensions(src, header, limit, scratch)?;
            // The CRC of each chunk stops the walk where the data stops being
            // the file. It counts bytes and not units of the picture, so
            // nothing is said about how much of that there is.
            let Verdict::Corrupt { at, .. } = super::validate(format, src, header, limit, scratch)?
            else {
                return Ok(None);
            };
            Broken {
                header,
                break_at: at,
                decoded_end: at,
                format,
                declared,
                decoded: 0,
                required: 0,
                restarts: 0,
            }
        }
    };
    Ok((broken.break_at > header).then_some(broken))
}

/// Searches for a second fragment that completes `broken`.
///
/// The first fragment ends at a block boundary at or below
/// [`Broken::break_at`], and the second begins at another. The smallest gap is
/// tried first, because an allocator that split a file usually put the rest
/// nearby: ahead of the first fragment, then behind the header, where the rest
/// lands when it fills a hole passed over before.
///
/// The second fragment is offered up to the end of the region and cut to the
/// length the decoder reports. Looking for footers instead would make the
/// answer depend on which of the many false `FF D9` came first.
///
/// # Errors
///
/// Fails when `src` cannot be read. A hypothesis that does not decode is no
/// error: most do not.
pub fn bifragment<R: Read + Seek>(
    src: &mut R,
    broken: Broken,
    medium_len: u64,
    limits: Limits,
    scratch: &mut Scratch,
) -> Result<Attempt, MediumError> {
    let mut search = Search::new(src, broken, medium_len, limits, scratch);
    let found = search.across_a_gap()?;
    Ok(search.ended(found))
}

/// Grows the best path of extents from one broken image, block by block.
///
/// `candidates` are the starts of the blocks that could hold image data, in
/// medium order. `spoken_for` are the extents other recoveries account for:
/// offered again, one file could be reported twice, under two hashes that
/// nothing can merge (`A-PROVENANCE`).
///
/// The walk does not stop at the first assembly that decodes, because a shorter
/// and wrong one often does: with a later fragment right after the first, the
/// decoder may accept it and draw the remaining rows from coefficients that do
/// not match. Every complete assembly is scored by its joins, and the smoothest
/// wins.
///
/// # Errors
///
/// Fails when `src` cannot be read.
pub fn parallel_unique_path<R: Read + Seek>(
    src: &mut R,
    broken: Broken,
    candidates: &[ByteOffset],
    spoken_for: &[ByteRange],
    medium_len: u64,
    limits: Limits,
    scratch: &mut Scratch,
) -> Result<Attempt, MediumError> {
    debug_assert!(
        candidates.is_sorted(),
        "candidates must be in medium order: the walk locates the blocks nearest \
         a header by binary search over them"
    );
    let free = Free {
        candidates,
        claimed: Claimed::over(spoken_for),
    };
    let mut search = Search::new(src, broken, medium_len, limits, scratch);
    let mut best = None;
    for first_end in search.first_ends() {
        if search.is_spent() {
            break;
        }
        if let Some(decoder) = search.begin(first_end)? {
            search.grow(&decoder, 0, &free, &mut best)?;
        }
    }
    Ok(search.ended(best))
}

/// The search for one broken image, as it stands.
struct Search<'a, R> {
    src: &'a mut R,
    scratch: &'a mut Scratch,
    broken: Broken,
    medium_len: u64,
    limits: Limits,
    /// Fragments committed so far, in file order.
    path: Vec<ByteRange>,
    /// Extents of the hypothesis being tested, reused so the hottest loop
    /// allocates nothing (`M-MEM-REUSE`).
    trial: Vec<ByteRange>,
    cost: Cost,
}

/// An assembly both the decoder and the picture confirmed.
struct Joined {
    reassembly: Reassembly,
    /// How far its worst join stands out; lower is a better image.
    seam: f32,
}

/// What one hypothesis told the decoder, in the path's own coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Probed {
    /// How much of the file the decoder accounted for: MCUs of a JPEG, verified
    /// bytes of a PNG. Not a position in the stream: unknown bytes provoke
    /// segment skips that inflate one, and candidates would be ranked by where
    /// they lie on the disk.
    progress: u64,
    /// First byte past what the decoder consumed, where a committed fragment is
    /// cut.
    consumed: u64,
    /// Whether that was all of the image.
    complete: bool,
}

/// A path prepared once, so that each continuation costs its own bytes and not
/// those of the path, which can be megabytes.
#[derive(Debug)]
enum Decoder {
    /// The entropy decoder stopped inside the path, ready to carry on.
    Jpeg {
        resume: Box<entropy::Resume>,
        /// The path from where the decoder stopped to its end, read again
        /// before each continuation. It stops at an MCU boundary, so this is
        /// one MCU at most.
        replay: Vec<ByteRange>,
    },
    /// The walk over the chunks of a PNG is cheap enough to repeat.
    Png,
}

impl Decoder {
    /// The decoder stopped at `resume` inside `path`, or `None` when it
    /// stopped past the path's end.
    fn stopped(resume: entropy::Resume, path: &[ByteRange]) -> Option<Self> {
        let at = resume.replay_from().get();
        (at <= total_len(path)).then(|| Self::Jpeg {
            replay: tail_extents(path, at),
            resume: Box::new(resume),
        })
    }
}

impl<'a, R: Read + Seek> Search<'a, R> {
    fn new(
        src: &'a mut R,
        broken: Broken,
        medium_len: u64,
        limits: Limits,
        scratch: &'a mut Scratch,
    ) -> Self {
        Self {
            src,
            scratch,
            broken,
            medium_len,
            limits,
            path: Vec::new(),
            trial: Vec::new(),
            cost: Cost::default(),
        }
    }

    /// The search's answer, with what it spent getting there.
    fn ended(self, found: Option<Joined>) -> Attempt {
        Attempt {
            reassembly: found.map(|joined| joined.reassembly),
            cost: self.cost,
        }
    }

    /// Whether the search has made every decode attempt it may.
    fn is_spent(&self) -> bool {
        self.cost.hypotheses >= self.limits.max_hypotheses
    }

    /// Block boundaries where the first fragment could end, nearest the break
    /// first.
    fn first_ends(&self) -> Vec<u64> {
        let (header, break_at) = (self.broken.header.get(), self.broken.break_at.get());
        let step = self.limits.block_bytes.max(1);
        let mut ends: Vec<u64> = successors(Some(self.limits.floor(break_at)), |end| {
            end.checked_sub(step)
        })
        .take_while(|end| *end > header)
        .take(MAX_PREFIX_CANDIDATES)
        .collect();
        // With no boundary between the header and the break, the break is the
        // only candidate.
        if ends.is_empty() && break_at > header {
            ends.push(break_at);
        }
        ends
    }

    /// Everything a fragment starting at `start` may run to, at most
    /// [`super::MAX_IMAGE_BYTES`]. `None` when nothing is left there.
    fn rest_from(&self, start: u64) -> Option<ByteRange> {
        let len = self
            .medium_len
            .saturating_sub(start)
            .min(super::MAX_IMAGE_BYTES);
        (len > 0).then(|| ByteRange::new(ByteOffset::new(start), len))
    }

    /// Starts the path over with a first fragment ending at `first_end`, and
    /// decodes it. `None` when nothing decodable is there, which is the answer
    /// for most signatures on a used medium.
    fn begin(&mut self, first_end: u64) -> Result<Option<Decoder>, MediumError> {
        let header = self.broken.header;
        self.path.clear();
        self.path
            .push(ByteRange::new(header, first_end - header.get()));
        self.prepare()
    }

    /// Decodes the whole path from its start.
    fn prepare(&mut self) -> Result<Option<Decoder>, MediumError> {
        if self.broken.format == Format::Png {
            return Ok(Some(Decoder::Png));
        }
        let length = total_len(&self.path);
        // Before the decode, so that a path that does not decode is charged
        // too.
        self.cost.path_decodes = self.cost.path_decodes.saturating_add(1);
        self.cost.path_bytes = self.cost.path_bytes.saturating_add(length);
        let mut stream = Assembled::new(self.src, &self.path);
        let resume = entropy::resume_at(&mut stream, ByteOffset::new(0), length, self.scratch)?;
        Ok(resume.and_then(|resume| Decoder::stopped(resume, &self.path)))
    }

    /// Carries `decoder` on over the fragment the path has just gained,
    /// decoding that fragment and the path's tail and nothing else.
    fn carry(&mut self, decoder: &Decoder) -> Result<Option<Decoder>, MediumError> {
        let Decoder::Jpeg { resume, replay } = decoder else {
            return Ok(Some(Decoder::Png));
        };
        self.trial.clear();
        self.trial.extend_from_slice(replay);
        self.trial.extend(self.path.last());
        let length = total_len(&self.trial);
        self.cost.path_decodes = self.cost.path_decodes.saturating_add(1);
        self.cost.path_bytes = self.cost.path_bytes.saturating_add(length);
        let mut stream = Assembled::new(self.src, &self.trial);
        let (_, reached) = entropy::scan_resumed(resume, &mut stream, length, self.scratch)?;
        // A fragment without an MCU boundary leaves the decoder where it stood,
        // with that much more to replay.
        let resume = reached.map_or_else(|| (**resume).clone(), |reached| resume.carry(reached));
        Ok(Decoder::stopped(resume, &self.path))
    }

    /// Runs the decoder over the path followed by `second`.
    fn probe(&mut self, decoder: &Decoder, second: ByteRange) -> Result<Probed, MediumError> {
        self.trial.clear();
        let (read, probed) = match decoder {
            Decoder::Jpeg { resume, replay } => {
                self.trial.extend_from_slice(replay);
                self.trial.push(second);
                let length = total_len(&self.trial);
                let mut stream = Assembled::new(self.src, &self.trial);
                let (outcome, _) =
                    entropy::scan_resumed(resume, &mut stream, length, self.scratch)?;
                let read = outcome.end.get();
                let probed = Probed {
                    progress: u64::from(outcome.mcus_decoded),
                    consumed: resume.replay_from().get().saturating_add(read),
                    complete: outcome.is_complete(),
                };
                (read, probed)
            }
            Decoder::Png => {
                self.trial.extend_from_slice(&self.path);
                self.trial.push(second);
                let (reached, complete) = match self.walk_chunks()? {
                    Verdict::Complete { length, .. } => (length, true),
                    Verdict::Corrupt { at, .. } => (at.get(), false),
                };
                let probed = Probed {
                    progress: reached,
                    consumed: reached,
                    complete,
                };
                (reached, probed)
            }
        };
        // What was read, the replay included, and not where in the path it
        // ended.
        self.cost.probe_bytes = self.cost.probe_bytes.saturating_add(read);
        Ok(probed)
    }

    /// Decodes the path followed by `second` from its start, and judges every
    /// join by the picture there. A probe sees no join before the point it
    /// resumed at, and an assembly is a file only when all of them hold.
    fn confirm(&mut self, second: ByteRange) -> Result<Option<Joined>, MediumError> {
        self.trial.clear();
        self.trial.extend_from_slice(&self.path);
        self.trial.push(second);
        self.cost.exact_decodes = self.cost.exact_decodes.saturating_add(1);
        self.cost.exact_bytes = self.cost.exact_bytes.saturating_add(total_len(&self.trial));
        let Some((length, rows)) = self.decode_whole()? else {
            return Ok(None);
        };
        let extents = trim_to(&self.trial, length);
        if extents.len() != self.trial.len() || !disjoint(&extents) || !runs_in_order(&extents) {
            return Ok(None);
        }
        let seam = match self.broken.format {
            // The CRC of each chunk proves that the pieces belong together.
            Format::Png => Some(0.0),
            Format::Jpeg => self.worst_seam(&extents, &rows)?,
        };
        Ok(seam.map(|seam| Joined {
            reassembly: Reassembly { extents, length },
            seam,
        }))
    }

    /// Decodes the trial from its start: the image's length and the pixel row
    /// each join produced, or `None` when it is not one whole image.
    fn decode_whole(&mut self) -> Result<Option<(u64, Vec<u32>)>, MediumError> {
        if self.broken.format == Format::Png {
            return Ok(match self.walk_chunks()? {
                Verdict::Complete { length, .. } => Some((length, Vec::new())),
                Verdict::Corrupt { .. } => None,
            });
        }
        let mut joins = Vec::with_capacity(self.trial.len());
        let mut at = 0_u64;
        for extent in &self.trial {
            at = at.saturating_add(extent.len);
            joins.push(at);
        }
        // The last extent's end joins nothing.
        joins.pop();
        let mut stream = Assembled::new(self.src, &self.trial);
        let outcome =
            entropy::scan_watching(&mut stream, ByteOffset::new(0), at, &joins, self.scratch)?;
        Ok(outcome
            .is_complete()
            .then(|| (outcome.end.get(), outcome.seam_rows())))
    }

    /// Walks the chunks of the trial. Each carries a CRC, so the walk goes no
    /// further than what it verified.
    fn walk_chunks(&mut self) -> Result<Verdict, MediumError> {
        let length = total_len(&self.trial);
        let mut stream = Assembled::new(self.src, &self.trial);
        super::validate(
            Format::Png,
            &mut stream,
            ByteOffset::new(0),
            length,
            self.scratch,
        )
    }

    /// How far the worst join of a complete JPEG stands out, or `None` to
    /// refuse it (see [`MAX_SEAM_RATIO`]). One wrong join makes a file that
    /// never existed, so the worst decides.
    fn worst_seam(
        &mut self,
        extents: &[ByteRange],
        rows: &[u32],
    ) -> Result<Option<f32>, MediumError> {
        let length = total_len(extents);
        // A join with no row to look at, or a picture too large to draw, cannot
        // be judged, and what cannot be judged is refused.
        if rows.len() + 1 != extents.len() || length > decode::MAX_DECODE_BYTES as u64 {
            return Ok(None);
        }
        let mut bytes = Vec::with_capacity(usize::try_from(length).unwrap_or(0));
        Assembled::new(self.src, extents)
            .read_to_end(&mut bytes)
            .map_err(|source| MediumError::new(self.broken.header, source))?;
        self.cost.pixel_decodes = self.cost.pixel_decodes.saturating_add(1);
        let Some(decoded) = decode::decode_jpeg_luma(&bytes) else {
            return Ok(None);
        };
        self.cost.pixels = self
            .cost
            .pixels
            .saturating_add(u64::from(decoded.width).saturating_mul(u64::from(decoded.height)));
        Ok(decoded
            .worst_seam(rows)
            .filter(|worst| *worst <= MAX_SEAM_RATIO))
    }

    /// Looks for one second fragment, either side of the first.
    fn across_a_gap(&mut self) -> Result<Option<Joined>, MediumError> {
        if self.broken.break_at.get() >= self.medium_len {
            return Ok(None);
        }
        let limits = self.limits;
        let step = limits.block_bytes.max(1);
        let header = self.broken.header.get();
        let first_ends = self.first_ends();
        for (tried, &first_end) in first_ends.iter().enumerate() {
            // An equal share of what is left for each, so that the first cannot
            // spend it all.
            let share = limits
                .max_hypotheses
                .saturating_sub(self.cost.hypotheses)
                .div_ceil((first_ends.len() - tried) as u64);
            let ceiling = self.cost.hypotheses.saturating_add(share);
            if share == 0 {
                break;
            }
            let Some(decoder) = self.begin(first_end)? else {
                continue;
            };

            let nearest = limits.ceil(first_end.saturating_add(1));
            let furthest = nearest
                .saturating_add(limits.max_gap_bytes)
                .min(self.medium_len);
            let ahead = successors(Some(nearest), |at| at.checked_add(step))
                .take_while(|at| *at < furthest);
            // From behind the header a fragment can run on across it. `confirm`
            // refuses extents that overlap.
            let lowest = header
                .saturating_sub(limits.max_gap_bytes)
                .max(limits.search_floor);
            let behind = successors(limits.floor(header).checked_sub(step), |at| {
                at.checked_sub(step)
            })
            .take_while(|at| *at >= lowest);

            for start in ahead.chain(behind) {
                if self.cost.hypotheses >= ceiling {
                    break;
                }
                let Some(second) = self.rest_from(start) else {
                    continue;
                };
                self.cost.hypotheses += 1;
                if self.probe(&decoder, second)?.complete
                    && let Some(found) = self.confirm(second)?
                {
                    return Ok(Some(found));
                }
            }
        }
        Ok(None)
    }

    /// Extends the path by one fragment, every promising way, depth first,
    /// leaving the smoothest complete assembly met in `best`.
    ///
    /// `reached` is how far the path already carried the decoder, as
    /// [`Probed::progress`] counts it. What does not go beyond it is no
    /// continuation, and following it would let the search circle.
    fn grow(
        &mut self,
        decoder: &Decoder,
        reached: u64,
        free: &Free<'_>,
        best: &mut Option<Joined>,
    ) -> Result<(), MediumError> {
        if self.path.len() >= self.limits.max_fragments || self.is_spent() {
            return Ok(());
        }
        // The allocator was writing forward and took the nearest run it could.
        // In medium order the budget would go to whatever lies lowest on the
        // disk.
        let pivot = self
            .path
            .last()
            .map_or(0, |extent| extent.end_saturating().get());
        let width = if self.path.len() < MAX_BRANCHING_FRAGMENTS {
            MAX_BRANCH
        } else {
            1
        };
        let mut branches: Vec<(Probed, u64)> = Vec::with_capacity(width + 1);

        for start in nearest_first(free.candidates, pivot, self.limits.search_radius_bytes) {
            if self.is_spent() {
                break;
            }
            // Held by another recovery, or by this path already.
            if free.claimed.covers(start) || covers(&self.path, start) {
                continue;
            }
            let Some(second) = self.rest_from(start) else {
                continue;
            };
            self.cost.hypotheses += 1;
            let probed = self.probe(decoder, second)?;
            if probed.complete {
                if let Some(joined) = self.confirm(second)?
                    && best.as_ref().is_none_or(|best| joined.seam < best.seam)
                {
                    *best = Some(joined);
                }
            } else if probed.progress > reached {
                let at = branches.partition_point(|(kept, _)| kept.progress >= probed.progress);
                if at < width {
                    branches.insert(at, (probed, start));
                    branches.truncate(width);
                }
            }
        }

        for (probed, start) in branches {
            if self.is_spent() {
                break;
            }
            let Some(rest) = self.rest_from(start) else {
                continue;
            };
            // The fragment is as long as what the decoder consumed, rounded to
            // the grid. All of what it was offered would leave no place for the
            // next.
            let consumed = probed.consumed.saturating_sub(total_len(&self.path));
            let len = self
                .limits
                .floor(consumed)
                .max(self.limits.block_bytes.max(1))
                .min(rest.len);
            self.path.push(ByteRange::new(rest.start, len));
            if let Some(carried) = self.carry(decoder)? {
                self.grow(&carried, probed.progress, free, best)?;
            }
            self.path.pop();
        }
        Ok(())
    }
}

/// Where a path may still grow.
struct Free<'a> {
    /// Starts of the blocks that could hold image data, in medium order.
    candidates: &'a [ByteOffset],
    claimed: Claimed,
}

/// The bytes other recoveries account for.
///
/// The walk asks about each of the 65,536 blocks of a region, and on a terabyte
/// there are over a million ranges to ask about, so the answer takes
/// logarithmic time.
struct Claimed {
    /// Disjoint and ascending, so that at most one can contain an offset.
    ranges: Vec<ByteRange>,
}

impl Claimed {
    /// The set `extents` describes, sorted and merged.
    fn over(extents: &[ByteRange]) -> Self {
        let mut claims: Vec<ByteRange> = extents
            .iter()
            .copied()
            .filter(|range| range.len > 0)
            .collect();
        claims.sort_unstable();
        let mut ranges: Vec<ByteRange> = Vec::with_capacity(claims.len());
        for claim in claims {
            match ranges.last_mut() {
                Some(last) if claim.start <= last.end_saturating() => {
                    let end = last.end_saturating().max(claim.end_saturating());
                    last.len = end.get() - last.start.get();
                }
                _ => ranges.push(claim),
            }
        }
        Self { ranges }
    }

    /// Whether `at` falls inside any claimed range.
    fn covers(&self, at: u64) -> bool {
        let after = self.ranges.partition_point(|range| range.start.get() <= at);
        after
            .checked_sub(1)
            .and_then(|index| self.ranges.get(index))
            .is_some_and(|range| at < range.end_saturating().get())
    }
}

/// Candidates within `radius` of `pivot`, nearest first. They come in medium
/// order, so both sides are walked outwards from where `pivot` would be.
fn nearest_first(
    candidates: &[ByteOffset],
    pivot: u64,
    radius: u64,
) -> impl Iterator<Item = u64> + '_ {
    let away = move |at: u64| at.abs_diff(pivot);
    let split = candidates.partition_point(|at| at.get() < pivot);
    let (below, above) = candidates.split_at(split);
    let mut above = above
        .iter()
        .map(|at| at.get())
        .take_while(move |at| away(*at) <= radius)
        .peekable();
    let mut below = below
        .iter()
        .rev()
        .map(|at| at.get())
        .take_while(move |at| away(*at) <= radius)
        .peekable();
    std::iter::from_fn(move || match (above.peek(), below.peek()) {
        (Some(up), Some(down)) if away(*down) < away(*up) => below.next(),
        (None, _) => below.next(),
        _ => above.next(),
    })
}

/// Whether `at` falls inside any of `extents`.
fn covers(extents: &[ByteRange], at: u64) -> bool {
    extents
        .iter()
        .any(|extent| extent.start.get() <= at && at < extent.end_saturating().get())
}

/// Whether an extent list describes each byte at most once. A fragment proposed
/// behind the header can run on across it, and no allocator gives a file the
/// same bytes twice (`A-PROVENANCE`).
fn disjoint(extents: &[ByteRange]) -> bool {
    extents.iter().enumerate().all(|(index, first)| {
        extents[index + 1..]
            .iter()
            .all(|second| !first.overlaps(*second))
    })
}

/// Whether an allocator could have written the extents in this order.
///
/// Two extents that meet on the medium were one free run when the file was
/// written, and a run is filled forwards. So its pieces lie in the file in
/// order and together.
///
/// It gives away the right blocks in the wrong order: their bytes decode, and a
/// JPEG stores differences, which leaves no step at the join for the picture to
/// show.
fn runs_in_order(extents: &[ByteRange]) -> bool {
    extents.iter().enumerate().all(|(index, extent)| {
        let end = extent.end_saturating();
        // An extent may meet only the one that follows it in the file.
        extents
            .iter()
            .enumerate()
            .all(|(other, range)| other == index || other == index + 1 || range.start != end)
    })
}

/// The part of `path` from assembled offset `from` to its end.
fn tail_extents(path: &[ByteRange], from: u64) -> Vec<ByteRange> {
    let mut out = Vec::new();
    let mut at = 0_u64;
    for extent in path {
        let end = at.saturating_add(extent.len);
        if end > from {
            let skip = from.saturating_sub(at);
            out.push(ByteRange::new(
                ByteOffset::new(extent.start.get().saturating_add(skip)),
                extent.len.saturating_sub(skip),
            ));
        }
        at = end;
    }
    out
}

/// Cuts an extent list down to `length` bytes, where the decoder found the end
/// of the image. The manifest must not claim bytes the file does not contain.
fn trim_to(extents: &[ByteRange], length: u64) -> Vec<ByteRange> {
    let mut kept = Vec::with_capacity(extents.len());
    let mut remaining = length;
    for extent in extents {
        if remaining == 0 {
            break;
        }
        let take = extent.len.min(remaining);
        kept.push(ByteRange::new(extent.start, take));
        remaining -= take;
    }
    kept
}

/// Extents of a medium read as one stream, so that a decoder need not know the
/// bytes were ever apart. Offsets are those of the file: zero is its first
/// byte, wherever that lies.
#[derive(Debug)]
pub struct Assembled<'a, R> {
    src: &'a mut R,
    extents: &'a [ByteRange],
    /// Extent currently being read.
    index: usize,
    /// Bytes already produced from the current extent.
    consumed: u64,
    /// Whether the source is positioned for the current extent.
    positioned: bool,
}

impl<'a, R: Read + Seek> Assembled<'a, R> {
    /// Presents `extents` of `src` as one stream, in the given order. That is
    /// the order of the file, whose later bytes often lie at lower offsets.
    pub fn new(src: &'a mut R, extents: &'a [ByteRange]) -> Self {
        Self {
            src,
            extents,
            index: 0,
            consumed: 0,
            positioned: false,
        }
    }

    /// Total length of the assembled stream.
    #[must_use]
    pub fn len(&self) -> u64 {
        total_len(self.extents)
    }

    /// Whether the assembled stream holds no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Position in the assembled stream: bytes produced so far.
    fn position(&self) -> u64 {
        self.extents
            .iter()
            .take(self.index)
            .fold(0_u64, |sum, extent| sum.saturating_add(extent.len))
            .saturating_add(self.consumed)
    }
}

/// Length of an extent list. It saturates: one that overflows can only come
/// from a corrupt medium.
#[must_use]
fn total_len(extents: &[ByteRange]) -> u64 {
    extents
        .iter()
        .fold(0_u64, |sum, extent| sum.saturating_add(extent.len))
}

impl<R: Read + Seek> Read for Assembled<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(extent) = self.extents.get(self.index) else {
                return Ok(0);
            };
            let remaining = extent.len.saturating_sub(self.consumed);
            if remaining == 0 {
                self.index += 1;
                self.consumed = 0;
                self.positioned = false;
                continue;
            }
            if !self.positioned {
                let at = extent
                    .start
                    .checked_add(self.consumed)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "extent position overflows the medium's address space",
                        )
                    })?
                    .get();
                self.src.seek(SeekFrom::Start(at))?;
                self.positioned = true;
            }
            let want = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            if want == 0 {
                return Ok(0);
            }
            let read = self.src.read(&mut buf[..want])?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the medium ends inside an extent this file claims",
                ));
            }
            self.consumed = self.consumed.saturating_add(read as u64);
            return Ok(read);
        }
    }
}

impl<R: Read + Seek> Seek for Assembled<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.len().checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position().checked_add_signed(delta),
        };
        let Some(target) = target else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a position before the start of the assembled file",
            ));
        };

        // Extent lists are short: a fragment budget bounds them, or the run
        // count of a filesystem.
        let mut remaining = target;
        self.index = self.extents.len();
        self.consumed = 0;
        self.positioned = false;
        for (index, extent) in self.extents.iter().enumerate() {
            if remaining < extent.len {
                self.index = index;
                self.consumed = remaining;
                break;
            }
            remaining = remaining.saturating_sub(extent.len);
        }
        Ok(target)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.position())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// The walk carries a decoder over each fragment instead of decoding the
    /// path again, which is right only if both leave it in the same state. They
    /// are compared by what they are for: where the replay picks up, which
    /// extents it covers, and what they answer about the same continuations.
    #[test]
    fn carrying_the_decoder_matches_decoding_the_joined_path() {
        let block = blocks::BLOCK_BYTES;
        for sample in 0..8_u64 {
            let seed = 0x51ED_2A11_0000_0001_u64.wrapping_mul(sample + 1);
            let image = crate::fixture::images::photo_jpeg(640, 480, seed);
            let planted = crate::fixture::images::fragmented(
                96 * block,
                &image,
                &[4 * block, 24 * block],
                block,
            );
            let [prefix, second] = planted.extents[..] else {
                panic!("two fragments were planted, got {:?}", planted.extents);
            };
            let medium_len = planted.disk.len() as u64;
            let broken = Broken {
                header: prefix.start,
                break_at: prefix.end_saturating(),
                decoded_end: prefix.end_saturating(),
                format: Format::Jpeg,
                declared: None,
                decoded: 0,
                required: 0,
                restarts: 0,
            };
            let mut src = Cursor::new(planted.disk.as_slice());
            let mut scratch = Scratch::new();
            let mut search = Search::new(
                &mut src,
                broken,
                medium_len,
                Limits::default(),
                &mut scratch,
            );

            let parent = search
                .begin(prefix.end_saturating().get())
                .expect("in-memory read")
                .expect("the planted prefix decodes");
            search.path.push(second);
            let carried = search
                .carry(&parent)
                .expect("in-memory read")
                .expect("the planted assembly decodes");
            let whole = search
                .prepare()
                .expect("in-memory read")
                .expect("the planted assembly decodes");

            let state = |decoder: &Decoder| match decoder {
                Decoder::Jpeg { resume, replay } => (resume.replay_from(), replay.clone()),
                Decoder::Png => panic!("a JPEG path must prepare a JPEG decoder"),
            };
            assert_eq!(
                state(&whole),
                state(&carried),
                "sample {sample}: the carried decoder resumes elsewhere"
            );
            for step in 1..6_u64 {
                let start = second.start.get() + step * block as u64;
                let Some(trial) = search.rest_from(start) else {
                    continue;
                };
                let from_whole = search.probe(&whole, trial).expect("in-memory read");
                let from_carried = search.probe(&carried, trial).expect("in-memory read");
                assert_eq!(
                    from_whole, from_carried,
                    "sample {sample}: the two disagree about the continuation at {start}"
                );
            }
        }
    }
}
