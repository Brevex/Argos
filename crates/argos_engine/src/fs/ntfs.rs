use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::{Read, Seek};
use std::iter;
use std::mem;
use std::ops::{ControlFlow, Range};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer, Serialize};

use super::{
    BOOT_SIGNATURE, ExtentBuilder, Files, FsKind, KnownFile, Layout, MAX_FILES_PER_VOLUME,
    MAX_ITEMS_IN_MEMORY, PathInterner, SECTOR, Volume, array, is_media_name, keep_newest,
    read_exact_at, read_zero_filled, u16_le, u32_le, u64_le, utf16le_name, valid_prefix,
};
use crate::finding::{
    ByteOffset, ByteRange, Confidence, Format, Spans, Timestamps, debug_redacting, total_len,
    unix_seconds,
};

const OEM_NTFS: &[u8; 8] = b"NTFS    ";

const FILE_MAGIC: &[u8; 4] = b"FILE";

const INDX_MAGIC: &[u8; 4] = b"INDX";

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_END: u32 = 0xFFFF_FFFF;

const ATTRIBUTE_HEADER_BYTES: usize = 16;

const ATTRIBUTE_LIST_ENTRY_BYTES: usize = 26;

const UNNAMED_STREAM: &str = "";

const MFT_RECORD: u64 = 0;
const ROOT_RECORD: u64 = 5;
const BAD_CLUSTERS_RECORD: u64 = 8;
const FIRST_USER_RECORD: u64 = 24;

const MIRRORED_RECORDS: u64 = 4;

const MFT_FILE: &str = "$MFT";
const MFT_MIRROR_FILE: &str = "$MFTMirr";

const BAD_CLUSTERS_STREAM: &str = "$Bad";

const JOURNAL_FILE: &str = "$UsnJrnl";
const JOURNAL_STREAM: &str = "$J";

const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;

const USN_HEADER_BYTES: usize = 60;
const USN_PAGE_BYTES: usize = 4096;

const ENTRY_ALIGNMENT: usize = 8;

const FIXUP_BYTES: usize = 2;

const RECORD_NUMBER_AT: usize = 44;

const MAX_CLUSTER_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RECORD_BYTES: u64 = 4096;

const FILE_NAME_LEN_AT: usize = 64;
const FILE_NAME_AT: usize = 66;

const MAX_NAME_CHARS: usize = 255;

const DOS_NAMESPACE: u8 = 2;
const LAST_NAMESPACE: u8 = 3;

const FOLDER_ATTRIBUTE_BIT: u32 = 0x1000_0000;

const INDEX_ENTRY_HEADER_BYTES: usize = 16;
const MAX_AFTER_KEY_BYTES: usize = 15;

const INDEX_BUFFER_BYTES: usize = 4096;

const INDEX_HEADER_AT: usize = 24;

const MAX_LAYOUTS_TRIED: usize = 256;

const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;

const UNIX_EPOCH_TICKS: i128 = 11_644_473_600 * 10_000_000;

const PLAUSIBLE_FILE_TIMES: Range<i64> = 315_532_800..4_102_444_800;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ntfs {
    layout: Layout,
    len: u64,
    record_bytes: usize,
    mft_cluster: u64,
    mirror_cluster: u64,
    mft_extents: Vec<ByteRange>,
    formatted: Option<SystemTime>,
    creation_times: Vec<Option<SystemTime>>,
}

impl Ntfs {
    pub fn locate<R: Read + Seek>(src: &mut R, anchor: ByteOffset) -> Option<Self> {
        let sector = read_exact_at(src, anchor.get(), SECTOR)?;
        let primary = Self::from_boot_sector(&sector, anchor)?;
        let start_if_backup = anchor.get().checked_sub(primary.len);
        let backup = start_if_backup.map(|start| Self {
            layout: Layout {
                start: ByteOffset::new(start),
                ..primary.layout
            },
            ..primary.clone()
        });
        iter::once(primary)
            .chain(backup)
            .find_map(|volume| volume.with_table(src))
    }

    #[must_use]
    pub fn from_boot_sector(sector: &[u8], start: ByteOffset) -> Option<Self> {
        if sector.get(3..11)? != OEM_NTFS || u16_le(sector, 510)? != BOOT_SIGNATURE {
            return None;
        }
        let sector_bytes = u64::from(u16_le(sector, 11)?);
        let sectors_per_cluster = match *sector.get(13)? {
            count @ 0..=128 => count.into(),
            negated_power => two_to_the_negated(negated_power)?,
        };
        let cluster_bytes = sector_bytes.checked_mul(sectors_per_cluster)?;
        let record_bytes = match *sector.get(64)? {
            clusters @ 0..=128 => cluster_bytes.checked_mul(clusters.into())?,
            negated_power => two_to_the_negated(negated_power)?,
        };
        let is_valid = is_allocation_size(sector_bytes, 4096)
            && is_allocation_size(cluster_bytes, MAX_CLUSTER_BYTES)
            && is_allocation_size(record_bytes, MAX_RECORD_BYTES);
        if !is_valid {
            return None;
        }
        let sector_count = u64_le(sector, 40)?;
        Some(Self {
            layout: Layout {
                start,
                cluster_bytes,
            },
            len: sector_count.checked_mul(sector_bytes)?,
            record_bytes: usize::try_from(record_bytes).ok()?,
            mft_cluster: u64_le(sector, 48)?,
            mirror_cluster: u64_le(sector, 56)?,
            mft_extents: Vec::new(),
            formatted: None,
            creation_times: Vec::new(),
        })
    }

    pub fn from_tables<R: Read + Seek>(
        src: &mut R,
        places: &[ByteOffset],
        known: &[&Self],
    ) -> Vec<Self> {
        let known_tables: Spans = known
            .iter()
            .flat_map(|volume| volume.table_ranges())
            .collect();
        let candidates: Vec<Self> = places
            .iter()
            .filter(|at| !known_tables.contains(at.get()))
            .filter_map(|at| Self::candidates_from_first_records(src, *at))
            .flatten()
            .filter(|volume| !known.iter().any(|known| volume.shares_format_with(known)))
            .take(MAX_LAYOUTS_TRIED)
            .collect();

        let mut best_of_each_format: Vec<(usize, Self)> = Vec::new();
        for candidate in candidates {
            let Some(volume) = candidate.with_table(src) else {
                continue;
            };
            let records = volume.count_sampled_records(src);
            let same_format = best_of_each_format
                .iter_mut()
                .find(|(_, other)| volume.shares_format_with(other));
            match same_format {
                Some(best) if best.0 < records => *best = (records, volume),
                None if records > 0 => best_of_each_format.push((records, volume)),
                _ => {}
            }
        }
        best_of_each_format
            .into_iter()
            .map(|(_, volume)| Self {
                len: volume.measured_len(src),
                ..volume
            })
            .collect()
    }

