# Architecture

Argos is two programs and three libraries. The libraries do not know each
other: the `argos` program joins them.

```
    argos_ui                         argos
    the window                       the terminal, and the engine process
        │                              │              │              │
        └────────►  argos_ipc  ◄───────┘              ▼              ▼
                    what the two say            argos_engine    argos_device
                    to each other               the recovery    the disks,
                                                                read only
```

## From a disk to a picture

1. **Open.** A job in [jobs.rs](../crates/argos/src/jobs.rs) opens the disk, or
   a file holding the image of one, as a read-only
   [`Source`](../crates/argos_device/src/lib.rs). It opens one per worker
   and hands them to a
   [`ScanSession`](../crates/argos_engine/src/lib.rs), which can be paused
   and cancelled. A failing disk is copied first, with `argos acquire`: it reads
   what is easy before what is not, and notes in a map beside the image what it
   has ([acquire.rs](../crates/argos_device/src/acquire.rs)). The copy goes on
   from there after any stop. The scan of an image takes from the map what the
   copy did not read, so that it counts as damage and not as zeros.
2. **Sweep.** One thread reads the medium from end to end, once. Workers look
   in what it read for the signatures of images
   ([carve.rs](../crates/argos_engine/src/carve.rs)) and for the structures of
   file systems, earlier ones included
   ([fs.rs](../crates/argos_engine/src/fs.rs)). These are known by what they say
   of themselves and never by where they lie, because a quick format writes over
   the beginning of a volume and leaves the rest. The workers also note
   where it is blank and where it holds the data of a JPEG
   ([carve.rs](../crates/argos_engine/src/carve.rs)). What waits between the
   reader and the workers stays under 16 MiB, so that it fits in the cache of the
   processor: with 64 MiB the sweep ran at half the speed. What does not read is
   narrowed down to the blocks of 4 KiB that fail, in growing steps: a thousand
   of them in a row cost eleven failed reads.
3. **File systems.** Each volume is asked for the files that are gone
   ([fs/](../crates/argos_engine/src/fs)). Of one of today these are the files
   it has deleted. Of one that a format took the place of, they are all it had.
   This is the best evidence there is: it gives the name, the folder, the dates
   and every piece of the file. What the volumes of today have in use is asked
   first, since no earlier file can have those bytes any more. A deleted file in
   which no image begins is not read: a volume can have a hundred thousand of
   them, and a hard disk moves its head for each.
4. **Validation.** Every signature is followed to the end of its image, or to
   the point where the image breaks
   ([jpeg.rs](../crates/argos_engine/src/carve/jpeg.rs),
   [png.rs](../crates/argos_engine/src/carve/png.rs)). The segments of a JPEG do
   not tell whether its data is a picture, so that is decoded
   ([entropy.rs](../crates/argos_engine/src/carve/entropy.rs)). It is whole only
   when every unit that its header states decodes and the end marker is behind the
   last one. Of some volumes only
   folders or the records of files are left, and nothing that says where they
   began. Once the length of every image is known, the files that have these
   lengths say it, when more of them agree than chance would bring together on
   one medium in a thousand
   ([filesystem.rs](../crates/argos_engine/src/pipeline/filesystem.rs)).
5. **Reassembly.** The JPEG data that nothing has is read once, and what every
   place of it shows is kept in memory, without the quantizers. So one reading
   serves all photographs that share their Huffman tables, whatever their
   quality ([runs.rs](../crates/argos_engine/src/carve/runs.rs)). Each photograph
   that breaks off is held against all of these places, at any distance and in
   any order ([join.rs](../crates/argos_engine/src/carve/join.rs)). The decoder
   cannot tell two photographs of one camera apart, so the picture has to: the
   thumbnail in the header and the row above say what comes next
   ([evidence.rs](../crates/argos_engine/src/carve/evidence.rs)). Neither is
   exact, and a wall goes on like a wall wherever it comes from. So what counts
   is how much more likely they make the data than the windows before it do, in
   the same data. The numbers there were chosen on 210 photographs, most of them
   of a camera of their own, cut at random into pieces that were then mixed. How
   each limit was measured is in the comments of commit `f844fb4`. Two shots of
   one scene look alike to both, and the pixels on both sides of a join tell them
   apart ([raster.rs](../crates/argos_engine/src/carve/raster.rs)). When two
   places tell as much, neither is taken and the manifest names both. Files are
   stored in whole clusters, so a piece is looked for only where one of these
   begins. The number of units is asked last: a photograph that ends with another
   one than its header states goes back to where its pixels are torn, or else to
   its weakest join. Of a photograph that does not get whole, the part that is
   sure is kept. When some of it was written over, the rest is put around that,
   with grey for what is gone
   ([rebuild.rs](../crates/argos_engine/src/carve/rebuild.rs)). The end is
   counted back from the last unit. The thumbnail says that it is the
   photograph's own, and so does the number of bytes in between. Where less than
   a row is gone, the lines above and below the hole say how much. The place of
   any other piece between two holes is where the thumbnail shows it. Where such
   a piece begins and ends its pixels say
   ([compose.rs](../crates/argos_engine/src/carve/compose.rs)). With nothing
   behind the first hole the beginning is reported as partial. Broken images
   below the least size are not searched for: on a used disk the thumbnail caches
   outnumber the photographs a hundred to one. What nobody has then are pieces of
   photographs whose header is gone. Each is shown as a picture of its own, with
   the header of another photograph or the one that most cameras write
   ([graft.rs](../crates/argos_engine/src/carve/graft.rs)). The halves of two
   photographs that lie one behind the other can pass for a whole one, so those
   that validated are asked for their pixels too, and searched for like the
   others when these are torn. Where two photographs come to the same bytes, the
   one with the surer joins has them, and the other is put together again
   without. Every worker starts from the same claims, which change only between
   two rounds, so any number of them gives the same result
   ([reassembly.rs](../crates/argos_engine/src/pipeline/reassembly.rs)). The
   chunks of a PNG prove their joins by checksum
   ([png.rs](../crates/argos_engine/src/carve/png.rs)). Thousands of places are
   tried for each, so its part of the disk is read once and they are tried in
   memory.
