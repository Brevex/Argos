//! How much of what a disk still holds a scan gives back.
//!
//! Every disk here has had a life before the one it has now. Pictures were
//! copied to it, it was formatted, perhaps for another system, and it was used
//! again. Or something was written into the middle of each picture. The test
//! knows which bytes of each picture are left, and so how many of its pixels a
//! perfect recovery would return. What a scan returns is held against that.
//!
//! No pixel may come back that is not the picture's own, and no file of today
//! may be said to be lost. How bright the end of a picture is whose middle is gone
//! is what its thumbnail tells, and may be a little off. That says to within a row
//! where in the picture something belongs that has a hole on either side, and little
//! may lie in the wrong one. How much does come back is printed under `--nocapture`
//! and held to floors, so that a scan that gets worse fails here.

use std::io::Cursor;
use std::num::NonZeroUsize;
use std::ops::{ControlFlow, Range};

use argos_engine::carve::Scratch;
use argos_engine::carve::decode::decode_rgba;
use argos_engine::carve::entropy::{JpegHeader, ScanSource};
use argos_engine::finding::{ByteOffset, Confidence, Format, PixelImage};
use argos_engine::fixture::images::{Camera, Noise};
use argos_engine::fixture::volumes::{
    APFS_VOLUME, ApfsContainer, BTRFS_DATA, BTRFS_DATA_AT, BTRFS_FILES, BTRFS_TREES,
    BTRFS_TREES_AT, BtrfsVolume, EXT4_BLOCK, EXT4_DATA_AT, EXT4_GROUP, EXT4_ROOT, Ext4Volume,
    FatVolume, FilePlan, NTFS_FILE, NTFS_RECORD, NtfsLayout, NtfsRecord, NtfsVolume, SECTOR, mbr,
};
use argos_engine::fixture::{Collected, Collector};
use argos_engine::{Discard, Medium, ScanConfig, ScanReport, ScanSession};

const MIB: usize = 1 << 20;

/// The one partition of a disk, which begins where every system has put it
/// since 2008, and its size.
const PARTITION_AT: usize = MIB;
const VOLUME: usize = 32 * MIB;

/// What all of the systems here allot, and so what a picture loses at a time.
const CLUSTER: usize = 4096;

/// Where files lie in a volume: between what the systems write at its two ends.
const FILES: Range<usize> = 3 * MIB..VOLUME - 2 * MIB;

/// Where the table of an NTFS volume begins that Windows formatted: two formats
/// of one size put it at the same place. Linux puts it at the front, where most
/// formats write.
const NTFS_TABLE: usize = 2 * MIB;
const MKNTFS_TABLE: usize = 4 * CLUSTER;

/// How far two decodes of the same data may differ.
const TOLERANCE: i32 = 2;

/// What ext4 has at the start of every group.
const GROUP: usize = EXT4_GROUP * EXT4_BLOCK;
const TABLES: usize = EXT4_DATA_AT;

/// How many percent of the units that are left may come back a row too high or too low.
const MOST_BESIDE: usize = 2;

/// What an artifact shows of a picture.
#[derive(Default)]
struct Shown {
    /// For each unit of the picture whether it is there as that has it.
    own: Vec<bool>,
    /// Units that show what the picture has one row further up or down, and those that
    /// show something else. What a decoder puts where nothing was is no picture.
    beside: usize,
    foreign: usize,
}

/// A picture, as it was before anything happened to it.
struct Photo {
    name: String,
    bytes: Vec<u8>,
    pixels: PixelImage,
    /// Where in the file its first unit begins, and where each of them ends.
    places: Vec<usize>,
    /// Units side by side, and the columns and rows of one.
    across: u32,
    unit: (u32, u32),
}

