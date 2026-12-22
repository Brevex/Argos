//! Measured recovery rates per fragmentation pattern — the phase's exit
//! criterion.
//!
//! Two different things are checked here, and only one of them is a threshold.
//!
//! **Zero false positives is absolute.** Every recovery this suite reports must
//! be byte-identical to the image that was planted. A tool that recovers more
//! by occasionally assembling bytes that were never a file is worse than one
//! that recovers less, because an examiner cannot tell the two results apart.
//!
//! **The recovery rate is measured, not assumed.** It is printed per pattern
//! and held to a documented floor, so a regression in the search shows up as a
//! failure rather than as quietly worse output. The floors are also what fixes
//! how wide the search may go: widening it past three fragments raised the
//! rates here and fabricated an answer, which is how the bound on it was
//! chosen.
//!
//! **What each pattern cost is printed beside what it recovered.** A rate on
//! its own cannot separate a search that reaches further from one that is
//! simply allowed to spend more, and the two call for opposite changes. The
//! cost is decode attempts — the quantity the stage's budget is denominated in
//! — counted whether or not the search found anything.

use std::fmt::Write as _;

use argos_core::ByteOffset;
use argos_core::Format;
use argos_engine::carve::Scratch;
use argos_engine::carve::reassemble::{self, Candidate, Cost, Limits};
use argos_engine::fixture::images::{
    Fragmented, fragmented, photo_jpeg, photo_jpeg_rgb, photo_jpeg_with_restarts,
};

/// Fragment grid the fixtures and the search share.
const BLOCK: usize = argos_engine::carve::blocks::BLOCK_BYTES;

/// Distinct seeded images per pattern. Enough that a rate means something
/// without making the suite slow.
const SAMPLES: usize = 8;

/// Frame the samples are encoded at, and its alternate colour model's.
///
/// Camera sizes, not fixture sizes. Three of the search's costs scale with the
/// frame rather than with the continuation being tested — a path decoded from
/// `SOI`, a complete assembly re-decoded, a frame rendered to pixels — and at
/// 640x480 all three are a rounding error. The seam measure that this suite's
/// zero-fabrication guarantee rests on has never been exercised at the
/// megapixel counts a real queue is made of, and a guarantee measured only
/// where the measure is cheap is a guarantee about the fixture.
const FRAME: (u16, u16) = (2048, 1536);

/// The alternate colour model's frame, a second real camera size so a rate is
/// not one geometry's luck.
const FRAME_RGB: (u16, u16) = (1600, 1200);

/// Free space beyond the last fragment, in blocks.
///
/// This is what the forward gap sweep spends its budget walking through when
/// the continuation is behind it rather than ahead, so a layout without it does
/// not pose the cost the field poses.
const TRAILING_BLOCKS: usize = 64;

/// One layout to attempt, and the ground truth to check any answer against.
struct Case {
    layout: Fragmented,
}

impl Case {
    /// Runs both reassembly techniques the way the engine does — gap search
    /// first, graph walk for what it cannot complete.
    ///
    /// The bytes are `Some` only when something was reported, whether right or
    /// wrong; the caller decides which it was. The cost is returned either way,
    /// because what a search costs when it finds nothing is most of what it
    /// costs on a real medium.
    fn attempt(&self) -> (Option<Vec<u8>>, Cost) {
        let mut src = self.layout.source();
        let mut scratch = Scratch::new();
        let medium_len = self.layout.disk.len() as u64;
        let header = ByteOffset::new(self.layout.extents[0].start.get());

        let Some(broken) =
            reassemble::locate_break(&mut src, header, Format::Jpeg, medium_len, &mut scratch)
                .expect("in-memory read")
        else {
            return (None, Cost::default());
        };

        let gap = reassemble::bifragment(
            &mut src,
            broken,
            medium_len,
            Limits::default(),
            &mut scratch,
        )
        .expect("in-memory read");
        let mut spent = gap.cost;

        let recovered = gap.reassembly.or_else(|| {
            let blocks = self.candidate_blocks();
            let walk = reassemble::parallel_unique_path(
                &mut src,
                &[broken],
                &blocks,
                &[],
                medium_len,
                Limits::default(),
                &mut scratch,
            )
            .expect("in-memory read");
            spent.merge(walk.cost);
            walk.assembled
                .into_iter()
                .next()
                .map(|(_, reassembly)| reassembly)
        });
        let Some(recovered) = recovered else {
            return (None, spent);
        };

        let mut bytes = Vec::with_capacity(usize::try_from(recovered.length).unwrap_or(0));
        for extent in &recovered.extents {
            let start = usize::try_from(extent.start.get()).expect("fixture offsets fit usize");
            let len = usize::try_from(extent.len).expect("fixture lengths fit usize");
            bytes.extend_from_slice(&self.layout.disk[start..start + len]);
        }
        (Some(bytes), spent)
    }

