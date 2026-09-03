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

use argos_carve::fixture::{Fragmented, fragmented, photo_jpeg, photo_jpeg_rgb};
use argos_carve::reassemble::{self, Candidate, Limits};
use argos_carve::{Format, Scratch};
use argos_core::ByteOffset;

/// Fragment grid the fixtures and the search share.
const BLOCK: usize = argos_carve::classify::BLOCK_BYTES;

/// Distinct seeded images per pattern. Enough that a rate means something
/// without making the suite slow.
const SAMPLES: usize = 8;

/// One layout to attempt, and the ground truth to check any answer against.
struct Case {
    layout: Fragmented,
}

impl Case {
    /// Runs both reassembly techniques the way the engine does — gap search
    /// first, graph walk for what it cannot complete.
    ///
    /// The bytes are `Some` only when something was reported, whether right or
    /// wrong; the caller decides which it was. The hypothesis count is returned
    /// either way, because what a search costs when it finds nothing is most of
    /// what it costs on a real medium.
    fn attempt(&self) -> (Option<Vec<u8>>, u32) {
        let mut src = self.layout.source();
        let mut scratch = Scratch::new();
        let medium_len = self.layout.disk.len() as u64;
        let header = ByteOffset::new(self.layout.extents[0].start.get());

        let Some(broken) =
            reassemble::locate_break(&mut src, header, Format::Jpeg, medium_len, &mut scratch)
                .expect("in-memory read")
        else {
            return (None, 0);
        };

        let gap = reassemble::bifragment(
            &mut src,
            broken,
            medium_len,
            Limits::default(),
            &mut scratch,
        )
        .expect("in-memory read");
        let mut spent = gap.hypotheses;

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
            spent += walk.hypotheses;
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
                profile: argos_carve::classify::classify(block),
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
    /// Decode attempts spent across every sample, found or not.
    hypotheses: u64,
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
        (self.recovered > 0).then(|| self.hypotheses / self.recovered as u64)
    }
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
            rate.hypotheses,
            cost
        );
    }
    table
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
fn with_competing_photo(mut layout: Fragmented, seed: u64) -> Fragmented {
    let decoy = photo_jpeg(640, 480, seed ^ 0xFFFF_FFFF_FFFF_FFFF);
    // Drop it into the gap between the planted fragments, block-aligned like a
    // neighbouring file would be.
    let gap = 24 * BLOCK;
    if gap + decoy.len() <= layout.disk.len() {
        let clashes = layout.extents.iter().any(|extent| {
            let start = usize::try_from(extent.start.get()).unwrap_or(0);
            let len = usize::try_from(extent.len).unwrap_or(0);
            start < gap + decoy.len() && gap < start + len
        });
        if !clashes {
            layout.disk[gap..gap + decoy.len()].copy_from_slice(&decoy);
        }
    }
    layout
}

/// Runs `SAMPLES` seeded layouts of one shape and scores them.
fn measure(pattern: &'static str, layout_of: impl Fn(&[u8], usize) -> Fragmented) -> Rate {
    let mut recovered = 0;
    let mut fabricated = 0;
    let mut hypotheses = 0_u64;
    for sample in 0..SAMPLES {
        // A different image per sample, so a rate is not one image's luck.
        let seed = 0x51ED_2A11_0000_0001_u64.wrapping_mul(sample as u64 + 1);
        // Large enough that the deepest pattern still gives every fragment a
        // whole block, and alternating colour models so a rate is not one
        // encoder path's luck.
        let image = if sample % 2 == 0 {
            photo_jpeg(640, 480, seed)
        } else {
            photo_jpeg_rgb(512, 384, seed)
        };
        let case = Case {
            layout: layout_of(&image, sample),
        };
        let (outcome, spent) = case.attempt();
        hypotheses += u64::from(spent);
        match outcome {
            None => {}
            Some(bytes) if bytes == case.layout.planted_bytes() => recovered += 1,
            // Reported something that is not what was planted. This is the
            // outcome the whole design exists to make impossible.
            Some(bytes) => {
                let planted = case.layout.planted_bytes();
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
        hypotheses,
    }
}

#[test]
fn recovery_rates_per_fragmentation_pattern() {
    let rates = vec![
        // Two fragments, the remainder landing just past the first — what an
        // allocator does when a short run was free nearby.
        measure("2 fragments, small gap", |image, sample| {
            fragmented(
                96 * BLOCK,
                image,
                &[4 * BLOCK, (10 + sample) * BLOCK],
                BLOCK,
            )
        }),
        // Two fragments far apart, the remainder in a different region.
        measure("2 fragments, large gap", |image, sample| {
            fragmented(
                160 * BLOCK,
                image,
                &[4 * BLOCK, (60 + sample * 4) * BLOCK],
                BLOCK,
            )
        }),
        // Three fragments, forward order.
        measure("3 fragments", |image, sample| {
            fragmented(
                160 * BLOCK,
                image,
                &[4 * BLOCK, (20 + sample) * BLOCK, (44 + sample * 2) * BLOCK],
                BLOCK,
            )
        }),
        // Four fragments, forward order.
        measure("4 fragments", |image, sample| {
            fragmented(
                200 * BLOCK,
                image,
                &[
                    4 * BLOCK,
                    (16 + sample) * BLOCK,
                    (40 + sample) * BLOCK,
                    (70 + sample) * BLOCK,
                ],
                BLOCK,
            )
        }),
        // The remainder stored *before* the header, which a forward gap search
        // cannot reach and only the graph walk can.
        measure("2 fragments, stored backwards", |image, sample| {
            fragmented(
                96 * BLOCK,
                image,
                &[(60 + sample) * BLOCK, 8 * BLOCK],
                BLOCK,
            )
        }),
        // The hard case: another photograph from the same encoder sits between
        // the fragments, sharing Huffman tables, so a wrong splice decodes.
        measure("2 fragments, competing photo", |image, sample| {
            let seed = 0x51ED_2A11_0000_0001_u64.wrapping_mul(sample as u64 + 1);
            with_competing_photo(
                fragmented(
                    160 * BLOCK,
                    image,
                    &[4 * BLOCK, (60 + sample * 4) * BLOCK],
                    BLOCK,
                ),
                seed,
            )
        }),
    ];

    let table = render(&rates);
    println!("{table}");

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
    // rather than quietly shipping worse output.
    //
    // Two and three fragments are covered completely, forwards or backwards:
    // the walk reconsiders its steps up to `MAX_BRANCHING_FRAGMENTS`, so a step
    // whose best candidate is not the true continuation no longer loses the
    // path, and the seam measure no longer refuses the correct assembly when
    // the splice lands on an edge in the picture.
    //
    // Past that depth the walk commits and does not look back. Branching at
    // four costs twice the hypotheses and recovers nothing more, so the bound
    // stays where it is.
    let floor_for = |pattern: &str| match pattern {
        "2 fragments, small gap"
        | "2 fragments, large gap"
        | "2 fragments, stored backwards"
        | "2 fragments, competing photo"
        | "3 fragments" => 100,
        // Reached only by the greedy tail of the walk, so it is the pattern
        // this suite covers least — held at what it measures so a regression
        // shows, not at zero.
        _ => 20,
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
