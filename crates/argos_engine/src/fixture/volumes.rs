#![expect(
    clippy::cast_possible_truncation,
    reason = "the layouts are constants that fit their fields, and the byte patterns wrap"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Range, RangeInclusive};

use super::{put, range};
use crate::finding::ByteRange;
use crate::fs::FsKind;

pub const SECTOR: usize = 512;

const BOOT_SIGNATURE: [u8; 2] = [0x55, 0xAA];

#[derive(Clone, Debug)]
pub struct FilePlan {
    pub name: String,
    pub content: Vec<u8>,
    pub parts: Vec<(usize, usize)>,
}

impl FilePlan {
    #[must_use]
    pub fn new(name: &str, offset: usize, len: usize) -> Self {
        Self::fragmented(name, &[(offset, len)])
    }

    #[must_use]
    pub fn fragmented(name: &str, parts: &[(usize, usize)]) -> Self {
        let len: usize = parts.iter().map(|&(_, len)| len).sum();
        Self {
            name: name.to_owned(),
            content: (0..len).map(|at| ((at * 31 + 7) % 251) as u8).collect(),
            parts: parts.to_vec(),
        }
    }

    #[must_use]
    pub fn holding(name: &str, offset: usize, content: &[u8]) -> Self {
        Self {
            name: name.to_owned(),
            content: content.to_vec(),
            parts: vec![(offset, content.len())],
        }
    }

    #[must_use]
    pub fn with_content(self, content: Vec<u8>) -> Self {
        let planned: usize = self.parts.iter().map(|&(_, len)| len).sum();
        assert_eq!(content.len(), planned, "the content does not fill the plan");
        Self { content, ..self }
    }

    #[must_use]
    pub fn offset(&self) -> usize {
        self.parts[0].0
    }

    #[must_use]
    pub fn extents(&self) -> Vec<ByteRange> {
        self.parts.iter().map(|&(at, len)| range(at, len)).collect()
    }

    fn pieces(&self) -> impl Iterator<Item = (usize, &[u8])> {
        let mut content = self.content.as_slice();
        self.parts.iter().map(move |&(at, len)| {
            let (piece, rest) = content.split_at(len);
            content = rest;
            (at, piece)
        })
    }
}

fn put_fields(bytes: &mut [u8], fields: &[(usize, &[u8])]) {
    for &(at, value) in fields {
        put(bytes, at, value);
    }
}

fn structure(len: usize, fields: &[(usize, &[u8])]) -> Vec<u8> {
    let mut bytes = vec![0; len];
    put_fields(&mut bytes, fields);
    bytes
}

fn bitmap(len: usize, set_bits: impl IntoIterator<Item = usize>) -> Vec<u8> {
    let mut bitmap = vec![0; len];
    for bit in set_bits {
        bitmap[bit / 8] |= 1 << (bit % 8);
    }
    bitmap
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

#[must_use]
pub fn mbr(entries: &[(u32, u32, u8)]) -> Vec<u8> {
    let mut sector = structure(SECTOR, &[(510, &BOOT_SIGNATURE)]);
    for (entry, (first, sectors, kind)) in sector[446..510].chunks_mut(16).zip(entries) {
        entry[4] = *kind;
        put(entry, 8, &first.to_le_bytes());
        put(entry, 12, &sectors.to_le_bytes());
    }
    sector
}

#[must_use]
pub fn gpt_image(len: usize, partitions: &[RangeInclusive<u64>]) -> Vec<u8> {
    const ENTRY_COUNT: u32 = 128;
    const ENTRY_BYTES: u32 = 128;
    const USED_ENTRY_TYPE: [u8; 16] = [0x0F; 16];
    const PROTECTIVE: u8 = 0xEE;

    assert!(len.is_multiple_of(SECTOR), "a disk has whole sectors");
    let encode = |(index, lbas): (usize, &RangeInclusive<u64>)| {
        structure(
            ENTRY_BYTES as usize,
            &[
                (0, &USED_ENTRY_TYPE),
                (16, &[0xA0 + index as u8; 16]),
                (32, &lbas.start().to_le_bytes()),
                (40, &lbas.end().to_le_bytes()),
            ],
        )
    };
    let mut entries: Vec<u8> = partitions.iter().enumerate().flat_map(encode).collect();
    entries.resize((ENTRY_COUNT * ENTRY_BYTES) as usize, 0);

    let header = |entries_at: usize| {
        const REVISION: u32 = 0x0001_0000;
        const HEADER_BYTES: u32 = 92;
        let mut header = structure(
            SECTOR,
            &[
                (0, b"EFI PART"),
                (8, &REVISION.to_le_bytes()),
                (12, &HEADER_BYTES.to_le_bytes()),
                (72, &((entries_at / SECTOR) as u64).to_le_bytes()),
                (80, &ENTRY_COUNT.to_le_bytes()),
                (84, &ENTRY_BYTES.to_le_bytes()),
                (88, &crc32fast::hash(&entries).to_le_bytes()),
            ],
        );
        let checksum = crc32fast::hash(&header[..HEADER_BYTES as usize]);
        put(&mut header, 16, &checksum.to_le_bytes());
        header
    };
    let sectors = u32::try_from(len / SECTOR - 1).unwrap_or(u32::MAX);
    let backup_at = len - SECTOR;
    let (entries_at, backup_entries_at) = (2 * SECTOR, backup_at - entries.len());
    structure(
        len,
        &[
            (0, &mbr(&[(1, sectors, PROTECTIVE)])),
            (SECTOR, &header(entries_at)),
            (entries_at, &entries),
            (backup_entries_at, &entries),
            (backup_at, &header(backup_entries_at)),
        ],
    )
}

pub fn update_gpt_checksums(image: &mut [u8], header_at: usize) {
    let field = |image: &[u8], at: usize| {
        let raw = image[header_at + at..][..4].try_into();
        u32::from_le_bytes(raw.expect("four bytes")) as usize
    };
    let entries_at = field(image, 72).saturating_mul(SECTOR);
    let entries_bytes = field(image, 80).saturating_mul(field(image, 84));
    let entries_end = entries_at.saturating_add(entries_bytes);
    if let Some(entries) = image.get(entries_at..entries_end) {
        let checksum = crc32fast::hash(entries);
        put(image, header_at + 88, &checksum.to_le_bytes());
    }
    let header_bytes = field(image, 12).min(SECTOR);
    put(image, header_at + 16, &[0; 4]);
    let checksum = crc32fast::hash(&image[header_at..header_at + header_bytes]);
    put(image, header_at + 16, &checksum.to_le_bytes());
}

pub const NTFS_CLUSTER: usize = 4096;
pub const NTFS_RECORD: usize = 1024;

pub const NTFS_FIRST_FILE: u64 = 24;
pub const NTFS_FIRST_FILE_AT: usize = 4 * NTFS_CLUSTER + NTFS_FIRST_FILE as usize * NTFS_RECORD;

pub const NTFS_CREATED: u64 = 132_000_000_000_000_000;
pub const NTFS_WRITTEN: u64 = 132_100_000_000_000_000;
pub const NTFS_DELETED: u64 = 132_200_000_000_000_000;

pub const NTFS_HOLE: u64 = u64::MAX;

pub const NTFS_ROOT: u64 = 5;
const NTFS_FOLDER_FLAG: [u8; 4] = 0x1000_0000_u32.to_le_bytes();
const NTFS_DATA: u32 = 0x80;

#[derive(Clone, Debug)]
pub struct NtfsLayout {
    pub sector: usize,
    pub cluster: usize,
    pub record: usize,
    pub table: Vec<(u64, u64)>,
    pub formatted: u64,
}

impl Default for NtfsLayout {
    fn default() -> Self {
        Self {
            sector: SECTOR,
            cluster: NTFS_CLUSTER,
            record: NTFS_RECORD,
            table: vec![(4, 8)],
            formatted: NTFS_CREATED,
        }
    }
}

#[derive(Clone, Debug)]
pub struct NtfsVolume {
    bytes: Vec<u8>,
    layout: NtfsLayout,
    next_record: u64,
    used_clusters: BTreeSet<u64>,
}

impl NtfsVolume {
    const BITMAP_CLUSTER: u64 = 3;
    const MIRRORED_RECORDS: u64 = 4;

    #[must_use]
    pub fn new(len: usize) -> Self {
        Self::with_layout(len, NtfsLayout::default())
    }

    #[must_use]
    pub fn with_layout(len: usize, layout: NtfsLayout) -> Self {
        let table = layout.table.clone();
        let formatted = layout.formatted;
        let cluster_bytes = layout.cluster as u64;
        let mut volume = Self {
            bytes: vec![0; len],
            layout,
            next_record: NTFS_FIRST_FILE,
            used_clusters: BTreeSet::from([0]),
        };
        let clusters = volume.cluster_count();
        let table_clusters: u64 = table.iter().map(|&(_, count)| count).sum();
        let (mirror_bytes, bitmap_bytes) = (volume.mirror_bytes(), volume.bitmap_bytes());
        let mirror = [(volume.mirror_cluster(), volume.clusters_for(mirror_bytes))];
        let bitmap = [(Self::BITMAP_CLUSTER, volume.clusters_for(bitmap_bytes))];
        let bad_clusters = [(NTFS_HOLE, clusters)];
        let live = |name| NtfsRecord::live(name).created_at(formatted);
        volume.set(
            0,
            live("$MFT").stream("", &table, table_clusters * cluster_bytes),
        );
        volume.set(1, live("$MFTMirr").stream("", &mirror, mirror_bytes));
        volume.set(6, live("$Bitmap").stream("", &bitmap, bitmap_bytes));
        volume.set(
            8,
            live("$BadClus").stream("$Bad", &bad_clusters, clusters * cluster_bytes),
        );
        volume
    }

    fn cluster_count(&self) -> u64 {
        (self.bytes.len() / self.layout.cluster) as u64
    }

    fn clusters_for(&self, len: u64) -> u64 {
        len.div_ceil(self.layout.cluster as u64)
    }

    fn bitmap_bytes(&self) -> u64 {
        self.cluster_count().div_ceil(8)
    }

    fn mirror_bytes(&self) -> u64 {
        Self::MIRRORED_RECORDS * self.layout.record as u64
    }

    fn mirror_cluster(&self) -> u64 {
        self.cluster_count() - 1 - self.clusters_for(self.mirror_bytes())
    }

    fn cluster_offset(&self, cluster: u64) -> usize {
        cluster as usize * self.layout.cluster
    }

    #[must_use]
    pub fn offset_of(&self, number: u64) -> usize {
        let mut skip = number as usize * self.layout.record;
        for &(first, count) in &self.layout.table {
            let len = self.cluster_offset(count);
            if skip < len {
                return self.cluster_offset(first) + skip;
            }
            skip -= len;
        }
        panic!("the $MFT has no record {number}")
    }

    pub fn set(&mut self, number: u64, mut record: NtfsRecord) {
        for (first, count) in record.clusters_in_use() {
            self.used_clusters.extend(first..first + count);
        }
        record.cluster_bytes = self.layout.cluster;
        let at = self.offset_of(number);
        let raw = record.into_bytes(number, self.layout.record);
        put(&mut self.bytes, at, &raw);
    }

    pub fn add(&mut self, record: NtfsRecord) -> u64 {
        let number = self.next_record;
        self.next_record += 1;
        self.set(number, record);
        number
    }

    pub fn write(&mut self, cluster: u64, bytes: &[u8]) -> (u64, u64) {
        let at = self.cluster_offset(cluster);
        put(&mut self.bytes, at, bytes);
        (cluster, self.clusters_for(bytes.len() as u64))
    }

    pub fn add_file(&mut self, record: NtfsRecord, file: &FilePlan) -> u64 {
        let cluster_bytes = self.layout.cluster;
        let write = |(at, piece)| self.write((at / cluster_bytes) as u64, piece);
        let runs: Vec<_> = file.pieces().map(write).collect();
        self.add(record.stream("", &runs, file.content.len() as u64))
    }

    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        let used = self.used_clusters.iter().map(|&cluster| cluster as usize);
        let bitmap = bitmap(self.bitmap_bytes() as usize, used);
        self.write(Self::BITMAP_CLUSTER, &bitmap);
        let mirrored: Vec<u8> = (0..Self::MIRRORED_RECORDS)
            .flat_map(|number| &self.bytes[self.offset_of(number)..][..self.layout.record])
            .copied()
            .collect();
        self.write(self.mirror_cluster(), &mirrored);

        let boot = self.boot_sector();
        let sector = self.layout.sector;
        let last_sector_at = self.bytes.len() / sector * sector - sector;
        put(&mut self.bytes, 0, &boot);
        put(&mut self.bytes, last_sector_at, &boot);
        self.bytes
    }

    fn boot_sector(&self) -> Vec<u8> {
        let NtfsLayout {
            sector,
            cluster,
            record,
            ref table,
            ..
        } = self.layout;
        let as_power_of_two = |value: usize| (256 - value.ilog2()) as u8;
        let sectors_per_cluster = match cluster / sector {
            count @ 0..=128 => count as u8,
            count => as_power_of_two(count),
        };
        let record_size = if record < cluster {
            as_power_of_two(record)
        } else {
            (record / cluster) as u8
        };
        let sectors_before_backup = (self.bytes.len() / sector - 1) as u64;
        structure(
            SECTOR,
            &[
                (0, &[0xEB, 0x52, 0x90]),
                (3, b"NTFS    "),
                (11, &(sector as u16).to_le_bytes()),
                (13, &[sectors_per_cluster]),
                (40, &sectors_before_backup.to_le_bytes()),
                (48, &table[0].0.to_le_bytes()),
                (56, &self.mirror_cluster().to_le_bytes()),
                (64, &[record_size]),
                (510, &BOOT_SIGNATURE),
            ],
        )
    }
}

#[must_use]
pub fn ntfs_volume(len: usize, file: &FilePlan) -> Vec<u8> {
    let mut volume = NtfsVolume::new(len);
    volume.add_file(NtfsRecord::deleted(&file.name), file);
    volume.into_bytes()
}

#[derive(Clone, Debug)]
pub struct NtfsRecord {
    flags: u16,
    sequence: u16,
    base: Option<u64>,
    update_sequence_at: usize,
    attributes: Vec<u8>,
    last_attribute_at: usize,
    runs: Vec<(u64, u64)>,
    cluster_bytes: usize,
}

impl NtfsRecord {
    const IN_USE: u16 = 1;
    const FOLDER: u16 = 2;
    const TIMES_AT: usize = 24;
    const TIMES_BYTES: usize = 48;
    const FILE_NAME_AT: usize = Self::TIMES_AT + Self::TIMES_BYTES + 24;

    #[must_use]
    pub fn live(name: &str) -> Self {
        Self {
            flags: Self::IN_USE,
            ..Self::deleted(name)
        }
    }

