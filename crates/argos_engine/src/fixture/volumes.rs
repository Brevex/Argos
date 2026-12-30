//! Synthetic file system images (`test-util` only).
//!
//! Each builder makes a valid volume with one deleted file that is known, and
//! there are helpers to corrupt it: truncation, fields with too large a length
//! or count, references in a circle. The contents are made up.
//!
//! What cannot be built as asked is a mistake in the test, and panics.
#![expect(
    clippy::cast_possible_truncation,
    reason = "the layouts are constants that fit their fields, and the byte patterns wrap"
)]
#![expect(
    clippy::missing_panics_doc,
    reason = "every builder here panics on what it cannot build, as the module says"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Range, RangeInclusive};

use crate::fs::FsKind;

/// Sector size every builder addresses in.
pub const SECTOR: usize = 512;

/// A byte medium under construction.
#[derive(Clone, Debug)]
pub struct Image {
    data: Vec<u8>,
}

impl Image {
    /// A zero-filled medium of `len` bytes.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            data: vec![0_u8; len],
        }
    }

    /// Writes `bytes` at `offset`.
    #[must_use]
    pub fn with(mut self, offset: usize, bytes: &[u8]) -> Self {
        assert!(
            offset + bytes.len() <= self.data.len(),
            "write at {offset}+{} runs past the {}-byte image",
            bytes.len(),
            self.data.len()
        );
        self.data[offset..offset + bytes.len()].copy_from_slice(bytes);
        self
    }

    /// Length of the medium in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether the medium has no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// The composed medium.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }
}

/// A synthetic file placed in a fixture volume, contiguous or fragmented.
#[derive(Clone, Debug)]
pub struct FilePlan {
    /// File name the metadata records.
    pub name: String,
    /// File content, in file order.
    pub content: Vec<u8>,
    /// Where the content lies in the image, as (absolute offset, length) in the
    /// order of the file: one part when it is contiguous, several when it is
    /// not.
    pub parts: Vec<(usize, usize)>,
}

impl FilePlan {
    /// A contiguous file of `len` patterned bytes named `name`, at `offset`.
    #[must_use]
    pub fn new(name: &str, offset: usize, len: usize) -> Self {
        Self {
            name: name.to_owned(),
            content: patterned(len),
            parts: vec![(offset, len)],
        }
    }

    /// A file whose content lies in `parts`, as (absolute offset, length) in
    /// the order of the file.
    #[must_use]
    pub fn fragmented(name: &str, parts: &[(usize, usize)]) -> Self {
        assert!(!parts.is_empty(), "a file plan needs at least one part");
        let len: usize = parts.iter().map(|&(_, len)| len).sum();
        Self {
            name: name.to_owned(),
            content: patterned(len),
            parts: parts.to_vec(),
        }
    }

    /// Gives the file this content, which must be as long as its parts: a real
    /// image, for tests that follow it to the end of a scan.
    #[must_use]
    pub fn with_content(mut self, content: Vec<u8>) -> Self {
        let planned: usize = self.parts.iter().map(|&(_, len)| len).sum();
        assert_eq!(
            content.len(),
            planned,
            "content of {} bytes does not fill the plan's {planned} bytes",
            content.len()
        );
        self.content = content;
        self
    }

    /// Absolute offset of the file's first byte.
    #[must_use]
    pub fn offset(&self) -> usize {
        self.parts
            .first()
            .unwrap_or_else(|| unreachable!("a file plan always has a part"))
            .0
    }

    /// Writes every part's bytes into `image`.
    #[must_use]
    pub fn place(&self, mut image: Image) -> Image {
        let mut at = 0_usize;
        for &(offset, len) in &self.parts {
            image = image.with(offset, &self.content[at..at + len]);
            at += len;
        }
        image
    }
}

/// The synthetic byte pattern fixture content uses.
fn patterned(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + 7) % 251) as u8).collect()
}

/// Writes `value` at `at`.
fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

/// `text` as Windows stores it.
fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

// MBR / GPT

/// An MBR with one partition of `sectors` sectors starting at `start_lba`.
#[must_use]
pub fn mbr(start_lba: u32, sectors: u32, type_byte: u8) -> Vec<u8> {
    mbr_with(&[(start_lba, sectors, type_byte)])
}

/// An MBR with these entries, at most four: where each begins, how many sectors
/// it has, and its type. The table before a logical partition is one as well.
#[must_use]
pub fn mbr_with(entries: &[(u32, u32, u8)]) -> Vec<u8> {
    let mut sector = vec![0; SECTOR];
    for (at, (first, sectors, kind)) in (446..510).step_by(16).zip(entries) {
        sector[at + 4] = *kind;
        put(&mut sector, at + 8, &first.to_le_bytes());
        put(&mut sector, at + 12, &sectors.to_le_bytes());
    }
    put(&mut sector, 510, &[0x55, 0xAA]);
    sector
}

/// A GPT disk of `len` bytes with a partition for each inclusive range of LBAs,
/// and both copies of its header.
#[must_use]
pub fn gpt_image(len: usize, partitions: &[RangeInclusive<u64>]) -> Vec<u8> {
    assert!(
        len.is_multiple_of(SECTOR),
        "gpt image length {len} must be a multiple of {SECTOR}"
    );
    let sectors = (len / SECTOR) as u64;
    let entry_count = 128_u32;
    let entry_size = 128_u32;
    let array_bytes = (entry_count * entry_size) as usize;

    let mut array = vec![0_u8; array_bytes];
    for (index, lbas) in partitions.iter().enumerate() {
        let (first, last) = (*lbas.start(), *lbas.end());
        let at = index * entry_size as usize;
        // A non-zero type GUID marks the slot used.
        array[at..at + 16].copy_from_slice(&[0x0F; 16]);
        array[at + 16..at + 32].copy_from_slice(&[0xA0 + index as u8; 16]);
        array[at + 32..at + 40].copy_from_slice(&first.to_le_bytes());
        array[at + 40..at + 48].copy_from_slice(&last.to_le_bytes());
    }
    let mut array_crc = crc32fast::Hasher::new();
    array_crc.update(&array);
    let array_crc = array_crc.finalize();

    let entries_lba = 2_u64;
    let header = gpt_header(entries_lba, entry_count, entry_size, array_crc);
    let backup_entries_lba = sectors - 1 - (array_bytes / SECTOR) as u64;
    let backup = gpt_header(backup_entries_lba, entry_count, entry_size, array_crc);

    Image::new(len)
        .with(
            0,
            &mbr(1, u32::try_from(sectors - 1).unwrap_or(u32::MAX), 0xEE),
        )
        .with(SECTOR, &header)
        .with(entries_lba as usize * SECTOR, &array)
        .with(backup_entries_lba as usize * SECTOR, &array)
        .with(len - SECTOR, &backup)
        .into_bytes()
}

/// Recomputes both checksums of the GPT whose header lies at `at` in `image`:
/// that of the entries it points at, then its own.
///
/// Entries outside the image keep the checksum they had, and so does a header
/// that claims more than its sector.
pub fn update_gpt_checksums(image: &mut [u8], at: usize) {
    let field = |image: &[u8], offset: usize| {
        let raw = &image[at + offset..at + offset + 4];
        u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize
    };
    let array_at = field(image, 72).saturating_mul(SECTOR);
    let array_end = array_at.saturating_add(field(image, 80).saturating_mul(field(image, 84)));
    if let Some(array) = image.get(array_at..array_end) {
        let checksum = crc32fast::hash(array);
        image[at + 88..at + 92].copy_from_slice(&checksum.to_le_bytes());
    }
    let header_bytes = field(image, 12).min(SECTOR);
    image[at + 16..at + 20].fill(0);
    let checksum = crc32fast::hash(&image[at..at + header_bytes]);
    image[at + 16..at + 20].copy_from_slice(&checksum.to_le_bytes());
}

/// One GPT header sector with a correct CRC32.
#[must_use]
fn gpt_header(entries_lba: u64, entry_count: u32, entry_size: u32, array_crc: u32) -> Vec<u8> {
    let mut header = vec![0_u8; SECTOR];
    header[..8].copy_from_slice(b"EFI PART");
    header[8..12].copy_from_slice(&0x0001_0000_u32.to_le_bytes()); // revision 1.0
    header[12..16].copy_from_slice(&92_u32.to_le_bytes()); // header size
    header[72..80].copy_from_slice(&entries_lba.to_le_bytes());
    header[80..84].copy_from_slice(&entry_count.to_le_bytes());
    header[84..88].copy_from_slice(&entry_size.to_le_bytes());
    header[88..92].copy_from_slice(&array_crc.to_le_bytes());
    let mut crc = crc32fast::Hasher::new();
    crc.update(&header[..92]);
    let value = crc.finalize();
    header[16..20].copy_from_slice(&value.to_le_bytes());
    header
}

// NTFS

/// How the volume of an NTFS fixture is laid out.
#[derive(Clone, Debug)]
pub struct NtfsLayout {
    /// Bytes of a sector, a cluster and a file record.
    pub sector: usize,
    pub cluster: usize,
    pub record: usize,
    /// Where the `$MFT` lies: runs of a first cluster and a count.
    pub table: Vec<(u64, u64)>,
    /// When it was formatted, which is when the files of the system were made.
    pub formatted: u64,
}

impl Default for NtfsLayout {
    /// What a format makes on nearly every disk, with a `$MFT` of 32 records.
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

/// Bytes of a cluster and of a file record in the default [`NtfsLayout`].
pub const NTFS_CLUSTER: usize = 4096;
pub const NTFS_RECORD: usize = 1024;

/// Number of the first record that is not one of the system's, and where it
/// lies in the default [`NtfsLayout`].
pub const NTFS_FIRST_FILE: u64 = 24;
pub const NTFS_FIRST_FILE_AT: usize = 4 * NTFS_CLUSTER + NTFS_FIRST_FILE as usize * NTFS_RECORD;

/// When the files of NTFS fixtures were made, written and deleted: hundreds of
/// nanoseconds since 1601.
pub const NTFS_CREATED: u64 = 132_000_000_000_000_000;
pub const NTFS_WRITTEN: u64 = 132_100_000_000_000_000;
pub const NTFS_DELETED: u64 = 132_200_000_000_000_000;

/// Stands for the first cluster of a run that is a hole.
pub const NTFS_HOLE: u64 = u64::MAX;

/// An NTFS volume with the files of the system that say how it is laid out.
#[derive(Clone, Debug)]
pub struct NtfsVolume {
    bytes: Vec<u8>,
    layout: NtfsLayout,
    /// Number of the next record that is free.
    next: u64,
    /// The clusters in use, which `$Bitmap` lists.
    used: BTreeSet<u64>,
}

impl NtfsVolume {
    /// Where `$Bitmap` lies. The boot sector is in the first cluster.
    const BITMAP: u64 = 3;

    /// An empty volume of `len` bytes.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self::with_layout(len, NtfsLayout::default())
    }

    /// The same, laid out as `layout` says.
    #[must_use]
    pub fn with_layout(len: usize, layout: NtfsLayout) -> Self {
        let table = layout.table.clone();
        let clusters: u64 = table.iter().map(|&(_, count)| count).sum();
        let encoded_table = clusters * layout.cluster as u64;
        let mirror_bytes = 4 * layout.record;
        let mut volume = Self {
            bytes: vec![0; len],
            layout,
            next: NTFS_FIRST_FILE,
            used: BTreeSet::from([0]),
        };
        let mirror = [(volume.mirror(), volume.clusters(mirror_bytes))];
        let counted = (len / volume.layout.cluster) as u64;
        let bitmap_bytes = counted.div_ceil(8);
        let bitmap = [(Self::BITMAP, volume.clusters(bitmap_bytes as usize))];
        let space = counted * volume.layout.cluster as u64;
        for (number, name, stream, runs, size) in [
            (0, "$MFT", "", table.as_slice(), encoded_table),
            (1, "$MFTMirr", "", &mirror, mirror_bytes as u64),
            (6, "$Bitmap", "", &bitmap, bitmap_bytes),
            // None of its clusters is bad, so all of them are a hole here.
            (8, "$BadClus", "$Bad", &[(NTFS_HOLE, counted)], space),
        ] {
            let record = NtfsRecord::live(name).created_at(volume.layout.formatted);
            volume.set(number, record.stream(stream, runs, size));
        }
        volume
    }

    /// How many clusters `len` bytes take.
    fn clusters(&self, len: usize) -> u64 {
        len.div_ceil(self.layout.cluster) as u64
    }

    /// First cluster of `$MFTMirr`, which here is the last thing before the
    /// copy of the boot sector.
    fn mirror(&self) -> u64 {
        let clusters = (self.bytes.len() / self.layout.cluster) as u64;
        clusters - 1 - self.clusters(4 * self.layout.record)
    }

    fn at(&self, cluster: u64) -> usize {
        cluster as usize * self.layout.cluster
    }

    /// Where record `number` lies.
    #[must_use]
    pub fn offset_of(&self, number: u64) -> usize {
        let mut skip = number as usize * self.layout.record;
        for &(first, count) in &self.layout.table {
            let len = self.at(count);
            if skip < len {
                return self.at(first) + skip;
            }
            skip -= len;
        }
        panic!("the $MFT has no record {number}")
    }

    /// Makes `record` the one with this number.
    pub fn set(&mut self, number: u64, mut record: NtfsRecord) {
        for (first, count) in record.clusters_in_use() {
            self.used.extend(first..first + count);
        }
        record.cluster = self.layout.cluster;
        let raw = record.into_bytes(number, self.layout.record);
        let at = self.offset_of(number);
        self.bytes[at..at + raw.len()].copy_from_slice(&raw);
    }

    /// Puts `record` where the next one is free, and returns its number.
    pub fn add(&mut self, record: NtfsRecord) -> u64 {
        let number = self.next;
        self.next += 1;
        self.set(number, record);
        number
    }

    /// Writes `bytes` from `cluster` on, and returns the run they take.
    pub fn write(&mut self, cluster: u64, bytes: &[u8]) -> (u64, u64) {
        let at = self.at(cluster);
        self.bytes[at..at + bytes.len()].copy_from_slice(bytes);
        (cluster, self.clusters(bytes.len()))
    }

    /// Writes the content of `file` where it lies, and adds it to `record`.
    #[must_use]
    pub fn store_content(&mut self, record: NtfsRecord, file: &FilePlan) -> NtfsRecord {
        let mut content = file.content.as_slice();
        let mut runs = Vec::new();
        for &(at, len) in &file.parts {
            let (part, rest) = content.split_at(len);
            runs.push(self.write((at / self.layout.cluster) as u64, part));
            content = rest;
        }
        record.stream("", &runs, file.content.len() as u64)
    }

    /// The volume, with what depends on all of its files.
    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        let mut bitmap = vec![0; (self.bytes.len() / self.layout.cluster).div_ceil(8)];
        for &cluster in &self.used {
            bitmap[cluster as usize / 8] |= 1_u8 << (cluster % 8);
        }
        self.write(Self::BITMAP, &bitmap);
        // The mirror has the first four records.
        let table = (0..4).map(|number| self.offset_of(number));
        let table = table.flat_map(|at| self.bytes[at..at + self.layout.record].to_vec());
        let table: Vec<u8> = table.collect();
        self.write(self.mirror(), &table);

        // The copy lies behind the sectors that the volume counts.
        let sector = self.layout.sector;
        let boot = self.boot_sector();
        for at in [0, self.bytes.len() / sector * sector - sector] {
            self.bytes[at..at + SECTOR].copy_from_slice(&boot);
        }
        self.bytes
    }

    fn boot_sector(&self) -> Vec<u8> {
        /// A count in one byte: past 128, the power of two it is, below 256.
        fn count(value: usize) -> u8 {
            match value {
                0..=128 => value as u8,
                _ => (256 - value.ilog2()) as u8,
            }
        }
        let NtfsLayout {
            sector,
            cluster,
            record,
            ref table,
            ..
        } = self.layout;
        let mut boot = vec![0; SECTOR];
        boot[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
        boot[3..11].copy_from_slice(b"NTFS    ");
        put(&mut boot, 11, &(sector as u16).to_le_bytes());
        boot[13] = count(cluster / sector);
        let counted = (self.bytes.len() / sector - 1) as u64;
        put(&mut boot, 40, &counted.to_le_bytes());
        put(&mut boot, 48, &table[0].0.to_le_bytes());
        put(&mut boot, 56, &self.mirror().to_le_bytes());
        // A record smaller than a cluster is given in bytes, as a power of two.
        boot[64] = if record < cluster {
            (256 - record.ilog2()) as u8
        } else {
            (record / cluster) as u8
        };
        put(&mut boot, 510, &[0x55, 0xAA]);
        boot
    }
}