impl Photo {
    /// Picture `index` of an album, of the size and with the tables of one of
    /// two cameras.
    fn take(index: usize, seed: u64) -> Self {
        let sizes = [(1024, 768), (1280, 960), (1600, 1200), (2048, 1536)];
        let (width, height) = sizes[index % sizes.len()];
        let camera = if index % 3 == 2 {
            Camera::PHONE
        } else {
            Camera::COMPACT
        };
        let taken = format!("2008:07:{:02} 15:42:07", 1 + index % 28);
        let seed = (seed + index as u64).wrapping_mul(0x51ED_2A11_0000_0001);
        let bytes = camera.picture(width, height, &taken, seed);
        let pixels = decode_rgba(Format::Jpeg, &bytes).expect("a picture");

        let (src, scratch) = (&mut Cursor::new(&bytes), &mut Scratch::new());
        let (start, limit) = (ByteOffset::new(0), bytes.len() as u64);
        let header = JpegHeader::read(src, start, limit, scratch);
        let (header, data) = header
            .expect("memory has no bad sectors")
            .expect("a header");
        let inside = |at: u64| usize::try_from(at).expect("inside the picture");
        let begins = inside(data.byte_offset());
        let mut places = vec![begins];
        let rest = &bytes[begins..];
        let source = ScanSource {
            src: &mut Cursor::new(rest),
            header: &header,
            limit: rest.len() as u64,
            scratch,
        };
        let whole = source.follow(data, 0, |unit| {
            places.push(begins + inside(unit.next.byte_offset()));
            ControlFlow::Continue(())
        });
        let whole = whole.expect("memory has no bad sectors");
        assert!(whole.is_complete(), "a picture: {whole:?}");
        Self {
            name: format!("IMG_{:04}.JPG", 100 + index),
            bytes,
            pixels,
            places,
            across: header.mcus_per_row(),
            unit: header.mcu_size(),
        }
    }

    fn unit_count(&self) -> usize {
        self.places.len() - 1
    }

    /// Which units are still on `disk` when the pieces of the file lay at `parts`:
    /// those of which every sector is what it was. A unit can begin in the last byte of
    /// the one before.
    fn left(&self, disk: &[u8], parts: &[(usize, usize)]) -> Vec<bool> {
        let mut intact = Vec::new();
        let mut content = self.bytes.as_slice();
        for &(at, len) in parts {
            let (part, rest) = content.split_at(len);
            let pairs = part.chunks(SECTOR).zip(disk[at..][..len].chunks(SECTOR));
            intact.extend(pairs.map(|(was, is)| was == is));
            content = rest;
        }
        let units = self.places.windows(2);
        let sectors = units.map(|unit| (unit[0] - 1) / SECTOR..unit[1].div_ceil(SECTOR));
        let left = sectors.map(|sectors| intact[sectors].iter().all(|is| *is));
        left.collect()
    }

    /// What `artifact` shows of this picture. `None` when it is an image of another size,
    /// as the thumbnail of this one is, or too little of one to show anything.
    fn compare(&self, artifact: &Collected) -> Option<Shown> {
        /// How far off the levels are at the most that a thumbnail tells. Of 859
        /// photographs that real cameras took, one was off by more.
        const TOLD: i32 = 6;

        let picture = decode_rgba(artifact.finding.format, &artifact.bytes)?;
        let size = |picture: &PixelImage| (picture.width(), picture.height());
        if size(&picture) != size(&self.pixels) {
            return None;
        }
        let is_rebuilt = artifact.finding.confidence == Confidence::Rebuilt;
        let told = if is_rebuilt { TOLD } else { 0 };
        let count = u32::try_from(self.unit_count()).expect("a small picture");
        let mut shown = Shown::default();
        for index in 0..count {
            let is_own = self.is_shown(index, &picture, index, told);
            shown.own.push(is_own);
            if is_own || self.is_blank(&picture, index) {
                continue;
            }
            let rows = [index.checked_sub(self.across), Some(index + self.across)];
            let mut rows = rows.into_iter().flatten().filter(|own| *own < count);
            if is_rebuilt && rows.any(|own| self.is_shown(own, &picture, index, told)) {
                shown.beside += 1;
            } else {
                shown.foreign += 1;
            }
        }
        Some(shown)
    }

    /// Whether unit `index` of `picture`, whose levels can be off by what is `told`, shows
    /// what unit `own` of this one does.
    fn is_shown(&self, own: u32, picture: &PixelImage, index: u32, told: i32) -> bool {
        /// By how much the levels are off by different amounts within one unit, because
        /// each of its three colours is rounded.
        const ROUNDED: i32 = 6;

        (0..4).all(|channel| {
            let value = |of: &PixelImage, at: usize| i32::from(of.rgba()[at + channel]);
            let pairs = || {
                let pairs = self.inside(own).zip(self.inside(index));
                pairs.map(|(own, at)| (value(&self.pixels, own), value(picture, at)))
            };
            // Nothing is brighter than white, so at both ends of the scale it does not show
            // how far a level is off.
            let shows = |value: i32| (1..255).contains(&value);
            let off = pairs().filter(|(was, is)| shows(*was) && shows(*is));
            let off = off.map(|(was, is)| is - was);
            let spread = off.clone().max().zip(off.min());
            let is_near = |(was, is): (i32, i32)| (is - was).abs() <= told + TOLERANCE;
            spread.is_none_or(|(most, least)| most - least <= ROUNDED) && pairs().all(is_near)
        })
    }

