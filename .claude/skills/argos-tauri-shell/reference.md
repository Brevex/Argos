# Tauri shell — full rule text

Argos-specific rules (`A-*` namespace). Index: [../../guidelines-index.md](../../guidelines-index.md).

## The shell contains no domain logic (A-SHELL-NO-DOMAIN) { #A-SHELL-NO-DOMAIN }

<why>duplicated recovery logic in a UI drifts from the engine and turns the presentation layer
into a second, unreviewed implementation of forensics.</why>

The guarantee is the dependency graph, not a reading of the code: `argos_ui` depends on
`argos_ipc` and Tauri, and on nothing else from this project. It cannot call a carver, a
filesystem parser or the confidence model because it does not link them. A change that adds an
engine crate to its manifest is the thing to reject; everything below follows from not doing
that.

`argos_ui` — its Rust side, its frontend, and any glue — contains no parsing, no carving, no
scoring, no filesystem knowledge, no confidence rules, no thresholds:

- A Tauri command translates a DTO to a call of `argos serve` and maps the result back. Target
  shape: no branching beyond error mapping. A command that grows an `if` on domain data is moving
  logic across the boundary.
- Frontend TypeScript computes display formatting only (units, sorting the already-scored list,
  layout). If a number influences what is recovered, reported or ranked, it is engine code.
- The UI holds no state beyond a mirror of engine events and user view preferences.

## Every capability is CLI-first (A-CLI-FIRST) { #A-CLI-FIRST }

<why>the CLI is the proof that the shell is a shell; a UI-only feature is domain logic hiding in
the presentation layer.</why>

Every user-reachable capability (scan, pause, cancel, list, export, report) works headless via the
`argos` CLI before any UI exposes it. UI changes that require new engine behaviour land as: engine +
CLI first, shell second — in the same or consecutive changes, never shell-only.

## IPC DTOs are versioned and opaque-free (A-DTO-VERSIONED) { #A-DTO-VERSIONED }

<why>the UI and an elevated engine process evolve separately; an unversioned or leaky wire format
breaks silently at the worst boundary to debug.</why>

- One module defines every IPC type; serde-serialized; a schema version field travels with every
  session handshake, and mismatches fail loudly at connect time.
- DTOs never re-export engine types (`M-DONT-LEAK-TYPES`) and never contain raw sector data or
  bulk image bytes. Previews and exports are files in the session output directory, reached
  through the Tauri asset-protocol scope limited to exactly that directory.
- One transport: the shell always speaks JSON-RPC to a spawned `argos serve`, whether or not the
  scan needed elevation. There is no in-process path to drift from it.
- The TypeScript definitions are generated from the Rust ones and diffed in CI. Two hand-written
  descriptions of one wire format drift silently, and the failure lands in a web view with no
  type error anywhere.

## Progress is events, never polling (A-EVENTS-NOT-POLLING) { #A-EVENTS-NOT-POLLING }

<why>polling couples the UI to engine internals and turns long scans into busy loops; the engine
already owns a progress port.</why>

- The engine's `ProgressSink` port feeds the notifications of `argos serve`, and those the UI; it
  subscribes. Commands are verbs (start, pause, cancel, export) — none of them fetch progress.
- Elevation: the application asks for administrator privileges **before it draws anything**, on
  every platform — a `requireAdministrator` manifest on Windows, a relaunch through `osascript` on
  macOS and through `pkexec` on Linux — and the engine inherits them by being its child. There is
  no unprivileged mode and no runtime choice about privileges: a flag that can be set wrong is a
  scan that reports a medium it could not read as an empty one. Where an elevation mechanism
  discards the environment, only a closed list of session variables is carried across, never an
  arbitrary one; anything that can make a process load code stays out.
- Two consequences of the web view running elevated, neither of which may be loosened: the
  capability list, the content security policy and `A-SHELL-NO-DOMAIN` are what contain it; and
  every file a scan writes is created by the administrator, so the account that asked for the
  recovery is given ownership of the output, and a failure to do that is reported rather than
  discovered later.
