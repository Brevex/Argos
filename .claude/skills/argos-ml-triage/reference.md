# Triage — full rule text

Argos-specific rules (`A-*` namespace). Index: [../../guidelines-index.md](../../guidelines-index.md).

## What labels a picture is pinned and offline (A-MODEL-PINNED) { #A-MODEL-PINNED }

<why>a forensic tool must be reproducible and offline; a procedure fetched or swapped at run time
makes its results neither.</why>

- The rules are in the source tree the program was built from, and every manifest records which
  version of them labelled it (`RULES_VERSION`). The version changes with every rule and every
  threshold.
- Nothing is loaded or downloaded to label a picture, so there is nothing that can fail to load.
- A model, should one return, is a local file whose SHA-256 and version are constants in the source
  tree and are recorded in the manifest. When it does not match, triage is off for that scan, the
  manifest says so, and the scan goes on.

## Triage orders, it never decides (A-TRIAGE-NOT-VERDICT) { #A-TRIAGE-NOT-VERDICT }

<why>a false negative that hides or deletes a recovered photograph destroys evidence, and no
classifier is reliable enough to be given that power.</why>

- An artifact is hashed, stored and recorded before anything looks at its pixels. What triage
  returns is an `Annotation`: a label, what decided it, a perceptual hash, the artifact it repeats,
  and its place in a list.
- No function skips, omits or deletes by label. The terminal and the window may sort, group and
  narrow a view; the manifest stays complete whatever they show.
- What is recorded and not written is settled by declared sizes alone, before a label is known: that
  of the picture, and for the thumbnail of a photograph that did not come back whole that of the
  photograph. The record keeps the extents, so a scan with a lower floor finds the same bytes.
- A picture that did not decode, or that no rule settles, is presented as it is. An unclear label
  must never cost evidence.

## Inference is pure Rust (A-INFERENCE-PURE-RUST) { #A-INFERENCE-PURE-RUST }

<why>the safety of this project rests on `unsafe` being in `argos_device` alone; a native inference
runtime would be the largest exception to that, and one nobody here could audit.</why>

There is no inference today: labels are image statistics, and reach a precision and a recall of 1.0
over the corpus of `A-EVAL-GATED`. This rule governs what may be introduced. A native runtime
(onnxruntime, libtorch) requires revisiting the policy on `unsafe`, in the open. It is an
architecture decision and not a new dependency.

## Rules and thresholds are gated by an evaluation (A-EVAL-GATED) { #A-EVAL-GATED }

<why>a threshold moved by eye silently changes what an examiner looks at first; only a fixed set of
labelled pictures makes the trade visible.</why>

- The corpus is generated (`argos_engine::fixture::images`), labelled, and divided into slices:
  photographs, greyscale ones among them, and icons, sprites, user interface and web graphics,
  large ones among them. `crates/argos_engine/tests/triage.rs` holds the precision and the recall
  over all of it.
- **A threshold is derived from one range of the generator and judged on another.** Fitted to the
  pictures that judge it, nothing would judge it. `mod thresholds` in that test prints what each
  feature measures over its own range, and fails when a threshold no longer lies between
  photographs and assets.
- **A threshold leans to the side of the cheaper error.** A photograph labelled an asset may never
  be looked at; an asset labelled a photograph costs one glance. Each constant in `triage.rs` says
  what lies on both sides of it.
- **A slice is a claim about what was tested.** A shape of picture with no slice has no evidence
  behind it.
- **The corpus is synthetic.** That makes it reproducible, and limits what it proves: it guards the
  rules against regressions and does not measure real media.