/// An NTFS volume of `len` bytes with one deleted file, in record
/// [`NTFS_FIRST_FILE`].
#[must_use]
pub fn ntfs_volume(len: usize, file: &FilePlan) -> Vec<u8> {
    let mut volume = NtfsVolume::new(len);
    let record = volume.store_content(NtfsRecord::deleted(&file.name), file);
    volume.add(record);
    volume.into_bytes()
}

/// A file record, put together attribute by attribute.
#[derive(Clone, Debug)]
pub struct NtfsRecord {
    /// Bit 0 for a file that exists, and bit 1 for a folder.
    flags: u16,
    /// How many files have had the record.
    sequence: u16,
    base: Option<u64>,
    sequence_at: usize,
    attributes: Vec<u8>,
    /// Where the last attribute begins.
    last: usize,
    runs: Vec<(u64, u64)>,
    /// Bytes of a cluster of the volume it is in.
    cluster: usize,
}

impl NtfsRecord {
    /// Where the name of the file is among the attributes: the value of the
    /// second, behind a first that has its times.
    const NAME: usize = 24 + 48 + 24;

    /// The record of a file that exists.
    #[must_use]
    pub fn live(name: &str) -> Self {
        Self {
            flags: 1,
            ..Self::deleted(name)
        }
    }

    /// The record of a deleted file. One with no name has lost it.
    #[must_use]
    pub fn deleted(name: &str) -> Self {
        let mut times = vec![0; 48];
        put(&mut times, 0, &NTFS_CREATED.to_le_bytes());
        put(&mut times, 8, &NTFS_WRITTEN.to_le_bytes());
        put(&mut times, 16, &NTFS_WRITTEN.to_le_bytes());
        let record = Self {
            base: None,
            ..Self::extension(0)
        };
        let record = record.attribute(0x10, &times);
        if name.is_empty() {
            return record;
        }
        record.attribute(0x30, &ntfs_file_name(name, NTFS_CREATED, 0))
    }

    /// The record of a deleted file that goes on with the one numbered `base`.
    #[must_use]
    pub fn extension(base: u64) -> Self {
        Self {
            flags: 0,
            sequence: 1,
            base: Some(base),
            sequence_at: 48,
            attributes: Vec::new(),
            last: 0,
            runs: Vec::new(),
            cluster: NTFS_CLUSTER,
        }
    }

    /// Makes `time` the one its file was made at.
    #[must_use]
    pub fn created_at(mut self, time: u64) -> Self {
        put(&mut self.attributes, 24, &time.to_le_bytes());
        self
    }

    /// Makes it the record of a folder.
    #[must_use]
    pub fn as_folder(mut self) -> Self {
        self.flags |= 2;
        put(&mut self.attributes, Self::NAME + 56, &NTFS_FOLDER);
        self
    }

    /// Puts its file in the folder that `reference` is of
    /// ([`ntfs_reference`]).
    #[must_use]
    pub fn in_folder(mut self, reference: u64) -> Self {
        put(&mut self.attributes, Self::NAME, &reference.to_le_bytes());
        self
    }

    /// Makes its file one that was made when `times` start, and changed for the
    /// last time when they end.
    #[must_use]
    pub fn with_times(mut self, times: Range<u64>) -> Self {
        for (at, time) in [(0, times.start), (16, times.end)] {
            put(&mut self.attributes, 24 + at, &time.to_le_bytes());
            let at = Self::NAME + 8 + at;
            put(&mut self.attributes, at, &time.to_le_bytes());
        }
        self
    }

    /// Makes `count` files have had the record, this one the last.
    #[must_use]
    pub fn with_sequence_number(mut self, sequence: u16) -> Self {
        self.sequence = sequence;
        self
    }

    /// The record as Linux writes it: with its update sequence where others
    /// have the number of the record.
    #[must_use]
    pub fn without_record_number(mut self) -> Self {
        self.sequence_at = 42;
        self
    }

    /// Makes the last stream added a compressed one, sixteen clusters at a time.
    #[must_use]
    pub fn compressed(mut self) -> Self {
        put(&mut self.attributes, self.last + 12, &1_u16.to_le_bytes());
        put(&mut self.attributes, self.last + 34, &4_u16.to_le_bytes());
        self
    }

    /// The clusters it holds while its file exists.
    fn clusters_in_use(&self) -> impl Iterator<Item = (u64, u64)> {
        let is_live = self.flags & 1 != 0;
        let runs = self.runs.iter().copied().filter(move |_| is_live);
        runs.filter(|&(first, _)| first != NTFS_HOLE)
    }

    /// Adds an attribute whose value the record itself holds.
    #[must_use]
    pub fn attribute(mut self, kind: u32, value: &[u8]) -> Self {
        let mut bytes = vec![0; 24 + value.len().next_multiple_of(8)];
        put(&mut bytes, 0, &kind.to_le_bytes());
        let len = bytes.len() as u32;
        put(&mut bytes, 4, &len.to_le_bytes());
        put(&mut bytes, 16, &(value.len() as u32).to_le_bytes());
        put(&mut bytes, 20, &24_u16.to_le_bytes());
        put(&mut bytes, 24, value);
        self.last = self.attributes.len();
        self.attributes.extend(bytes);
        self
    }

    /// Adds a stream of `size` bytes in `runs` of clusters. A file's content is
    /// the one with no name.
    #[must_use]
    pub fn stream(self, name: &str, runs: &[(u64, u64)], size: u64) -> Self {
        self.part(name, 0, runs, size, size)
    }

    /// Adds the part of a stream that begins with its cluster `first`. Only the
    /// one at zero says how large the stream is, and how much was written.
    #[must_use]
    pub fn part(
        mut self,
        name: &str,
        first: u64,
        runs: &[(u64, u64)],
        size: u64,
        written: u64,
    ) -> Self {
        let name = utf16(name);
        let runs_at = (64 + name.len()).next_multiple_of(8);
        let list = run_list(runs);
        let mut bytes = vec![0; (runs_at + list.len()).next_multiple_of(8)];
        put(&mut bytes, 0, &0x80_u32.to_le_bytes());
        let len = bytes.len() as u32;
        put(&mut bytes, 4, &len.to_le_bytes());
        bytes[8] = 1;
        bytes[9] = (name.len() / 2) as u8;
        put(&mut bytes, 10, &64_u16.to_le_bytes());
        put(&mut bytes, 16, &first.to_le_bytes());
        // One that has no cluster ends before it begins.
        let end = first + runs.iter().map(|(_, count)| count).sum::<u64>();
        put(&mut bytes, 24, &end.wrapping_sub(1).to_le_bytes());
        put(&mut bytes, 32, &(runs_at as u16).to_le_bytes());
        put(&mut bytes, 48, &size.to_le_bytes());
        put(&mut bytes, 56, &written.to_le_bytes());
        put(&mut bytes, 64, &name);
        put(&mut bytes, runs_at, &list);
        self.last = self.attributes.len();
        self.attributes.extend(bytes);
        self.runs.extend(runs);
        self
    }

    /// Adds an `$ATTRIBUTE_LIST`: which records hold the parts of a stream,
    /// each with the cluster it begins with.
    #[must_use]
    pub fn attribute_list(self, stream: &str, parts: &[(u64, u64)]) -> Self {
        let name = utf16(stream);
        let entry = |&(first, record): &(u64, u64)| {
            let mut entry = vec![0; (26 + name.len()).next_multiple_of(8)];
            put(&mut entry, 0, &0x80_u32.to_le_bytes());
            let len = entry.len() as u16;
            put(&mut entry, 4, &len.to_le_bytes());
            entry[6] = (name.len() / 2) as u8;
            entry[7] = 26;
            put(&mut entry, 8, &first.to_le_bytes());
            put(&mut entry, 16, &ntfs_reference(record, 1).to_le_bytes());
            put(&mut entry, 26, &name);
            entry
        };
        let list: Vec<u8> = parts.iter().flat_map(entry).collect();
        self.attribute(0x20, &list)
    }

    /// Says of each stream that begins here how many bytes were allocated to it,
    /// in this record and in others.
    fn update_allocated_sizes(&mut self) {
        let cluster = self.cluster as u64;
        let mut rest = self.attributes.as_mut_slice();
        while !rest.is_empty() {
            let field = |at: usize| u64::from_le_bytes(rest[at..at + 8].try_into().expect("eight"));
            let len = field(0) >> 32;
            if rest[8] == 1 && field(16) == 0 {
                let held = field(24).wrapping_add(1) * cluster;
                let allocated = field(48).next_multiple_of(cluster).max(held);
                put(rest, 40, &allocated.to_le_bytes());
            }
            rest = &mut rest[len as usize..];
        }
    }

    /// The record as number `number` of a table with records of `len` bytes.
    #[must_use]
    pub fn into_bytes(mut self, number: u64, len: usize) -> Vec<u8> {
        self.update_allocated_sizes();
        let mut raw = vec![0; len];
        let sectors = len / SECTOR;
        let sequence_at = self.sequence_at;
        let attributes_at = (sequence_at + 2 * (sectors + 1)).next_multiple_of(8);
        let end = attributes_at + self.attributes.len();
        put(&mut raw, 0, b"FILE");
        put(&mut raw, 4, &(sequence_at as u16).to_le_bytes());
        put(&mut raw, 6, &(sectors as u16 + 1).to_le_bytes());
        put(&mut raw, 16, &self.sequence.to_le_bytes());
        put(&mut raw, 20, &(attributes_at as u16).to_le_bytes());
        put(&mut raw, 22, &self.flags.to_le_bytes());
        put(&mut raw, 24, &(end as u32 + 8).to_le_bytes());
        put(&mut raw, 28, &(len as u32).to_le_bytes());
        let base = self.base.map_or(0, |base| ntfs_reference(base, 1));
        put(&mut raw, 32, &base.to_le_bytes());
        if sequence_at > 44 {
            put(&mut raw, 44, &(number as u32).to_le_bytes());
        }
        put(&mut raw, attributes_at, &self.attributes);
        put(&mut raw, end, &u32::MAX.to_le_bytes());
        apply_update_sequence(&mut raw);
        raw
    }
}

/// A reference to a record: its number, and in the top bits how many files it
/// has had.
#[must_use]
pub const fn ntfs_reference(number: u64, sequence: u16) -> u64 {
    number | (sequence as u64) << 48
}

/// The attribute of a folder in a [`ntfs_file_name`].
const NTFS_FOLDER: [u8; 4] = 0x1000_0000_u32.to_le_bytes();

/// The value of a `$FILE_NAME` attribute, which directory indexes copy. It is
/// that of a file in the root.
#[must_use]
pub fn ntfs_file_name(name: &str, created: u64, size: u64) -> Vec<u8> {
    let units = utf16(name);
    let mut value = vec![0; 66];
    put(&mut value, 0, &ntfs_reference(5, 1).to_le_bytes());
    put(&mut value, 8, &created.to_le_bytes());
    put(&mut value, 16, &NTFS_WRITTEN.to_le_bytes());
    put(&mut value, 48, &size.to_le_bytes());
    value[64] = (units.len() / 2) as u8;
    value[65] = 1;
    value.extend(units);
    value
}

/// The same of a folder that is in the one that `reference` is of
/// ([`ntfs_reference`]), was made when `times` start and changed for the last
/// time when they end.
#[must_use]
pub fn ntfs_folder_name(reference: u64, name: &str, times: Range<u64>) -> Vec<u8> {
    let mut value = ntfs_file_name(name, times.start, 0);
    put(&mut value, 0, &reference.to_le_bytes());
    put(&mut value, 24, &times.end.to_le_bytes());
    put(&mut value, 56, &NTFS_FOLDER);
    value
}

/// Stamps the update sequence of a file record or an index buffer: the last two
/// bytes of each sector move into the array that its header gives the place of.
fn apply_update_sequence(raw: &mut [u8]) {
    let field = |raw: &[u8], at: usize| usize::from(u16::from_le_bytes([raw[at], raw[at + 1]]));
    let (array_at, entries) = (field(raw, 4), field(raw, 6));
    raw[array_at] = 1;
    for sector in 1..entries {
        let end = sector * SECTOR;
        raw.copy_within(end - 2..end, array_at + 2 * sector);
        put(raw, end - 2, &1_u16.to_le_bytes());
    }
}

/// Encodes a run list of (first cluster, count) pairs.
#[must_use]
pub fn run_list(runs: &[(u64, u64)]) -> Vec<u8> {
    let mut list = Vec::new();
    let mut previous = 0;
    // Every number has a bit more than it needs, for its sign.
    let signed = |value: i64| {
        let bits = 65 - value.unsigned_abs().leading_zeros();
        value.to_le_bytes()[..bits.div_ceil(8) as usize].to_vec()
    };
    for &(first, count) in runs {
        let count = signed(count.cast_signed());
        let mut distance = Vec::new();
        if first != NTFS_HOLE {
            distance = signed(first.cast_signed() - previous);
            previous = first.cast_signed();
        }
        list.push((distance.len() << 4 | count.len()) as u8);
        list.extend(count);
        list.extend(distance);
    }
    list.push(0);
    list
}

/// A directory index buffer with an entry for each record and [`ntfs_file_name`]
/// given, from which those of the `removed` records were taken in that order.
///
/// An entry is taken out by moving those behind it over it, the mark of the end
/// among them. So older copies follow the list, and the first of them has lost
/// its header to that mark.
#[must_use]
pub fn ntfs_index_buffer(entries: &[(u64, Vec<u8>)], removed: &[u64]) -> Vec<u8> {
    const HEADER: usize = 0x18;
    const FIRST: usize = 0x40;
    const END: usize = 16;

    let mut buffer = vec![0; 4096];
    let mut end = FIRST;
    let mut places = Vec::new();
    for (record, key) in entries {
        let len = (16 + key.len()).next_multiple_of(8);
        put(&mut buffer, end, &ntfs_reference(*record, 1).to_le_bytes());
        put(&mut buffer, end + 8, &(len as u16).to_le_bytes());
        put(&mut buffer, end + 10, &(key.len() as u16).to_le_bytes());
        put(&mut buffer, end + 16, key);
        places.push((*record, len));
        end += len;
    }
    put(&mut buffer, end + 8, &(END as u16).to_le_bytes());
    buffer[end + 12] = 2;
    for record in removed {
        let at = places.iter().position(|(listed, _)| listed == record);
        let at = at.unwrap_or_else(|| panic!("no entry for record {record}"));
        let before: usize = places[..at].iter().map(|&(_, len)| len).sum();
        let (_, len) = places.remove(at);
        buffer.copy_within(FIRST + before + len..end + END, FIRST + before);
        end -= len;
    }

    put(&mut buffer, 0, b"INDX");
    put(&mut buffer, 4, &40_u16.to_le_bytes());
    put(&mut buffer, 6, &9_u16.to_le_bytes());
    put(
        &mut buffer,
        HEADER,
        &((FIRST - HEADER) as u32).to_le_bytes(),
    );
    let used = (end + END - HEADER) as u32;
    put(&mut buffer, HEADER + 4, &used.to_le_bytes());
    apply_update_sequence(&mut buffer);
    buffer
}

/// The entry of a change journal that says that a file of the root was deleted at
/// `time`.
#[must_use]
pub fn usn_deletion(name: &str, record: u64, time: u64) -> Vec<u8> {
    let name = utf16(name);
    let mut entry = vec![0; (60 + name.len()).next_multiple_of(8)];
    let len = entry.len() as u32;
    put(&mut entry, 0, &len.to_le_bytes());
    put(&mut entry, 4, &2_u16.to_le_bytes());
    put(&mut entry, 8, &ntfs_reference(record, 1).to_le_bytes());
    put(&mut entry, 16, &ntfs_reference(5, 1).to_le_bytes());
    put(&mut entry, 32, &time.to_le_bytes());
    put(&mut entry, 40, &0x8000_0200_u32.to_le_bytes());
    put(&mut entry, 56, &(name.len() as u16).to_le_bytes());
    put(&mut entry, 58, &60_u16.to_le_bytes());
    put(&mut entry, 60, &name);
    entry
}

// ext4

/// Bytes per block in ext4 fixtures.
pub const EXT4_BLOCK: usize = 1024;

/// Bytes per inode in ext4 fixtures.
const EXT4_INODE_BYTES: usize = 256;

/// Inodes per group in ext4 fixtures.
const EXT4_INODES_PER_GROUP: u32 = 16;

/// Blocks per group in ext4 fixtures. The first block is in no group.
pub const EXT4_BLOCKS_PER_GROUP: usize = 8192;

/// First block of the inode table in ext4 fixtures.
const EXT4_INODE_TABLE: usize = 3;

