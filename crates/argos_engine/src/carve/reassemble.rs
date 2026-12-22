//! Fragment reassembly: recovering images whose bytes are not contiguous.
//!
//! A contiguous carve recovers most images. The rest were split by a
//! filesystem that had no run long enough, and for those a signature and a
//! footer are not enough: the extents in between have to be *found*.
//!
//! Both searches here work the same way. Propose an extent list, hand it to
//! the format's own decoder through [`Assembled`], and keep only what decodes
//! end to end and looks like one picture at every join. Nothing is accepted
//! because it looked plausible.
//!
//! - [`bifragment`] covers the dominant real-world pattern — two fragments
//!   with a gap between them (Garfinkel, "Carving contiguous and fragmented
//!   files with fast object validation", DFRWS 2007).
//! - [`parallel_unique_path`] covers more than two, growing the best path from
//!   a header through blocks no other recovery has claimed (Pal, Sencar &
//!   Memon, DFRWS 2008; Pal & Memon, IEEE SPM 2009).
//!
//! Everything produced here is [`Confidence::Reassembled`] — below a
//! contiguous carve, because a reconstruction is a claim about which bytes
//! belong together, and that claim rests on the decoder accepting them rather
//! than on the medium having stored them side by side. The exact extent list
//! is recorded so the result is reproducible (A-PROVENANCE).
//!
//! [`Confidence::Reassembled`]: crate::finding::Confidence

use std::io::{self, Read, Seek, SeekFrom};
use std::iter::successors;

use serde::{Deserialize, Serialize};

use super::{Scratch, Verdict, blocks, decode, entropy, png};
use crate::finding::{ByteOffset, ByteRange, Format, MediumError, clears_floor};

/// Granularity of a fragment boundary.
///
/// Filesystems allocate in clusters, so a file's fragments start and end on
/// multiples of the cluster size. 4 KiB is the smallest cluster any filesystem
/// Argos handles uses, which makes it the safe search step: a coarser one
/// would step over real boundaries.
pub const BLOCK_BYTES: u64 = blocks::BLOCK_BYTES as u64;

/// Largest gap [`bifragment`] will search between two fragments.
///
/// Fragmentation happens because an allocator could not find one long enough
/// run; the second fragment usually lands within the same allocation region,
/// so gaps are small. Searching further multiplies the hypothesis count
/// without finding much, and every hypothesis is a full decode.
pub const MAX_GAP_BYTES: u64 = 64 * 1024 * 1024;

/// Largest number of fragments [`parallel_unique_path`] will assemble.
///
/// Real fragmented images run to a handful of pieces. The bound is what stops
/// a crafted medium from driving an unbounded search (A-BOUNDED-ALLOC).
pub const MAX_FRAGMENTS: usize = 16;

/// Largest number of decode attempts one reassembly may make.
///
/// This is what bounds the time a single fragmented candidate can take,
/// independent of anything read from the medium. It is set to what a complete
/// search proposes rather than below it, so a candidate whose remainder is on
/// the medium is not missed for want of budget: `MAX_PREFIX_CANDIDATES`
/// splices, each sweeping [`MAX_GAP_BYTES`] either side of the header in
/// [`BLOCK_BYTES`] steps, is 8 x 2 x 16384.
pub const MAX_HYPOTHESES: u64 = 262_144;

/// How far from the end of a path the walk looks for its continuation.
///
/// A fragmented file's pieces lie near one another: the allocator split it
/// because no single run was long enough, and took the nearest runs it had.
/// Beyond this the candidates are other files' blocks, and testing them costs
/// the budget the near ones need.
const SEARCH_RADIUS_BYTES: u64 = MAX_GAP_BYTES;