    #[must_use]
    pub fn volume(&self) -> Volume {
        let Layout {
            start,
            cluster_bytes,
        } = self.layout;
        Volume {
            formatted: self.formatted,
            ..Volume::residual(FsKind::Ntfs, start, self.len, cluster_bytes)
        }
    }

    #[must_use]
    pub fn record_offset(&self, number: u64) -> Option<u64> {
        let record_bytes = self.record_bytes as u64;
        let mut skip = number.checked_mul(record_bytes)?;
        for extent in &self.mft_extents {
            if skip < extent.len {
                let fits = extent.len - skip >= record_bytes;
                return fits.then(|| extent.start.get() + skip);
            }
            skip -= extent.len;
        }
        None
    }

    #[must_use]
    pub fn creation_time(&self, number: u64) -> Option<SystemTime> {
        let number = usize::try_from(number).ok()?;
        self.creation_times.get(number).copied().flatten()
    }

    pub fn table_ranges(&self) -> impl Iterator<Item = ByteRange> {
        let mirror_bytes = MIRRORED_RECORDS * self.record_bytes as u64;
        let mirror_bytes = mirror_bytes.next_multiple_of(self.layout.cluster_bytes);
        let mirror_start = self.layout.offset_of(self.mirror_cluster);
        let mirror = mirror_start.map(|start| ByteRange::new(start, mirror_bytes));
        self.mft_extents.iter().copied().chain(mirror)
    }

    pub fn release_shared_table(&mut self, other: &Self) {
        let table_start = |volume: &Self| volume.mft_extents.first().map(|extent| extent.start);
        if table_start(self) == table_start(other) {
            self.mft_extents.clear();
        }
    }