    /// Whether unit `index` of `picture` has one colour alone.
    fn is_blank(&self, picture: &PixelImage, index: u32) -> bool {
        let mut pixels = self.inside(index).map(|at| &picture.rgba()[at..at + 4]);
        let first = pixels.next().expect("a unit has pixels");
        pixels.all(|pixel| {
            let mut pairs = pixel.iter().zip(first);
            pairs.all(|(own, first)| i32::from(own.abs_diff(*first)) <= TOLERANCE)
        })
    }

    /// Where the pixels of unit `index` lie in a picture of this size. Those at its edge
    /// are left out, whose colours depend on the unit next to it.
    fn inside(&self, index: u32) -> impl Iterator<Item = usize> + Clone + use<> {
        const EDGE: u32 = 2;

        let ((columns, rows), width) = (self.unit, self.pixels.width());
        let (left, top) = (index % self.across * columns, index / self.across * rows);
        let inside = |edge, size| edge + EDGE..edge + size - EDGE;
        let places = inside(top, rows).flat_map(move |row| {
            let columns = inside(left, columns);
            columns.map(move |column| (row, column))
        });
        places.map(move |(row, column)| (row * width + column) as usize * 4)
    }
}

/// Runs `work` for each number below `count` at once.
fn each<T: Send>(count: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
    std::thread::scope(|scope| {
        let work = &work;
        let running: Vec<_> = (0..count)
            .map(|index| scope.spawn(move || work(index)))
            .collect();
        running
            .into_iter()
            .map(|one| one.join().expect("no panic"))
            .collect()
    })
}

/// What compresses no further, as most of what fills a disk.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut noise = Noise::new(seed);
    let byte = |_| u8::try_from(noise.below(256)).expect("below 256");
    (0..len).map(byte).collect()
}

/// How many pieces picture `index` of the album was written in.
fn pieces(index: usize) -> usize {
    if index % 5 == 1 { 2 } else { 1 }
}

/// The file systems a disk has had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum System {
    Ntfs,
    /// NTFS that Linux formatted.
    Mkntfs,
    Ext4,
    Fat32,
    ExFat,
    Btrfs,
    Apfs,
}

impl System {
    /// A volume that holds `files`, and on NTFS and btrfs `before` others that
    /// came to it first.
    fn holding(self, files: &[FilePlan], before: usize) -> Vec<u8> {
        match self {
            Self::Ntfs | Self::Mkntfs => {
                let own = usize::try_from(NTFS_FILE).expect("a small number");
                let records = own + before + files.len();
                let clusters = (records * NTFS_RECORD).div_ceil(CLUSTER) as u64;
                let table = if self == Self::Ntfs {
                    NTFS_TABLE
                } else {
                    MKNTFS_TABLE
                };
                let layout = NtfsLayout {
                    table: vec![((table / CLUSTER) as u64, clusters)],
                    ..NtfsLayout::default()
                };
                let mut volume = NtfsVolume::laid_out(VOLUME, layout);
                for number in 0..before {
                    let record = NtfsRecord::live(&format!("note-{number}.txt"));
                    volume.add(record.attribute(0x80, b"a few words"));
                }
                for file in files {
                    let record = volume.hold(NtfsRecord::live(&file.name), file);
                    volume.add(record);
                }
                volume.into_bytes()
            }
            Self::Ext4 => {
                let mut volume = Ext4Volume::new(VOLUME);
                let folder = volume.folder(EXT4_ROOT, "Pictures");
                for file in files {
                    volume.add(folder, file);
                }
                volume.into_bytes()
            }
            Self::Btrfs => {
                // Every format gives another identity. The trees lie behind what
                // the next one blanks.
                let identity = [u8::from(before > 0); 16];
                let mut volume = BtrfsVolume::new(VOLUME).with_identity(identity);
                volume.remove_chunk(BTRFS_TREES_AT);
                volume.remove_chunk(BTRFS_DATA_AT);
                volume.add_chunk(BTRFS_TREES, FILES.start - 3 * MIB / 4, 3 * MIB / 4);
                volume.add_chunk(BTRFS_DATA, FILES.start, VOLUME - FILES.start);
                let mut held = Vec::new();
                for number in 0..before {
                    held.push(volume.add_inline(&format!("note-{number}.txt"), b"a few words"));
                }
                held.extend(files.iter().map(|file| volume.add(file)));
                let files: Vec<_> = held.iter().collect();
                volume.write(BTRFS_FILES, &files.chunks(8).collect::<Vec<_>>());
                volume.commit();
                volume.into_bytes()
            }
            Self::Apfs => {
                let mut container = ApfsContainer::new(VOLUME);
                let files: Vec<_> = files.iter().map(|file| container.add(file)).collect();
                let files: Vec<_> = files.iter().collect();
                container.write(APFS_VOLUME, &files.chunks(8).collect::<Vec<_>>());
                container.commit();
                container.into_bytes()
            }
            Self::Fat32 | Self::ExFat => panic!("a card is written by `card`"),
        }
    }

