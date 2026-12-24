//! Partition tables, filesystem metadata and what earlier filesystems left.
//!
//! [`volumes`] finds where the filesystems are, the current ones and those a
//! later format only partly overwrote. The modules named after a filesystem
//! ([`ntfs`], [`ext4`], [`fat`], [`apfs`], [`btrfs`]) recover its deleted
//! files: names, times and where the content lay.
//!
//! What none of this can do: content overwritten by later writes is gone,
//! `TRIM`med SSD blocks read as zeros, and a file whose metadata is gone too is
//! only reachable by carving.
//!
//! Every byte parsed here is untrusted. The checked reads in this file return
//! `Option`, so a field that runs off the end of a buffer fails the parse of
//! its own structure and nothing else (`A-UNTRUSTED-ONDISK`, `A-PARSER-SAFE`).
//! A sector that does not read is no different from a damaged one: what it held
//! is missing, and nothing more. The sweep of the surface lists it in the
//! manifest.

use std::collections::HashSet;
use std::collections::btree_map::{BTreeMap, Entry};
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::finding::{ByteOffset, ByteRange, Confidence, Spans, Timestamps, read_up_to, unix};

pub mod apfs;
pub mod btrfs;
pub mod ext4;
pub mod fat;
pub mod ntfs;
pub mod volumes;

/// Filesystem family a volume belongs to.
///
/// [`FsKind::Ext4`] covers ext2 and ext3 as well; [`FsKind::Apfs`] is the
/// container, not a volume inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FsKind {
    Ntfs,
    Ext4,
    Fat12,
    Fat16,
    Fat32,
    ExFat,
    Apfs,
    Btrfs,
}

impl FsKind {
    /// Bytes from the beginning of a volume to its first anchor, the one that
    /// formatting always writes.
    pub(crate) const fn anchor_offset(self) -> u64 {
        match self {
            Self::Ext4 => ext4::SUPERBLOCK_OFFSET,
            Self::Btrfs => btrfs::MIRROR_OFFSETS[0],
            Self::Ntfs | Self::Fat12 | Self::Fat16 | Self::Fat32 | Self::ExFat | Self::Apfs => 0,
        }
    }
}

impl fmt::Display for FsKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// Whether a volume is one of today.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// The last that was written where a partition begins.
    Current,
    /// Left behind by an earlier format, and found by reading the surface. It
    /// has lost every file it had.
    Residual,
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

/// A located filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Volume {
    /// Filesystem family.
    pub kind: FsKind,
    /// Whether the volume is current or residue of an earlier format.
    pub origin: Origin,
    /// Bytes of the medium the volume covers.
    #[serde(flatten)]
    pub range: ByteRange,
    /// Bytes in the unit this filesystem allocates in: cluster or block. Zero
    /// when the volume does not state a usable one.
    ///
    /// The fragments of a file begin and end where such a unit does, so a
    /// search for them need not look elsewhere.
    pub allocation_bytes: u64,
    /// Bytes from the volume's start to its first unit. Only FAT and exFAT have
    /// any: they count clusters from behind their tables.
    #[serde(default, skip_serializing_if = "starts_at_once")]
    pub allocation_offset: u64,
    /// When it was formatted, when it says so. NTFS, ext4 and btrfs do.
    #[serde(
        rename = "formatted_unix",
        with = "unix",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub formatted: Option<SystemTime>,
}

/// Whether the units of a volume are counted from its start, which a manifest
/// does not mention.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the signature serde calls"
)]
const fn starts_at_once(allocation_offset: &u64) -> bool {
    *allocation_offset == 0
}

impl Volume {
    /// Where its clusters lie.
    #[must_use]
    pub fn layout(&self) -> Layout {
        let start = self.range.start.get();
        Layout {
            start: ByteOffset::new(start.saturating_add(self.allocation_offset)),
            cluster_bytes: self.allocation_bytes,
        }
    }