    pub fn recover_deleted<R: Read + Seek>(
        &mut self,
        src: &mut R,
        deletions: &[UsnDeletion],
        folders: &mut FolderCatalog<'_>,
    ) -> Files {
        let last_deletion_by_record: HashMap<u64, &UsnDeletion> = deletions
            .iter()
            .map(|deletion| (deletion.record, deletion))
            .collect();
        let mut listing = Listing::default();
        self.for_each_file(src, UNNAMED_STREAM, |mut record| {
            listing.note_creation(&record);
            if !record.is_deleted {
                listing.in_use.extend(record.ranges_in_use(self.layout));
            }
            if record.is_folder {
                listing.add_folder(record, folders);
            } else if record.describes_file() {
                folders.link(&mut record);
                let deletion = last_deletion_by_record.get(&record.number).copied();
                listing.add_file(record, self.layout, deletion);
            }
            if listing.is_full() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        self.creation_times = mem::take(&mut listing.creation_times);
        listing.into_files(folders)
    }

    pub fn change_journal<R: Read + Seek>(&self, src: &mut R) -> Vec<UsnDeletion> {
        let mut extents = Vec::new();
        self.for_each_file(src, JOURNAL_STREAM, |record| {
            if !record.is_named(JOURNAL_FILE) {
                return ControlFlow::Continue(());
            }
            if let Content::Clusters(stream) = record.content {
                let runs = stream.located_runs(self.layout, stream.readable_len(self.layout));
                extents = runs.map(|(_, run)| run).collect();
            }
            ControlFlow::Break(())
        });
        let extents = valid_prefix(src, extents);
        usn_deletions(&read_journal_tail(src, &extents))
    }
}

impl Ntfs {
    fn candidates_from_first_records<R: Read + Seek>(
        src: &mut R,
        at: ByteOffset,
    ) -> Option<Vec<Self>> {
        let mut raw = read_zero_filled(src, at.get(), 2 * MAX_RECORD_BYTES);
        let record_bytes = record_len(&raw)?;
        let mut records = raw
            .chunks_mut(record_bytes)
            .map(|record| FileRecord::parse(record, at.get(), UNNAMED_STREAM));
        let mft = records.next()?.filter(FileRecord::is_mft)?;
        let mirror = records
            .next()?
            .filter(|record| record.is_named(MFT_MIRROR_FILE));

        let mft_cluster = mft.first_cluster()?;
        let mirror_cluster = mirror
            .as_ref()
            .and_then(FileRecord::first_cluster)
            .unwrap_or(mft_cluster);
        let cluster_bytes = mft
            .cluster_bytes()
            .or_else(|| mirror.as_ref()?.cluster_bytes())?;
        let volumes = [mft_cluster, mirror_cluster]
            .into_iter()
            .filter_map(|cluster| Layout::with_cluster_at(cluster, cluster_bytes, at))
            .map(|layout| Self {
                layout,
                len: 0,
                record_bytes,
                mft_cluster,
                mirror_cluster,
                mft_extents: Vec::new(),
                formatted: mft.timestamps.created,
                creation_times: Vec::new(),
            })
            .collect();
        Some(volumes)
    }

    fn with_table<R: Read + Seek>(mut self, src: &mut R) -> Option<Self> {
        let table_start = self.layout.offset_of(self.mft_cluster)?;
        let mut has_record = false;
        for cluster in [self.mft_cluster, self.mirror_cluster] {
            let record_at = self.layout.offset_of(cluster);
            let record = record_at.and_then(|at| self.read_record(src, at.get(), UNNAMED_STREAM));
            let Some(mut mft) = record else {
                continue;
            };
            has_record = true;
            mft.number = MFT_RECORD;
            let mut extensions_left = u64::MAX;
            mft.absorb_extensions(&mut extensions_left, |mft, number| {
                self.mft_extents = mft.extents(self.layout);
                self.read_record(src, self.record_offset(number)?, UNNAMED_STREAM)
            });
            self.mft_extents = mft.extents(self.layout);
            self.formatted = mft.timestamps.created;
            let first = self.mft_extents.first();
            if first.is_some_and(|extent| extent.start == table_start) {
                self.mft_extents = valid_prefix(src, mem::take(&mut self.mft_extents));
                return Some(self);
            }
            self.mft_extents.clear();
            self.formatted = None;
        }
        has_record.then_some(self)
    }

    fn shares_format_with(&self, other: &Self) -> bool {
        self.formatted.is_some()
            && self.formatted == other.formatted
            && self.layout.cluster_bytes == other.layout.cluster_bytes
    }

    fn count_sampled_records<R: Read + Seek>(&self, src: &mut R) -> usize {
        const SAMPLED_RECORDS: u64 = 64;

        let records = self.record_count();
        let step = records
            .saturating_sub(FIRST_USER_RECORD)
            .div_ceil(SAMPLED_RECORDS)
            .max(1);
        let is_there = |number: &u64| {
            self.record_offset(*number)
                .and_then(|at| self.read_record(src, at, UNNAMED_STREAM))
                .is_some_and(|record| record.may_have_number(*number))
        };
        (FIRST_USER_RECORD..records)
            .step_by(usize::try_from(step).unwrap_or(usize::MAX))
            .filter(is_there)
            .count()
    }

    fn record_count(&self) -> u64 {
        total_len(&self.mft_extents) / self.record_bytes as u64
    }

    fn measured_len<R: Read + Seek>(&self, src: &mut R) -> u64 {
        let Layout {
            start,
            cluster_bytes,
        } = self.layout;
        let bad_clusters = self
            .record_offset(BAD_CLUSTERS_RECORD)
            .and_then(|at| self.read_record(src, at, BAD_CLUSTERS_STREAM));
        let clusters = match bad_clusters.map(|record| record.content) {
            Some(Content::Clusters(stream)) => stream.cluster_range.end,
            _ => 0,
        };
        let table_len = self
            .mft_extents
            .iter()
            .map(|extent| extent.end_saturating())
            .max()
            .map_or(0, |end| end.get() - start.get());
        clusters.saturating_mul(cluster_bytes).max(table_len)
    }

    fn read_record<R: Read + Seek>(
        &self,
        src: &mut R,
        at: u64,
        stream: &str,
    ) -> Option<FileRecord> {
        let mut raw = read_exact_at(src, at, self.record_bytes)?;
        FileRecord::parse(&mut raw, at, stream)
    }

    fn for_each_file<R: Read + Seek>(
        &self,
        src: &mut R,
        stream: &str,
        mut visit: impl FnMut(FileRecord) -> ControlFlow<()>,
    ) {
        let mut extensions_left = self.record_count();
        let mut next_number = 0;
        let extents = &self.mft_extents;
        let record_bytes = Some(self.record_bytes);
        for_each_record(src, extents, record_bytes, |src, at, raw| {
            let number = next_number;
            next_number += 1;
            let record = FileRecord::parse(raw, at, stream)
                .filter(|record| record.base_record.is_none() && record.may_have_number(number));
            let Some(mut record) = record else {
                return ControlFlow::Continue(());
            };
            record.number = number;
            record.absorb_extensions(&mut extensions_left, |_, number| {
                self.read_record(src, self.record_offset(number)?, stream)
            });
            visit(record)
        });
    }
}

fn is_allocation_size(bytes: u64, max: u64) -> bool {
    (SECTOR as u64..=max).contains(&bytes) && bytes.is_power_of_two()
}

fn two_to_the_negated(power: u8) -> Option<u64> {
    1_u64.checked_shl(u32::from(power.wrapping_neg()))
}

#[derive(Default)]
struct Listing {
    creation_times: Vec<Option<SystemTime>>,
    in_use: Spans,
    live_folders: HashMap<FileReference, Folder>,
    deleted: Vec<(KnownFile, Option<ParentRef>)>,
    existing: Vec<(KnownFile, Option<ParentRef>)>,
}

impl Listing {
    fn is_full(&self) -> bool {
        self.deleted.len() >= MAX_FILES_PER_VOLUME || self.live_folders.len() >= MAX_ITEMS_IN_MEMORY
    }

    fn note_creation(&mut self, record: &FileRecord) {
        if let Ok(number) = usize::try_from(record.number)
            && number < MAX_ITEMS_IN_MEMORY
        {
            self.creation_times.resize(number, None);
            self.creation_times.push(record.timestamps.created);
        }
    }

    fn add_folder(&mut self, record: FileRecord, folders: &mut FolderCatalog<'_>) {
        if record.is_deleted {
            folders.add_record(record);
        } else {
            let reference = record.reference();
            let folder = record.into_folder().map(|folder| (reference, folder));
            self.live_folders.extend(folder);
        }
    }

    fn add_file(&mut self, record: FileRecord, layout: Layout, deletion: Option<&UsnDeletion>) {
        let deletion = deletion.filter(|deletion| record.matches(deletion));
        let (number, is_deleted) = (record.number, record.is_deleted);
        let mut parent = record.parent();
        let extents = record.extents(layout);
        let mut file = record.into_known_file(extents);
        if is_deleted {
            if let Some(deletion) = deletion {
                deletion.complete(&mut file, &mut parent);
            }
            self.deleted.push((file, parent));
        } else if number >= FIRST_USER_RECORD && self.existing.len() < MAX_FILES_PER_VOLUME {
            self.existing.push((file, parent));
        }
    }

    fn into_files(self, folders: &mut FolderCatalog<'_>) -> Files {
        let live_folders = self.live_folders;
        let mut in_its_folder = |(file, parent): (KnownFile, Option<ParentRef>)| KnownFile {
            folder: parent.and_then(|parent| folders.resolve(&live_folders, parent)),
            ..file
        };
        let files = Files {
            deleted: self.deleted.into_iter().map(&mut in_its_folder).collect(),
            existing: self.existing.into_iter().map(in_its_folder).collect(),
            in_use: self.in_use,
        };
        for (reference, folder) in live_folders {
            folders.insert(reference, folder);
        }
        files
    }
}

pub struct FileRecord {
    is_deleted: bool,
    is_folder: bool,
    position: u64,
    record_bytes: usize,
    number: u64,
    sequence: u16,
    base_record: Option<u64>,
    name: Option<FileName>,
    timestamps: Timestamps,
    record_changed: Option<SystemTime>,
    content: Content,
    extensions: Vec<u64>,
}

impl FileRecord {
    #[must_use]
    pub const fn table_start(&self) -> u64 {
        self.expected_offset_of(MFT_RECORD)
    }

    #[must_use]
    pub fn is_copy_in(&self, volume: &Ntfs) -> bool {
        let created = self.timestamps.created.filter(|_| self.number > 0);
        created.is_some() && volume.creation_time(self.number) == created
    }

    #[must_use]
    pub fn has_media_name(&self) -> bool {
        let name = self.name.as_ref();
        name.is_some_and(|name| is_media_name(&name.name))
    }

    #[must_use]
    pub fn format(&self) -> Option<Format> {
        Format::of_name(&self.name.as_ref()?.name)
    }

    #[must_use]
    pub const fn is_in_clusters(&self) -> bool {
        self.stream().is_some()
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        match &self.content {
            Content::None => 0,
            Content::Resident(extents) => total_len(extents),
            Content::Clusters(stream) => stream.size,
        }
    }

    #[must_use]
    pub fn layout_with_content_at(&self, at: ByteOffset) -> Option<Layout> {
        let layout = Layout::with_cluster_at(self.first_cluster()?, self.cluster_bytes()?, at);
        layout.filter(|layout| layout.start.get() <= self.position)
    }

    #[must_use]
    pub fn extents_in(&self, layout: Layout) -> Vec<ByteRange> {
        let stated = self.cluster_bytes();
        if stated.is_some_and(|bytes| bytes != layout.cluster_bytes) {
            return Vec::new();
        }
        self.extents(layout)
    }

    #[must_use]
    pub fn into_file(self, layout: Option<Layout>, folders: &mut FolderCatalog<'_>) -> KnownFile {
        let parent = self.parent();
        let extents = layout.map_or_else(Vec::new, |layout| self.extents_in(layout));
        KnownFile {
            folder: parent.and_then(|parent| folders.resolve(&HashMap::new(), parent)),
            ..self.into_known_file(extents)
        }
    }
}

impl fmt::Debug for FileRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileRecord")
            .field("position", &self.position)
            .field("number", &self.number)
            .finish_non_exhaustive()
    }
}