    /// The first life of a disk: a volume with `album` in it, and where each
    /// picture lies.
    fn first(self, album: &[Photo]) -> (Vec<u8>, Vec<FilePlan>) {
        match self {
            Self::Fat32 => return card(FatVolume::fat32(VOLUME, CLUSTER), album),
            Self::ExFat => return card(FatVolume::exfat(VOLUME, CLUSTER), album),
            _ => {}
        }
        let mut free = FILES.start;
        let mut take = |len: usize| {
            let len = len.next_multiple_of(CLUSTER);
            if free / GROUP != (free + len) / GROUP {
                free = free.next_multiple_of(GROUP) + TABLES;
            }
            free += len;
            free - len
        };
        let mut plans = Vec::new();
        let mut others = Vec::new();
        for (index, photo) in album.iter().enumerate() {
            let piece = (photo.bytes.len() / pieces(index)).next_multiple_of(CLUSTER);
            let mut parts = Vec::new();
            for part in photo.bytes.chunks(piece) {
                parts.push((take(part.len()), part.len()));
                // Something else comes after every piece.
                let len = (1 + 7 * index % 40) * CLUSTER;
                let name = format!("other-{index}-{}.dat", parts.len());
                let other = FilePlan::new(&name, take(len), len);
                others.push(other.with_content(noise(len, others.len() as u64 + 1)));
            }
            plans.push(FilePlan::fragmented(&photo.name, &parts).with_content(photo.bytes.clone()));
        }
        others.extend(plans.iter().cloned());
        (self.holding(&others, 64), plans)
    }

    /// What a quick format writes, or blanks, where the volume that it makes has
    /// nothing: where each begins, and its length.
    fn blanked(self) -> Vec<(usize, usize)> {
        let at_both_ends = |len| vec![(0, len), (VOLUME - len, len)];
        match self {
            Self::Ntfs | Self::Mkntfs => vec![(0, 8 * 1024)],
            // What the tables do not use is blanked by the first mount.
            Self::Ext4 => (0..VOLUME)
                .step_by(GROUP)
                .map(|group| (group, TABLES))
                .chain([(VOLUME - 64 * 1024, 64 * 1024)])
                .collect(),
            Self::Btrfs => at_both_ends(2 * MIB),
            Self::Fat32 | Self::ExFat | Self::Apfs => Vec::new(),
        }
    }

    /// Makes `disk` one that was formatted with this system and then given
    /// `files`.
    fn format(self, disk: &mut [u8], files: &[FilePlan]) {
        let disk = &mut disk[PARTITION_AT..];
        let volume = self.holding(files, 0);
        for (old, new) in disk.chunks_mut(CLUSTER).zip(volume.chunks(CLUSTER)) {
            if new.iter().any(|byte| *byte != 0) {
                old.copy_from_slice(new);
            }
        }
        let parts = files.iter().flat_map(|file| file.parts.iter().copied());
        for (at, len) in self.blanked().into_iter().chain(parts) {
            disk[at..at + len].copy_from_slice(&volume[at..at + len]);
        }
    }
}