/// How far the stitch row may stand out before an assembly is refused.
///
/// The entropy decoder settles whether bytes decode; it cannot settle whether
/// they belong together, because two photographs from one camera share Huffman
/// tables and a splice between them decodes cleanly. What separates them is the
/// picture at the splice: a real image's rows change gradually, so the stitch
/// row is unremarkable against the block boundaries around it, while a spliced
/// one is decoded against the wrong predecessor and every column of it moves.
///
/// The measure scores a seamless frame at 1.0 by construction. Swept over 2264
/// block boundaries — eight subjects at four encoder qualities, plus chroma
/// subsampled frames — no seamless boundary reached 1.3. Two is above every one
/// of them with room for photographs more varied than a fixture, and the
/// measured recovery rates hold with nothing fabricated at it.
pub(super) const MAX_SEAM_RATIO: f32 = 2.0;

/// Candidate first-fragment ends tried per header.
///
/// The decoder's break point is an upper bound on where the first fragment
/// ends; the true boundary is the block boundary at or below it. Trying the
/// nearest few covers the case where the next fragment's bytes happened to
/// keep parsing for a while past the real splice.
const MAX_PREFIX_CANDIDATES: usize = 8;

/// Continuations one step keeps when its best candidate may be the wrong one.
///
/// Committing only the furthest-reaching fragment and never reconsidering
/// loses the path for good whenever the best candidate is not the true
/// continuation, which with three fragments happens often enough to cost most
/// of them. The value is measured on frames of camera resolution, where a
/// file's own later fragments crowd the true continuation out: keeping three
/// recovers 62% of three-fragment images and 25% of four, keeping five
/// recovers 87% of both with nothing fabricated. What more would cost is
/// hypotheses, and those are what the stage's time budget rations.
const MAX_BRANCH: usize = 5;

/// Fragments a path may hold and still have its steps reconsidered.
///
/// Every branch is another chance for an assembly that decodes and whose joins
/// look like a photograph's to be the wrong one, so how wide the search may go
/// is a question about what the joins can tell apart, not about the budget.
/// Measured against planted ground truth, three fragments is where that holds.
/// Branching at four produced an assembly of the right length, decoding end to
/// end, whose three joins all passed, and which was not the planted bytes; no
/// value of [`MAX_SEAM_RATIO`] refuses it without refusing true recoveries
/// too. Past this depth the walk commits its best candidate and does not look
/// back.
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
    /// Lowest offset a fragment may be proposed at.
    ///
    /// The searchable region's far end is `medium_len`; this is its near end.
    /// A caller serving the search from a held region sets both to the region,
    /// so no hypothesis asks for bytes it does not have.
    pub search_floor: u64,
    /// Offset the block grid is counted from.
    ///
    /// A filesystem allocates in units counted from *its own* start, not the
    /// medium's, so a volume that does not begin on a multiple of its cluster
    /// size puts every real fragment boundary off the absolute grid. Setting
    /// this to the volume's start is what makes the search step on the
    /// boundaries an allocator actually produced.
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
    /// Earliest offset at which the stream stopped being this file — the
    /// fragmentation point the decoder localized.
    pub break_at: ByteOffset,
    /// First byte past the last unit that decoded whole.
    ///
    /// `[header, decoded_end)` is the part of the image the medium still holds
    /// and the decoder confirmed, which is what a caller reports when the rest
    /// cannot be found. It is at or below [`Broken::break_at`], which marks
    /// where the stream stopped being this file rather than where the file
    /// stopped.
    pub decoded_end: ByteOffset,
    /// Format the header claimed.
    pub format: Format,
    /// Pixel dimensions the frame header declares, when the format states them
    /// before its data.
    ///
    /// Known without decoding anything, which is what makes it usable as a
    /// gate: a search can tell a photograph-sized frame from a cache entry for
    /// the cost of reading a header, and spend its budget accordingly.
    #[serde(flatten, with = "declared")]
    pub declared: Option<(u32, u32)>,
    /// Units of the image the decoder accounted for before it stopped — MCUs
    /// for JPEG. Zero for a format that does not count in them.
    pub decoded: u32,
    /// Units the whole image requires, in the same counting.
    pub required: u32,
    /// MCUs between the restart markers the frame declared, or zero when it
    /// declared none.
    ///
    /// A restart marker resets the DC predictors and carries a three-bit
    /// counter, so a fragment beginning after one is decodable without the
    /// fragment before it, and its position in the picture is constrained by
    /// which marker it is (Uzun & Sencar, 2015). Whether a frame carries them
    /// is a property of the encoder that wrote it, so this states how much of
    /// a medium a technique resting on them could reach.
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

    /// How much of the image the decoder reached, as a fraction.
    ///
    /// Zero when the image's size is unknown, so a caller cannot mistake "not
    /// counted" for "nothing decoded".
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