    #[must_use]
    pub fn deleted(name: &str) -> Self {
        let times = structure(
            Self::TIMES_BYTES,
            &[
                (0, &NTFS_CREATED.to_le_bytes()),
                (8, &NTFS_WRITTEN.to_le_bytes()),
                (16, &NTFS_WRITTEN.to_le_bytes()),
            ],
        );
        let nameless = Self {
            base: None,
            ..Self::extension(0)
        }
        .attribute(0x10, &times);
        if name.is_empty() {
            nameless
        } else {
            nameless.attribute(0x30, &ntfs_file_name(name, NTFS_CREATED, 0))
        }
    }

    #[must_use]
    pub fn extension(base: u64) -> Self {
        Self {
            flags: 0,
            sequence: 1,
            base: Some(base),
            update_sequence_at: 48,
            attributes: Vec::new(),
            last_attribute_at: 0,
            runs: Vec::new(),
            cluster_bytes: NTFS_CLUSTER,
        }
    }

    #[must_use]
    pub fn created_at(mut self, time: u64) -> Self {
        put(&mut self.attributes, Self::TIMES_AT, &time.to_le_bytes());
        self
    }

    #[must_use]
    pub fn as_folder(mut self) -> Self {
        self.flags |= Self::FOLDER;
        let flags_at = Self::FILE_NAME_AT + 56;
        put(&mut self.attributes, flags_at, &NTFS_FOLDER_FLAG);
        self
    }

    #[must_use]
    pub fn in_folder(mut self, reference: u64) -> Self {
        let parent_at = Self::FILE_NAME_AT;
        put(&mut self.attributes, parent_at, &reference.to_le_bytes());
        self
    }

    #[must_use]
    pub fn with_times(mut self, times: Range<u64>) -> Self {
        for times_at in [Self::TIMES_AT, Self::FILE_NAME_AT + 8] {
            put_fields(
                &mut self.attributes[times_at..],
                &[
                    (0, &times.start.to_le_bytes()),
                    (16, &times.end.to_le_bytes()),
                ],
            );
        }
        self
    }

    #[must_use]
    pub fn with_sequence_number(mut self, sequence: u16) -> Self {
        self.sequence = sequence;
        self
    }

    #[must_use]
    pub fn without_record_number(mut self) -> Self {
        self.update_sequence_at = 42;
        self
    }

    #[must_use]
    pub fn compressed(mut self) -> Self {
        const IS_COMPRESSED: u16 = 1;
        const UNIT_IS_16_CLUSTERS: u16 = 4;
        put_fields(
            &mut self.attributes[self.last_attribute_at..],
            &[
                (12, &IS_COMPRESSED.to_le_bytes()),
                (34, &UNIT_IS_16_CLUSTERS.to_le_bytes()),
            ],
        );
        self
    }

    #[must_use]
    pub fn initialized_to(mut self, bytes: u64) -> Self {
        let initialized_at = self.last_attribute_at + 56;
        put(&mut self.attributes, initialized_at, &bytes.to_le_bytes());
        self
    }

    fn clusters_in_use(&self) -> impl Iterator<Item = (u64, u64)> {
        let is_live = self.flags & Self::IN_USE != 0;
        self.runs
            .iter()
            .copied()
            .filter(move |&(first, _)| is_live && first != NTFS_HOLE)
    }

    #[must_use]
    pub fn attribute(self, kind: u32, value: &[u8]) -> Self {
        const VALUE_AT: u16 = 24;
        let len = usize::from(VALUE_AT) + value.len().next_multiple_of(8);
        self.with_attribute(&structure(
            len,
            &[
                (0, &kind.to_le_bytes()),
                (4, &(len as u32).to_le_bytes()),
                (16, &(value.len() as u32).to_le_bytes()),
                (20, &VALUE_AT.to_le_bytes()),
                (VALUE_AT.into(), value),
            ],
        ))
    }

    fn with_attribute(mut self, attribute: &[u8]) -> Self {
        self.last_attribute_at = self.attributes.len();
        self.attributes.extend(attribute);
        self
    }

    #[must_use]
    pub fn stream(self, name: &str, runs: &[(u64, u64)], size: u64) -> Self {
        let mut record = self.continued_stream(name, 0, runs);
        let size_at = record.last_attribute_at + 48;
        put(&mut record.attributes, size_at, &size.to_le_bytes());
        record.initialized_to(size)
    }

    #[must_use]
    pub fn continued_stream(mut self, name: &str, first_cluster: u64, runs: &[(u64, u64)]) -> Self {
        const NAME_AT: usize = 64;
        self.runs.extend(runs);
        let name = utf16(name);
        let runs_at = (NAME_AT + name.len()).next_multiple_of(8);
        let run_list = run_list(runs);
        let len = (runs_at + run_list.len()).next_multiple_of(8);
        let end = first_cluster + runs.iter().map(|(_, count)| count).sum::<u64>();
        self.with_attribute(&structure(
            len,
            &[
                (0, &NTFS_DATA.to_le_bytes()),
                (4, &(len as u32).to_le_bytes()),
                (8, &[1, (name.len() / 2) as u8]),
                (10, &(NAME_AT as u16).to_le_bytes()),
                (16, &first_cluster.to_le_bytes()),
                (24, &end.wrapping_sub(1).to_le_bytes()),
                (32, &(runs_at as u16).to_le_bytes()),
                (NAME_AT, &name),
                (runs_at, &run_list),
            ],
        ))
    }

    #[must_use]
    pub fn attribute_list(self, stream: &str, parts: &[(u64, u64)]) -> Self {
        const NAME_AT: usize = 26;
        let name = utf16(stream);
        let len = (NAME_AT + name.len()).next_multiple_of(8);
        let encode = |&(first_cluster, record): &(u64, u64)| {
            structure(
                len,
                &[
                    (0, &NTFS_DATA.to_le_bytes()),
                    (4, &(len as u16).to_le_bytes()),
                    (6, &[(name.len() / 2) as u8, NAME_AT as u8]),
                    (8, &first_cluster.to_le_bytes()),
                    (16, &ntfs_reference(record, 1).to_le_bytes()),
                    (NAME_AT, &name),
                ],
            )
        };
        let entries: Vec<u8> = parts.iter().flat_map(encode).collect();
        self.attribute(0x20, &entries)
    }

    fn update_allocated_sizes(&mut self) {
        let cluster_bytes = self.cluster_bytes as u64;
        let mut rest = self.attributes.as_mut_slice();
        while !rest.is_empty() {
            let len = u64_at(rest, 0) >> 32;
            let is_non_resident = rest[8] == 1;
            let first_cluster = u64_at(rest, 16);
            if is_non_resident && first_cluster == 0 {
                let held = u64_at(rest, 24).wrapping_add(1) * cluster_bytes;
                let size = u64_at(rest, 48);
                let allocated = size.next_multiple_of(cluster_bytes).max(held);
                put(rest, 40, &allocated.to_le_bytes());
            }
            rest = &mut rest[len as usize..];
        }
    }

    #[must_use]
    pub fn into_bytes(mut self, number: u64, len: usize) -> Vec<u8> {
        self.update_allocated_sizes();
        let sectors = len / SECTOR;
        let update_sequence_at = self.update_sequence_at;
        let attributes_at = (update_sequence_at + 2 * (sectors + 1)).next_multiple_of(8);
        let end = attributes_at + self.attributes.len();
        let base = self.base.map_or(0, |base| ntfs_reference(base, 1));
        let mut raw = structure(
            len,
            &[
                (0, b"FILE"),
                (4, &(update_sequence_at as u16).to_le_bytes()),
                (6, &(sectors as u16 + 1).to_le_bytes()),
                (16, &self.sequence.to_le_bytes()),
                (20, &(attributes_at as u16).to_le_bytes()),
                (22, &self.flags.to_le_bytes()),
                (24, &(end as u32 + 8).to_le_bytes()),
                (28, &(len as u32).to_le_bytes()),
                (32, &base.to_le_bytes()),
                (attributes_at, &self.attributes),
                (end, &u32::MAX.to_le_bytes()),
            ],
        );
        if update_sequence_at > 44 {
            put(&mut raw, 44, &(number as u32).to_le_bytes());
        }
        apply_update_sequence(&mut raw);
        raw
    }
}

#[must_use]
pub const fn ntfs_reference(number: u64, sequence: u16) -> u64 {
    number | (sequence as u64) << 48
}

#[must_use]
pub fn ntfs_file_name(name: &str, created: u64, size: u64) -> Vec<u8> {
    const NAME_AT: usize = 66;
    let name = utf16(name);
    structure(
        NAME_AT + name.len(),
        &[
            (0, &ntfs_reference(NTFS_ROOT, 1).to_le_bytes()),
            (8, &created.to_le_bytes()),
            (16, &NTFS_WRITTEN.to_le_bytes()),
            (48, &size.to_le_bytes()),
            (64, &[(name.len() / 2) as u8, 1]),
            (NAME_AT, &name),
        ],
    )
}

#[must_use]
pub fn ntfs_folder_name(parent: u64, name: &str, times: Range<u64>) -> Vec<u8> {
    let mut value = ntfs_file_name(name, times.start, 0);
    put_fields(
        &mut value,
        &[
            (0, &parent.to_le_bytes()),
            (24, &times.end.to_le_bytes()),
            (56, &NTFS_FOLDER_FLAG),
        ],
    );
    value
}

fn apply_update_sequence(raw: &mut [u8]) {
    let field = |at: usize| usize::from(u16::from_le_bytes([raw[at], raw[at + 1]]));
    let (array_at, entries) = (field(4), field(6));
    raw[array_at] = 1;
    for sector in 1..entries {
        let end = sector * SECTOR;
        raw.copy_within(end - 2..end, array_at + 2 * sector);
        put(raw, end - 2, &1_u16.to_le_bytes());
    }
}

fn run_list(runs: &[(u64, u64)]) -> Vec<u8> {
    let encode = |value: i64| {
        let bits = 65 - value.unsigned_abs().leading_zeros();
        value.to_le_bytes()[..bits.div_ceil(8) as usize].to_vec()
    };
    let mut list = Vec::new();
    let mut previous = 0;
    for &(first, count) in runs {
        let count = encode(count.cast_signed());
        let distance = if first == NTFS_HOLE {
            Vec::new()
        } else {
            let first = first.cast_signed();
            encode(first - std::mem::replace(&mut previous, first))
        };
        list.push((distance.len() << 4 | count.len()) as u8);
        list.extend(count);
        list.extend(distance);
    }
    list.push(0);
    list
}

#[must_use]
pub fn ntfs_index_buffer(entries: &[(u64, Vec<u8>)], removed: &[u64]) -> Vec<u8> {
    const HEADER_AT: usize = 0x18;
    const FIRST_ENTRY_AT: usize = 0x40;
    const IS_LAST: u8 = 2;

    let end_entry = structure(16, &[(8, &[16]), (12, &[IS_LAST])]);
    let mut buffer = vec![0; 4096];
    let mut write_list = |listed: &[&(u64, Vec<u8>)]| {
        let list: Vec<u8> = listed
            .iter()
            .flat_map(|(record, key)| ntfs_index_entry(*record, key))
            .chain(end_entry.clone())
            .collect();
        put(&mut buffer, FIRST_ENTRY_AT, &list);
        FIRST_ENTRY_AT + list.len() - HEADER_AT
    };
    let mut listed: Vec<&(u64, Vec<u8>)> = entries.iter().collect();
    let mut used = write_list(&listed);
    for record in removed {
        let index = listed.iter().position(|(other, _)| other == record);
        listed.remove(index.expect("an entry for the removed record"));
        used = write_list(&listed);
    }

    let first_entry = (FIRST_ENTRY_AT - HEADER_AT) as u32;
    put_fields(
        &mut buffer,
        &[
            (0, b"INDX"),
            (4, &40_u16.to_le_bytes()),
            (6, &9_u16.to_le_bytes()),
            (HEADER_AT, &first_entry.to_le_bytes()),
            (HEADER_AT + 4, &(used as u32).to_le_bytes()),
        ],
    );
    apply_update_sequence(&mut buffer);
    buffer
}

fn ntfs_index_entry(record: u64, key: &[u8]) -> Vec<u8> {
    let len = (16 + key.len()).next_multiple_of(8);
    structure(
        len,
        &[
            (0, &ntfs_reference(record, 1).to_le_bytes()),
            (8, &(len as u16).to_le_bytes()),
            (10, &(key.len() as u16).to_le_bytes()),
            (16, key),
        ],
    )
}

#[must_use]
pub fn usn_deletion(name: &str, record: u64, time: u64) -> Vec<u8> {
    const NAME_AT: usize = 60;
    const DELETED_AND_CLOSED: u32 = 0x8000_0200;
    let name = utf16(name);
    let len = (NAME_AT + name.len()).next_multiple_of(8);
    structure(
        len,
        &[
            (0, &(len as u32).to_le_bytes()),
            (4, &2_u16.to_le_bytes()),
            (8, &ntfs_reference(record, 1).to_le_bytes()),
            (16, &ntfs_reference(NTFS_ROOT, 1).to_le_bytes()),
            (32, &time.to_le_bytes()),
            (40, &DELETED_AND_CLOSED.to_le_bytes()),
            (56, &(name.len() as u16).to_le_bytes()),
            (58, &(NAME_AT as u16).to_le_bytes()),
            (NAME_AT, &name),
        ],
    )
}

pub const EXT4_BLOCK: usize = 1024;
pub const EXT4_BLOCKS_PER_GROUP: usize = 8192;
pub const EXT4_ROOT: usize = 2;
pub const EXT4_DATA_AT: usize = 64 * EXT4_BLOCK;
pub const EXT4_FORMATTED: u32 = 1_590_000_000;

pub const EXT4_JOURNAL: usize = 8;
pub const EXT4_JOURNAL_BLOCKS: usize = 11;
pub const EXT4_EXTENT_LEAF: usize = 19;
pub const EXT4_BLOCK_BITMAP: usize = 40;

pub const EXT4_DELETED_FILE: usize = 12;
pub const EXT4_DELETED_FILE_AT: usize =
    EXT4_INODE_TABLE * EXT4_BLOCK + (EXT4_DELETED_FILE - 1) * EXT4_INODE_BYTES;
pub const EXT4_JOURNALED_CREATION_AT: usize = ext4_journaled_file_at(EXT4_JOURNAL + 2);
pub const EXT4_JOURNALED_DELETION_AT: usize = ext4_journaled_file_at(EXT4_JOURNAL + 6);

const EXT4_INODE_BYTES: usize = 256;
const EXT4_INODES_PER_GROUP: usize = 16;
const EXT4_INODE_TABLE: usize = 3;
const EXT4_ROOT_BLOCK: usize = 7;
const EXT4_INODE_BITMAP: usize = EXT4_BLOCK_BITMAP + 1;
const EXT4_DESCRIPTOR_BYTES: usize = 64;
const EXT4_JOURNAL_INODE: usize = 8;
const EXT4_REGULAR_FILE: u16 = 0o100_644;
const EXT4_EXTENTS_IN_INODE: usize = 4;

const JBD2_REVOKE: u32 = 1;
const JBD2_64_BIT: u32 = 2;
const JBD2_CHECKSUM_V2: u32 = 8;
const JBD2_CHECKSUM_V3: u32 = 0x10;
const JBD2_FEATURES: u32 = JBD2_REVOKE | JBD2_64_BIT | JBD2_CHECKSUM_V3;