/// The first life of a card: a FAT32 or exFAT `volume`, whose files take the
/// first clusters that are free.
fn card(mut volume: FatVolume, album: &[Photo]) -> (Vec<u8>, Vec<FilePlan>) {
    const ROOT: usize = FatVolume::ROOT;
    volume.write(ROOT, "FIRST.DAT", &noise(FILES.start, 1));
    let folder = volume.folder(ROOT, "DCIM", 2);
    let write = |(index, photo): (usize, &Photo)| {
        let piece = (photo.bytes.len() / pieces(index)).next_multiple_of(CLUSTER);
        // It goes into the holes that others leave.
        let holes: Vec<_> = (1..pieces(index))
            .map(|hole| {
                let seed = (index * 8 + hole) as u64;
                let gone = volume.write(ROOT, "GONE.DAT", &noise(piece, seed));
                volume.write(ROOT, "KEPT.DAT", &noise(9 * CLUSTER, seed + 1));
                gone
            })
            .collect();
        for hole in &holes {
            volume.delete(hole);
        }
        volume.write(folder, &photo.name, &photo.bytes).plan
    };
    let plans = album.iter().enumerate().map(write).collect();
    (volume.into_bytes(), plans)
}

/// What a disk got after its format: files that take `percent` of the volume, in
/// pieces of `run` bytes that lie anywhere in it.
fn later(percent: usize, run: usize, photos: &[Photo]) -> Vec<FilePlan> {
    let mut noisy = Noise::new((percent * run) as u64 + 1);
    let is_free = |at: &usize| (at % GROUP) >= TABLES;
    let mut slots: Vec<usize> = (FILES.start..FILES.end - run)
        .step_by(run)
        .filter(is_free)
        .collect();
    for index in (1..slots.len()).rev() {
        slots.swap(index, noisy.below(index + 1));
    }
    slots.truncate(percent * VOLUME / 100 / run);

    let mut photos = photos.iter();
    let mut files = Vec::new();
    while !slots.is_empty() {
        let index = files.len();
        let photo = (index % 4 == 0).then(|| photos.next()).flatten();
        let (name, content) = match (index % 4, photo) {
            (0, Some(photo)) => (format!("NEW_{index:04}.JPG"), photo.bytes.clone()),
            (1, _) => (
                format!("new-{index}.txt"),
                b"All work and no play. ".repeat(8 * run / 22),
            ),
            (2, _) => (format!("new-{index}.bin"), vec![0; 8 * run]),
            _ => (format!("new-{index}.zip"), noise(8 * run, index as u64 + 1)),
        };
        let taken = slots.len().saturating_sub(content.len().div_ceil(run));
        let slots = slots.split_off(taken);
        let parts: Vec<_> = slots
            .iter()
            .zip(content.chunks(run))
            .map(|(at, part)| (*at, part.len()))
            .collect();
        let len = parts.iter().map(|(_, len)| len).sum();
        files.push(FilePlan::fragmented(&name, &parts).with_content(content[..len].to_vec()));
    }
    files
}

/// Two lives of a disk, and what a scan of it has to give back.
struct History {
    name: &'static str,
    first: System,
    second: System,
    /// Percent of the volume that was written since, and in pieces of how many
    /// bytes.
    written: (usize, usize),
    /// How many pictures come back whole, how many of those have their name and
    /// a date, and what percent of all the pixels left comes back.
    floors: [usize; 3],
}

/// What became of an album.
#[derive(Debug, Default)]
struct Outcome {
    /// Pictures of which every byte is left, and those that came back.
    whole_left: usize,
    whole: usize,
    named: usize,
    /// Units that are left, those that came back, those that did a row too high or too low,
    /// and those of a picture that are not its own.
    units_left: usize,
    units: usize,
    beside: usize,
    foreign: usize,
    /// Files of today that are said to be lost, and images with the name of a
    /// file that was somewhere else.
    accused: usize,
    misnamed: usize,
}

fn scan(disk: &[u8]) -> (Vec<Collected>, ScanReport) {
    let workers = NonZeroUsize::new(2).expect("not zero");
    // The answers decide what counts, and not a clock.
    let config = ScanConfig::builder()
        .workers(workers)
        .reassembly_budget(None)
        .build();
    let views = vec![Cursor::new(disk); workers.get()];
    let medium = Medium::new(views, disk.len() as u64).expect("a medium");
    let mut sink = Collector::new();
    let report = ScanSession::new(config.expect("a valid configuration"))
        .start(medium, &mut sink, &Discard)
        .expect("a scan");
    (sink.artifacts().to_vec(), report)
}