/// Number of the deleted file's inode in ext4 fixtures.
pub const EXT4_DELETED_FILE: usize = 12;

/// First block of the journal in ext4 fixtures. Its superblock lies here, the
/// log after it.
pub const EXT4_JOURNAL: usize = 8;

/// Blocks of the journal in ext4 fixtures.
pub const EXT4_JOURNAL_BLOCKS: usize = 11;

/// The block that holds the extents of a file in more than four parts in ext4
/// fixtures.
pub const EXT4_EXTENT_LEAF: usize = 19;

/// The block that [`mark_ext4_blocks_used`] writes its bitmap to, and the one behind it,
/// which has the bitmap of the inodes. The fixtures mark none of these.
pub const EXT4_BLOCK_BITMAP: usize = 40;
const EXT4_INODE_BITMAP: usize = EXT4_BLOCK_BITMAP + 1;

/// Where ext4 fixtures hold the inode of the deleted file: as it is today, and
/// as the transaction that wrote the file and the one that deleted it left it.
pub const EXT4_DELETED_FILE_AT: usize = ext4_inode_at(EXT4_DELETED_FILE);
pub const EXT4_JOURNALED_CREATION_AT: usize = ext4_copied_at(EXT4_JOURNAL + 2);
pub const EXT4_JOURNALED_DELETION_AT: usize = ext4_copied_at(EXT4_JOURNAL + 6);

/// Where the table of an ext4 fixture holds inode `number`.
const fn ext4_inode_at(number: usize) -> usize {
    EXT4_INODE_TABLE * EXT4_BLOCK + (number - 1) * EXT4_INODE_BYTES
}

/// Where a copy in `block` of the file's part of the table holds the file.
const fn ext4_copied_at(block: usize) -> usize {
    block * EXT4_BLOCK + EXT4_DELETED_FILE_AT % EXT4_BLOCK
}

/// An ext4 volume of `len` bytes where `file` was written and then deleted,
/// with the journal `mke2fs` makes today.
#[must_use]
pub fn ext4_volume(len: usize, file: &FilePlan) -> Vec<u8> {
    ext4_volume_with_journal(len, file, JBD2_FEATURES)
}

/// An ext4 volume of `len` bytes where one transaction wrote `file` and the
/// next deleted it, with a journal of these incompatible `features`.
///
/// The inode in the table is free and says nothing of the file. What it said is
/// in the journal, where each transaction left copies of what it changed: the
/// block of the table, the root directory and, for a file in more than four
/// parts, the block its extents are in.
#[must_use]
pub fn ext4_volume_with_journal(len: usize, file: &FilePlan, features: u32) -> Vec<u8> {
    let parts: Vec<(usize, usize)> = file
        .parts
        .iter()
        .map(|&(offset, len)| (offset / EXT4_BLOCK, len.div_ceil(EXT4_BLOCK)))
        .collect();
    // An inode has room for four extents, or for the block that holds more.
    let in_leaf = parts.len() > 4;
    let extents = ext4_extent_node(&parts);
    let index = ext4_index_node(EXT4_EXTENT_LEAF);
    let tree = if in_leaf { &index } else { &extents };
    let written = ext4_inode(EXT4_REGULAR, 1, file.content.len(), tree);
    let mut deleted = ext4_inode(EXT4_REGULAR, 0, 0, &ext4_extent_node(&[]));
    for changed_at in [12, 20] {
        deleted[changed_at..][..4].copy_from_slice(&1_700_000_000_u32.to_le_bytes());
    }

    let mut entries = vec![(EXT4_ROOT, "."), (EXT4_ROOT, ".."), (11, "lost+found")];
    let without_file = ext4_directory(&entries, |_| false);
    entries.push((EXT4_DELETED_FILE, &file.name));
    let with_file = ext4_directory(&entries, |_| false);

    let block_with = |at: usize, bytes: &[u8]| Image::new(EXT4_BLOCK).with(at, bytes).into_bytes();
    let table = EXT4_DELETED_FILE_AT / EXT4_BLOCK;
    let in_table = |inode: &[u8]| (table, block_with(EXT4_DELETED_FILE_AT % EXT4_BLOCK, inode));
    let mut wrote = vec![in_table(&written), (EXT4_ROOT_BLOCK, with_file)];
    if in_leaf {
        wrote.push((EXT4_EXTENT_LEAF, block_with(0, &extents)));
    }
    let erased = vec![in_table(&deleted), (EXT4_ROOT_BLOCK, without_file)];

    let mut volume = Ext4Volume::new(len);
    volume.set(EXT4_DELETED_FILE, &deleted);
    let journal = jbd2_journal(features, &[wrote, erased]);
    put(&mut volume.bytes, EXT4_JOURNAL * EXT4_BLOCK, &journal);
    if in_leaf {
        put(&mut volume.bytes, EXT4_EXTENT_LEAF * EXT4_BLOCK, &extents);
    }
    let data = volume.into_bytes();
    file.place(Image { data }).into_bytes()
}

/// Makes `used` the blocks in use in the first group of `image`, an ext4
/// fixture.
///
/// They are marked in the bitmap of the group. Its descriptor says where that
/// is and how many blocks are free.
pub fn mark_ext4_blocks_used(image: &mut [u8], used: &[Range<usize>]) {
    let used = used.iter().cloned().flatten().collect();
    let (bitmap, free) = ext4_bitmap(0, image.len() / EXT4_BLOCK, &used);
    put(image, EXT4_BLOCK_BITMAP * EXT4_BLOCK, &bitmap);
    let descriptor = 2 * EXT4_BLOCK;
    put(image, descriptor, &(EXT4_BLOCK_BITMAP as u32).to_le_bytes());
    put(image, descriptor + 12, &free.to_le_bytes());
}

/// The bitmap of the blocks of `group` in a volume of `blocks`, of which these
/// are `used`, and how many are free.
fn ext4_bitmap(group: usize, blocks: usize, used: &BTreeSet<usize>) -> (Vec<u8>, u16) {
    let mut bitmap = vec![0_u8; EXT4_BLOCK];
    let mut free = 0;
    for bit in 0..EXT4_BLOCKS_PER_GROUP {
        // The first group begins with block 1. What would lie past the end of
        // the volume is marked as well.
        let block = group * EXT4_BLOCKS_PER_GROUP + bit + 1;
        if block >= blocks || used.contains(&block) {
            bitmap[bit / 8] |= 1 << (bit % 8);
        } else {
            free += 1;
        }
    }
    (bitmap, free)
}

/// Number of the root directory of an ext4 volume, and its block in the
/// fixtures.
pub const EXT4_ROOT: usize = 2;
const EXT4_ROOT_BLOCK: usize = 7;

/// The mode of a file that everyone may read.
const EXT4_REGULAR: u16 = 0o100_644;

/// What a journal has today: revocations, block numbers of 64 bits, and
/// checksums of version 3.
const JBD2_FEATURES: u32 = 0x13;

/// First offset the content of a file of an [`Ext4Volume`] may have, and how
/// much at the beginning of each further group it may not have either.
pub const EXT4_DATA_AT: usize = 64 * EXT4_BLOCK;

/// An ext4 volume with files that exist, and nothing in its journal.
#[derive(Clone, Debug)]
pub struct Ext4Volume {
    bytes: Vec<u8>,
    /// The numbers and the blocks that something has.
    used_inodes: BTreeSet<usize>,
    used_blocks: BTreeSet<usize>,
    /// Every directory, with its block and what it lists.
    folders: BTreeMap<usize, (usize, Vec<(usize, String)>)>,
}

impl Ext4Volume {
    /// Block of a group, counted from its first, that its inode table begins
    /// with.
    const TABLE: usize = EXT4_INODE_TABLE - 1;

    /// Blocks of the inode table of one group.
    const TABLE_BLOCKS: usize = EXT4_INODES_PER_GROUP as usize * EXT4_INODE_BYTES / EXT4_BLOCK;

    /// A volume of `len` bytes, without files.
    #[must_use]
    pub fn new(len: usize) -> Self {
        let mut volume = Self {
            bytes: vec![0; len],
            // Those that the system keeps for itself.
            used_inodes: (1..11).collect(),
            used_blocks: BTreeSet::from([0]),
            folders: BTreeMap::new(),
        };
        for group in 0..volume.group_count() {
            let first = group * EXT4_BLOCKS_PER_GROUP + 1;
            // Copies of the superblock and of the descriptors, and the table.
            volume
                .used_blocks
                .extend(first..first + Self::TABLE + Self::TABLE_BLOCKS);
            let bitmaps = [EXT4_BLOCK_BITMAP, EXT4_INODE_BITMAP];
            let bitmaps = bitmaps.map(|block| group * EXT4_BLOCKS_PER_GROUP + block);
            volume.used_blocks.extend(bitmaps);
        }
        volume.create_folder(EXT4_ROOT, EXT4_ROOT, EXT4_ROOT_BLOCK);
        volume.folder_in_group(0, EXT4_ROOT, "lost+found");

        let journal = EXT4_JOURNAL..EXT4_JOURNAL + EXT4_JOURNAL_BLOCKS;
        let inode = ext4_inode(
            0o100_600,
            1,
            journal.len() * EXT4_BLOCK,
            &ext4_journal_tree(),
        );
        volume.set(8, &inode);
        let log = jbd2_journal(JBD2_FEATURES, &[]);
        put(&mut volume.bytes, EXT4_JOURNAL * EXT4_BLOCK, &log);
        volume.used_blocks.extend(journal);
        volume
    }

    fn block_count(&self) -> usize {
        self.bytes.len() / EXT4_BLOCK
    }

    fn group_count(&self) -> usize {
        (self.block_count() - 1).div_ceil(EXT4_BLOCKS_PER_GROUP)
    }

    /// Where the table holds inode `number`.
    #[must_use]
    pub fn offset_of(&self, number: usize) -> usize {
        let per_group = EXT4_INODES_PER_GROUP as usize;
        let (group, index) = ((number - 1) / per_group, (number - 1) % per_group);
        assert!(
            group < self.group_count(),
            "the volume has no inode {number}"
        );
        let table = group * EXT4_BLOCKS_PER_GROUP + EXT4_INODE_TABLE;
        table * EXT4_BLOCK + index * EXT4_INODE_BYTES
    }

    fn set(&mut self, number: usize, inode: &[u8]) {
        let at = self.offset_of(number);
        put(&mut self.bytes, at, inode);
    }

    /// Takes the first number of `group` that is free, or of one behind it.
    fn allocate_inode(&mut self, group: usize) -> usize {
        let per_group = EXT4_INODES_PER_GROUP as usize;
        let mut numbers = group * per_group + 1..=self.group_count() * per_group;
        let free = numbers.find(|number| !self.used_inodes.contains(number));
        let number = free.expect("a free inode");
        self.used_inodes.insert(number);
        number
    }

    /// Takes the first block of `group` that is free in front of the content.
    fn allocate_block(&mut self, group: usize) -> usize {
        let first = group * EXT4_BLOCKS_PER_GROUP;
        let mut front = first + EXT4_INODE_BITMAP..first + EXT4_DATA_AT / EXT4_BLOCK;
        let free = front.find(|block| !self.used_blocks.contains(block));
        let block = free.expect("a free block");
        self.used_blocks.insert(block);
        block
    }

    fn create_folder(&mut self, number: usize, parent: usize, block: usize) {
        self.used_blocks.insert(block);
        let listed = vec![(number, ".".to_owned()), (parent, "..".to_owned())];
        self.folders.insert(number, (block, listed));
        let tree = ext4_extent_node(&[(block, 1)]);
        self.set(number, &ext4_inode(0o040_755, 2, EXT4_BLOCK, &tree));
    }

    fn add_directory_entry(&mut self, folder: usize, number: usize, name: &str) {
        let (_, listed) = self.folders.get_mut(&folder).expect("a folder");
        listed.push((number, name.to_owned()));
    }

    /// Adds a folder to another, and returns its number. It lies in the last
    /// group: Linux spreads the folders over all of them.
    pub fn folder(&mut self, parent: usize, name: &str) -> usize {
        self.folder_in_group(self.group_count() - 1, parent, name)
    }

    fn folder_in_group(&mut self, group: usize, parent: usize, name: &str) -> usize {
        let (number, block) = (self.allocate_inode(group), self.allocate_block(group));
        self.create_folder(number, parent, block);
        self.add_directory_entry(parent, number, name);
        number
    }

    /// Writes the content of `plan` where it says, as a file in `folder`, and
    /// returns its number.
    pub fn add(&mut self, folder: usize, plan: &FilePlan) -> usize {
        let mut content = plan.content.as_slice();
        let mut parts = Vec::new();
        for &(at, len) in &plan.parts {
            let (part, rest) = content.split_at(len);
            put(&mut self.bytes, at, part);
            content = rest;
            let (first, count) = (at / EXT4_BLOCK, len.div_ceil(EXT4_BLOCK));
            self.used_blocks.extend(first..first + count);
            parts.push((first, count));
        }
        let mut tree = ext4_extent_node(&parts);
        // An inode has room for four extents, or for the block that holds more.
        if parts.len() > 4 {
            let leaf = self.allocate_block(0);
            put(&mut self.bytes, leaf * EXT4_BLOCK, &tree);
            tree = ext4_index_node(leaf);
        }
        let number = self.allocate_inode(0);
        self.set(
            number,
            &ext4_inode(EXT4_REGULAR, 1, plan.content.len(), &tree),
        );
        self.add_directory_entry(folder, number, &plan.name);
        number
    }

    /// The volume, with what depends on all of its files.
    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        for (block, listed) in self.folders.values() {
            let listed: Vec<_> = listed
                .iter()
                .map(|(at, name)| (*at, name.as_str()))
                .collect();
            let is_folder = |number| self.folders.contains_key(&number);
            put(
                &mut self.bytes,
                block * EXT4_BLOCK,
                &ext4_directory(&listed, is_folder),
            );
        }
        let mut descriptors = vec![0; EXT4_BLOCK];
        for (group, descriptor) in descriptors
            .chunks_mut(64)
            .take(self.group_count())
            .enumerate()
        {
            let first = group * EXT4_BLOCKS_PER_GROUP;
            let (bitmap, free) = ext4_bitmap(group, self.block_count(), &self.used_blocks);
            put(
                &mut self.bytes,
                (first + EXT4_BLOCK_BITMAP) * EXT4_BLOCK,
                &bitmap,
            );
            let places = [EXT4_BLOCK_BITMAP, EXT4_INODE_BITMAP, EXT4_INODE_TABLE];
            for (at, block) in (0..).step_by(4).zip(places) {
                put(descriptor, at, &((first + block) as u32).to_le_bytes());
            }
            put(descriptor, 12, &free.to_le_bytes());
        }
        // Groups 1, 3, 5, 7 and the powers of the last three have a copy.
        let mut superblock = ext4_superblock(self.block_count());
        let groups = self.group_count();
        for group in [0, 1, 3, 5, 7].into_iter().filter(|&group| group < groups) {
            superblock[90] = group as u8;
            let at = (group * EXT4_BLOCKS_PER_GROUP + 1) * EXT4_BLOCK;
            put(&mut self.bytes, at, &superblock);
            put(&mut self.bytes, at + EXT4_BLOCK, &descriptors);
        }
        self.bytes
    }
}

/// The extent tree of the journal, which its inode has and the superblock
/// repeats.
fn ext4_journal_tree() -> Vec<u8> {
    ext4_extent_node(&[(EXT4_JOURNAL, EXT4_JOURNAL_BLOCKS)])
}

/// When the volumes of ext4 fixtures were formatted, in Unix seconds.
pub const EXT4_FORMATTED: u32 = 1_590_000_000;

/// An ext4 superblock describing a `blocks`-block filesystem.
#[must_use]
pub fn ext4_superblock(blocks: usize) -> Vec<u8> {
    let blocks = u32::try_from(blocks).unwrap_or(u32::MAX);
    let mut sb = vec![0_u8; EXT4_BLOCK];
    // These agree with each other as `mke2fs` writes them, or the anchor would
    // be refused.
    let groups = (blocks - 1).div_ceil(EXT4_BLOCKS_PER_GROUP as u32);
    sb[0..4].copy_from_slice(&(groups * EXT4_INODES_PER_GROUP).to_le_bytes());
    sb[4..8].copy_from_slice(&blocks.to_le_bytes());
    sb[20..24].copy_from_slice(&1_u32.to_le_bytes()); // first data block: 1 KiB blocks
    sb[24..28].copy_from_slice(&0_u32.to_le_bytes()); // log block size: 1 KiB
    sb[32..36].copy_from_slice(&(EXT4_BLOCKS_PER_GROUP as u32).to_le_bytes());
    sb[40..44].copy_from_slice(&EXT4_INODES_PER_GROUP.to_le_bytes());
    sb[56..58].copy_from_slice(&0xEF53_u16.to_le_bytes());
    sb[88..90].copy_from_slice(&(EXT4_INODE_BYTES as u16).to_le_bytes());
    sb[96..100].copy_from_slice(&0x80_u32.to_le_bytes()); // counts of 64 bits
    sb[224..228].copy_from_slice(&8_u32.to_le_bytes()); // journal inode
    sb[254..256].copy_from_slice(&64_u16.to_le_bytes()); // bytes per descriptor
    sb[264..268].copy_from_slice(&EXT4_FORMATTED.to_le_bytes());
    let journal = ext4_journal_tree();
    sb[268..268 + journal.len()].copy_from_slice(&journal);
    let journal_bytes = (EXT4_JOURNAL_BLOCKS * EXT4_BLOCK) as u32;
    sb[332..336].copy_from_slice(&journal_bytes.to_le_bytes());
    sb
}