    fn candidate_blocks(&self) -> Vec<Candidate> {
        self.layout
            .disk
            .chunks(BLOCK)
            .enumerate()
            .map(|(index, block)| Candidate {
                start: ByteOffset::new((index * BLOCK) as u64),
                profile: argos_engine::carve::blocks::classify(block),
            })
            .filter(|candidate| candidate.profile.class.can_hold_image_data())
            .collect()
    }
}

/// What one pattern's samples came to.
struct Rate {
    pattern: &'static str,
    recovered: usize,
    fabricated: usize,
    total: usize,
    /// What the searches spent across every sample, found or not.
    cost: Cost,
}

impl Rate {
    fn percent(&self) -> usize {
        if self.total == 0 {
            return 0;
        }
        self.recovered * 100 / self.total
    }

    /// Decode attempts spent per image actually recovered.
    ///
    /// The rate alone cannot compare two searches: one that recovers as much
    /// while spending half the ceiling has room to search deeper, and one that
    /// matches it by spending everything does not. `None` when nothing was
    /// recovered, because a cost per recovery needs a recovery.
    fn per_recovery(&self) -> Option<u64> {
        (self.recovered > 0).then(|| u64::from(self.cost.hypotheses) / self.recovered as u64)
    }
}

/// Bytes rendered as whole mebibytes, for a table a person reads.
fn mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

/// One line per pattern: what it recovered, and what that cost.
fn render(rates: &[Rate]) -> String {
    let mut table = String::from("\nrecovery rate by fragmentation pattern\n");
    for rate in rates {
        let cost = rate
            .per_recovery()
            .map_or_else(|| "-".to_owned(), |per| per.to_string());
        let _ = writeln!(
            table,
            "  {:<30} {:>3}%   ({}/{} recovered, {} fabricated)   \
             {:>9} hypotheses, {:>8} per recovery",
            rate.pattern,
            rate.percent(),
            rate.recovered,
            rate.total,
            rate.fabricated,
            rate.cost.hypotheses,
            cost
        );
    }
    table
}

/// Where the time went, which the hypothesis count alone cannot say.
///
/// A hypothesis is a resumed probe over the bytes of one continuation. The
/// other three columns are the work that scales with the *image*: a path
/// decoded from `SOI` to prepare an oracle, a complete assembly re-decoded so
/// every splice is judged, and a frame rendered to pixels for the seam check.
/// On a small fixture they are a rounding error; the question this table exists
/// to answer is what they are at the size a real queue is made of.
fn render_cost(rates: &[Rate]) -> String {
    let mut table = String::from("\nwhere the search spent it\n");
    let _ = writeln!(
        table,
        "  {:<30} {:>10} {:>9} {:>7} {:>8} {:>7} {:>9} {:>7} {:>8}",
        "pattern",
        "hypoth",
        "probe MiB",
        "paths",
        "path MiB",
        "exact",
        "exact MiB",
        "frames",
        "Mpixels"
    );
    for rate in rates {
        let _ = writeln!(
            table,
            "  {:<30} {:>10} {:>9} {:>7} {:>8} {:>7} {:>9} {:>7} {:>8}",
            rate.pattern,
            rate.cost.hypotheses,
            mib(rate.cost.probe_bytes),
            rate.cost.path_decodes,
            mib(rate.cost.path_bytes),
            rate.cost.exact_decodes,
            mib(rate.cost.exact_bytes),
            rate.cost.pixel_decodes,
            rate.cost.pixels / 1_000_000,
        );
    }
    table
}

