# Recovery algorithms — rule and specifications

Argos-specific rules (`A-*` namespace). Index: [../../guidelines-index.md](../../guidelines-index.md).

## Algorithms are implemented from this spec (A-ALGORITHM-FROM-SPEC) { #A-ALGORITHM-FROM-SPEC }

<why>recovery techniques have precise invariants from the forensics literature; improvised
variants silently lose correctness, and undocumented variants cannot be reviewed.</why>

Every recovery technique is implemented from the specification below. Deviations update the spec in
the same change. Reviews compare code against this file. Each spec fixes: inputs, procedure,
invariants, outputs (always findings with `A-PROVENANCE` extents and an `A-CONFIDENCE-HONEST`
tier), and the source literature.

---

## Spec: acquisition (multi-pass imaging)

Copies a medium into a raw image before analysis (stage A). A read that fails takes a disk seconds and
wears it, so what reads easily comes first, and nothing is read twice that was read once.

- **The passes** are those of GNU ddrescue 1.30, and give the image and the map that it gives.
  1. Forwards, `STEP_BYTES` at a time. Behind a step that fails a part of the medium is left out, one in
     `SKIP_SHARE`, and twice as much behind each more that fails in a row, up to one in `MOST_SKIP_SHARE`.
  2. Backwards over each stretch that was left out, from its end up to the first step that fails.
  3. The edges of the steps that failed, sector by sector, from the side that reads up to the first that
     does not. A dead head leaves thousands of bad stretches, and each costs two failed reads here.
  4. What is still left out, a step at a time, and the edges of what fails.
  5. What lies between two bad edges, sector by sector, stretches of up to `SHORT_BYTES` first.
  6. The sectors that failed by themselves, as often as asked for, every time in the other direction.
- **A sector** is one that the disk really has (`physical_sector`). Since about 2011 most have 4 KiB and
  are addressed in 512 bytes, and eight of those fail together.
- **The map** says what became of each byte, in the format of ddrescue: not tried, failed as part of a
  step, behind a bad edge, bad, read. It lies beside the image under its name with `.map` behind it, and
  is written anew every `SAVE_INTERVAL` while the medium is read. The image reaches the disk before the
  map that speaks of it, and a new map takes the place of the old one at once, or a power cut could leave
  a map of what the image does not have.
- **A copy goes on** from the image and its map, whoever wrote them, this program or ddrescue. What the
  map has as read is read again only at `SPOTS` places all over it, which have to be the same on the
  medium. Disks change their names between two starts of a system, and half of one disk and half of
  another is a copy of neither. Anything else at the destination is left as it is.
- **A medium that drops out** of the system fails every read at once. After `SILENT_READS` failures in a
  row it is asked for something that it gave before. When it does not give that, those failures say
  nothing about it: their places count as not tried, and the copy ends with what it has.
- **The digest** of the image (SHA-256) is taken from the image itself when nothing is left to try, and
  kept in the map as a comment.
- **Invariants**: zeros stand for what was not read, and the map says where (`A-CONFIDENCE-HONEST`: they
  are never presented as read data). What was never tried and what failed are told apart. The destination
  is chosen by the caller and does not resolve onto the source (`A-READ-ONLY`).
- Reference: the manual of GNU ddrescue 1.30, "Algorithm" and "Mapfile structure".

## Spec: damage

Says what a scan does with what its medium does not give.

- **An image knows it by the map of its copy.** What that does not have as read fails to read, with the
  same effect as a bad sector. The map is found beside the image under both names that are usual
  (`<image>.map`, and the name of the image with `.map` in place of its extension), or is named (`--map`).
  One that is there and cannot be read ends the scan before it begins, because the zeros would pass for
  what the disk held.
- **What is damage.** A read of the sweep that fails is made again `RETRY_SPAN_BYTES` at a time, and what
  fails then a block of 4 KiB at a time, because a disk made since about 2011 loses such a block at once.
  Behind a block that fails the next one is tried, then the one two further, then the one four further.
  From the first that reads it goes back to where the damage ends. So a stretch of `n` bad blocks costs
  at most `log2(n) + 2` failed reads, each of which can take a disk seconds.
- **What reads between two bad places is read**, unless it is shorter than the first of the two. With
  eight bad sectors in each photograph of 96 cameras, 7 in 100 of the bytes that are left of them lie
  between two that are near each other.
- It is told of once and recorded as one range, however many chunks of the sweep it lies in. It counts as
  zeros there, and no stage asks the medium for it again. What lies in front of it and behind it is read
  by itself.
- **A photograph that runs into damage has a gap there**, like one that was written over, and its end is
  searched for behind it ("a photograph with a part gone"). It is reported up to the damage when none is
  found. A PNG is always reported up to there: its chunks cannot be read without those before them.
- A candidate that cannot be read to its end is validated again up to the damage. It may be whole, because
  a decoder reads ahead of itself. A sector can also read again later, and a photograph that turns out
  whole then is one like any other.

## Spec: residue sweep

Recovers the geometry of filesystems destroyed by re-formatting.