pub fn for_each_orphan<R: Read + Seek>(
    src: &mut R,
    range: ByteRange,
    census: &mut Census,
    folders: &mut FolderCatalog<'_>,
    mut visit: impl FnMut(FileRecord),
) {
    let mut extensions_left = range.len / SECTOR as u64;
    for_each_record(src, &[range], None, |src, at, raw| {
        census.seen += u64::from(raw.starts_with(FILE_MAGIC));
        let Some(mut record) = FileRecord::parse(raw, at, UNNAMED_STREAM) else {
            return ControlFlow::Continue(());
        };
        census.count(&record);
        if record.is_folder {
            folders.add_record(record);
        } else if record.describes_file() {
            folders.link(&mut record);
            record.absorb_extensions(&mut extensions_left, |record, number| {
                let at = record.expected_offset_of(number);
                let mut raw = read_exact_at(src, at, record.record_bytes)?;
                FileRecord::parse(&mut raw, at, UNNAMED_STREAM)
                    .filter(|extension| extension.number == number)
            });
            visit(record);
        }
        ControlFlow::Continue(())
    });
}

#[must_use]
pub fn record_len(raw: &[u8]) -> Option<usize> {
    if !raw.starts_with(FILE_MAGIC) {
        return None;
    }
    let (_, sectors) = verify_fixups(raw)?;
    let len = sectors * SECTOR;
    (len.is_power_of_two() && len as u64 <= MAX_RECORD_BYTES).then_some(len)
}

pub(super) fn is_table_record(record: &[u8]) -> bool {
    let sequence_at = u16_le(record, 4).map_or(0, usize::from);
    let is_first = stated_record_number(record, sequence_at) == MFT_RECORD;
    is_first
        && FileRecord::parse(&mut record.to_vec(), 0, UNNAMED_STREAM)
            .is_some_and(|record| record.is_mft())
}

const RUN_BUCKETS: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Census {
    pub seen: u64,
    pub valid: u64,
    pub in_use: u64,
    pub resident: u64,
    pub non_resident: u64,
    pub image_named: u64,
    #[serde(deserialize_with = "deserialize_buckets")]
    pub runs: [u64; RUN_BUCKETS],
}

impl Census {
    fn count(&mut self, record: &FileRecord) {
        self.valid += 1;
        self.in_use += u64::from(!record.is_deleted);
        match &record.content {
            Content::Resident(_) => self.resident += 1,
            Content::Clusters(stream) if stream.runs.iter().any(|run| run.lcn.is_some()) => {
                self.non_resident += 1;
                let bucket = match stream.runs.len() {
                    0..=4 => stream.runs.len() - 1,
                    5..=8 => 4,
                    9..=16 => 5,
                    17..=64 => 6,
                    _ => 7,
                };
                self.runs[bucket] += 1;
            }
            Content::None | Content::Clusters(_) => {}
        }
        self.image_named += u64::from(record.has_media_name());
    }
}

fn deserialize_buckets<'de, D: Deserializer<'de>>(from: D) -> Result<[u64; RUN_BUCKETS], D::Error> {
    let mut buckets = [0; RUN_BUCKETS];
    for (bucket, count) in buckets.iter_mut().zip(Vec::<u64>::deserialize(from)?) {
        *bucket = count;
    }
    Ok(buckets)
}

fn for_each_record<R: Read + Seek>(
    src: &mut R,
    extents: &[ByteRange],
    record_bytes: Option<usize>,
    mut visit: impl FnMut(&mut R, u64, &mut [u8]) -> ControlFlow<()>,
) {
    const CHUNK_BYTES: usize = 64 * 1024;

    for extent in extents {
        for skip in (0..extent.len).step_by(CHUNK_BYTES) {
            let mut at = extent.start.get() + skip;
            let mut chunk = read_zero_filled(src, at, (extent.len - skip).min(CHUNK_BYTES as u64));
            let mut rest = chunk.as_mut_slice();
            while !rest.is_empty() {
                let len = record_bytes.or_else(|| record_len(rest)).unwrap_or(SECTOR);
                let Some((record, after)) = rest.split_at_mut_checked(len) else {
                    break;
                };
                if visit(src, at, record).is_break() {
                    return;
                }
                at += len as u64;
                rest = after;
            }
        }
    }
}

impl FileRecord {
    fn parse(raw: &mut [u8], position: u64, stream: &str) -> Option<Self> {
        if !raw.starts_with(FILE_MAGIC) {
            return None;
        }
        let record_bytes = raw.len();
        let sequence_at = apply_fixups(raw)?;
        let used_bytes = usize::try_from(u32_le(raw, 24)?).ok()?;
        let raw = raw.get(..used_bytes)?;
        let flags = u16_le(raw, 22)?;
        let base_reference = u64_le(raw, 32)?;
        let mut record = Self {
            is_deleted: flags & 0x01 == 0,
            is_folder: flags & 0x02 != 0,
            position,
            record_bytes,
            number: stated_record_number(raw, sequence_at),
            sequence: u16_le(raw, 16)?,
            base_record: (base_reference != 0).then(|| FileReference(base_reference).number()),
            name: None,
            timestamps: Timestamps::default(),
            record_changed: None,
            content: Content::None,
            extensions: Vec::new(),
        };

        let mut at = usize::from(u16_le(raw, 20)?);
        while let kind = u32_le(raw, at)?
            && kind != ATTR_END
        {
            let attribute = Attribute::parse(raw, at)?;
            record.read_attribute(kind, &attribute, sequence_at, stream);
            at += attribute.raw.len();
        }

        if record.timestamps.is_empty()
            && let Some(name) = &record.name
        {
            record.timestamps = name.timestamps;
        }
        let is_partial = record.base_record.is_some() || record.extensions.len() > 1;
        if is_partial && let Content::Clusters(stream) = &mut record.content {
            stream.cluster_bytes = None;
        }
        Some(record)
    }

    fn read_attribute(
        &mut self,
        kind: u32,
        attribute: &Attribute<'_>,
        sequence_at: usize,
        stream: &str,
    ) {
        match (kind, attribute.resident_value()) {
            (ATTR_STANDARD_INFORMATION, Some((_, value))) => {
                self.timestamps = created_and_modified(value, 0);
                self.record_changed = u64_le(value, 16).and_then(filetime);
            }
            (ATTR_ATTRIBUTE_LIST, Some((_, list))) => {
                self.extensions = records_holding(list, stream);
            }
            (ATTR_FILE_NAME, Some((_, value)))
                if self.name.as_ref().is_none_or(|name| name.is_alias) =>
            {
                self.name = FileName::parse(value).or(self.name.take());
            }
            (ATTR_DATA, Some((at, value))) if attribute.is_named(stream) => {
                let held = at..at + value.len();
                let extents = resident_extents(self.position, sequence_at, held);
                self.content = Content::Resident(extents);
            }
            (ATTR_DATA, None) if attribute.is_named(stream) => {
                self.content = attribute
                    .non_resident_stream()
                    .map_or(Content::None, Content::Clusters);
            }
            _ => {}
        }
    }