/// Blocks one fragment takes, matching how [`fragmented`] divides an image.
fn piece_blocks(image: &[u8], pieces: usize) -> usize {
    (image.len() / pieces / BLOCK).max(1)
}

/// Blocks the final fragment takes, which holds whatever the division left.
fn tail_blocks(image: &[u8], pieces: usize) -> usize {
    let per = piece_blocks(image, pieces) * BLOCK;
    (image.len() - per * (pieces - 1)).div_ceil(BLOCK)
}

/// A disk length and fragment starts for a layout laid out in file order.
///
/// `gaps` is the free space between consecutive fragments, in blocks, and it is
/// deliberately **not** scaled with the frame: how far apart an allocator left
/// two pieces is a property of the medium, not of the file it split. Holding it
/// fixed is what makes a larger frame show up as a costlier hypothesis rather
/// than as more of them, which is the whole point of measuring at this size.
fn forward(image: &[u8], lead: usize, gaps: &[usize]) -> (usize, Vec<usize>) {
    assert!(
        gaps.iter().all(|gap| *gap > 0),
        "a gap of zero blocks lays the file down contiguously, which is not a \
         fragmentation pattern: the validation pass would carve it whole and \
         reassembly would never see it"
    );
    let pieces = gaps.len() + 1;
    let piece = piece_blocks(image, pieces);
    let mut starts = Vec::with_capacity(pieces);
    let mut block = lead;
    for gap in gaps {
        starts.push(block * BLOCK);
        block += piece + gap;
    }
    starts.push(block * BLOCK);
    let end = block + tail_blocks(image, pieces) + TRAILING_BLOCKS;
    (end * BLOCK, starts)
}

/// A two-fragment layout whose *second* fragment sits before the first on the
/// medium — the case a forward gap search cannot reach at all.
fn backwards(image: &[u8], lead: usize, gap: usize) -> (usize, Vec<usize>) {
    let piece = piece_blocks(image, 2);
    let second = lead;
    let first = second + tail_blocks(image, 2) + gap;
    let end = first + piece + TRAILING_BLOCKS;
    (end * BLOCK, vec![first * BLOCK, second * BLOCK])
}

/// Fills a layout's unused space with a *different* photograph from the same
/// encoder.
///
/// This is the condition that defeats an entropy-only oracle, and it is the
/// modal real medium: one camera, one resolution, one quality setting, so
/// every file on the disk shares Huffman tables. A splice from one scan into
/// another therefore decodes cleanly and reaches the right MCU count. Only the
/// picture at the splice separates them, so a suite that plants one image in
/// noise is not testing the guarantee it asserts.
fn with_competing_photo(mut layout: Fragmented, decoy: &[u8], at: usize) -> Fragmented {
    let clashes = layout.extents.iter().any(|extent| {
        let start = usize::try_from(extent.start.get()).unwrap_or(0);
        let len = usize::try_from(extent.len).unwrap_or(0);
        start < at + decoy.len() && at < start + len
    });
    assert!(
        !clashes && at + decoy.len() <= layout.disk.len(),
        "the decoy must fit in the gap between the fragments, or the pattern is \
         not posing the case it claims: {} bytes at {at} in a {}-byte disk",
        decoy.len(),
        layout.disk.len()
    );
    layout.disk[at..at + decoy.len()].copy_from_slice(decoy);
    layout
}