type JournaledBlock = (usize, Vec<u8>);

const fn ext4_journaled_file_at(copy_block: usize) -> usize {
    copy_block * EXT4_BLOCK + EXT4_DELETED_FILE_AT % EXT4_BLOCK
}

#[must_use]
pub fn ext4_volume(len: usize, file: &FilePlan) -> Vec<u8> {
    ext4_volume_with_journal(len, file, JBD2_FEATURES)
}

#[must_use]
pub fn ext4_volume_with_journal(len: usize, file: &FilePlan, features: u32) -> Vec<u8> {
    let extents = ext4_extent_node(&ext4_extents(file));
    let has_leaf = file.parts.len() > EXT4_EXTENTS_IN_INODE;
    let tree = if has_leaf {
        &ext4_index_node(EXT4_EXTENT_LEAF)
    } else {
        &extents
    };
    let written = ext4_inode(EXT4_REGULAR_FILE, 1, file.content.len(), tree);
    let mut deleted = ext4_inode(EXT4_REGULAR_FILE, 0, 0, &ext4_extent_node(&[]));
    let deletion_time = 1_700_000_000_u32.to_le_bytes();
    put_fields(&mut deleted, &[(12, &deletion_time), (20, &deletion_time)]);

    let mut entries = vec![(EXT4_ROOT, "."), (EXT4_ROOT, ".."), (11, "lost+found")];
    let without_file = ext4_directory(&entries, |_| false);
    entries.push((EXT4_DELETED_FILE, &file.name));
    let with_file = ext4_directory(&entries, |_| false);

    let table_block = |inode: &[u8]| {
        let (block, at) = (
            EXT4_DELETED_FILE_AT / EXT4_BLOCK,
            EXT4_DELETED_FILE_AT % EXT4_BLOCK,
        );
        (block, structure(EXT4_BLOCK, &[(at, inode)]))
    };
    let mut creation = vec![table_block(&written), (EXT4_ROOT_BLOCK, with_file)];
    let deletion = vec![table_block(&deleted), (EXT4_ROOT_BLOCK, without_file)];
    let mut volume = Ext4Volume::new(len);
    if has_leaf {
        creation.push((EXT4_EXTENT_LEAF, structure(EXT4_BLOCK, &[(0, &extents)])));
        volume.write_block(EXT4_EXTENT_LEAF, &extents);
    }
    volume.set(EXT4_DELETED_FILE, &deleted);
    volume.write_block(EXT4_JOURNAL, &jbd2_journal(features, &[creation, deletion]));
    let mut image = volume.into_bytes();
    for (at, piece) in file.pieces() {
        put(&mut image, at, piece);
    }
    image
}

pub fn mark_ext4_blocks_used(image: &mut [u8], used: &[Range<usize>]) {
    let used = used.iter().cloned().flatten().collect();
    let (bitmap, free) = ext4_block_bitmap(0, image.len() / EXT4_BLOCK, &used);
    let descriptor_at = 2 * EXT4_BLOCK;
    put_fields(
        image,
        &[
            (EXT4_BLOCK_BITMAP * EXT4_BLOCK, &bitmap),
            (descriptor_at, &(EXT4_BLOCK_BITMAP as u32).to_le_bytes()),
            (descriptor_at + 12, &free.to_le_bytes()),
        ],
    );
}

fn ext4_block_bitmap(group: usize, blocks: usize, used: &BTreeSet<usize>) -> (Vec<u8>, u16) {
    let is_used = |bit: &usize| {
        let block = group * EXT4_BLOCKS_PER_GROUP + bit + 1;
        block >= blocks || used.contains(&block)
    };
    let used: Vec<usize> = (0..EXT4_BLOCKS_PER_GROUP).filter(is_used).collect();
    let free = EXT4_BLOCKS_PER_GROUP - used.len();
    (bitmap(EXT4_BLOCK, used), free as u16)
}

#[derive(Clone, Debug)]
struct Ext4Folder {
    block: usize,
    entries: Vec<(usize, String)>,
}

#[derive(Clone, Debug)]
pub struct Ext4Volume {
    bytes: Vec<u8>,
    used_inodes: BTreeSet<usize>,
    used_blocks: BTreeSet<usize>,
    folders: BTreeMap<usize, Ext4Folder>,
}

impl Ext4Volume {
    const INODE_TABLE_BLOCKS: usize = EXT4_INODES_PER_GROUP * EXT4_INODE_BYTES / EXT4_BLOCK;
    const GROUPS_WITH_SUPERBLOCK: [usize; 5] = [0, 1, 3, 5, 7];

    #[must_use]
    pub fn new(len: usize) -> Self {
        let mut volume = Self {
            bytes: vec![0; len],
            used_inodes: (1..11).collect(),
            used_blocks: BTreeSet::from([0]),
            folders: BTreeMap::new(),
        };
        for group in 0..volume.group_count() {
            let first = group * EXT4_BLOCKS_PER_GROUP;
            let metadata = first + 1..first + EXT4_INODE_TABLE + Self::INODE_TABLE_BLOCKS;
            let bitmaps = [first + EXT4_BLOCK_BITMAP, first + EXT4_INODE_BITMAP];
            volume.used_blocks.extend(metadata.chain(bitmaps));
        }
        volume.create_folder(EXT4_ROOT, EXT4_ROOT, EXT4_ROOT_BLOCK);
        volume.folder_in_group(0, EXT4_ROOT, "lost+found");

        let journal_bytes = EXT4_JOURNAL_BLOCKS * EXT4_BLOCK;
        let inode = ext4_inode(0o100_600, 1, journal_bytes, &ext4_journal_tree());
        volume.set(EXT4_JOURNAL_INODE, &inode);
        volume.write_block(EXT4_JOURNAL, &jbd2_journal(JBD2_FEATURES, &[]));
        let journal = EXT4_JOURNAL..EXT4_JOURNAL + EXT4_JOURNAL_BLOCKS;
        volume.used_blocks.extend(journal);
        volume
    }

    fn block_count(&self) -> usize {
        self.bytes.len() / EXT4_BLOCK
    }

    fn group_count(&self) -> usize {
        (self.block_count() - 1).div_ceil(EXT4_BLOCKS_PER_GROUP)
    }

    #[must_use]
    pub fn offset_of(&self, inode: usize) -> usize {
        let (group, index) = (
            (inode - 1) / EXT4_INODES_PER_GROUP,
            (inode - 1) % EXT4_INODES_PER_GROUP,
        );
        assert!(
            group < self.group_count(),
            "the volume has no inode {inode}"
        );
        let table = group * EXT4_BLOCKS_PER_GROUP + EXT4_INODE_TABLE;
        table * EXT4_BLOCK + index * EXT4_INODE_BYTES
    }

    fn set(&mut self, number: usize, inode: &[u8]) {
        let at = self.offset_of(number);
        put(&mut self.bytes, at, inode);
    }

    fn write_block(&mut self, block: usize, content: &[u8]) {
        put(&mut self.bytes, block * EXT4_BLOCK, content);
    }

    fn allocate_inode(&mut self, group: usize) -> usize {
        let last = self.group_count() * EXT4_INODES_PER_GROUP;
        let free = (group * EXT4_INODES_PER_GROUP + 1..=last)
            .find(|inode| !self.used_inodes.contains(inode))
            .expect("a free inode");
        self.used_inodes.insert(free);
        free
    }

    fn allocate_metadata_block(&mut self, group: usize) -> usize {
        let first = group * EXT4_BLOCKS_PER_GROUP;
        let free = (first + EXT4_INODE_BITMAP..first + EXT4_DATA_AT / EXT4_BLOCK)
            .find(|block| !self.used_blocks.contains(block))
            .expect("a free block");
        self.used_blocks.insert(free);
        free
    }

    fn create_folder(&mut self, inode: usize, parent: usize, block: usize) {
        self.used_blocks.insert(block);
        let entries = vec![(inode, ".".to_owned()), (parent, "..".to_owned())];
        self.folders.insert(inode, Ext4Folder { block, entries });
        let tree = ext4_extent_node(&[(block, 1)]);
        self.set(inode, &ext4_inode(0o040_755, 2, EXT4_BLOCK, &tree));
    }

    fn add_directory_entry(&mut self, folder: usize, inode: usize, name: &str) {
        let folder = self.folders.get_mut(&folder).expect("a folder");
        folder.entries.push((inode, name.to_owned()));
    }

    pub fn folder(&mut self, parent: usize, name: &str) -> usize {
        self.folder_in_group(self.group_count() - 1, parent, name)
    }

    fn folder_in_group(&mut self, group: usize, parent: usize, name: &str) -> usize {
        let inode = self.allocate_inode(group);
        let block = self.allocate_metadata_block(group);
        self.create_folder(inode, parent, block);
        self.add_directory_entry(parent, inode, name);
        inode
    }

    pub fn add(&mut self, folder: usize, plan: &FilePlan) -> usize {
        for (at, piece) in plan.pieces() {
            put(&mut self.bytes, at, piece);
        }
        let extents = ext4_extents(plan);
        for &(first, count) in &extents {
            self.used_blocks.extend(first..first + count);
        }
        let mut tree = ext4_extent_node(&extents);
        if extents.len() > EXT4_EXTENTS_IN_INODE {
            let leaf = self.allocate_metadata_block(0);
            self.write_block(leaf, &tree);
            tree = ext4_index_node(leaf);
        }
        let number = self.allocate_inode(0);
        let inode = ext4_inode(EXT4_REGULAR_FILE, 1, plan.content.len(), &tree);
        self.set(number, &inode);
        self.add_directory_entry(folder, number, &plan.name);
        number
    }

    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        for Ext4Folder { block, entries } in self.folders.values() {
            let entries: Vec<_> = entries
                .iter()
                .map(|(inode, name)| (*inode, name.as_str()))
                .collect();
            let directory = ext4_directory(&entries, |inode| self.folders.contains_key(&inode));
            put(&mut self.bytes, block * EXT4_BLOCK, &directory);
        }
        let descriptors: Vec<u8> = (0..self.group_count())
            .flat_map(|group| self.write_block_bitmap(group))
            .collect();
        let mut superblock = ext4_superblock(self.block_count());
        for group in Self::GROUPS_WITH_SUPERBLOCK {
            if group < self.group_count() {
                superblock[90] = group as u8;
                let first = group * EXT4_BLOCKS_PER_GROUP + 1;
                self.write_block(first, &superblock);
                self.write_block(first + 1, &structure(EXT4_BLOCK, &[(0, &descriptors)]));
            }
        }
        self.bytes
    }

    fn write_block_bitmap(&mut self, group: usize) -> Vec<u8> {
        let first = group * EXT4_BLOCKS_PER_GROUP;
        let (bitmap, free) = ext4_block_bitmap(group, self.block_count(), &self.used_blocks);
        self.write_block(first + EXT4_BLOCK_BITMAP, &bitmap);
        let absolute = |block: usize| ((first + block) as u32).to_le_bytes();
        structure(
            EXT4_DESCRIPTOR_BYTES,
            &[
                (0, &absolute(EXT4_BLOCK_BITMAP)),
                (4, &absolute(EXT4_INODE_BITMAP)),
                (8, &absolute(EXT4_INODE_TABLE)),
                (12, &free.to_le_bytes()),
            ],
        )
    }
}

fn ext4_extents(file: &FilePlan) -> Vec<(usize, usize)> {
    let to_blocks = |&(at, len): &(usize, usize)| (at / EXT4_BLOCK, len.div_ceil(EXT4_BLOCK));
    file.parts.iter().map(to_blocks).collect()
}

fn ext4_journal_tree() -> Vec<u8> {
    ext4_extent_node(&[(EXT4_JOURNAL, EXT4_JOURNAL_BLOCKS)])
}

#[must_use]
pub fn ext4_superblock(blocks: usize) -> Vec<u8> {
    const MAGIC: u16 = 0xEF53;
    const FIRST_DATA_BLOCK: u32 = 1;
    const HAS_64_BIT_BLOCKS: u32 = 0x80;
    let blocks = u32::try_from(blocks).unwrap_or(u32::MAX);
    let groups = (blocks - 1).div_ceil(EXT4_BLOCKS_PER_GROUP as u32);
    let inodes_per_group = EXT4_INODES_PER_GROUP as u32;
    let journal_bytes = (EXT4_JOURNAL_BLOCKS * EXT4_BLOCK) as u32;
    structure(
        EXT4_BLOCK,
        &[
            (0, &(groups * inodes_per_group).to_le_bytes()),
            (4, &blocks.to_le_bytes()),
            (20, &FIRST_DATA_BLOCK.to_le_bytes()),
            (32, &(EXT4_BLOCKS_PER_GROUP as u32).to_le_bytes()),
            (40, &inodes_per_group.to_le_bytes()),
            (56, &MAGIC.to_le_bytes()),
            (88, &(EXT4_INODE_BYTES as u16).to_le_bytes()),
            (96, &HAS_64_BIT_BLOCKS.to_le_bytes()),
            (224, &(EXT4_JOURNAL_INODE as u32).to_le_bytes()),
            (254, &(EXT4_DESCRIPTOR_BYTES as u16).to_le_bytes()),
            (264, &EXT4_FORMATTED.to_le_bytes()),
            (268, &ext4_journal_tree()),
            (332, &journal_bytes.to_le_bytes()),
        ],
    )
}

fn ext4_inode(mode: u16, links: u16, size: usize, tree: &[u8]) -> Vec<u8> {
    const CHANGED: u32 = 1_660_000_000;
    const WRITTEN: u32 = 1_650_000_000;
    const CREATED: u32 = 1_600_000_000;
    const GENERATION: u32 = 0x5EED_0001;
    const EXTRA_BYTES: u16 = 32;
    structure(
        EXT4_INODE_BYTES,
        &[
            (0, &mode.to_le_bytes()),
            (4, &(size as u32).to_le_bytes()),
            (12, &CHANGED.to_le_bytes()),
            (16, &WRITTEN.to_le_bytes()),
            (26, &links.to_le_bytes()),
            (40, tree),
            (100, &GENERATION.to_le_bytes()),
            (128, &EXTRA_BYTES.to_le_bytes()),
            (144, &CREATED.to_le_bytes()),
        ],
    )
}

fn ext4_extent_node(extents: &[(usize, usize)]) -> Vec<u8> {
    let mut node = ext4_node_header(extents.len(), 0);
    let mut file_block = 0;
    for &(block, count) in extents {
        node.extend(structure(
            12,
            &[
                (0, &(file_block as u32).to_le_bytes()),
                (4, &(count as u16).to_le_bytes()),
                (8, &(block as u32).to_le_bytes()),
            ],
        ));
        file_block += count;
    }
    node
}

fn ext4_index_node(leaf_block: usize) -> Vec<u8> {
    let mut node = ext4_node_header(1, 1);
    node.extend(structure(12, &[(4, &(leaf_block as u32).to_le_bytes())]));
    node
}