    /// A volume that is not known to be the one of today where it lies.
    pub(crate) fn residual(
        kind: FsKind,
        start: ByteOffset,
        bytes: u64,
        allocation_bytes: u64,
    ) -> Self {
        Self {
            kind,
            origin: Origin::Residual,
            range: ByteRange::new(start, bytes),
            allocation_bytes,
            allocation_offset: 0,
            formatted: None,
        }
    }
}

/// Where the first cluster of a volume lies and how large they are. A file says
/// which clusters it has, and this says where on the medium they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Layout {
    /// Where the first cluster begins on the medium.
    pub start: ByteOffset,
    /// Bytes of a cluster.
    pub cluster_bytes: u64,
}

impl Layout {
    /// That of the volume with clusters of `cluster_bytes` in which the one that
    /// has `before` others in front of it lies at `at`.
    fn of_cluster(before: u64, cluster_bytes: u64, at: ByteOffset) -> Option<Self> {
        let before = before.checked_mul(cluster_bytes)?;
        Some(Self {
            start: ByteOffset::new(at.get().checked_sub(before)?),
            cluster_bytes,
        })
    }

    /// Where the cluster begins that has `before` others in front of it.
    fn cluster_at(self, before: u64) -> Option<ByteOffset> {
        let before = before.checked_mul(self.cluster_bytes)?;
        self.start.checked_add(before)
    }
}

/// What the metadata of a volume says about its files.
///
/// A residual volume is read as it was when a later format took its place.
#[derive(Debug, Default)]
pub struct Files {
    /// Those that were deleted.
    pub deleted: Vec<KnownFile>,
    /// Those that the volume has. A residual one lost them with that format.
    pub existing: Vec<KnownFile>,
    /// Bytes of the medium that the files have which are not deleted. Where a
    /// deleted one lay, one of these can have written since.
    pub in_use: Spans,
}

/// A file as filesystem metadata describes it, whether or not it is still there.
///
/// `Debug` redacts the name and the folder: names read off a medium are
/// identifying content (`A-NO-CONTENT-IN-LOGS`).
#[derive(Clone, PartialEq, Eq)]
pub struct KnownFile {
    /// File name, when one survived.
    pub name: Option<String>,
    /// The folder it was in, when that is known: a path from the root of its
    /// volume, or without a slash in front from the first folder that is known.
    pub folder: Option<Arc<str>>,
    /// Timestamps the metadata carries.
    pub timestamps: Timestamps,
    /// File size in bytes the metadata claims.
    pub size: u64,
    /// Content extents, absolute in the medium, in file order. Empty when nothing
    /// says where it lies.
    pub extents: Vec<ByteRange>,
    /// Evidence tier of this recovery.
    pub confidence: Confidence,
    /// The filesystem object the metadata came from: where its MFT record lay,
    /// its inode number or its first cluster (A-PROVENANCE).
    pub source_object: Option<u64>,
}

impl fmt::Debug for KnownFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KnownFile")
            .field("name", &self.name.as_ref().map(|_| "<redacted>"))
            .field("folder", &self.folder.as_ref().map(|_| "<redacted>"))
            .field("timestamps", &self.timestamps)
            .field("size", &self.size)
            .field("extents", &self.extents)
            .field("confidence", &self.confidence)
            .field("source_object", &self.source_object)
            .finish()
    }
}

/// A picture or a film that was on the medium and that nothing brought back under
/// its name.
///
/// It says that the file existed, and nothing about any bytes
/// (`A-CONFIDENCE-HONEST`). `Debug` redacts what that of [`KnownFile`] does.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostFile {
    /// File name. The first manifests that had such files left it out of one
    /// whose record had none, which is then empty here.
    #[serde(default)]
    pub name: String,
    /// The folder it was in, as [`KnownFile::folder`] says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<Arc<str>>,
    /// File size in bytes.
    pub size: u64,
    /// When it was made, last written and deleted.
    #[serde(flatten)]
    pub timestamps: Timestamps,
    /// What it is known from: where its MFT record, its entry in an index or the
    /// folder that listed it lay, its inode number or its first cluster.
    #[serde(default, alias = "record_at", skip_serializing_if = "Option::is_none")]
    pub source_object: Option<u64>,
}

