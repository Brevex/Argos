---
name: argos-ml-triage
description: Use BEFORE writing or reviewing anything in `argos_engine/src/triage.rs` — the rules that label a picture, their thresholds, perceptual-hash duplicates, the order of the results — or proposing a model for any of it. Covers A-MODEL-PINNED, A-TRIAGE-NOT-VERDICT, A-INFERENCE-PURE-RUST, A-EVAL-GATED.
---

# Triage

Read [reference.md](reference.md) for the full rule text. This file is the decision layer.

Triage labels a recovered picture (photograph or synthetic asset), groups near duplicates and orders
the results. It saves the examiner's time and never decides what the examiner sees. It is
deterministic image statistics: there is no model. A picture that lost its end is labelled by the
rows it still has, and compared with none.

## The boundary that must never move

`A-TRIAGE-NOT-VERDICT` — a label is something written beside an artifact. It may sort, group and
narrow a view. It may **never** keep an artifact out of the manifest, skip its recovery or delete
it. The structure says so: triage is given the bytes of artifacts already stored and hashed, and
what it returns is an `Annotation`, which holds nothing that could remove one.

## Operational rules

- `A-MODEL-PINNED` — a label can be reproduced only by the rules that gave it, so every manifest
  records `RULES_VERSION`. Change it with every rule and every threshold.
- `A-EVAL-GATED` — `crates/argos_engine/tests/triage.rs` holds the precision and recall of the rules
  over a labelled corpus, and shows that every threshold lies between what photographs and assets
  measure. Thresholds are named constants that say how they were derived (`M-DOCUMENTED-MAGIC`).
- `A-INFERENCE-PURE-RUST` — should a model ever return, it runs in pure Rust. A native runtime is an
  architecture decision, because `unsafe` is confined to `argos_device`.

## Also invoke

`rust-performance`, because every stored picture is decoded once for this; `argos-evidence-handling`,
because decoded pixels are recovered content (`A-NO-CONTENT-IN-LOGS`).

## Full rule text

[reference.md](reference.md) — `A-MODEL-PINNED`, `A-TRIAGE-NOT-VERDICT`,
`A-INFERENCE-PURE-RUST`, `A-EVAL-GATED`.
