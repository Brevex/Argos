//! The data every Argos client and the engine agree on.
//!
//! Each type here says in flat form what the engine knows, and none is a type
//! of the engine. `argos` translates between the two. So the wire format
//! changes only when this file does, and a client cannot reach the engine
//! through a type it was handed (`M-DONT-LEAK-TYPES`).
//!
//! Nothing here carries recovered bytes. Artifacts and previews are files in
//! the session directory, and what travels is their path, size and hash
//! (`A-DTO-VERSIONED`).
//!
//! # 64-bit values
//!
//! Offsets and lengths are JSON numbers, which a JavaScript client reads as
//! doubles. Above 2^53 they lose precision, which takes a medium of nine
//! petabytes. The manifest always has them exactly (`A-PROVENANCE`).

use serde::{Deserialize, Serialize};

/// Derives the TypeScript definition of a DTO when the `bindings` feature is
/// on.
macro_rules! dto {
    ($(#[$meta:meta])* $vis:vis struct $name:ident { $($body:tt)* }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
        #[cfg_attr(feature = "bindings", derive(ts_rs::TS))]
        #[cfg_attr(
            feature = "bindings",
            ts(export, export_to = "../../argos_ui/ui/src/lib/dto.ts", rename_all = "camelCase")
        )]
        #[serde(rename_all = "camelCase")]
        $vis struct $name { $($body)* }
    };
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($body:tt)* }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
        #[cfg_attr(feature = "bindings", derive(ts_rs::TS))]
        #[cfg_attr(
            feature = "bindings",
            ts(export, export_to = "../../argos_ui/ui/src/lib/dto.ts", rename_all = "camelCase")
        )]
        #[serde(rename_all = "camelCase")]
        $vis enum $name { $($body)* }
    };
}

dto! {
    /// What the engine answers a handshake with.
    ///
    /// A client that does not know [`Hello::schema`] must stop: the two
    /// programs are installed separately, and it would miss a field without
    /// noticing.
    pub struct Hello {
        /// Wire-format version, [`crate::SCHEMA_VERSION`].
        pub schema: u32,
        /// Version of the `argos` binary answering.
        pub tool_version: String,
    }
}

dto! {
    /// One medium a scan can be pointed at.
    pub struct Device {
        /// Path to open it by.
        pub path: String,
        /// `disk` or `partition`.
        pub kind: String,
        /// Capacity in bytes, when the platform gives it without opening the
        /// device.
        #[cfg_attr(feature = "bindings", ts(type = "number | null"))]
        pub capacity_bytes: Option<u64>,
        /// What kind of medium the platform says it is.
        pub class: String,
        /// Whether the medium reports TRIM: `enabled`, `disabled` or `unknown`.
        pub trim: String,
        /// Model or product string, when the platform offers one.
        pub model: Option<String>,
        /// Where it is mounted now, ready to show.
        pub mounts: Vec<String>,
        /// Whether any of those mounts is writable, so that the bytes can
        /// change under a scan.
        pub writable_mount: bool,
    }
}

dto! {
    /// A shadow copy this machine holds.
    pub struct ShadowCopy {
        /// Device path to open it by.
        pub path: String,
        /// The snapshot's index in the object namespace.
        pub index: u32,
    }
}

dto! {
    /// What `devices.list` answers.
    pub struct Inventory {
        /// Media, whole disks first.
        pub devices: Vec<Device>,
        /// Shadow copies, empty on platforms without them.
        pub shadow_copies: Vec<ShadowCopy>,
    }
}

dto! {
    /// Which recovery stages a scan runs, and what it annotates.
    pub struct ScanRequest {
        /// Raw image file or block device to scan.
        pub source: String,
        /// Directory receiving recovered files and the manifest.
        pub out: String,
        /// Worker threads; the machine's available parallelism when absent.
        pub jobs: Option<u32>,
        /// Recover from filesystem metadata.
        pub filesystem: bool,
        /// Carve the full surface.
        pub carving: bool,
        /// Reassemble images the medium stored in pieces.
        pub reassembly: bool,
        /// Label artifacts photograph vs synthetic asset.
        pub triage: bool,
        /// Smallest long side, in pixels, an image is written for. Absent takes
        /// the engine's default, and zero writes everything. What is not
        /// written is recorded with its extents, hash and dimensions.
        #[serde(default)]
        pub min_long_side: Option<u32>,
        /// Render a preview of every artifact that decodes.
        pub previews: bool,
        /// Path of a photograph from the same batch as what is missing. Its
        /// header is lent to fragments that have none. Absent for no such
        /// search.
        #[serde(default)]
        pub reference: Option<String>,
        /// How long reassembly may search, in seconds. Absent takes the
        /// engine's default, and zero searches every candidate however long it
        /// takes. The report says when the time ran out.
        #[serde(default)]
        #[cfg_attr(feature = "bindings", ts(type = "number | null"))]
        pub reassembly_budget_seconds: Option<u64>,
    }
}

impl Default for ScanRequest {
    /// The defaults of `argos scan`: every stage, triage on, previews off.
    fn default() -> Self {
        Self {
            source: String::new(),
            out: String::new(),
            jobs: None,
            filesystem: true,
            carving: true,
            reassembly: true,
            triage: true,
            min_long_side: None,
            previews: false,
            reassembly_budget_seconds: None,
            reference: None,
        }
    }
}

dto! {
    /// What a started scan tells its client before it produces anything.
    pub struct ScanStarted {
        /// One line naming the source, as recorded in the manifest.
        pub source: String,
        /// Directory the session is being written into.
        pub out: String,
    }
}