/// What one search produced and what it cost.
///
/// The cost is reported whether or not anything was found, because a caller
/// rationing a budget across a medium's candidates has to charge what a search
/// actually spent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    /// The image, when the decoder and the picture confirmed one.
    pub reassembly: Option<Reassembly>,
    /// What the search spent getting there.
    pub cost: Cost,
}

/// What a search spent, by the kind of work it spent it on.
///
/// [`Cost::hypotheses`] is the figure [`Limits::max_hypotheses`] rations, and
/// it counts probes only: a probe costs the bytes of the continuation it
/// appends. The rest count the work that scales with the *image* instead — a
/// path decoded from `SOI`, an assembly re-decoded exactly, a frame rendered
/// to pixels — which on camera-sized frames is most of what a search costs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    /// Continuations put to the decoder.
    pub hypotheses: u64,
    /// Bytes those continuations decoded before the decoder stopped.
    ///
    /// A wrong splice into a region packed with scans from the same encoder
    /// keeps decoding until something is illegal, so this is the figure that
    /// says whether the hypothesis count stands for the work or hides it.
    pub probe_bytes: u64,
    /// Paths decoded from their start, or carried on over a new fragment.
    pub path_decodes: u64,
    /// Bytes those path decodes covered.
    pub path_bytes: u64,
    /// Complete assemblies re-decoded from `SOI`, so that every join is judged
    /// rather than only the last.
    pub exact_decodes: u64,
    /// Bytes those exact decodes covered.
    pub exact_bytes: u64,
    /// Assemblies rendered to a luma plane to judge their joins.
    pub pixel_decodes: u64,
    /// Pixels those renders produced.
    pub pixels: u64,
}

impl Cost {
    /// Adds what another search spent.
    ///
    /// Saturating throughout: these count loops a medium's contents drive, and
    /// a total that wrapped would misreport a long run rather than fail it.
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

/// Locates the fragmentation point of a candidate that failed to carve.
///
/// The break point has to come from the decoder that actually reads the image
/// data, not from the marker grammar. Handed unknown bytes, the grammar reads
/// a segment length out of them and skips forward by up to 65533 — repeatedly
/// — so its idea of where the file stopped can sit tens of kilobytes past the
/// real splice, and every search that starts from it starts in the wrong
/// place. The entropy decoder stops on the byte where the data stopped being
/// this image.
///
/// `None` when the candidate is whole, when nothing decoded at all, or when
/// the frame uses a coding the entropy decoder cannot check — in each case
/// there is no fragmentation point to hand on.
///
/// # Errors
///
/// Fails only when reading or seeking `src` fails.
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
            // The size is read separately and cheaply: what a candidate
            // declares itself to be is what lets a search skip the icons and
            // cache entries that outnumber photographs on a used disk.
            let declared = png::header_dimensions(src, header, limit, scratch)?;
            // A PNG's per-chunk CRC32 stops the structural walk exactly where
            // the data stops being the file, so it needs no other decoder. It
            // counts verified bytes rather than picture units, so nothing is
            // claimed about how much of the picture that is.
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
/// The decoder stopped at [`Broken::break_at`], so the first fragment ends at
/// a block boundary at or below it, and the second starts at another block
/// boundary. Hypotheses are tried smallest gap first, because an allocator
/// that split a file usually put the remainder nearby: ahead of the first
/// fragment, then behind the header, which is where a remainder lands when the
/// allocator fills a hole it had passed over.
///
/// The second fragment is offered as running to the end of the searchable
/// region rather than to a located footer: the decoder is what knows where the
/// image ends, and the accepted extents are trimmed to the length it reports.
/// Enumerating footers instead would make the result depend on which of the
/// many false `FF D9` hits on a medium happened to be tried first.
///
/// # Errors
///
/// Fails only when reading or seeking `src` fails. A hypothesis that does not
/// decode is not an error — it is the expected outcome for most of them.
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

/// Grows the best extent path from one broken candidate, block by block.
///
/// `candidates` are the starts of the blocks that could hold image data, in
/// medium order: block classification is what makes the search finite.
///
/// `spoken_for` are extents another recovery accounts for, which must not be
/// offered here as free space. Two artifacts claiming the same bytes would be
/// two reports of one file that the merge step cannot collapse, because their
/// content hashes differ (A-PROVENANCE).
///
/// The walk does **not** stop at the first assembly that decodes. A shorter,
/// wrong path routinely decodes: splice a later fragment straight onto the
/// first and the decoder will often accept it, producing an image whose
/// remaining rows are reconstructed from mismatched coefficients. So every
/// complete assembly is scored by its joins, and the smoothest wins. A path
/// that never completes yields nothing.
///
/// # Errors
///
/// Fails only when reading or seeking `src` fails.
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
    // Every splice the break point allows, as the gap search tries them: a
    // walk that only ever tried the nearest block boundary could not reach the
    // file behind a break that parsed on past it.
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

/// What one hypothesis told the decoder.
///
/// Both figures are in the path's own coordinates, so a caller cannot tell an
/// answer that resumed inside the path from one that repeated it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Probed {
    /// How much of the file the decoder accounted for: MCUs for JPEG, bytes
    /// of verified structure for PNG. Comparable only within one format, and
    /// deliberately **not** a stream position — a position is inflated by the
    /// segment skips that unknown bytes provoke, so ranking candidates by one
    /// ranks them by where they sat on the disk.
    progress: u64,
    /// First byte past what the decoder consumed, which is what a committed
    /// fragment is trimmed to.
    consumed: u64,
    /// Whether that was all of the image.
    complete: bool,
}