impl fmt::Debug for LostFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LostFile")
            .field("name", &"<redacted>")
            .field("folder", &self.folder.as_ref().map(|_| "<redacted>"))
            .field("size", &self.size)
            .field("timestamps", &self.timestamps)
            .field("source_object", &self.source_object)
            .finish()
    }
}

/// How the names of pictures end, and in the last row those of films. It is more
/// than this tool brings back: that a picture was there is worth knowing even when
/// its bytes are not found.
const PICTURES: [&str; 35] = [
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "webp", "tif", "tiff", //
    "heic", "heif", "dng", "cr2", "cr3", "crw", "nef", "nrw", "arw", "sr2", //
    "orf", "raf", "rw2", "pef", "srw", //
    "avi", "mov", "mp4", "m4v", "mpg", "mpeg", "wmv", "3gp", "3g2", "m2ts",
];

/// Whether `name` is that of a picture or a film.
pub(crate) fn is_picture(name: &str) -> bool {
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    extension.is_some_and(|extension| {
        let mut known = PICTURES.iter();
        known.any(|known| extension.eq_ignore_ascii_case(known))
    })
}

/// The finest step a structure can begin at, and the least that a medium reads.
const SECTOR: usize = 512;

/// Largest single structure any parser here reads in one call.
///
/// Every structure Argos interprets is far smaller, the biggest being an ext4
/// block of 64 KiB. This is what stops a corrupt size field from turning one
/// read into a multi-terabyte allocation (`A-BOUNDED-ALLOC`).
const MAX_READ_BYTES: usize = 8 * 1024 * 1024;

/// What crafted trees can cost a reader that holds what they lead to
/// (`A-BOUNDED-ALLOC`). Of the trees of today: the blocks known, and as many
/// files; the blocks read to learn them, and those waiting to be. Of what is
/// deleted: each kind of fact, and the extents of one file.
///
/// Eight million blocks are 128 GiB of btrfs trees and 32 GiB of APFS ones.
const MAX_HELD: usize = 1 << 23;
const MAX_FOLLOWED: usize = 1 << 17;
const MAX_WAITING: usize = 1 << 20;
const MAX_LOST: usize = 1 << 20;
const MAX_PIECES: usize = 4096;

/// Most files that are held of one volume (`A-BOUNDED-ALLOC`). A system that was
/// used for years has less than half of that.
const MAX_FILES: usize = 1 << 22;

/// Most folders that one can be in, and longest path of one in bytes
/// (`A-BOUNDED-ALLOC`). Nearly every program for Windows ends at 260 characters.
const MAX_DEPTH: usize = 64;
const MAX_PATH_BYTES: usize = 1024;

/// The paths of folders, each held once however many files are in it.
#[derive(Default)]
struct Paths(HashSet<Arc<str>>);

impl Paths {
    /// The path of `folder`. `up` says what a folder is called and which one it is
    /// in, if that is known. A root is called nothing.
    ///
    /// A path that begins at a root has a slash in front, and any other begins at
    /// the first folder that is known. There is none when nothing is known of
    /// `folder` itself, and none that goes on for ever (`A-UNTRUSTED-ONDISK`).
    fn of<'a, K>(
        &mut self,
        folder: &K,
        up: impl Fn(&K) -> Option<(&'a str, K)>,
    ) -> Option<Arc<str>> {
        let mut names = Vec::new();
        let mut bytes = 0;
        let mut next = up(folder);
        while let Some((name, within)) = next {
            names.push(name);
            bytes += name.len() + 1;
            if names.len() > MAX_DEPTH || bytes > MAX_PATH_BYTES {
                return None;
            }
            next = up(&within).filter(|_| !name.is_empty());
        }
        names.reverse();
        let path = match names.as_slice() {
            [] => return None,
            [""] => "/".to_owned(),
            names => names.join("/"),
        };
        if let Some(held) = self.0.get(path.as_str()) {
            return Some(Arc::clone(held));
        }
        let path: Arc<str> = path.into();
        self.0.insert(Arc::clone(&path));
        Some(path)
    }
}