    fn absorb_extensions(
        &mut self,
        left: &mut u64,
        mut read: impl FnMut(&Self, u64) -> Option<Self>,
    ) {
        for number in mem::take(&mut self.extensions) {
            if number == self.number {
                continue;
            }
            let is_absorbed =
                *left > 0 && read(self, number).is_some_and(|extension| self.absorb(extension));
            if !is_absorbed {
                break;
            }
            *left -= 1;
        }
    }

    fn absorb(&mut self, extension: Self) -> bool {
        let Content::Clusters(more) = extension.content else {
            return false;
        };
        match &mut self.content {
            _ if extension.base_record != Some(self.number) => return false,
            Content::Clusters(stream) if stream.cluster_range.end == more.cluster_range.start => {
                stream.runs.extend(more.runs);
                stream.cluster_range.end = more.cluster_range.end;
            }
            Content::None if more.cluster_range.start == 0 => {
                self.content = Content::Clusters(more);
            }
            _ => return false,
        }
        true
    }

    const fn expected_offset_of(&self, number: u64) -> u64 {
        let records_ahead = number.wrapping_sub(self.number);
        self.position
            .wrapping_add(records_ahead.wrapping_mul(self.record_bytes as u64))
    }

    const fn reference(&self) -> FileReference {
        FileReference::new(self.number, self.sequence)
    }

    const fn describes_file(&self) -> bool {
        let says_something = self.name.is_some() || !matches!(self.content, Content::None);
        says_something && !self.is_folder && self.base_record.is_none()
    }

    fn is_mft(&self) -> bool {
        self.may_have_number(MFT_RECORD) && self.base_record.is_none() && self.is_named(MFT_FILE)
    }

    fn may_have_number(&self, number: u64) -> bool {
        [0, number].contains(&self.number)
    }

    fn is_named(&self, name: &str) -> bool {
        self.name.as_ref().is_some_and(|held| held.name == name)
    }

    fn matches(&self, deletion: &UsnDeletion) -> bool {
        let name = self.name.as_ref();
        self.record_changed <= deletion.timestamp
            && name.is_none_or(|name| name.name == deletion.name)
    }

    const fn stream(&self) -> Option<&Stream> {
        match &self.content {
            Content::Clusters(stream) => Some(stream),
            Content::None | Content::Resident(_) => None,
        }
    }

    fn first_cluster(&self) -> Option<u64> {
        self.stream()?.runs.first()?.lcn
    }

    fn cluster_bytes(&self) -> Option<u64> {
        self.stream()?.cluster_bytes
    }

    fn extents(&self, layout: Layout) -> Vec<ByteRange> {
        match &self.content {
            Content::None => Vec::new(),
            Content::Resident(extents) => extents.clone(),
            Content::Clusters(stream) => {
                let mut content = ExtentBuilder::new(stream.size);
                for (at, run) in stream.located_runs(layout, stream.readable_len(layout)) {
                    content.append_at(at, run);
                }
                content.extents
            }
        }
    }

    fn ranges_in_use(&self, layout: Layout) -> impl Iterator<Item = ByteRange> {
        let record = ByteRange::new(ByteOffset::new(self.position), self.record_bytes as u64);
        let is_table = self.number == MFT_RECORD;
        let stream = self.stream().filter(|_| !is_table);
        let runs = stream
            .into_iter()
            .flat_map(move |stream| stream.located_runs(layout, stream.initialized_bytes))
            .map(|(_, run)| run);
        iter::once(record).chain(runs)
    }

    fn parent(&self) -> Option<ParentRef> {
        let name = self.name.as_ref()?;
        Some(ParentRef {
            until: name.changed.max(self.record_changed),
            ..name.parent()
        })
    }

    fn into_folder(self) -> Option<Folder> {
        let parent = self.parent().filter(|_| self.base_record.is_none())?;
        let name = self.name?.name;
        Some(Folder { name, parent })
    }

    fn into_known_file(self, extents: Vec<ByteRange>) -> KnownFile {
        KnownFile {
            extents,
            size: self.size(),
            name: self.name.map(|name| name.name),
            folder: None,
            timestamps: self.timestamps,
            confidence: Confidence::FsMetadata,
            source_object: Some(self.position),
        }
    }
}

fn stated_record_number(record: &[u8], sequence_at: usize) -> u64 {
    let states_number = sequence_at > RECORD_NUMBER_AT;
    u32_le(record, RECORD_NUMBER_AT)
        .filter(|_| states_number)
        .unwrap_or(0)
        .into()
}

fn verify_fixups(record: &[u8]) -> Option<(usize, usize)> {
    let sequence_at = usize::from(u16_le(record, 4)?);
    let sectors = usize::from(u16_le(record, 6)?).checked_sub(1)?;
    let sequence = u16_le(record, sequence_at)?;
    let is_intact = sectors > 0
        && (1..=sectors).all(|sector| {
            let last_bytes = u16_le(record, sector * SECTOR - FIXUP_BYTES);
            let real_bytes = u16_le(record, sequence_at + FIXUP_BYTES * sector);
            last_bytes == Some(sequence) && real_bytes.is_some()
        });
    is_intact.then_some((sequence_at, sectors))
}

fn apply_fixups(record: &mut [u8]) -> Option<usize> {
    let (sequence_at, sectors) = verify_fixups(record)?;
    for sector in 1..=sectors {
        let real_bytes: [u8; FIXUP_BYTES] = array(record, sequence_at + FIXUP_BYTES * sector)?;
        let end = sector * SECTOR;
        record
            .get_mut(end - FIXUP_BYTES..end)?
            .copy_from_slice(&real_bytes);
    }
    Some(sequence_at)
}

struct Attribute<'a> {
    at: usize,
    raw: &'a [u8],
}

impl<'a> Attribute<'a> {
    fn parse(record: &'a [u8], at: usize) -> Option<Self> {
        let len = usize::try_from(u32_le(record, at + 4)?).ok()?;
        let raw = record.get(at..)?.get(..len)?;
        (len >= ATTRIBUTE_HEADER_BYTES).then_some(Self { at, raw })
    }

    fn is_named(&self, name: &str) -> bool {
        let at = u16_le(self.raw, 10).map_or(0, usize::from);
        is_utf16_at(self.raw, at, self.raw[9], name)
    }

    fn resident_value(&self) -> Option<(usize, &'a [u8])> {
        let len = usize::try_from(u32_le(self.raw, 16)?).ok()?;
        let at = usize::from(u16_le(self.raw, 20)?);
        let value = self.raw.get(at..)?.get(..len)?;
        self.is_resident().then_some((self.at + at, value))
    }

    const fn is_resident(&self) -> bool {
        self.raw[8] == 0
    }