/// An inode with the root `tree` of an extent tree, made in 2020, written in
/// 2022 and renamed later that year.
fn ext4_inode(mode: u16, links: u16, size: usize, tree: &[u8]) -> Vec<u8> {
    let mut inode = vec![0_u8; EXT4_INODE_BYTES];
    inode[0..2].copy_from_slice(&mode.to_le_bytes());
    inode[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    inode[12..16].copy_from_slice(&1_660_000_000_u32.to_le_bytes()); // last change
    inode[16..20].copy_from_slice(&1_650_000_000_u32.to_le_bytes()); // last write
    inode[26..28].copy_from_slice(&links.to_le_bytes());
    inode[40..40 + tree.len()].copy_from_slice(tree);
    inode[100..104].copy_from_slice(&0x5EED_0001_u32.to_le_bytes()); // generation
    inode[128..130].copy_from_slice(&32_u16.to_le_bytes()); // bytes used past 128
    inode[144..148].copy_from_slice(&1_600_000_000_u32.to_le_bytes()); // creation
    inode
}

/// A node at the bottom of an extent tree: the `parts` of a file, each its first
/// block on the volume and how many there are.
fn ext4_extent_node(parts: &[(usize, usize)]) -> Vec<u8> {
    let mut node = ext4_node_header(parts.len(), 0);
    let mut file_block = 0;
    for &(block, count) in parts {
        node.extend((file_block as u32).to_le_bytes());
        node.extend((count as u16).to_le_bytes());
        node.extend([0; 2]); // high half of the block
        node.extend((block as u32).to_le_bytes());
        file_block += count;
    }
    node
}

/// A node one level above the bottom whose only entry is the node in `block`.
fn ext4_index_node(block: usize) -> Vec<u8> {
    let mut node = ext4_node_header(1, 1);
    node.extend([0; 4]); // the first block of the file below it
    node.extend((block as u32).to_le_bytes());
    node.extend([0; 4]); // high half of the block, and two bytes unused
    node
}

fn ext4_node_header(entries: usize, depth: u16) -> Vec<u8> {
    let fields = [0xF30A, entries as u16, entries.max(4) as u16, depth, 0, 0];
    fields
        .iter()
        .flat_map(|field| field.to_le_bytes())
        .collect()
}

/// A directory block of these `entries`, each an inode and its name, and the
/// checksum that ends it. `is_folder` says which inodes are those of folders.
#[must_use]
pub fn ext4_directory(entries: &[(usize, &str)], is_folder: impl Fn(usize) -> bool) -> Vec<u8> {
    const TAIL_BYTES: usize = 12;
    let mut block = Vec::with_capacity(EXT4_BLOCK);
    for (index, (inode, name)) in entries.iter().enumerate() {
        // The last entry has the rest of the block.
        let len = if index + 1 == entries.len() {
            EXT4_BLOCK - TAIL_BYTES - block.len()
        } else {
            (8 + name.len()).next_multiple_of(4)
        };
        let next = block.len() + len;
        block.extend((*inode as u32).to_le_bytes());
        block.extend((len as u16).to_le_bytes());
        let is_folder = matches!(*name, "." | "..") || is_folder(*inode);
        block.extend([name.len() as u8, 1 + u8::from(is_folder)]);
        block.extend(name.as_bytes());
        block.resize(next, 0);
    }
    block.extend([0, 0, 0, 0, TAIL_BYTES as u8, 0, 0, 0xDE, 0, 0, 0, 0]);
    block
}

/// A journal of these incompatible `features` and the `transactions` it holds,
/// each the blocks it changed: where they belong, and what they held then.
fn jbd2_journal(features: u32, transactions: &[Vec<(usize, Vec<u8>)>]) -> Vec<u8> {
    let own_block = |kind: u32, transaction: u32| {
        let mut block = vec![0_u8; EXT4_BLOCK];
        put_be(&mut block, 0, 0xC03B_3998);
        put_be(&mut block, 4, kind);
        put_be(&mut block, 8, transaction);
        block
    };
    let mut superblock = own_block(4, 0);
    put_be(&mut superblock, 12, EXT4_BLOCK as u32);
    put_be(&mut superblock, 16, EXT4_JOURNAL_BLOCKS as u32);
    put_be(&mut superblock, 20, 1); // where the log begins
    put_be(&mut superblock, 24, transactions.len() as u32 + 1); // the next transaction
    put_be(&mut superblock, 28, 0); // nothing to replay
    put_be(&mut superblock, 40, features);

    let (wide, v2, v3) = (features & 2 != 0, features & 8 != 0, features & 0x10 != 0);
    let tag_bytes = match (v3, v2, wide) {
        (true, ..) => 16,
        (_, true, true) => 14,
        (_, true, false) => 10,
        (_, false, true) => 12,
        (_, false, false) => 8,
    };
    // In version 2, half a checksum shares the word of the flags.
    let checksum = if v2 && !v3 { 0xFEED_0000 } else { 0 };

    let mut journal = superblock;
    for (transaction, changed) in (1..).zip(transactions) {
        let mut descriptor = own_block(1, transaction);
        let mut at = 12;
        for (index, (block, _)) in changed.iter().enumerate() {
            // The identity of the journal follows the first tag, and 2 says of
            // the others that they have none. 8 marks the last.
            let first = index == 0;
            let last = index + 1 == changed.len();
            let flags = u32::from(!first) * 2 + u32::from(last) * 8;
            put_be(&mut descriptor, at, *block as u32);
            put_be(&mut descriptor, at + 4, checksum | flags);
            at += tag_bytes + if first { 16 } else { 0 };
        }
        journal.extend(descriptor);
        journal.extend(changed.iter().flat_map(|(_, copy)| copy));
        journal.extend(own_block(2, transaction));
    }
    journal
}

fn put_be(block: &mut [u8], at: usize, value: u32) {
    block[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

// FAT / exFAT

/// Bytes per cluster in most FAT fixtures.
pub const FAT_CLUSTER: usize = 4096;

/// Where the allocation table of a [`FatVolume`] begins, by family.
pub const FAT32_TABLE_AT: usize = 32 * SECTOR;
pub const EXFAT_TABLE_AT: usize = 24 * SECTOR;

/// Where that of FAT12 and FAT16 begins, and how many entries their root has
/// room for.
const FAT16_TABLE_AT: usize = SECTOR;
const FAT16_ROOT_ENTRIES: usize = 512;

/// A FAT or exFAT volume that a test writes to and deletes from.
///
/// Both happen as Linux does it. What is written takes the first clusters that
/// are free. What is deleted leaves its entries behind, marked, and in exFAT
/// its chain in the table as well.
#[derive(Clone, Debug)]
pub struct FatVolume {
    kind: FsKind,
    image: Vec<u8>,
    cluster_bytes: usize,
    /// Where cluster 2 begins.
    data_at: usize,
    /// The allocation table, and whether each cluster is in use.
    table: Vec<u32>,
    used: Vec<bool>,
    /// The root first.
    folders: Vec<FatFolder>,
}

/// A folder in a [`FatVolume`].
#[derive(Clone, Debug, Default)]
struct FatFolder {
    /// None for the root of FAT12 and FAT16, which lies before the first one.
    clusters: Vec<u32>,
    /// How many entries it has.
    count: usize,
    /// Where the entries lie that lead to it.
    entries: Vec<usize>,
}

/// A file in a [`FatVolume`].
#[derive(Clone, Debug)]
pub struct FatFile {
    /// Its name and content, and where that came to lie.
    pub plan: FilePlan,
    /// Where each of its directory entries lies in the image. The last is the
    /// one of FAT that is no part of the long name, and the first the one that
    /// heads a set of exFAT.
    pub entries: Vec<usize>,
    clusters: Vec<u32>,
}

impl FatVolume {
    /// The folder every volume has.
    pub const ROOT: usize = 0;

    /// An empty FAT12 volume of `len` bytes, or a FAT16 one when it has 4,085
    /// clusters or more.
    #[must_use]
    pub fn fat16(len: usize, cluster_bytes: usize) -> Self {
        let kind = |clusters| match clusters {
            ..4085 => FsKind::Fat12,
            _ => FsKind::Fat16,
        };
        let volume = Self::empty(kind(len / cluster_bytes), len, cluster_bytes);
        assert_eq!(volume.kind, kind(volume.table.len() - 2), "near the limit");
        volume
    }

    /// An empty FAT32 volume of `len` bytes.
    #[must_use]
    pub fn fat32(len: usize, cluster_bytes: usize) -> Self {
        Self::empty(FsKind::Fat32, len, cluster_bytes)
    }

    /// An empty exFAT volume of `len` bytes.
    #[must_use]
    pub fn exfat(len: usize, cluster_bytes: usize) -> Self {
        Self::empty(FsKind::ExFat, len, cluster_bytes)
    }

    fn empty(kind: FsKind, len: usize, cluster_bytes: usize) -> Self {
        // Entries for more clusters than there will be.
        let table = ((len / cluster_bytes + 2) * Self::link_bits(kind)).div_ceil(8);
        let table = table.next_multiple_of(SECTOR);
        let tables_end = match kind {
            FsKind::ExFat => EXFAT_TABLE_AT + table,
            FsKind::Fat32 => FAT32_TABLE_AT + 2 * table,
            _ => FAT16_TABLE_AT + 2 * table,
        };
        let has_root_area = matches!(kind, FsKind::Fat12 | FsKind::Fat16);
        let root_area = if has_root_area {
            FAT16_ROOT_ENTRIES * 32
        } else {
            0
        };
        let data_at = tables_end + root_area;
        let clusters = (len - data_at) / cluster_bytes;
        let mut volume = Self {
            kind,
            image: vec![0; len],
            cluster_bytes,
            data_at,
            table: vec![0; clusters + 2],
            used: vec![false; clusters + 2],
            folders: Vec::new(),
        };
        let end = volume.end_of_chain();
        volume.table[..2].copy_from_slice(&[end - 7, end]);
        volume.used[..2].fill(true);
        // exFAT has a bitmap of the clusters in use, which comes first here.
        let bitmap = clusters.div_ceil(8);
        let held = volume.allocate(if kind == FsKind::ExFat {
            bitmap.div_ceil(cluster_bytes)
        } else {
            0
        });
        volume.link_clusters(&held);
        let root = volume.allocate(usize::from(!has_root_area));
        volume.link_clusters(&root);
        volume.folders.push(FatFolder {
            clusters: root,
            ..FatFolder::default()
        });
        if let Some(first) = held.first() {
            let mut entry = [0_u8; 32];
            entry[0] = 0x81;
            entry[20..24].copy_from_slice(&first.to_le_bytes());
            entry[24..32].copy_from_slice(&(bitmap as u64).to_le_bytes());
            volume.append_entries(Self::ROOT, &[entry]);
        }
        volume
    }

    /// Bits of an entry of the allocation table.
    const fn link_bits(kind: FsKind) -> usize {
        match kind {
            FsKind::Fat12 => 12,
            FsKind::Fat16 => 16,
            _ => 32,
        }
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

    /// Where `cluster` begins in the image.
    fn at(&self, cluster: u32) -> usize {
        self.data_at + (cluster as usize - 2) * self.cluster_bytes
    }

    fn allocate(&mut self, count: usize) -> Vec<u32> {
        let free = (0..self.used.len()).filter(|&cluster| !self.used[cluster]);
        let taken: Vec<u32> = free.take(count).map(|cluster| cluster as u32).collect();
        assert_eq!(taken.len(), count, "the fixture volume is full");
        for &cluster in &taken {
            self.used[cluster as usize] = true;
        }
        taken
    }

    /// Makes one chain of `clusters` in the allocation table.
    fn link_clusters(&mut self, clusters: &[u32]) {
        for (index, &cluster) in clusters.iter().enumerate() {
            let next = clusters.get(index + 1).copied();
            self.table[cluster as usize] = next.unwrap_or(self.end_of_chain());
        }
    }

    /// Writes `entries` behind those `folder` has, and says where each lies.
    fn append_entries(&mut self, folder: usize, entries: &[[u8; 32]]) -> Vec<usize> {
        let mut places = Vec::new();
        for entry in entries {
            let at = self.next_entry(folder);
            self.image[at..at + 32].copy_from_slice(entry);
            self.folders[folder].count += 1;
            places.push(at);
        }
        places
    }

    /// Where the entry goes that comes next in `folder`. The root takes another
    /// cluster when it is full, if it has any.
    fn next_entry(&mut self, folder: usize) -> usize {
        let room = self.cluster_bytes / 32;
        let FatFolder {
            count, clusters, ..
        } = self.folders[folder].clone();
        if clusters.is_empty() {
            assert!(count < FAT16_ROOT_ENTRIES, "the root is full");
            return self.offset_of(folder) + count * 32;
        }
        if folder == Self::ROOT && count == clusters.len() * room {
            let next = self.allocate(1);
            let start = self.at(next[0]);
            self.image[start..start + self.cluster_bytes].fill(0);
            self.folders[folder].clusters.extend(next);
            self.link_clusters(&self.folders[folder].clusters.clone());
        }
        self.at(self.folders[folder].clusters[count / room]) + count % room * 32
    }

    /// Lists `clusters` in `folder` as a file, or as a folder.
    fn add_directory_entries(
        &mut self,
        folder: usize,
        name: &str,
        size: usize,
        clusters: &[u32],
    ) -> Vec<usize> {
        let first = clusters.first().copied().unwrap_or(0);
        let attributes = if size == 0 { 0x10 } else { 0x20 };
        let entries = if self.is_exfat() {
            let is_contiguous = clusters.windows(2).all(|pair| pair[1] == pair[0] + 1);
            // exFAT gives a folder the length of its clusters.
            let size = if size == 0 {
                clusters.len() * self.cluster_bytes
            } else {
                size
            };
            exfat_entries(name, attributes, first, size, is_contiguous)
        } else {
            fat_entries(name, attributes, first, size)
        };
        self.append_entries(folder, &entries)
    }

    /// Takes the clusters of something new, joined as the family does it: exFAT
    /// writes no chain for what is in one piece.
    fn allocate_chained(&mut self, count: usize) -> Vec<u32> {
        let clusters = self.allocate(count);
        let is_contiguous = clusters.windows(2).all(|pair| pair[1] == pair[0] + 1);
        if !(self.is_exfat() && is_contiguous) {
            self.link_clusters(&clusters);
        }
        clusters
    }

    /// Makes a folder with room for the entries of `clusters` clusters.
    pub fn folder(&mut self, parent: usize, name: &str, clusters: usize) -> usize {
        let clusters = self.allocate_chained(clusters);
        let entries = self.add_directory_entries(parent, name, 0, &clusters);
        self.folders.push(FatFolder {
            clusters: clusters.clone(),
            count: 0,
            entries,
        });
        let folder = self.folders.len() - 1;
        if !self.is_exfat() {
            let above = if parent == Self::ROOT {
                0
            } else {
                self.folders[parent].clusters[0]
            };
            let link = |name: &[u8; 11], first| {
                let mut entry = fat_entry(name, 0x10, first, 0);
                entry[13] = 0;
                entry
            };
            let links = [
                link(b".          ", clusters[0]),
                link(b"..         ", above),
            ];
            self.append_entries(folder, &links);
        }
        folder
    }

    /// Writes a file of `content` in `folder`.
    pub fn write(&mut self, folder: usize, name: &str, content: &[u8]) -> FatFile {
        assert!(
            !content.is_empty(),
            "a file without content has no clusters"
        );
        let clusters = self.allocate_chained(content.len().div_ceil(self.cluster_bytes));
        let mut parts: Vec<(usize, usize)> = Vec::new();
        for (&cluster, piece) in clusters.iter().zip(content.chunks(self.cluster_bytes)) {
            let at = self.at(cluster);
            self.image[at..at + piece.len()].copy_from_slice(piece);
            match parts.last_mut() {
                Some((start, len)) if *start + *len == at => *len += piece.len(),
                _ => parts.push((at, piece.len())),
            }
        }
        let entries = self.add_directory_entries(folder, name, content.len(), &clusters);
        let plan = FilePlan {
            name: name.to_owned(),
            content: content.to_vec(),
            parts,
        };
        FatFile {
            plan,
            entries,
            clusters,
        }
    }

    /// Lists `file` anew under `name` in `folder`. Its old entries stay behind
    /// as those of a deleted file do.
    pub fn rename(&mut self, file: &FatFile, folder: usize, name: &str) -> FatFile {
        self.mark_entries_deleted(file);
        let entries =
            self.add_directory_entries(folder, name, file.plan.content.len(), &file.clusters);
        let mut renamed = FatFile {
            entries,
            ..file.clone()
        };
        name.clone_into(&mut renamed.plan.name);
        renamed
    }

    /// Deletes `file`.
    pub fn delete(&mut self, file: &FatFile) {
        self.mark_entries_deleted(file);
        self.free(&file.clusters);
    }

    /// Deletes `folder`, which comes after the files in it.
    pub fn delete_folder(&mut self, folder: usize) {
        let folder = self.folders[folder].clone();
        self.mark_deleted(&folder.entries);
        self.free(&folder.clusters);
    }

    /// Marks the entries of `file` and leaves its clusters as they are, which is
    /// as far as a deletion gets when the power fails.
    pub fn mark_entries_deleted(&mut self, file: &FatFile) {
        self.mark_deleted(&file.entries);
    }

    /// Marks `entries` as those of something deleted.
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
            self.used[cluster as usize] = false;
            if !self.is_exfat() {
                self.table[cluster as usize] = 0;
            }
        }
    }

    /// An empty volume over the bytes of this one, as a quick format leaves it:
    /// all is new up to the end of the root directory.
    #[must_use]
    pub fn reformatted(self, cluster_bytes: usize) -> Self {
        let mut volume = Self::empty(self.kind, self.image.len(), cluster_bytes);
        let end = volume
            .data_at
            .max(volume.offset_of(Self::ROOT) + cluster_bytes);
        volume.image[end..].copy_from_slice(&self.into_bytes()[end..]);
        volume
    }

    /// Gives cluster `index` of `file`, which was deleted, to something else that
    /// still exists.
    pub fn overwrite(&mut self, file: &FatFile, index: usize) {
        let cluster = file.clusters[index];
        self.used[cluster as usize] = true;
        self.link_clusters(&[cluster]);
        let at = self.at(cluster);
        self.image[at..at + self.cluster_bytes].fill(0xAA);
    }

    /// Where the entries of `folder` begin in the image.
    #[must_use]
    pub fn offset_of(&self, folder: usize) -> usize {
        match self.folders[folder].clusters.first() {
            Some(&cluster) => self.at(cluster),
            None => self.data_at - FAT16_ROOT_ENTRIES * 32,
        }
    }

    /// Where each copy of the allocation table lies. exFAT has one.
    #[must_use]
    pub fn tables(&self) -> Vec<Range<usize>> {
        let (start, end, copies) = match self.kind {
            FsKind::ExFat => (EXFAT_TABLE_AT, self.data_at, 1),
            FsKind::Fat32 => (FAT32_TABLE_AT, self.data_at, 2),
            _ => (FAT16_TABLE_AT, self.offset_of(Self::ROOT), 2),
        };
        let len = (end - start) / copies;
        let starts = (start..end).step_by(len);
        starts.map(|start| start..start + len).collect()
    }

    /// The allocation table as it lies on the medium.
    fn encoded_table(&self) -> Vec<u8> {
        let bits = Self::link_bits(self.kind);
        let mut bytes = vec![0; (self.table.len() * bits).div_ceil(8)];
        for (index, next) in self.table.iter().enumerate() {
            let at = index * bits;
            let entry = (u64::from(*next) << (at % 8)).to_le_bytes();
            for (byte, held) in bytes[at / 8..].iter_mut().zip(entry) {
                *byte |= held;
            }
        }
        bytes
    }

    /// The volume with its boot sector and its tables. FAT has two of these, and
    /// FAT32 and exFAT have two of the other.
    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        let boot = self.boot_sector();
        let table = self.encoded_table();
        let tables = self.tables().into_iter();
        let mut places: Vec<_> = tables.map(|copy| (copy.start, table.clone())).collect();
        places.push((0, boot.clone()));
        if self.kind == FsKind::Fat32 {
            places.push((6 * SECTOR, boot));
        } else if self.is_exfat() {
            let mut bitmap = vec![0_u8; self.used.len().div_ceil(8)];
            for (index, _) in self.used[2..].iter().enumerate().filter(|(_, used)| **used) {
                bitmap[index / 8] |= 1 << (index % 8);
            }
            places.extend([(12 * SECTOR, boot), (self.data_at, bitmap)]);
        }
        for (at, bytes) in places {
            self.image[at..at + bytes.len()].copy_from_slice(&bytes);
        }
        self.image
    }

    fn boot_sector(&self) -> Vec<u8> {
        let mut sector = vec![0_u8; SECTOR];
        let mut put = |at: usize, bytes: &[u8]| {
            sector[at..at + bytes.len()].copy_from_slice(bytes);
        };
        let word = |value: usize| (value as u32).to_le_bytes();
        let half = |value: usize| (value as u16).to_le_bytes();
        let sectors = self.image.len() / SECTOR;
        let per_cluster = self.cluster_bytes / SECTOR;
        let table = self.tables()[0].len() / SECTOR;
        let root = self.folders[Self::ROOT].clusters.first();
        put(510, &[0x55, 0xAA]);
        if self.is_exfat() {
            put(0, b"\xEB\x76\x90EXFAT   ");
            put(72, &(sectors as u64).to_le_bytes());
            put(80, &word(EXFAT_TABLE_AT / SECTOR));
            put(84, &word(table));
            put(88, &word(self.data_at / SECTOR));
            put(92, &word(self.table.len() - 2));
            put(96, &root.expect("a cluster").to_le_bytes());
            // The logarithms of a sector's bytes and of a cluster's sectors, and
            // how many allocation tables there are.
            put(108, &[9, per_cluster.ilog2() as u8, 1]);
        } else {
            put(0, b"\xEB\x58\x90mkfs.fat");
            put(11, &half(SECTOR));
            put(13, &[per_cluster as u8]);
            put(16, &[2]);
            put(21, &[0xF8]);
            if let Some(root) = root {
                put(14, &half(FAT32_TABLE_AT / SECTOR));
                put(32, &word(sectors));
                put(36, &word(table));
                put(44, &root.to_le_bytes());
                put(48, &[1, 0, 6, 0]);
            } else {
                put(14, &half(FAT16_TABLE_AT / SECTOR));
                put(17, &half(FAT16_ROOT_ENTRIES));
                // The longer field is for as many as do not fit here.
                if sectors < 65_536 {
                    put(19, &half(sectors));
                } else {
                    put(32, &word(sectors));
                }
                put(22, &half(table));
            }
        }
        sector
    }
}

/// When every file of a [`FatVolume`] was made and last written, as DOS writes
/// a date and a time: 2023-01-01 12:00:00 and 2023-01-02 12:08:00.
pub const FAT_CREATED: [u16; 2] = [0x5621, 0x6000];
pub const FAT_WRITTEN: [u16; 2] = [0x5622, 0x6100];

/// One FAT entry, for the short name `name`.
fn fat_entry(name: &[u8; 11], attributes: u8, first: u32, size: usize) -> [u8; 32] {
    let mut entry = [0_u8; 32];
    entry[..11].copy_from_slice(name);
    entry[11] = attributes;
    let half = |at: u32| ((first >> at) as u16).to_le_bytes();
    for (at, bytes) in [
        (14, FAT_CREATED[1].to_le_bytes()),
        (16, FAT_CREATED[0].to_le_bytes()),
        (20, half(16)),
        (22, FAT_WRITTEN[1].to_le_bytes()),
        (24, FAT_WRITTEN[0].to_le_bytes()),
        (26, half(0)),
    ] {
        entry[at..at + 2].copy_from_slice(&bytes);
    }
    entry[28..].copy_from_slice(&(size as u32).to_le_bytes());
    entry
}

/// The entries of a FAT file: the parts of its long name, the last one first, and
/// the entry with its short name. Without the parts when the short name says it
/// all.
fn fat_entries(name: &str, attributes: u8, first: u32, size: usize) -> Vec<[u8; 32]> {
    let (base, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    let plain = |part: &str| -> Vec<u8> {
        let upper = part.trim_start_matches(['.', ' ']).to_uppercase();
        upper
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c as u8
                } else {
                    b'_'
                }
            })
            .collect()
    };
    let (mut stem, ending) = (plain(base), plain(extension));
    let is_short = name.to_uppercase() == name
        && name.is_ascii()
        && stem.len() <= 8
        && ending.len() <= 3
        && base.len() == stem.len();
    if !is_short {
        stem.truncate(6);
        stem.extend(b"~1");
    }
    let mut short = [b' '; 11];
    short[..stem.len()].copy_from_slice(&stem);
    let ending = &ending[..ending.len().min(3)];
    short[8..8 + ending.len()].copy_from_slice(ending);

    let mut units: Vec<u16> = name.encode_utf16().collect();
    let parts = if is_short {
        0
    } else {
        units.len().div_ceil(13)
    };
    if units.len() < parts * 13 {
        units.push(0);
        units.resize(parts * 13, 0xFFFF);
    }
    let checksum = short
        .iter()
        .fold(0_u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte));
    let mut entries: Vec<[u8; 32]> = units[..parts * 13]
        .chunks(13)
        .enumerate()
        .map(|(index, part)| {
            let mut entry = [0_u8; 32];
            let last = if index + 1 == parts { 0x40 } else { 0 };
            entry[0] = (index + 1) as u8 | last;
            entry[11] = 0x0F;
            entry[13] = checksum;
            let places = (1..11)
                .step_by(2)
                .chain((14..26).step_by(2))
                .chain([28, 30]);
            for (at, unit) in places.zip(part) {
                entry[at..at + 2].copy_from_slice(&unit.to_le_bytes());
            }
            entry
        })
        .rev()
        .collect();
    entries.push(fat_entry(&short, attributes, first, size));
    entries
}