- **Input**: full device surface (sequential sweep, shared with stage D's single pass).
- **Procedure**: at each sector boundary test for volume anchors: NTFS boot sector (`0xEB 0x52 0x90
  "NTFS    "`, valid BPB sanity ranges), NTFS `FILE` record signature, ext2/3/4 superblock (magic
  `0xEF53` at offset 56 within the block, valid `s_log_block_size`, plausible counts) at primary
  and backup-superblock positions, APFS `NXSB` container superblock (checksummed), FAT/exFAT boot
  sectors, btrfs superblock (`_BHRfS_M` at offset 64, `crc32c` verified, `bytenr` naming which of
  the four mirror offsets this copy is — so the volume start is read off the anchor rather than
  assumed from its position). An anchor is not a volume yet. The parser of its filesystem says which
  volume it belongs to: a copy leads back to where its volume begins, and an anchor with nothing of a
  volume behind it is a coincidence and is dropped.
- **Invariants**: anchors are validated by internal consistency (checksums, sanity ranges), never
  by position. A volume is listed once, however many anchors it has. Volumes that overlap are all
  kept: one may be what a later format left of another.
- **Copies of the first ext4 superblock.** Older versions of Linux change it with every file that they
  delete, so the journal of a volume has thousands of copies, and none of them says where the volume
  begins. Behind the first one itself are the descriptors of the groups, and behind a copy is what else
  its transaction changed. So one that states group 0 is an anchor only with the descriptor of a group
  where that should be, or when blocks are so large that no window has it.
- **Every kind of structure has a limit of its own**, so that a medium full of one does not exhaust the
  memory. A list that is full goes without the rest of its kind and ends no other: what else is on the
  medium is found all the same. The report says that something was left out, and apart from that
  whether all images were seen, because the search for lost files relies on it.
- **Which volumes are of today.** One can be at each of the partitions that the GPT lists, or else
  the MBR with the logical ones in its extended partition, and at the start of a medium that lists
  none. The one there is `current`, and every other volume is `residual`. Of those that begin at one
  place it is the one whose first anchor is there, and of several the one whose anchor lies nearest
  to the beginning. A format always writes that anchor, over whatever it finds, and leaves what lies
  further on: NTFS writes 8 KiB, `mke2fs` blanks 1 KiB and puts its superblock behind it,
  `mkfs.btrfs` blanks 2 MiB at both ends. A partition table lists what each of its places holds, but
  what it says of the kind is often wrong, so that is not asked. A sweep of a part of the medium can
  meet a copy of an anchor and not the first one. So the first one of every partition that the part
  touches is read where it should be, and no volume of today passes for one that is gone.
- **A volume that has another size now** left a copy of its anchor where it ended before. It is one
  volume, of which nothing is lost. So an ext4 volume with the beginning and the UUID of one of today
  is dropped, and of two NTFS volumes whose table begins at one place the one of today has it.
- **When each was formatted** tells the history of the medium, and between which two formats a picture
  was lost. It is what the clock of that computer said. NTFS has it as the time when `$MFT` was made,
  ext4 in every copy of its superblock (`s_mkfs_time`), and btrfs in the inode of the one folder in its
  tree of roots, which nothing writes again. FAT and exFAT do not record it, and APFS states it for the
  volumes in a container and not for that, which is not read. A volume without the structure that has it
  has no date.
- **Output**: the volumes, those of today first, for the readers of stage C, plus the regions that hold
  NTFS `FILE` records, recognised by signature *and* a verifying update sequence, for the orphan scan,
  and those of them that are the first record of an `$MFT`.
  The sectors of FAT and exFAT folders are noted as well, every block that APFS keeps about itself,
  and every block of a btrfs tree, each for the reader of its filesystem. Of the directory indexes of
  NTFS the entries are kept that name a picture, a film or a folder, and not the millions that a
  system has of others.

## Spec: the files of a volume that is gone

A quick format deletes nothing. It writes the metadata of an empty volume over a part of the old one,
and marks no file of that as deleted. What it left goes on saying which files there were.

- **A residual volume has lost every file.** Those that it had deleted come back as they do from a
  volume of today. Those that it still had are read from where they are listed, with their names,
  their times and all of their pieces. The files that a system keeps for itself are nobody's: the
  NTFS records below 24, and the ext4 inodes below 11.
- **A volume of today has lost only what was deleted from it.** No file that it has may be called
  lost. So a volume is only read as residual when none of today is the same one, and a former copy of
  the metadata of today's volume is none of another. The files that it has are read as well: a picture
  that is there today is not lost, whatever an earlier volume says of it.
- **What was written since** is known of the volumes of today, and ends every file of an earlier one,
  except one that is proved by its length. What a residual volume had in the end lies over what it
  had deleted, and not over anything else that it had.
- **Of two files that begin at one byte** the one that was gone last has what is there. A file that was
  lost with its volume was gone when the format came. That was after the last file was made there, so
  the time of that one stands for it.
- **A volume of LVM begins at no partition**, and its description is not read. It is residual by these
  rules, and pictures that it still has are reported with their names.

## Spec: where a volume began that shows it no more

A record or a folder numbers the clusters of its files from where the volume began, and does not say
where that was. The lengths of the images say it, so it is asked after validation.

- **A vote.** A file votes with each image that was carved whole, begins on a sector, has the very
  length of the file, and is in nothing of today. If that image is the file, the volume began as many
  clusters before it as the number says. The files of one volume all vote for the same place.
- No volume began behind one of its own records or folders. Nor has a file a vote whose image is not
  there in one piece of that length: one that was in several, or that a camera appended something to.
- **How many have to agree.** A file can share its length with the image of another, and then votes for
  a place anywhere. Where `n` places got votes and `d` of them come to a cluster, about `n·d^(v-1)` have
  `v` votes by chance. As many have to agree as make that less than one in 1,000 media: two on a
  terabyte with some hundred such votes, and six where 100,000 lie close. Small images lie together, and
  copies at equal distances, so `d` is taken from the 16 places on either side of the one in question.
  Where nothing states the size of a cluster, there is a place for each size that it can have. Then `n`
  counts them all, and `d` those of one size.
- **The place with most votes comes first**, and who voted for it has no other vote. A folder that was
  copied would otherwise show a second volume, as far from its own as the copies are from the
  originals.
- A length that more than eight images have gives no vote. It is that of an icon, and thousands of files
  with it would each be held against thousands of images.
- **Such a volume is residual**, and reaches as far as is known of its files. Of those that come back
  whole, no pieces are searched for.

## Spec: the balance of a medium

Says how much a medium can still hold of the photographs that a scan did not bring back.

- **Input**: the same sequential sweep, in blocks of 4 KiB counted from the start of the medium, and
  at the end of the scan what was recovered.
- **A block** is blank when it has one value throughout. It holds the data of a JPEG when there is at
  least one `0xFF 0x00` pair in it, at least four in five of the `0xFF` bytes are escaped or restart
  markers in order, and its entropy is 6 bits or more. A smooth area has few `0xFF` and repeats
  itself, so asking for more of either misses skies and walls. Other compressed data has about
  sixteen `0xFF` in 4 KiB, and nothing follows them in any order.
  - Of the block that an image ends in, what lies before `EOI` is judged. Behind it anything may stand.
  - A block as dense and without any `0xFF` could be a smooth part of a picture, or many other things.
    It counts only beside a block that is data of a JPEG, up to `SMOOTH_BYTES` on each side.
- **Each byte that was swept counts once**, as the first of these that it is: one the medium refused;
  one that an artifact has, whether that was written, left out for its size or found twice; one in use
  today, by what the readers of the current volumes say; one in a blank block; one in a block of JPEG
  data of which nothing above has a part; anything else. So the numbers add up to the bytes swept.
- **What it means.** JPEG data that nothing has is what can be left of pictures that did not come
  back. It can be more than that, because films and documents hold such data too. It is hardly less:
  a flat area is taken for something else, and so are the ends of a piece that do not fill a block.
- **Bounds**: `MAX_RUNS` runs of each kind for each thread. JPEG data beyond it is counted and not
  located, and is taken for data that nothing has.
- A search that goes on from an earlier run sweeps nothing, and gives no balance.

## Spec: the content of a deleted file

Metadata names the pieces of a file, and what of them is its content follows from the same rules
everywhere:

- **The file ends at the size its metadata states.** A filesystem allots whole blocks, clusters or
  sectors, and what follows the file in the last one was never part of it. Included, it gives the
  recovered file another digest than the original has.
- **It also ends before the first gap**: a hole, space allotted and never written, or a piece that
  is not on the medium as it is in the file, because it is compressed, encrypted or on another
  device. What follows a gap would move to where it never was in the file. What comes before it is
  reported, and the size says how much is missing.
- **And before the first byte that another file wrote since.** The place of a file that is gone goes
  to the next one that needs room, and its metadata names it all the same. So a reader also says which
  bytes the files that exist have. Of files that were gone one after another, the place holds what the
  last one wrote: of two that begin at one byte, only the one that was gone last has what is there, or
  the one made last where nothing says when they were.
- **And before the next image that begins on a cluster.** It is the first of a file whose own
  metadata is gone. An image counts from behind the one the file begins with, or from where that one
  breaks off. Cameras append previews and further views to their files, some of them at multiples of
  4,096 bytes, and list them in an `APP2` segment of the first image (`MPF\0`, then a TIFF structure
  whose tag `0xB002` has 16 bytes for each image and its place at byte 8, counted from the byte
  order mark; CIPA DC-007 §5). An image at such a place is the file's own.
- **Images that end exactly where the metadata says the file does prove the place**: the first, or
  the last of those it lists when both are whole. One of the two is in the metadata and the other in
  the bytes, so those bytes are the file's own, whoever else had their place before or was given it
  since. Any other file ends before them.

A file is reported when an image begins at its first byte. The sweep has looked for signatures at
every byte, so its hits answer that, and a hard disk need not go to each file. The medium is only
asked where the sweep cannot tell: outside the range that it was given, at a sector that did not
read, and when it was not looking for images or found more than it keeps. Then it is asked of a file
that has the name of an image, or none: a system has hundreds of thousands of others.

A file with nothing left is counted, when it has the name of an image, and not reported. One whose
image breaks off, or reaches past what is left, is a `PartialOrThumbnail`. Many cameras append to
their pictures, so a file that lost only some of what follows the image keeps its tier, and the size
says how much is missing.

One limit remains. An image shorter than the file proves nothing, for the same cameras: when the file
that took the place from its first cluster on has left no metadata, its picture goes under the name of
the older one.

A sector of the metadata that does not read costs the structures it held and no other. A disk that
is failing is where the rest of them matter most, so a reader passes over it and goes on; the sweep
of the surface has already put it in the manifest.

## Spec: the folder that a file was in

A file comes back with the path of its folder, as far up as that is known. It tells the photographs of
a person from the thousands of pictures that come with a system.

- **A path that begins with a slash begins at the root of the volume.** Any other begins at the first
  folder that is known, and what led there from the root is gone. There is none when the folder of the
  file itself is unknown, and none of more than `MAX_DEPTH` folders or `MAX_PATH_BYTES`: crafted
  folders can be in each other.
- **A name and its folder come from one place.** What gives a file the name that it lost says which
  folder it was in as well, and neither goes to a finding without the other.
- **NTFS.** A file states which record its folder has, and how many had that one before it. The two
  together are one folder of a table. But every volume gives the same ones. So a folder that is known
  from somewhere else, an orphaned record or an index, counts only when it was there while the file
  was: it was made no later than the file last changed, and is known to have been there no earlier
  than the file was made. When another by that reference was there too, with another name or in
  another folder, none counts.
  - An index is written a buffer at a time. So all that the list of one has was there when the last of
    it changed, also a folder that had not changed for years. What was removed from it was there as
    late as its own entry says.
  - Windows counts a file when it deletes it, and Linux not before another has the record. So a folder
    that was deleted counts as the last that had its record, and as the one before.
  - The 8.3 name of a folder that has a longer one does not count.
- **ext4.** An entry says of what it names whether that is a directory. The first block of a directory
  begins with an entry for itself (`.`). When that states another number than the inode that leads
  there, the block is of another directory by now, and names nothing. This is known of what a residual
  volume still had. A file that was deleted has its name from the journal, which does not have the
  folders above it, and comes back without a path.
- **btrfs and APFS** number a file and a folder once and never again, so a former leaf speaks of the
  same folder as one of today, and the newest one that has it is right. Every tree of btrfs numbers
  its own, and a path there begins at the root of the subvolume. The volumes of one APFS container
  have the same numbers, and no leaf says which of them it is of. So a number says nothing when two
  folders have it that were made at different moments.
- **FAT and exFAT** state the cluster that a folder begins in, and a file is in the folder that lists
  it. The name of a deleted folder does not count, because another can have begun in its cluster since,
  and Windows clears half of that number in FAT32. A folder that nothing leads to counts when it is of
  this volume. One of exFAT does not state where it lies, and lists no picture to prove it when all it
  has is folders. So after a quick format the path begins below it.

## Spec: the pictures that did not come back

File systems remember far more files than they left the bytes of. The manifest lists the pictures and
films among them, folder by folder, with their size and times. It says which ones to look for
elsewhere, and that a disk that gave nothing back had something. It claims no extent for any of them.

- **Which files are noted**: those with the name of a picture or a film and with content, of formats
  that this tool does not recover as well.
  - What is gone of every volume, by the rules above, also when nothing says where it lay.
  - The orphaned records of NTFS whose volume stays unknown.
  - What an NTFS index lists and no record that was read is of. A record is of the file when it has the
    number and the creation time that the entry states. An entry that lost its number is of a known file
    when a record, or another entry, has its creation time. All records are read before that is asked.
  - What the FAT and exFAT folders list that lie in no volume that was found.
- **A file of today can hold the image of a disk**, whose files are not lost. When the anchor of a
  volume lies in one, only what was deleted from that volume is noted. A record, an index or a folder
  in there says nothing.
- **A name and a size are one file**, whatever its folder and the case of its letters. Several places
  tell of the same file, and people keep a photograph in several folders. The longest path from a root
  says most, then the longest of the others, then the latest times.
- **What came back is struck off** by its name and its size: each file that a finding is of, also when
  it is not whole, is under the size floor, or has the content of another. Several names of one image
  come back as one, so those of whole ones are struck off before findings are merged. Those of broken
  ones wait, because the merge can say that the bytes there are another file's.
- **What a volume of today has is not lost.** People put their photographs back after a format, and
  every Windows brings the same pictures. So every picture and film that one lists is left out, by its
  name and its size.
- What one of them held can still be among the images without a name. When one of these agrees with it
  in size and date, it is probably that file, as the next part says, and the file is not listed.
- A run that was cancelled lists only the files that it had looked for.
- **Not known**: whether a picture of that name and size exists on another disk, or in a volume of
  today that nothing here reads.
- **Bounds**: `MAX_NOTED` files, and as many that are there today. Of more than these the report says
  that some were left out.

## Spec: the file that an image without a name was

An image that is found by its signature has no name. A list of a file system can still have the file
that it was, and nothing that leads from there to the bytes. The manifest then gives the file beside
the image, as the one that it probably was, and the report says so.

- **Which images**: the whole ones without a name, put together from pieces or not. A part has not the
  length of its file, and an embedded thumbnail is none.
- **Which files**: the pictures that were noted, as above, with a name of the format of the image. One
  that a volume of today has, or that came back under its name, can be copied elsewhere and counts.
- **What has to agree**:
  - The size, to the byte.
  - The time at which the file was last written, with the one at which the image says that it was taken
    (`DateTimeOriginal`) or changed (`DateTime`). An inode or a record that has lost its name states a
    time of its own, which serves as well.
- **Two clocks.** A camera states the time of its clock and not in which zone that is, and so does FAT.
  So the times may be a whole number of quarters of an hour apart, up to `FARTHEST_ZONE`. Beyond that
  the file can be up to `TO_WRITE` later, because a camera has not written it yet when it takes the
  picture, or up to `CLOCK_STEP` earlier, because FAT keeps one second in two.
- **How often it is wrong.** Of photographs of 1.5 to 4.5 MB, two in ten million pairs have the same
  size. With ten thousand images without a name, and as many files of others that did not come back,
  that makes some twenty wrong pairs on a disk. The time leaves one wrong pair on eighty such disks,
  when they were taken on three hundred days of ten years. So the size alone is not enough, and an
  image that states no date gets no file.
- **Several files that agree** have one size and one time, so they are copies of each other. The one
  whose folder says most is given, and none of them is listed as lost.
- **It is a deduction and stays one** (`A-CONFIDENCE-HONEST`). It is no name of the image, its times are
  not those of the image, and neither its tier nor which of several copies is kept depends on it.
- **A search that goes on from an earlier run** reads no file system. It takes the files that this run
  listed as lost, and an image that it puts together can be one of them.

## Spec: NTFS deleted-file recovery

- **Finding the volume.** The boot sector has a copy behind the last sector the volume counts, and
  nothing in either says which of the two it is. The volume is the reading that has a file record
  where the `$MFT` or its mirror should begin.
- **Without a boot sector.** A format of the same partition writes over both of them: `mke2fs` and
  `mkfs.btrfs` blank the two ends of it. Windows puts the `$MFT` 3 GiB into the volume, where most of
  it stays.
  - The first record of the table is number 0, called `$MFT`, and says in which cluster it is. So
    where it lies, less that many clusters, is where the volume began. The bytes allotted to a value
    divided by its clusters are the size of one. In a record with a list of attributes the clusters
    are only those of the first part, so that of the mirror, which is the next one, says it.
  - The record at hand can also be the copy in the mirror, whose cluster the next record states, or
    one of a former block, which the snapshots of a volume keep. A copy leads nowhere. So each is
    read as the first and as that of the mirror, and a volume is a reading by which records of files,
    number 24 and up, are where the table has them, in a sample of 64.
  - All that one format made have one creation time, to a ten-millionth of a second. So the readings
    with one time and cluster size are of one volume, which is the one with most of the records, and
    there is nothing to look for when a boot sector leads to a table of that time. That holds for a
    table that was moved, which leaves the former one behind. `mkntfs` counts whole seconds, and of
    two volumes that it made within one, only one is found this way.
  - `$BadClus`, number 8, has a stream `$Bad` as long as the volume. Without it, the volume is taken
    to end where its table does.
- **The `$MFT`** says in its first record where it lies, and the mirror keeps a copy of that record.
  It grows in pieces. When their list outgrows the record it goes on in others, which the pieces
  known so far hold, so record *n* is wherever those pieces put it and at no fixed distance. A
  volume that lost both first records still gives its geometry to the orphaned ones.
- **A record** has 1,024 bytes, or 4,096 on a disk with sectors of that size, and a cluster up to 2
  MiB. The last two bytes of every 512 are in the update sequence, which has to verify before any
  field is trusted. The number a record states for itself is only there when the update sequence
  begins behind it: Linux, like the first versions of NTFS, has the sequence in its place.
- **Which files are gone.** Those of the records not flagged in use, and of a residual volume the
  others as well. A folder is no file, a record with neither name nor content says nothing of one, and
  a record with a base reference is a part of what that other one describes. Nor does a record say
  anything of this volume when it states another number than its place in the table has. It is one of
  the table that a later format began there.
- **Where the content lies.** In the `$DATA` that has no name. A small file is in the record itself,
  and is put together around the bytes the update sequence took. Any other is in runs of clusters,
  whose starts are signed distances from one another.
- A file whose runs outgrew its record keeps the rest in **extension records**, which an
  `$ATTRIBUTE_LIST` names in the order of the file. These are the most fragmented files, and read
  from the first record alone they would come back cut short and look recovered. A record counts as
  the next part when it still names this file as its base and begins at the cluster where the last
  part ended. Otherwise the file ends there.
- A file also ends where writing did, which is its valid size. A compressed file ends before its
  first unit with a hole in it, because that is how a unit with compressed bytes is told.
- **What is in use** are the records in use and the clusters of each, up to where its file was
  written. The rest of the `$MFT` is not, because the record of a deleted file can hold its content.
  `$Bitmap` lists the clusters as well, but a later format can have written over it, and noise in its
  place would cut files at random.
- **Orphaned records** are those outside the `$MFT` and the mirror of every volume. A format begins its
  table where the one before began, or elsewhere, and gives it room as files come, so most of the old
  records stay. Their files are gone, whether they are flagged in use or not. A record that a table
  still has, with the same number and creation time, is a former copy of it and says nothing new:
  Windows moves a table to defragment it, and keeps former blocks for the snapshots of a volume.
- **Which volume an orphan was in.** Its clusters count from the start of that volume, which it does
  not name.
  - Records of a table lie as far apart as their numbers are. So where a record lies, less its number
    times its size, is the same for all of one **piece** of a table, and a piece was in one volume.
  - The images decide. By a start and a cluster size that are not its own, a file begins with an image
    about six times in 10,000, and practically never with one of its very length. So each NTFS volume
    that is known is tried on every record that names a picture, or that leads to an image by any of
    them. One image of the very length settles the volume, for its file and for the whole piece. Of
    several volumes, the piece goes to the one with most of these.
  - Without one, the piece goes to a volume that it lies in, when at least half of its pictures begin
    with an image there. An earlier volume can have had the same part of the medium as the one of
    today and have begun elsewhere: Windows XP put the first partition at sector 63, and later ones put
    it at 2,048. So all that it lies in are asked, and the one with most is taken.
  - A record that says what size its clusters have was in no volume with others.
  - What a record holds itself is there by any volume, and proves none.
  - One whose volume stays unknown gives no extents. Its picture is among those that did not come back.
- **Where a volume began of which only orphans are left** is told by their votes, as above. The space
  that a file was allotted, by the number of its clusters, says how large these are, and only a file in
  one run has a vote. The orphans that are left are then tried in that volume as in any other.
- **Names in directory indexes.** An entry is removed by moving those behind it over it, so the last
  ones stay behind the new end as they were, and the first of them has lost its header to the mark
  of that end. It is the only name left of a file that Linux deleted, because Linux takes the name
  out of the record. An entry names the file whose record it numbers, when both have the same
  creation time: a record has one file after another. An orphaned record gets its name like any other,
  and with it can show where a volume began. An entry whose number is gone names the one file that
  came back without a name and has its times and its size, and no file when there are two. It counts
  only when it was made between 1980 and 2100: other bytes read as a name too, and then as a time of
  long ago. A file that has a name keeps it. The one that gets a name gets the folder of that index
  with it.
- **The change journal**, the stream `$J` of `$Extend\$UsnJrnl`, is the only place where NTFS
  records when a file was deleted. Its front is a hole, because Windows trims it, and its end is
  read. The newest deletion of a record is that of the file it describes when nothing changed the
  record later and the names agree. A record that has no name, not even from an index, takes that of
  the deletion, with its folder.
- On a live Windows system, list the Volume Shadow Copies as further media to read.
- **Tier**: `FsMetadata`. A name from an index or from the journal is added to a finding and never
  makes an extent.
- **Not read**: compressed content, and a list of attributes that outgrew its own record.
- Sources: ntfs-3g and libntfs for the layout, Microsoft's *Master File Table* and *USN_RECORD_V2*
  pages.

## Spec: ext4 deleted-file recovery

- **Finding the volume.** Some of the groups keep a copy of the superblock, with the descriptors of
  all groups behind it, and a copy says which group it is in. So any of them locates the volume, also
  after a later format wrote over its start. The inode of the journal was there as well, so the
  journal is read through what every superblock repeats of that inode (`s_jnl_blocks`). The root
  directory or the journal, where they should be, confirms the volume: a superblock alone does not.
  Later formats may have written over both. Then a copy in another group is confirmed by the inode of
  a file or a folder in the table of one of 16 groups, spread over the volume. A journal is full of
  copies of the first superblock, which lead nowhere, so none of those is confirmed like that.
- The groups are counted from the first data block, which is block 1 when a block has 1 KiB. Counts
  of blocks have 64 bits, and descriptors more than 32 bytes, only with the feature that says so.
- A deleted inode in the table has an empty extent tree and size zero: it says that the file is gone
  and nothing of where it was. That is in the **jbd2 journal**, which holds a copy of every metadata
  block a transaction changed, as the transaction left it.
- **Reading the log.** Its first block is the superblock of the journal, the log follows. A
  descriptor lists blocks of the volume, one tag each, and their copies come right behind it. The
  journal's `s_feature_incompat` decides the size of a tag: 16 bytes with checksums of version 3;
  otherwise 8, plus 2 with checksums of version 2, plus 4 with block numbers of 64 bits. The 16
  bytes of the journal's identity follow a tag that is not flagged as having the same one. The log
  goes round, so what a descriptor lists may go on at the log's first block. It ends before the
  blocks that are kept for fast commits (`s_num_fc_blks`). The copies count only when the block
  after them belongs to the same transaction or to the next: behind a descriptor whose transaction
  was cut short lies what an older one left there.
- **Which files are gone.** An inode number is given out again, each time with another generation, and
  the two together are one file. It is gone when the volume, as it is today, has another generation or
  no link in that inode. Today's state is the block of the inode table, or its newest copy when the
  superblock of the journal says that transactions from that one on may not be in place yet.
- **What is reported.** The copies of inode-table blocks are gone through from the newest
  transaction, and a file is reported once, as it was the last time it had content. Its inode number
  follows from the group and the place of the block in that group's table.
- **Which files the volume has** is in the inode tables themselves: every inode with a link, its
  extents, and in the blocks of the directories its name. A table lies where it was put when the volume
  was made, and each group with a copy of the superblock has the descriptors of all the groups behind
  it. So what one copy has lost, another says. A descriptor counts when its table and its two bitmaps
  lie in the volume and apart from each other. All of the tables are read, which with the usual
  settings is 16 GB of a terabyte, and then the directories in the order they lie in. Other systems
  write over little of that. A format as ext4 leaves none of it, because the first mount blanks the
  tables; the journal lies where the former one was, and is blanked as well.
- **What is in use** is in the bitmap of each group. Of a volume of today all are read, and of a residual
  one those of the groups that deleted files lie in. The bitmap of the last group marks what lies behind
  the end of the volume as well, which is another's. The descriptor of a group has the number of its
  free blocks. When the bitmap has another, one of the two was written over or is older, and nothing is
  taken from either. Both are read as a replay of the journal would leave them. A format reserves the
  inode tables of all groups and writes no more of them than it needs. Until the first mount zeroes the
  rest, that has what was there before. So it is not in use, by the count of unused inodes in the
  descriptor (`bg_itable_unused`), unless a flag there says that the table was zeroed.
- **Times.** Creation is `i_crtime`, which only inodes of more than 128 bytes have, and never
  `i_ctime`, which any change sets. Two bits of the field beside each time carry it past 2038. A
  freed inode dates the deletion: `i_dtime`, or `i_ctime` while `i_dtime` still links the inodes whose
  space is to be freed.
- Extent trees are read at **any depth**: ext4 keeps them inline until a file has more than the inode
  holds and then pushes them into blocks of their own, so a deep tree marks a heavily fragmented file,
  the very file this stage exists for. Such a block is read as it was at the moment of the inode: from
  its newest copy no younger than that, or in place when the journal has none. Each node is accepted
  only with the extent magic and a depth exactly one below its parent's, and the walk is bounded by
  `MAX_EXTENT_DEPTH` and `MAX_TREE_ENTRIES`, so a crafted tree cannot descend for ever.
- **Names.** An inode holds none, and what removes an entry from a directory wipes it. The blocks of
  directories are in the journal as well: the entries of one cover its block, one right behind the
  other. An entry names the file whose inode had that number at that moment, and the newest that does
  has the last name. The moment is told by the transactions: a file has its number up to the first
  copy of its part of the table that says otherwise. A name is not carried over transactions the log
  has lost, because the number may have changed hands there. None is lost between a transaction and
  the one right behind it. A mount leaves out one or two numbers and, with older versions of Linux,
  goes on at the first block of the log, so none is lost there either when the numbers say no more
  than that.
- **Tier**: `JournalResidue` for extents from the journal, `FsMetadata` for those of an inode that a
  table has.
- **Not read**: the block maps in which ext2 and ext3 list the content of a file. One that such a volume
  has is known by its name, its size and its times, and not by its place.

## Spec: FAT/exFAT deleted-file recovery

- **Which of the three FAT is.** A boot sector that sets no entries aside for the root is one of FAT32.
  The two older ones are told apart by the number of clusters: up to 4,084 it is FAT12, and up to
  65,524 FAT16. A sector that states more of them is no boot sector.
  - An entry of the table has 12, 16 or 32 bits, of which FAT32 uses 28.
  - The root of FAT12 and FAT16 has a place of its own, between the tables and the first cluster, that
    never grows. That of the others begins in a cluster, like any folder.
  - Where FAT32 has the upper half of a cluster number, the systems before it had something else. In
    FAT12 and FAT16 it is left out.
- **Finding the volume.** FAT32 keeps a copy of the boot sector where the sector says, usually 6
  sectors behind it, and exFAT 12. Nothing in either says which of the two it is. It is the copy when
  the same sector lies that far before it, or when an allocation table begins where the volume would
  then have one. FAT12 and FAT16 keep none.
- **Without a boot sector.** A format as NTFS or btrfs writes over both copies, and one as ext4 over
  those of exFAT. The folders still tell where the first cluster lay, by the votes described above. The
  sweep notes all of their sectors, as below, and each entry of a file states a cluster and a size.
  - Nothing states the size of a cluster. A file votes for one place for each that the format allows:
    512 bytes to 512 KiB in FAT32, and to 32 MiB in exFAT.
  - A FAT folder states the cluster that it lies in itself, and votes with its own place.
  - A deleted entry of FAT32 has no vote. Windows clears half of its number, and files that were
    deleted together would all vote for one wrong place. Nor has a file of which less was written than
    its size.
  - A folder in a file of today says nothing, because that file is the image of a card.
- **What else the boot sector stated** is looked for around the first cluster.
  - The allocation table lies before it. Most clusters lead to the one behind them, so most entries
    have the number of the next one. That says which entry it is, and so where the table begins. Two in a
    row have to say the same, because other bytes do so only by chance. The table is the one that most
    entries speak for, among those with room for every cluster that is known of. FAT32 has two, one
    right behind the other, which gives the length of each.
  - The root of FAT32 is in the first cluster, unless the folder there says which one it lies in: the
    root does not. That of exFAT comes behind the bitmap and the table of upper case letters, and has an
    entry for the bitmap, which no other folder has.
  - Two tables tell how many clusters there are, and so does the bitmap. Without them, the volume
    reaches as far as is known of its files.
- **What is read.** The allocation table, and in exFAT the bitmap of the clusters in use. Then every
  folder that exists, from the root on and breadth first, up to its first empty entry. A cluster is read
  once, so a chain that loops ends. Of a volume of today the table is read from whichever of its copies
  reads. Of a residual one, a later format can have written over a part of either. So each sector is
  read from the last copy that can have it: each of its entries is free, ends a chain or has the number
  of a cluster, and not all of them are free. Formats write to the front, and so to the first copy. An
  entry of FAT12 can lie in two sectors, so three of these count as one.
- **FAT entries.** A deleted one begins with `0xE5`, and so may each part of its long name, which
  takes their order away. They lie right before the entry, the first part nearest, and all repeat a
  checksum of the short name. The checksum also gives back the character that the mark replaced: a
  long name that does not begin with it belongs to another file. Where there is no long name, `_`
  stands for that character. The entry states no time zone, so its times are taken as UTC.
- **exFAT entries.** Those of one file are a set, deleted when their in-use bits are clear. The set
  has a checksum, made while the bits were set. One that does not add up is no file, and the entries
  it claims are looked at by themselves. Times carry their distance to UTC.
- **Folders that nothing leads to.** The files of a deleted folder have entries that no folder leads
  to, and after a quick format so has everything that was in a folder: a format clears the root and
  the tables. The sweep therefore notes each sector that holds entries of files and nothing else.
  Every entry has to have values that the format allows, which are zeros where it reserves bytes.
  Behind the first empty one there may only be empty ones, as in every folder. A new folder begins
  behind a gap, behind an empty entry, and in FAT with an entry that names the folder itself (`.`).
  - In a volume of today the reader takes those in clusters that are free: any other exists, and was
    only not come to. In a residual volume it takes all that nothing led to, because what did can be
    gone while the table still has them.
  - No file has a cluster that begins with entries, or its content would be there. So files are laid
    out around these folders too.
  - A long name at the start of such a folder may have begun before it. Its last part comes first
    and says that it is the last, until the file is deleted; then the name counts as whole when it
    does not fill that part. Otherwise the short name is given.
- **Whether such a folder is of this volume.** One from before a format may number the clusters in
  another way, and its entries would give their names to the files of others. A FAT folder is of
  this volume when it states the cluster that it lies in. Any other is when one of its files is
  proved by its length, or when most of the pictures it lists, and more than one, have an image
  where it says that is not longer than the file and at least half as long. Pictures whose first
  cluster was given to another file do not count for that. Until then only that proof gives one of its
  files a place, and what never gets one is reported without.
- **Which files are gone.** Those whose entries are marked, and of a residual volume the others as
  well. A marked entry with the first cluster and the size of a file that exists was left by a move. It
  is not reported, unless that number is only half of one and an image completes it, as below. With
  another size its place was given away: it is reported, and has none.
- **Where the content lies**, from the first cluster on:
  - exFAT says of most files that they are in one piece. Of the others it leaves the chain in the
    table. FAT clears the chain.
  - A file that exists has the clusters that its chain goes through, or in exFAT the ones that its
    size takes from the first on. None of them is given to a deleted one. They are what is in use. A
    residual volume has lost it with that very content. Where the table was written over since, the
    file is taken to go on in the next cluster, as most do.
  - What is on record holds up to the first cluster that was given to another file, or up to where
    the chain comes back to a cluster of its own. When the first cluster itself is in use, the
    deletion was cut short if all of them are and no file that exists has any. Otherwise the entry
    says nothing.
  - Past the record, a file goes on in the next clusters that no other file has, because that is how
    the drivers allocate. It ends before the first of them that it has already.
- **Files deleted after it** were in the way as well, and only their content tells where they lay. So
  files are settled in rounds, each around those settled before. A file is settled when an image lies
  where it was laid out, on the strength of the strictest proof that still finds one: images that end
  exactly where the entry says the file does; such images in a cluster that completes half a cluster
  number, as below; and an image shorter than the file, because many phones append data. Of several
  entries for one place the smallest that fits is taken, and the others are older.
- **Half a cluster number.** Windows clears the upper half of the number when it deletes from FAT32.
  An image that begins in a free cluster with the same lower half, and has the very length, completes
  it. When images begin past cluster 65,535 and no deleted entry states such a cluster, the halves
  were cleared: then an entry nothing completes gets no place, and an image shorter than its file
  proves nothing. A folder that nothing leads to is judged by its own entries. One that was never
  marked as deleted has the whole number.
- What was not settled is reported as laid out, except where a settled file lies. The validator
  judges it like any other claim. When its image breaks, the file did not go on as it was laid out, and
  it ends at the break. The search for pieces goes on from there.
- **Tier**: `FsMetadata` when the volume records all of the content. `ContiguousCarve` when it was
  laid out and is in one piece, `Reassembled` when it is in several.
- **Not read**: the tables and the root of a FAT12 or FAT16 volume that lost its boot sector. Its
  folders look like those of FAT32, so by these it is found as one of FAT32 that has lost both.
- **Bounds**: `MAX_FOLDERS`, `MAX_FOLDER_BYTES`, `MAX_HELD`, `MAX_PIECES` and `MAX_ROUNDS`. No extent
  reaches past the volume or the medium, whatever size is stated.
- Sources: Microsoft's *FAT32 File System Specification* 1.03 and *exFAT file system specification*.

## Spec: APFS deleted-file recovery

- **Finding the container.** Its first blocks are a ring that holds a superblock (`NXSB`) for each
  of the last checkpoints. Each says which block of the ring it was written to, and so where the
  container begins. After a clean unmount the first block has a copy of the newest, which states the
  place of the one it was made from. So an anchor is read as either, and the reading counts that has
  more of the other superblocks where they say they are. Those of one identity are one container.
- **Without a superblock.** No copy lies anywhere else, and a later format writes there first. The
  rest of the container still says where it began: an object that never moves (`o_type` with
  `0x4000_0000`) has the number of its block for its own, and lies that many blocks behind the
  beginning. A container is there when most of them agree, among those that lie outside of every
  container that has a superblock. Two things look like one and are none. What lies behind a
  container and counts from its beginning is from before it was made smaller. And the parts of a
  container that lies in pieces inside a file do not agree. Nothing leads to the files of one that was
  found this way, and all of them are gone. Its size is not known, so it is taken to reach up to the
  next container.
- **Objects.** Every block that APFS keeps about itself begins with a checksum (Fletcher's, of 64
  bits), a number, the transaction that wrote it, and what it is. Nothing is taken from one whose
  checksum is wrong. An erased block of `0xFF` has a right one, so the bits that no type has are
  tested too. The nodes of the trees of files have numbers of their own and lead to each other by
  them. The object map (omap) of the volume says which block a number is in, for each transaction.
- **What is there today** is what the root of each tree of files leads to. The newest superblock
  whose map reads says which volumes there are, and each volume is as the newest one has it from
  which its own map reads. The map does not decide it. It also has the nodes that only a snapshot
  needs, and nothing marks them. What lies under a node that does not read is out of reach, and its
  files are taken for deleted.
- **Former blocks.** APFS writes no block of a tree in place. What changes is written elsewhere, and
  the block it replaces stays until its place is given away, long after the ring has lost its
  checkpoint. So the sweep of the surface notes every object. A leaf among them that the trees of
  today do not lead to is a former one.
- **Which files are deleted.** A file in a former leaf is deleted when no volume of the container
  has an inode of its number that was made at the same moment. The number alone does not tell,
  because every volume counts from the same one. A file that only a snapshot has is deleted. So is
  one without a name, which is there until nothing has it open.
- **Which files the container has**: those with a name in the leaves that its
  newest superblock leads to, in one that another was made in the place of too.
- **What is reported.** The inode has the name, the times and the size, and the number that its
  extents are listed under. A copy of a file has that of the original. The extents can go on in the
  next leaf. A file is deleted in several transactions, which take its extents away from the front,
  and its inode at last. So of several leaves, the last that has all of the file describes it, or
  else the last that says where any of it lies, or else the last one. The next leaf is only believed
  when all of the extents come to what the inode says was allotted. An extent that is a hole,
  encrypted, or not written yet is a gap.
- **What is in use** are the extents of the files that exist, and every object, because it is the
  last that was written where it lies.
- **A container inside another**, in a file or from before, counts its blocks from its own
  beginning. Where its maps name a leaf, the outer one leaves it alone.
- **Tiers.** `FsMetadata` while a map of one of the checkpoints in the ring names the leaf.
  `JournalResidue` when none does: the leaf is whole, and what it names could have been given away
  at any time since. No deletion is dated, because APFS keeps no such date.
- **Not read**: containers with blocks other than 4,096 bytes, which only exist when somebody asked
  `newfs_apfs` for them, encrypted volumes, sealed system volumes (their nodes have no header),
  files that macOS compressed (`decmpfs`), the second device of a Fusion Drive, and a ring in
  pieces. A deleted file whose copy still exists is left to carving, because its extents are in use.
  A former leaf of a container that began elsewhere, which no map names any more, is read from the
  wrong beginning. Then only the picture that has to be there tells. Removing one of these limits
  updates this paragraph in the same change.
- What a crafted container can ask for has bounds that no value on the medium decides: the blocks of
  the ring, the nodes known and followed, and the files and extents of what is lost. A container
  with more nodes than are held yields nothing, because a file that exists could be taken for a
  deleted one.
- Reference: Apple's *Apple File System Reference* (2020). The checksum is tested against blocks
  that macOS wrote.

## Spec: btrfs deleted-file recovery

- **Finding the volume.** The superblock has four places in a volume: 64 KiB, 64 MiB, 256 GiB and 1
  PiB. Each copy says which of them it is, and so where the volume begins, also when the first was
  written over. A copy counts when its magic, its place and the `crc32c` of its bytes from 32 on are
  right, and the one of the newest generation is read.
- **Addresses.** Every address in a tree is *logical*. The chunk tree says where on the device it
  lies, and no address is ever taken for a position. The superblock has the chunks that hold the
  chunk tree itself (`sys_chunk_array`). These are read whole rather than followed, because the
  former leaves of that tree are in them too, with the chunks that were given up since. Some of
  those held the chunk tree before, and are read in turn. Each chunk is kept with the first
  generation known to have it, and an address that was written in one generation is looked up in the
  chunk that had it then. A balance moves every tree and gives up the chunks they were in, so what
  was deleted before it is only found this way.
- **The tree of devices** says the same from the other side: which address each extent of a device has.
  It lies among the other trees, and so do its former leaves. An extent does not say whether it is a
  copy of its chunk or a stripe, so it counts only in a volume of one device.
- **One device.** A chunk counts when one of its stripes is on the device of this superblock. `DUP`
  has two there, and a tree block is read from either. `RAID1`, `RAID1C3` and `RAID1C4` have one
  whole copy. `RAID0`, `RAID10`, `RAID5` and `RAID6` have only part of the content, so an extent in
  such a chunk is a gap.
- **Tree blocks.** A block states its volume, its address, the generation that wrote it, the tree it
  was written for, and a `crc32c`. Nothing is taken from one whose volume or checksum is wrong. A
  volume that was given another identity keeps the former one in its blocks, and its superblock has
  both (`METADATA_UUID`). A pointer names an address and a generation, and leads to no block that
  states others.
- **What tells a tree block in the sweep** is its header. The flags are the same in every one, but for
  the bit of those that a balance moved: written, and with references as they are kept since 2009. Of
  the 32 bytes that there are for a checksum, `crc32c` leaves 28 empty. The checksum itself is
  verified when the block is read, because how much it covers is for the volume to say.
- **Without a superblock.** Every format writes over the first, and `mkfs.btrfs` over the chunk tree as
  well, which is right behind it. The blocks that the sweep noted say the rest. Those of one identity
  are one volume, unless a superblock leads to it.
  - Its addresses are in the leaves of the chunk tree and of the tree of devices, wherever these are.
    Of a volume that has lost them all nothing is read.
  - A tree block lies somewhere, and states an address that a chunk puts at a distance from the
    beginning. So each shows a beginning, and the volume has the one that most of them show. When a
    chunk has two copies, its blocks show a second one, as far from the first as the copies are from
    each other. The two are equals only when all of one copy is gone. Then it is the one where a
    partition begins, or else the first.
  - A tree block is as large as its checksum is right for. The volume is as large as the chunk tree
    says that the device is, or else reaches as far as its chunks do.
  - The trees it had in the end are those of the newest tree of roots that is left. The root of that is
    written in every generation, and is its uppermost block.
- **A copy of the volume** states the same identity. A block says something of this one only when it
  lies where a chunk has its address, or when no chunk is known to have it.
- **Former blocks.** btrfs writes no block in place. What changes is written elsewhere, and the
  block it replaces stays until its place is given away. The trees of today are followed from the
  superblock down to the pointers to their leaves, and so are those of the generations before, which
  the superblock names in `super_roots`. Then the chunks for metadata are read whole, once, and the
  blocks that the sweep noted anywhere else. A leaf among them is one of today, or a former one.
- **Which files are deleted.** A leaf describes files of the tree it was written for. A file in a
  former leaf is deleted when that tree has no inode of its number any more: btrfs gives no number
  twice in a tree. A snapshot shares the leaves of its source, and these go on naming the source. So
  a leaf that only a snapshot has is a former one of the source. When the tree itself is gone, its
  files can be in a snapshot of it, where they have the same number and were made in the same
  generation. An inode without names is deleted as well, and is there until nothing has the file
  open.
- **Which files the volume has**: those with a name in the leaves that its last
  trees lead to.
- **What is reported.** `INODE_ITEM` has the size, the mode and the times, `INODE_REF` the name, and
  `EXTENT_DATA` the extents. They can go on in the next leaf. Each is taken from the newest leaf
  that has it, but a size of zero does not go before another: a file is emptied while it is deleted.
  The content of an extent begins at `disk_bytenr + offset` and has `num_bytes`. That of a small
  file is in the leaf, from byte 21 of its item on. An extent that is compressed, encrypted, a hole
  or not written yet is a gap, also when an older leaf had bytes there.
- **What is in use** are the extents in the extent tree of today, and every valid tree block,
  because it is the last that was written where it lies. Only a leaf that holds the content of a
  deleted file is not counted. A snapshot or a copy can share an extent with a deleted file. It was
  allotted no later than the leaf that has it for that file, and is none of another.
- **Tiers.** `FsMetadata` while the trees of today or of the generations before lead to the leaf.
  `JournalResidue` when nothing does: the leaf is whole, and the extents it names could have been
  given away at any time since.
- **Not read**: volumes sealed with `xxhash64`, `sha256` or `blake2b`, compressed extents, and the
  log trees of `fsync`. btrfs leaves what does not get smaller uncompressed, so a JPEG or a PNG is
  as it was even under `compress=zstd`. Removing one of these limits updates this paragraph in the
  same change.
- What a crafted tree can ask for has bounds that no value on the medium decides: the blocks known,
  those followed and those waiting to be, and the files, names and extents of what is lost. A volume
  with more tree blocks than are held yields nothing, because a file that exists could be taken for
  a deleted one.
- Reference: the btrfs on-disk format documentation and `include/uapi/linux/btrfs_tree.h`; Rodeh,
  Bacik & Mason, *BTRFS: The Linux B-Tree Filesystem*, ACM Transactions on Storage 9(3), 2013.

## Spec: JPEG validation state machine

- **A signature is `SOI`, the `0xFF` of the next marker, and a code that a segment follows** (T.81,
  Table B.1) or one more fill byte. The first three bytes alone are in every 16 MB of any data. The
  fourth rules out four in five of these places, each of which would have to be read again. Two
  signatures can overlap, because the last byte of the three is also the first.
- States: `SOI` → marker-segment loop (`APPn`/`COM`/`DQT`/`DHT`/`DRI`/`SOFn`) → `SOS` →
  entropy-coded scan (with `RSTn` in cyclic order when `DRI` set) → `EOI`. Every segment length is
  bounds-checked against remaining candidate range before use. A frame with another precision, sampling
  or table than its marker allows (T.81, Table B.2) begins no image, because no decoder opens it.
- **An image is whole when every MCU its frame requires decodes and `EOI` follows the last of
  them.** The markers alone do not tell. Zeros, text and the scan of another photograph hold none
  that is out of place, so an image in two pieces would pass for a whole one with the gap inside.
- **That it is one photograph is for its pixels to say.** The first half of one and the second half of
  another can lie one right behind the other and have the right number of MCUs together. A whole image
  that clears the size floor is asked for it ("the pixels at a join").
- Some encoders leave stray bytes before `EOI`, and decoders pass over them. Up to
  `MAX_PADDING_BYTES` belong to the image, unless they are more MCUs up to the marker
  (`ScanStop::Long`): then something else was decoded in its middle. When a block of another photograph
  had taken the place of one of its own, 1,300 bytes and more were left over behind the last MCU. It
  was less between two shots of one scene and where the picture ends in a plain bar, for 64 bytes hold 25
  MCUs of that. Of 1,840 images of cameras and programs none has a byte there.
- Where the scan stops decoding is the **fragmentation point**, and the candidate is queued for
  stage E. With no MCU decoded it is no image.
- **What the entropy decoder does not know is judged by its markers up to `EOI`**: progressive and
  arithmetic coding, a scan per component, a frame of a video that lacks its tables. In the scan,
  `0xFF` must be followed by `0x00` (stuffing), `RSTn` in cyclic order when `DRI` set, or a legal
  marker. Such an image is whole or it is rejected: nothing says where one breaks off, and one with
  something else in its middle can pass for whole.
- Fill (`0xFF`) before a marker ends after `MAX_FILL_BYTES`. A few are written to align the marker,
  and an erased area is full of them for as far as it goes.
- EXIF `APP1` thumbnails are extracted as separate artifacts, tier `PartialOrThumbnail`, whatever
  became of the image around them. When the same extent also validates as a standalone contiguous
  image (the thumbnail carved directly out of a broken parent), the finding-merge rule applies: the
  merged finding keeps `ContiguousCarve` — it genuinely validated end to end — with the parent
  offset retained as provenance.
- **The thumbnail of a photograph that did not come back whole is written whatever its own size.** It
  can be all that shows the picture, and at 160 by 120 pixels it lies under any useful size floor.
  - The photograph has to clear the floor instead, as far as what is left of its header states a size.
    Otherwise it is the thumbnail of a small picture, of which nobody asks for more.
  - It is recorded with the camera and the date of the photograph, which are read from that header. So
    it stands beside the pictures of that day.
  - Of findings with the same bytes the first one is written, and these come last in their tier. When
    the photograph came back from another place, the thumbnail that lies there is the same, and none is
    written.
  - Many of one size near each other are the mark of a cache (`CacheNeighbour`), but not when they lie in
    photographs. So its size is not held against it.
- **A candidate that cannot be completed is reported as the part of itself that decodes**, when its
  frame clears the size floor and at least `MIN_PARTIAL_PROGRESS` of it decoded. A photograph whose
  remainder was overwritten is not recoverable, but its beginning is on the medium and decodes: a
  3072x2304 frame the decoder walked 58% of is the top thirteen hundred rows of the picture, which
  is the difference between recognising a photograph and having nothing.
  - Where a search was made, it says where the photograph ends ("a photograph in pieces"). This is
    for one that was not searched for, or that breaks off within its first cluster.
  - The extent runs from the header to the last byte of the last **whole** MCU, not to where the
    stream stopped being this file: between those two are the bytes the decoder read on its way to
    finding out, and they belong to whatever followed on the medium.
  - The bytes reported are the medium's own. No `EOI` is appended and nothing is padded, so the
    digest stays the digest of what was there (`A-PROVENANCE`).
  - Tier `PartialOrThumbnail`, and the record carries how much of the frame decoded. A candidate
    reassembly completed leaves no partial behind.

## Spec: PNG validation state machine

- 8-byte signature → chunk walk: 4-byte length (bounds-checked, ≤ remaining range), type, data,
  CRC32 verified per chunk. `IHDR` first (dimensions sanity-capped), `IDAT` runs inflated
  incrementally (bounded output per step), `IEND` terminates.
- Without a whole `IHDR` it is no image, and nothing is searched for.
- The last bytes of the data can inflate to more than one buffer takes. The stream has ended only
  when all of that was taken.
- The image breaks off in the first chunk that is not whole: whose header the format does not allow,
  whose data does not inflate, or whose CRC is wrong. What comes before that chunk is right. Neither
  failure tells where in it the damage is, only that it lies before the place where the walk
  stopped. Both ends of that range are reported, and stage E starts from them.

## Spec: the search grid

A fragment begins where an allocator put it: on one of the units its file system allocates in, and
those need not lie on multiples of their size. A volume can begin at any sector (sector 63, on disks
partitioned before 2007), and FAT and exFAT count clusters from behind their tables.

- Each located volume states its range, its unit, and where the first unit lies. A header is searched
  on the grid of the volume it lies in, so headers of one region may be searched on different ones.
- Stepping on the real unit loses nothing, since every fragment boundary is one of its multiples, and
  leaves fewer places to tell apart: an eighth of them on a volume of 32 KiB clusters. A unit smaller
  than `BLOCK_BYTES` is stepped on as well, since a coarser grid would step over most of the
  boundaries.
- **A piece ends on that grid, or where something begins that was written over it since.** That has the
  clusters of another volume. So for the end of a piece the grids of all volumes there count, and the
  blocks of the medium: a partition begins at one on any disk that was partitioned since 2008.
  - Two ends can lie within one block then, and a decoder gets over the bytes in between whatever they
    are: over 512 of noise in 2 of 100 cases, and of text in 58. So what lies less than a block behind
    another end has to show that it is the photograph's.
- Volumes of several formats overlap. A file begins where a unit does, so only the grids that hold
  the header count, and the finest of them holds every place of the others.
- Where no located volume holds the header, the unit is `BLOCK_BYTES`, counted from the header. A
  resumed run takes the volumes from the manifest.
- A header off every sector boundary is an image inside another file and tells nothing about the
  grid. It is searched on that of the one volume there, or on `BLOCK_BYTES` from zero.

## Spec: where a piece can begin

The pieces of photographs are looked for in the **leftovers**: the JPEG data that nothing has. The
sweep says where that is ("the balance of a medium").

- What another recovery accounts for is left out (`A-PROVENANCE`), and so is what a volume of today
  has in use, and what does not read. Of a block that somebody has a part of, the rest is seldom a
  piece and is left out as well.
- The blocks next to each run count with it. A cluster need not begin where a block does, so the
  first and the last block of a piece can be half another file's. Two runs with less than 16 blocks
  between them are one, unless a blank block lies there: a flat part of a picture does not look like
  the data of one.
- **They are recorded in the manifest**, at most `MAX_LEFTOVERS` of them, the longest. A search can
  go on from there without reading the medium again.
- The rest of a PNG is looked for at every place, because its checksums rule one out at less cost.
- Reference: Garfinkel (DFRWS 2007), on ruling out what a fragment cannot be before joining any.

## Spec: what a decoder can say of an assembly

- **Structural validation alone is not sufficient for JPEG.** Roughly a quarter of the byte values
  following an `0xFF` make the marker parser read a segment length *out of the unknown bytes*, skip
  up to 65533 bytes and carry on. Random data therefore produces "valid structure" routinely.
- A reassembled JPEG is reported as whole only when its **entropy-coded scan decodes** from the first
  byte over the whole assembly: every MCU the frame header requires, then `EOI`. This is exact, not a
  threshold. The extents end at the byte the decoder confirms.
- **It is necessary and not sufficient.** Cameras share their Huffman tables, so the data of one
  photograph decodes as that of another. In the middle of a foreign photograph the decoder notices
  nothing in 93 of 100 cases within 128 KiB. What belongs together is for the picture to say ("the
  evidence of the picture").
- **Progress is MCUs decoded**, never a stream position. Garbage fails on the first Huffman code
  outside the table, so progress cannot be inflated.
- **No level lies beyond black or white.** A DC coefficient that says so ends the data there, with a
  slack of one level for encoders that are not exact.
- **An image that breaks off ends where an area begins that was never written.** A medium gives back
  zeros or `0xFF` there, for megabytes. The first decode as flat blocks, and the second read as fill
  before a marker. Counted, they would put the break far from the join and pass for progress. So the
  image ends before the first sector that holds one value throughout, and before the fill of the
  marker that ends its data.
  - The two bytes before such a sector must not both have that value. A row of it that began earlier
    is picture data: a flat part of one is such a row, and only by chance begins where a sector
    does.
  - An image whose scan decodes to its end keeps all of it.
- The decode is **resumed, not repeated**. A decoder stops between two MCUs and goes on from there at
  another place, so a place costs what is read of it and not the path that leads there.
- A PNG needs no such oracle: the CRC32 of the chunk that goes across a join covers both sides of
  it. So it has a search of its own, below.
- Scope is baseline and extended sequential Huffman (`SOF0`, `SOF1`). Progressive and
  arithmetic-coded frames are reported as unsupported and are **not reassembled**: claiming a
  recovery from a coding the oracle cannot check would be a guess.

## Spec: which candidates are searched, and in what order

A search bounded by a clock spends itself on whatever it reaches first, so what it reaches first is
part of the algorithm rather than an implementation detail.

- **A candidate is searched only if its frame declares a picture at least `min_long_side` pixels on
  its long side.** A frame states its size before its data, so this costs a header read and no
  decode. It is what stops a used disk's thumbnail cache — which outnumbers its photographs by two
  orders of magnitude — from spending the budget: a cache entry is a whole small file, and no
  reassembly of one could produce anything but the small file it already is. Candidates below the
  floor are counted and reported, never silently dropped; a format whose parser does not report
  dimensions is never read as "too small".
- **Nothing is searched for whose place has an owner.** An image that begins in a file of today, or
  in one that came back, is somebody's. It is counted as known, and not listed among the broken.
- **Photographs come before PNGs, and those of which the most units decoded come first** — MCUs,
  counted absolutely and not as a share of the frame. A frame the decoder walked thousands of MCUs
  into is a photograph whose first piece survived; one it walked three into is a signature that
  landed on plausible bytes. A share does not separate those, because it measures the frame and not
  the evidence. Ties keep medium order, so two runs over one medium agree. A photograph that is whole as
  it lies has nothing to gain in most cases, and comes behind all others. PNGs come in the order of the
  medium, a region at a time.
- When the budget runs out, or the run is cancelled, the searches under way end as well, within a
  second. What was not tried is reported as not tried (`A-CONFIDENCE-HONEST`).

## Spec: resuming a search

Locating a fragmentation point costs the sweep and the validation pass — hours on a terabyte —
and establishes the same point every time. Searching from one costs minutes. So the points are
**recorded**, and the search can be run again from them alone:

- Every fragmentation point carving localizes is written to the manifest with what the decoder
  established about it: header, break point, last whole unit decoded, declared dimensions, and the
  decoded/required counts. They are recorded whether or not the search that followed found
  anything — a point the budget never reached is exactly the one worth trying again.
- An image that filesystem metadata gave back whole breaks off as well when it lies in pieces. It is
  no such point: nothing of it is missing, and a search could only add a wrong copy of it.
- With them go the leftovers, the volumes and what does not read. What the earlier run brought back
  has its bytes, and no search takes any of them. Only an image that is whole and is listed as broken
  all the same, because its pixels are torn, is open to a later search as it was to the first one. So is
  a piece without a header, which another header can show better. It is reported again.
- A resumed run reads all that back and starts at stage E. The sweep, the filesystem pass and the
  validation pass do not run. A manifest of an earlier version has no leftovers, and then the medium
  is read `MAX_GAP_BYTES` around each broken photograph to find them.
- The medium is still read. Every extent a resumed run reports is fetched back and hashed exactly
  as a scan's is, so a session pointed at the wrong medium recovers nothing rather than something
  wrong.
- A record naming a format this tool does not recover, or whose break point does not lie past its
  header, is skipped rather than guessed at.

## Spec: reading the medium for a search

Thousands of places are held against each photograph. Served from the medium each would be a seek, and
on rotational media a seek outweighs the decode it feeds by three orders of magnitude.

- **For photographs the leftovers are read once**, in the order of the medium, and what they say is
  kept in memory ("the index of a medium"). Only the places that the index proposes are read again,
  through a cache of the last blocks.
- **For a PNG the stretch it can reach is held in memory**: `MAX_GAP_BYTES` on both sides, and its
  first piece. Consecutive regions overlap by at most that reach, so nothing is read more than twice.
  An offset outside of a region reads as the end of the input.
- Damage the sweep recorded is read around. It costs the search what it holds and nothing beside it,
  and a failing disk is not asked for the same sectors again.

## Spec: the evidence of the picture

Says how much more likely some data is as the continuation of a photograph than as anything else. It
is what tells two photographs of one camera apart, and what notices that a piece has ended.

- **A window** is eight MCUs in a row. Its level is the mean of its brightness and of its two colours.
  Its first line of pixels has a level as well, computed from the coefficients that act on it.
- **Two things foretell a window.** The thumbnail in the header shows the level of all of it. The row
  above shows its first line, by its own last line, and how that changes from one MCU to the next.
  - Which part of the frame the thumbnail shows, and how its tones differ from those of the picture,
    is fitted to what is known of the photograph. One without colour is not used.
  - **The thumbnail is held to what the rows say is one picture.** It has to tell enough of that before
    it speaks against it for the first time. One of another picture often shows the same sky and then
    none of the rest, and one of a page of text shows next to nothing. Without this, both would end
    their photographs after a few rows.
  - The row above is that of the photograph. In the first row behind a join it lies in front of it.
- **The data foretells itself as well**: by the window before, by its own row above, by its mean, by
  the level it rests on, and by black and white. A wall goes on like a wall wherever it comes from.
- **The evidence is the logarithm of the ratio of both likelihoods, summed over the windows.** Only
  what the photograph foretells better than the data itself does speaks for it. In the
  photograph's own data it rises, and in any other it falls.
- Every likelihood is a Student's t distribution of two degrees of freedom, because pictures have
  edges. How far off each source is as a rule is learned along the way.
- **What is finer than a source can see is nothing against the photograph.** A wall that rests on one
  level foretells itself more finely than a thumbnail does. So the likelihood by the thumbnail or the
  row is raised by as much as that of the data itself falls when it is blurred as much.
- **Data at rest is nothing against the photograph when the thumbnail shows its level**, to within
  `SHOWN` times what the thumbnail is off by as a rule. A black bar, a white frame and the dark around a
  flash do not change at all, and foretell themselves without any error. A thumbnail has the noise of its
  own coding. Without this, such a photograph ended a few rows into its bar.
- Where a decoder is let in without what came before, levels are right but for a constant. The
  evidence of an index is computed without it, and that of a decode with it.
- **Measured** on whole photographs of 97 cameras: within one, the evidence falls by more than `FALL`
  in 3 of 95. By the rows alone the end of a piece is noticed within 512 MCUs in 99 of 100 cases, and
  placed to 64 of them.
- References: Pal, Sencar & Memon, DFRWS 2008, who judge a join by sequential hypothesis testing;
  Uzun & Sencar, IEEE TIFS 10(8), 2015.

## Spec: the index of a medium

Holds what every place of the leftovers says as data of one coding, in a thirteenth of its bytes.

- **A coding** is the sampling factors, the Huffman tables of each component and the restart interval.
  The quantizers are not part of it: the index keeps numbers before they are multiplied, so one
  reading serves the photographs of every camera with these tables.
- The medium is read for `CODINGS_AT_ONCE` codings at a time, first for those of the photographs that are
  put together, and then for those that are only there to read pieces without a header. Of the second kind
  it is one time, and the index keeps nothing but where their data lies.
- **A decoder is let in at the first byte of each run and after each fault.** It is in step with the
  data after 100 bytes in half of the cases, and after 640 in 99 of 100 (Klein & Wiseman, 2003). What
  it goes through without a fault is a **strand**.
- Of a strand the index keeps the level of each window and of its first line, whether an image ends
  with it, and **how many MCUs lie before each sector**. A piece begins at a sector wherever its
  volume does, and what lies in front of it can have far more units to a byte.
- A strand ends at the first restart marker, behind which levels do not go on. It still says how many
  units lie before that.
- **To propose**, every place of the grid is held against the photograph by its first windows. The best
  sixty-fourth of them, and all at which the image ends with as many units as are missing, are held
  against it by the evidence of 640 units. From that goes the logarithm of how many places lie nearer:
  an allocator that finds no room goes on nearby.
- A place in front of the end of an image is proposed up to the last bytes of it. Where fewer units are
  left than a window has, their number alone speaks for it.
- **Bounds**: `MAX_INDEX_BYTES` for all strands, and `STRETCH_BYTES` for what one stretch of the medium
  says. When there is more, the manifest says so.
- **Measured** among 343,000 places: the right one is the best in 98 of 100 cases.

## Spec: the pixels at a join

Two shots of one scene, taken a moment apart, have the same tones in nearly the same places, and the
evidence takes one for the other. But no hand holds a camera still to the pixel.

- The photograph is decoded up to behind the join. Its first row of units there is looked at in
  windows of `WINDOW` pixels, along the line where it touches the units above. The unit that goes
  across the join and the one behind it are left out, as they are garbled in any join but the right
  one.
- **How much of a line the one above it foretells** is the square of their correlation. What that
  leaves open is held against the least that is left open around there: by `NEAR` lines above and below,
  and by the lines where the rows of units above and below meet their neighbours. So a join says nothing
  where the picture changes at every line, nor in a sky that is all grain.
- The logarithm of the ratio, summed over the windows, is what the pixels say against the join
  (`torn`). It is less than nothing where the picture goes on. A join with more than `TORN` is refused.
- Three lines on each side are the fewest that do: a video camera draws its lines in pairs, and only the
  third is of another.
- **Measured** at the 38,900 places where a cluster ends in photographs of 97 cameras: none says more
  than 5 against itself, and 99 in 100 say 30 for themselves (`SEAMLESS`). Of 212 joins between shots
  that lie 0.2% to 2% of the picture apart, and that the evidence would take, 94 in 100 are refused,
  and three say 30 for themselves. The fewer units lie behind a join, the more pass: 5 in 100 with 80,
  and 16 with 40.
- **A piece is asked the same at every end of a cluster in it** behind which at least a row of units
  lies. The decoder goes on in the data of another photograph, and the evidence can fall rows later. The
  pixels say some of it at every end within a row of the right one, and most of it there.
  - Lines that a program drew into a photograph tear it too, and so do a wall and a page of text. So what
    the row above tells for going on is held against the pixels, which have to say `OUTWEIGHED` times as
    much. In 1,774 whole pictures they say more than `TORN` at 201 of 347,000 ends of clusters. Weighed
    like this they do at three, all in a page of text. Between shots that lie up to 2% of the picture
    apart they say it at 682 of 792 joins, and 19 of these are outweighed.
  - **Where the pixels say nothing the thumbnail does.** In a sky that is all grain no line foretells
    another. So a piece also ends where the evidence falls by `FALLS` within two rows, and nothing but
    the rows of what follows makes up for it within eight. That is asked when nothing goes on anywhere
    any more. It is so at none of 82,000 ends of clusters within photographs, at four of 8,800 in
    pictures with bars, and at 998 of 1,000 where another photograph begins.
- **A photograph that is whole as it lies is asked the same at every end of a cluster in it.** The pixels
  refuse the joins between two photographs in 97 of 100, in 95 between shots that lie 0.2% to 2% of the
  picture apart, and in 73 when these lie 0 to 4 pixels of 2,048 apart.
  - One whose levels leave what a picture has is two photographs whatever the pixels say. Of the whole
    ones measured none does.
  - **They prove nothing.** They say so of 89 among 1,728 whole photographs as well. So this is a doubt
    that only a search settles ("a photograph in pieces"). The image is reported as it lies, and among
    the fragmentation points too, with the place where its pixels say most.
- Reference: Memon & Pal, IEEE TIP 15(2), 2006, who compare the pixels on both sides of a join. A dark
  or a plain picture differs little anywhere, so here the lines around the join say what is little.

## Spec: a photograph in pieces

Joins the pieces of one photograph, at any distance and in any order.

1. **The first piece is decoded on past its end**, until the decoder fails or the evidence falls by
   more than `FALL`. Up to `MOST` ends of clusters near there are taken for its end.
   - **It ends before that where its pixels say that something else begins** ("the pixels at a join"), and
     so does every other piece.
   - A piece has at least one cluster, and all of its first one is the photograph's, or nothing of
     the piece is. So a fall within one cluster is something in the picture when the cluster begins as
     the photograph's, and evidence for a place counts from the end of its first cluster. Where nothing
     changes across the beginning of a cluster (`rests_across`), nothing says that it does not.
   - **No piece ends where the data goes on by itself**, whatever photograph it is of. The row above says
     so by the most that it gets to over the next row, of 998 in 1,000 clusters within a photograph, and
     of 5 in a million that begin with anything else.
2. **At each end the index proposes places.** The best are decoded, 512 units of each, and of those the
   best four for 4,096. A place is **worth** what it tells more than going on where the data does. It is
   taken from `WORTH_TAKING` on, unless the pixels refuse it.
   - When an image ends there with the last unit of the photograph, that tells as well: the logarithm
     of its number of units, since one end in so many does by chance.
   - **Of a last piece within one block the picture tells little**, and most files end with one of a few
     hundred bytes to a few thousand. So the pixels count for it as well, `MOST_BY_PIXELS` at the most.
     `SURE_BY_ROWS` is enough for it then, with a thumbnail too: little speaks for a wrong one either.
3. **The same is asked of the piece that begins there**, until `EOI` follows the last unit.
   - **A photograph can turn out to have gone wrong**: its last piece shows it up to the end, and an
     image ends there too soon, or there are all units and no end, or the levels leave what a picture has
     while the data goes on. Then that piece is another part of the photograph, or another shot of the
     scene.
   - **Unless only its last cluster is something else's.** The row above says so when it tells less than
     nothing for the units behind the cluster before that. Of 4,500 ends of the piece's own 7 told
     that little, and of 3,200 of other images none told `WORTH_WEIGHING`. Then nothing is taken back.
   - **It went wrong where its pixels say most against going on**, when they do, at the end of a cluster
     in any of the pieces: the other shot can lie in pieces as well, and those join each other as they
     should. The photograph ends there, or in front of that where its evidence fell before, and the
     search goes on from that end.
   - Otherwise it did at the join that is worth least. That one is taken back with all behind it, and
     its place is not proposed there again. One across which the pixels go on (`SEAMLESS`) is taken
     back only when the row above told `WORTH_WEIGHING`: in a plain sky another shot goes on as well.
   - **One that has all its units and its end is asked the same**, as a photograph is that is whole as it
     lies. When its pixels are torn it ends there, and the search goes on. If that comes to nothing
     better, the photograph is what it was.
4. **A fall that nothing goes on behind is passed**, a row further on. It is noted unless what follows
   makes up for it: the evidence gets back to no more than `UNEXPLAINED` below what it was, and rises by
   `RISES_AGAIN` from its lowest. Plain data says little against any picture, and nothing for it. Of 4,976
   falls where the data of another photograph began 21 would pass by the first alone, and four do by both.
   Less than a row never makes up for it, because the decoder fails there where a piece has ended.
5. **What stands.** A join does when the picture tells `SURE` for it, or `SURE_BY_ROWS` without a
   thumbnail, and `CLEAR` more than any other place with other data does.
   - The right number of units speaks for all pieces together. It makes up for what the picture lacks,
     as long as all that is lacking is no more than its logarithm.
   - **Without that number the pixels have to speak for a join** (`SEAMLESS`). Another shot of the scene
     tells as much by its tones, and where the pixels say nothing nobody does.
   - **When two places tell as much, neither is taken.** The photograph ends there, and the record
     states both (`may_go_on_at`). The number of units does not choose either, when the photograph has
     the right one by way of both.
   - A join that does not stand does not say either where the piece before it ends. That goes as far as
     it shows itself.
   - Two places with the same data are two copies, and no such case.
6. A photograph all of whose joins stand, with its last unit and its end, is decoded once more from
   its first byte. Then it is `Reassembled`.
7. **Of any other the part up to the first join or fall that does not stand is reported**, as
   `PartialOrThumbnail`. It ends with a cluster: the last of which the beginning is proven to be the
   photograph's. The decoder does not say where it ends, because it goes on in what follows.

**Several photographs** want the same places. Each is put together as if it were alone. Where two whole
ones share bytes, the one whose weakest join is stronger has them. The others are put together again
without, up to `MAX_ROUNDS` times, and so is one that could not choose between two places of which one
has an owner now. Of the parts of two that are not whole, the one with the stronger joins has what both
came to, and the other ends in front of it. What comes out does not depend on the number of threads.

**A photograph that is whole as it lies and whose pixels are torn** is one of them. Something spoke
against it, so any other with a claim to its bytes comes before it. When the search finds what goes on
where it breaks, or what its second half belongs to, it is what that says. Otherwise it stays whole, as
`ContiguousCarve`, and so it does when the time runs out before it is searched for.

**An image inside another header.** Two headers can lead to the same data. The outer one is the
photograph's, unless only the thumbnail of the inner one shows the picture: then the outer one broke off
in front of it.

**A file of today in pieces** is not searched for. Its volume says where they lie, and it is recovered
from that as `FsMetadata`.

**Restart markers** need nothing of their own. The decoder refuses a marker that is not the next one,
and behind one the evidence goes on with the levels as they are. Of 97 cameras 14 write them.

**What does not come back.** A photograph whose header is broken off as well: the segment that breaks
off is no data, and nothing here looks for the rest of it. One that has nothing but a flat area behind a
join and no right number of units. Of two places that tell as much, both. Of a picture of text or of a
screen, more than its beginning: its rows do not go on from each other. Of one without a thumbnail, where
a row takes more than a cluster, what lies behind an edge that goes all the way across. And some whose
last cluster lies apart from all the rest, the more the less that cluster holds:

| Bytes of the photograph in its last cluster | Whole again |
| --- | --- |
| under 256 | 1 of 81 |
| 256 to 511 | 57 of 90 |
| 512 to 1,023 | 257 of 306 |
| 1,024 to 1,535 | 209 of 225 |
| 1,536 and more | 1,515 of 1,539 |

**What cannot be told.** Each of these takes two shots of one scene:

- Two that hardly moved, or are cut where the picture is plain, and that have as many units in front of
  the cut. One can then be whole with the end of the other. Of 1,200 photographs that lie 0 to 4 pixels
  of 2,048 apart from another one that was cut as well, that is one.
- The first half of one right in front of the second half of the other, with as many units, where the
  pixels do not tell or where what belongs there is gone. The validation takes both for one file. That
  is so of two photographs of different scenes as well, once in so many as they have units. When that
  second half lies in pieces, the search joins them to it: of 240 first pieces whose own rest was gone,
  with another shot right behind them from the same place of the picture on, 3 came out whole.
- The first piece of one right in front of the other's data, where the picture is plain. The number of
  units says that something is wrong, and the pixels do not say where, so what is reported can hold bytes
  of both. Of 7,453 beginnings with the rest of another photograph right behind them that is so of one,
  and of five when the rest goes on from the same place of the picture.

- Reference: Pal & Memon, IEEE SPM 2009, for the graph of pieces that this searches one edge at a time.

### Measured recovery

Recovery rates are measured per fragmentation pattern against planted ground truth, and the suite
holds two different things:

- **Zero fabrication is absolute.** Every reported reassembly must be byte-identical to what was
  planted, and every part of one a run of its bytes, read from where they were planted. A tool that
  recovers more by occasionally assembling bytes that were never a file is worse than one that recovers
  less, because an examiner cannot tell the two apart.
- **The rate is measured, not assumed**, and held to a recorded floor so a regression fails.

`crates/argos_engine/tests/recovery_rate.rs` prints the rates, over eight photographs from the same
encoder on one medium for each pattern: two, three and four pieces, near and 192 MiB apart, in any
order, with a piece of another photograph right behind a break, and on a volume that begins at sector 63.
All of them come back. Of those whose middle or end was written over, all give back their beginning.

On 180 photographs, 68 of them each of a camera of its own and 40 two by two of one scene, and on 69 of
them without their thumbnail, each cut at random three times over, in a volume that begins at sector 63:

| Pieces | How they lie | Whole again |
| --- | --- | --- |
| two | near, in the wrong order, 200 MiB apart, or all photographs mixed | 2,969 of 2,988 |
| three | near, or mixed | 1,464 of 1,494 |
| four | near, or mixed | 1,442 of 1,494 |
| two or three, the last of a cluster at the most | the last one apart from the rest | 2,039 of 2,241 |
| two or three, of two shots of one scene written in turns | the pieces of both by turns | 480 of 480 |

No piece was put where it does not belong. Of 1,578 photographs whose rest is gone, no part holds a byte
of another one. Of 1,570 that have the end of another one right behind their first piece as well, one
part holds some of that, less than 1% of a photograph. One more had as many units as it needs with that
end by chance: it is reported as it lies, and as broken where the other begins. The parts have 99.5% of
the beginning that is there, and none has less than 97%.

## Spec: a photograph with a part gone

Of a photograph of which some was written over, the beginning says what it is and the rest is still its
data. All of it goes into one file, with grey for what is gone.

1. **The units of the end are counted from the last one back.** The header states how many there are, so
   each unit of the end has its place in the picture, whatever became of those in between. The index says
   where on the medium an image of the coding ends, and how many units lie in front of that.
2. **Which end it is** is for two things to say that know nothing of each other.
   - **The bytes.** The rows above what is gone and those below it say how many bytes a unit takes there.
     Between the two parts lie as many as the missing units take, within `MOST_EXCESS` and `LEAST_EXCESS`.
     The end of the next file lies behind all of that one as well. Of 22,236 holes these limits refuse 63.
     Of 7,054 with the end of a neighbour of the same size behind them they let none pass.
   - **The thumbnail.** The evidence is asked from the last unit back, where the row below foretells a
     window as the row above does elsewhere. It has to tell `LEAST_TOLD`, and more by the square of how
     far the bytes are from what is expected.
   - A plain picture foretells itself better than any thumbnail does. So each window may tell `IN_ANY`
     against the photograph. None may that rests on one level, and none where the thumbnail shows black or
     white, because the end of any dark picture looks like that of another.
   - Another shot of the scene shows the same as the photograph does, and only the bytes refuse its end.
     The ends are asked in the order of how well their bytes fit, and the first that passes is taken. Of
     several photographs that come to one end, the one has it from which least is gone, and the others
     look again.
   - **The beginning says how the thumbnail lies over the picture.** When it does not, the end has to, as
     the photograph stands.
   - A beginning of less than two rows is not believed but for its header: only a fault says there that
     its data is another photograph's. An end of less than one row is none, because by so few units nobody
     can tell how many bytes one takes.
3. **Where the end begins.**
   - A decoder is let in at each sector in front of it, and comes in step within a few hundred bytes.
     Decoders that are let in at each bit of the first `LET_IN_BYTES` go on alike from some place on, and
     that is the first one taken. With the bits of one byte alone 1,146 of 6,582 ends began with up to 14
     units that were none, and with these 2.
   - What it reads can still be another photograph's, whose data lies where the middle was and decodes as
     well. What is written over the photograph has the clusters of its volume, so the border is the end of
     one: of any volume there, or of a block of the medium. It is where two things together say most.
   - One is what the thumbnail tells of all units behind it, with `SLACK` for each window. In the row in
     front of the border that falls by 14 or more in 96 of 100, and within a photograph in 3.
   - The other are the pixels ("the pixels at a join"), which say `ALIKE` times as much and are all alike
     along a line. Where they say that the picture is torn, everything in front is another one's.
   - **Whether the picture goes on at an end** the pixels say when they are held against those of the ends
     behind it: they say at least a third as much for it (`SHARE`). They do so at 97 of 100 ends within a
     photograph, and did at 1 of 198 borders. When the picture goes on at the border, and nothing else
     marks that, all of it is of another photograph, whose lower part looks like that of this one. A tear
     marks one, and so does that nothing decodes in front of it.
   - Data that decodes from further than `ENTERED` behind the end of a cluster on began as something else.
     Up to the next end it counts only when the picture goes on there.
   - Clusters of two volumes can end a sector apart, and nothing tells two such ends from each other. Of
     those within `ENTERED` data begins at the last, and what lies in front of a hole ends at the first.
4. **How bright it is.** The data says by how much each block is brighter than the one before it, and that
   one is gone. So all levels are off by the same, and the thumbnail says by how much: the median over all
   windows. No block of a picture leaves what lies between black and white, which can move them further.
   Units at the beginning for which that leaves no room are garbled, and left out. Behind a restart marker
   the levels are the photograph's own, so a thumbnail that is off by more than `MOST_OFF` is of another.
5. **Where less than a row is gone the two sides touch**, and no thumbnail is needed. A row of a large
   photograph takes 16 to 50 KB, so this is so behind a bad sector and behind a small file.
   - With each number of units up to a row, other units of the last row above the hole lie over the first
     ones below it. The lines at which they touch tell for a number by how much nearer they are to each
     other than the line below is to the level of its own unit, with the brightness of the second part
     taken so that half of them are above and half below. They are summed as in "a piece without a
     header", 4, and the bytes of the hole are added (6).
   - The lines have to tell `LEAST`, and all together `LEAD` more than any other number, also one of more
     than a row, of which only the bytes tell. Of 1,544 holes 1,414 are told to the unit, three by up to
     two units off, and three by more. The rest is not told: in a plain sky every number is as good.
   - So the parts are a **chain**: from the beginning each goes on from the one in front of it, up to
     where the lines say nothing. An image ends only with the last unit, so for one that does only one
     number is open.
   - The pixels are asked at the end as at a join (`TORN`), here as behind any hole of less than a row.
     The end of another shot can have so many units that hardly any seem to be missing.
6. **What lies between two holes** is counted from neither side.
   - The pieces are taken out of the leftovers as those without a header are, 3 to 5, but as wide as the
     photograph. One of less than `LEAST_ROWS` says too little.
   - **Data of another photograph in one of them would get into this one.** So a piece begins behind the
     last end of a cluster at which the row above tells less than 4 for the one below it, also where the
     pixels say nothing because both are plain. It told less at 175 of 177 borders between the data of two
     photographs, and at one of 1,600 ends of clusters within one.
   - A photograph as wide that was written with finer steps has the same rows, and more contrast than
     there is between black and white. Where a piece does, and the row above says that it goes on in front
     of that, all of it is such a one, back to where this row tells less than 4.
   - Pieces that touch (5) have one place together. When the last of them touches the end, that counts it.
     When an image ends with it they are the end of the photograph, and are asked for in that place alone.
   - **The column** in which one begins is where the left side of the picture meets the right one, and
     what a restart marker leaves. The thumbnail shows it to a unit or two.
   - **The row** is for the thumbnail and the bytes to say. The thumbnail is held against the piece in
     bands of `HEIGHT` rows, each as bright as it likes. The logarithm of how many bytes a unit of the
     hole has against those around it follows Student's t with four degrees of freedom. Of 2,007 holes
     half are off by 1.6% where both sides take as many, and by 17.5% where one takes half as many again.
   - **How the thumbnail lies.** Cameras make it from more or less than the picture. It is off by a part
     of one of its pixels in the middle, and by up to three rows at the top or the bottom, in one of a
     hundred by more than six. It lies up to two units too far to one side. So all ways are asked in which
     it can lie, in steps of a quarter of a row, and in each every piece gets its best place behind the
     one in front of it. The parts whose place is known say it with them.
   - The thumbnail has to tell `LEAST_TOLD` for it at the best place, like for an end, which has only one.
     It has to tell more by the logarithm of how many places are compared, because one of many tells more
     by chance. On the same disks up to 0.8% of the units were in a wrong place without that, and up to
     0.2% with it.
   - A piece has a place when that is likelier than all others together, with none among them. None is as
     likely as something that speaks by `NO_PLACE` against the best. What has none may still be the
     photograph's, so its units may count for the hole that it lies in.
   - It is as bright as the thumbnail that lies so, and the chain goes on from the last one that has a
     place. Parts of which the pixels say that they are not of one picture are left out.
7. **The file** has the header and the data as the medium has them, bit by bit. What is gone is written as
   the shortest codes there are for grey, and the last of these leads up to the level of what comes next.
   The data behind that begins at any bit, so its bytes are others than those of the medium. The manifest
   says from which bits they were made (`rests`), and which rows show nothing (`missing_rows`). The file
   has to be a whole image like any other, and to open in the decoder that draws it, which asks more of a
   header than the data does.

Its tier is `Rebuilt`. A photograph that a file system named keeps its name and its dates.

**Measured** on 369 photographs, 97 of them each of a camera of its own, 80 two by two of one scene and
120 dark or with bars, on and off the blocks of the medium. What is gone holds other photographs, text,
noise or nothing. In the second row a volume was filled, half of it written over with other photographs,
and then a tenth of it 64 KiB at a time.

| What became of the photographs | Still there | Of that in front of the first hole | Of that back |
| --- | --- | --- | --- |
| one hole, of 64 KiB up to two thirds of the file | 76% | 51% | 97% |
| a second life of the volume | 56% | 43% | 72% |
| a quarter of the medium written over, 64 KiB at a time | 75% | 30% | 75% |

- With three sectors of each that do not read 97% of what is left comes back, and with eight 95 to 96%. Of
  photographs without a thumbnail that is 82 and 66%.
- Of what lies between two holes and has two rows, 81 to 89% are in their place to the unit, and 3 to 10%
  are a row too high or too low. Up to 0.6% are further off, and the rest has no place.
- The brightness is off by one level of 255 at the most in 1,734 of 1,982 rebuilt photographs, and by 14
  in the worst.
- One of the 1,982 has units of another photograph, which is another shot of its scene.
- Of 6,104 photographs with nothing but the ends of others behind them one got such an end. Of 1,280 among
  them that was the end of another shot of the same scene.

**What gets no place in the picture.** What lies behind a hole of a row or more when the photograph has no
thumbnail, or one that shows something else, or that shows as little as a plain wall does. A piece of less
than two rows between two holes, at which the chain ends as well. What is large enough of these is shown
by itself ("a piece without a header").

**What cannot be told.**

- Data of another photograph in the hole that has exactly as many units as are missing. That was so of one
  in a thousand holes that held data of the same coding. The validation takes the photograph for whole,
  and its pixels say that it is torn.
- Another shot of the scene in a hole of more than a row, when it lies in the same place of the picture.
- A photograph as wide with finer steps whose plain parts look like those of this one. Of 684 disks made
  to deceive in this way some of it got into the other photograph on five.

## Spec: a piece without a header

What nobody has when all photographs are put together are pieces of those whose header is gone, or that
have no place in their own. The header has the tables that the data is read with and the size of the
picture. Without it a piece is shown as a picture of its own: as wide as its photograph, and as high as
the piece is.

1. **Which header reads it.** Cameras write the same tables, nearly all of them. So a header is **lent**:
   of it go into the file the segments that say how the data is read, and nothing that says when its own
   photograph was taken and with what.
   - The headers are those of all photographs that broke off, of the `MAX_LENDERS` largest that came back
     whole, and of the one that a person has given (`--reference`). Besides these there are the typical
     ones: the example tables of the standard (T.81 §K.1, §K.3) for five ways of laying out a unit. They
     read the data of 90 of 97 cameras.
   - Baseline and extended sequential headers with one scan can be lent. A coding that only one photograph
     on the medium has is left out: a program that makes tables for each image makes them for that alone.
2. **What is left of its own header comes first.** Cameras write what reads the data at the end of the
   header, behind the EXIF with its thumbnail, so the first clusters can be gone without it. When segments
   that say all that a decoder has to know end where the data begins, the photograph is read with them.
   - It comes back as it was, when it ends behind as many units as they state. Otherwise it goes up to
     where something else begins, as a photograph with a header does ("a photograph in pieces"). Each unit
     is where it belongs, so its tier is `Rebuilt`.
   - When nothing is gone of the header, it is known where the image begins, and why nobody has it. The
     piece behind it that is as wide as it says is not shown. What does not begin within `STEP` of the
     header is no data of it.
   - When no picture opens with it because it is damaged, the data is a piece like any other.
3. **The last piece of the data is taken first**, and then those in front of it. The data of one
   photograph goes on into that of another without a fault. A sector of zeroes ends a piece. So does the
   last end of a cluster in front of the byte at which the data breaks, because what the decoder got to
   behind that is something else's. Of two ends that lie a sector apart it is the first.
4. **How wide the picture is.** The first line of a unit goes on from the last line of the one above it.
   - Each width is asked from the last unit back, `WINDOW` units at a time: how much better that line fits
     the unit so many before than the level of its own unit. The logarithm of a Cauchy distribution lets
     edges count for little. The width is the one that tells `MARGIN` more than any other, with twice as
     many units asked each time that none does, up to `MOST_ASKED`.
   - The data does not say whether the blocks of a unit lie beside each other or one below the other. Read
     as each of the lenders has it, the first line of the first block is the same, and another line
     touches it from above. The one that fits best says it.
   - It is right for 1,198 of 1,203 pieces of 40 rows, with 8 undecided, and for 839 of 843 of 10 rows,
     with 25 undecided. Some of the wrong ones are off by one unit, in pictures full of slanted lines.
5. **Where the piece begins.** Going back, the windows tell for the width as long as the picture is the
   same. It ends where they have told `ENOUGH` against it. Near that place the piece begins at the last
   end of a cluster at which the pixels are torn, or at the first when they are at none. What does not
   say by itself how wide it is, as a plain bar, is not shown.
6. **Which steps it has.** With the right quantizers the lines touch the best, which says how these
   numbers are to each other, and not how large they are.
   - The `MOST` nearest different headers are tried, those of a picture as wide first, and the typical
     one. Of those that fit as well as the best, within `AS_GOOD`, the first is taken with which the
     picture is `LIKELY`: it takes up at least 0.4 of what lies between black and white, and no more than
     all of it.
   - When there is none, the steps of the first are multiplied until it takes up all of that. A piece read
     with the finest steps there are would be grey, and with the coarsest ones only black and white.
7. **How bright it is.** The data says how levels differ, and not where they begin. The piece gets the
   middle of what leaves all of it between black and white, and no colour on the whole. Units at the
   beginning that leave no room are garbled, and left out. Behind a restart marker the levels are the
   photograph's own.
8. **In which column it begins.** An image ends with the end of a row, so a piece that goes up to it says
   that by its count. Of any other the pixels say it: where the right side of the picture meets the left
   one, there is an edge from the first row of the piece to the last. Restart markers leave only every so
   many units to choose from.
9. **What is worth a file** is a twentieth of a picture: `LEAST_ROWS`, or a row for each
   `COLUMNS_TO_A_ROW` columns. A narrower picture than `LEAST_COLUMNS` is that of a web page or a
   thumbnail.
10. **The file** has the header that was lent, with the size of this picture, and the data bit by bit. In
    front of the first unit it is grey up to its column. It has to be a whole image that opens, as above.
    The manifest names the photograph that the header comes from (`header_of`), or none when it is a typical
    or a given one, and says how the data goes on (`rests`).

Its tier is `Grafted`. It has no name and no date: nothing says of which photograph it is.

**Measured** on 24 photographs of each of four sets, twice: each of a camera of its own, all of one
coding, dark ones, and ones with bars above and below. What is gone holds other photographs, text, noise
or nothing.

| What became of the photographs | Of what is left of them, shown | Without this |
| --- | --- | --- |
| all headers written over | 86% to 100%, 96% on the average | 0% |
| the first 1 to 16 clusters written over | 86% to 100%, 96% | 0% to 32% |
| a quarter of the medium written over, 64 KiB at a time | 88% to 100%, 95% | 20% to 71% |
| the same, and all headers | 83% to 99%, 92% | 0% |

- Of 1,412 pieces, with 158 of cameras that write restart markers, 1,399 are as wide as their photograph.
  One has units of another one, at a plain bar.
- 1,069 begin in the right column. The others are the right picture, turned round by some columns.
- Of 538 the contrast is right within a tenth in 477, more than a third too strong in 26, and less than
  half in one. The brightness is off by 14 levels of 255 in the middle for a twentieth of a photograph, by
  5 for two fifths, and by three times as much for dark ones.

**What does not come back.** A piece of less than a twentieth of a picture. The data of a camera with
tables or a restart interval of its own, of which no photograph is left: 7 of 97. The header of any one
that is given reads it.

- References: Uzun & Sencar, *Carving Orphaned JPEG File Fragments*, IEEE TIFS 10(8), 2015, which takes
  the tables from a large collection of photographs, and *JpgScraper: An Advanced Carver for JPEG Files*,
  IEEE TIFS 15, 2020.

## Spec: a PNG in pieces

A PNG is a row of chunks, each with its length and its CRC32. The chunk that goes across a join
proves that join by itself, so the pieces are found one after the other and nothing is judged.

- The image is walked as if its last piece known ran to the end of the medium, up to the first chunk
  that is not whole. The piece ends inside that chunk, at or before the place where the walk
  stopped. Where in it is not known: in the data of another file inflating goes on until the code
  that ends a block comes up, and in text and zeros that took up to 3 MiB.
- **The search goes by distance.** What lies between the piece and the next moves the rest of the
  chunk by as much, wherever in it the piece ends. The distances are multiples of the unit of the
  grid up to `MAX_GAP_BYTES`, the nearest first, ahead of the piece and then behind it.
- At each distance the end of the chunk is looked at first. The header of another chunk has to stand
  behind it, and that chunk has to fit into the region searched. Only `IEND` has nothing behind it.
  Eight bytes rule out all but one distance in a thousand. In text four letters are the rule, but
  the four characters before them state a length of hundreds of megabytes.
- At a distance that passes, one pass over the rest of the chunk gives the CRC32 for every place
  where the piece can end, because the checksum of two parts follows from the one of each. So the
  cost does not grow with the number of places.
- The first distance at which it holds is taken, and no step is reconsidered. What comes out must
  still be a whole image, whose pieces do not overlap and lie the way an allocator fills a run.
- Every distance is tried. Where a piece of a JPEG can begin says nothing about a PNG.
- **A piece that lies inside one chunk joins nothing**, so an image with such a piece is not found.
  Many programs write chunks of 8 to 64 KiB, and as many put all of the data into one. Nor is an
  image found that is cut inside a length or a checksum, or right between two chunks.
- Measured on 1,815 PNGs of a Linux desktop, each cut in two at a place of the grid, with 400 KiB of
  noise, of a JPEG, of another PNG, of a program, of text or of zeros in between: all come back but
  one, which is cut inside a length, and none is wrong. A search that finds nothing takes a few
  hundredths of a second, with an image of 10 MB as well.

## Spec: confidence tiers and finding merge

- Tier ladder: `FsMetadata > JournalResidue > ContiguousCarve > Reassembled >
  PartialOrThumbnail > Rebuilt > Grafted`. Assignment rules per spec above; no post-hoc promotion
  (`A-CONFIDENCE-HONEST`).
- **The last two are no files that the medium ever held.** Every tier above them reports bytes that lay
  on the medium in the order reported.
  - A `Rebuilt` photograph has grey in place of what is gone. How bright it is behind that was read off its
    thumbnail or off the part in front, and in which row a part between two holes belongs off the
    thumbnail. Its header is its own, or the end of that is, and all of its data once lay behind it.
  - A `Grafted` piece has medium bytes behind a header this tool supplied, with a size that it read off the
    data. The pixels are evidence and the container is not. So it is the floor.
- Merge: findings of all stages are compared by the bytes of the medium they hold, then by content
  hash. Of two over the same extents the higher tier stays, with the metadata only the other had (a
  carved artifact gains the name and the folder that a file system has). One of which every byte lies
  in the extents of another is part of that one, and goes when the other's tier is at least as high; an
  embedded thumbnail stays. What lies between two extents of a file is not part of it: that is where
  another file was.
- No two images begin at one byte. Of the findings that do, a whole one stays, then a rebuilt one, which
  has the end besides the beginning that the others have, and then the one of the highest tier. It gets
  the name, the times, the object and the size that only another had: an image put together from its
  pieces gets those of the file whose first piece it is. One longer than that file gets none of them,
  because it took the place of the file. Of two that are partial, that of the file system stays,
  which knows where the bytes of the file end; a decoder may go on for a while in what follows. Files
  of a file system that copies on write can share their first bytes and still be two, so of two that
  it gave back whole neither goes.
- Where a file system gave an image back whole, carving reports no other from the same start: what
  lies behind the first piece of a fragmented file is another file, and may decode to an end by
  chance.
- A picture that lies on the medium several times is reported once. The copy that a file system names
  is kept, or its name, its folder and its dates would be lost with it. Of several with a name, or of
  several without, it is the one of the highest tier, and of those the first on the medium.
- **A finding ends before the first byte of it, in the order of the file, that the medium refused.**
  What lies in front of that is the beginning of the picture. Its tier is `PartialOrThumbnail`, and
  it states how long the whole is when that is known. A rebuilt photograph whose end is cut stays one,
  as long as some of that is left.