    fn non_resident_stream(&self) -> Option<Stream> {
        if self.is_resident() {
            return None;
        }
        let runs_at = usize::from(u16_le(self.raw, 32)?);
        let runs = decode_runs(self.raw.get(runs_at..)?)?;
        let first_cluster = u64_le(self.raw, 16)?;
        let end_cluster = runs
            .iter()
            .try_fold(first_cluster, |end, run| end.checked_add(run.clusters))?;
        let is_compressed = self.raw[12] != 0;
        let compression_unit = 1_u64.checked_shl(u16_le(self.raw, 34)?.into());
        let allocated_bytes = u64_le(self.raw, 40)?;
        let cluster_bytes = allocated_bytes.checked_div(end_cluster).filter(|bytes| {
            first_cluster == 0
                && bytes * end_cluster == allocated_bytes
                && is_allocation_size(*bytes, MAX_CLUSTER_BYTES)
        });
        Some(Stream {
            runs,
            cluster_range: first_cluster..end_cluster,
            size: u64_le(self.raw, 48)?,
            initialized_bytes: u64_le(self.raw, 56)?,
            compression_unit: compression_unit.filter(|_| is_compressed),
            cluster_bytes,
        })
    }
}

fn resident_extents(position: u64, sequence_at: usize, held: Range<usize>) -> Vec<ByteRange> {
    let mut content = ExtentBuilder::new(held.len() as u64);
    let mut at = held.start;
    while at < held.end {
        let (sector, at_in_sector) = (at / SECTOR, at % SECTOR);
        let (from, len) = match at_in_sector.checked_sub(SECTOR - FIXUP_BYTES) {
            None => (at, SECTOR - FIXUP_BYTES - at_in_sector),
            Some(replaced) => {
                let real_bytes_at = sequence_at + FIXUP_BYTES * (sector + 1);
                (real_bytes_at + replaced, FIXUP_BYTES - replaced)
            }
        };
        let from = ByteOffset::new(position.saturating_add(from as u64));
        content.append(ByteRange::new(from, len as u64));
        at += len;
    }
    content.extents
}

fn records_holding(list: &[u8], stream: &str) -> Vec<u64> {
    let mut records = Vec::new();
    let mut rest = list;
    while let Some(len) = u16_le(rest, 4).map(usize::from)
        && len >= ATTRIBUTE_LIST_ENTRY_BYTES
        && let Some((entry, after)) = rest.split_at_checked(len)
    {
        let kind = u32_le(entry, 0);
        let (name_chars, name_at) = (entry[6], usize::from(entry[7]));
        if kind == Some(ATTR_DATA) && is_utf16_at(entry, name_at, name_chars, stream) {
            records.extend(u64_le(entry, 16).map(|record| FileReference(record).number()));
        }
        rest = after;
    }
    records
}

fn is_utf16_at(raw: &[u8], at: usize, chars: u8, name: &str) -> bool {
    let units = raw.get(at..).unwrap_or_default();
    units.get(..2 * usize::from(chars)).is_some_and(|units| {
        name.encode_utf16()
            .flat_map(u16::to_le_bytes)
            .eq(units.iter().copied())
    })
}

enum Content {
    None,
    Resident(Vec<ByteRange>),
    Clusters(Stream),
}

struct Stream {
    runs: Vec<ClusterRun>,
    cluster_range: Range<u64>,
    size: u64,
    initialized_bytes: u64,
    compression_unit: Option<u64>,
    cluster_bytes: Option<u64>,
}

struct ClusterRun {
    lcn: Option<u64>,
    clusters: u64,
}

impl Stream {
    fn readable_len(&self, layout: Layout) -> u64 {
        let plain = self
            .uncompressed_clusters()
            .saturating_mul(layout.cluster_bytes);
        self.size.min(self.initialized_bytes).min(plain)
    }

    fn located_runs(&self, layout: Layout, end: u64) -> impl Iterator<Item = (u64, ByteRange)> {
        let mut next_cluster = self.cluster_range.start;
        self.runs.iter().filter_map(move |run| {
            let at = next_cluster.saturating_mul(layout.cluster_bytes);
            next_cluster += run.clusters;
            let len = run.clusters.saturating_mul(layout.cluster_bytes);
            let len = len.min(end.saturating_sub(at));
            let start = layout.offset_of(run.lcn?).filter(|_| len > 0)?;
            Some((at, ByteRange::new(start, len)))
        })
    }

    fn uncompressed_clusters(&self) -> u64 {
        let Some(unit) = self.compression_unit else {
            return u64::MAX;
        };
        let mut cluster = self.cluster_range.start;
        for run in &self.runs {
            if run.lcn.is_none() {
                return cluster - cluster % unit;
            }
            cluster += run.clusters;
        }
        u64::MAX
    }
}

fn decode_runs(raw: &[u8]) -> Option<Vec<ClusterRun>> {
    let mut runs = Vec::new();
    let mut previous_lcn = 0_i64;
    let mut rest = raw;
    loop {
        let (&sizes, after) = rest.split_first()?;
        if sizes == 0 {
            return Some(runs);
        }
        let (count_bytes, distance_bytes) = (usize::from(sizes & 0x0F), usize::from(sizes >> 4));
        if !(1..=8).contains(&count_bytes) || distance_bytes > 8 {
            return None;
        }
        let (count, after) = after.split_at_checked(count_bytes)?;
        let (distance, after) = after.split_at_checked(distance_bytes)?;
        let is_hole = distance.is_empty();
        let lcn = previous_lcn.checked_add(int_le(distance))?;
        runs.push(ClusterRun {
            lcn: if is_hole {
                None
            } else {
                Some(u64::try_from(lcn).ok()?)
            },
            clusters: uint_le(count),
        });
        previous_lcn = lcn;
        rest = after;
    }
}

fn uint_le(raw: &[u8]) -> u64 {
    raw.iter()
        .rev()
        .fold(0, |value, &byte| (value << 8) | u64::from(byte))
}

fn int_le(raw: &[u8]) -> i64 {
    let unused = 64 - 8 * raw.len().clamp(1, 8);
    (uint_le(raw) << unused).cast_signed() >> unused
}

#[derive(Clone, PartialEq, Eq)]
pub struct FileName {
    pub name: String,
    pub is_alias: bool,
    pub is_folder: bool,
    pub folder: FileReference,
    pub timestamps: Timestamps,
    pub changed: Option<SystemTime>,
    pub size: u64,
}

debug_redacting!(FileName {
    is_alias, is_folder, folder, timestamps, changed, size
} hides { name });

impl FileName {
    fn parse(value: &[u8]) -> Option<Self> {
        let [chars, namespace] = array(value, FILE_NAME_LEN_AT)?;
        if namespace > LAST_NAMESPACE {
            return None;
        }
        let name = value.get(FILE_NAME_AT..)?.get(..2 * usize::from(chars))?;
        Some(Self {
            name: complete_name(name)?,
            is_alias: namespace == DOS_NAMESPACE,
            is_folder: u32_le(value, 56)? & FOLDER_ATTRIBUTE_BIT != 0,
            folder: FileReference(u64_le(value, 0)?),
            timestamps: created_and_modified(value, 8),
            changed: u64_le(value, 24).and_then(filetime),
            size: u64_le(value, 48)?,
        })
    }

