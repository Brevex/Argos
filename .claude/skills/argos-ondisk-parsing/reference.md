# On-disk structure parsing — full rule text

Argos-specific rules (`A-*` namespace). Index: [../../guidelines-index.md](../../guidelines-index.md).

## Parsers contain no unsafe code (A-PARSER-SAFE) { #A-PARSER-SAFE }

<why>parsers process hostile bytes; combining that with `unsafe` multiplies risk for a decoding
speedup that has never been the bottleneck.</why>

On-disk structures are decoded with explicit, checked, endian-aware reads:

```rust,ignore
let bytes_per_sector = buf
    .get(BPB_BYTES_PER_SECTOR..BPB_BYTES_PER_SECTOR + 2)
    .map(|b| u16::from_le_bytes([b[0], b[1]]))
    .ok_or_else(|| NtfsParseError::truncated("boot sector", buf.len()))?;
```

- Never cast or transmute a byte buffer to a `#[repr(C)]` layout struct — alignment and validity
  of hostile bytes cannot be guaranteed, and per project policy `unsafe` exists only in
  `argos_device` (`M-UNSAFE`, CLAUDE.md).
- Field offsets are named constants carrying the on-disk meaning and the specification source in
  their doc comment (`M-DOCUMENTED-MAGIC`).
- One set of checked reads over `&[u8]` serves every reader (`argos_engine/src/fs.rs`), so that call
  sites stay terse. It answers `None` for what lies outside the bytes and never panics.

## Parser memory use is bounded by the format, not the medium (A-BOUNDED-ALLOC) { #A-BOUNDED-ALLOC }

<why>a single crafted 64-bit length field must not be able to OOM the scan of a 4 TB disk.</why>

Every allocation and every accumulation inside a parser is capped by a named constant justified by
the format specification (e.g. an MFT record is ≤ 4 KiB by definition; a PNG chunk length is
≤ 2³¹−1 by spec, but Argos caps decompressed IDAT accumulation far lower per pass). Values that
exceed the cap fail that object's parse; they never grow the cap. Streaming beats buffering
wherever the format allows it.

## Every reader is tried on damaged input from day one (A-HOSTILE-EVERY-PARSER) { #A-HOSTILE-EVERY-PARSER }

<why>checked reads are meant to make hostile input *return errors*; only hostile input shows that
they do.</why>

Each public entry point that reads bytes from a medium, an image or a session has a test in
`crates/argos_engine/tests/hostile.rs`, committed in the same change that introduces the reader. The
test gives:

- the reader, as a function of `&[u8]` that also asserts what holds of any answer: no more files
  than the input has room for, no offset past its end, no record reported twice;
- the valid inputs that take it furthest, from the fixture builders (`A-FIXTURE-BUILDER`);
- the checksums over them, so that a damaged field reaches the reader and not just its checksum;
- where the format has tables or trees to abuse, one input that abuses them: a table that claims
  itself, a node that names itself.

The map of a copy is the one format that `argos_device` reads. Its test is in
`crates/argos_device/tests/device.rs`, since the engine does not know that crate.

The damage is the same for every reader and on every run: cuts, extreme values in every field,
stretches copied over others, and several of these at once from fixed seeds. For any of it the
reader returns `Ok` or `Err`, having gone over the input a few times at most and held no more memory
than its size justifies: no panic, no hang. A failure prints the input and the damage that repeat it.

When a reader gains a check that a small input can trip, take it out once and see this test fail.
`cargo test` runs it on every platform, and the `hostile` lane runs it for longer with the address
space capped.

## Every parser ships a fixture builder and corrupt-input tests (A-FIXTURE-BUILDER) { #A-FIXTURE-BUILDER }

<why>real corrupt media is what Argos exists for; a parser tested only on well-formed input is
untested.</why>

Alongside each parser lives a builder (behind `test-util`, per `M-TEST-UTIL`) able to produce:

- a minimal valid instance of the structure;
- systematically corrupt variants: truncation at each field boundary, each length/count field
  overflowed, cross-references cycled, and the structure zero-filled;
- composed fixtures (a structure embedded at an arbitrary offset in a larger image).

The parser's test suite exercises all of these as first-class named tests asserting the specific
`Err` classification, not just "doesn't crash" (`M-TAUTOLOGICAL-TESTS` applies: assert the
property, not the parser's branch structure).