6. **Report.** Findings of the same bytes become one: the one with a name, or
   else the one with the best evidence. Each ends before the first byte that did
   not read, and one that lies inside another at least as strong is left out.
   Then each is read again, hashed, labelled
   ([triage.rs](../crates/argos_engine/src/triage.rs)) and written by the
   [`Store`](../crates/argos_engine/src/store.rs), which records all of them in
   `manifest.json`. What fits in memory is written from the bytes that were
   hashed. The rest is read twice, and the scan ends when the disk gives other
   bytes the second time.
   A scan that was cancelled still writes what it found, until it is cancelled
   again. Small ones are not written, but for the thumbnail of a photograph that
   did not come back whole, which can be all that shows it. A balance there says
   what every byte of the disk is. The JPEG data in it that belongs to nothing is
   what can be left of pictures that did not come back. An inventory lists which
   ones these are, by the folder they were in: file systems name far more files
   than they left the bytes of
   ([output.rs](../crates/argos_engine/src/pipeline/output.rs)). A name and a
   size are one file there, whatever the folder. It also says which file a
   picture without a name probably was: the one of its size that was written when
   the camera took it. The clock of the camera may be that of any time zone, and
   a picture that states no date gets no name. The volumes that were found are
   there with the days they were formatted, as far as they say it, which is the
   history of the disk.

[pipeline.rs](../crates/argos_engine/src/pipeline.rs) runs steps 2 to 6 in this
order. The sweep and the validation are in it. The others are beside it in
[pipeline/](../crates/argos_engine/src/pipeline): the file systems in
`filesystem.rs`, the reassembly in `reassembly.rs`, and the report in `output.rs`.