    fn preference(&self) -> (bool, Option<SystemTime>, &str) {
        (!self.is_alias, self.changed, &self.name)
    }

    const fn parent(&self) -> ParentRef {
        ParentRef {
            folder: self.folder,
            since: self.timestamps.created,
            until: self.changed,
        }
    }
}

fn complete_name(raw: &[u8]) -> Option<String> {
    let (units, _) = raw.as_chunks::<2>();
    let is_whole = !units.contains(&[0; 2]);
    utf16le_name(raw, MAX_NAME_CHARS).filter(|_| is_whole)
}

fn created_and_modified(raw: &[u8], at: usize) -> Timestamps {
    let time = |at| u64_le(raw, at).and_then(filetime);
    Timestamps {
        created: time(at),
        modified: time(at + 8),
        deleted: None,
    }
}

fn filetime(ticks: u64) -> Option<SystemTime> {
    if ticks == 0 {
        return None;
    }
    let nanos = (i128::from(ticks) - UNIX_EPOCH_TICKS) * 100;
    let away = Duration::from_nanos(u64::try_from(nanos.unsigned_abs()).ok()?);
    if nanos < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(away)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(away)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct UsnDeletion {
    pub name: String,
    pub folder: FileReference,
    pub record: u64,
    pub timestamp: Option<SystemTime>,
}

debug_redacting!(UsnDeletion { folder, record, timestamp } hides { name });

impl UsnDeletion {
    fn parse(entry: &[u8]) -> Option<Self> {
        if u16_le(entry, 4)? != 2 || u32_le(entry, 40)? & USN_REASON_FILE_DELETE == 0 {
            return None;
        }
        let name_bytes = usize::from(u16_le(entry, 56)?);
        let name_at = usize::from(u16_le(entry, 58)?);
        let raw = entry.get(name_at..)?.get(..name_bytes)?;
        Some(Self {
            name: complete_name(raw)?,
            folder: FileReference(u64_le(entry, 16)?),
            record: FileReference(u64_le(entry, 8)?).number(),
            timestamp: filetime(u64_le(entry, 32)?),
        })
    }

    fn complete(&self, file: &mut KnownFile, parent: &mut Option<ParentRef>) {
        file.timestamps.deleted = self.timestamp;
        if file.name.is_none() {
            file.name = Some(self.name.clone());
            *parent = Some(ParentRef {
                folder: self.folder,
                since: file.timestamps.created,
                until: self.timestamp,
            });
        }
    }
}

#[must_use]
pub fn usn_deletions(raw: &[u8]) -> Vec<UsnDeletion> {
    let mut deletions = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        let entry = usn_entry(rest);
        deletions.extend(entry.and_then(UsnDeletion::parse));
        let step = entry.map_or(ENTRY_ALIGNMENT, <[u8]>::len);
        rest = rest.get(step..).unwrap_or_default();
    }
    deletions
}

fn usn_entry(raw: &[u8]) -> Option<&[u8]> {
    let len = usize::try_from(u32_le(raw, 0)?).ok()?;
    let (major, minor) = (u16_le(raw, 4)?, u16_le(raw, 6)?);
    let is_valid = (USN_HEADER_BYTES..=USN_PAGE_BYTES).contains(&len)
        && len.is_multiple_of(ENTRY_ALIGNMENT)
        && (2..=4).contains(&major)
        && minor == 0;
    raw.get(..len).filter(|_| is_valid)
}

fn read_journal_tail<R: Read + Seek>(src: &mut R, extents: &[ByteRange]) -> Vec<u8> {
    let mut skip = total_len(extents).saturating_sub(MAX_JOURNAL_BYTES);
    let mut tail = Vec::new();
    for extent in extents {
        let skipped = skip.min(extent.len);
        skip -= skipped;
        let start = extent.start.get() + skipped;
        tail.extend(read_zero_filled(src, start, extent.len - skipped));
    }
    tail
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    pub at: ByteOffset,
    pub record: Option<FileReference>,
    pub name: FileName,
    pub until: Option<SystemTime>,
}

impl IndexEntry {
    const fn parent(&self) -> ParentRef {
        ParentRef {
            until: self.until,
            ..self.name.parent()
        }
    }

    fn parse(raw: &[u8], at: ByteOffset) -> Option<(Self, usize)> {
        let len = usize::from(u16_le(raw, 8)?);
        let key_len = usize::from(u16_le(raw, 10)?);
        let (key, after_key) = raw
            .get(INDEX_ENTRY_HEADER_BYTES..len)?
            .split_at_checked(key_len)?;
        let name_len = 2 * usize::from(*key.get(FILE_NAME_LEN_AT)?);
        let is_consistent =
            key_len == FILE_NAME_AT + name_len && after_key.len() <= MAX_AFTER_KEY_BYTES;
        let name = FileName::parse(key).filter(|_| is_consistent)?;
        let entry = Self {
            at,
            record: Some(FileReference(u64_le(raw, 0)?)),
            until: name.changed,
            name,
        };
        Some((entry, len))
    }

    fn from_name_alone(raw: &[u8], at: ByteOffset) -> Option<Self> {
        let name = FileName::parse(raw)?;
        let created = unix_seconds(name.timestamps.created?);
        PLAUSIBLE_FILE_TIMES.contains(&created).then_some(Self {
            at,
            record: None,
            until: name.changed,
            name,
        })
    }
}