/// Reads exactly `len` bytes at absolute `offset` into the reused `buf`, and
/// says whether it has them.
///
/// It has none when the medium ends first or refuses to read, and none when
/// `len` exceeds [`MAX_READ_BYTES`]: a request that large comes from a corrupt
/// size field.
fn read_at<R: Read + Seek>(src: &mut R, offset: u64, len: usize, buf: &mut Vec<u8>) -> bool {
    buf.clear();
    if len > MAX_READ_BYTES {
        return false;
    }
    buf.resize(len, 0);
    read_up_to(src, offset, buf).is_ok_and(|filled| filled == len)
}

/// Reads `len` bytes in pieces and hands each to `take`, with how far in it
/// begins, until `take` returns `false`.
///
/// `copies` are the offsets where the medium holds them, once or several times.
/// What reads in none of them is left out, `unit` bytes at a time.
fn read_pieces<R: Read + Seek>(
    src: &mut R,
    copies: &[u64],
    len: u64,
    unit: usize,
    mut take: impl FnMut(u64, &[u8]) -> bool,
) {
    /// Large enough for a long table to be read as one.
    const PIECE_BYTES: usize = 64 * 1024;

    let mut read = |at: u64, len: usize, buf: &mut Vec<u8>| {
        let mut places = copies.iter().filter_map(|start| start.checked_add(at));
        places.any(|from| read_at(src, from, len, buf))
    };
    let mut buf = Vec::new();
    for at in (0..len).step_by(PIECE_BYTES) {
        let left = usize::try_from(len - at).unwrap_or(usize::MAX);
        let piece = left.min(PIECE_BYTES);
        if read(at, piece, &mut buf) {
            if !take(at, &buf) {
                return;
            }
            continue;
        }
        for skip in (0..piece).step_by(unit) {
            let at = at + skip as u64;
            if read(at, unit.min(piece - skip), &mut buf) && !take(at, &buf) {
                return;
            }
        }
    }
}

/// Appends the `len` bytes at `at` to `buf`, with zeros for what does not read.
fn append<R: Read + Seek>(src: &mut R, at: u64, len: u64, buf: &mut Vec<u8>) {
    let start = buf.len();
    buf.resize(start + usize::try_from(len).unwrap_or(0), 0);
    let new = &mut buf[start..];
    read_pieces(src, &[at], len, SECTOR, |from, piece| {
        let from = usize::try_from(from).unwrap_or(usize::MAX);
        if let Some(rest) = new.get_mut(from..)
            && let Some(place) = rest.get_mut(..piece.len())
        {
            place.copy_from_slice(piece);
        }
        true
    });
}

/// Hands `take` the blocks of `len` bytes at `places`, which ascend, each with
/// where it lies. What does not read is zero.
///
/// Those that lie near one another are read at once: a hard disk takes as long
/// to go to a block as to read on for a megabyte.
fn read_blocks<R: Read + Seek>(
    src: &mut R,
    places: &[ByteOffset],
    len: usize,
    mut take: impl FnMut(ByteOffset, &[u8]),
) {
    const NEAR_BYTES: u64 = 1024 * 1024;

    let mut buf = Vec::new();
    let mut left = places;
    while let Some(first) = left.first() {
        let is_near = |at: &ByteOffset| at.get() - first.get() < NEAR_BYTES;
        let (near, after) = left.split_at(left.partition_point(is_near));
        let last = near.last().unwrap_or(first).get();
        buf.clear();
        append(src, first.get(), last - first.get() + len as u64, &mut buf);
        for &at in near {
            let skip = usize::try_from(at.get() - first.get()).unwrap_or(usize::MAX);
            if let Some(block) = buf.get(skip..).and_then(|rest| rest.get(..len)) {
                take(at, block);
            }
        }
        left = after;
    }
}

/// The `N` bytes of `buf` at `at`, when it holds that many.
fn array<const N: usize>(buf: &[u8], at: usize) -> Option<[u8; N]> {
    buf.get(at..)?.first_chunk().copied()
}

