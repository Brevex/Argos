pub mod images;
pub mod volumes;

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::carve::Scratch;
use crate::carve::compose::compose;
use crate::finding::{
    Artifact, ArtifactSink, ByteOffset, ByteRange, Capture, Digest, Finding, LostFile,
    debug_redacting,
};
use crate::{
    Discard, Medium, ProgressSink, ScanConfig, ScanEvent, ScanReport, ScanSession,
    lock_ignoring_poison,
};

pub const NO_BAD_SECTORS: &str = "memory has no bad sectors";

#[must_use]
pub const fn range(start: usize, len: usize) -> ByteRange {
    ByteRange::new(ByteOffset::new(start as u64), len as u64)
}

#[must_use]
pub fn bytes_in(medium: &[u8], extents: &[ByteRange]) -> Vec<u8> {
    let read = |extent: &ByteRange| {
        let start = usize::try_from(extent.start.get()).expect("an offset in memory");
        let len = usize::try_from(extent.len).expect("a length in memory");
        &medium[start..][..len]
    };
    extents.iter().flat_map(read).copied().collect()
}

pub fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

#[must_use]
pub fn with_bytes(bytes: &[u8], at: usize, value: &[u8]) -> Vec<u8> {
    let mut changed = bytes.to_vec();
    put(&mut changed, at, value);
    changed
}

pub fn scan<V>(view: &V, len: u64, config: ScanConfig) -> (Vec<Collected>, ScanReport)
where
    V: Read + Seek + Send + Clone,
{
    let views = vec![view.clone(); config.workers().get()];
    let medium = Medium::new(views, len).expect("a view for each worker");
    let mut sink = Collector::new();
    let report = ScanSession::new(config)
        .start(medium, &mut sink, &Discard)
        .expect("nothing refuses an artifact");
    (sink.artifacts, report)
}

#[derive(Clone, PartialEq, Eq)]
pub struct Collected {
    pub finding: Finding,
    pub sha256: Digest,
    pub capture: Capture,
    pub probable_file: Option<LostFile>,
    pub bytes: Vec<u8>,
}

debug_redacting!(Collected { finding, sha256, capture, probable_file } hides { bytes });

impl Collected {
    #[must_use]
    pub fn composed_from(&self, extents_content: &[u8]) -> Option<Vec<u8>> {
        let finding = &self.finding;
        if finding.resume_points.is_empty() {
            return Some(extents_content.to_vec());
        }
        let header = finding.donated_header.as_ref();
        let composed = compose(
            header.map(|header| &*header.bytes),
            extents_content,
            &finding.extents,
            &finding.resume_points,
            &mut Scratch::new(),
        );
        composed.map(|composed| composed.bytes)
    }
}

#[derive(Debug, Default)]
pub struct Collector {
    artifacts: Vec<Collected>,
    refused: Option<usize>,
}

impl Collector {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn failing_at(index: usize) -> Self {
        Self {
            refused: Some(index),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn artifacts(&self) -> &[Collected] {
        &self.artifacts
    }
}

impl ArtifactSink for Collector {
    type Error = io::Error;

    fn accept(&mut self, artifact: &Artifact<'_>, bytes: &mut dyn Read) -> io::Result<()> {
        if self.refused == Some(self.artifacts.len()) {
            return Err(io::Error::other("collector refused this artifact"));
        }
        let mut collected = Collected {
            finding: artifact.finding.clone(),
            sha256: artifact.sha256,
            capture: artifact.capture.clone(),
            probable_file: artifact.probable_file.cloned(),
            bytes: Vec::new(),
        };
        bytes.read_to_end(&mut collected.bytes)?;
        self.artifacts.push(collected);
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct Events(Mutex<Vec<ScanEvent>>);

impl Events {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn seen(&self) -> Vec<ScanEvent> {
        lock_ignoring_poison(&self.0).clone()
    }
}

impl ProgressSink for Events {
    fn emit(&self, event: ScanEvent) {
        lock_ignoring_poison(&self.0).push(event);
    }
}

#[derive(Clone, Debug, Default)]
pub struct ReadCounter(Arc<AtomicU64>);

impl ReadCounter {
    pub fn counting<V>(&self, inner: V) -> CountedReader<V> {
        CountedReader {
            inner,
            counter: self.clone(),
        }
    }

    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
pub struct CountedReader<V> {
    inner: V,
    counter: ReadCounter,
}

impl<V: Read> Read for CountedReader<V> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.counter.0.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}

impl<V: Seek> Seek for CountedReader<V> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}
