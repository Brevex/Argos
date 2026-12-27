---
name: argos-recovery-algorithms
description: Use BEFORE implementing or modifying any recovery technique — residue sweep, NTFS/ext4/FAT/APFS/btrfs deleted-file recovery, JPEG/PNG validation state machines, where a piece can begin, putting photographs and PNGs together from pieces — so the implementation follows the written spec instead of improvising. Covers A-ALGORITHM-FROM-SPEC.
---

# Recovery algorithms

Read [reference.md](reference.md) for the specs. This file is the decision layer.

## One rule

`A-ALGORITHM-FROM-SPEC` — every recovery technique in Argos is implemented from the written
specification in [reference.md](reference.md), which fixes terminology, invariants and the
literature it derives from. If the implementation needs to deviate (a better bound, a simplification,
a case the spec missed), **update the spec in the same change**, then implement. An algorithm that
exists only in code drifts, and two agents will implement it two ways.

## What lives in the spec file

| Spec | Used by stage |
| --- | --- |
| Acquisition (multi-pass imaging) | A |
| Residue sweep (orphaned volume anchors after re-formats) | B |
| Which volumes are of today, and the files that a format took with the others | B, C |
| NTFS deleted and orphaned MFT records, `$I30` slack, change journal | C |
| ext4 backup superblocks, inode tables, jbd2 journal inode mining | C |
| FAT/exFAT deleted dirents + contiguity assumption | C |
| APFS former tree blocks, object maps, containers without a superblock | C |
| btrfs backup roots, chunk map, stale copy-on-write tree blocks | C |
| JPEG validation state machine (+ EXIF thumbnails) | D |
| PNG validation state machine | D |
| Where a piece of a JPEG can begin | E |
| Evidence of the picture, index of a medium, pixels at a join, a photograph in pieces | E |
| A photograph with a part gone | E |
| A PNG in pieces | E |
| A known reference (grafting) | by hand |
| Confidence tiers and finding merge/dedup | F |

When implementing, also invoke `argos-ondisk-parsing` (the parsers these specs need) and
`argos-evidence-handling` (the values they consume).

## Full text

[reference.md](reference.md) — `A-ALGORITHM-FROM-SPEC` plus the specs above.