/// The set of entries of an exFAT file: the one that heads it, the one that
/// says where the content is, and the parts of the name.
fn exfat_entries(
    name: &str,
    attributes: u8,
    first: u32,
    size: usize,
    is_contiguous: bool,
) -> Vec<[u8; 32]> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let parts = units.chunks(15).map(|part| {
        let mut entry = [0_u8; 32];
        entry[0] = 0xC1;
        for (at, unit) in (2..32).step_by(2).zip(part) {
            entry[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
        entry
    });

    let mut head = [0_u8; 32];
    head[0] = 0x85;
    head[1] = 1 + units.len().div_ceil(15) as u8;
    head[4] = attributes;
    for (at, [date, time]) in [(8, FAT_CREATED), (12, FAT_WRITTEN), (16, FAT_WRITTEN)] {
        head[at..at + 2].copy_from_slice(&time.to_le_bytes());
        head[at + 2..at + 4].copy_from_slice(&date.to_le_bytes());
    }
    // The three times are in UTC, and say so.
    head[22..25].fill(0x80);

    let mut stream = [0_u8; 32];
    stream[0] = 0xC0;
    stream[1] = if is_contiguous { 0x03 } else { 0x01 };
    stream[3] = units.len() as u8;
    stream[8..16].copy_from_slice(&(size as u64).to_le_bytes());
    stream[20..24].copy_from_slice(&first.to_le_bytes());
    stream[24..32].copy_from_slice(&(size as u64).to_le_bytes());

    let mut set: Vec<[u8; 32]> = [head, stream].into_iter().chain(parts).collect();
    let checksum = exfat_checksum(&set);
    set[0][2..4].copy_from_slice(&checksum.to_le_bytes());
    set
}

/// The checksum an exFAT set must state at bytes 2 and 3, which it leaves out.
#[must_use]
pub fn exfat_checksum(set: &[[u8; 32]]) -> u16 {
    let bytes = set.as_flattened().iter().enumerate();
    bytes
        .filter(|(at, _)| !(2..4).contains(at))
        .fold(0_u16, |sum, (_, byte)| {
            sum.rotate_right(1).wrapping_add(u16::from(*byte))
        })
}

// APFS

/// Bytes per block in APFS fixtures.
pub const APFS_BLOCK: usize = 4096;

/// First offset the content of a file may have. Before it there is room for the
/// superblocks and for 119 more objects.
pub const APFS_DATA_AT: usize = 128 * APFS_BLOCK;

/// Number of the first volume of a container. The others follow it.
pub const APFS_VOLUME: u64 = 1026;

/// When the files of the fixtures were made and written, in nanoseconds from
/// the Unix epoch.
pub const APFS_CREATED: u64 = 1_700_000_000_123_456_789;
pub const APFS_WRITTEN: u64 = 1_700_000_500_000_000_000;

/// Blocks of the ring of superblocks, which begins behind the first block. A
/// checkpoint takes two of them, so there is room for four.
const APFS_CHECKPOINT_RING_BLOCKS: usize = 8;

/// Most records of a map's node, and most children of any. A few files make deep
/// trees this way.
const APFS_FANOUT: usize = 3;

/// What an object is, with how it is stored: one that never moves has the number
/// of its block, and one that lives in memory is only stored at a checkpoint.
const APFS_PHYSICAL: u32 = 0x4000_0000;
const APFS_CONTAINER_SUPERBLOCK: u32 = 0x8000_0001;
const APFS_CHECKPOINT_MAP: u32 = APFS_PHYSICAL | 0xC;
const APFS_OBJECT_MAP: u32 = 0xB;
const APFS_VOLUME_SUPERBLOCK: u32 = 0xD;
const APFS_FILE_TREE: u32 = 0xE;

/// A record of a tree: its key, and what it has.
type ApfsRecord = (Vec<u8>, Vec<u8>);

/// A file, as a leaf of an APFS volume describes it.
#[derive(Clone, Debug)]
pub struct ApfsFile {
    /// Number of its inode, and of the folder it is in.
    pub number: u64,
    pub parent: u64,
    /// When it was made.
    pub created: u64,
    pub name: String,
    pub size: u64,
    /// Bytes of all its blocks.
    pub allocated: u64,
    /// How many names it has. It keeps its inode until nothing has it open.
    pub links: u32,
    /// The number its extents are listed under. A copy can share them.
    pub stream: u64,
    pub extents: Vec<ApfsExtent>,
    /// Whether it is a folder, which has no content.
    pub is_folder: bool,
    /// Whether these are only extents, whose inode is in another leaf.
    pub is_continuation: bool,
}

impl ApfsFile {
    /// The file as two leaves describe it, of which the second begins with
    /// extent `index`.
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
            let mut inode = apfs_inode(&self.name, 0o040_755, self.links);
            put(&mut inode, 0, &self.parent.to_le_bytes());
            put(&mut inode, 16, &self.created.to_le_bytes());
            // One extended field less moves the name to where the second would be.
            inode.drain(100..104);
            records.push((apfs_key(3, self.number), inode));
        } else if !self.is_continuation {
            let mut inode = apfs_inode(&self.name, 0o100_644, self.links);
            put(&mut inode, 0, &self.parent.to_le_bytes());
            put(&mut inode, 8, &self.stream.to_le_bytes());
            put(&mut inode, 16, &self.created.to_le_bytes());
            put(&mut inode, 24, &APFS_WRITTEN.to_le_bytes());
            // The second extended field: the stream, behind the name.
            inode[92] = 2;
            put(&mut inode, 100, &[8, 0x20, 40, 0]);
            inode.extend(self.size.to_le_bytes());
            inode.extend(self.allocated.to_le_bytes());
            inode.extend([0; 24]);
            records.push((apfs_key(3, self.number), inode));
            records.push((apfs_key(6, self.stream), 1_u32.to_le_bytes().to_vec()));
        }
        for extent in &self.extents {
            let mut key = apfs_key(8, self.stream);
            key.extend(extent.at.to_le_bytes());
            let len = extent.len | u64::from(extent.flags) << 56;
            let value = [len, extent.block, extent.key].map(u64::to_le_bytes);
            records.push((key, value.concat()));
        }
        records
    }
}

/// An extent of an [`ApfsFile`].
#[derive(Clone, Copy, Debug)]
pub struct ApfsExtent {
    /// Where in the file it begins.
    pub at: u64,
    pub len: u64,
    /// Its first block, or zero for a hole.
    pub block: u64,
    /// Whether it is encrypted, or allocated and not written. Zero is neither.
    pub flags: u8,
    /// Number of the key it is encrypted with.
    pub key: u64,
}

