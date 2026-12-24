//! What a scan needs in a test: a sink and a listener that keep everything in
//! memory, and a medium that counts the reads. No file and no device is
//! involved.

pub mod images;
pub mod volumes;

use std::io::{Read, Seek};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::finding::{Artifact, ArtifactSink, Capture, Digest, Finding, LostFile};
use crate::session::{ProgressSink, ScanEvent};

/// One artifact as a [`Collector`] received it: provenance plus the bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct Collected {
    /// What was found, and where.
    pub finding: Finding,
    /// Digest recorded at recovery time.
    pub sha256: Digest,
    /// What the picture records about itself and its camera.
    pub capture: Capture,
    /// The file that it probably was.
    pub probable_file: Option<LostFile>,
    /// The bytes the sink was handed.
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for Collected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Recovered bytes are never printed, not even by a test that fails
        // (`A-NO-CONTENT-IN-LOGS`).
        f.debug_struct("Collected")
            .field("finding", &self.finding)
            .field("sha256", &self.sha256)
            .field("capture", &self.capture)
            .field("probable_file", &self.probable_file)
            .field("bytes", &format_args!("{} bytes", self.bytes.len()))
            .finish()
    }
}

/// An [`ArtifactSink`] that keeps everything it is given, in order.
#[derive(Debug, Default)]
pub struct Collector {
    artifacts: Vec<Collected>,
    /// The sink refuses the artifact at this index, if set.
    fail_at: Option<usize>,
}

impl Collector {
    /// A sink that accepts everything.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A sink that refuses the artifact at `index`.
    #[must_use]
    pub fn failing_at(index: usize) -> Self {
        Self {
            artifacts: Vec::new(),
            fail_at: Some(index),
        }
    }

    /// Everything accepted so far, in the order the engine emitted it.
    #[must_use]
    pub fn artifacts(&self) -> &[Collected] {
        &self.artifacts
    }
}

impl ArtifactSink for Collector {
    type Error = std::io::Error;

    fn accept(&mut self, artifact: &Artifact<'_>, bytes: &mut dyn Read) -> Result<(), Self::Error> {
        if self.fail_at == Some(self.artifacts.len()) {
            return Err(std::io::Error::other("collector refused this artifact"));
        }
        let mut collected = Vec::new();
        bytes.read_to_end(&mut collected)?;
        self.artifacts.push(Collected {
            finding: artifact.finding.clone(),
            sha256: artifact.sha256,
            capture: artifact.capture.clone(),
            probable_file: artifact.probable_file.cloned(),
            bytes: collected,
        });
        Ok(())
    }
}

/// A view that counts what the engine asks the medium for.
///
/// The results do not show how often a scan reads each artifact. On a spinning
/// disk, reading everything three times decides whether a recovery ever ends.
#[derive(Debug)]
pub struct Counted<V> {
    inner: V,
    bytes: Arc<AtomicU64>,
    reads: Arc<AtomicU64>,
}

/// What a set of [`Counted`] views were asked for, together.
#[derive(Clone, Debug, Default)]
pub struct Reads {
    bytes: Arc<AtomicU64>,
    reads: Arc<AtomicU64>,
}

impl Reads {
    /// A fresh tally.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A view over `inner` that reports into this tally.
    pub fn watching<V>(&self, inner: V) -> Counted<V> {
        Counted {
            inner,
            bytes: Arc::clone(&self.bytes),
            reads: Arc::clone(&self.reads),
        }
    }

    /// Bytes handed back by every view so far.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Read calls every view has answered so far.
    #[must_use]
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }
}

impl<V: Read> Read for Counted<V> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.bytes.fetch_add(read as u64, Ordering::Relaxed);
        self.reads.fetch_add(1, Ordering::Relaxed);
        Ok(read)
    }
}

impl<V: Seek> Seek for Counted<V> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// A [`ProgressSink`] that records every event it is given.
#[derive(Debug, Default)]
pub struct Events {
    seen: Mutex<Vec<ScanEvent>>,
}

impl Events {
    /// A collector with no events yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every event received so far.
    #[must_use]
    pub fn seen(&self) -> Vec<ScanEvent> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl ProgressSink for Events {
    fn emit(&self, event: ScanEvent) {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event);
    }
}