fn ext4_node_header(entries: usize, depth: u16) -> Vec<u8> {
    const MAGIC: u16 = 0xF30A;
    let capacity = entries.max(EXT4_EXTENTS_IN_INODE);
    let fields = [MAGIC, entries as u16, capacity as u16, depth, 0, 0];
    fields.map(u16::to_le_bytes).concat()
}

#[must_use]
pub fn ext4_directory(entries: &[(usize, &str)], is_folder: impl Fn(usize) -> bool) -> Vec<u8> {
    const TAIL_BYTES: usize = 12;
    const TAIL_FILE_TYPE: u8 = 0xDE;
    let mut block = Vec::with_capacity(EXT4_BLOCK);
    for (index, (inode, name)) in entries.iter().enumerate() {
        let is_last = index + 1 == entries.len();
        let len = if is_last {
            EXT4_BLOCK - TAIL_BYTES - block.len()
        } else {
            (8 + name.len()).next_multiple_of(4)
        };
        let is_folder = matches!(*name, "." | "..") || is_folder(*inode);
        block.extend(structure(
            len,
            &[
                (0, &(*inode as u32).to_le_bytes()),
                (4, &(len as u16).to_le_bytes()),
                (6, &[name.len() as u8, 1 + u8::from(is_folder)]),
                (8, name.as_bytes()),
            ],
        ));
    }
    let tail = [(4, &[TAIL_BYTES as u8][..]), (7, &[TAIL_FILE_TYPE])];
    block.extend(structure(TAIL_BYTES, &tail));
    block
}

fn jbd2_journal(features: u32, transactions: &[Vec<JournaledBlock>]) -> Vec<u8> {
    const MAGIC: u32 = 0xC03B_3998;
    const DESCRIPTOR: u32 = 1;
    const COMMIT: u32 = 2;
    const SUPERBLOCK_V2: u32 = 4;
    const FIRST_LOG_BLOCK: u32 = 1;

    let control_block = |kind: u32, transaction: u32| {
        let fields = [MAGIC, kind, transaction].map(u32::to_be_bytes).concat();
        structure(EXT4_BLOCK, &[(0, &fields)])
    };
    let mut journal = control_block(SUPERBLOCK_V2, 0);
    let next_transaction = transactions.len() as u32 + 1;
    put_fields(
        &mut journal,
        &[
            (12, &(EXT4_BLOCK as u32).to_be_bytes()),
            (16, &(EXT4_JOURNAL_BLOCKS as u32).to_be_bytes()),
            (20, &FIRST_LOG_BLOCK.to_be_bytes()),
            (24, &next_transaction.to_be_bytes()),
            (40, &features.to_be_bytes()),
        ],
    );
    for (transaction, blocks) in (1..).zip(transactions) {
        let mut descriptor = control_block(DESCRIPTOR, transaction);
        put_jbd2_tags(&mut descriptor[12..], features, blocks);
        journal.extend(descriptor);
        journal.extend(blocks.iter().flat_map(|(_, copy)| copy));
        journal.extend(control_block(COMMIT, transaction));
    }
    journal
}

fn put_jbd2_tags(tags: &mut [u8], features: u32, blocks: &[JournaledBlock]) {
    const SAME_UUID: u32 = 2;
    const LAST_TAG: u32 = 8;
    const UUID_BYTES: usize = 16;
    const HALF_CHECKSUM: u32 = 0xFEED_0000;

    let has = |feature: u32| features & feature != 0;
    let (has_v2, has_v3) = (has(JBD2_CHECKSUM_V2), has(JBD2_CHECKSUM_V3));
    let tag_bytes = match (has_v3, has_v2, has(JBD2_64_BIT)) {
        (true, ..) => 16,
        (_, true, true) => 14,
        (_, true, false) => 10,
        (_, false, true) => 12,
        (_, false, false) => 8,
    };
    let checksum = if has_v2 && !has_v3 { HALF_CHECKSUM } else { 0 };
    let mut at = 0;
    for (index, (block, _)) in blocks.iter().enumerate() {
        let (is_first, is_last) = (index == 0, index + 1 == blocks.len());
        let same_uuid = if is_first { 0 } else { SAME_UUID };
        let last_tag = if is_last { LAST_TAG } else { 0 };
        put(tags, at, &(*block as u32).to_be_bytes());
        put(
            tags,
            at + 4,
            &(checksum | same_uuid | last_tag).to_be_bytes(),
        );
        at += tag_bytes + if is_first { UUID_BYTES } else { 0 };
    }
}

pub const FAT_CLUSTER: usize = 4096;
pub const FAT32_TABLE_AT: usize = 32 * SECTOR;
pub const EXFAT_TABLE_AT: usize = 24 * SECTOR;

const FAT16_TABLE_AT: usize = SECTOR;
const FAT_ENTRY: usize = 32;
const FAT16_ROOT_ENTRIES: usize = 512;
const FAT_ARCHIVE: u8 = 0x20;
const FAT_DIRECTORY: u8 = 0x10;
const FAT_LONG_NAME: u8 = 0x0F;
const FAT_CREATED: [u8; 4] = 0x5621_6000_u32.to_le_bytes();
const FAT_WRITTEN: [u8; 4] = 0x5622_6100_u32.to_le_bytes();

type FatEntry = [u8; FAT_ENTRY];

#[derive(Clone, Debug)]
pub struct FatVolume {
    kind: FsKind,
    image: Vec<u8>,
    cluster_bytes: usize,
    data_at: usize,
    table: Vec<u32>,
    used_clusters: Vec<bool>,
    folders: Vec<FatFolder>,
}

#[derive(Clone, Debug, Default)]
struct FatFolder {
    clusters: Vec<u32>,
    entry_count: usize,
    listed_at: Vec<usize>,
}

#[derive(Clone, Debug)]
pub struct FatFile {
    pub plan: FilePlan,
    pub entries: Vec<usize>,
    clusters: Vec<u32>,
}

impl FatVolume {
    pub const ROOT: usize = 0;

    #[must_use]
    pub fn fat16(len: usize, cluster_bytes: usize) -> Self {
        let kind_of = |clusters| match clusters {
            ..4085 => FsKind::Fat12,
            _ => FsKind::Fat16,
        };
        let volume = Self::empty(kind_of(len / cluster_bytes), len, cluster_bytes);
        let clusters = volume.table.len() - 2;
        assert_eq!(volume.kind, kind_of(clusters), "near the limit");
        volume
    }

    #[must_use]
    pub fn fat32(len: usize, cluster_bytes: usize) -> Self {
        Self::empty(FsKind::Fat32, len, cluster_bytes)
    }

    #[must_use]
    pub fn exfat(len: usize, cluster_bytes: usize) -> Self {
        Self::empty(FsKind::ExFat, len, cluster_bytes)
    }

    fn empty(kind: FsKind, len: usize, cluster_bytes: usize) -> Self {
        let table_bits = (len / cluster_bytes + 2) * link_bits(kind);
        let table_bytes = table_bits.div_ceil(8).next_multiple_of(SECTOR);
        let (tables_at, copies) = table_area(kind);
        let data_at = tables_at + copies * table_bytes + root_area_bytes(kind);
        let clusters = (len - data_at) / cluster_bytes;
        let mut volume = Self {
            kind,
            image: vec![0; len],
            cluster_bytes,
            data_at,
            table: vec![0; clusters + 2],
            used_clusters: vec![false; clusters + 2],
            folders: Vec::new(),
        };
        let end = volume.end_of_chain();
        volume.table[..2].copy_from_slice(&[end - 7, end]);
        volume.used_clusters[..2].fill(true);

        let bitmap_bytes = if volume.is_exfat() {
            clusters.div_ceil(8)
        } else {
            0
        };
        let bitmap = volume.allocate_linked(bitmap_bytes.div_ceil(cluster_bytes));
        let root = volume.allocate_linked(usize::from(root_area_bytes(kind) == 0));
        volume.folders.push(FatFolder {
            clusters: root,
            ..FatFolder::default()
        });
        if let Some(first) = bitmap.first() {
            let entry = fat_structure(&[
                (0, &[0x81]),
                (20, &first.to_le_bytes()),
                (24, &(bitmap_bytes as u64).to_le_bytes()),
            ]);
            volume.append_entries(Self::ROOT, &[entry]);
        }
        volume
    }

    const fn end_of_chain(&self) -> u32 {
        match self.kind {
            FsKind::Fat12 => 0xFFF,
            FsKind::Fat16 => 0xFFFF,
            FsKind::ExFat => 0xFFFF_FFFF,
            _ => 0x0FFF_FFFF,
        }
    }

    const fn is_exfat(&self) -> bool {
        matches!(self.kind, FsKind::ExFat)
    }

    fn cluster_offset(&self, cluster: u32) -> usize {
        self.data_at + (cluster as usize - 2) * self.cluster_bytes
    }

    fn allocate(&mut self, count: usize) -> Vec<u32> {
        let taken: Vec<usize> = (0..self.used_clusters.len())
            .filter(|&cluster| !self.used_clusters[cluster])
            .take(count)
            .collect();
        assert_eq!(taken.len(), count, "the fixture volume is full");
        for &cluster in &taken {
            self.used_clusters[cluster] = true;
        }
        taken.into_iter().map(|cluster| cluster as u32).collect()
    }

    fn allocate_linked(&mut self, count: usize) -> Vec<u32> {
        let clusters = self.allocate(count);
        self.link(&clusters);
        clusters
    }

    fn allocate_for_file(&mut self, count: usize) -> Vec<u32> {
        let clusters = self.allocate(count);
        if !(self.is_exfat() && is_contiguous(&clusters)) {
            self.link(&clusters);
        }
        clusters
    }

    fn link(&mut self, clusters: &[u32]) {
        for (index, &cluster) in clusters.iter().enumerate() {
            let next = clusters
                .get(index + 1)
                .copied()
                .unwrap_or(self.end_of_chain());
            self.table[cluster as usize] = next;
        }
    }

    fn append_entries(&mut self, folder: usize, entries: &[FatEntry]) -> Vec<usize> {
        let mut written_at = Vec::new();
        for entry in entries {
            let at = self.next_entry_offset(folder);
            put(&mut self.image, at, entry);
            self.folders[folder].entry_count += 1;
            written_at.push(at);
        }
        written_at
    }

    fn next_entry_offset(&mut self, folder: usize) -> usize {
        let entries_per_cluster = self.cluster_bytes / FAT_ENTRY;
        let count = self.folders[folder].entry_count;
        let clusters = self.folders[folder].clusters.len();
        if clusters == 0 {
            assert!(count < FAT16_ROOT_ENTRIES, "the root is full");
            return self.offset_of(folder) + count * FAT_ENTRY;
        }
        if folder == Self::ROOT && count == clusters * entries_per_cluster {
            let next = self.allocate(1);
            let start = self.cluster_offset(next[0]);
            self.image[start..start + self.cluster_bytes].fill(0);
            self.folders[folder].clusters.extend(next);
            self.link(&self.folders[folder].clusters.clone());
        }
        let cluster = self.folders[folder].clusters[count / entries_per_cluster];
        self.cluster_offset(cluster) + count % entries_per_cluster * FAT_ENTRY
    }

    fn list(&mut self, folder: usize, name: &str, size: usize, clusters: &[u32]) -> Vec<usize> {
        let first = clusters.first().copied().unwrap_or(0);
        let entries = match (self.is_exfat(), size) {
            (true, 0) => {
                let size = clusters.len() * self.cluster_bytes;
                exfat_entries(name, FAT_DIRECTORY, first, size, is_contiguous(clusters))
            }
            (true, _) => exfat_entries(name, FAT_ARCHIVE, first, size, is_contiguous(clusters)),
            (false, 0) => fat_entries(name, FAT_DIRECTORY, first, 0),
            (false, _) => fat_entries(name, FAT_ARCHIVE, first, size),
        };
        self.append_entries(folder, &entries)
    }

    pub fn folder(&mut self, parent: usize, name: &str, clusters: usize) -> usize {
        let clusters = self.allocate_for_file(clusters);
        let first = clusters[0];
        let listed_at = self.list(parent, name, 0, &clusters);
        self.folders.push(FatFolder {
            clusters,
            entry_count: 0,
            listed_at,
        });
        let folder = self.folders.len() - 1;
        if !self.is_exfat() {
            let above = if parent == Self::ROOT {
                0
            } else {
                self.folders[parent].clusters[0]
            };
            let link = |name: &[u8; 11], first| {
                let mut entry = fat_entry(name, FAT_DIRECTORY, first, 0);
                entry[13] = 0;
                entry
            };
            let links = [link(b".          ", first), link(b"..         ", above)];
            self.append_entries(folder, &links);
        }
        folder
    }

    pub fn write(&mut self, folder: usize, name: &str, content: &[u8]) -> FatFile {
        assert!(!content.is_empty(), "an empty file has no clusters");
        let clusters = self.allocate_for_file(content.len().div_ceil(self.cluster_bytes));
        let mut parts: Vec<(usize, usize)> = Vec::new();
        for (&cluster, piece) in clusters.iter().zip(content.chunks(self.cluster_bytes)) {
            let at = self.cluster_offset(cluster);
            put(&mut self.image, at, piece);
            match parts.last_mut() {
                Some((start, len)) if *start + *len == at => *len += piece.len(),
                _ => parts.push((at, piece.len())),
            }
        }
        FatFile {
            plan: FilePlan {
                name: name.to_owned(),
                content: content.to_vec(),
                parts,
            },
            entries: self.list(folder, name, content.len(), &clusters),
            clusters,
        }
    }

    pub fn rename(&mut self, file: &FatFile, folder: usize, name: &str) -> FatFile {
        self.mark_entries_deleted(file);
        let mut renamed = file.clone();
        renamed.entries = self.list(folder, name, file.plan.content.len(), &file.clusters);
        name.clone_into(&mut renamed.plan.name);
        renamed
    }

    pub fn delete(&mut self, file: &FatFile) {
        self.mark_entries_deleted(file);
        self.free(&file.clusters);
    }

    pub fn delete_folder(&mut self, folder: usize) {
        let folder = self.folders[folder].clone();
        self.mark_deleted(&folder.listed_at);
        self.free(&folder.clusters);
    }

    pub fn mark_entries_deleted(&mut self, file: &FatFile) {
        self.mark_deleted(&file.entries);
    }

    fn mark_deleted(&mut self, entries: &[usize]) {
        for &at in entries {
            self.image[at] = if self.is_exfat() {
                self.image[at] & 0x7F
            } else {
                0xE5
            };
        }
    }

    fn free(&mut self, clusters: &[u32]) {
        for &cluster in clusters {
            self.used_clusters[cluster as usize] = false;
            if !self.is_exfat() {
                self.table[cluster as usize] = 0;
            }
        }
    }

    #[must_use]
    pub fn reformatted(self, cluster_bytes: usize) -> Self {
        let mut volume = Self::empty(self.kind, self.image.len(), cluster_bytes);
        let root_end = volume.offset_of(Self::ROOT) + cluster_bytes;
        let rewritten_end = volume.data_at.max(root_end);
        volume.image[rewritten_end..].copy_from_slice(&self.into_bytes()[rewritten_end..]);
        volume
    }