fn u16_le(buf: &[u8], at: usize) -> Option<u16> {
    array(buf, at).map(u16::from_le_bytes)
}

fn u32_le(buf: &[u8], at: usize) -> Option<u32> {
    array(buf, at).map(u32::from_le_bytes)
}

fn u64_le(buf: &[u8], at: usize) -> Option<u64> {
    array(buf, at).map(u64::from_le_bytes)
}

fn u32_be(buf: &[u8], at: usize) -> Option<u32> {
    array(buf, at).map(u32::from_be_bytes)
}

/// A UTF-16LE name of at most `max_chars` units, up to the first zero.
///
/// Units that are not valid decode lossily, and the cap bounds the allocation
/// whatever length the medium states (`A-BOUNDED-ALLOC`).
fn utf16le_name(raw: &[u8], max_chars: usize) -> Option<String> {
    let (units, _) = raw.as_chunks::<2>();
    let units: Vec<u16> = units
        .iter()
        .take(max_chars)
        .map(|unit| u16::from_le_bytes(*unit))
        .take_while(|&unit| unit != 0)
        .collect();
    (!units.is_empty()).then(|| String::from_utf16_lossy(&units))
}

/// A time counted from the Unix epoch, where zero means none was recorded.
fn unix_time(since_epoch: Duration) -> Option<SystemTime> {
    if since_epoch.is_zero() {
        return None;
    }
    SystemTime::UNIX_EPOCH.checked_add(since_epoch)
}

/// The content of a file, put together from its pieces.
///
/// It ends where the file does: a filesystem allots whole blocks, and the rest
/// of the last one was never part of the file. It also ends before the first
/// gap, because what follows one would move to where it never was in the file
/// (`A-CONFIDENCE-HONEST`).
#[derive(Debug)]
struct Pieces {
    /// Where the medium holds them, in the order of the file.
    extents: Vec<ByteRange>,
    /// Bytes of the file so far, which is where the next piece begins.
    len: u64,
    /// Bytes the file has.
    size: u64,
}

impl Pieces {
    const fn of(size: u64) -> Self {
        Self {
            extents: Vec::new(),
            len: 0,
            size,
        }
    }

    /// Adds `piece`, whose content begins `at` bytes into the file, when it is
    /// the next one. What follows the last piece on the medium as well becomes
    /// one with it, because the same bytes are always the same extents.
    fn push(&mut self, at: u64, piece: ByteRange) {
        let len = piece.len.min(self.size - self.len);
        if at != self.len || len == 0 {
            return;
        }
        self.len += len;
        match self.extents.last_mut() {
            Some(last) if last.end() == Some(piece.start) => last.len += len,
            _ => self.extents.push(ByteRange::new(piece.start, len)),
        }
    }

    const fn is_whole(&self) -> bool {
        self.len == self.size
    }
}

/// Keeps `value` for `key`, unless what is there is as new.
///
/// A tree that is changed is written again, so former blocks say the same of a
/// file several times.
fn keep<K: Ord, A: PartialOrd, V>(kept: &mut BTreeMap<K, (A, V)>, key: K, age: A, value: V) {
    let is_full = kept.len() >= MAX_LOST;
    match kept.entry(key) {
        Entry::Vacant(place) if !is_full => {
            place.insert((age, value));
        }
        Entry::Occupied(mut held) if held.get().0 < age => {
            held.insert((age, value));
        }
        _ => {}
    }
}