/// Runs `SAMPLES` seeded layouts of one shape and scores them.
///
/// `restarts` is the encoder's restart interval in MCU rows, or zero for a
/// frame that declares none. It is a parameter because whether a frame carries
/// restart markers is the encoder's choice and not the medium's, and what that
/// choice is worth to a recovery is something this suite measures rather than
/// assumes.
///
/// Each sample searches a disk of its own, so they run side by side and are
/// scored in sample order.
fn measure(
    pattern: &'static str,
    restarts: u16,
    layout_of: impl Fn(&[u8], usize) -> Fragmented + Sync,
) -> Rate {
    let attempt = |sample: usize| {
        // A different image per sample, so a rate is not one image's luck.
        let seed = 0x51ED_2A11_0000_0001_u64.wrapping_mul(sample as u64 + 1);
        // Large enough that the deepest pattern still gives every fragment a
        // whole block, and alternating colour models so a rate is not one
        // encoder path's luck.
        let image = match (restarts, sample.is_multiple_of(2)) {
            (0, true) => photo_jpeg(FRAME.0, FRAME.1, seed),
            (0, false) => photo_jpeg_rgb(FRAME_RGB.0, FRAME_RGB.1, seed),
            (interval, true) => photo_jpeg_with_restarts(FRAME.0, FRAME.1, seed, interval),
            (interval, false) => photo_jpeg_with_restarts(FRAME_RGB.0, FRAME_RGB.1, seed, interval),
        };
        let case = Case {
            layout: layout_of(&image, sample),
        };
        let (outcome, spent) = case.attempt();
        (outcome, case.layout.planted_bytes(), spent)
    };
    let attempts: Vec<_> = std::thread::scope(|scope| {
        let attempt = &attempt;
        let running: Vec<_> = (0..SAMPLES)
            .map(|sample| scope.spawn(move || attempt(sample)))
            .collect();
        running
            .into_iter()
            .map(|sample| sample.join().expect("a sample must not panic"))
            .collect()
    });

    let mut recovered = 0;
    let mut fabricated = 0;
    let mut cost = Cost::default();
    for (sample, (outcome, planted, spent)) in attempts.into_iter().enumerate() {
        cost.merge(spent);
        match outcome {
            None => {}
            Some(bytes) if bytes == planted => recovered += 1,
            // Reported something that is not what was planted. This is the
            // outcome the whole design exists to make impossible.
            Some(bytes) => {
                let common = bytes
                    .iter()
                    .zip(&planted)
                    .take_while(|(got, want)| got == want)
                    .count();
                println!(
                    "  FABRICATED {pattern} sample {sample}: got {} bytes, planted {}, \
                     agree for {common}",
                    bytes.len(),
                    planted.len()
                );
                fabricated += 1;
            }
        }
    }
    Rate {
        pattern,
        recovered,
        fabricated,
        total: SAMPLES,
        cost,
    }
}