/// A path prepared once, so that testing a continuation of it costs that
/// continuation's bytes rather than the path's.
///
/// Both searches ask the same question thousands of times over: given these
/// bytes so far, how far does appending those carry the decoder? Decoding
/// "these bytes so far" from `SOI` each time would make every answer cost the
/// path, which can be megabytes.
#[derive(Debug)]
enum Decoder {
    /// The entropy decoder stopped inside the path, ready to carry on.
    Jpeg {
        resume: Box<entropy::Resume>,
        /// The path from where the decoder stopped to its end. A resumed
        /// decode replays these before it reaches the continuation; they are
        /// at most one MCU's worth, since it stops at an MCU boundary.
        replay: Vec<ByteRange>,
    },
    /// A PNG needs none of this: its per-chunk CRC32 already makes a chance
    /// assembly impossible, and its walk is cheap enough to repeat.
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
    ///
    /// The break is an upper bound rather than the splice: a wrong
    /// continuation often parses on past the real boundary.
    fn first_ends(&self) -> Vec<u64> {
        let (header, break_at) = (self.broken.header.get(), self.broken.break_at.get());
        let step = self.limits.block_bytes.max(1);
        let mut ends: Vec<u64> = successors(Some(self.limits.floor(break_at)), |end| {
            end.checked_sub(step)
        })
        .take_while(|end| *end > header)
        .take(MAX_PREFIX_CANDIDATES)
        .collect();
        // A file whose header sits mid-block still has a first fragment; when
        // no block boundary falls inside it, the break point itself is the
        // only candidate.
        if ends.is_empty() && break_at > header {
            ends.push(break_at);
        }
        ends
    }

    /// Everything a fragment starting at `start` may run to.
    ///
    /// Capped by [`super::MAX_IMAGE_BYTES`], so a trial can never ask the
    /// decoder to walk the whole medium. `None` when nothing is left there.
    fn rest_from(&self, start: u64) -> Option<ByteRange> {
        let len = self
            .medium_len
            .saturating_sub(start)
            .min(super::MAX_IMAGE_BYTES);
        (len > 0).then(|| ByteRange::new(ByteOffset::new(start), len))
    }