/// Lives `history` with `album`, and says what a scan gives back of it. `others`
/// are pictures of the second life.
fn live(history: &History, album: &[Photo], others: &[Photo]) -> Outcome {
    let (volume, plans) = history.first.first(album);
    let mut disk = vec![0; PARTITION_AT + VOLUME];
    let sector = |at: usize| u32::try_from(at / SECTOR).expect("a small disk");
    disk[..SECTOR].copy_from_slice(&mbr(sector(PARTITION_AT), sector(VOLUME), 7));
    disk[PARTITION_AT..].copy_from_slice(&volume);
    let (percent, run) = history.written;
    let today = later(percent, run, others);
    history.second.format(&mut disk, &today);

    let (artifacts, report) = scan(&disk);
    // Only its volume knows where the pieces of a file lie, so one of today that has
    // some comes back with its name. It is not said to be lost.
    let is_in_pieces = |artifact: &&Collected| {
        let mut files = today.iter().filter(|file| file.parts.len() > 1);
        files.any(|file| artifact.bytes == file.content)
    };
    let recovered = artifacts
        .iter()
        .filter(|artifact| !is_in_pieces(artifact))
        .filter_map(|artifact| artifact.finding.name.as_deref());
    let lost = report.lost_files.iter().map(|file| &*file.name);
    let is_of_today = |name: &&str| today.iter().any(|file| file.name == *name);
    let start = |artifact: &Collected| {
        let at = artifact.finding.start().get();
        usize::try_from(at).expect("a small disk") - PARTITION_AT
    };
    let has = |plan: &FilePlan, at: usize| {
        let mut parts = plan.parts.iter();
        parts.any(|&(start, len)| (start..start + len).contains(&at))
    };
    let is_misnamed = |artifact: &&Collected| {
        let name = artifact.finding.name.as_deref();
        let mut files = plans.iter().chain(&today);
        name.is_some_and(|name| !files.any(|file| file.name == name && has(file, start(artifact))))
    };
    let mut outcome = Outcome {
        accused: recovered.chain(lost).filter(is_of_today).count(),
        misnamed: artifacts.iter().filter(is_misnamed).count(),
        ..Outcome::default()
    };
    for file in &today {
        let theirs = artifacts
            .iter()
            .filter(|artifact| has(file, start(artifact)));
        if let Some(photo) = others
            .iter()
            .find(|photo| photo.bytes.starts_with(&file.content))
        {
            for shown in theirs.filter_map(|artifact| photo.compare(artifact)) {
                outcome.beside += shown.beside;
                outcome.foreign += shown.foreign;
            }
        }
    }
    for (photo, plan) in album.iter().zip(&plans) {
        let parts = plan.parts.iter();
        let parts: Vec<_> = parts.map(|(at, len)| (PARTITION_AT + at, *len)).collect();
        let left = photo.left(&disk, &parts);
        let mut back = vec![false; left.len()];
        let mut whole = None;
        for artifact in &artifacts {
            // What begins in a file of today is its own, whatever was there before.
            let at = start(artifact);
            if !has(plan, at) || today.iter().any(|file| has(file, at)) {
                continue;
            }
            let Some(shown) = photo.compare(artifact) else {
                continue;
            };
            outcome.beside += shown.beside;
            outcome.foreign += shown.foreign;
            back.iter_mut()
                .zip(shown.own)
                .for_each(|(back, own)| *back |= own);
            if artifact.bytes == photo.bytes {
                whole = Some(artifact);
            }
        }
        let count = |units: &[bool]| units.iter().filter(|unit| **unit).count();
        outcome.whole_left += usize::from(left.iter().all(|unit| *unit));
        outcome.units_left += count(&left);
        outcome.units += count(&back);
        if let Some(artifact) = whole {
            let finding = &artifact.finding;
            let times = &finding.timestamps;
            let is_dated = times.created.is_some() || times.modified.is_some();
            outcome.whole += 1;
            outcome.named +=
                usize::from(finding.name.as_deref() == Some(photo.name.as_str()) && is_dated);
        }
    }
    outcome
}

/// Something that was written into the middle of each picture of an album.
struct Written {
    name: &'static str,
    /// By how many bytes the pictures begin behind the clusters that it was written in.
    behind: usize,
    /// So many bytes of it, over what a picture has from the byte `from` on. It is given
    /// the file of a picture of something else.
    what: fn(from: usize, len: usize, other: &[u8]) -> Vec<u8>,
    /// Whether it goes on over the beginning of the next picture, and leaves nothing but
    /// the end of that.
    is_over_the_next: bool,
    /// What percent of the pixels left comes back, of the pictures whose beginning is.
    floor: usize,
}