    pub fn overwrite(&mut self, file: &FatFile, index: usize) {
        let cluster = file.clusters[index];
        self.used_clusters[cluster as usize] = true;
        self.link(&[cluster]);
        let at = self.cluster_offset(cluster);
        self.image[at..at + self.cluster_bytes].fill(0xAA);
    }

    #[must_use]
    pub fn offset_of(&self, folder: usize) -> usize {
        match self.folders[folder].clusters.first() {
            Some(&cluster) => self.cluster_offset(cluster),
            None => self.data_at - root_area_bytes(self.kind),
        }
    }

    #[must_use]
    pub fn tables(&self) -> Vec<Range<usize>> {
        let (first, copies) = table_area(self.kind);
        let len = (self.data_at - root_area_bytes(self.kind) - first) / copies;
        (0..copies)
            .map(|copy| first + copy * len)
            .map(|start| start..start + len)
            .collect()
    }

    fn encoded_table(&self) -> Vec<u8> {
        let bits = link_bits(self.kind);
        let mut bytes = vec![0; (self.table.len() * bits).div_ceil(8)];
        for (index, next) in self.table.iter().enumerate() {
            let at = index * bits;
            let link = (u64::from(*next) << (at % 8)).to_le_bytes();
            for (byte, part) in bytes[at / 8..].iter_mut().zip(link) {
                *byte |= part;
            }
        }
        bytes
    }

    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        let table = self.encoded_table();
        for copy in self.tables() {
            put(&mut self.image, copy.start, &table);
        }
        let boot = if self.is_exfat() {
            self.exfat_boot_sector()
        } else {
            self.fat_boot_sector()
        };
        put(&mut self.image, 0, &boot);
        match self.kind {
            FsKind::Fat32 => put(&mut self.image, 6 * SECTOR, &boot),
            FsKind::ExFat => {
                put(&mut self.image, 12 * SECTOR, &boot);
                let used = (0..)
                    .zip(&self.used_clusters[2..])
                    .filter_map(|(bit, is_used)| is_used.then_some(bit));
                let bitmap = bitmap(self.used_clusters.len().div_ceil(8), used);
                put(&mut self.image, self.data_at, &bitmap);
            }
            _ => {}
        }
        self.image
    }

    fn exfat_boot_sector(&self) -> Vec<u8> {
        const COPIES: u8 = 1;
        let word = |value: usize| (value as u32).to_le_bytes();
        let shifts = [SECTOR, self.cluster_bytes / SECTOR].map(|value| value.ilog2() as u8);
        structure(
            SECTOR,
            &[
                (0, b"\xEB\x76\x90EXFAT   "),
                (72, &((self.image.len() / SECTOR) as u64).to_le_bytes()),
                (80, &word(EXFAT_TABLE_AT / SECTOR)),
                (84, &word(self.tables()[0].len() / SECTOR)),
                (88, &word(self.data_at / SECTOR)),
                (92, &word(self.table.len() - 2)),
                (96, &self.folders[Self::ROOT].clusters[0].to_le_bytes()),
                (108, &shifts),
                (110, &[COPIES]),
                (510, &BOOT_SIGNATURE),
            ],
        )
    }

    fn fat_boot_sector(&self) -> Vec<u8> {
        const FIXED_DISK: u8 = 0xF8;
        const COPIES: u8 = 2;
        let word = |value: usize| (value as u32).to_le_bytes();
        let half = |value: usize| (value as u16).to_le_bytes();
        let sectors = self.image.len() / SECTOR;
        let table_sectors = self.tables()[0].len() / SECTOR;
        let mut boot = structure(
            SECTOR,
            &[
                (0, b"\xEB\x58\x90mkfs.fat"),
                (11, &half(SECTOR)),
                (13, &[(self.cluster_bytes / SECTOR) as u8]),
                (14, &half(table_area(self.kind).0 / SECTOR)),
                (16, &[COPIES]),
                (21, &[FIXED_DISK]),
                (510, &BOOT_SIGNATURE),
            ],
        );
        if let Some(root) = self.folders[Self::ROOT].clusters.first() {
            put_fields(
                &mut boot,
                &[
                    (32, &word(sectors)),
                    (36, &word(table_sectors)),
                    (44, &root.to_le_bytes()),
                    (48, &[1, 0, 6, 0]),
                ],
            );
            return boot;
        }
        put(&mut boot, 17, &half(FAT16_ROOT_ENTRIES));
        put(&mut boot, 22, &half(table_sectors));
        match u16::try_from(sectors) {
            Ok(sectors) => put(&mut boot, 19, &sectors.to_le_bytes()),
            Err(_) => put(&mut boot, 32, &word(sectors)),
        }
        boot
    }
}

const fn link_bits(kind: FsKind) -> usize {
    match kind {
        FsKind::Fat12 => 12,
        FsKind::Fat16 => 16,
        _ => 32,
    }
}

const fn table_area(kind: FsKind) -> (usize, usize) {
    match kind {
        FsKind::ExFat => (EXFAT_TABLE_AT, 1),
        FsKind::Fat32 => (FAT32_TABLE_AT, 2),
        _ => (FAT16_TABLE_AT, 2),
    }
}

const fn root_area_bytes(kind: FsKind) -> usize {
    match kind {
        FsKind::Fat12 | FsKind::Fat16 => FAT16_ROOT_ENTRIES * FAT_ENTRY,
        _ => 0,
    }
}

fn is_contiguous(clusters: &[u32]) -> bool {
    clusters.windows(2).all(|pair| pair[1] == pair[0] + 1)
}

fn fat_structure(fields: &[(usize, &[u8])]) -> FatEntry {
    let mut entry = [0; FAT_ENTRY];
    put_fields(&mut entry, fields);
    entry
}

fn fat_entry(name: &[u8; 11], attributes: u8, first: u32, size: usize) -> FatEntry {
    let first = first.to_le_bytes();
    fat_structure(&[
        (0, name),
        (11, &[attributes]),
        (14, &FAT_CREATED),
        (20, &first[2..]),
        (22, &FAT_WRITTEN),
        (26, &first[..2]),
        (28, &(size as u32).to_le_bytes()),
    ])
}

fn fat_entries(name: &str, attributes: u8, first: u32, size: usize) -> Vec<FatEntry> {
    let (short, is_whole_name) = fat_short_name(name);
    let mut entries = if is_whole_name {
        Vec::new()
    } else {
        fat_long_name_entries(name, short)
    };
    entries.push(fat_entry(&short, attributes, first, size));
    entries
}