/// The first part of a record's key: its kind, and the number it is about.
fn apfs_key(kind: u64, number: u64) -> Vec<u8> {
    (kind << 60 | number).to_le_bytes().to_vec()
}

/// An inode with a name and room for a second extended field.
fn apfs_inode(name: &str, mode: u16, links: u32) -> Vec<u8> {
    let mut inode = vec![0; 104];
    put(&mut inode, 0, &2_u64.to_le_bytes());
    put(&mut inode, 56, &links.to_le_bytes());
    put(&mut inode, 80, &mode.to_le_bytes());
    inode[92] = 1;
    let len = name.len() as u16 + 1;
    put(&mut inode, 96, &[4, 2]);
    put(&mut inode, 98, &len.to_le_bytes());
    inode.extend(name.as_bytes());
    // It ends in a zero, and each field takes a multiple of eight bytes.
    inode.resize(inode.len() + 8 - name.len() % 8, 0);
    inode
}

/// The root folder with entries for `files`, which the first leaf has.
fn apfs_folder(files: &[&ApfsFile]) -> Vec<ApfsRecord> {
    let mut folder = apfs_inode("root", 0o040_755, files.len() as u32);
    // One extended field less moves the name to where the second would be.
    folder.drain(100..104);
    let mut records = vec![(apfs_key(3, 2), folder)];
    for file in files
        .iter()
        .filter(|file| file.links > 0 && !file.is_continuation)
    {
        let mut key = apfs_key(9, 2);
        // The highest bits have a hash, for the order of the entries.
        key.extend(((file.name.len() as u32 + 1) | 0x5A5A_5400).to_le_bytes());
        key.extend(file.name.as_bytes());
        key.push(0);
        let mut entry = file.number.to_le_bytes().to_vec();
        entry.extend(APFS_WRITTEN.to_le_bytes());
        entry.extend(8_u16.to_le_bytes());
        records.push((key, entry));
    }
    records
}

/// The number of the root of `volume`'s tree of files. Those of its other nodes
/// follow. They are as small as in a container that is in use, so each of them
/// could be the number of a block as well.
fn apfs_root(volume: u64) -> u64 {
    (volume - APFS_VOLUME + 1) * 0x1000
}

/// A node of a tree of files.
#[derive(Clone, Debug)]
struct ApfsNode {
    /// All of it behind the header.
    content: Vec<u8>,
    transaction: u64,
    block: u64,
    /// Whether a snapshot has it.
    is_in_snapshot: bool,
}

/// What a volume holds in the running transaction.
#[derive(Clone, Debug, Default)]
struct ApfsVolume {
    /// The nodes of its tree, by number.
    nodes: BTreeMap<u64, ApfsNode>,
    /// The numbers of the leaves among them, in order.
    leaves: Vec<u64>,
    /// What its map has besides: the nodes that only snapshots need.
    snapshot_entries: Vec<ApfsRecord>,
    map: ApfsObjectMap,
    /// Where its superblock was written, and by which transaction.
    superblock: Option<(u64, u64)>,
}

/// A map as it was written last.
#[derive(Clone, Debug, Default)]
struct ApfsObjectMap {
    /// Its nodes, by what is behind the header, with the block of each.
    nodes: Vec<(Vec<u8>, u64)>,
    block: u64,
}

/// An APFS container under construction.
///
/// It writes as APFS does. A changed node goes to a free block, and one that
/// stays as it is belongs to the next checkpoint as well.
#[derive(Clone, Debug)]
pub struct ApfsContainer {
    bytes: Vec<u8>,
    identity: u8,
    transaction: u64,
    /// Number of the next inode.
    next_inode: u64,
    volumes: BTreeMap<u64, ApfsVolume>,
    /// The map that says where the superblocks of the volumes are.
    map: ApfsObjectMap,
    checkpoints: usize,
    /// Where every object lies that was written, and the first free block.
    objects: Vec<usize>,
    free: usize,
}

impl ApfsContainer {
    /// A container of `len` bytes, with one volume that has no files.
    #[must_use]
    pub fn new(len: usize) -> Self {
        assert!(len > APFS_DATA_AT, "{len} bytes have no room for a file");
        let volumes = [(APFS_VOLUME, ApfsVolume::default())];
        Self {
            bytes: vec![0; len],
            identity: 1,
            transaction: 1,
            next_inode: 16,
            volumes: volumes.into(),
            map: ApfsObjectMap::default(),
            checkpoints: 0,
            objects: Vec::new(),
            free: 1 + APFS_CHECKPOINT_RING_BLOCKS,
        }
    }

    /// The same bytes after another container was made in them. It leaves the
    /// blocks alone that were in use.
    #[must_use]
    pub fn reformatted(self) -> Self {
        Self {
            identity: self.identity + 1,
            free: self.free,
            bytes: self.bytes,
            ..Self::new(APFS_DATA_AT + 1)
        }
    }

    /// A folder made now. No volume has it yet.
    pub fn folder(&mut self, name: &str) -> ApfsFile {
        let folder = self.add(&FilePlan {
            name: name.to_owned(),
            content: Vec::new(),
            parts: Vec::new(),
        });
        ApfsFile {
            is_folder: true,
            ..folder
        }
    }

    /// Writes the content of `plan` where it says, as a file made now. No volume
    /// has it yet.
    pub fn add(&mut self, plan: &FilePlan) -> ApfsFile {
        let mut at = 0;
        let extents = plan.parts.iter().map(|&(offset, len)| {
            assert!(offset >= APFS_DATA_AT, "{offset} is where the trees are");
            put(&mut self.bytes, offset, &plan.content[at..at + len]);
            let extent = ApfsExtent {
                at: at as u64,
                // Whole blocks are allocated, also to a file that ends in one.
                len: len.next_multiple_of(APFS_BLOCK) as u64,
                block: (offset / APFS_BLOCK) as u64,
                flags: 0,
                key: 0,
            };
            at += len;
            extent
        });
        let extents: Vec<_> = extents.collect();
        self.next_inode += 1;
        ApfsFile {
            number: self.next_inode - 1,
            parent: 2,
            created: APFS_CREATED,
            name: plan.name.clone(),
            size: plan.content.len() as u64,
            allocated: extents.iter().map(|extent| extent.len).sum(),
            links: 1,
            stream: self.next_inode - 1,
            extents,
            is_folder: false,
            is_continuation: false,
        }
    }

    /// Makes the files in `leaves` all that `volume` has, which begins to be if
    /// it is not there. A node that stays as it was is not written again.
    pub fn write(&mut self, volume: u64, leaves: &[&[&ApfsFile]]) {
        let mut held = self.volumes.remove(&volume).unwrap_or_default();
        let mut before = std::mem::take(&mut held.nodes);
        held.leaves.clear();
        let mut children: Vec<ApfsRecord> = Vec::new();
        let mut level = 0;
        loop {
            let nodes: Vec<Vec<ApfsRecord>> = if level == 0 {
                let first = apfs_folder(leaves[0]).into_iter();
                let records = |files: &&[&ApfsFile]| {
                    let records = files.iter().flat_map(|file| file.records());
                    records.collect::<Vec<_>>()
                };
                let mut nodes: Vec<_> = leaves.iter().map(records).collect();
                nodes[0].splice(0..0, first);
                nodes
            } else {
                children.chunks(APFS_FANOUT).map(<[_]>::to_vec).collect()
            };
            children.clear();
            let is_root = nodes.len() == 1;
            for (index, records) in nodes.iter().enumerate() {
                // The root keeps its number, and so does any node at its place.
                let place = if is_root {
                    0
                } else {
                    level * 0x100 + 1 + index
                };
                let number = apfs_root(volume) + place as u64;
                let content = apfs_node(level, is_root, false, records);
                let node = match before.remove(&number) {
                    Some(node) if node.content == content => node,
                    old => {
                        held.snapshot_entries
                            .extend(old.and_then(|node| node.snapshot_entry(number)));
                        let kind = if is_root { 2 } else { 3 };
                        ApfsNode {
                            block: self.write_object(
                                Some(number),
                                [kind, APFS_FILE_TREE],
                                &content,
                            ),
                            transaction: self.transaction,
                            content,
                            is_in_snapshot: false,
                        }
                    }
                };
                held.nodes.insert(number, node);
                if level == 0 {
                    held.leaves.push(number);
                }
                children.push((records[0].0.clone(), number.to_le_bytes().to_vec()));
            }
            if is_root {
                break;
            }
            level += 1;
        }
        // The map does not say that nothing leads to these any more.
        for (number, node) in before {
            held.snapshot_entries.extend(node.snapshot_entry(number));
        }
        self.volumes.insert(volume, held);
    }

    /// Makes a snapshot of `volume` as it is.
    pub fn snapshot(&mut self, volume: u64) {
        let volume = self.volumes.get_mut(&volume).expect("a volume");
        volume
            .nodes
            .values_mut()
            .for_each(|node| node.is_in_snapshot = true);
    }

    /// Deletes `volume`.
    pub fn remove(&mut self, volume: u64) {
        self.volumes.remove(&volume).expect("a volume");
    }

    /// Ends the transaction: writes the maps that changed, the superblocks of
    /// their volumes, and a checkpoint with that of the container.
    pub fn commit(&mut self) {
        let mut superblocks = Vec::new();
        for (number, mut volume) in std::mem::take(&mut self.volumes) {
            let nodes = volume.nodes.iter();
            let mut entries: Vec<_> = nodes
                .map(|(number, node)| apfs_entry(*number, node.transaction, node.block))
                .chain(volume.snapshot_entries.iter().cloned())
                .collect();
            let has_changed = self.write_device_map(&mut volume.map, &mut entries);
            if has_changed || volume.superblock.is_none() {
                let mut superblock = vec![0; APFS_BLOCK - 32];
                put(&mut superblock, 0, b"APSB");
                put(&mut superblock, 96, &volume.map.block.to_le_bytes());
                put(&mut superblock, 104, &apfs_root(number).to_le_bytes());
                // It is not encrypted.
                put(&mut superblock, 232, &1_u64.to_le_bytes());
                let block =
                    self.write_object(Some(number), [APFS_VOLUME_SUPERBLOCK, 0], &superblock);
                volume.superblock = Some((block, self.transaction));
            }
            let (block, transaction) = volume.superblock.expect("written above");
            superblocks.push(apfs_entry(number, transaction, block));
            self.volumes.insert(number, volume);
        }
        let mut map = std::mem::take(&mut self.map);
        self.write_device_map(&mut map, &mut superblocks);
        self.map = map;

        let first = self.checkpoints * 2 % APFS_CHECKPOINT_RING_BLOCKS;
        let mut superblock = vec![0; APFS_BLOCK - 32];
        let blocks = (self.bytes.len() / APFS_BLOCK) as u64;
        put(&mut superblock, 0, b"NXSB");
        put(&mut superblock, 4, &(APFS_BLOCK as u32).to_le_bytes());
        put(&mut superblock, 8, &blocks.to_le_bytes());
        put(&mut superblock, 40, &[self.identity; 16]);
        put(
            &mut superblock,
            72,
            &(APFS_CHECKPOINT_RING_BLOCKS as u32).to_le_bytes(),
        );
        put(&mut superblock, 80, &1_u64.to_le_bytes());
        put(&mut superblock, 104, &(first as u32).to_le_bytes());
        put(&mut superblock, 108, &2_u32.to_le_bytes());
        put(&mut superblock, 128, &self.map.block.to_le_bytes());
        for (index, number) in self.volumes.keys().enumerate() {
            put(&mut superblock, 152 + index * 8, &number.to_le_bytes());
        }
        self.write_object_at(1 + first, None, [APFS_CHECKPOINT_MAP, 0], &[]);
        self.write_object_at(
            2 + first,
            Some(1),
            [APFS_CONTAINER_SUPERBLOCK, 0],
            &superblock,
        );
        self.checkpoints += 1;
        self.transaction += 1;
    }

    /// Writes `map` again with `entries`, except for the nodes that stay as they
    /// were, and says whether there are any others.
    fn write_device_map(&mut self, map: &mut ApfsObjectMap, entries: &mut Vec<ApfsRecord>) -> bool {
        // The bytes of a number are in the wrong order to sort by.
        entries.sort_by_key(|(key, _)| {
            let (parts, _) = key.as_chunks::<8>();
            (u64::from_le_bytes(parts[0]), u64::from_le_bytes(parts[1]))
        });
        let mut written = Vec::new();
        let mut children = std::mem::take(entries);
        for level in 0.. {
            let nodes: Vec<Vec<ApfsRecord>> = if children.is_empty() {
                vec![Vec::new()]
            } else {
                children.chunks(APFS_FANOUT).map(<[_]>::to_vec).collect()
            };
            children.clear();
            let is_root = nodes.len() == 1;
            for records in &nodes {
                let content = apfs_node(level, is_root, true, records);
                let same = map.nodes.iter().find(|(before, _)| *before == content);
                let kind = APFS_PHYSICAL | if is_root { 2 } else { 3 };
                let block = match same {
                    Some(&(_, block)) => block,
                    None => self.write_object(None, [kind, APFS_OBJECT_MAP], &content),
                };
                written.push((content, block));
                let first = records
                    .first()
                    .map_or_else(Vec::new, |(key, _)| key.clone());
                children.push((first, block.to_le_bytes().to_vec()));
            }
            if is_root {
                break;
            }
        }
        let root = |map: &ApfsObjectMap| map.nodes.last().map(|&(_, block)| block);
        let before = root(map);
        map.nodes = written;
        let has_changed = root(map) != before;
        if has_changed {
            let mut object = vec![0; 24];
            let root = map.nodes[map.nodes.len() - 1].1;
            put(&mut object, 16, &root.to_le_bytes());
            map.block = self.write_object(None, [APFS_PHYSICAL | APFS_OBJECT_MAP, 0], &object);
        }
        has_changed
    }

    /// Writes an object to the next free block, and returns that.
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

    /// Writes an object, given from behind its header. Without a number of its
    /// own it has that of its block. `kinds` are what it is, and what the tree
    /// holds that it is a node of.
    fn write_object_at(
        &mut self,
        block: usize,
        number: Option<u64>,
        kinds: [u32; 2],
        content: &[u8],
    ) {
        let number = number.unwrap_or(block as u64);
        let mut object = vec![0; 32];
        put(&mut object, 8, &number.to_le_bytes());
        put(&mut object, 16, &self.transaction.to_le_bytes());
        put(&mut object, 24, &kinds.map(u32::to_le_bytes).concat());
        object.extend(content);
        object.resize(APFS_BLOCK, 0);
        let at = block * APFS_BLOCK;
        put(&mut self.bytes, at, &object);
        update_apfs_checksum(&mut self.bytes, at);
        self.objects.push(at);
    }

    /// Where the leaves of `volume` lie.
    #[must_use]
    pub fn leaf_offsets(&self, volume: u64) -> Vec<usize> {
        let volume = &self.volumes[&volume];
        let blocks = volume.leaves.iter().map(|leaf| volume.nodes[leaf].block);
        blocks.map(|block| block as usize * APFS_BLOCK).collect()
    }

    /// Where the nodes of the map of `volume` lie, the root last.
    #[must_use]
    pub fn object_map_offsets(&self, volume: u64) -> Vec<usize> {
        let nodes = self.volumes[&volume].map.nodes.iter();
        nodes
            .map(|(_, block)| *block as usize * APFS_BLOCK)
            .collect()
    }

    /// Where every object was written, in turn.
    #[must_use]
    pub fn object_offsets(&self) -> &[usize] {
        &self.objects
    }

    /// Where the superblocks of the last checkpoints lie, the newest last.
    #[must_use]
    pub fn superblock_offsets(&self) -> Vec<usize> {
        let last = self
            .checkpoints
            .saturating_sub(APFS_CHECKPOINT_RING_BLOCKS / 2)..self.checkpoints;
        last.map(|index| (2 + index * 2 % APFS_CHECKPOINT_RING_BLOCKS) * APFS_BLOCK)
            .collect()
    }

    /// The container as it is after it was unmounted: its first block has a copy
    /// of the last superblock.
    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        let last = self.superblock_offsets().pop().expect("a checkpoint");
        self.bytes.copy_within(last..last + APFS_BLOCK, 0);
        self.bytes
    }
}

impl ApfsNode {
    /// The entry that a map keeps of a node which has changed, for a snapshot.
    fn snapshot_entry(&self, number: u64) -> Option<ApfsRecord> {
        let entry = apfs_entry(number, self.transaction, self.block);
        self.is_in_snapshot.then_some(entry)
    }
}