The window takes the same path. It starts `argos serve` as a child process,
sends it the commands a terminal has, and draws what it answers
([below](#what-the-engine-and-the-window-say-to-each-other)). Every scan writes
`scan.log` beside what it recovers, line by line as it goes: its stages,
its counts and the limits it reached, and nothing that was recovered. So a run
of hours can be followed, and one that was killed still tells how far it came.

**To learn the code,** read
[finding.rs](../crates/argos_engine/src/finding.rs) first, because it holds the
words everything else uses. Then `lib.rs`, `pipeline.rs`, and the stage you care
about. The code has no comments: a name says what a thing is, and this page says why.
The few that are left do something. A lint asks for `// SAFETY:`, the `///` in
[main.rs](../crates/argos/src/main.rs) are the text of `--help`, and `svelte-ignore`
speaks to a compiler.

## What the engine and the window say to each other

`argos serve` ([serve.rs](../crates/argos/src/serve.rs)) reads one JSON-RPC 2.0
request from each line of its standard input, and writes replies and
notifications to its standard output, one to a line. The first call agrees on
the version of the format, `SCHEMA_VERSION` in
[lib.rs](../crates/argos_ipc/src/lib.rs). It goes up whenever a window of the
version before could misread this one, which a new optional field does not cause.

One job runs at a time, in a thread of its own, so that the next line can pause
or stop it. Two readers at once would double the wear on a disk that may be
failing.

Progress is pushed, and no call asks for it. To store small pictures makes more
than ten thousand events a second, and a window that has to draw each of them
stops drawing. So a figure waits up to a tenth of a second and gives its place to
a newer one, which says all that it did, because all figures count from the
beginning. The beginning and the end of a stage go out at once. After a second
of silence the last figure is said again, or a long stage would look like an
engine that stopped.

An engine that fails ends its process: a window sees a pipe that closes, and
cannot tell a silence from work. When the window goes away the job is stopped,
and a scan still writes its manifest.

Three things that a terminal can ask for are not offered. The scan of a range
could be taken for that of the whole disk, a new search starts from the folder of
an earlier scan, and the map of an image is found beside it.

No message carries recovered bytes or the record of a picture: these are files in
the folder of the scan. The account at its end counts what was written apart from
what was only recorded. Numbers are exact up to 2^53, which takes a disk of nine
petabytes, and the manifest has them exactly in any case.

## What the window does by itself

[argos_ui/](../crates/argos_ui) recovers nothing and judges nothing. Every figure
in the window came out of a message of the engine, except the time left, which is
a guess and says so with its `≈`.

**Privileges.** To read a raw disk takes an administrator, and a process cannot
become one once it runs. So the whole application asks before it draws, and the
engine inherits the answer. There is no mode without privileges: it would show a
disk that it may not read as an empty one. Windows asks because of the manifest
in [build.rs](../crates/argos_ui/build.rs), and macOS through `osascript`. On
Linux `pkexec` starts a second copy with an empty environment, so what a window
needs of the desktop session travels as arguments. The copy puts it back and
starts once more, because GTK takes the session from the environment that a
program starts with. The list of these variables is closed: here an ordinary
account hands something to a process of root, and a variable such as `LD_PRELOAD`
would make that load any code.

**Preferences** are in `.config/argos/ui.json` in the home of whoever opened
Argos. The storage of the web view would be the administrator's, and everybody at
the computer would share it. A shell reads and writes the file as that account,
because any of its programs can leave a link there, and an administrator would
write over what the link leads to.

**The engine** is one at a time, because two scans would compete for the disk.
One that is told to end has 15 seconds to write its manifest, without which no
picture can be traced to its place on the disk. One that ends unasked is shown as
a run that failed.

**A run** has a percentage in every stage but those that count steps: to join the
pieces of one picture takes from seconds to over an hour, the long ones come
first, and 2% may be most of the work. A figure that stands still for 20 seconds
gives way to "still working", because the engine repeats it every second, and the
same number for minutes looks like an engine that is stuck. The time left is
there only while the disk is read. The pace of the later stages depends on what
was found.

**Cancel** ends the search and saves what was found. That can take minutes, so it
can be given up as well, but only after a question: the button is where Cancel
was, and a double press would throw away what Cancel promised to keep. The window
does not close during a run without a question either.

**The drives** are whole disks. A partition leaves out the partition table, the
space between partitions and what an earlier file system left there.

Nothing in the window moves. The table has four rows whatever is in it, the line
for a message is kept free, and what is too long scrolls in its own place. Every
length is a `rem`, which grows with the window from 14 to 17 pixels. In a small
window the gaps and the rings give way before the letters do.

### What a theme gives

A value for each variable that the layout reads, the shape of two controls and
five glyphs. It has no markup, so it can be changed during a scan.
[default.ts](../crates/argos_ui/ui/src/themes/default.ts) says which variables
there are, and another theme that leaves one out does not compile. No component
has a colour of its own, or a theme could not reach it. What the names do not say:

| Variable | What it is |
| --- | --- |
| `--backdrop`, `--window-inset` | the frame, and how wide it is. Around the window the page is transparent, so a translucent frame shows the desktop |
| `--window-edge`, `--window-border` | the dark line around the window, and the bright one inside it |
| `--winbtn-…-off` | the buttons of a window that is not in front |
| `--winbtn-hover-filter` | the light under a button. A filter, because the strip of buttons would cut a shadow off |
| `--form-pane` | the sheet behind the table and the field. Without a colour they are two separate things |
| `--field-border…` | whole `border-color` values, so that each side can have its own |
| `--ring-highlight`, `--ring-edge`, `--ring-glow` | how much is left of the colour that `--progress-…` gives. `100%`, `100%` and `0%` make a flat arc |
| `--sheen-duration`, `--action-pulse-duration` | `0s` for a theme in which nothing moves |
| `--switch-…`, `--check-…` | the two shapes of a checkbox. A theme draws one of them and gives values for both |
| `--badge-…`, `--badge-quiet-…` | a fact that bears on the recovery, and one that only describes the drive |

Aero asks for Segoe UI, which only Windows has, so Selawik is bundled: its letters
are as wide. Retro has the Medium of IBM Plex Mono, because green strokes of one
pixel cannot be read on black.

## How a failing disk is copied

A scan reads the whole surface, and on a disk that is failing any pass may be the
last. A copy takes one, and is scanned as often as needed. A read that fails
takes seconds and wears the disk, so what reads easily comes first. The passes
are those of GNU `ddrescue` 1.30
([acquire.rs](../crates/argos_device/src/acquire.rs)):

1. Forwards, 1 MiB at a time. Behind a read that fails a stretch is left out:
   1/32,768 of the disk and at least 64 KiB, then twice as much behind the next
   one, up to 1/100 of the disk, until something reads.
2. Backwards over each of these stretches, up to the first read that fails. What
   is bad now lies between two reads that failed.
3. The edges of those two, sector by sector, from the side that reads up to the
   first sector that does not.
4. What is still left out, 1 MiB at a time, and the edges of what fails there.
5. What lies between two bad edges, sector by sector. Stretches of up to 2 MiB
   come first: a disk that is bad in many places has more to give there than
   under a dead head.
6. The bad sectors again, as often as asked for, and every time in the other
   direction.

Sectors that fail together are tried together: since about 2011 a disk has eight
addresses in one sector.

A disk that dropped out of the system fails every read at once, and all of it
would be taken for bad. So after eight failures in a row it has to give again
what it gave before. When it does not, these eight count as not tried and the
copy ends. One that gave nothing at all is asked in the first pass and no
further. Disks also change their names from one start of a system to the next.
Before a copy goes on, 64 places all over what it has are compared with the disk.
Zeros say nothing there, and a disk that somebody went on using may differ in no
more places than it agrees in.

The map beside the image is the text that `ddrescue` writes (its manual, "Mapfile
structure", from version 1.6 on), so either program can go on with a copy of the
other. It is read strictly, because a map that was read wrong would have the
zeros of a copy pass for data. For the same reason one that says that its gaps
were filled in is refused. An image without a map is never written over, because it
may be all that is left of another disk.

The map is saved every 30 seconds while the disk is read on
([jobs.rs](../crates/argos/src/jobs.rs)). First the image goes to the disk it is
written to, and then a new file takes the place of the earlier map. So a map that
is found after a power cut says nothing that its image does not have. A copy runs
as the administrator, in a folder that any program of the person who asked can
write to. So it goes on only with an image that belongs to the same account as its
map: a link left there could lead to any file.

## Which disk a path is on

To write to the disk that is read destroys what was deleted from it, so nothing
is created before the disks under the destination are known
([disks.rs](../crates/argos_device/src/disks.rs)). They are looked for through
partitions, encryption, volume managers, disk images and file systems over
several disks. When the system does not tell all of them, the answer is that
nobody knows, and the destination is refused. What it does not say of a disk is
not guessed either: whether it is solid state, or whether it takes TRIM.

A whole disk is scanned rather than a partition, which shows neither the
partition table, nor the space between partitions, nor what earlier formats left
there. A disk that is mounted changes while it is read, though not by Argos. That
is worth a warning and no refusal: to read a system that is running is at times
all there is.

## What each system is asked

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| reads | with `O_DIRECT`, or through the cache where the kernel refuses that | the raw node, `/dev/rdiskN` | with `FILE_FLAG_NO_BUFFERING` |
| size and sectors | `BLKGETSIZE64`, `BLKSSZGET`, sysfs | `DKIOCGETBLOCKCOUNT`, `DKIOCGETBLOCKSIZE`, `DKIOCGETPHYSICALBLOCKSIZE` | `IOCTL_DISK_GET_LENGTH_INFO`, `IOCTL_DISK_GET_DRIVE_GEOMETRY`, a storage property |
| solid state, TRIM | sysfs, `queue/` | `DKIOCISSOLIDSTATE`, `DKIOCGETFEATURES` | storage properties |
| what is mounted | `/proc/self/mountinfo` | `getfsstat`, `diskutil info -plist` | the volumes and their extents |

A disk is read past the cache of the system, because the sweep of a whole one
would push everything else out of it. Linux and Windows then read only into
memory that begins at a multiple of the sector. To list the disks takes no
privileges on any system, since people decide from the list what to read. So on
macOS and Windows it has neither the size nor the kind, which only an open disk
tells.

The sectors that a disk really has count only for a whole disk, or on Linux for a
partition that begins with one of them. `diskutil` runs with the privileges of
this program, so it is called by its absolute path. The answers of a Windows
driver are taken as bytes, each field at its offset: a `BOOLEAN` there may hold
any value, and a `bool` of Rust only 0 or 1. An answer shorter than asked for is
refused, or the zeros behind it would pass for what the disk said.

File systems that keep nothing on a disk of this machine are a list in
[linux.rs](../crates/argos_device/src/platform/linux.rs), because the source of a
mount may call itself anything. One that is missing there counts as unknown,
which refuses a destination and never trusts one by mistake.

## Where to change what

Paths are inside `crates/`, and in the first five rows inside
`argos_engine/`.

| To | Change |
| --- | --- |
| read another file system | a file in `src/fs/`, its kind and how it is found in `src/fs.rs`, its branch in `src/pipeline/filesystem.rs` |
| read another image format | `Format` in `src/finding.rs`, its signature in `src/carve.rs`, a file in `src/carve/`, its pixels in `src/carve/raster.rs` |
| join pieces better | `src/carve/evidence.rs` and `src/carve/raster.rs` for what a picture tells, `src/carve/join.rs` for what is made of it, `src/carve/rebuild.rs` for what lies behind a gap, `src/carve/graft.rs` for what has no header, `src/carve/compose.rs` for where a piece of either begins and ends and for the file that they make, `src/carve/png.rs` for PNG |
| label or order pictures differently | `src/triage.rs`, and `RULES_VERSION` in it |
| record something new | `src/store.rs` |
| add an option | `ScanConfig` in `argos_engine/src/lib.rs`, then the flag in `argos/src/main.rs` |
| offer it in the window too | `argos_ipc/src/lib.rs`, `argos/src/serve.rs`, then `argos_ui/ui/src/` |
| copy a failing disk better | `argos_device/src/acquire.rs` for the order of the reads and for what is known of each byte, `argos/src/jobs.rs` for the image and its map |
| support another operating system | a file in `argos_device/src/platform/`, and how `argos_ui/src/elevate.rs` asks for privileges there |
| add a theme | a file in `argos_ui/ui/src/themes/` and its line in `index.svelte.ts` |

A reader of bytes from a disk also needs a builder in `src/fixture/` and a test
in `tests/hostile.rs`, in the same change. A file system that Linux can write
gets a row in `argos/tests/real_volumes.rs` as well. Three files are written by
a test and never by hand:

```bash
# after changing what the window and the engine say to each other
cargo test -p argos_ipc --features bindings              # argos_ui/ui/src/lib/dto.ts
# after changing on purpose what a scan reports
ARGOS_UPDATE_SNAPSHOT=1 cargo test -p argos --test cli recorded   # manifest.snapshot.json
# after changing on purpose what the entropy decoder reports, never to make its test pass
UPDATE_GOLDEN=1 cargo test -p argos_engine --test carve recording   # entropy.golden
```

## Where the formats are described

The offsets in the readers are those of these documents.

| Format | Document | What still describes a deleted file |
| --- | --- | --- |
| MBR and GPT | UEFI specification, chapter 5. No standard describes logical partitions: they are read as Linux does, in `block/partitions/msdos.c` | |
| FAT12, FAT16, FAT32 | Microsoft, FAT32 File System Specification 1.03 | its entry in the directory, without the first letter of its short name and without the list of its clusters |
| exFAT | Microsoft, exFAT file system specification | its entries in the directory, marked as not in use |
| NTFS | libntfs of ntfs-3g, `include/ntfs-3g/layout.h`. Microsoft, `USN_RECORD_V2`, for the change journal | its record in the MFT, marked as not in use, the index of its folder and the change journal |
| ext4 | ext4 disk layout documentation of the Linux kernel, which describes the journal (jbd2) as well | only the journal, in older copies of the inode and of the directory. The inode itself is emptied |
| btrfs | btrfs on-disk format documentation, and `include/uapi/linux/btrfs_tree.h` of Linux | the former blocks of its trees. None is written over in place, so each stays until something takes its space |
| APFS | Apple, Apple File System Reference | the former blocks of its trees, likewise |

What the systems do is not all in these documents. The readers also count on
this:

- Windows clears the upper half of the first cluster when it deletes a file from
  FAT32. The pictures that the sweep found say which number it was.
- That entry does not say where the file went on either. It is taken to have the
  clusters behind the first that are free today, in their order.
- FAT16 has no copy of its boot sector. A card that lost it is read as one of FAT32,
  by what its folders say.
- A file can have been given blocks that it did not write yet. What a deleted file
  left there is still its own when its images end where the file did.
- A place is given to another file only after the one that had it is gone. So of two
  files that lead to one picture the later one has it.
- A volume that is made smaller leaves copies of its first sectors behind its new
  end. They lead to the files that it still has, and none of these is lost.
- Windows XP began the first partition at sector 63, and every version since begins
  it at 2048. So the table of an earlier NTFS volume can lie inside the one of today,
  where its records would say something else.
- Windows counts up the sequence number of an NTFS record when it deletes the
  file, and one driver of Linux only when the next file gets the record. Linux
  also takes the name out of the record. The index of the folder still has it.
- `mke2fs` reserves the inode tables of all groups and writes as much of them as
  it needs. The rest has what was there before.
- The number that marks an ext superblock has sixteen bits, so a large disk holds
  it everywhere. The other fields have to agree with each other as `mke2fs`
  writes them. Without that, a sweep reported 15,157 ext4 volumes on one disk.
- Older versions of Linux write the superblock of ext4 again with every file they
  delete, so a journal has thousands of copies of it. None says where the volume
  begins.

Images are described in ITU-T T.81 (JPEG), CIPA DC-008 with TIFF 6.0 (EXIF 2.32),
CIPA DC-007 (several images in one file) and ISO/IEC 15948, which is RFC 2083 (PNG).
A decoder that is let into JPEG data anywhere is soon in step with it: Klein and
Wiseman, "Parallel Huffman Decoding with Applications to JPEG Files" (2003).
Data without a header can be read with the tables of other cameras: Uzun and Sencar,
"Carving Orphaned JPEG File Fragments" (IEEE TIFS 10(8), 2015). Where no other
photograph is left, the tables are those of T.81, annexes K.1 and K.3.

## What the manifest says

`manifest.json` names every picture and where on the medium it was. Its types are
in [store.rs](../crates/argos_engine/src/store.rs), and an older one still reads.
These fields need a word more than their names:

| Field | What it says |
| --- | --- |
| `scan_state` | `finished`, `cancelled` or `failed`. A run that failed leaves a manifest too, or nothing would say where its files came from |
| `coverage` | what the run reached and what it left, which tells a medium that held nothing more from a run that did not look. Each of its `ceilings` is a limit that made it look at less |
| `coverage.balance` | what the bytes that were swept are. Each counts once, as the first of these that it is |
| `fragmentation`, `leftovers` | the images that break off, and where JPEG data lies that nothing has. Finding these takes a scan its hours, and `argos reassemble` goes on from them in minutes |
| `lost_files` | pictures and films that a file system names and that did not come back. No bytes are claimed for them |
| `length` | what was written. It is that of the `extents` together, unless there are `rests` |
| `rests`, `header_of` | how a photograph goes on behind what is gone of it, and the photograph whose header reads it. With the `extents` they make the file again, bit by bit |
| `missing_rows` | the rows of pixels that are grey, because what they showed is gone |
| `may_go_on_at` | two places at one of which the photograph goes on. Both tell as much, so neither was taken |
| `probable_file` | a deduction. No metadata leads from that file to these bytes, so it is in no other field |
| `parent_offset` | the photograph that a thumbnail lies in. When that did not come back whole, the camera and the date are those of the photograph |
| `written` | whether there is a file. There is none for a picture under the least size, and a scan with a lower one finds it at the same `extents` |
| `same_size_neighbours` | how many pictures of one size lie one behind the other there. Caches of thumbnails do that, and keep the camera and the date of what they show |
| `standing` | the strongest fact about the picture, by which a list is ordered. Where an older manifest has none, the other fields say it |
| `near_duplicate_of` | the first picture that looks the same: at most 3 bits of a blockhash of 64 differ, where two unrelated pictures differ in about 32 |

The manifest of an export keeps what describes the run, because it is still true
of a part of it. `fragmentation`, `leftovers` and `lost_files` stay with the
session: they are places on the medium, and files that are not there.

## What keeps the rules true

| Rule | Held by |
| --- | --- |
| Nothing writes to the medium | `Source` has no way to write. `mod read_only` in `argos_device/tests/device.rs` reads the code of the crate and refuses every spelling that asks a system for write access, though not a flag that is computed. `jobs.rs` refuses a destination on the disk being read |
| `unsafe` is in `argos_device` alone | `forbid(unsafe_code)` in the other four, and Miri over that one |
| Damaged or hostile data never breaks a scan | `argos_engine/tests/hostile.rs` damages the input of every reader |
| A damaged field, or a sector that does not read, costs only the structure it is in | the reads in `argos_engine/src/fs.rs` return `Option`, and the same tests |
| What a medium says does not decide how much memory a scan takes | the `MAX_` constants beside the code that allocates. Every kind of structure has a list of its own, and a full one ends no other. Also `FrameLimits` in `argos_engine/src/carve/raster.rs` for the pictures that are decoded, and the limit of 128 MiB in the same tests |
| Nothing is reported with more confidence than its evidence | a finding gets its `Confidence` where it is made, and `consolidate` in `argos_engine/src/pipeline.rs` can only lower it |
| A name, a folder and a date stay with the object they were read from | `inherit_metadata` in the same file, and its tests |
| What identifies a person is in no log and no panic message | `debug_redacting!` in `argos_engine/src/finding.rs` hides it, and a new field does not compile until somebody says whether it shows |
| What a disk did not give passes for nothing else | `argos/tests/cli.rs` scans an image with its map, and `argos_engine/tests/pipeline.rs` a medium with bad sectors |
| A copy that was stopped goes on with the same disk only, and to the same end | `argos_device/tests/device.rs`, with media that fail, drop out and are taken for each other |
| The entropy decoder says the same of every input, however fast it gets | `entropy.golden` in `argos_engine/tests/` has every field of what it reported of whole, cut and damaged photographs. Reassembly ranks what it tries by these |
| No picture is invented, and as many come back as before | `argos_engine/tests/recovery_rate.rs`, for photographs in pieces |
| A disk that was formatted gives back what is left on it, and nothing of today is called lost | `mod disk_history` in the same file gives disks two lives, writes into the middle of pictures, and counts the pixels that are left and those that come back |
| Deleted files come back from what Linux really writes | `argos/tests/real_volumes.rs` makes, fills and empties volumes, and CI runs it as root |
| A label hides nothing and decides nothing | a picture is labelled after it was written, and `argos/tests/cli.rs` compares a scan with labels and previews to one without |
| The same medium gives the same manifest | `argos/tests/cli.rs` compares it whole, on three operating systems |
| The window recovers nothing by itself | it depends on `argos_ipc` and on nothing else of the project |
| It gets what a terminal gets | `mod serve` in `argos/tests/cli.rs` compares the two manifests |
| Nothing prints into the protocol | a lint denies printing in `argos` and the libraries, except in `argos/src/console.rs`. There results go to the standard output, and what a job shows while it runs to the standard error, so that a result can be sent to a file |
| What a medium holds does nothing to the terminal | names, cameras and dates pass through `sanitize` in `argos/src/console.rs`, which takes out control characters and those that turn the order of the letters around |
| `fs`, `carve` and `triage` know `finding` and not each other | a test in `argos_engine/src/lib.rs` reads their imports |
| What is written goes to the account that asked, and never through a link that somebody left | `Folder` in `argos_engine/src/store.rs`, and the tests of links in `argos_engine/tests/store.rs`. The window, `sudo` and `pkexec` say who asked, each in its own variables (`invoking_user` in `argos/src/jobs.rs`) |
| A pause is announced once however many threads it stops, and wakes all of them | the tests at the end of `argos_engine/src/lib.rs` |
| The results of one run are never written over by another | `scan`, `reassemble` and `export` refuse a folder that holds any. Every run numbers its files from zero, and those of the earlier one may be the only copies left |
| What an export copies is what the scan recorded | `export` in `argos/src/jobs.rs` hashes every picture again while it copies it and leaves out one that changed. A manifest that names a file outside its session is refused, because anybody can edit one |
| Nothing of an ordinary account reaches a process of root unless it is on a list | `FORWARDED_VARIABLES` in `argos_ui/src/elevate.rs`, and the tests beside it |
| A function does one thing | [clippy.toml](../clippy.toml) allows it 50 lines, five arguments and a cognitive complexity of 15, and CI takes a warning for an error |
| Both ends speak the same protocol | the window's types are generated from `argos_ipc/src/lib.rs`, and CI compares them |

Every reader of bytes that nobody vouches for has a test in
`argos_engine/tests/hostile.rs`. It gets the valid inputs that take it furthest and,
where a format has loops or blocks that are shared, inputs made to abuse them. Each
input is cut short at every place that holds structure. Every such place gets the
values that break arithmetic, one stretch is copied over another, and several of these
happen at once. Checksums are computed again, so that the reader meets the damaged
field and not the checksum. A reader may refuse and may find less. It may not panic,
go over its input more than eight times, take 20 seconds, hold 128 MiB, or report
what its input cannot hold. The damage is the same on every run. `ARGOS_HOSTILE_ROUNDS`
multiplies it, and CI does a hundred rounds.

The volumes of `argos_engine/src/fixture/` follow the same descriptions as the
readers, so they cannot tell what both have wrong. `argos/tests/real_volumes.rs`
formats an ordinary file with the programs of Linux, mounts it, uses it as a person
does, and scans it. Only an administrator can mount, so this runs when it is asked
for. It needs `btrfs-progs`, `dosfstools`, `exfatprogs` and `ntfs-3g`, and has no
APFS, which Linux writes only with a driver from elsewhere:

```bash
cargo test --config "target.'cfg(unix)'.runner='sudo'" -p argos --test real_volumes -- --ignored
# the one about a format by Windows mounts nothing, so it needs no administrator
cargo test -p argos --test real_volumes -- --ignored windows
```

How much comes back is printed by
`cargo test -p argos_engine --test recovery_rate -- --nocapture`, for photographs in
pieces and for disks that were formatted and used again. Each rate has a floor, which
is what the program reached when the floor was set. An ext4 volume that is formatted
as ext4 again keeps its pictures and loses their names. An exFAT card that is
formatted as ext4 loses one picture, and one comes back in part, because a level
horizon passes for the end of its first piece.

A picture whose middle is gone shows its end as bright as its thumbnail says. That is
right to within 6 levels: of 859 photographs that cameras took, one was off by more. A
thumbnail tells the row to within one. So up to 2% of what is left may come back a
row too high or too low, and nothing else that is not of the picture may.

How long it takes is printed by `cargo bench -p argos_engine`. A whole scan of noise with
eight pictures in it comes first, because that is what a person waits for. Noise holds
as many false signatures as a used disk. Three passes run over every byte of a medium:
for signatures, for file systems and for blocks that are blank or JPEG data. Validation
runs once for each candidate. What is left of photographs is read once for each way of
coding, each photograph in pieces is held against all of it, and labels come once for
each picture.

`ARGOS_CORPUS_DIR` names a folder of images that others made, and the same command
prints how many of the files in them come back. Examples are the DFRWS carving
challenges of 2006 and 2007 and the file carving cases of CFReDS (NIST). Each case is
`case.raw`, `.dd`, `.img` or `.bin`, and beside it `case.sha256`, which lists the files
as `sha256sum` does. Without a folder there is nothing to measure, and the test passes.

## What it cannot do

A file whose bytes were written over is gone. A full format by Windows writes
over all of a volume. So is a file on an SSD that has erased the blocks it was
told are free (TRIM), and some hard disks with shingled tracks do that too. An
encrypted volume is noise, unless the unlocked device is what gets scanned.

With a sector that does not read a scan loses the block of 4 KiB that it is in. A
copy tries the bad sectors again, as often as it is told to, so a disk with bad
sectors is copied first.

A photograph in pieces that no file system remembers comes back from anywhere on
the disk, but not always. Its header must be whole, and it must be a JPEG that is
not progressive. What lies behind a break must show that it belongs there, which
a clear sky does not, and a last piece of under 256 bytes hardly ever does. The
next piece of a PNG is looked for within 64 MiB.

Of a photograph of which some was written over, what is left comes back in one
picture, with grey for what is gone. Where a row of the picture or more is gone,
that takes a thumbnail in the header that shows it. Without one the photograph
ends there. The thumbnail is small, so a part between two such gaps can be a row
or a few too high or too low, and one of less than two rows has no place at all.
A file with grey in it is not the one that the camera wrote, so it is reported
as `rebuilt`.

What gets no place in its photograph comes back as a picture of its own, and so
does what is left of one whose header is gone. Nothing says where in the
photograph such a piece belongs, or when that was taken. Its brightness and its
contrast are what keeps it between black and white, so they can be wrong. It is
reported as `grafted`, when it shows at least a twentieth of a picture. Seven of
97 cameras wrote their data in a way that only their own header reads. For these
a photograph of the camera has to be on the disk, or to be named with
`--reference`.

Two shots of one scene between which the camera hardly moved can be taken for
each other. When both are broken after as many units of the picture, one can come
back with the end of the other. That is one photograph in 1,200 of such pairs. Two
halves that also lie one behind the other are reported as one photograph when the
pixels do not tell, or when nothing else on the disk belongs to them. In the second
case the manifest lists it under `fragmentation` as well.

A quick format takes few pictures and many names. ext4 empties the tables of an
ext4 volume that was there before, so its pictures come back without one. So do
those of an earlier volume when nothing is left that says where it began. Of NTFS,
FAT and exFAT a few pictures that are whole say it, when their records or their
folders are left. Of btrfs only a block of the two trees that map it does.

A compressed file of NTFS comes back up to where the compression begins. One in
some thousands of pieces comes back with the first of them, because the list of
the others lies outside of its record. ext2 and ext3 list the blocks of a file in a
way that is not read, so their pictures come back without a name.

A file that btrfs compressed, or that APFS encrypted, has a name and no picture.
btrfs is read when its checksums are CRC-32C, which they are unless somebody asked
for another one, and where its data goes over several disks in stripes (RAID 0, 5,
6 and 10) nothing is located. APFS is read when its blocks have 4 KiB, likewise,
and when all its superblocks lie in one piece.

A picture comes back with the path of its folder, as far up as the file system
says it. A file that was deleted from ext4 has none, because the journal keeps
names and not the folders above them. In FAT and exFAT a deleted folder has lost
its name, and the path of what it held begins below it. The volumes of one APFS
container number their folders alike, and a number that two gave names neither.

A logical volume of LVM looks like one that an earlier format left, because
nothing reads what describes it. The pictures that it still has are reported as
well, with their names.

A label says what a picture looks like and not what it is. The thresholds come
from pictures that `argos_engine/tests/triage.rs` draws, and the rules are graded
on others that no threshold came from. How each feature spreads over the first is
printed by `cargo test -p argos_engine --test triage thresholds -- --nocapture`.
For the pictures of a real disk the threshold for texture is too high: a camera
frame of 1920x2560 had 0.442 where 0.60 is asked, and 611 of 3,000 images of 300
pixels or less were labelled as photographs. The opposite mistake is the worse one:
an asset that is called a photograph is one more file in the list, and a photograph
that is called an asset goes out of the sight of whoever looks for it. So what shows
neither is called ambiguous, and a label orders a list and settles nothing. What is
written is settled by the size: of 154,023 images that a disk of 1 TB gave after ten
years of use, a sample of 1,499 had 87% at 300 pixels or less and 1.2% above 1,024.

`argos report --lost` lists the pictures that file systems name and that did not
come back, but for those that a volume of today has. It does not know whether one
of that name and size is on another disk. And not every name is found. ext4 keeps
names apart from the files, and one whose file is gone too is not listed. Nor are
those of a btrfs volume without its map, and of a small NTFS folder, whose list
lies in its own record.