    /// Starts the path over with a first fragment ending at `first_end`, and
    /// decodes it.
    ///
    /// `None` when nothing decodable starts there, which is the answer for
    /// most signature hits on a used medium.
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
        // Charged before the decode rather than after it, so a path that turns
        // out not to decode still shows what asking cost.
        self.cost.path_decodes = self.cost.path_decodes.saturating_add(1);
        self.cost.path_bytes = self.cost.path_bytes.saturating_add(length);
        let mut stream = Assembled::new(self.src, &self.path);
        let resume = entropy::resume_at(&mut stream, ByteOffset::new(0), length, self.scratch)?;
        Ok(resume.and_then(|resume| Decoder::stopped(resume, &self.path)))
    }

    /// Carries `decoder` on over the fragment the path has just gained.
    ///
    /// Only the path's tail and that fragment are decoded, which is what lets
    /// a search prepare a path per node without reading every byte again once
    /// per level.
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
        let (_, reached) = entropy::scan_resumed(resume, &mut stream, length, &[], self.scratch)?;
        // A fragment that carried the decoder past no MCU boundary leaves it
        // where it stood, and what it replays grows by the fragment.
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
                    entropy::scan_resumed(resume, &mut stream, length, &[], self.scratch)?;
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
        // What this probe read, not where it landed in the path: the replay is
        // decoded again every time and is part of what the probe costs.
        self.cost.probe_bytes = self.cost.probe_bytes.saturating_add(read);
        Ok(probed)
    }

    /// Decodes the path followed by `second` from its start, and judges every
    /// join by the picture there.
    ///
    /// A probe cannot see the joins before the point it resumed at, and an
    /// assembly is only a file when *every* join holds — so what is cheap
    /// answers "how far", and what is exact answers "is it".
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
            // Its per-chunk CRC32 already proves the pieces belong together.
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

    /// Runs the PNG chunk walk over the trial. Every chunk carries a CRC32, so
    /// the position it reaches is bounded by verified structure.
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

    /// How far the worst join of a complete JPEG assembly stands out.
    ///
    /// `None` refuses it. The entropy decoder has settled that the bytes
    /// decode; the picture settles whether they are one file, which decoding
    /// alone cannot (see [`MAX_SEAM_RATIO`]). A single wrong join makes the
    /// result a file that never existed, so the worst one decides.
    fn worst_seam(
        &mut self,
        extents: &[ByteRange],
        rows: &[u32],
    ) -> Result<Option<f32>, MediumError> {
        let length = total_len(extents);
        // A join the decoder never crossed produced no row to look at, and an
        // unjudged join is exactly what a fabrication hides behind. An image
        // too large to render cannot be judged either.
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
            // Each prefix gets a share of what is left, so an early one that
            // finds nothing cheaply does not deny a later one its turn — and
            // whatever it leaves unspent rolls forward.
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
            // A fragment proposed behind the header still runs forward from
            // there, so it may reach back across it; an assembly whose extents
            // overlap is refused rather than reported.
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
    /// [`Probed::progress`] counts it. A branch that does not beat it is not a
    /// continuation, and following one would let the search circle.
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
        // A file's next fragment lies near the end of its last one: the
        // allocator was writing forward and took the nearest run it could.
        // Sweeping the candidates in medium order instead would spend the
        // whole budget on whatever sits lowest on the disk.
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
            // Before the tests below, not after them: a spent budget must end
            // the loop rather than go on paying for questions whose answers it
            // can no longer act on.
            if self.is_spent() {
                break;
            }
            // A block inside an extent this path already holds, or one another
            // recovery claimed, is not free space. The whole range is tested,
            // not the start offset, so that no path reads the same bytes twice
            // and reports a layout no allocator could have produced.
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
            // Commit the fragment at the length the decoder consumed, rounded
            // to the grid. Left at the full tail it was offered, it would
            // swallow the rest of the medium and no further fragment could
            // ever be reached.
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

/// The bytes some other recovery already accounts for, answered in log time.
///
/// The walk asks "is this block spoken for?" once per candidate block — up to
/// 65,536 of them for a 256 MiB region — about a set that holds one extent per
/// artifact the run has recovered, which on a terabyte is over a million.
/// Scanning the list per question would make the stage cost the *product* of
/// the two.
struct Claimed {
    /// Disjoint ranges in ascending order, so that at most one can contain any
    /// offset.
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

/// Candidates ordered by distance from `pivot`, nearest first, within
/// `radius`.
///
/// The list is in medium order, so the nearest is found by binary search and
/// the two sides are walked outwards together.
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

/// Whether an extent list describes each byte at most once.
///
/// A trial fragment runs forward to the end of the searchable region, so one
/// proposed behind the header can reach back over it. Extents that overlap
/// describe a layout no allocator produced, and reporting them would claim the
/// same bytes twice (`A-PROVENANCE`).
fn disjoint(extents: &[ByteRange]) -> bool {
    extents.iter().enumerate().all(|(index, first)| {
        extents[index + 1..]
            .iter()
            .all(|second| !first.overlaps(*second))
    })
}

/// Whether the extents describe a layout an allocator could have written.
///
/// Two extents that meet on the medium — one ending exactly where the next
/// begins — were one free run when the file was written, and an allocator
/// filling a run fills it forwards. So a run may appear in a file split into
/// pieces only if those pieces stay in run order and stay together; anything
/// else describes an allocator that seeked backwards inside a run it was
/// already writing into.
///
/// This is the tell of a reassembly built from the right blocks in the wrong
/// order, which the entropy decoder cannot see at all — the bytes decode, and
/// JPEG's differential DC coding leaves no step at the join for a picture
/// measure to find either.
fn runs_in_order(extents: &[ByteRange]) -> bool {
    extents.iter().enumerate().all(|(index, extent)| {
        let end = extent.end_saturating();
        // Meeting the fragment that follows it in the file is the one legal
        // way for an extent to meet another.
        extents
            .iter()
            .enumerate()
            .all(|(other, range)| other == index || other == index + 1 || range.start != end)
    })
}

/// The part of `path` from assembled offset `from` to its end.
///
/// A resume point sits inside one of the path's extents, so the extent holding
/// it is cut and the rest are carried whole.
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

/// Cuts an extent list down to exactly `length` bytes.
///
/// A trial fragment runs to a candidate end of file, which is usually past the
/// image's real end; the decoder reports where that end actually is, and the
/// recorded extents must describe the image and nothing more, or the manifest
/// would claim bytes the file does not contain.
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

/// A list of source extents presented as one contiguous byte stream.
///
/// This is what lets a hypothesis be tested: a format state machine
/// validates the proposed extents without knowing the bytes were ever
/// apart. Offsets addressed through it are **file offsets**, not medium
/// offsets — position zero is the file's first byte, wherever it lives.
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
    /// Presents `extents` of `src`, in the given order, as one stream.
    ///
    /// The order is the file's order, which is not necessarily the medium's:
    /// a fragmented file's later bytes routinely sit at a lower offset than
    /// its earlier ones.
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

/// Total length of an extent list, saturating rather than wrapping on a length
/// that could only come from a corrupt medium.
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

        // Walk to the extent holding `target`. Extent lists are bounded by the
        // caller (a fragment budget, or a filesystem's own run count), so this
        // stays short.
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

    /// Carrying the decoder over a committed fragment must leave it in the
    /// state decoding the joined path from `SOI` would have left it in.
    ///
    /// This is what licenses the saving: the walk prepares a decoder per node,
    /// and carrying its parent's costs the fragment rather than the path — but
    /// only if the two are the same decoder. They are compared by what they
    /// are for: where the replay picks up, which extents it covers, and the
    /// answer they give to the same continuations.
    #[test]
    fn carrying_the_decoder_matches_decoding_the_joined_path() {
        let block = blocks::BLOCK_BYTES;
        for sample in 0..8_u64 {
            let seed = 0x51ED_2A11_0000_0001_u64.wrapping_mul(sample + 1);
            // The prefix is the first fragment and the continuation is the
            // second, so the joined path is a real two-fragment assembly.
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