#[test]
fn recovery_rates_per_fragmentation_pattern() {
    let rates = vec![
        // Two fragments, the remainder landing just past the first — what an
        // allocator does when a short run was free nearby.
        measure("2 fragments, small gap", 0, |image, sample| {
            let (len, starts) = forward(image, 4, &[1 + sample]);
            fragmented(len, image, &starts, BLOCK)
        }),
        // Two fragments far apart, the remainder in a different region.
        measure("2 fragments, large gap", 0, |image, sample| {
            let (len, starts) = forward(image, 4, &[50 + sample * 4]);
            fragmented(len, image, &starts, BLOCK)
        }),
        // Three fragments, forward order.
        measure("3 fragments", 0, |image, sample| {
            let (len, starts) = forward(image, 4, &[12 + sample, 20 + sample]);
            fragmented(len, image, &starts, BLOCK)
        }),
        // Four fragments, forward order.
        measure("4 fragments", 0, |image, sample| {
            let (len, starts) = forward(image, 4, &[9 + sample, 21, 27]);
            fragmented(len, image, &starts, BLOCK)
        }),
        // The remainder stored *before* the header, which a forward gap search
        // cannot reach and only the graph walk can.
        measure("2 fragments, stored backwards", 0, |image, sample| {
            let (len, starts) = backwards(image, 8, 45 + sample);
            fragmented(len, image, &starts, BLOCK)
        }),
        // The same four-fragment layout, from an encoder that writes restart
        // markers. Whether one does is not the medium's choice, so this is not
        // an alternative to the pattern above but a measurement of what that
        // choice is worth: a marker resets the predictors and carries a cyclic
        // index, so a wrong splice is refused at the next interval boundary
        // instead of decoding on through whatever followed it on the medium.
        measure("4 fragments, restart markers", 4, |image, sample| {
            let (len, starts) = forward(image, 4, &[9 + sample, 21, 27]);
            fragmented(len, image, &starts, BLOCK)
        }),
        // The hard case: another photograph from the same encoder sits between
        // the fragments, sharing Huffman tables, so a wrong splice decodes.
        // The gap is sized to hold it, because that is what a gap between two
        // fragments of one file holds on a used medium: another file.
        measure("2 fragments, competing photo", 0, |image, sample| {
            let seed = 0x51ED_2A11_0000_0001_u64.wrapping_mul(sample as u64 + 1);
            let decoy = photo_jpeg(FRAME.0, FRAME.1, seed ^ 0xFFFF_FFFF_FFFF_FFFF);
            let gap = decoy.len().div_ceil(BLOCK) + 8;
            let (len, starts) = forward(image, 4, &[gap]);
            let after_first = starts[0] + piece_blocks(image, 2) * BLOCK;
            with_competing_photo(
                fragmented(len, image, &starts, BLOCK),
                &decoy,
                after_first + 4 * BLOCK,
            )
        }),
    ];

    let table = render(&rates);
    println!("{table}");
    println!("{}", render_cost(&rates));

    // The absolute requirement: nothing reported that was not planted.
    for rate in &rates {
        assert_eq!(
            rate.fabricated, 0,
            "{} fabricated {} of {} answers — a reassembly that is not the \
             planted bytes is worse than no reassembly at all\n{table}",
            rate.pattern, rate.fabricated, rate.total
        );
    }

    // The measured floors, recorded so a regression in the search fails here
    // rather than quietly shipping worse output. They are what the shipped
    // settings achieve at [`FRAME`], and they are lower than the same suite
    // reported at 640x480 — which is the point of measuring here.
    //
    // Two fragments is covered completely either way, forwards or backwards,
    // and the competing photograph does not defeat it: the seam measure holds
    // at camera resolution.
    //
    // Three and four both reach 87% at this frame, which took two changes and
    // neither was the seam check. Widening [`MAX_BRANCH`] to five is what
    // recovers them — at 640x480 three sufficed, and at camera resolution the
    // true continuation is crowded out of three by candidates from inside the
    // file's own other fragments. Carrying the decoder down the walk instead of
    // rebuilding it per node is what made five affordable: it re-decodes fewer
    // bytes at five than three did before.
    //
    // Neither pattern is complete, and the eighth sample of each is where the
    // walk still commits a wrong continuation past the depth it reconsiders.
    let floor_for = |pattern: &str| match pattern {
        "2 fragments, small gap"
        | "2 fragments, large gap"
        | "2 fragments, stored backwards"
        | "2 fragments, competing photo"
        // Complete, where the identical layout from an encoder that writes no
        // restart markers reaches 87% for ten times the bytes decoded.
        | "4 fragments, restart markers" => 100,
        // Three and four fragments alike: the depth the walk reconsiders to is
        // what separates them now, and it stops at three either way.
        _ => 87,
    };
    for rate in &rates {
        assert!(
            rate.percent() >= floor_for(rate.pattern),
            "{} recovered {}%, below the {}% this suite records\n{table}",
            rate.pattern,
            rate.percent(),
            floor_for(rate.pattern)
        );
    }
}