/// Writes into the middle of every picture of `album`. Says how many percent of the
/// pixels left a scan gives back, and how many units that are not the picture's own.
fn written_into(written: &Written, album: &[Photo], others: &[Vec<u8>]) -> (usize, usize) {
    let mut random = Noise::new(0x51ED_0AB6);
    let mut disk = noise(MIB, 7);
    let mut starts = Vec::new();
    for photo in album {
        disk.resize(disk.len().next_multiple_of(CLUSTER) + written.behind, 0);
        starts.push(disk.len());
        disk.extend(&photo.bytes);
    }
    disk.extend(noise(MIB, 8));
    let data = |index: usize| (starts[index] + album[index].places[0]).div_ceil(CLUSTER);
    let end = |index: usize| (starts[index] + album[index].bytes.len()) / CLUSTER;
    let step = if written.is_over_the_next { 2 } else { 1 };
    for index in (0..album.len()).step_by(step) {
        // Not in the first clusters of its data, nor in the last.
        let (first, last) = (data(index) + 2, end(index) - 4);
        let most = 16 + random.below((last - first) * 2 / 3 - 16);
        let from = first + random.below(last - first - most);
        let to = if written.is_over_the_next {
            let next = data(index + 1);
            next + 1 + random.below((end(index + 1) - next) / 2)
        } else {
            from + most
        };
        let (at, len) = (from * CLUSTER, (to - from) * CLUSTER);
        let what = (written.what)(at - starts[index], len, &others[index]);
        disk[at..at + len].copy_from_slice(&what);
    }

    let (artifacts, _) = scan(&disk);
    let (mut units_left, mut units, mut foreign) = (0, 0, 0);
    for (photo, start) in album.iter().zip(&starts).step_by(step) {
        let left = photo.left(&disk, &[(*start, photo.bytes.len())]);
        let mut its = artifacts
            .iter()
            .filter(|artifact| artifact.finding.start().get() == *start as u64);
        let shown = its.find_map(|artifact| photo.compare(artifact));
        let shown = shown.unwrap_or_default();
        units_left += left.iter().filter(|is| **is).count();
        units += shown.own.iter().filter(|is| **is).count();
        // One hole leaves nothing with one on either side.
        foreign += shown.foreign + shown.beside;
    }
    (units * 100 / units_left, foreign)
}

/// The end of a picture is still its data when its middle is gone. The data of another
/// one decodes there as well as its own did.
#[test]
fn what_is_left_of_pictures_that_something_was_written_into() {
    const PICTURES: usize = 24;

    let nothing = |_, len, _: &[u8]| vec![0; len];
    let anything = |from, len, _: &[u8]| noise(len, from as u64);
    // From its lower half, because one sky goes on like another.
    let a_picture = |from: usize, len: usize, other: &[u8]| {
        let data = other[other.len() / 2 + from % CLUSTER..].iter().cycle();
        data.take(len).copied().collect()
    };
    let written = |name, behind, what, is_over_the_next, floor| Written {
        name,
        behind,
        what,
        is_over_the_next,
        floor,
    };
    let all = [
        written("nothing", 0, nothing, false, 98),
        written("noise", 0, anything, false, 98),
        written("another picture", 0, a_picture, false, 98),
        written("the same on other clusters", 3584, a_picture, false, 98),
        written("noise, up into the next", 0, anything, true, 98),
        written("a picture, up into the next", 0, a_picture, true, 98),
    ];
    let album = each(PICTURES, |index| Photo::take(index, 101));
    let others = each(PICTURES, |index| {
        Camera::COMPACT.picture(2048, 1536, "2008:07:12 15:30:00", 0x0E_0001 + index as u64)
    });
    let outcomes = each(all.len(), |index| {
        written_into(&all[index], &album, &others)
    });
    for (written, (back, foreign)) in all.iter().zip(&outcomes) {
        println!("{:<28} {back:>4}% back, {foreign} foreign", written.name);
    }
    for (written, (back, foreign)) in all.iter().zip(outcomes) {
        assert_eq!(foreign, 0, "{}", written.name);
        assert!(back >= written.floor, "{}: {back}%", written.name);
    }
}