dto! {
    /// What a started acquisition tells its client before it copies anything.
    pub struct AcquireStarted {
        /// One line naming the medium being copied.
        pub source: String,
        /// Path of the raw image being written.
        pub to: String,
        /// Sectors the medium holds.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub sectors: u64,
    }
}

dto! {
    /// How far a copy has got, in sectors, the unit a medium fails in. Both
    /// passes count against the same total.
    pub struct AcquireProgress {
        /// `sweep` for the pass over the whole medium, `refine` for the return
        /// to what it skipped.
        pub pass: String,
        /// Sectors this pass has covered.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub done: u64,
        /// Sectors this pass has to cover.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub total: u64,
    }
}

dto! {
    /// What a copy produced.
    ///
    /// What stayed unreadable is zeros in the image and is counted here, so
    /// that nobody takes those zeros for data (`A-CONFIDENCE-HONEST`).
    pub struct Acquired {
        /// Path of the image that was written.
        pub image: String,
        /// Sectors the medium holds.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub sectors: u64,
        /// Sectors actually read off the medium and into the image.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub recovered: u64,
        /// Runs of sectors that stayed unreadable after both passes.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub unreadable_regions: u64,
        /// Sectors never tried, because the copy was stopped before them. Not
        /// among the unreadable regions, which are what the medium refused:
        /// stopping a copy does not damage a disk (`A-CONFIDENCE-HONEST`).
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub not_attempted: u64,
        /// Whether the run was stopped before it covered the medium.
        pub stopped_early: bool,
        /// Whether every sector was read.
        pub complete: bool,
    }
}

dto! {
    /// How triage ran over a session.
    pub struct Triage {
        /// `scored` when a model ran, `disabled` when it did not.
        pub status: String,
        /// Why triage did not run, when it did not.
        pub disabled_reason: Option<String>,
        /// Version of the model that scored the session.
        pub model_version: Option<String>,

        /// Artifacts that received a score.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub scored: u64,
        /// Artifacts triage saw but could not score.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub unscored: u64,
        /// Whether the classifier failed mid-run.
        pub degraded: bool,
    }
}

dto! {
    /// The figures of a finished run. The records themselves are in the
    /// manifest, in the directory this names, and a run over a system disk
    /// writes tens of thousands.
    pub struct Summary {
        /// How the run ended: `finished`, `cancelled` or `failed`.
        pub state: String,
        /// Description of the scanned source.
        pub source: String,
        /// Artifacts written to the output directory. Those recorded without
        /// being written are in [`Summary::omitted`] (`A-CONFIDENCE-HONEST`).
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub artifacts: u64,
        /// Their total length in bytes.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub bytes: u64,
        /// Artifacts recorded in the manifest but deliberately not written.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub omitted: u64,
        /// Signature hits that failed validation and were not recovered.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub rejected_candidates: u64,
        /// Regions the medium could not read, and their total length.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub unreadable_regions: u64,
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub unreadable_bytes: u64,
        /// The session directory, which is where the records are.
        pub session: String,
        /// How triage ran, when the session says.
        pub triage: Option<Triage>,
    }
}

dto! {
    /// How far a stage has got. Sent as the work advances, never once per
    /// candidate (`A-EVENTS-NOT-POLLING`).
    pub struct Progress {
        /// Stage reporting progress.
        pub stage: String,
        /// What `done` and `total` count: `bytes`, `items`, `steps` or
        /// `seconds`.
        ///
        /// A client may show a percentage for each but `steps`. Those cost
        /// different amounts, the largest first, so their share says nothing
        /// about the time left.
        pub unit: String,
        /// Work processed so far.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub done: u64,
        /// Work the stage expects to cover, zero when not known ahead.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub total: u64,
    }
}

dto! {
    /// A stage began. Sent for every stage, also for one that will report no
    /// progress.
    pub struct StageBegan {
        /// Stage that began.
        pub stage: String,
        /// See [`Progress::unit`].
        pub unit: String,
        /// Work the stage expects to cover, zero when not known ahead.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub total: u64,
    }
}

dto! {
    /// What a scan has stored so far. It counts artifacts, never candidates: a
    /// signature that has not been validated is no recovery
    /// (`A-CONFIDENCE-HONEST`).
    pub struct Stored {
        /// Artifacts handed to the sink so far.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub artifacts: u64,
        /// Sum of their lengths in bytes.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub bytes: u64,
    }
}

dto! {
    /// How much of the medium could not be read so far. Which regions those are
    /// is in the manifest: a failing disk has more than a client can draw.
    pub struct Unreadable {
        /// Regions the medium refused so far.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub regions: u64,
        /// Their total length in bytes.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub bytes: u64,
    }
}

dto! {
    /// A stage ended, having produced this many results.
    pub struct StageDone {
        /// Stage that ended.
        pub stage: String,
        /// Findings the stage contributed.
        #[cfg_attr(feature = "bindings", ts(type = "number"))]
        pub findings: u64,
    }
}

dto! {
    /// A run changed lifecycle state.
    pub struct State {
        /// `running`, `paused`, `cancelled` or `finished`, and `failed` for a
        /// job that ended without a result. The warning before it says why.
        pub state: String,
    }
}

dto! {
    /// Something a person should know that is not progress, as that the medium
    /// is mounted.
    pub struct Warning {
        /// The message, already written for a person to read.
        pub text: String,
    }
}