/// `extents` up to the first that overlaps an earlier one or runs past the end of
/// the medium.
///
/// A filesystem allots each block of its own tables to one place in them. One
/// whose table claims the same blocks twice is damaged or crafted, and what they
/// hold is read once however often it is claimed. What would come after a gap is
/// left out with it, because a table counts what it holds from its start.
fn each_once<S: Seek>(src: &mut S, extents: Vec<ByteRange>) -> Vec<ByteRange> {
    let medium_len = src.seek(SeekFrom::End(0)).unwrap_or(0);
    let mut claimed = Spans::default();
    let mut kept = Vec::with_capacity(extents.len());
    for extent in extents {
        let left = medium_len.saturating_sub(extent.start.get());
        let held = ByteRange::new(extent.start, extent.len.min(left));
        if !claimed.add(held) {
            break;
        }
        kept.push(held);
        if held.len < extent.len {
            break;
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use super::{MAX_DEPTH, MAX_PATH_BYTES, Paths, Pieces, each_once};
    use crate::finding::{ByteOffset, ByteRange};

    /// The path of `folder` among `known` ones, each a number, a name and the
    /// number of the folder it is in.
    fn path(paths: &mut Paths, known: &[(usize, &str, usize)], folder: usize) -> Option<Arc<str>> {
        paths.of(&folder, |number| {
            let mut known = known.iter();
            let (_, name, within) = known.find(|(known, ..)| known == number)?;
            Some((*name, *within))
        })
    }

    #[test]
    fn a_path_begins_at_the_root_or_at_the_first_folder_that_is_known() {
        let known = [
            (1, "", 1),
            (2, "Photos", 1),
            (3, "2008", 2),
            (5, "Beach", 4),
            (6, "Morning", 5),
        ];
        let paths = &mut Paths::default();
        for (folder, expected) in [
            (1, Some("/")),
            (2, Some("/Photos")),
            (3, Some("/Photos/2008")),
            (4, None),
            (5, Some("Beach")),
            (6, Some("Beach/Morning")),
        ] {
            assert_eq!(path(paths, &known, folder).as_deref(), expected);
        }

        // However many files are in one, its path is held once.
        let [one, other] = [3, 3].map(|folder| path(paths, &known, folder).expect("a path"));
        assert!(Arc::ptr_eq(&one, &other));
    }

    #[test]
    fn folders_that_are_in_each_other_have_no_path() {
        let paths = &mut Paths::default();
        assert_eq!(path(paths, &[(1, "itself", 1)], 1), None);
        assert_eq!(path(paths, &[(1, "one", 2), (2, "other", 1)], 1), None);
        // Nor have more of them, or longer names, than there can be.
        let deep = |folders| {
            let known: Vec<_> = (0..folders)
                .map(|folder| (folder, "a", folder + 1))
                .collect();
            path(&mut Paths::default(), &known, 0)
        };
        assert!(deep(MAX_DEPTH).is_some());
        assert_eq!(deep(MAX_DEPTH + 1), None);
        let long = "a".repeat(MAX_PATH_BYTES);
        assert!(path(paths, &[(1, &long[1..], 2)], 1).is_some());
        assert_eq!(path(paths, &[(1, &long, 2)], 1), None);
    }

    #[test]
    fn a_file_ends_before_its_first_gap_and_at_its_size() {
        let held = |at, len| ByteRange::new(ByteOffset::new(at), len);

        let mut content = Pieces::of(100);
        content.push(0, held(5000, 30));
        content.push(30, held(5030, 10));
        content.push(60, held(6000, 40));
        assert_eq!(content.extents, [held(5000, 40)], "20 bytes are missing");

        content.push(40, held(7000, 4096));
        content.push(100, held(8000, 4096));
        assert_eq!(content.extents, [held(5000, 40), held(7000, 60)]);
        assert!(content.is_whole());
    }

    #[test]
    fn a_table_is_read_up_to_the_first_piece_that_cannot_be_its_own() {
        // Without a piece in the middle, all that follows would be counted from
        // a wrong place.
        let held = |at, len| ByteRange::new(ByteOffset::new(at), len);
        let (first, last) = (held(0, 100), held(200, 100));
        for (second, expected) in [
            (held(300, 100), vec![first, held(300, 100), last]),
            (held(50, 100), vec![first]),
            (held(1000, 100), vec![first]),
            (held(950, 100), vec![first, held(950, 50)]),
        ] {
            let medium = &mut Cursor::new([0; 1000]);
            let read = each_once(medium, vec![first, second, last]);
            assert_eq!(read, expected, "{second:?}");
        }
    }
}