#[must_use]
pub fn index_entries(raw: &[u8], at: ByteOffset) -> Vec<IndexEntry> {
    let len = verify_fixups(raw).map_or(0, |(_, sectors)| sectors * SECTOR);
    let mut buffer = raw.get(..len).unwrap_or_default().to_vec();
    if !is_index_buffer(raw) || len > INDEX_BUFFER_BYTES || apply_fixups(&mut buffer).is_none() {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut from = 0;
    while let Some(rest) = buffer.get(from..).filter(|rest| !rest.is_empty()) {
        let at = ByteOffset::new(at.get().saturating_add(from as u64));
        if let Some((entry, len)) = IndexEntry::parse(rest, at) {
            entries.push(entry);
            from += len.max(ENTRY_ALIGNMENT);
        } else {
            entries.extend(IndexEntry::from_name_alone(rest, at));
            from += ENTRY_ALIGNMENT;
        }
    }

    let list_len = u32_le(&buffer, INDEX_HEADER_AT + 4).map_or(0, u64::from);
    let list_end = at.get().saturating_add(INDEX_HEADER_AT as u64 + list_len);
    let listed_count = entries.partition_point(|entry| entry.at.get() < list_end);
    let listed = &mut entries[..listed_count];
    let last_change = listed.iter().filter_map(|entry| entry.until).max();
    for entry in listed {
        entry.until = last_change;
    }
    entries
}

pub(super) fn is_index_buffer(raw: &[u8]) -> bool {
    raw.starts_with(INDX_MAGIC)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileReference(u64);

impl FileReference {
    #[must_use]
    pub const fn new(number: u64, sequence: u16) -> Self {
        Self(number | (sequence as u64) << 48)
    }

    #[must_use]
    pub const fn number(self) -> u64 {
        self.0 & 0x0000_FFFF_FFFF_FFFF
    }
}

#[derive(Clone, Copy)]
struct ParentRef {
    folder: FileReference,
    since: Option<SystemTime>,
    until: Option<SystemTime>,
}

#[derive(Clone)]
struct Folder {
    name: String,
    parent: ParentRef,
}

type KnownFolders = BTreeMap<(FileReference, Option<SystemTime>), (Option<SystemTime>, Folder)>;

#[derive(Default)]
pub struct FolderCatalog<'a> {
    folders: KnownFolders,
    files_by_record: BTreeMap<(u64, SystemTime), ListedFile<'a>>,
    files_by_times_and_size: BTreeMap<(SystemTime, Option<SystemTime>, u64), ListedFile<'a>>,
    paths: PathInterner,
}

impl<'a> FolderCatalog<'a> {
    #[must_use]
    pub fn from_index_entries(entries: &'a [IndexEntry]) -> Self {
        let mut catalog = Self::default();
        for entry in entries {
            let name = &entry.name;
            let Timestamps {
                created, modified, ..
            } = name.timestamps;
            match (entry.record, created) {
                (Some(reference), _) if name.is_folder && !name.is_alias => {
                    let folder = Folder {
                        name: name.name.clone(),
                        parent: entry.parent(),
                    };
                    catalog.insert(reference, folder);
                }
                _ if name.is_folder => {}
                (Some(reference), Some(created)) => {
                    let key = (reference.number(), created);
                    keep_best_named(&mut catalog.files_by_record, key, entry);
                }
                (None, Some(created)) => {
                    let key = (created, modified, name.size);
                    keep_best_named(&mut catalog.files_by_times_and_size, key, entry);
                }
                (_, None) => {}
            }
        }
        catalog
    }

    fn link(&mut self, record: &mut FileRecord) {
        let Some(created) = record.timestamps.created else {
            return;
        };
        if let Some(listed) = self.files_by_record.get_mut(&(record.number, created)) {
            listed.has_record = true;
            let name = &mut record.name;
            name.get_or_insert_with(|| listed.entry.name.clone());
        }
        let made_then = self
            .files_by_times_and_size
            .range_mut((created, None, 0)..)
            .take_while(|((other, ..), _)| *other == created);
        for (_, listed) in made_then {
            listed.has_record = true;
        }
    }

    #[must_use]
    pub fn entry_by_times_and_size(&self, times: Timestamps, size: u64) -> Option<&'a IndexEntry> {
        let key = (times.created?, times.modified, size);
        let listed = self.files_by_times_and_size.get(&key)?;
        Some(listed.entry)
    }

    pub fn files_without_record(&mut self) -> Vec<KnownFile> {
        let numbered: HashSet<SystemTime> = self
            .files_by_record
            .keys()
            .map(|(_, created)| *created)
            .collect();
        let last_unnumbered: BTreeMap<SystemTime, &ListedFile<'_>> = self
            .files_by_times_and_size
            .iter()
            .map(|((created, ..), listed)| (*created, listed))
            .filter(|(created, _)| !numbered.contains(created))
            .collect();
        let entries: Vec<&IndexEntry> = self
            .files_by_record
            .values()
            .chain(last_unnumbered.into_values())
            .filter(|listed| !listed.has_record)
            .map(|listed| listed.entry)
            .collect();
        entries
            .into_iter()
            .map(|entry| KnownFile {
                name: Some(entry.name.name.clone()),
                folder: self.path_of(entry),
                timestamps: entry.name.timestamps,
                size: entry.name.size,
                extents: Vec::new(),
                confidence: Confidence::FsMetadata,
                source_object: Some(entry.at.get()),
            })
            .collect()
    }

    fn add_record(&mut self, record: FileRecord) {
        let FileRecord {
            number,
            sequence,
            is_deleted,
            ..
        } = record;
        let Some(folder) = record.into_folder().filter(|_| number > 0) else {
            return;
        };
        if is_deleted && let Some(sequence_while_live) = sequence.checked_sub(1) {
            let reference = FileReference::new(number, sequence_while_live);
            self.insert(reference, folder.clone());
        }
        self.insert(FileReference::new(number, sequence), folder);
    }

    #[must_use]
    pub fn path_of(&mut self, entry: &IndexEntry) -> Option<Arc<str>> {
        self.resolve(&HashMap::new(), entry.parent())
    }

    fn insert(&mut self, reference: FileReference, folder: Folder) {
        let ParentRef { since, until, .. } = folder.parent;
        keep_newest(&mut self.folders, (reference, since), until, folder);
    }

    fn resolve(
        &mut self,
        live_folders: &HashMap<FileReference, Folder>,
        parent: ParentRef,
    ) -> Option<Arc<str>> {
        let Self { folders, paths, .. } = self;
        paths.resolve(&parent, |parent| {
            if parent.folder.number() == ROOT_RECORD {
                return Some(("", *parent));
            }
            let folder = live_folders
                .get(&parent.folder)
                .or_else(|| only_folder_then(folders, parent))?;
            Some((folder.name.as_str(), folder.parent))
        })
    }
}

impl fmt::Debug for FolderCatalog<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FolderCatalog")
            .field("folders", &self.folders.len())
            .field("files_by_record", &self.files_by_record.len())
            .field(
                "files_by_times_and_size",
                &self.files_by_times_and_size.len(),
            )
            .finish_non_exhaustive()
    }
}

struct ListedFile<'a> {
    entry: &'a IndexEntry,
    has_record: bool,
}

fn keep_best_named<'a, K: Ord>(
    files: &mut BTreeMap<K, ListedFile<'a>>,
    key: K,
    entry: &'a IndexEntry,
) {
    let held = files.entry(key).or_insert(ListedFile {
        entry,
        has_record: false,
    });
    if held.entry.name.preference() < entry.name.preference() {
        held.entry = entry;
    }
}

fn only_folder_then<'f>(folders: &'f KnownFolders, parent: &ParentRef) -> Option<&'f Folder> {
    const MAX_FOLDERS_COMPARED: usize = 64;

    let ParentRef {
        folder,
        since,
        until,
    } = *parent;
    let mut there_then = folders
        .range((folder, None)..=(folder, until))
        .take(MAX_FOLDERS_COMPARED)
        .filter(|(_, (last_known, _))| *last_known >= since)
        .map(|(_, (_, folder))| folder);
    let first = there_then.next()?;
    let is_same =
        |other: &Folder| (&first.name, first.parent.folder) == (&other.name, other.parent.folder);
    there_then.all(is_same).then_some(first)
}
