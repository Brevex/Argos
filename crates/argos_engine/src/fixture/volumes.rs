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

use crate::fs::apfs::fletcher64;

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

// MBR / GPT

/// An MBR with one partition of `sectors` sectors starting at `start_lba`.
#[must_use]
pub fn mbr(start_lba: u32, sectors: u32, type_byte: u8) -> Vec<u8> {
    let mut sector = vec![0_u8; SECTOR];
    let base = 446;
    sector[base + 4] = type_byte;
    sector[base + 8..base + 12].copy_from_slice(&start_lba.to_le_bytes());
    sector[base + 12..base + 16].copy_from_slice(&sectors.to_le_bytes());
    sector[510..512].copy_from_slice(&0xAA55_u16.to_le_bytes());
    sector
}

/// A GPT disk of `len` bytes with a partition for each inclusive range of LBAs,
/// and both copies of its header.
#[must_use]
pub fn gpt_image(len: usize, partitions: &[std::ops::RangeInclusive<u64>]) -> Vec<u8> {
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
pub fn gpt_reseal(image: &mut [u8], at: usize) {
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

/// Bytes per cluster in NTFS fixtures.
pub const NTFS_CLUSTER: usize = 4096;

/// Bytes per MFT record in NTFS fixtures.
const NTFS_RECORD: usize = 1024;

/// An NTFS volume of `len` bytes whose `$MFT`, at `mft_offset` in the volume,
/// holds one deleted file with a non-resident `$DATA`.
#[must_use]
pub fn ntfs_volume(len: usize, mft_offset: usize, file: &FilePlan) -> Vec<u8> {
    assert!(
        mft_offset + 4 * NTFS_RECORD <= len,
        "the $MFT at {mft_offset} does not fit a {len}-byte volume"
    );
    let boot = ntfs_boot_sector(len, mft_offset);

    // Record 0: $MFT itself, one run covering four records.
    let mft_run = run_list(&[(mft_offset as u64 / NTFS_CLUSTER as u64, 1)]);
    let mft_record = ntfs_record(true, None, 0, Some(&mft_run), NTFS_CLUSTER as u64);

    // Record 1: the deleted file, one run per content part.
    let runs: Vec<(u64, u64)> = file
        .parts
        .iter()
        .map(|&(offset, len)| {
            (
                offset as u64 / NTFS_CLUSTER as u64,
                (len as u64).div_ceil(NTFS_CLUSTER as u64),
            )
        })
        .collect();
    let file_run = run_list(&runs);
    let deleted = ntfs_record(
        false,
        Some(&file.name),
        0,
        Some(&file_run),
        file.content.len() as u64,
    );

    file.place(
        Image::new(len)
            .with(0, &boot)
            // The copy of the boot sector, which a sweep that looks at every
            // sector meets as well.
            .with(len - SECTOR, &boot)
            .with(mft_offset, &mft_record)
            .with(mft_offset + NTFS_RECORD, &deleted),
    )
    .into_bytes()
}

/// An NTFS volume whose deleted file keeps half of its runs in another record,
/// which an `$ATTRIBUTE_LIST` names. `file` needs two parts or more.
///
/// NTFS writes this when a run list outgrows one record, so it is the most
/// fragmented files that need it.
#[must_use]
pub fn ntfs_volume_with_attribute_list(len: usize, mft_offset: usize, file: &FilePlan) -> Vec<u8> {
    assert!(
        mft_offset + 4 * NTFS_RECORD <= len,
        "the $MFT at {mft_offset} does not fit a {len}-byte volume"
    );
    assert!(
        file.parts.len() >= 2,
        "an attribute-list fixture needs at least two content runs"
    );
    let boot = ntfs_boot_sector(len, mft_offset);
    let mft_run = run_list(&[(mft_offset as u64 / NTFS_CLUSTER as u64, 1)]);
    let mft_record = ntfs_record(true, None, 0, Some(&mft_run), NTFS_CLUSTER as u64);

    let runs: Vec<(u64, u64)> = file
        .parts
        .iter()
        .map(|&(offset, len)| {
            (
                offset as u64 / NTFS_CLUSTER as u64,
                (len as u64).div_ceil(NTFS_CLUSTER as u64),
            )
        })
        .collect();
    let (first, rest) = runs.split_at(1);

    // Record 1 is the base: the first run, plus a list naming record 2.
    let base = ntfs_record_with_attribute_list(
        &file.name,
        &run_list(first),
        file.content.len() as u64,
        &[2],
    );
    // Record 2 carries the rest of the run list and nothing else.
    let extension = ntfs_record(false, None, 0, Some(&run_list(rest)), 0);

    file.place(
        Image::new(len)
            .with(0, &boot)
            .with(mft_offset, &mft_record)
            .with(mft_offset + NTFS_RECORD, &base)
            .with(mft_offset + 2 * NTFS_RECORD, &extension),
    )
    .into_bytes()
}

/// The record of a deleted file whose `$ATTRIBUTE_LIST` says that `extensions`
/// hold the rest of its unnamed `$DATA`.
#[must_use]
pub fn ntfs_record_with_attribute_list(
    name: &str,
    runs: &[u8],
    size: u64,
    extensions: &[u64],
) -> Vec<u8> {
    let mut record = ntfs_record(false, Some(name), 0, Some(runs), size);
    // The list has to come before the marker that ends the attributes.
    let usa_at = 48_usize;
    let usa_count = NTFS_RECORD / SECTOR + 1;
    unapply_fixups(&mut record, usa_at, usa_count);
    let end = u32::from_le_bytes([record[24], record[25], record[26], record[27]]) as usize - 8;

    let mut list = Vec::new();
    // An entry for each: type `$DATA`, first VCN 1, and the record that holds
    // it.
    for &record_number in extensions {
        let mut entry = vec![0_u8; 32];
        entry[0..4].copy_from_slice(&0x80_u32.to_le_bytes());
        entry[4..6].copy_from_slice(&32_u16.to_le_bytes());
        entry[6] = 0; // no attribute name
        entry[7] = 26; // name offset
        entry[8..16].copy_from_slice(&1_u64.to_le_bytes()); // starting VCN
        entry[16..24].copy_from_slice(&record_number.to_le_bytes());
        list.extend_from_slice(&entry);
    }
    let at = push_resident_attr(&mut record, end, 0x20, &list);
    record[at..at + 4].copy_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    record[24..28].copy_from_slice(&((at + 8) as u32).to_le_bytes());
    apply_fixups(&mut record, usa_at, usa_count);
    record
}

/// The NTFS boot sector of a volume of `len` bytes whose `$MFT` lies at
/// `mft_offset`, a multiple of the cluster size.
#[must_use]
pub fn ntfs_boot_sector(len: usize, mft_offset: usize) -> Vec<u8> {
    let mut sector = vec![0_u8; SECTOR];
    sector[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
    sector[3..11].copy_from_slice(b"NTFS    ");
    sector[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
    sector[13] = (NTFS_CLUSTER / SECTOR) as u8;
    sector[40..48].copy_from_slice(&((len / SECTOR) as u64).to_le_bytes());
    sector[48..56].copy_from_slice(&((mft_offset / NTFS_CLUSTER) as u64).to_le_bytes());
    // Negative clusters-per-record: 2^10 = 1024 bytes.
    sector[64] = (-10_i8).cast_unsigned();
    sector[510..512].copy_from_slice(&0xAA55_u16.to_le_bytes());
    sector
}

/// One `FILE` record with its update sequence applied, marked deleted unless
/// `in_use`.
///
/// With `runs`, its `$DATA` is non-resident and `size` long. Without, it has
/// none.
#[must_use]
pub fn ntfs_record(
    in_use: bool,
    name: Option<&str>,
    _parent: u64,
    runs: Option<&[u8]>,
    size: u64,
) -> Vec<u8> {
    let mut record = vec![0_u8; NTFS_RECORD];
    record[0..4].copy_from_slice(b"FILE");
    let usa_at = 48_u16;
    let usa_count = (NTFS_RECORD / SECTOR + 1) as u16;
    record[4..6].copy_from_slice(&usa_at.to_le_bytes());
    record[6..8].copy_from_slice(&usa_count.to_le_bytes());
    record[20..22].copy_from_slice(&64_u16.to_le_bytes()); // attributes offset
    record[22..24].copy_from_slice(&u16::from(in_use).to_le_bytes());

    let mut at = 64_usize;

    // $STANDARD_INFORMATION with fixed FILETIMEs.
    let mut si = vec![0_u8; 48];
    si[0..8].copy_from_slice(&132_000_000_000_000_000_u64.to_le_bytes());
    si[8..16].copy_from_slice(&132_100_000_000_000_000_u64.to_le_bytes());
    at = push_resident_attr(&mut record, at, 0x10, &si);

    if let Some(name) = name {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut fname = vec![0_u8; 66 + units.len() * 2];
        fname[8..16].copy_from_slice(&132_000_000_000_000_000_u64.to_le_bytes());
        fname[16..24].copy_from_slice(&132_100_000_000_000_000_u64.to_le_bytes());
        fname[64] = u8::try_from(units.len()).unwrap_or(u8::MAX);
        fname[65] = 1; // Win32 namespace
        for (index, unit) in units.iter().enumerate() {
            fname[66 + index * 2..68 + index * 2].copy_from_slice(&unit.to_le_bytes());
        }
        at = push_resident_attr(&mut record, at, 0x30, &fname);
    }

    if let Some(runs) = runs {
        at = push_nonresident_data(&mut record, at, runs, size);
    }

    record[at..at + 4].copy_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    let used = (at + 8) as u32;
    record[24..28].copy_from_slice(&used.to_le_bytes());
    record[28..32].copy_from_slice(&(NTFS_RECORD as u32).to_le_bytes());

    apply_fixups(&mut record, usize::from(usa_at), usize::from(usa_count));
    record
}

/// The `FILE` record of `$UsnJrnl`: its unnamed `$DATA` is empty, and the
/// journal is in the one named `stream`.
#[must_use]
pub fn ntfs_usn_record(stream: &str, runs: &[u8], size: u64) -> Vec<u8> {
    let mut record = vec![0_u8; NTFS_RECORD];
    record[0..4].copy_from_slice(b"FILE");
    let usa_at = 48_u16;
    let usa_count = (NTFS_RECORD / SECTOR + 1) as u16;
    record[4..6].copy_from_slice(&usa_at.to_le_bytes());
    record[6..8].copy_from_slice(&usa_count.to_le_bytes());
    record[20..22].copy_from_slice(&64_u16.to_le_bytes());
    record[22..24].copy_from_slice(&1_u16.to_le_bytes()); // in use

    let mut at = 64_usize;
    let mut si = vec![0_u8; 48];
    si[0..8].copy_from_slice(&132_000_000_000_000_000_u64.to_le_bytes());
    si[8..16].copy_from_slice(&132_100_000_000_000_000_u64.to_le_bytes());
    at = push_resident_attr(&mut record, at, 0x10, &si);

    let units: Vec<u16> = "$UsnJrnl".encode_utf16().collect();
    let mut fname = vec![0_u8; 66 + units.len() * 2];
    fname[8..16].copy_from_slice(&132_000_000_000_000_000_u64.to_le_bytes());
    fname[16..24].copy_from_slice(&132_100_000_000_000_000_u64.to_le_bytes());
    fname[64] = u8::try_from(units.len()).unwrap_or(u8::MAX);
    fname[65] = 1;
    for (index, unit) in units.iter().enumerate() {
        fname[66 + index * 2..68 + index * 2].copy_from_slice(&unit.to_le_bytes());
    }
    at = push_resident_attr(&mut record, at, 0x30, &fname);

    at = push_named_nonresident_data(&mut record, at, stream, runs, size);

    record[at..at + 4].copy_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    let used = (at + 8) as u32;
    record[24..28].copy_from_slice(&used.to_le_bytes());
    record[28..32].copy_from_slice(&(NTFS_RECORD as u32).to_le_bytes());

    apply_fixups(&mut record, usize::from(usa_at), usize::from(usa_count));
    record
}

/// Appends a non-resident `$DATA` attribute carrying a stream name.
fn push_named_nonresident_data(
    record: &mut [u8],
    at: usize,
    stream: &str,
    runs: &[u8],
    size: u64,
) -> usize {
    let units: Vec<u16> = stream.encode_utf16().collect();
    let name_at = 64_usize;
    let runs_at = name_at + units.len() * 2;
    let len = (runs_at + runs.len()).next_multiple_of(8);
    record[at..at + 4].copy_from_slice(&0x80_u32.to_le_bytes());
    record[at + 4..at + 8].copy_from_slice(&(len as u32).to_le_bytes());
    record[at + 8] = 1; // non-resident
    record[at + 9] = u8::try_from(units.len()).unwrap_or(u8::MAX);
    record[at + 10..at + 12].copy_from_slice(&(name_at as u16).to_le_bytes());
    record[at + 32..at + 34].copy_from_slice(&(runs_at as u16).to_le_bytes());
    record[at + 48..at + 56].copy_from_slice(&size.to_le_bytes());
    for (index, unit) in units.iter().enumerate() {
        let to = at + name_at + index * 2;
        record[to..to + 2].copy_from_slice(&unit.to_le_bytes());
    }
    record[at + runs_at..at + runs_at + runs.len()].copy_from_slice(runs);
    at + len
}

fn push_resident_attr(record: &mut [u8], at: usize, kind: u32, value: &[u8]) -> usize {
    let len = 24 + value.len().next_multiple_of(8);
    record[at..at + 4].copy_from_slice(&kind.to_le_bytes());
    record[at + 4..at + 8].copy_from_slice(&(len as u32).to_le_bytes());
    record[at + 8] = 0; // resident
    record[at + 16..at + 20].copy_from_slice(&(value.len() as u32).to_le_bytes());
    record[at + 20..at + 22].copy_from_slice(&24_u16.to_le_bytes());
    record[at + 24..at + 24 + value.len()].copy_from_slice(value);
    at + len
}

fn push_nonresident_data(record: &mut [u8], at: usize, runs: &[u8], size: u64) -> usize {
    let runs_at = 64_usize;
    let len = (runs_at + runs.len()).next_multiple_of(8);
    record[at..at + 4].copy_from_slice(&0x80_u32.to_le_bytes());
    record[at + 4..at + 8].copy_from_slice(&(len as u32).to_le_bytes());
    record[at + 8] = 1; // non-resident
    record[at + 32..at + 34].copy_from_slice(&(runs_at as u16).to_le_bytes());
    record[at + 48..at + 56].copy_from_slice(&size.to_le_bytes()); // real size
    record[at + runs_at..at + runs_at + runs.len()].copy_from_slice(runs);
    at + len
}

/// The record of a deleted file small enough to lie inside it.
#[must_use]
pub fn ntfs_record_resident(name: &str, payload: &[u8]) -> Vec<u8> {
    let mut record = vec![0_u8; NTFS_RECORD];
    record[0..4].copy_from_slice(b"FILE");
    let usa_at = 48_u16;
    let usa_count = (NTFS_RECORD / SECTOR + 1) as u16;
    record[4..6].copy_from_slice(&usa_at.to_le_bytes());
    record[6..8].copy_from_slice(&usa_count.to_le_bytes());
    record[20..22].copy_from_slice(&64_u16.to_le_bytes());
    record[22..24].copy_from_slice(&0_u16.to_le_bytes()); // deleted

    let mut at = 64_usize;
    let mut si = vec![0_u8; 48];
    si[0..8].copy_from_slice(&132_000_000_000_000_000_u64.to_le_bytes());
    si[8..16].copy_from_slice(&132_100_000_000_000_000_u64.to_le_bytes());
    at = push_resident_attr(&mut record, at, 0x10, &si);

    let units: Vec<u16> = name.encode_utf16().collect();
    let mut fname = vec![0_u8; 66 + units.len() * 2];
    fname[8..16].copy_from_slice(&132_000_000_000_000_000_u64.to_le_bytes());
    fname[16..24].copy_from_slice(&132_100_000_000_000_000_u64.to_le_bytes());
    fname[64] = u8::try_from(units.len()).unwrap_or(u8::MAX);
    fname[65] = 1;
    for (index, unit) in units.iter().enumerate() {
        fname[66 + index * 2..68 + index * 2].copy_from_slice(&unit.to_le_bytes());
    }
    at = push_resident_attr(&mut record, at, 0x30, &fname);

    at = push_resident_attr(&mut record, at, 0x80, payload);

    record[at..at + 4].copy_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
    record[24..28].copy_from_slice(&((at + 8) as u32).to_le_bytes());
    record[28..32].copy_from_slice(&(NTFS_RECORD as u32).to_le_bytes());
    apply_fixups(&mut record, usize::from(usa_at), usize::from(usa_count));
    record
}

/// Where `payload` lies in a record of [`ntfs_record_resident`].
#[must_use]
pub fn resident_payload_offset(record: &[u8], payload: &[u8]) -> usize {
    record
        .windows(payload.len())
        .position(|window| window == payload)
        .unwrap_or_else(|| panic!("the resident payload must be present in the record"))
}

/// Encodes a run list of (starting LCN, cluster count) pairs.
#[must_use]
pub fn run_list(runs: &[(u64, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut previous = 0_i64;
    for &(lcn, clusters) in runs {
        let delta = lcn.cast_signed() - previous;
        previous = lcn.cast_signed();
        let len_bytes = min_le_bytes(clusters);
        let off_bytes = min_signed_le_bytes(delta);
        out.push((off_bytes.len() as u8) << 4 | len_bytes.len() as u8);
        out.extend_from_slice(&len_bytes);
        out.extend_from_slice(&off_bytes);
    }
    out.push(0);
    out
}

fn min_le_bytes(value: u64) -> Vec<u8> {
    let mut bytes = value.to_le_bytes().to_vec();
    while bytes.len() > 1 && bytes[bytes.len() - 1] == 0 {
        bytes.pop();
    }
    // A length has no sign, so a high bit needs no byte more.
    bytes
}

fn min_signed_le_bytes(value: i64) -> Vec<u8> {
    let mut bytes = value.to_le_bytes().to_vec();
    let fill = if value < 0 { 0xFF } else { 0x00 };
    while bytes.len() > 1 {
        let last = bytes[bytes.len() - 1];
        let prev_sign = bytes[bytes.len() - 2] & 0x80;
        if last == fill && ((fill == 0 && prev_sign == 0) || (fill == 0xFF && prev_sign != 0)) {
            bytes.pop();
        } else {
            break;
        }
    }
    bytes
}

/// Writes the update-sequence array and stamps each sector's last two bytes.
fn apply_fixups(record: &mut [u8], usa_at: usize, usa_count: usize) {
    let usn = 0x0001_u16;
    record[usa_at..usa_at + 2].copy_from_slice(&usn.to_le_bytes());
    for index in 1..usa_count {
        let tail = index * SECTOR - 2;
        let saved = [record[tail], record[tail + 1]];
        record[usa_at + index * 2..usa_at + index * 2 + 2].copy_from_slice(&saved);
        record[tail..tail + 2].copy_from_slice(&usn.to_le_bytes());
    }
}

/// Puts back the bytes an update sequence replaced, so that a finished record
/// can be edited and sealed again.
fn unapply_fixups(record: &mut [u8], usa_at: usize, usa_count: usize) {
    for index in 1..usa_count {
        let tail = index * SECTOR - 2;
        let saved = [record[usa_at + index * 2], record[usa_at + index * 2 + 1]];
        record[tail..tail + 2].copy_from_slice(&saved);
    }
}

/// An `INDX` index buffer holding one entry per (name, MFT record) pair.
#[must_use]
pub fn ntfs_indx(entries: &[(&str, u64)]) -> Vec<u8> {
    let mut buf = vec![0_u8; NTFS_RECORD];
    buf[0..4].copy_from_slice(b"INDX");
    let usa_at = 40_u16;
    let usa_count = (NTFS_RECORD / SECTOR + 1) as u16;
    buf[4..6].copy_from_slice(&usa_at.to_le_bytes());
    buf[6..8].copy_from_slice(&usa_count.to_le_bytes());
    // The index header is at 0x18, and the entries begin at 0x40, after the
    // update sequence at 0x28.
    buf[0x18..0x1C].copy_from_slice(&0x28_u32.to_le_bytes());

    let mut at = 0x40_usize;
    for &(name, record) in entries {
        let units: Vec<u16> = name.encode_utf16().collect();
        let entry_len = (16 + 66 + units.len() * 2).next_multiple_of(8);
        buf[at..at + 8].copy_from_slice(&record.to_le_bytes());
        buf[at + 8..at + 10].copy_from_slice(&(entry_len as u16).to_le_bytes());
        let fname = at + 16;
        buf[fname + 8..fname + 16].copy_from_slice(&132_000_000_000_000_000_u64.to_le_bytes());
        buf[fname + 16..fname + 24].copy_from_slice(&132_100_000_000_000_000_u64.to_le_bytes());
        buf[fname + 64] = u8::try_from(units.len()).unwrap_or(u8::MAX);
        buf[fname + 65] = 1;
        for (index, unit) in units.iter().enumerate() {
            buf[fname + 66 + index * 2..fname + 68 + index * 2]
                .copy_from_slice(&unit.to_le_bytes());
        }
        at += entry_len;
    }
    apply_fixups(&mut buf, usize::from(usa_at), usize::from(usa_count));
    buf
}

/// A `$UsnJrnl:$J` byte run with one delete record per (name, record) pair.
#[must_use]
pub fn usn_journal(entries: &[(&str, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(name, record) in entries {
        let units: Vec<u16> = name.encode_utf16().collect();
        let name_bytes = units.len() * 2;
        let len = (60 + name_bytes).next_multiple_of(8);
        let mut buf = vec![0_u8; len];
        buf[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        buf[4..6].copy_from_slice(&2_u16.to_le_bytes()); // major version 2
        buf[8..16].copy_from_slice(&record.to_le_bytes());
        buf[32..40].copy_from_slice(&132_200_000_000_000_000_u64.to_le_bytes());
        buf[40..44].copy_from_slice(&0x0000_0200_u32.to_le_bytes()); // FILE_DELETE
        buf[56..58].copy_from_slice(&(name_bytes as u16).to_le_bytes());
        buf[58..60].copy_from_slice(&60_u16.to_le_bytes());
        for (index, unit) in units.iter().enumerate() {
            buf[60 + index * 2..62 + index * 2].copy_from_slice(&unit.to_le_bytes());
        }
        out.extend_from_slice(&buf);
    }
    out
}

// ext4

/// Bytes per block in ext4 fixtures.
pub const EXT4_BLOCK: usize = 1024;

/// Bytes per inode in ext4 fixtures.
const EXT4_INODE_BYTES: usize = 256;

/// Inodes per group in ext4 fixtures.
const EXT4_INODES_PER_GROUP: u32 = 16;

/// Blocks per group in ext4 fixtures. The first block is in no group.
pub const EXT4_GROUP: usize = 8192;

/// First block of the inode table in ext4 fixtures.
const EXT4_INODE_TABLE: usize = 3;

/// Number of the deleted file's inode in ext4 fixtures.
pub const EXT4_FILE: usize = 12;

/// First block of the journal in ext4 fixtures. Its superblock lies here, the
/// log after it.
pub const EXT4_JOURNAL: usize = 8;

/// Blocks of the journal in ext4 fixtures.
pub const EXT4_JOURNAL_BLOCKS: usize = 11;

/// The block that holds the extents of a file in more than four parts in ext4
/// fixtures.
pub const EXT4_LEAF: usize = 19;

/// Where ext4 fixtures hold the inode of the deleted file: as it is today, and
/// as the transaction that wrote the file and the one that deleted it left it.
pub const EXT4_FILE_AT: usize = ext4_inode_at(EXT4_FILE);
pub const EXT4_FILE_WRITTEN_AT: usize = ext4_copied_at(EXT4_JOURNAL + 2);
pub const EXT4_FILE_DELETED_AT: usize = ext4_copied_at(EXT4_JOURNAL + 6);

/// Where the table of an ext4 fixture holds inode `number`.
const fn ext4_inode_at(number: usize) -> usize {
    EXT4_INODE_TABLE * EXT4_BLOCK + (number - 1) * EXT4_INODE_BYTES
}

/// Where a copy in `block` of the file's part of the table holds the file.
const fn ext4_copied_at(block: usize) -> usize {
    block * EXT4_BLOCK + EXT4_FILE_AT % EXT4_BLOCK
}

/// An ext4 volume of `len` bytes where `file` was written and then deleted,
/// with the journal `mke2fs` makes today.
///
/// Its second group, if it has one, begins with a copy of the superblock and of
/// the block behind it.
#[must_use]
pub fn ext4_volume(len: usize, file: &FilePlan) -> Vec<u8> {
    // Revocations, block numbers of 64 bits, and checksums of version 3.
    ext4_volume_with_journal(len, file, 0x13)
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
    const REGULAR: u16 = 0o100_644;
    const DIRECTORY: u16 = 0o040_755;
    const ROOT: usize = 7;
    assert!(
        len > EXT4_LEAF * EXT4_BLOCK,
        "ext4 fixture needs more than {} bytes, got {len}",
        EXT4_LEAF * EXT4_BLOCK
    );

    let parts: Vec<(usize, usize)> = file
        .parts
        .iter()
        .map(|&(offset, len)| (offset / EXT4_BLOCK, len.div_ceil(EXT4_BLOCK)))
        .collect();
    // An inode has room for four extents, or for the block that holds more.
    let in_leaf = parts.len() > 4;
    let extents = ext4_extent_node(&parts);
    let index = ext4_index_node(EXT4_LEAF);
    let tree = if in_leaf { &index } else { &extents };
    let written = ext4_inode(REGULAR, 1, file.content.len(), tree);
    let mut deleted = ext4_inode(REGULAR, 0, 0, &ext4_extent_node(&[]));
    for changed_at in [12, 20] {
        deleted[changed_at..][..4].copy_from_slice(&1_700_000_000_u32.to_le_bytes());
    }

    let journal = ext4_journal_tree();
    let journal = ext4_inode(REGULAR, 1, EXT4_JOURNAL_BLOCKS * EXT4_BLOCK, &journal);
    let root = ext4_inode(DIRECTORY, 3, EXT4_BLOCK, &ext4_extent_node(&[(ROOT, 1)]));
    let mut entries = vec![(2, "."), (2, ".."), (11, "lost+found")];
    let without_file = ext4_directory(&entries);
    entries.push((EXT4_FILE, &file.name));
    let with_file = ext4_directory(&entries);

    let block_with = |at: usize, bytes: &[u8]| Image::new(EXT4_BLOCK).with(at, bytes).into_bytes();
    let table = EXT4_FILE_AT / EXT4_BLOCK;
    let in_table = |inode: &[u8]| (table, block_with(EXT4_FILE_AT % EXT4_BLOCK, inode));
    let mut wrote = vec![in_table(&written), (ROOT, with_file)];
    if in_leaf {
        wrote.push((EXT4_LEAF, block_with(0, &extents)));
    }
    let erased = vec![in_table(&deleted), (ROOT, without_file.clone())];

    // Both groups have their inode table at the same place.
    let mut descriptors = vec![0_u8; EXT4_BLOCK];
    for (group, descriptor) in descriptors.chunks_mut(64).take(2).enumerate() {
        let table = group * EXT4_GROUP + EXT4_INODE_TABLE;
        descriptor[8..12].copy_from_slice(&(table as u32).to_le_bytes());
    }
    let mut superblock = ext4_superblock(len / EXT4_BLOCK);
    let mut image = Image::new(len);
    let second = (EXT4_GROUP + 1) * EXT4_BLOCK;
    if second < len {
        superblock[90] = 1; // the group a copy is in
        image = image
            .with(second, &superblock)
            .with(second + EXT4_BLOCK, &descriptors);
        superblock[90] = 0;
    }
    let image = image
        .with(EXT4_BLOCK, &superblock)
        .with(2 * EXT4_BLOCK, &descriptors)
        .with(ext4_inode_at(2), &root)
        .with(ext4_inode_at(8), &journal)
        .with(EXT4_FILE_AT, &deleted)
        .with(ROOT * EXT4_BLOCK, &without_file)
        .with(
            EXT4_JOURNAL * EXT4_BLOCK,
            &jbd2_journal(features, &[wrote, erased]),
        );
    let image = if in_leaf {
        image.with(EXT4_LEAF * EXT4_BLOCK, &extents)
    } else {
        image
    };
    file.place(image).into_bytes()
}

/// The extent tree of the journal, which its inode has and the superblock
/// repeats.
fn ext4_journal_tree() -> Vec<u8> {
    ext4_extent_node(&[(EXT4_JOURNAL, EXT4_JOURNAL_BLOCKS)])
}

/// An ext4 superblock describing a `blocks`-block filesystem.
#[must_use]
pub fn ext4_superblock(blocks: usize) -> Vec<u8> {
    let blocks = u32::try_from(blocks).unwrap_or(u32::MAX);
    let mut sb = vec![0_u8; EXT4_BLOCK];
    // These agree with each other as `mke2fs` writes them, or the anchor would
    // be refused.
    let groups = (blocks - 1).div_ceil(EXT4_GROUP as u32);
    sb[0..4].copy_from_slice(&(groups * EXT4_INODES_PER_GROUP).to_le_bytes());
    sb[4..8].copy_from_slice(&blocks.to_le_bytes());
    sb[20..24].copy_from_slice(&1_u32.to_le_bytes()); // first data block: 1 KiB blocks
    sb[24..28].copy_from_slice(&0_u32.to_le_bytes()); // log block size: 1 KiB
    sb[32..36].copy_from_slice(&(EXT4_GROUP as u32).to_le_bytes());
    sb[40..44].copy_from_slice(&EXT4_INODES_PER_GROUP.to_le_bytes());
    sb[56..58].copy_from_slice(&0xEF53_u16.to_le_bytes());
    sb[88..90].copy_from_slice(&(EXT4_INODE_BYTES as u16).to_le_bytes());
    sb[96..100].copy_from_slice(&0x80_u32.to_le_bytes()); // counts of 64 bits
    sb[224..228].copy_from_slice(&8_u32.to_le_bytes()); // journal inode
    sb[254..256].copy_from_slice(&64_u16.to_le_bytes()); // bytes per descriptor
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
/// checksum that ends it.
#[must_use]
pub fn ext4_directory(entries: &[(usize, &str)]) -> Vec<u8> {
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
        block.extend([name.len() as u8, 1]);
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

// FAT32 / exFAT

/// Bytes per cluster in most FAT fixtures.
pub const FAT_CLUSTER: usize = 4096;

/// Where the allocation table of a [`FatVolume`] begins, by family.
pub const FAT32_TABLE_AT: usize = 32 * SECTOR;
pub const EXFAT_TABLE_AT: usize = 24 * SECTOR;

/// A FAT32 or exFAT volume that a test writes to and deletes from.
///
/// Both happen as Linux does it. What is written takes the first clusters that
/// are free. What is deleted leaves its entries behind, marked, and in exFAT
/// its chain in the table as well.
#[derive(Clone, Debug)]
pub struct FatVolume {
    is_exfat: bool,
    image: Vec<u8>,
    cluster_bytes: usize,
    /// Where cluster 2 begins.
    data_at: usize,
    /// The allocation table, and whether each cluster is in use.
    table: Vec<u32>,
    used: Vec<bool>,
    /// The clusters of every folder and how many entries it has, the root first.
    folders: Vec<(Vec<u32>, usize)>,
}

/// A file in a [`FatVolume`].
#[derive(Clone, Debug)]
pub struct FatFile {
    /// Its name and content, and where that came to lie.
    pub plan: FilePlan,
    /// Where each of its directory entries lies in the image. The last is the
    /// one of FAT32 that is no part of the long name, and the first the one
    /// that heads a set of exFAT.
    pub entries: Vec<usize>,
    clusters: Vec<u32>,
}

impl FatVolume {
    /// The folder every volume has.
    pub const ROOT: usize = 0;

    /// An empty FAT32 volume of `len` bytes.
    #[must_use]
    pub fn fat32(len: usize, cluster_bytes: usize) -> Self {
        Self::empty(false, len, cluster_bytes)
    }

    /// An empty exFAT volume of `len` bytes.
    #[must_use]
    pub fn exfat(len: usize, cluster_bytes: usize) -> Self {
        Self::empty(true, len, cluster_bytes)
    }

    fn empty(is_exfat: bool, len: usize, cluster_bytes: usize) -> Self {
        // Entries for more clusters than there will be.
        let table = ((len / cluster_bytes + 2) * 4).next_multiple_of(SECTOR);
        let data_at = if is_exfat {
            EXFAT_TABLE_AT + table
        } else {
            FAT32_TABLE_AT + 2 * table
        };
        let clusters = (len - data_at) / cluster_bytes;
        let mut volume = Self {
            is_exfat,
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
        let held = volume.allocate(if is_exfat {
            bitmap.div_ceil(cluster_bytes)
        } else {
            0
        });
        volume.join(&held);
        let root = volume.allocate(1);
        volume.join(&root);
        volume.folders.push((root, 0));
        if let Some(first) = held.first() {
            let mut entry = [0_u8; 32];
            entry[0] = 0x81;
            entry[20..24].copy_from_slice(&first.to_le_bytes());
            entry[24..32].copy_from_slice(&(bitmap as u64).to_le_bytes());
            volume.append(Self::ROOT, &[entry]);
        }
        volume
    }

    fn end_of_chain(&self) -> u32 {
        if self.is_exfat {
            0xFFFF_FFFF
        } else {
            0x0FFF_FFFF
        }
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
    fn join(&mut self, clusters: &[u32]) {
        for (index, &cluster) in clusters.iter().enumerate() {
            let next = clusters.get(index + 1).copied();
            self.table[cluster as usize] = next.unwrap_or(self.end_of_chain());
        }
    }

    /// Writes `entries` behind those `folder` has, and says where each lies.
    fn append(&mut self, folder: usize, entries: &[[u8; 32]]) -> Vec<usize> {
        let room = self.cluster_bytes / 32;
        let mut places = Vec::new();
        for entry in entries {
            let (clusters, count) = &self.folders[folder];
            let at = self.at(clusters[count / room]) + count % room * 32;
            self.image[at..at + 32].copy_from_slice(entry);
            self.folders[folder].1 += 1;
            places.push(at);
        }
        places
    }

    /// Lists `clusters` in `folder` as a file, or as a folder.
    fn list(&mut self, folder: usize, name: &str, size: usize, clusters: &[u32]) -> Vec<usize> {
        let first = clusters.first().copied().unwrap_or(0);
        let attributes = if size == 0 { 0x10 } else { 0x20 };
        let entries = if self.is_exfat {
            let in_one_piece = clusters.windows(2).all(|pair| pair[1] == pair[0] + 1);
            // exFAT gives a folder the length of its clusters.
            let size = if size == 0 {
                clusters.len() * self.cluster_bytes
            } else {
                size
            };
            exfat_entries(name, attributes, first, size, in_one_piece)
        } else {
            fat32_entries(name, attributes, first, size)
        };
        self.append(folder, &entries)
    }

    /// Takes the clusters of something new, joined as the family does it: exFAT
    /// writes no chain for what is in one piece.
    fn take(&mut self, count: usize) -> Vec<u32> {
        let clusters = self.allocate(count);
        let in_one_piece = clusters.windows(2).all(|pair| pair[1] == pair[0] + 1);
        if !(self.is_exfat && in_one_piece) {
            self.join(&clusters);
        }
        clusters
    }

    /// Makes a folder with room for the entries of `clusters` clusters.
    pub fn folder(&mut self, within: usize, name: &str, clusters: usize) -> usize {
        let clusters = self.take(clusters);
        self.list(within, name, 0, &clusters);
        self.folders.push((clusters.clone(), 0));
        let folder = self.folders.len() - 1;
        if !self.is_exfat {
            let above = if within == Self::ROOT {
                0
            } else {
                self.folders[within].0[0]
            };
            let link = |name: &[u8; 11], first| {
                let mut entry = fat32_entry(name, 0x10, first, 0);
                entry[13] = 0;
                entry
            };
            let links = [
                link(b".          ", clusters[0]),
                link(b"..         ", above),
            ];
            self.append(folder, &links);
        }
        folder
    }

    /// Writes a file of `content` in `folder`.
    pub fn write(&mut self, folder: usize, name: &str, content: &[u8]) -> FatFile {
        assert!(
            !content.is_empty(),
            "a file without content has no clusters"
        );
        let clusters = self.take(content.len().div_ceil(self.cluster_bytes));
        let mut parts: Vec<(usize, usize)> = Vec::new();
        for (&cluster, piece) in clusters.iter().zip(content.chunks(self.cluster_bytes)) {
            let at = self.at(cluster);
            self.image[at..at + piece.len()].copy_from_slice(piece);
            match parts.last_mut() {
                Some((start, len)) if *start + *len == at => *len += piece.len(),
                _ => parts.push((at, piece.len())),
            }
        }
        let entries = self.list(folder, name, content.len(), &clusters);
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
        self.unlist(file);
        let entries = self.list(folder, name, file.plan.content.len(), &file.clusters);
        let mut renamed = FatFile {
            entries,
            ..file.clone()
        };
        name.clone_into(&mut renamed.plan.name);
        renamed
    }

    /// Deletes `file`.
    pub fn delete(&mut self, file: &FatFile) {
        self.unlist(file);
        for &cluster in &file.clusters {
            self.used[cluster as usize] = false;
            if !self.is_exfat {
                self.table[cluster as usize] = 0;
            }
        }
    }

    /// Marks the entries of `file` and leaves its clusters as they are, which is
    /// as far as a deletion gets when the power fails.
    pub fn unlist(&mut self, file: &FatFile) {
        for &at in &file.entries {
            self.image[at] = if self.is_exfat {
                self.image[at] & 0x7F
            } else {
                0xE5
            };
        }
    }

    /// Gives cluster `index` of `file`, which was deleted, to something else that
    /// still exists.
    pub fn overwrite(&mut self, file: &FatFile, index: usize) {
        let cluster = file.clusters[index];
        self.used[cluster as usize] = true;
        self.join(&[cluster]);
        let at = self.at(cluster);
        self.image[at..at + self.cluster_bytes].fill(0xAA);
    }

    /// Where the entries of `folder` begin in the image.
    #[must_use]
    pub fn offset_of(&self, folder: usize) -> usize {
        self.at(self.folders[folder].0[0])
    }

    /// The volume with its boot sector and its tables, both of which it has
    /// twice, except that exFAT has one allocation table.
    #[must_use]
    pub fn into_bytes(mut self) -> Vec<u8> {
        let boot = self.boot_sector();
        let copy_at = if self.is_exfat {
            12 * SECTOR
        } else {
            6 * SECTOR
        };
        let table: Vec<u8> = self
            .table
            .iter()
            .flat_map(|next| next.to_le_bytes())
            .collect();
        let mut places = vec![(0, boot.clone()), (copy_at, boot)];
        if self.is_exfat {
            let mut bitmap = vec![0_u8; self.used.len().div_ceil(8)];
            for (index, _) in self.used[2..].iter().enumerate().filter(|(_, used)| **used) {
                bitmap[index / 8] |= 1 << (index % 8);
            }
            places.extend([(EXFAT_TABLE_AT, table), (self.data_at, bitmap)]);
        } else {
            let second = FAT32_TABLE_AT + (self.data_at - FAT32_TABLE_AT) / 2;
            places.extend([(FAT32_TABLE_AT, table.clone()), (second, table)]);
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
        let sectors = self.image.len() / SECTOR;
        let per_cluster = self.cluster_bytes / SECTOR;
        let root = self.folders[Self::ROOT].0[0].to_le_bytes();
        put(510, &[0x55, 0xAA]);
        if self.is_exfat {
            put(0, b"\xEB\x76\x90EXFAT   ");
            put(72, &(sectors as u64).to_le_bytes());
            put(80, &word(EXFAT_TABLE_AT / SECTOR));
            put(84, &word((self.data_at - EXFAT_TABLE_AT) / SECTOR));
            put(88, &word(self.data_at / SECTOR));
            put(92, &word(self.table.len() - 2));
            put(96, &root);
            // The logarithms of a sector's bytes and of a cluster's sectors, and
            // how many allocation tables there are.
            put(108, &[9, per_cluster.ilog2() as u8, 1]);
        } else {
            put(0, b"\xEB\x58\x90mkfs.fat");
            put(11, &(SECTOR as u16).to_le_bytes());
            put(13, &[per_cluster as u8]);
            put(14, &((FAT32_TABLE_AT / SECTOR) as u16).to_le_bytes());
            put(16, &[2]);
            put(21, &[0xF8]);
            put(32, &word(sectors));
            put(36, &word((self.data_at - FAT32_TABLE_AT) / 2 / SECTOR));
            put(44, &root);
            put(48, &[1, 0, 6, 0]);
        }
        sector
    }
}

/// When every file of a [`FatVolume`] was made and last written, as DOS writes
/// a date and a time: 2023-01-01 12:00:00 and 2023-01-02 12:08:00.
pub const FAT_CREATED: [u16; 2] = [0x5621, 0x6000];
pub const FAT_WRITTEN: [u16; 2] = [0x5622, 0x6100];

/// One FAT32 entry, for the short name `name`.
fn fat32_entry(name: &[u8; 11], attributes: u8, first: u32, size: usize) -> [u8; 32] {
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

/// The entries of a FAT32 file: the parts of its long name, the last one first,
/// and the entry with its short name. Without the parts when the short name
/// says it all.
fn fat32_entries(name: &str, attributes: u8, first: u32, size: usize) -> Vec<[u8; 32]> {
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
    entries.push(fat32_entry(&short, attributes, first, size));
    entries
}

/// The set of entries of an exFAT file: the one that heads it, the one that
/// says where the content is, and the parts of the name.
fn exfat_entries(
    name: &str,
    attributes: u8,
    first: u32,
    size: usize,
    in_one_piece: bool,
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
    stream[1] = if in_one_piece { 0x03 } else { 0x01 };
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

/// An APFS container of `len` bytes whose previous checkpoint still describes
/// `file`, deleted in the newest one.
#[must_use]
pub fn apfs_container(len: usize, file: &FilePlan) -> Vec<u8> {
    // Block layout: 0 newest NXSB, 1 descriptor NXSB (older xid),
    // 2 omap(new) 3 omap-root(new) 4 volume(new) 5 fs-tree(new),
    // 6 omap(old) 7 omap-root(old) 8 volume(old) 9 fs-tree(old).
    assert!(
        len >= 16 * APFS_BLOCK,
        "apfs fixture needs at least {} bytes, got {len}",
        16 * APFS_BLOCK
    );
    let blocks = (len / APFS_BLOCK) as u64;
    let content_block = (file.offset() / APFS_BLOCK) as u64;

    let newest = apfs_nxsb(blocks, 2, 2, 100, 1, 1);
    let older = apfs_nxsb(blocks, 6, 20, 99, 1, 1);

    let inode = 100_u64;
    let live_tree = apfs_fs_tree(&[]);
    let past_tree = apfs_fs_tree(&[FsRecord {
        inode,
        name: file.name.clone(),
        size: file.content.len() as u64,
        extent_block: content_block,
        extent_len: file.content.len() as u64,
    }]);

    let image = Image::new(len)
        .with(0, &newest)
        .with(APFS_BLOCK, &older)
        .with(2 * APFS_BLOCK, &apfs_omap(3))
        .with(3 * APFS_BLOCK, &apfs_omap_root(2, 4))
        .with(4 * APFS_BLOCK, &apfs_volume(5))
        .with(5 * APFS_BLOCK, &live_tree)
        .with(6 * APFS_BLOCK, &apfs_omap(7))
        .with(7 * APFS_BLOCK, &apfs_omap_root(20, 8))
        .with(8 * APFS_BLOCK, &apfs_volume(9))
        .with(9 * APFS_BLOCK, &past_tree);
    file.place(image).into_bytes()
}

/// A container superblock. The checkpoints are at `desc_base` and take
/// `desc_blocks`, and the object map of this one resolves `volume_oid`.
#[must_use]
fn apfs_nxsb(
    blocks: u64,
    omap_oid: u64,
    volume_oid: u64,
    xid: u64,
    desc_base: u64,
    desc_blocks: u32,
) -> Vec<u8> {
    let mut block = vec![0_u8; APFS_BLOCK];
    block[16..24].copy_from_slice(&xid.to_le_bytes());
    block[24..28].copy_from_slice(&0x0000_0001_u32.to_le_bytes()); // object type
    block[32..36].copy_from_slice(&0x4253_584E_u32.to_le_bytes()); // NXSB
    block[36..40].copy_from_slice(&(APFS_BLOCK as u32).to_le_bytes());
    block[40..48].copy_from_slice(&blocks.to_le_bytes());
    block[104..108].copy_from_slice(&desc_blocks.to_le_bytes());
    block[120..128].copy_from_slice(&desc_base.to_le_bytes());
    block[160..168].copy_from_slice(&omap_oid.to_le_bytes());
    block[184..192].copy_from_slice(&volume_oid.to_le_bytes());
    seal(block)
}

/// An object-map object pointing at its root node block.
#[must_use]
fn apfs_omap(root_block: u64) -> Vec<u8> {
    let mut block = vec![0_u8; APFS_BLOCK];
    block[24..28].copy_from_slice(&0x0000_000B_u32.to_le_bytes()); // omap type
    block[48..56].copy_from_slice(&root_block.to_le_bytes());
    seal(block)
}

/// An omap leaf node mapping `oid` to `paddr`.
#[must_use]
fn apfs_omap_root(oid: u64, paddr: u64) -> Vec<u8> {
    let mut key = vec![0_u8; 16];
    key[0..8].copy_from_slice(&oid.to_le_bytes());
    let mut value = vec![0_u8; 16];
    value[8..16].copy_from_slice(&paddr.to_le_bytes());
    btree_leaf(&[(key, value)])
}

/// A volume superblock pointing at its filesystem tree block.
#[must_use]
fn apfs_volume(tree_block: u64) -> Vec<u8> {
    let mut block = vec![0_u8; APFS_BLOCK];
    block[24..28].copy_from_slice(&0x0000_000D_u32.to_le_bytes()); // volume type
    block[32..36].copy_from_slice(&0x4253_5041_u32.to_le_bytes()); // APSB
    block[0x30..0x38].copy_from_slice(&tree_block.to_le_bytes());
    seal(block)
}

/// One file's records in a filesystem tree.
#[derive(Clone, Debug)]
struct FsRecord {
    /// Inode number.
    pub inode: u64,
    /// File name.
    pub name: String,
    /// File size in bytes.
    pub size: u64,
    /// Physical start block of the file's single extent.
    pub extent_block: u64,
    /// Extent length in bytes.
    pub extent_len: u64,
}

/// A filesystem-tree leaf node holding inode, extent and name records.
#[must_use]
fn apfs_fs_tree(records: &[FsRecord]) -> Vec<u8> {
    let mut entries = Vec::new();
    for record in records {
        // Inode record: key oid tagged with the record type in the top nibble.
        let mut key = vec![0_u8; 8];
        key.copy_from_slice(&(record.inode | (3_u64 << 60)).to_le_bytes());
        let mut value = vec![0_u8; 56];
        value[8..16].copy_from_slice(&1_700_000_000_000_000_000_u64.to_le_bytes());
        value[16..24].copy_from_slice(&1_700_000_500_000_000_000_u64.to_le_bytes());
        value[48..56].copy_from_slice(&record.size.to_le_bytes());
        entries.push((key, value));

        // Extent record.
        let mut key = vec![0_u8; 16];
        key[0..8].copy_from_slice(&(record.inode | (8_u64 << 60)).to_le_bytes());
        let mut value = vec![0_u8; 16];
        value[0..8].copy_from_slice(&record.extent_len.to_le_bytes());
        value[8..16].copy_from_slice(&record.extent_block.to_le_bytes());
        entries.push((key, value));

        // Directory record: name in the key after a 10-byte header.
        let mut key = vec![0_u8; 10];
        key[0..8].copy_from_slice(&(record.inode | (9_u64 << 60)).to_le_bytes());
        key.extend_from_slice(record.name.as_bytes());
        key.push(0);
        let mut value = vec![0_u8; 8];
        value.copy_from_slice(&record.inode.to_le_bytes());
        entries.push((key, value));
    }
    btree_leaf(&entries)
}

/// An APFS tree whose index node points back at itself.
#[must_use]
pub fn apfs_cyclic_tree(self_block: u64) -> Vec<u8> {
    let key = vec![0_u8; 8];
    let mut value = vec![0_u8; 8];
    value.copy_from_slice(&self_block.to_le_bytes());
    let mut block = btree_node(&[(key, value)], false);
    // Re-seal after clearing the leaf flag so the checksum still validates.
    block[0..8].fill(0);
    let checksum = fletcher64(&block[8..]);
    block[0..8].copy_from_slice(&checksum.to_le_bytes());
    block
}

/// A B-tree leaf node holding `entries` with a fixed 8-byte TOC per entry.
fn btree_leaf(entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    btree_node(entries, true)
}

/// A B-tree node; `leaf` decides whether values are records or child blocks.
fn btree_node(entries: &[(Vec<u8>, Vec<u8>)], leaf: bool) -> Vec<u8> {
    const HEADER_BYTES: usize = 56;
    let mut block = vec![0_u8; APFS_BLOCK];
    block[24..28].copy_from_slice(&0x0000_0003_u32.to_le_bytes()); // btree node
    let flags: u16 = if leaf { 0x0002 } else { 0x0000 };
    block[32..34].copy_from_slice(&flags.to_le_bytes());
    block[36..40].copy_from_slice(&u32::try_from(entries.len()).unwrap_or(0).to_le_bytes());
    block[40..42].copy_from_slice(&0_u16.to_le_bytes()); // toc offset
    block[42..44].copy_from_slice(&0_u16.to_le_bytes()); // toc length

    let toc_at = HEADER_BYTES;
    let mut key_at = toc_at + entries.len() * 8;
    let mut value_end = APFS_BLOCK;
    for (index, (key, value)) in entries.iter().enumerate() {
        let entry = toc_at + index * 8;
        block[entry..entry + 2]
            .copy_from_slice(&u16::try_from(key_at - toc_at).unwrap_or(0).to_le_bytes());
        block[entry + 2..entry + 4]
            .copy_from_slice(&u16::try_from(key.len()).unwrap_or(0).to_le_bytes());
        block[key_at..key_at + key.len()].copy_from_slice(key);
        key_at += key.len();

        value_end -= value.len();
        block[entry + 4..entry + 6].copy_from_slice(
            &u16::try_from(APFS_BLOCK - value_end)
                .unwrap_or(0)
                .to_le_bytes(),
        );
        block[entry + 6..entry + 8]
            .copy_from_slice(&u16::try_from(value.len()).unwrap_or(0).to_le_bytes());
        block[value_end..value_end + value.len()].copy_from_slice(value);
    }
    seal(block)
}

/// Recomputes the checksum of the APFS object at `at` in `image`.
pub fn apfs_reseal(image: &mut [u8], at: usize) {
    let block = &mut image[at..at + APFS_BLOCK];
    let checksum = fletcher64(&block[8..]);
    block[..8].copy_from_slice(&checksum.to_le_bytes());
}

/// Stamps an object's Fletcher-64 checksum into its first eight bytes.
fn seal(mut block: Vec<u8>) -> Vec<u8> {
    apfs_reseal(&mut block, 0);
    block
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
pub const BTRFS_NODE: usize = 16384;

/// Physical offset of the primary superblock. Source: `BTRFS_SUPER_INFO_OFFSET`.
pub const BTRFS_SUPERBLOCK_AT: usize = 0x1_0000;

/// The filesystem identity every block of a fixture volume carries.
const BTRFS_FSID: [u8; 16] = *b"ArgosBtrfsFixtr\x00";

/// Logical address of the metadata chunk. It differs from the physical one, so
/// that a reader that takes one for the other reads wrong bytes.
const META_LOGICAL: u64 = 0x100_0000;

/// Logical address of the data chunk, which lies at physical zero: content at
/// `offset` has the address `DATA_LOGICAL + offset`.
const DATA_LOGICAL: u64 = 0x200_0000;

/// Physical offset the fixture's metadata chunk starts at.
const META_PHYSICAL: u64 = 0x2_0000;

/// Bytes the fixture's metadata chunk spans.
const META_LENGTH: u64 = 0x4_0000;

/// First offset the content of a file may have. The superblock and the trees
/// lie below.
pub const BTRFS_DATA_AT: usize = (META_PHYSICAL + META_LENGTH) as usize;

/// Logical address of tree block `index` in the fixture's metadata chunk.
#[must_use]
pub fn btrfs_node_logical(index: u64) -> u64 {
    META_LOGICAL + index * BTRFS_NODE as u64
}

/// Physical offset of tree block `index` in the fixture's metadata chunk.
#[must_use]
pub fn btrfs_node_offset(index: u64) -> usize {
    META_PHYSICAL as usize + index as usize * BTRFS_NODE
}

/// A btrfs volume of `len` bytes whose previous generation still describes
/// `file`, deleted in the newest. Its content must lie at [`BTRFS_DATA_AT`] or
/// after.
///
/// Blocks of the metadata chunk: 0 chunk tree, 1 root tree, 2 file system tree
/// (empty), 3 previous root tree, 4 previous file system tree, with `file` in
/// it.
#[must_use]
pub fn btrfs_volume(len: usize, file: &FilePlan) -> Vec<u8> {
    btrfs_image(len, file, BTRFS_PROFILE_SINGLE, 0)
}

/// [`btrfs_volume`] with its data striped over two devices (`RAID0`). A part of
/// it is not on this medium, so the file must not come back at all.
#[must_use]
pub fn btrfs_volume_striped_data(len: usize, file: &FilePlan) -> Vec<u8> {
    btrfs_image(len, file, BTRFS_PROFILE_RAID0, 0)
}

/// [`btrfs_volume`] with a compressed extent. What is on the medium are not the
/// bytes of the file, so it must not come back at all.
#[must_use]
pub fn btrfs_volume_compressed(len: usize, file: &FilePlan) -> Vec<u8> {
    btrfs_image(len, file, BTRFS_PROFILE_SINGLE, 1)
}

/// `BTRFS_BLOCK_GROUP_SYSTEM`, which is not striped.
const BTRFS_PROFILE_SINGLE: u64 = 1 << 1;

/// `BTRFS_BLOCK_GROUP_RAID0`, which splits a stripe across devices.
const BTRFS_PROFILE_RAID0: u64 = 1 << 3;

fn btrfs_image(len: usize, file: &FilePlan, data_profile: u64, compression: u8) -> Vec<u8> {
    assert!(
        len >= BTRFS_DATA_AT,
        "btrfs fixture needs at least {BTRFS_DATA_AT} bytes, got {len}"
    );
    for &(offset, bytes) in &file.parts {
        assert!(
            offset >= BTRFS_DATA_AT,
            "btrfs fixture content must start at or after {BTRFS_DATA_AT}, got {offset}"
        );
        assert!(
            offset + bytes <= len,
            "btrfs fixture content ends at {} past the {len}-byte volume",
            offset + bytes
        );
    }
    let inode = 257_u64;
    let extents: Vec<BtrfsExtent> = {
        let mut at = 0_u64;
        file.parts
            .iter()
            .map(|&(offset, bytes)| {
                // Whole sectors are allotted, also to a file that ends inside
                // the last one.
                let allotted = bytes.next_multiple_of(BTRFS_SECTOR) as u64;
                let part = (at, DATA_LOGICAL + offset as u64, allotted);
                at += allotted;
                part
            })
            .collect()
    };
    let size = file.content.len() as u64;

    let image = Image::new(len)
        .with(
            btrfs_node_offset(0),
            &btrfs_chunk_tree(
                btrfs_node_logical(0),
                &[(DATA_LOGICAL, len as u64, 0, data_profile)],
            ),
        )
        .with(
            btrfs_node_offset(1),
            &btrfs_root_tree(btrfs_node_logical(1), 9, btrfs_node_logical(2)),
        )
        .with(
            btrfs_node_offset(2),
            &btrfs_fs_tree(btrfs_node_logical(2), 9, &[]),
        )
        .with(
            btrfs_node_offset(3),
            &btrfs_root_tree(btrfs_node_logical(3), 6, btrfs_node_logical(4)),
        )
        .with(
            btrfs_node_offset(4),
            &btrfs_fs_tree_compressed(
                btrfs_node_logical(4),
                6,
                &[BtrfsFile {
                    inode,
                    name: file.name.as_str(),
                    size,
                    extents: extents.as_slice(),
                }],
                compression,
            ),
        )
        .with(
            BTRFS_SUPERBLOCK_AT,
            &btrfs_superblock(
                BTRFS_SUPERBLOCK_AT as u64,
                len as u64,
                9,
                btrfs_node_logical(1),
                btrfs_node_logical(0),
                &[(6, btrfs_node_logical(3)), (9, btrfs_node_logical(1))],
            ),
        );
    file.place(image).into_bytes()
}

/// A superblock copy for a volume of `total` bytes.
///
/// `bytenr` is where in the volume this copy lies, and `backups` are the
/// earlier (generation, root tree) pairs it keeps.
#[must_use]
pub fn btrfs_superblock(
    bytenr: u64,
    total: u64,
    generation: u64,
    tree_root: u64,
    chunk_root: u64,
    backups: &[(u64, u64)],
) -> Vec<u8> {
    let mut block = vec![0_u8; BTRFS_SECTOR];
    block[32..48].copy_from_slice(&BTRFS_FSID);
    block[48..56].copy_from_slice(&bytenr.to_le_bytes());
    block[64..72].copy_from_slice(&0x4D5F_5366_5248_425F_u64.to_le_bytes()); // _BHRfS_M
    block[72..80].copy_from_slice(&generation.to_le_bytes());
    block[80..88].copy_from_slice(&tree_root.to_le_bytes());
    block[88..96].copy_from_slice(&chunk_root.to_le_bytes());
    block[112..120].copy_from_slice(&total.to_le_bytes());
    block[144..148].copy_from_slice(&(BTRFS_SECTOR as u32).to_le_bytes());
    block[148..152].copy_from_slice(&(BTRFS_NODE as u32).to_le_bytes());
    // Of the device item: its number, and its size at 209.
    block[201..209].copy_from_slice(&1_u64.to_le_bytes());
    block[209..217].copy_from_slice(&total.to_le_bytes());

    // The bootstrap chunk: enough to reach the chunk tree, and no more.
    let system = btrfs_chunk_item(
        META_LOGICAL,
        META_LENGTH,
        META_PHYSICAL,
        BTRFS_PROFILE_SINGLE,
    );
    block[160..164].copy_from_slice(&(system.len() as u32).to_le_bytes());
    block[811..811 + system.len()].copy_from_slice(&system);

    for (index, &(generation, tree_root)) in backups.iter().take(4).enumerate() {
        let at = 2859 + index * 168;
        block[at..at + 8].copy_from_slice(&tree_root.to_le_bytes());
        block[at + 8..at + 16].copy_from_slice(&generation.to_le_bytes());
    }
    btrfs_seal(block)
}

/// A chunk with its key, as the superblock and the chunk tree store it:
/// `length` bytes at `logical` that lie at `physical`.
#[must_use]
fn btrfs_chunk_item(logical: u64, length: u64, physical: u64, profile: u64) -> Vec<u8> {
    let mut out = Vec::new();
    // btrfs_disk_key: objectid 256 (first chunk tree), type 228, offset logical.
    out.extend_from_slice(&256_u64.to_le_bytes());
    out.push(228);
    out.extend_from_slice(&logical.to_le_bytes());
    // btrfs_chunk: length, owner, stripe_len, type, io fields, stripe count.
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&2_u64.to_le_bytes());
    out.extend_from_slice(&65536_u64.to_le_bytes());
    out.extend_from_slice(&profile.to_le_bytes());
    out.extend_from_slice(&4096_u32.to_le_bytes());
    out.extend_from_slice(&4096_u32.to_le_bytes());
    out.extend_from_slice(&4096_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes()); // num_stripes
    out.extend_from_slice(&0_u16.to_le_bytes()); // sub_stripes
    // btrfs_stripe: devid, physical offset, uuid.
    out.extend_from_slice(&1_u64.to_le_bytes());
    out.extend_from_slice(&physical.to_le_bytes());
    out.extend_from_slice(&[0_u8; 16]);
    out
}

/// A chunk-tree leaf mapping each (logical, length, physical, profile) entry.
#[must_use]
fn btrfs_chunk_tree(bytenr: u64, chunks: &[(u64, u64, u64, u64)]) -> Vec<u8> {
    let items: Vec<(u64, u8, u64, Vec<u8>)> = chunks
        .iter()
        .map(|&(logical, length, physical, profile)| {
            let item = btrfs_chunk_item(logical, length, physical, profile);
            // The key goes into the header of the item.
            (256, 228, logical, item[17..].to_vec())
        })
        .collect();
    btrfs_leaf(bytenr, 9, 3, &items)
}

/// A root-tree leaf naming the filesystem tree at `fs_tree`.
#[must_use]
fn btrfs_root_tree(bytenr: u64, generation: u64, fs_tree: u64) -> Vec<u8> {
    /// Bytes of a `btrfs_root_item`. Source: the struct.
    const ROOT_ITEM_BYTES: usize = 439;

    let mut item = vec![0_u8; ROOT_ITEM_BYTES];
    item[176..184].copy_from_slice(&fs_tree.to_le_bytes());
    btrfs_leaf(bytenr, generation, 1, &[(5, 132, 0, item)])
}

/// One extent of a fixture file: file offset, logical address, bytes.
type BtrfsExtent = (u64, u64, u64);

/// One file's records in a btrfs filesystem tree.
#[derive(Clone, Copy, Debug)]
struct BtrfsFile<'a> {
    /// Inode number.
    pub inode: u64,
    /// File name, as an `INODE_REF` carries it.
    pub name: &'a str,
    /// File size in bytes.
    pub size: u64,
    /// Extents in file order.
    pub extents: &'a [BtrfsExtent],
}

/// A filesystem-tree leaf holding one record set per file.
#[must_use]
fn btrfs_fs_tree(bytenr: u64, generation: u64, records: &[BtrfsFile<'_>]) -> Vec<u8> {
    btrfs_fs_tree_compressed(bytenr, generation, records, 0)
}

/// As [`btrfs_fs_tree`], with every extent marked compressed by `compression`.
#[must_use]
fn btrfs_fs_tree_compressed(
    bytenr: u64,
    generation: u64,
    records: &[BtrfsFile<'_>],
    compression: u8,
) -> Vec<u8> {
    let mut items: Vec<(u64, u8, u64, Vec<u8>)> = Vec::new();
    for &BtrfsFile {
        inode,
        name,
        size,
        extents,
    } in records
    {
        // btrfs_inode_item: size at 16, mode at 52, mtime at 136, otime at 148.
        let mut item = vec![0_u8; 160];
        item[16..24].copy_from_slice(&size.to_le_bytes());
        item[52..56].copy_from_slice(&0x0000_81A4_u32.to_le_bytes()); // S_IFREG | 0644
        item[136..144].copy_from_slice(&1_700_000_500_u64.to_le_bytes());
        item[148..156].copy_from_slice(&1_700_000_000_u64.to_le_bytes());
        items.push((inode, 1, 0, item));

        // btrfs_inode_ref: index, name_len, then the name.
        let mut reference = vec![0_u8; 10];
        reference[8..10].copy_from_slice(&(name.len() as u16).to_le_bytes());
        reference.extend_from_slice(name.as_bytes());
        items.push((inode, 12, 256, reference));

        for &(file_offset, logical, bytes) in extents {
            let mut extent = btrfs_extent_item(logical, bytes);
            extent[16] = compression;
            items.push((inode, 108, file_offset, extent));
        }
    }
    btrfs_leaf(bytenr, generation, 5, &items)
}

/// A regular `btrfs_file_extent_item` covering `bytes` at `logical`.
#[must_use]
fn btrfs_extent_item(logical: u64, bytes: u64) -> Vec<u8> {
    let mut item = vec![0_u8; 53];
    item[8..16].copy_from_slice(&bytes.to_le_bytes()); // ram_bytes
    item[20] = 1; // regular, not inline
    item[21..29].copy_from_slice(&logical.to_le_bytes());
    item[29..37].copy_from_slice(&bytes.to_le_bytes());
    item[45..53].copy_from_slice(&bytes.to_le_bytes());
    item
}

/// A tree whose interior node points back at itself.
#[must_use]
pub fn btrfs_cyclic_tree(bytenr: u64) -> Vec<u8> {
    let mut block = vec![0_u8; BTRFS_NODE];
    btrfs_header(&mut block, bytenr, 9, 5, 1, 1);
    // One key pointer, aimed at this very block.
    let at = 101 + 17;
    block[at..at + 8].copy_from_slice(&bytenr.to_le_bytes());
    btrfs_seal(block)
}

/// A leaf holding `items`, each `(key objectid, key type, key offset, payload)`.
#[must_use]
fn btrfs_leaf(
    bytenr: u64,
    generation: u64,
    owner: u64,
    items: &[(u64, u8, u64, Vec<u8>)],
) -> Vec<u8> {
    /// Bytes of a `btrfs_header`, and of one `btrfs_item`. Source: the structs.
    const HEADER: usize = 101;
    const ITEM: usize = 25;

    let mut block = vec![0_u8; BTRFS_NODE];
    btrfs_header(&mut block, bytenr, generation, owner, 0, items.len() as u32);
    // The items grow from the front of the block and their contents from its
    // end.
    let mut payload_at = BTRFS_NODE - HEADER;
    for (index, (objectid, key_type, key_offset, data)) in items.iter().enumerate() {
        let at = HEADER + index * ITEM;
        block[at..at + 8].copy_from_slice(&objectid.to_le_bytes());
        block[at + 8] = *key_type;
        block[at + 9..at + 17].copy_from_slice(&key_offset.to_le_bytes());
        payload_at -= data.len();
        block[at + 17..at + 21].copy_from_slice(&(payload_at as u32).to_le_bytes());
        block[at + 21..at + 25].copy_from_slice(&(data.len() as u32).to_le_bytes());
        block[HEADER + payload_at..HEADER + payload_at + data.len()].copy_from_slice(data);
    }
    btrfs_seal(block)
}

/// Writes a `btrfs_header` into the first 101 bytes of `block`.
fn btrfs_header(block: &mut [u8], bytenr: u64, generation: u64, owner: u64, level: u8, items: u32) {
    block[32..48].copy_from_slice(&BTRFS_FSID);
    block[48..56].copy_from_slice(&bytenr.to_le_bytes());
    block[80..88].copy_from_slice(&generation.to_le_bytes());
    block[88..96].copy_from_slice(&owner.to_le_bytes());
    block[96..100].copy_from_slice(&items.to_le_bytes());
    block[100] = level;
}

/// Recomputes the checksum of the superblock or tree block at `at` in `image`,
/// so that an edited field reaches the reader.
pub fn btrfs_reseal(image: &mut [u8], at: usize) {
    let end = at
        + if at == BTRFS_SUPERBLOCK_AT {
            BTRFS_SECTOR
        } else {
            BTRFS_NODE
        };
    assert!(
        end <= image.len(),
        "block at {at} runs {} bytes past the image",
        end - image.len()
    );
    let checksum = crate::fs::btrfs::crc32c(&image[at + 32..end]);
    image[at..at + 4].copy_from_slice(&checksum.to_le_bytes());
}

/// Stamps a block's CRC-32C into its first four bytes.
fn btrfs_seal(mut block: Vec<u8>) -> Vec<u8> {
    let checksum = crate::fs::btrfs::crc32c(&block[32..]);
    block[0..4].copy_from_slice(&checksum.to_le_bytes());
    block
}