/// An entry of a map: where the object with this number is, from a transaction
/// on.
fn apfs_entry(number: u64, transaction: u64, block: u64) -> ApfsRecord {
    let key = [number, transaction].map(u64::to_le_bytes).concat();
    let mut value = vec![0; 4];
    value.extend((APFS_BLOCK as u32).to_le_bytes());
    value.extend(block.to_le_bytes());
    (key, value)
}

/// A node with `records`, from behind its header. They grow from its front, and
/// what they have from its end. When all have one size, the table that says
/// where they are leaves that out.
fn apfs_node(level: usize, is_root: bool, is_fixed: bool, records: &[ApfsRecord]) -> Vec<u8> {
    let flags = u16::from(is_root) | u16::from(level == 0) << 1 | u16::from(is_fixed) << 2;
    let entry_bytes = if is_fixed { 4 } else { 8 };
    // There is room for two more in the table.
    let table = (records.len() + 2) * entry_bytes;
    let mut node = vec![0; APFS_BLOCK];
    put(&mut node, 32, &flags.to_le_bytes());
    put(&mut node, 34, &(level as u16).to_le_bytes());
    put(&mut node, 36, &(records.len() as u32).to_le_bytes());
    put(&mut node, 42, &(table as u16).to_le_bytes());
    let keys = 56 + table;
    let end = APFS_BLOCK - if is_root { 40 } else { 0 };
    let (mut key_at, mut value_at) = (0, 0);
    for (index, (key, value)) in records.iter().enumerate() {
        value_at += value.len();
        assert!(
            keys + key_at + key.len() + value_at <= end,
            "{} records do not fit a node",
            records.len()
        );
        let entry = if is_fixed {
            vec![key_at, value_at]
        } else {
            vec![key_at, key.len(), value_at, value.len()]
        };
        let entry: Vec<u8> = entry
            .into_iter()
            .flat_map(|field| (field as u16).to_le_bytes())
            .collect();
        put(&mut node, 56 + index * entry_bytes, &entry);
        put(&mut node, keys + key_at, key);
        put(&mut node, end - value_at, value);
        key_at += key.len();
    }
    node.split_off(32)
}

/// An APFS container of `len` bytes whose last transaction deleted `file`.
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

/// Makes the object at `at` in `image` the node of a map that leads to itself.
pub fn make_apfs_node_cyclic(image: &mut [u8], at: usize) {
    let block = (at / APFS_BLOCK) as u64;
    let itself = (vec![0; 16], block.to_le_bytes().to_vec());
    put(image, at + 8, &block.to_le_bytes());
    put(image, at + 24, &(APFS_PHYSICAL | 3).to_le_bytes());
    put(image, at + 28, &APFS_OBJECT_MAP.to_le_bytes());
    put(image, at + 32, &apfs_node(1, false, true, &[itself]));
    update_apfs_checksum(image, at);
}

/// Computes the checksum of the object at `at` in `image` again, so that an
/// edited field reaches the reader.
pub fn update_apfs_checksum(image: &mut [u8], at: usize) {
    let sum = crate::fs::apfs::fletcher64(&image[at + 8..at + APFS_BLOCK]);
    put(image, at, &sum.to_le_bytes());
}

// corrupt variants

/// `bytes` cut off after `keep` bytes.
#[must_use]
pub fn truncated(bytes: &[u8], keep: usize) -> Vec<u8> {
    assert!(
        keep <= bytes.len(),
        "cannot keep {keep} bytes of a {}-byte fixture",
        bytes.len()
    );
    bytes[..keep].to_vec()
}

/// `bytes` with a little-endian `u16` written at `at`.
#[must_use]
pub fn with_u16_le(bytes: &[u8], at: usize, value: u16) -> Vec<u8> {
    assert!(
        at + 2 <= bytes.len(),
        "cannot write u16 at {at} of a {}-byte fixture",
        bytes.len()
    );
    let mut out = bytes.to_vec();
    out[at..at + 2].copy_from_slice(&value.to_le_bytes());
    out
}

/// `bytes` with a little-endian `u32` written at `at`.
#[must_use]
pub fn with_u32_le(bytes: &[u8], at: usize, value: u32) -> Vec<u8> {
    assert!(
        at + 4 <= bytes.len(),
        "cannot write u32 at {at} of a {}-byte fixture",
        bytes.len()
    );
    let mut out = bytes.to_vec();
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
    out
}

/// A zero-filled buffer of `len` bytes.
#[must_use]
pub fn zero_filled(len: usize) -> Vec<u8> {
    vec![0_u8; len]
}

// btrfs

/// Bytes per sector in btrfs fixtures.
pub const BTRFS_SECTOR: usize = 4096;

/// Bytes per tree block in btrfs fixtures.
pub const BTRFS_NODE: usize = 16_384;

/// Where the first superblock lies. Source: `BTRFS_SUPER_INFO_OFFSET`.
pub const BTRFS_SUPERBLOCK_AT: usize = 0x1_0000;

/// Where the first chunk of trees begins, which has room for 32 blocks, and the
/// one of the chunk tree before it.
pub const BTRFS_METADATA_AT: usize = 0x4_0000;
pub const BTRFS_CHUNK_TREE_AT: usize = 0x2_0000;

/// First offset the content of a file may have.
pub const BTRFS_DATA_AT: usize = 0xC_0000;

/// When the volumes of the fixtures were formatted, and their files made and
/// written, in Unix seconds.
pub const BTRFS_FORMATTED: u64 = 1_699_999_000;
pub const BTRFS_CREATED: u64 = 1_700_000_000;
pub const BTRFS_WRITTEN: u64 = 1_700_000_500;

/// The tree of a volume's own files. Subvolumes and snapshots have numbers from
/// 256 on.
pub const BTRFS_FS_TREE: u64 = 5;

/// What a chunk is for, and the profiles that spread it over two devices, keep
/// it on each of them, and keep it twice on one.
pub const BTRFS_DATA: u64 = 1 << 0;
pub const BTRFS_SYSTEM: u64 = 1 << 1;
pub const BTRFS_METADATA: u64 = 1 << 2;
pub const BTRFS_RAID0: u64 = 1 << 3;
pub const BTRFS_RAID1: u64 = 1 << 4;
pub const BTRFS_DUP: u64 = 1 << 5;

/// The trees a volume keeps about itself.
const BTRFS_ROOT_TREE: u64 = 1;
const BTRFS_EXTENT_TREE: u64 = 2;
const BTRFS_CHUNK_TREE: u64 = 3;
const BTRFS_DEVICE_TREE: u64 = 4;

/// The identity that the blocks of a volume carry when it is given no other.
const BTRFS_FSID: [u8; 16] = *b"ArgosBtrfsFixtr\x00";

/// A file, as a leaf of a btrfs tree describes it.
#[derive(Clone, Debug)]
pub struct BtrfsFile {
    /// Number of its inode, and of the folder it is in.
    pub number: u64,
    pub parent: u64,
    /// The generation that made it.
    pub generation: u64,
    pub name: String,
    pub size: u64,
    /// How many names it has. It keeps its inode until nothing has it open.
    pub links: u32,
    pub extents: Vec<BtrfsExtent>,
    /// Its content, when that is held in the leaf.
    pub inline: Vec<u8>,
    /// Whether it is a folder, which has no content.
    pub is_folder: bool,
    /// Whether the inode is in the leaf before. That has the name of a file as
    /// well, but not that of a folder.
    pub is_continuation: bool,
}

impl BtrfsFile {
    /// The file as two leaves describe it, of which the second begins with
    /// extent `index`.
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
            let mut inode = vec![0; 160];
            put(&mut inode, 0, &self.generation.to_le_bytes());
            put(&mut inode, 16, &self.size.to_le_bytes());
            put(&mut inode, 40, &self.links.to_le_bytes());
            let mode: u32 = if self.is_folder { 0o040_755 } else { 0o100_644 };
            put(&mut inode, 52, &mode.to_le_bytes());
            put(&mut inode, 136, &BTRFS_WRITTEN.to_le_bytes());
            put(&mut inode, 148, &BTRFS_CREATED.to_le_bytes());
            items.push(((self.number, 1, 0), inode));
        }
        if self.links > 0 && (self.is_folder || !self.is_continuation) {
            let mut name = vec![0; 8];
            name.extend((self.name.len() as u16).to_le_bytes());
            name.extend(self.name.as_bytes());
            items.push(((self.number, 12, self.parent), name));
        }
        if !self.inline.is_empty() {
            let mut extent = vec![0; 21];
            put(&mut extent, 8, &(self.inline.len() as u64).to_le_bytes());
            extent.extend(&self.inline);
            items.push(((self.number, 108, 0), extent));
        }
        for extent in &self.extents {
            items.push(((self.number, 108, extent.at), extent.item()));
        }
        items
    }
}

/// An extent of a [`BtrfsFile`].
#[derive(Clone, Debug)]
pub struct BtrfsExtent {
    /// Where in the file it begins.
    pub at: u64,
    /// Its address, or zero for a hole.
    pub address: u64,
    /// Bytes at its start that the file does not have.
    pub skip: u64,
    /// Bytes of it that the file has.
    pub len: u64,
    /// The generation it was allocated in.
    pub generation: u64,
    /// How it is compressed and encrypted. Zero is not at all.
    pub compression: u8,
    pub encryption: u8,
    /// Whether it was allocated and nothing was written to it.
    pub is_unwritten: bool,
}

impl BtrfsExtent {
    fn item(&self) -> Vec<u8> {
        let mut item = vec![0; 53];
        let whole = self.skip + self.len;
        put(&mut item, 0, &self.generation.to_le_bytes());
        put(&mut item, 8, &whole.to_le_bytes());
        item[16] = self.compression;
        item[17] = self.encryption;
        item[20] = 1 + u8::from(self.is_unwritten);
        put(&mut item, 21, &self.address.to_le_bytes());
        put(&mut item, 29, &whole.to_le_bytes());
        put(&mut item, 37, &self.skip.to_le_bytes());
        put(&mut item, 45, &self.len.to_le_bytes());
        item
    }
}

/// The key of an item, and an item of a leaf: its key and what it holds.
type BtrfsKey = (u64, u8, u64);
type BtrfsItem = (BtrfsKey, Vec<u8>);

/// Where a tree leads to: an address, and the generation that wrote there.
type BtrfsPointer = (u64, u64);

/// A range of addresses, and where each of its copies lies.
#[derive(Clone, Debug)]
struct BtrfsChunk {
    address: u64,
    len: usize,
    kind: u64,
    copies: Vec<usize>,
    /// Tree blocks written to it.
    blocks: usize,
}

impl BtrfsChunk {
    /// Where it lies, by device. That is device 1. A striped one goes on on
    /// device 2, and a mirrored one is there first, further on.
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

    /// The `btrfs_dev_extent` of each of its stripes.
    fn extents(&self) -> impl Iterator<Item = BtrfsItem> {
        let is_striped = self.kind & BTRFS_RAID0 != 0;
        let len = if is_striped { self.len / 2 } else { self.len };
        self.stripes().into_iter().map(move |(device, at)| {
            let mut item = vec![0; 48];
            put(&mut item, 0, &BTRFS_CHUNK_TREE.to_le_bytes());
            put(&mut item, 8, &256_u64.to_le_bytes());
            put(&mut item, 16, &self.address.to_le_bytes());
            put(&mut item, 24, &(len as u64).to_le_bytes());
            ((device, 204, at as u64), item)
        })
    }

    /// The `btrfs_chunk`.
    fn item(&self) -> BtrfsItem {
        let stripes = self.stripes();
        let mut item = vec![0; 48];
        put(&mut item, 0, &(self.len as u64).to_le_bytes());
        put(&mut item, 24, &self.kind.to_le_bytes());
        put(&mut item, 44, &(stripes.len() as u16).to_le_bytes());
        for (device, at) in stripes {
            item.extend(device.to_le_bytes());
            item.extend((at as u64).to_le_bytes());
            item.extend([0; 16]);
        }
        ((256, 228, self.address), item)
    }
}

/// A leaf that was written.
#[derive(Clone, Debug)]
struct BtrfsLeaf {
    first: BtrfsKey,
    /// All of it from the number of its items on.
    content: Vec<u8>,
    at: BtrfsPointer,
}

/// What a tree of files holds in the running generation.
#[derive(Clone, Debug)]
struct BtrfsTree {
    root: BtrfsPointer,
    leaves: Vec<BtrfsLeaf>,
    extents: Vec<BtrfsExtent>,
    /// How many names it has. Without any it is being deleted.
    references: u32,
}

/// A btrfs volume under construction.
///
/// It writes as btrfs does. A block of a tree goes where none was before, and
/// one that stays as it is belongs to the next generation as well.
#[derive(Clone, Debug)]
pub struct BtrfsVolume {
    bytes: Vec<u8>,
    generation: u64,
    /// Number of the next inode.
    next_inode: u64,
    chunks: Vec<BtrfsChunk>,
    /// The tree of chunks and the one of devices, unless a chunk came or went
    /// since they were written.
    map: Option<[BtrfsPointer; 2]>,
    trees: BTreeMap<u64, BtrfsTree>,
    /// The tree of roots of every generation.
    roots: Vec<BtrfsPointer>,
    /// Where tree blocks were written.
    blocks: Vec<usize>,
    /// Where the next block goes instead of a free place.
    next_block_at: Option<usize>,
    /// The identity that its blocks state, and the one it was given since.
    fsid: [u8; 16],
    changed_fsid: Option<[u8; 16]>,
}