fn fat_short_name(name: &str) -> ([u8; 11], bool) {
    let simplify = |part: &str| -> Vec<u8> {
        let upper = part.trim_start_matches(['.', ' ']).to_uppercase();
        let to_plain = |c: char| {
            if c.is_ascii_alphanumeric() {
                c as u8
            } else {
                b'_'
            }
        };
        upper.chars().map(to_plain).collect()
    };
    let (base, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    let (mut stem, mut ending) = (simplify(base), simplify(extension));
    let is_whole_name = name.is_ascii()
        && name.to_uppercase() == name
        && base.len() == stem.len()
        && stem.len() <= 8
        && ending.len() <= 3;
    if !is_whole_name {
        stem.truncate(6);
        stem.extend(b"~1");
    }
    ending.truncate(3);
    let mut short = [b' '; 11];
    put(&mut short, 0, &stem);
    put(&mut short, 8, &ending);
    (short, is_whole_name)
}

fn fat_long_name_entries(name: &str, short: [u8; 11]) -> Vec<FatEntry> {
    const UNITS_PER_ENTRY: usize = 13;
    const LAST_ENTRY: u8 = 0x40;
    let add = |sum: u8, byte: u8| sum.rotate_right(1).wrapping_add(byte);
    let checksum = short.into_iter().fold(0, add);
    let mut units: Vec<u16> = name.encode_utf16().collect();
    if !units.len().is_multiple_of(UNITS_PER_ENTRY) {
        units.push(0);
        units.resize(units.len().next_multiple_of(UNITS_PER_ENTRY), 0xFFFF);
    }
    let count = units.len() / UNITS_PER_ENTRY;
    let encode = |(index, part): (usize, &[u16])| {
        let last = if index + 1 == count { LAST_ENTRY } else { 0 };
        let mut entry = fat_structure(&[
            (0, &[(index + 1) as u8 | last]),
            (11, &[FAT_LONG_NAME]),
            (13, &[checksum]),
        ]);
        let unit_offsets = (1..11).chain(14..26).chain(28..32).step_by(2);
        for (at, unit) in unit_offsets.zip(part) {
            put(&mut entry, at, &unit.to_le_bytes());
        }
        entry
    };
    units
        .chunks(UNITS_PER_ENTRY)
        .enumerate()
        .rev()
        .map(encode)
        .collect()
}

fn exfat_entries(
    name: &str,
    attributes: u8,
    first: u32,
    size: usize,
    is_contiguous: bool,
) -> Vec<FatEntry> {
    const NAME_BYTES_PER_ENTRY: usize = 30;
    const UTC: u8 = 0x80;
    const ALLOCATION_POSSIBLE: u8 = 1;
    const NO_CHAIN: u8 = 2;
    let name = utf16(name);
    let names = name.chunks(NAME_BYTES_PER_ENTRY);
    let head = fat_structure(&[
        (0, &[0x85, 1 + names.len() as u8]),
        (4, &[attributes]),
        (8, &FAT_CREATED),
        (12, &FAT_WRITTEN),
        (16, &FAT_WRITTEN),
        (22, &[UTC; 3]),
    ]);
    let flags = ALLOCATION_POSSIBLE | if is_contiguous { NO_CHAIN } else { 0 };
    let size = (size as u64).to_le_bytes();
    let stream = fat_structure(&[
        (0, &[0xC0, flags]),
        (3, &[(name.len() / 2) as u8]),
        (8, &size),
        (20, &first.to_le_bytes()),
        (24, &size),
    ]);
    let names = names.map(|part| fat_structure(&[(0, &[0xC1]), (2, part)]));
    let mut set: Vec<FatEntry> = [head, stream].into_iter().chain(names).collect();
    let checksum = exfat_checksum(&set);
    put(&mut set[0], 2, &checksum.to_le_bytes());
    set
}

#[must_use]
pub fn exfat_checksum(set: &[[u8; 32]]) -> u16 {
    set.as_flattened()
        .iter()
        .enumerate()
        .filter(|(at, _)| !(2..4).contains(at))
        .fold(0_u16, |sum, (_, byte)| {
            sum.rotate_right(1).wrapping_add(u16::from(*byte))
        })
}

pub const APFS_BLOCK: usize = 4096;
pub const APFS_DATA_AT: usize = 128 * APFS_BLOCK;
pub const APFS_VOLUME: u64 = 1026;

pub const APFS_CREATED: u64 = 1_700_000_000_123_456_789;
pub const APFS_WRITTEN: u64 = 1_700_000_500_000_000_000;

const APFS_CHECKPOINT_RING_BLOCKS: usize = 8;
const APFS_FANOUT: usize = 3;
const APFS_HEADER: usize = 32;
const APFS_NODES_PER_LEVEL: u64 = 0x100;

const APFS_PHYSICAL: u32 = 0x4000_0000;
const APFS_CONTAINER_SUPERBLOCK: u32 = 0x8000_0001;
const APFS_ROOT_NODE: u32 = 2;
const APFS_NODE: u32 = 3;
const APFS_OBJECT_MAP: u32 = 0xB;
const APFS_CHECKPOINT_MAP: u32 = APFS_PHYSICAL | 0xC;
const APFS_VOLUME_SUPERBLOCK: u32 = 0xD;
const APFS_FILE_TREE: u32 = 0xE;

const APFS_ROOT_FOLDER: u64 = 2;
const APFS_INODE: u64 = 3;
const APFS_STREAM: u64 = 6;
const APFS_EXTENT: u64 = 8;
const APFS_DIRECTORY_ENTRY: u64 = 9;

type ApfsRecord = (Vec<u8>, Vec<u8>);

#[derive(Clone, Debug)]
pub struct ApfsFile {
    pub number: u64,
    pub parent: u64,
    pub created: u64,
    pub name: String,
    pub size: u64,
    pub allocated: u64,
    pub links: u32,
    pub stream: u64,
    pub extents: Vec<ApfsExtent>,
    pub is_folder: bool,
    pub is_continuation: bool,
}

impl ApfsFile {
    #[must_use]
    pub fn split(&self, index: usize) -> (Self, Self) {
        let (mut first, mut rest) = (self.clone(), self.clone());
        rest.extents = first.extents.split_off(index);
        rest.is_continuation = true;
        (first, rest)
    }

    fn records(&self) -> Vec<ApfsRecord> {
        let mut records = Vec::new();
        if self.is_folder {
            let inode = apfs_folder_inode(&self.name, self.parent, self.created, self.links);
            records.push((apfs_key(APFS_INODE, self.number), inode));
        } else if !self.is_continuation {
            let reference_count = 1_u32.to_le_bytes().to_vec();
            records.push((apfs_key(APFS_INODE, self.number), self.inode()));
            records.push((apfs_key(APFS_STREAM, self.stream), reference_count));
        }
        let extents = self.extents.iter().map(|extent| extent.record(self.stream));
        records.extend(extents);
        records
    }

    fn inode(&self) -> Vec<u8> {
        const REGULAR_FILE: u16 = 0o100_644;
        const STREAM_FIELD: [u8; 2] = [8, 0x20];
        let stream = [
            (0, &self.size.to_le_bytes()[..]),
            (8, &self.allocated.to_le_bytes()),
        ];
        apfs_inode(
            &[
                (0, &self.parent.to_le_bytes()),
                (8, &self.stream.to_le_bytes()),
                (16, &self.created.to_le_bytes()),
                (24, &APFS_WRITTEN.to_le_bytes()),
                (56, &self.links.to_le_bytes()),
                (80, &REGULAR_FILE.to_le_bytes()),
            ],
            &[
                (APFS_NAME_FIELD, apfs_name(&self.name)),
                (STREAM_FIELD, structure(40, &stream)),
            ],
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ApfsExtent {
    pub at: u64,
    pub len: u64,
    pub block: u64,
    pub flags: u8,
    pub key: u64,
}

impl ApfsExtent {
    fn record(&self, stream: u64) -> ApfsRecord {
        let mut key = apfs_key(APFS_EXTENT, stream);
        key.extend(self.at.to_le_bytes());
        let len_and_flags = self.len | u64::from(self.flags) << 56;
        let value = [len_and_flags, self.block, self.key]
            .map(u64::to_le_bytes)
            .concat();
        (key, value)
    }
}

fn apfs_key(kind: u64, number: u64) -> Vec<u8> {
    (kind << 60 | number).to_le_bytes().to_vec()
}

const APFS_NAME_FIELD: [u8; 2] = [4, 2];

fn apfs_name(name: &str) -> Vec<u8> {
    [name.as_bytes(), &[0]].concat()
}

fn apfs_inode(fields: &[(usize, &[u8])], extended_fields: &[([u8; 2], Vec<u8>)]) -> Vec<u8> {
    const EXTENDED_FIELDS_AT: usize = 92;
    let mut inode = structure(EXTENDED_FIELDS_AT + 4, fields);
    inode[EXTENDED_FIELDS_AT] = extended_fields.len() as u8;
    for (kind, value) in extended_fields {
        inode.extend(kind);
        inode.extend((value.len() as u16).to_le_bytes());
    }
    for (_, value) in extended_fields {
        inode.extend(structure(value.len().next_multiple_of(8), &[(0, value)]));
    }
    inode
}

fn apfs_folder_inode(name: &str, parent: u64, created: u64, links: u32) -> Vec<u8> {
    const FOLDER: u16 = 0o040_755;
    apfs_inode(
        &[
            (0, &parent.to_le_bytes()),
            (16, &created.to_le_bytes()),
            (56, &links.to_le_bytes()),
            (80, &FOLDER.to_le_bytes()),
        ],
        &[(APFS_NAME_FIELD, apfs_name(name))],
    )
}

fn apfs_root_folder(files: &[&ApfsFile]) -> Vec<ApfsRecord> {
    const NAME_HASH: u32 = 0x5A5A_5400;
    const REGULAR_FILE: u16 = 8;
    let folder = apfs_folder_inode("root", APFS_ROOT_FOLDER, 0, files.len() as u32);
    let mut records = vec![(apfs_key(APFS_INODE, APFS_ROOT_FOLDER), folder)];
    for file in files {
        if file.links == 0 || file.is_continuation {
            continue;
        }
        let name = apfs_name(&file.name);
        let mut key = apfs_key(APFS_DIRECTORY_ENTRY, APFS_ROOT_FOLDER);
        key.extend((name.len() as u32 | NAME_HASH).to_le_bytes());
        key.extend(name);
        let entry = structure(
            18,
            &[
                (0, &file.number.to_le_bytes()),
                (8, &APFS_WRITTEN.to_le_bytes()),
                (16, &REGULAR_FILE.to_le_bytes()),
            ],
        );
        records.push((key, entry));
    }
    records
}

const fn apfs_root(volume: u64) -> u64 {
    (volume - APFS_VOLUME + 1) * 0x1000
}

#[derive(Clone, Debug)]
struct ApfsNode {
    content: Vec<u8>,
    transaction: u64,
    block: u64,
    is_in_snapshot: bool,
}

impl ApfsNode {
    fn entry(&self, number: u64) -> ApfsRecord {
        apfs_entry(number, self.transaction, self.block)
    }
}

#[derive(Clone, Debug, Default)]
struct ApfsVolume {
    nodes: BTreeMap<u64, ApfsNode>,
    snapshot_entries: Vec<ApfsRecord>,
    map: ApfsObjectMap,
    superblock: Option<ApfsRecord>,
}

impl ApfsVolume {
    fn retire(&mut self, number: u64, node: &ApfsNode) {
        if node.is_in_snapshot {
            self.snapshot_entries.push(node.entry(number));
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ApfsObjectMap {
    nodes: Vec<(Vec<u8>, u64)>,
    block: u64,
}

#[derive(Clone, Debug)]
pub struct ApfsContainer {
    bytes: Vec<u8>,
    identity: u8,
    transaction: u64,
    next_inode: u64,
    volumes: BTreeMap<u64, ApfsVolume>,
    map: ApfsObjectMap,
    checkpoints: usize,
    objects: Vec<usize>,
    free: usize,
}

impl ApfsContainer {
    #[must_use]
    pub fn new(len: usize) -> Self {
        assert!(len > APFS_DATA_AT, "{len} bytes have no room for a file");
        Self {
            bytes: vec![0; len],
            identity: 1,
            transaction: 1,
            next_inode: 16,
            volumes: BTreeMap::from([(APFS_VOLUME, ApfsVolume::default())]),
            map: ApfsObjectMap::default(),
            checkpoints: 0,
            objects: Vec::new(),
            free: 1 + APFS_CHECKPOINT_RING_BLOCKS,
        }
    }

    #[must_use]
    pub fn reformatted(self) -> Self {
        Self {
            identity: self.identity + 1,
            free: self.free,
            bytes: self.bytes,
            ..Self::new(APFS_DATA_AT + 1)
        }
    }

    pub fn folder(&mut self, name: &str) -> ApfsFile {
        ApfsFile {
            is_folder: true,
            ..self.add(&FilePlan::fragmented(name, &[]))
        }
    }

    pub fn add(&mut self, plan: &FilePlan) -> ApfsFile {
        let mut extents: Vec<ApfsExtent> = Vec::new();
        let mut at = 0;
        for (offset, piece) in plan.pieces() {
            assert!(offset >= APFS_DATA_AT, "{offset} is where the trees are");
            put(&mut self.bytes, offset, piece);
            extents.push(ApfsExtent {
                at,
                len: piece.len().next_multiple_of(APFS_BLOCK) as u64,
                block: (offset / APFS_BLOCK) as u64,
                flags: 0,
                key: 0,
            });
            at += piece.len() as u64;
        }
        let number = self.next_inode;
        self.next_inode += 1;
        ApfsFile {
            number,
            parent: APFS_ROOT_FOLDER,
            created: APFS_CREATED,
            name: plan.name.clone(),
            size: at,
            allocated: extents.iter().map(|extent| extent.len).sum(),
            links: 1,
            stream: number,
            extents,
            is_folder: false,
            is_continuation: false,
        }
    }

    pub fn write(&mut self, number: u64, leaves: &[&[&ApfsFile]]) {
        let records = |files: &&[&ApfsFile]| files.iter().flat_map(|file| file.records()).collect();
        let mut leaf_records: Vec<Vec<ApfsRecord>> = leaves.iter().map(records).collect();
        leaf_records[0].splice(0..0, apfs_root_folder(leaves[0]));

        let mut volume = self.volumes.remove(&number).unwrap_or_default();
        let mut previous = std::mem::take(&mut volume.nodes);
        build_apfs_tree(leaf_records, false, |place, content| {
            let node_number = apfs_root(number) + place;
            let node = match previous.remove(&node_number) {
                Some(node) if node.content == content => node,
                replaced => {
                    if let Some(replaced) = replaced {
                        volume.retire(node_number, &replaced);
                    }
                    let kinds = [apfs_node_kind(place), APFS_FILE_TREE];
                    ApfsNode {
                        block: self.write_object(Some(node_number), kinds, &content),
                        transaction: self.transaction,
                        content,
                        is_in_snapshot: false,
                    }
                }
            };
            volume.nodes.insert(node_number, node);
            node_number
        });
        for (node_number, node) in &previous {
            volume.retire(*node_number, node);
        }
        self.volumes.insert(number, volume);
    }

    pub fn snapshot(&mut self, volume: u64) {
        let volume = self.volumes.get_mut(&volume).expect("a volume");
        for node in volume.nodes.values_mut() {
            node.is_in_snapshot = true;
        }
    }

    pub fn remove(&mut self, volume: u64) {
        self.volumes.remove(&volume).expect("a volume");
    }

    pub fn commit(&mut self) {
        let mut superblocks = Vec::new();
        for (number, mut volume) in std::mem::take(&mut self.volumes) {
            superblocks.extend(self.write_volume(number, &mut volume));
            self.volumes.insert(number, volume);
        }
        let mut map = std::mem::take(&mut self.map);
        self.write_object_map(&mut map, superblocks);
        self.map = map;
        self.write_checkpoint();
        self.transaction += 1;
    }

    fn write_volume(&mut self, number: u64, volume: &mut ApfsVolume) -> Option<ApfsRecord> {
        const IS_UNENCRYPTED: u64 = 1;
        let entries = volume
            .nodes
            .iter()
            .map(|(&number, node)| node.entry(number))
            .chain(volume.snapshot_entries.iter().cloned())
            .collect();
        let has_changed = self.write_object_map(&mut volume.map, entries);
        if has_changed || volume.superblock.is_none() {
            let superblock = structure(
                APFS_BLOCK - APFS_HEADER,
                &[
                    (0, b"APSB"),
                    (96, &volume.map.block.to_le_bytes()),
                    (104, &apfs_root(number).to_le_bytes()),
                    (232, &IS_UNENCRYPTED.to_le_bytes()),
                ],
            );
            let block = self.write_object(Some(number), [APFS_VOLUME_SUPERBLOCK, 0], &superblock);
            volume.superblock = Some(apfs_entry(number, self.transaction, block));
        }
        volume.superblock.clone()
    }

    fn write_object_map(&mut self, map: &mut ApfsObjectMap, mut entries: Vec<ApfsRecord>) -> bool {
        entries.sort_by_key(|(key, _)| (u64_at(key, 0), u64_at(key, 8)));
        let mut leaves: Vec<_> = entries.chunks(APFS_FANOUT).map(<[_]>::to_vec).collect();
        if leaves.is_empty() {
            leaves.push(Vec::new());
        }
        let previous = std::mem::take(&mut map.nodes);
        let root = build_apfs_tree(leaves, true, |place, content| {
            let same = previous.iter().find(|(before, _)| *before == content);
            let block = same.map_or_else(
                || {
                    let kinds = [APFS_PHYSICAL | apfs_node_kind(place), APFS_OBJECT_MAP];
                    self.write_object(None, kinds, &content)
                },
                |&(_, block)| block,
            );
            map.nodes.push((content, block));
            block
        });
        let has_changed = previous.last().is_none_or(|&(_, before)| before != root);
        if has_changed {
            let object = structure(24, &[(16, &root.to_le_bytes())]);
            map.block = self.write_object(None, [APFS_PHYSICAL | APFS_OBJECT_MAP, 0], &object);
        }
        has_changed
    }

    fn write_checkpoint(&mut self) {
        const RING_AT: u64 = 1;
        const CHECKPOINT_BLOCKS: u32 = 2;
        let first = self.checkpoints * 2 % APFS_CHECKPOINT_RING_BLOCKS;
        let blocks = (self.bytes.len() / APFS_BLOCK) as u64;
        let volumes: Vec<u8> = self
            .volumes
            .keys()
            .copied()
            .flat_map(u64::to_le_bytes)
            .collect();
        let superblock = structure(
            APFS_BLOCK - APFS_HEADER,
            &[
                (0, b"NXSB"),
                (4, &(APFS_BLOCK as u32).to_le_bytes()),
                (8, &blocks.to_le_bytes()),
                (40, &[self.identity; 16]),
                (72, &(APFS_CHECKPOINT_RING_BLOCKS as u32).to_le_bytes()),
                (80, &RING_AT.to_le_bytes()),
                (104, &(first as u32).to_le_bytes()),
                (108, &CHECKPOINT_BLOCKS.to_le_bytes()),
                (128, &self.map.block.to_le_bytes()),
                (152, &volumes),
            ],
        );
        self.write_object_at(1 + first, None, [APFS_CHECKPOINT_MAP, 0], &[]);
        self.write_object_at(
            2 + first,
            Some(1),
            [APFS_CONTAINER_SUPERBLOCK, 0],
            &superblock,
        );
        self.checkpoints += 1;
    }

    fn write_object(&mut self, number: Option<u64>, kinds: [u32; 2], content: &[u8]) -> u64 {
        let block = self.free;
        assert!(
            block * APFS_BLOCK < APFS_DATA_AT,
            "no room for more objects"
        );
        self.free += 1;
        self.write_object_at(block, number, kinds, content);
        block as u64
    }

    fn write_object_at(
        &mut self,
        block: usize,
        number: Option<u64>,
        kinds: [u32; 2],
        content: &[u8],
    ) {
        let object = structure(
            APFS_BLOCK,
            &[
                (8, &number.unwrap_or(block as u64).to_le_bytes()),
                (16, &self.transaction.to_le_bytes()),
                (24, &kinds.map(u32::to_le_bytes).concat()),
                (APFS_HEADER, content),
            ],
        );
        let at = block * APFS_BLOCK;
        put(&mut self.bytes, at, &object);
        update_apfs_checksum(&mut self.bytes, at);
        self.objects.push(at);
    }

    #[must_use]
    pub fn leaf_offsets(&self, volume: u64) -> Vec<usize> {
        let root = apfs_root(volume);
        let nodes = &self.volumes[&volume].nodes;
        let leaves = if nodes.len() == 1 {
            root..=root
        } else {
            root + 1..=root + APFS_NODES_PER_LEVEL
        };
        nodes
            .range(leaves)
            .map(|(_, node)| node.block as usize * APFS_BLOCK)
            .collect()
    }

    #[must_use]
    pub fn object_map_offsets(&self, volume: u64) -> Vec<usize> {
        self.volumes[&volume]
            .map
            .nodes
            .iter()
            .map(|(_, block)| *block as usize * APFS_BLOCK)
            .collect()
    }

    #[must_use]
    pub fn object_offsets(&self) -> &[usize] {
        &self.objects
    }

    #[must_use]
    pub fn superblock_offsets(&self) -> Vec<usize> {
        let checkpoints_kept = APFS_CHECKPOINT_RING_BLOCKS / 2;
        let kept = self.checkpoints.saturating_sub(checkpoints_kept)..self.checkpoints;
        kept.map(|index| (2 + index * 2 % APFS_CHECKPOINT_RING_BLOCKS) * APFS_BLOCK)
            .collect()
    }

    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        let last = self.superblock_offsets().pop().expect("a checkpoint");
        self.bytes.copy_within(last..last + APFS_BLOCK, 0);
        self.bytes
    }
}

const fn apfs_node_kind(place: u64) -> u32 {
    if place == 0 {
        APFS_ROOT_NODE
    } else {
        APFS_NODE
    }
}

fn build_apfs_tree(
    leaves: Vec<Vec<ApfsRecord>>,
    has_fixed_sizes: bool,
    mut store: impl FnMut(u64, Vec<u8>) -> u64,
) -> u64 {
    let mut level = 0;
    let mut nodes = leaves;
    loop {
        let is_root = nodes.len() == 1;
        let first_place = u64::from(level) * APFS_NODES_PER_LEVEL + 1;
        let mut children: Vec<ApfsRecord> = Vec::new();
        for (place, records) in (first_place..).zip(&nodes) {
            let content = apfs_node(level, is_root, has_fixed_sizes, records);
            if is_root {
                return store(0, content);
            }
            let pointer = store(place, content);
            children.push((records[0].0.clone(), pointer.to_le_bytes().to_vec()));
        }
        nodes = children.chunks(APFS_FANOUT).map(<[_]>::to_vec).collect();
        level += 1;
    }
}

fn apfs_entry(number: u64, transaction: u64, block: u64) -> ApfsRecord {
    let key = [number, transaction].map(u64::to_le_bytes).concat();
    let size = (APFS_BLOCK as u32).to_le_bytes();
    (key, structure(16, &[(4, &size), (8, &block.to_le_bytes())]))
}

fn apfs_node(level: u16, is_root: bool, has_fixed_sizes: bool, records: &[ApfsRecord]) -> Vec<u8> {
    const TABLE_AT: usize = 24;
    const SPARE_ENTRIES: usize = 2;
    const ROOT_INFO_BYTES: usize = 40;

    let is_leaf = level == 0;
    let flags = u16::from(is_root) | u16::from(is_leaf) << 1 | u16::from(has_fixed_sizes) << 2;
    let entry_bytes = if has_fixed_sizes { 4 } else { 8 };
    let table_bytes = (records.len() + SPARE_ENTRIES) * entry_bytes;
    let node_bytes = APFS_BLOCK - APFS_HEADER;
    let mut node = structure(
        node_bytes,
        &[
            (0, &flags.to_le_bytes()),
            (2, &level.to_le_bytes()),
            (4, &(records.len() as u32).to_le_bytes()),
            (10, &(table_bytes as u16).to_le_bytes()),
        ],
    );
    let table_end = TABLE_AT + table_bytes;
    let values_end = node_bytes - if is_root { ROOT_INFO_BYTES } else { 0 };
    let (mut key_at, mut value_at) = (0, 0);
    for (index, (key, value)) in records.iter().enumerate() {
        value_at += value.len();
        assert!(
            table_end + key_at + key.len() + value_at <= values_end,
            "{} records do not fit a node",
            records.len()
        );
        let fields = [key_at, key.len(), value_at, value.len()];
        let entry: Vec<u8> = fields
            .iter()
            .step_by(if has_fixed_sizes { 2 } else { 1 })
            .flat_map(|&field| (field as u16).to_le_bytes())
            .collect();
        put_fields(
            &mut node,
            &[
                (TABLE_AT + index * entry_bytes, &entry),
                (table_end + key_at, key),
                (values_end - value_at, value),
            ],
        );
        key_at += key.len();
    }
    node
}

#[must_use]
pub fn apfs_container(len: usize, file: &FilePlan) -> Vec<u8> {
    let mut container = ApfsContainer::new(len);
    let file = container.add(file);
    container.write(APFS_VOLUME, &[&[&file]]);
    container.commit();
    container.write(APFS_VOLUME, &[&[]]);
    container.commit();
    container.into_bytes()
}

pub fn make_apfs_node_cyclic(image: &mut [u8], at: usize) {
    let block = ((at / APFS_BLOCK) as u64).to_le_bytes();
    let itself = (vec![0; 16], block.to_vec());
    put_fields(
        &mut image[at..],
        &[
            (8, &block),
            (24, &(APFS_PHYSICAL | APFS_NODE).to_le_bytes()),
            (28, &APFS_OBJECT_MAP.to_le_bytes()),
            (APFS_HEADER, &apfs_node(1, false, true, &[itself])),
        ],
    );
    update_apfs_checksum(image, at);
}

pub fn update_apfs_checksum(image: &mut [u8], at: usize) {
    let sum = crate::fs::apfs::fletcher64(&image[at + 8..at + APFS_BLOCK]);
    put(image, at, &sum.to_le_bytes());
}

pub const BTRFS_SECTOR: usize = 4096;
pub const BTRFS_NODE: usize = 16_384;

pub const BTRFS_SUPERBLOCK_AT: usize = 0x1_0000;
pub const BTRFS_CHUNK_TREE_AT: usize = 0x2_0000;
pub const BTRFS_METADATA_AT: usize = 0x4_0000;
pub const BTRFS_DATA_AT: usize = 0xC_0000;

pub const BTRFS_FORMATTED: u64 = 1_699_999_000;
pub const BTRFS_CREATED: u64 = 1_700_000_000;
pub const BTRFS_WRITTEN: u64 = 1_700_000_500;

pub const BTRFS_DATA: u64 = 1 << 0;
pub const BTRFS_SYSTEM: u64 = 1 << 1;
pub const BTRFS_METADATA: u64 = 1 << 2;
pub const BTRFS_RAID0: u64 = 1 << 3;
pub const BTRFS_RAID1: u64 = 1 << 4;
pub const BTRFS_DUP: u64 = 1 << 5;

const BTRFS_ROOT_TREE: u64 = 1;
const BTRFS_EXTENT_TREE: u64 = 2;
const BTRFS_CHUNK_TREE: u64 = 3;
const BTRFS_DEVICE_TREE: u64 = 4;
pub const BTRFS_FS_TREE: u64 = 5;

const BTRFS_INODE_ITEM: u8 = 1;
const BTRFS_INODE_REF: u8 = 12;
const BTRFS_EXTENT_DATA: u8 = 108;
const BTRFS_ROOT_ITEM: u8 = 132;
const BTRFS_EXTENT_ITEM: u8 = 168;
const BTRFS_DEVICE_EXTENT: u8 = 204;
const BTRFS_DEVICE_ITEM: u8 = 216;
const BTRFS_CHUNK_ITEM: u8 = 228;

const BTRFS_FIRST_OBJECT: u64 = 256;
const BTRFS_FSID: [u8; 16] = *b"ArgosBtrfsFixtr\x00";
const BTRFS_MAGIC: &[u8; 8] = b"_BHRfS_M";
const BTRFS_HEADER_BEFORE_COUNT: usize = 96;
const BTRFS_HEADER: usize = 101;

#[derive(Clone, Debug)]
pub struct BtrfsFile {
    pub number: u64,
    pub parent: u64,
    pub generation: u64,
    pub name: String,
    pub size: u64,
    pub links: u32,
    pub extents: Vec<BtrfsExtent>,
    pub inline: Vec<u8>,
    pub is_folder: bool,
    pub is_continuation: bool,
}

impl BtrfsFile {
    #[must_use]
    pub fn split(&self, index: usize) -> (Self, Self) {
        let (mut first, mut rest) = (self.clone(), self.clone());
        rest.extents = first.extents.split_off(index);
        rest.is_continuation = true;
        (first, rest)
    }

    fn items(&self) -> Vec<BtrfsItem> {
        let mut items = Vec::new();
        if !self.is_continuation {
            items.push(((self.number, BTRFS_INODE_ITEM, 0), self.inode()));
        }
        if self.links > 0 && (self.is_folder || !self.is_continuation) {
            let name = self.name.as_bytes();
            let name_len = (name.len() as u16).to_le_bytes();
            let reference = structure(10 + name.len(), &[(8, &name_len), (10, name)]);
            items.push(((self.number, BTRFS_INODE_REF, self.parent), reference));
        }
        if !self.inline.is_empty() {
            let len = (self.inline.len() as u64).to_le_bytes();
            let fields = [(8, &len[..]), (21, &self.inline)];
            let extent = structure(21 + self.inline.len(), &fields);
            items.push(((self.number, BTRFS_EXTENT_DATA, 0), extent));
        }
        for extent in &self.extents {
            items.push(((self.number, BTRFS_EXTENT_DATA, extent.at), extent.item()));
        }
        items
    }

    fn inode(&self) -> Vec<u8> {
        let mode: u32 = if self.is_folder { 0o040_755 } else { 0o100_644 };
        structure(
            160,
            &[
                (0, &self.generation.to_le_bytes()),
                (16, &self.size.to_le_bytes()),
                (40, &self.links.to_le_bytes()),
                (52, &mode.to_le_bytes()),
                (136, &BTRFS_WRITTEN.to_le_bytes()),
                (148, &BTRFS_CREATED.to_le_bytes()),
            ],
        )
    }
}

#[derive(Clone, Debug)]
pub struct BtrfsExtent {
    pub at: u64,
    pub address: u64,
    pub skip: u64,
    pub len: u64,
    pub generation: u64,
    pub compression: u8,
    pub encryption: u8,
    pub is_unwritten: bool,
}

impl BtrfsExtent {
    fn item(&self) -> Vec<u8> {
        const REGULAR: u8 = 1;
        const PREALLOCATED: u8 = 2;
        let allocated = (self.skip + self.len).to_le_bytes();
        let kind = if self.is_unwritten {
            PREALLOCATED
        } else {
            REGULAR
        };
        structure(
            53,
            &[
                (0, &self.generation.to_le_bytes()),
                (8, &allocated),
                (16, &[self.compression, self.encryption, 0, 0, kind]),
                (21, &self.address.to_le_bytes()),
                (29, &allocated),
                (37, &self.skip.to_le_bytes()),
                (45, &self.len.to_le_bytes()),
            ],
        )
    }
}

type BtrfsKey = (u64, u8, u64);
type BtrfsItem = (BtrfsKey, Vec<u8>);
type BtrfsPointer = (u64, u64);

#[derive(Clone, Debug)]
struct BtrfsChunk {
    address: u64,
    len: usize,
    kind: u64,
    copies: Vec<usize>,
    block_count: usize,
}

impl BtrfsChunk {
    fn stripes(&self) -> Vec<(u64, usize)> {
        let mut stripes: Vec<(u64, usize)> = self.copies.iter().map(|&at| (1, at)).collect();
        if self.kind & BTRFS_RAID0 != 0 {
            stripes.push((2, self.copies[0]));
        }
        if self.kind & BTRFS_RAID1 != 0 {
            stripes.insert(0, (2, self.copies[0] + self.len));
        }
        stripes
    }

    fn device_extents(&self) -> Vec<BtrfsItem> {
        let is_striped = self.kind & BTRFS_RAID0 != 0;
        let len = if is_striped { self.len / 2 } else { self.len };
        let extent = structure(
            48,
            &[
                (0, &BTRFS_CHUNK_TREE.to_le_bytes()),
                (8, &BTRFS_FIRST_OBJECT.to_le_bytes()),
                (16, &self.address.to_le_bytes()),
                (24, &(len as u64).to_le_bytes()),
            ],
        );
        self.stripes()
            .into_iter()
            .map(|(device, at)| ((device, BTRFS_DEVICE_EXTENT, at as u64), extent.clone()))
            .collect()
    }

    fn item(&self) -> BtrfsItem {
        let stripes = self.stripes();
        let mut item = structure(
            48,
            &[
                (0, &(self.len as u64).to_le_bytes()),
                (24, &self.kind.to_le_bytes()),
                (44, &(stripes.len() as u16).to_le_bytes()),
            ],
        );
        for (device, at) in stripes {
            let position = [(0, &device.to_le_bytes()[..]), (8, &at.to_le_bytes())];
            item.extend(structure(32, &position));
        }
        ((BTRFS_FIRST_OBJECT, BTRFS_CHUNK_ITEM, self.address), item)
    }
}

#[derive(Clone, Debug)]
struct BtrfsLeaf {
    first: BtrfsKey,
    content: Vec<u8>,
    at: BtrfsPointer,
}

#[derive(Clone, Debug)]
struct BtrfsTree {
    root: BtrfsPointer,
    leaves: Vec<BtrfsLeaf>,
    extents: Vec<BtrfsExtent>,
    references: u32,
}

#[derive(Clone, Debug)]
pub struct BtrfsVolume {
    bytes: Vec<u8>,
    generation: u64,
    next_inode: u64,
    chunks: Vec<BtrfsChunk>,
    chunk_and_device_trees: Option<[BtrfsPointer; 2]>,
    trees: BTreeMap<u64, BtrfsTree>,
    roots: Vec<BtrfsPointer>,
    blocks: Vec<usize>,
    next_block_at: Option<usize>,
    fsid: [u8; 16],
    changed_fsid: Option<[u8; 16]>,
}

impl BtrfsVolume {
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self::with_profiles(len, 0, 0)
    }

    #[must_use]
    pub fn with_profiles(len: usize, trees: u64, data: u64) -> Self {
        let mut volume = Self {
            bytes: vec![0; len],
            generation: 5,
            next_inode: BTRFS_FIRST_OBJECT + 1,
            chunks: Vec::new(),
            chunk_and_device_trees: None,
            trees: BTreeMap::new(),
            roots: Vec::new(),
            blocks: Vec::new(),
            next_block_at: None,
            fsid: BTRFS_FSID,
            changed_fsid: None,
        };
        let (system, metadata) = (BTRFS_CHUNK_TREE_AT, BTRFS_METADATA_AT);
        volume.add_chunk(BTRFS_SYSTEM, system, metadata - system);
        volume.add_chunk(BTRFS_METADATA | trees, metadata, BTRFS_DATA_AT - metadata);
        volume.add_chunk(BTRFS_DATA | data, BTRFS_DATA_AT, len - BTRFS_DATA_AT);
        volume
    }

    #[must_use]
    pub fn with_fsid(self, fsid: [u8; 16]) -> Self {
        Self { fsid, ..self }
    }

    pub fn change_fsid(&mut self) {
        self.changed_fsid = Some([0x7E; 16]);
    }

    pub fn add_chunk(&mut self, kind: u64, at: usize, len: usize) {
        const FIRST_ADDRESS: u64 = 1 << 32;
        let address = self
            .chunks
            .iter()
            .map(|chunk| chunk.address + chunk.len as u64)
            .max()
            .unwrap_or(FIRST_ADDRESS);
        let (len, copies) = if kind & BTRFS_DUP == 0 {
            (len, vec![at])
        } else {
            (len / 2, vec![at, at + len / 2])
        };
        self.chunks.push(BtrfsChunk {
            address,
            len,
            kind,
            copies,
            block_count: 0,
        });
        self.chunk_and_device_trees = None;
    }

    pub fn remove_chunk(&mut self, at: usize) {
        self.chunks.retain(|chunk| chunk.copies[0] != at);
        self.chunk_and_device_trees = None;
    }

    pub fn add(&mut self, plan: &FilePlan) -> BtrfsFile {
        let mut extents = Vec::new();
        let mut at = 0;
        for (offset, piece) in plan.pieces() {
            assert!(offset >= BTRFS_DATA_AT, "{offset} is where the trees are");
            put(&mut self.bytes, offset, piece);
            let len = piece.len().next_multiple_of(BTRFS_SECTOR) as u64;
            extents.push(BtrfsExtent {
                at,
                address: self.address_of_data(offset),
                skip: 0,
                len,
                generation: self.generation,
                compression: 0,
                encryption: 0,
                is_unwritten: false,
            });
            at += len;
        }
        BtrfsFile {
            extents,
            ..self.file(&plan.name, plan.content.len())
        }
    }

    pub fn add_inline(&mut self, name: &str, content: &[u8]) -> BtrfsFile {
        BtrfsFile {
            inline: content.to_vec(),
            ..self.file(name, content.len())
        }
    }

    pub fn folder(&mut self, name: &str) -> BtrfsFile {
        BtrfsFile {
            is_folder: true,
            ..self.file(name, 0)
        }
    }

    fn file(&mut self, name: &str, size: usize) -> BtrfsFile {
        let number = self.next_inode;
        self.next_inode += 1;
        BtrfsFile {
            number,
            parent: BTRFS_FIRST_OBJECT,
            generation: self.generation,
            name: name.to_owned(),
            size: size as u64,
            links: 1,
            extents: Vec::new(),
            inline: Vec::new(),
            is_folder: false,
            is_continuation: false,
        }
    }

    fn address_of_data(&self, offset: usize) -> u64 {
        let find = |chunk: &BtrfsChunk| {
            let skip = offset.checked_sub(chunk.copies[0])?;
            let has_it = chunk.kind & BTRFS_DATA != 0 && skip < chunk.len;
            has_it.then_some(chunk.address + skip as u64)
        };
        self.chunks
            .iter()
            .find_map(find)
            .expect("a chunk for the content")
    }

    fn offset_of(&self, address: u64) -> usize {
        let find = |chunk: &BtrfsChunk| {
            let skip = address.checked_sub(chunk.address)? as usize;
            (skip < chunk.len).then(|| chunk.copies[0] + skip)
        };
        self.chunks
            .iter()
            .find_map(find)
            .expect("a chunk with the address")
    }

    pub fn write(&mut self, tree: u64, leaves: &[&[&BtrfsFile]]) {
        let empty: [&[&BtrfsFile]; 1] = [&[]];
        let leaves = if leaves.is_empty() { &empty } else { leaves };
        let previous = match self.trees.remove(&tree) {
            Some(tree) => tree.leaves,
            None => Vec::new(),
        };
        let mut written = Vec::new();
        for (index, files) in leaves.iter().enumerate() {
            let items: Vec<BtrfsItem> = files.iter().flat_map(|file| file.items()).collect();
            written.push(self.write_leaf(tree, &items, previous.get(index)));
        }
        let extents = leaves
            .iter()
            .copied()
            .flatten()
            .flat_map(|file| file.extents.clone())
            .collect();
        let written = BtrfsTree {
            root: self.write_nodes(tree, &written),
            leaves: written,
            extents,
            references: 1,
        };
        self.trees.insert(tree, written);
    }

    pub fn snapshot(&mut self, tree: u64, of: u64) {
        let mut copy = self.trees[&of].clone();
        let root_at = self.offset_of(copy.root.0);
        let root = self.bytes[root_at..root_at + BTRFS_NODE][BTRFS_HEADER_BEFORE_COUNT..].to_vec();
        copy.root = self.write_block(tree, &root);
        if let [leaf] = copy.leaves.as_mut_slice() {
            leaf.at = copy.root;
        }
        self.trees.insert(tree, copy);
    }

    pub fn drop_references(&mut self, tree: u64) {
        self.trees.get_mut(&tree).expect("a tree").references = 0;
    }

    pub fn remove(&mut self, tree: u64) {
        self.trees.remove(&tree).expect("a tree");
    }

    pub fn relocate_trees(&mut self, at: usize, len: usize) {
        let previous = self
            .chunks
            .iter()
            .find(|chunk| chunk.kind & BTRFS_METADATA != 0);
        self.remove_chunk(previous.expect("a chunk for trees").copies[0]);
        self.add_chunk(BTRFS_METADATA, at, len);
        for (number, mut tree) in std::mem::take(&mut self.trees) {
            for leaf in &mut tree.leaves {
                leaf.at = self.write_block(number, &leaf.content);
            }
            tree.root = self.write_nodes(number, &tree.leaves);
            self.trees.insert(number, tree);
        }
    }

    pub fn commit(&mut self) {
        const ROOTS_PER_LEAF: usize = 8;
        let extent_tree = btrfs_leaf(&self.extent_items());
        let extent_tree = self.write_block(BTRFS_EXTENT_TREE, &extent_tree);
        let [_, device_tree] = self
            .chunk_and_device_trees
            .unwrap_or_else(|| self.write_chunk_and_device_trees());
        let leaves: Vec<BtrfsLeaf> = self
            .root_items(extent_tree, device_tree)
            .chunks(ROOTS_PER_LEAF)
            .map(|items| self.write_leaf(BTRFS_ROOT_TREE, items, None))
            .collect();
        let root = self.write_nodes(BTRFS_ROOT_TREE, &leaves);
        self.roots.push(root);
        self.generation += 1;
    }

    fn extent_items(&self) -> Vec<BtrfsItem> {
        const REFERENCES: u64 = 1;
        const IS_DATA: u64 = 1;
        let by_address: BTreeMap<u64, &BtrfsExtent> = self
            .trees
            .values()
            .flat_map(|tree| &tree.extents)
            .filter(|extent| extent.address > 0)
            .map(|extent| (extent.address, extent))
            .collect();
        let encode = |(address, extent): (u64, &BtrfsExtent)| {
            let item = structure(
                24,
                &[
                    (0, &REFERENCES.to_le_bytes()),
                    (8, &extent.generation.to_le_bytes()),
                    (16, &IS_DATA.to_le_bytes()),
                ],
            );
            ((address, BTRFS_EXTENT_ITEM, extent.skip + extent.len), item)
        };
        by_address.into_iter().map(encode).collect()
    }

    fn root_items(&self, extent_tree: BtrfsPointer, device_tree: BtrfsPointer) -> Vec<BtrfsItem> {
        const ROOT_FOLDER: u64 = 6;
        let encode = |(number, (address, generation), references): (u64, BtrfsPointer, u32)| {
            let item = structure(
                439,
                &[
                    (160, &generation.to_le_bytes()),
                    (176, &address.to_le_bytes()),
                    (216, &references.to_le_bytes()),
                ],
            );
            ((number, BTRFS_ROOT_ITEM, 0), item)
        };
        let internal_trees = [
            (BTRFS_EXTENT_TREE, extent_tree, 1),
            (BTRFS_DEVICE_TREE, device_tree, 1),
        ];
        let mut items: Vec<BtrfsItem> = self
            .trees
            .iter()
            .map(|(&number, tree)| (number, tree.root, tree.references))
            .chain(internal_trees)
            .map(encode)
            .collect();
        let folder = structure(160, &[(136, &BTRFS_FORMATTED.to_le_bytes())]);
        items.push(((ROOT_FOLDER, BTRFS_INODE_ITEM, 0), folder));
        items.sort_unstable_by_key(|(key, _)| *key);
        items
    }

    fn device_count(&self) -> u64 {
        self.chunks
            .iter()
            .flat_map(BtrfsChunk::stripes)
            .map(|(device, _)| device)
            .max()
            .unwrap_or(1)
    }

    fn write_chunk_and_device_trees(&mut self) -> [BtrfsPointer; 2] {
        let device_bytes = (self.bytes.len() as u64).to_le_bytes();
        let devices = (1..=self.device_count()).map(|device| {
            let item = structure(98, &[(0, &device.to_le_bytes()), (8, &device_bytes)]);
            ((1, BTRFS_DEVICE_ITEM, device), item)
        });
        let chunks = self.chunks.iter();
        let chunk_items: Vec<BtrfsItem> = devices
            .chain(chunks.clone().map(BtrfsChunk::item))
            .collect();
        let mut device_extents: Vec<BtrfsItem> =
            chunks.flat_map(BtrfsChunk::device_extents).collect();
        device_extents.sort_unstable();
        let trees = [
            self.write_block(BTRFS_CHUNK_TREE, &btrfs_leaf(&chunk_items)),
            self.write_block(BTRFS_DEVICE_TREE, &btrfs_leaf(&device_extents)),
        ];
        self.chunk_and_device_trees = Some(trees);
        trees
    }

    fn write_leaf(
        &mut self,
        tree: u64,
        items: &[BtrfsItem],
        previous: Option<&BtrfsLeaf>,
    ) -> BtrfsLeaf {
        let content = btrfs_leaf(items);
        let at = match previous {
            Some(leaf) if leaf.content == content => leaf.at,
            _ => self.write_block(tree, &content),
        };
        let first = items.first().map_or((0, 0, 0), |&(key, _)| key);
        BtrfsLeaf { first, content, at }
    }

    fn write_nodes(&mut self, tree: u64, leaves: &[BtrfsLeaf]) -> BtrfsPointer {
        const FANOUT: usize = 2;
        let mut children: Vec<_> = leaves.iter().map(|leaf| (leaf.first, leaf.at)).collect();
        let mut level = 0;
        while children.len() > 1 {
            level += 1;
            children = children
                .chunks(FANOUT)
                .map(|pair| (pair[0].0, self.write_block(tree, &btrfs_node(level, pair))))
                .collect();
        }
        children[0].1
    }

    fn write_block(&mut self, tree: u64, content: &[u8]) -> BtrfsPointer {
        const IS_WRITTEN: u64 = 1;
        const HAS_MIXED_BACKREFS: u64 = 1 << 56;
        let kind = if tree == BTRFS_CHUNK_TREE {
            BTRFS_SYSTEM
        } else {
            BTRFS_METADATA
        };
        let chunk = self
            .chunks
            .iter_mut()
            .rfind(|chunk| chunk.kind & kind != 0)
            .expect("a chunk for trees");
        let skip = if let Some(at) = self.next_block_at.take() {
            at - chunk.copies[0]
        } else {
            chunk.block_count += 1;
            (chunk.block_count - 1) * BTRFS_NODE
        };
        assert!(skip + BTRFS_NODE <= chunk.len, "no room for more blocks");

        let address = chunk.address + skip as u64;
        let mut block = structure(
            BTRFS_NODE,
            &[
                (32, &self.fsid),
                (48, &address.to_le_bytes()),
                (56, &(IS_WRITTEN | HAS_MIXED_BACKREFS).to_le_bytes()),
                (80, &self.generation.to_le_bytes()),
                (88, &tree.to_le_bytes()),
                (BTRFS_HEADER_BEFORE_COUNT, content),
            ],
        );
        update_btrfs_checksum(&mut block, 0);
        for &copy in &chunk.copies {
            put(&mut self.bytes, copy + skip, &block);
            self.blocks.push(copy + skip);
        }
        (address, self.generation)
    }

    pub fn place_next_block_at(&mut self, at: usize) {
        self.next_block_at = Some(at);
    }

    #[must_use]
    pub fn leaf_offsets(&self, tree: u64) -> Vec<usize> {
        self.trees[&tree]
            .leaves
            .iter()
            .map(|leaf| self.offset_of(leaf.at.0))
            .collect()
    }

    #[must_use]
    pub fn tree_block_offsets(&self) -> &[usize] {
        &self.blocks
    }

    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        const SECOND_SUPERBLOCK_AT: usize = 64 << 20;
        let mut superblock = self.superblock();
        for at in [BTRFS_SUPERBLOCK_AT, SECOND_SUPERBLOCK_AT] {
            if at + BTRFS_SECTOR <= self.bytes.len() {
                put(&mut superblock, 48, &(at as u64).to_le_bytes());
                put(&mut self.bytes, at, &superblock);
                update_btrfs_checksum(&mut self.bytes, at);
            }
        }
        self.bytes
    }

    fn superblock(&self) -> Vec<u8> {
        const HAS_METADATA_UUID: u64 = 0x400;
        const DEVICE_NUMBER: u64 = 1;
        const BACKUP_ROOTS_AT: usize = 2859;
        const BACKUP_ROOT_BYTES: usize = 168;
        const BACKUP_ROOTS: usize = 4;

        let (root, generation) = self.roots[self.roots.len() - 1];
        let [(chunk_root, _), _] = self.chunk_and_device_trees.expect("a chunk tree");
        let len = (self.bytes.len() as u64).to_le_bytes();
        let system = self
            .chunks
            .iter()
            .rfind(|chunk| chunk.kind & BTRFS_SYSTEM != 0);
        let (key, chunk) = system.expect("a chunk for the chunk tree").item();
        let system_chunks = [btrfs_key(key), chunk].concat();
        let mut superblock = structure(
            BTRFS_SECTOR,
            &[
                (32, &self.changed_fsid.unwrap_or(self.fsid)),
                (64, BTRFS_MAGIC),
                (72, &generation.to_le_bytes()),
                (80, &root.to_le_bytes()),
                (88, &chunk_root.to_le_bytes()),
                (112, &len),
                (136, &self.device_count().to_le_bytes()),
                (144, &(BTRFS_SECTOR as u32).to_le_bytes()),
                (148, &(BTRFS_NODE as u32).to_le_bytes()),
                (160, &(system_chunks.len() as u32).to_le_bytes()),
                (201, &DEVICE_NUMBER.to_le_bytes()),
                (209, &len),
                (811, &system_chunks),
            ],
        );
        if self.changed_fsid.is_some() {
            put(&mut superblock, 188, &HAS_METADATA_UUID.to_le_bytes());
            put(&mut superblock, 571, &self.fsid);
        }
        let newest_first = self.roots.iter().rev().take(BACKUP_ROOTS);
        for (index, (root, generation)) in newest_first.enumerate() {
            let at = BACKUP_ROOTS_AT + index * BACKUP_ROOT_BYTES;
            put(&mut superblock, at, &root.to_le_bytes());
            put(&mut superblock, at + 8, &generation.to_le_bytes());
        }
        superblock
    }
}

#[must_use]
pub fn btrfs_volume(len: usize, file: &FilePlan) -> Vec<u8> {
    let mut volume = BtrfsVolume::new(len);
    let file = volume.add(file);
    volume.write(BTRFS_FS_TREE, &[&[&file]]);
    volume.commit();
    volume.write(BTRFS_FS_TREE, &[&[]]);
    volume.commit();
    volume.into_bytes()
}

fn btrfs_key((number, kind, offset): BtrfsKey) -> Vec<u8> {
    [&number.to_le_bytes()[..], &[kind], &offset.to_le_bytes()].concat()
}

fn btrfs_leaf(items: &[BtrfsItem]) -> Vec<u8> {
    const ITEM_BYTES: usize = 25;
    let count = (items.len() as u32).to_le_bytes();
    let mut leaf = structure(BTRFS_NODE, &[(BTRFS_HEADER_BEFORE_COUNT, &count)]);
    let mut end = BTRFS_NODE;
    for (index, (key, data)) in items.iter().enumerate() {
        let at = BTRFS_HEADER + index * ITEM_BYTES;
        end -= data.len();
        assert!(
            end >= at + ITEM_BYTES,
            "{} items do not fit a leaf",
            items.len()
        );
        put_fields(
            &mut leaf,
            &[
                (at, &btrfs_key(*key)),
                (at + 17, &((end - BTRFS_HEADER) as u32).to_le_bytes()),
                (at + 21, &(data.len() as u32).to_le_bytes()),
                (end, data),
            ],
        );
    }
    leaf.split_off(BTRFS_HEADER_BEFORE_COUNT)
}

fn btrfs_node(level: u8, children: &[(BtrfsKey, BtrfsPointer)]) -> Vec<u8> {
    let mut node = (children.len() as u32).to_le_bytes().to_vec();
    node.push(level);
    for &(key, (address, generation)) in children {
        node.extend(btrfs_key(key));
        node.extend(address.to_le_bytes());
        node.extend(generation.to_le_bytes());
    }
    node.resize(BTRFS_NODE - BTRFS_HEADER_BEFORE_COUNT, 0);
    node
}

pub fn make_btrfs_node_cyclic(image: &mut [u8], at: usize) {
    let itself = (u64_at(image, at + 48), u64_at(image, at + 80));
    let node = btrfs_node(1, &[((0, 0, 0), itself)]);
    put(image, at + BTRFS_HEADER_BEFORE_COUNT, &node);
    update_btrfs_checksum(image, at);
}

pub fn update_btrfs_checksum(image: &mut [u8], at: usize) {
    let is_superblock = image[at + 64..at + 72] == *BTRFS_MAGIC;
    let len = if is_superblock {
        BTRFS_SECTOR
    } else {
        BTRFS_NODE
    };
    let sum = crc32c::crc32c(&image[at + 32..at + len]);
    put(image, at, &sum.to_le_bytes());
}
