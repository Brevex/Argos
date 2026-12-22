//! Recovery of deleted images from the bytes of a medium.
//!
//! This crate decides how a medium is scanned and in what order the evidence is
//! trusted. Where the bytes come from, where the results go and how progress is
//! shown are the caller's: they arrive as `impl Read + Seek` views of the
//! medium, an [`ArtifactSink`](crate::finding::ArtifactSink) and a
//! [`ProgressSink`].
//!
//! ```no_run
//! # use std::io::Cursor;
//! # fn demo(views: Vec<Cursor<Vec<u8>>>, len: u64) -> Result<(), Box<dyn std::error::Error>> {
//! use argos_engine::{Discard, Medium, ScanConfig, ScanSession};
//!
//! let session = ScanSession::new(ScanConfig::default());
//! let medium = Medium::new(views, len)?;
//! let mut sink = argos_engine::fixture::Collector::new();
//! let report = session.start(medium, &mut sink, &Discard)?;
//! println!("{} artifacts", report.artifacts);
//! # Ok(())
//! # }
//! ```
//!
//! What the engine will not do: raise a finding's confidence tier, fabricate
//! bytes for a region the medium refused, or report a signature hit that did
//! not validate. Unreadable regions and rejected candidates are counted in the
//! [`ScanReport`] instead.
//!
//! Inside, [`fs`] reads filesystems, [`carve`] recognises images by their own
//! bytes and [`triage`] describes what was recovered. Each speaks [`finding`]
//! and nothing else of this crate, so any of them can be read, tested or
//! replaced alone; the pipeline is what joins them. A test at the end of this
//! file reads their imports and fails when that stops being true.

#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro)]

use std::backtrace::{Backtrace, BacktraceStatus};
use std::error::Error;
use std::fmt;

use crate::finding::ByteOffset;

pub mod carve;
pub mod config;
pub mod finding;
pub mod fs;
pub mod manifest;
pub mod store;
pub mod triage;

mod annotate;
mod pipeline;
mod session;

#[cfg(feature = "test-util")]
pub mod fixture;

pub use annotate::TriageOutcome;
pub use config::{
    DEFAULT_MIN_LONG_SIDE, DEFAULT_REASSEMBLY_BUDGET, ScanConfig, ScanConfigBuilder, Stages,
};
pub use pipeline::Counter;
pub use session::{
    Ceilings, Discard, Medium, ProgressSink, RunState, ScanEvent, ScanReport, ScanSession, Unit,
};

/// Merges findings the way a scan does, for tests that need to drive the
/// merge rules directly rather than through a whole medium.
#[cfg(feature = "test-util")]
#[must_use]
pub fn merge_for_test(mut findings: Vec<finding::Finding>) -> Vec<finding::Finding> {
    finding::consolidate(&mut findings, &[]);
    findings
}

/// A scan could not be completed.
///
/// Corruption never reaches this type: bad sectors, truncated structures and
/// unknown filesystems are recorded in the [`ScanReport`] and the scan
/// continues. Only a failure that makes the *run* meaningless — the sink
/// refusing output — stops a scan.
#[derive(Debug)]
pub struct ScanError {
    kind: ScanErrorKind,
    backtrace: Backtrace,
}

#[derive(Debug)]
enum ScanErrorKind {
    Sink(Box<dyn Error + Send + Sync>),
    UnstableMedium { at: ByteOffset },
}

impl ScanError {
    /// The artifact sink refused an artifact.
    pub(crate) fn sink(source: impl Error + Send + Sync + 'static) -> Self {
        Self {
            kind: ScanErrorKind::Sink(Box::new(source)),
            backtrace: Backtrace::capture(),
        }
    }

    /// The medium returned different bytes for the same range within one run.
    pub(crate) fn unstable_medium(at: ByteOffset) -> Self {
        Self {
            kind: ScanErrorKind::UnstableMedium { at },
            backtrace: Backtrace::capture(),
        }
    }

    /// Whether the artifact sink was what failed.
    #[must_use]
    pub fn is_sink(&self) -> bool {
        matches!(self.kind, ScanErrorKind::Sink(_))
    }

    /// Backtrace captured where the failure was detected.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ScanErrorKind::Sink(source) => write!(f, "cannot store a recovered artifact: {source}"),
            ScanErrorKind::UnstableMedium { at } => write!(
                f,
                "the medium returned different bytes for the range at byte {at} within one \
                 scan; results from it cannot be trusted"
            ),
        }?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl Error for ScanError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.kind {
            ScanErrorKind::Sink(source) => Some(source.as_ref()),
            ScanErrorKind::UnstableMedium { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    /// The modules of this crate that `code` names through `crate::`.
    fn reached(code: &str) -> Vec<String> {
        let code: String = code
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(str::chars)
            .filter(|c| !c.is_whitespace())
            .collect();
        let name = |path: &str| {
            path.chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect::<String>()
        };
        let mut found = Vec::new();
        for path in code.split("crate::").skip(1) {
            let Some(group) = path.strip_prefix('{') else {
                found.push(name(path));
                continue;
            };
            // `crate::{a::X, b::{Y, Z}}`: the names at the outer level.
            let mut depth = 0_usize;
            let mut entry_starts = true;
            for (at, c) in group.char_indices() {
                match c {
                    '}' if depth == 0 => break,
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    ',' if depth == 0 => {
                        entry_starts = true;
                        continue;
                    }
                    _ => {}
                }
                if std::mem::take(&mut entry_starts) {
                    found.push(name(&group[at..]));
                }
            }
        }
        found
    }

    #[test]
    fn the_names_a_file_reaches_are_all_seen() {
        let code = "use crate::finding::Finding;\n\
                    // crate::store is only mentioned here\n\
                    use crate::{\n    carve::{Verdict, Scratch},\n    triage,\n};\n\
                    let at = crate::fs::volumes::sweep;";
        assert_eq!(reached(code), ["finding", "carve", "triage", "fs"]);
    }

    #[test]
    fn readers_carvers_and_triage_speak_only_the_shared_vocabulary() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut breaches = Vec::new();
        for module in ["finding", "fs", "carve", "triage"] {
            let root = src.join(format!("{module}.rs"));
            let mut files = vec![root.clone()];
            if let Ok(children) = fs::read_dir(src.join(module)) {
                files.extend(children.map(|entry| entry.expect("a directory entry").path()));
            }
            for file in files {
                let text = fs::read_to_string(&file)
                    .unwrap_or_else(|err| panic!("reading {} failed: {err}", file.display()));
                // A test module plants fixtures, and is in no program.
                let shipped = text.split("\nmod tests {").next().unwrap_or_default();
                let outside = if file == root {
                    "super::"
                } else {
                    "super::super::"
                };
                if shipped.contains(outside) {
                    breaches.push(format!("{} climbs out with `{outside}`", file.display()));
                }
                breaches.extend(
                    reached(shipped)
                        .into_iter()
                        .filter(|name| name != module && name != "finding")
                        .map(|name| format!("{} reaches `crate::{name}`", file.display())),
                );
            }
        }
        assert!(
            breaches.is_empty(),
            "these modules meet in the pipeline and nowhere else:\n{}",
            breaches.join("\n")
        );
    }
}