impl BtrfsVolume {
    /// A volume of `len` bytes, without files.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self::with_profiles(len, 0, 0)
    }

    /// The same, with these profiles for the trees and for the content.
    #[must_use]
    pub fn with_profiles(len: usize, trees: u64, data: u64) -> Self {
        let mut volume = Self {
            bytes: vec![0; len],
            generation: 5,
            next_inode: 257,
            chunks: Vec::new(),
            map: None,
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

    /// The same, with an identity of its own. Every format gives another one.
    #[must_use]
    pub fn with_fsid(mut self, fsid: [u8; 16]) -> Self {
        self.fsid = fsid;
        self
    }

    /// Adds a chunk of `len` bytes at `at`, which the trees it is for are written
    /// to from now on. Its copy, if it has one, takes the second half. It gets
    /// the address behind those in use, as btrfs does it.
    pub fn add_chunk(&mut self, kind: u64, at: usize, len: usize) {
        /// Far from where any chunk lies, so that a reader that takes an
        /// address for a position reads wrong bytes.
        const FIRST_ADDRESS: u64 = 1 << 32;

        let ends = self
            .chunks
            .iter()
            .map(|chunk| chunk.address + chunk.len as u64);
        let (len, copies) = if kind & BTRFS_DUP == 0 {
            (len, vec![at])
        } else {
            (len / 2, vec![at, at + len / 2])
        };
        self.chunks.push(BtrfsChunk {
            address: ends.max().unwrap_or(FIRST_ADDRESS),
            len,
            kind,
            copies,
            blocks: 0,
        });
        self.map = None;
    }

    /// Gives up the chunk that begins at `at`.
    pub fn remove_chunk(&mut self, at: usize) {
        self.chunks.retain(|chunk| chunk.copies[0] != at);
        self.map = None;
    }

    /// Writes the content of `plan` where it says, as a file of the running
    /// generation. No tree has it yet.
    pub fn add(&mut self, plan: &FilePlan) -> BtrfsFile {
        let mut at = 0;
        let extents = plan.parts.iter().map(|&(offset, len)| {
            assert!(offset >= BTRFS_DATA_AT, "{offset} is where the trees are");
            put(&mut self.bytes, offset, &plan.content[at..at + len]);
            let within = |chunk: &&BtrfsChunk| {
                let skip = offset.wrapping_sub(chunk.copies[0]);
                chunk.kind & BTRFS_DATA != 0 && skip < chunk.len
            };
            let chunk = self.chunks.iter().find(within).expect("a chunk for it");
            let extent = BtrfsExtent {
                at: at as u64,
                address: chunk.address + (offset - chunk.copies[0]) as u64,
                skip: 0,
                // Whole sectors are allocated, also to a file that ends inside
                // one.
                len: len.next_multiple_of(BTRFS_SECTOR) as u64,
                generation: self.generation,
                compression: 0,
                encryption: 0,
                is_unwritten: false,
            };
            at += len.next_multiple_of(BTRFS_SECTOR);
            extent
        });
        let extents = extents.collect();
        self.file(&plan.name, plan.content.len(), extents, &[])
    }

    /// A file whose content the leaf holds.
    pub fn add_inline(&mut self, name: &str, content: &[u8]) -> BtrfsFile {
        self.file(name, content.len(), Vec::new(), content)
    }

    /// A folder of the running generation. No tree has it yet.
    pub fn folder(&mut self, name: &str) -> BtrfsFile {
        let folder = self.file(name, 0, Vec::new(), &[]);
        BtrfsFile {
            is_folder: true,
            ..folder
        }
    }

    fn file(
        &mut self,
        name: &str,
        size: usize,
        extents: Vec<BtrfsExtent>,
        inline: &[u8],
    ) -> BtrfsFile {
        self.next_inode += 1;
        BtrfsFile {
            number: self.next_inode - 1,
            parent: 256,
            generation: self.generation,
            name: name.to_owned(),
            size: size as u64,
            links: 1,
            extents,
            inline: inline.to_vec(),
            is_folder: false,
            is_continuation: false,
        }
    }

    /// Makes the files in `leaves` all that `tree` has. A leaf that stays as it
    /// was is not written again, and a tree with no files has an empty one.
    pub fn write(&mut self, tree: u64, leaves: &[&[&BtrfsFile]]) {
        let empty: [&[&BtrfsFile]; 1] = [&[]];
        let leaves = if leaves.is_empty() { &empty } else { leaves };
        let before = self.trees.remove(&tree).map(|tree| tree.leaves);
        let before = before.unwrap_or_default();
        let mut written = Vec::new();
        for (index, files) in leaves.iter().enumerate() {
            let items: Vec<BtrfsItem> = files.iter().flat_map(|file| file.items()).collect();
            let first = items.first().map_or((0, 0, 0), |&(key, _)| key);
            let content = btrfs_leaf(&items);
            let same = before.get(index).filter(|leaf| leaf.content == content);
            let at = match same {
                Some(leaf) => leaf.at,
                None => self.write_block(tree, &content),
            };
            written.push(BtrfsLeaf { first, content, at });
        }
        let root = self.write_nodes(tree, &written);
        let files = leaves.iter().copied().flatten();
        let extents = files.flat_map(|file| file.extents.clone()).collect();
        let written = BtrfsTree {
            root,
            leaves: written,
            extents,
            references: 1,
        };
        self.trees.insert(tree, written);
    }

    /// Writes the nodes above `leaves`, of two children each, and returns the
    /// uppermost.
    fn write_nodes(&mut self, tree: u64, leaves: &[BtrfsLeaf]) -> BtrfsPointer {
        let mut children: Vec<_> = leaves.iter().map(|leaf| (leaf.first, leaf.at)).collect();
        for level in 1.. {
            if children.len() == 1 {
                break;
            }
            let pairs = children.chunks(2).map(|pair| {
                let node = btrfs_node(level, pair);
                (pair[0].0, self.write_block(tree, &node))
            });
            children = pairs.collect();
        }
        children[0].1
    }

    /// Makes `tree` a snapshot of another: it gets a root of its own, and what
    /// that leads to is shared.
    pub fn snapshot(&mut self, tree: u64, of: u64) {
        let mut copy = self.trees[&of].clone();
        let root = self.place(copy.root.0) + BTRFS_HEADER_BEFORE_COUNT;
        let root = self.bytes[root..root + BTRFS_NODE - BTRFS_HEADER_BEFORE_COUNT].to_vec();
        let root = self.write_block(tree, &root);
        if let [leaf] = copy.leaves.as_mut_slice() {
            leaf.at = root;
        }
        copy.root = root;
        self.trees.insert(tree, copy);
    }

    /// Takes the references of `tree` away, which is how it begins to be
    /// deleted.
    pub fn drop_references(&mut self, tree: u64) {
        self.trees.get_mut(&tree).expect("a tree").references = 0;
    }

    /// Ends the deletion of `tree`.
    pub fn remove(&mut self, tree: u64) {
        self.trees.remove(&tree).expect("a tree");
    }

    /// Writes the trees again in a new chunk of `len` bytes at `at`, and gives
    /// up the one they were in, as a balance does.
    pub fn relocate_trees(&mut self, at: usize, len: usize) {
        let is_theirs = |chunk: &&BtrfsChunk| chunk.kind & BTRFS_METADATA != 0;
        let before = self.chunks.iter().find(is_theirs).expect("a chunk");
        self.remove_chunk(before.copies[0]);
        self.add_chunk(BTRFS_METADATA, at, len);
        for (number, mut tree) in std::mem::take(&mut self.trees) {
            for leaf in &mut tree.leaves {
                leaf.at = self.write_block(number, &leaf.content);
            }
            tree.root = self.write_nodes(number, &tree.leaves);
            self.trees.insert(number, tree);
        }
    }

    /// Ends the generation, with the trees that say what all of it takes and
    /// where the others are.
    pub fn commit(&mut self) {
        /// Trees that a leaf of the tree of roots tells of.
        const ROOTS: usize = 8;

        let all = self.trees.values().flat_map(|tree| &tree.extents);
        let taken = all.filter(|extent| extent.address > 0);
        let extents: BTreeMap<u64, &BtrfsExtent> =
            taken.map(|extent| (extent.address, extent)).collect();
        let extents = extents.into_values().map(|extent| {
            let mut item = vec![0; 24];
            put(&mut item, 0, &1_u64.to_le_bytes());
            put(&mut item, 8, &extent.generation.to_le_bytes());
            put(&mut item, 16, &1_u64.to_le_bytes());
            ((extent.address, 168, extent.skip + extent.len), item)
        });
        let extents = btrfs_leaf(&extents.collect::<Vec<_>>());
        let extents = self.write_block(BTRFS_EXTENT_TREE, &extents);
        let [_, devices] = self.map.unwrap_or_else(|| self.write_device_map());
        let mut roots = vec![
            (BTRFS_EXTENT_TREE, extents, 1),
            (BTRFS_DEVICE_TREE, devices, 1),
        ];
        let trees = self.trees.iter();
        roots.extend(trees.map(|(&number, tree)| (number, tree.root, tree.references)));
        let roots = roots
            .into_iter()
            .map(|(number, (address, generation), references)| {
                let mut item = vec![0; 439];
                put(&mut item, 160, &generation.to_le_bytes());
                put(&mut item, 176, &address.to_le_bytes());
                put(&mut item, 216, &u32::to_le_bytes(references));
                ((number, 132, 0), item)
            });
        let mut roots: Vec<BtrfsItem> = roots.collect();
        // The folder in this tree, which the format makes.
        let mut folder = vec![0; 160];
        put(&mut folder, 136, &BTRFS_FORMATTED.to_le_bytes());
        roots.push(((6, 1, 0), folder));
        roots.sort_unstable_by_key(|(key, _)| *key);
        let leaves: Vec<BtrfsLeaf> = roots
            .chunks(ROOTS)
            .map(|items| {
                let content = btrfs_leaf(items);
                BtrfsLeaf {
                    first: items[0].0,
                    at: self.write_block(BTRFS_ROOT_TREE, &content),
                    content,
                }
            })
            .collect();
        let root = self.write_nodes(BTRFS_ROOT_TREE, &leaves);
        self.roots.push(root);
        self.generation += 1;
    }

    /// How many devices the volume has.
    fn devices(&self) -> u64 {
        let stripes = self.chunks.iter().flat_map(BtrfsChunk::stripes);
        stripes.map(|(device, _)| device).max().unwrap_or(1)
    }

    /// Writes the tree of chunks and the one of devices, which say where the
    /// addresses lie.
    fn write_device_map(&mut self) -> [BtrfsPointer; 2] {
        let mut chunks: Vec<BtrfsItem> = Vec::new();
        for device in 1..=self.devices() {
            let mut item = vec![0; 98];
            put(&mut item, 0, &device.to_le_bytes());
            put(&mut item, 8, &(self.bytes.len() as u64).to_le_bytes());
            chunks.push(((1, 216, device), item));
        }
        chunks.extend(self.chunks.iter().map(BtrfsChunk::item));
        let mut extents: Vec<BtrfsItem> = Vec::new();
        extents.extend(self.chunks.iter().flat_map(BtrfsChunk::extents));
        extents.sort_unstable();
        let map = [(BTRFS_CHUNK_TREE, chunks), (BTRFS_DEVICE_TREE, extents)];
        let map = map.map(|(tree, items)| self.write_block(tree, &btrfs_leaf(&items)));
        self.map = Some(map);
        map
    }

    /// Writes a block of `tree`, given from the number of its entries on.
    fn write_block(&mut self, tree: u64, content: &[u8]) -> BtrfsPointer {
        let kind = if tree == BTRFS_CHUNK_TREE {
            BTRFS_SYSTEM
        } else {
            BTRFS_METADATA
        };
        let mut chunks = self.chunks.iter_mut();
        let chunk = chunks.rfind(|chunk| chunk.kind & kind != 0);
        let chunk = chunk.expect("a chunk for trees");
        let skip = self.next_block_at.take().map_or_else(
            || {
                chunk.blocks += 1;
                (chunk.blocks - 1) * BTRFS_NODE
            },
            |at| at - chunk.copies[0],
        );
        assert!(skip + BTRFS_NODE <= chunk.len, "no room for more blocks");

        let address = chunk.address + skip as u64;
        let mut block = vec![0; BTRFS_HEADER_BEFORE_COUNT];
        put(&mut block, 32, &self.fsid);
        put(&mut block, 48, &address.to_le_bytes());
        put(&mut block, 56, &(1_u64 << 56 | 1).to_le_bytes());
        put(&mut block, 80, &self.generation.to_le_bytes());
        put(&mut block, 88, &tree.to_le_bytes());
        block.extend(content);
        let sum = crc32c::crc32c(&block[32..]);
        put(&mut block, 0, &sum.to_le_bytes());
        for &copy in &chunk.copies {
            put(&mut self.bytes, copy + skip, &block);
            self.blocks.push(copy + skip);
        }
        (address, self.generation)
    }

    /// Makes the next block take the place of the one at `at`.
    pub fn place_next_block_at(&mut self, at: usize) {
        self.next_block_at = Some(at);
    }

    /// Gives the volume another identity, which its blocks do not get.
    pub fn change_fsid(&mut self) {
        self.changed_fsid = Some([0x7E; 16]);
    }

    /// Where the first copy of an address lies.
    fn place(&self, address: u64) -> usize {
        let of = |chunk: &BtrfsChunk| {
            let skip = usize::try_from(address.checked_sub(chunk.address)?).ok()?;
            (skip < chunk.len).then(|| chunk.copies[0] + skip)
        };
        self.chunks
            .iter()
            .find_map(of)
            .expect("a chunk that has it")
    }

    /// Where the leaves of `tree` lie.
    #[must_use]
    pub fn leaf_offsets(&self, tree: u64) -> Vec<usize> {
        let leaves = self.trees[&tree].leaves.iter();
        leaves.map(|leaf| self.place(leaf.at.0)).collect()
    }

    /// Where every tree block lies that was written, also the copies.
    #[must_use]
    pub fn tree_block_offsets(&self) -> &[usize] {
        &self.blocks
    }

    /// The volume as the last generation left it.
    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        let mut block = vec![0; BTRFS_SECTOR];
        let (root, generation) = self.roots[self.roots.len() - 1];
        let [(chunk_root, _), _] = self.map.expect("a chunk tree");
        let len = self.bytes.len() as u64;
        put(&mut block, 32, &self.changed_fsid.unwrap_or(self.fsid));
        put(&mut block, 64, b"_BHRfS_M");
        put(&mut block, 72, &generation.to_le_bytes());
        put(&mut block, 80, &root.to_le_bytes());
        put(&mut block, 88, &chunk_root.to_le_bytes());
        put(&mut block, 112, &len.to_le_bytes());
        put(&mut block, 136, &self.devices().to_le_bytes());
        put(&mut block, 144, &(BTRFS_SECTOR as u32).to_le_bytes());
        put(&mut block, 148, &(BTRFS_NODE as u32).to_le_bytes());
        if self.changed_fsid.is_some() {
            put(&mut block, 188, &0x400_u64.to_le_bytes());
            put(&mut block, 571, &self.fsid);
        }
        // This device: its number and its size.
        put(&mut block, 201, &1_u64.to_le_bytes());
        put(&mut block, 209, &len.to_le_bytes());

        // The chunk that has the chunk tree, and no more.
        let mut chunks = self.chunks.iter();
        let system = chunks.rfind(|chunk| chunk.kind & BTRFS_SYSTEM != 0);
        let ((first, kind, address), chunk) = system.expect("a chunk for it").item();
        let system = [
            &first.to_le_bytes(),
            &[kind][..],
            &address.to_le_bytes(),
            &chunk,
        ]
        .concat();
        put(&mut block, 160, &(system.len() as u32).to_le_bytes());
        put(&mut block, 811, &system);
        for (index, (root, generation)) in self.roots.iter().rev().take(4).enumerate() {
            put(&mut block, 2859 + index * 168, &root.to_le_bytes());
            put(&mut block, 2867 + index * 168, &generation.to_le_bytes());
        }
        for at in [BTRFS_SUPERBLOCK_AT, 64 << 20] {
            if at + BTRFS_SECTOR <= self.bytes.len() {
                put(&mut block, 48, &(at as u64).to_le_bytes());
                put(&mut self.bytes, at, &block);
                update_btrfs_checksum(&mut self.bytes, at);
            }
        }
        self.bytes
    }
}

/// A btrfs volume of `len` bytes whose last generation deleted `file`.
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

/// Bytes of the header of a tree block before the number of its entries, and
/// all of its bytes.
const BTRFS_HEADER_BEFORE_COUNT: usize = 96;
const BTRFS_HEADER: usize = 101;

/// A leaf with `items`, from the number of these on. They grow from its front,
/// and what they hold from its end.
fn btrfs_leaf(items: &[BtrfsItem]) -> Vec<u8> {
    let mut leaf = vec![0; BTRFS_NODE];
    put(
        &mut leaf,
        BTRFS_HEADER_BEFORE_COUNT,
        &(items.len() as u32).to_le_bytes(),
    );
    let mut end = BTRFS_NODE;
    for (index, ((number, kind, offset), data)) in items.iter().enumerate() {
        let at = BTRFS_HEADER + index * 25;
        end -= data.len();
        assert!(end >= at + 25, "{} items do not fit a leaf", items.len());
        put(&mut leaf, at, &number.to_le_bytes());
        leaf[at + 8] = *kind;
        put(&mut leaf, at + 9, &offset.to_le_bytes());
        put(
            &mut leaf,
            at + 17,
            &((end - BTRFS_HEADER) as u32).to_le_bytes(),
        );
        put(&mut leaf, at + 21, &(data.len() as u32).to_le_bytes());
        put(&mut leaf, end, data);
    }
    leaf.split_off(BTRFS_HEADER_BEFORE_COUNT)
}

/// A node of `level` above `children`, from the number of these on.
fn btrfs_node(level: u8, children: &[(BtrfsKey, BtrfsPointer)]) -> Vec<u8> {
    let mut node = vec![0; BTRFS_NODE];
    put(
        &mut node,
        BTRFS_HEADER_BEFORE_COUNT,
        &(children.len() as u32).to_le_bytes(),
    );
    node[BTRFS_HEADER - 1] = level;
    for (index, ((number, kind, offset), (address, generation))) in children.iter().enumerate() {
        let at = BTRFS_HEADER + index * 33;
        put(&mut node, at, &number.to_le_bytes());
        node[at + 8] = *kind;
        put(&mut node, at + 9, &offset.to_le_bytes());
        put(&mut node, at + 17, &address.to_le_bytes());
        put(&mut node, at + 25, &generation.to_le_bytes());
    }
    node.split_off(BTRFS_HEADER_BEFORE_COUNT)
}

/// Makes the tree block at `at` in `image` a node that leads to itself.
pub fn make_btrfs_node_cyclic(image: &mut [u8], at: usize) {
    let itself = |range: Range<usize>| -> [u8; 8] {
        let field = &image[at + range.start..at + range.end];
        field.try_into().expect("a field of eight bytes")
    };
    let pointer = (
        u64::from_le_bytes(itself(48..56)),
        u64::from_le_bytes(itself(80..88)),
    );
    let node = btrfs_node(1, &[((0, 0, 0), pointer)]);
    put(image, at + BTRFS_HEADER_BEFORE_COUNT, &node);
    update_btrfs_checksum(image, at);
}

/// Computes the checksum of the superblock or tree block at `at` in `image`
/// again, so that an edited field reaches the reader.
pub fn update_btrfs_checksum(image: &mut [u8], at: usize) {
    let is_superblock = image[at + 64..at + 72] == *b"_BHRfS_M";
    let len = if is_superblock {
        BTRFS_SECTOR
    } else {
        BTRFS_NODE
    };
    let sum = crc32c::crc32c(&image[at + 32..at + len]);
    put(image, at, &sum.to_le_bytes());
}