/// What disks have gone through.
fn histories() -> [History; 18] {
    use System::{Apfs, Btrfs, ExFat, Ext4, Fat32, Mkntfs, Ntfs};
    let history = |name, first, second, written, floors| History {
        name,
        first,
        second,
        written,
        floors,
    };
    // A format as ext4 takes the names from an ext4 volume that was there, and one
    // picture from the card. Of another there a level horizon passes for the end of its
    // first piece, for it begins right where a block does.
    [
        history("NTFS, then NTFS", Ntfs, Ntfs, (0, MIB), [16, 16, 100]),
        history("NTFS, then ext4", Ntfs, Ext4, (0, MIB), [16, 16, 100]),
        history("NTFS, then btrfs", Ntfs, Btrfs, (0, MIB), [16, 16, 100]),
        history("mkntfs, then ext4", Mkntfs, Ext4, (0, MIB), [16, 16, 100]),
        history("ext4, then NTFS", Ext4, Ntfs, (0, MIB), [16, 16, 100]),
        history("ext4, then ext4", Ext4, Ext4, (0, MIB), [16, 0, 100]),
        history("btrfs, then ext4", Btrfs, Ext4, (0, MIB), [16, 16, 100]),
        history("btrfs, then btrfs", Btrfs, Btrfs, (0, MIB), [16, 16, 100]),
        history("APFS, then NTFS", Apfs, Ntfs, (0, MIB), [16, 16, 100]),
        history("FAT32, then NTFS", Fat32, Ntfs, (0, MIB), [16, 16, 100]),
        history("exFAT, then ext4", ExFat, Ext4, (0, MIB), [14, 14, 95]),
        history("NTFS twice, 25% written", Ntfs, Ntfs, (25, MIB), [8, 8, 99]),
        history("ext4, NTFS, 50% written", Ext4, Ntfs, (50, MIB), [3, 3, 90]),
        // Years of small files leave holes in many of the pictures. On FAT32 and exFAT
        // these lay on other clusters than the files of today do.
        history(
            "NTFS twice, 10% in 64 KiB",
            Ntfs,
            Ntfs,
            (10, MIB / 16),
            [11, 11, 94],
        ),
        history(
            "NTFS twice, 25% in 64 KiB",
            Ntfs,
            Ntfs,
            (25, MIB / 16),
            [3, 3, 59],
        ),
        history(
            "ext4, NTFS, 25% in 256 KiB",
            Ext4,
            Ntfs,
            (25, MIB / 4),
            [5, 5, 78],
        ),
        history(
            "FAT32, NTFS, 5% in 64 KiB",
            Fat32,
            Ntfs,
            (5, MIB / 16),
            [11, 0, 92],
        ),
        history(
            "exFAT, ext4, 10% in 64 KiB",
            ExFat,
            Ext4,
            (10, MIB / 16),
            [9, 9, 91],
        ),
    ]
}

#[test]
fn what_is_left_of_an_album_after_a_format() {
    let histories = histories();
    let mut album = each(20, |index| Photo::take(index, 1));
    let others = album.split_off(16);
    let outcomes = each(histories.len(), |index| {
        live(&histories[index], &album, &others)
    });

    println!(
        "{:<28} {:>5} {:>5} {:>5} {:>7} {:>7} {:>7} {:>7} {:>7} {:>8}",
        "history",
        "whole",
        "back",
        "named",
        "% left",
        "% back",
        "beside",
        "foreign",
        "accused",
        "misnamed"
    );
    for (history, outcome) in histories.iter().zip(&outcomes) {
        let units: usize = album.iter().map(Photo::unit_count).sum();
        let percent = |part: usize, of: usize| part * 100 / of.max(1);
        println!(
            "{:<28} {:>5} {:>5} {:>5} {:>7} {:>7} {:>7} {:>7} {:>7} {:>8}",
            history.name,
            outcome.whole_left,
            outcome.whole,
            outcome.named,
            percent(outcome.units_left, units),
            percent(outcome.units, outcome.units_left),
            outcome.beside,
            outcome.foreign,
            outcome.accused,
            outcome.misnamed,
        );
    }
    for (history, outcome) in histories.iter().zip(&outcomes) {
        assert_eq!(outcome.foreign, 0, "{}: {outcome:?}", history.name);
        let is_beside = outcome.beside * 100 > outcome.units_left * MOST_BESIDE;
        assert!(!is_beside, "{}: {outcome:?}", history.name);
        assert_eq!(outcome.accused, 0, "{}: {outcome:?}", history.name);
        assert_eq!(outcome.misnamed, 0, "{}: {outcome:?}", history.name);
        let back = [
            outcome.whole,
            outcome.named,
            outcome.units * 100 / outcome.units_left.max(1),
        ];
        let is_enough = back
            .iter()
            .zip(history.floors)
            .all(|(back, floor)| *back >= floor);
        assert!(
            is_enough,
            "{}: {back:?} of {:?}",
            history.name, history.floors
        );
    }
}
