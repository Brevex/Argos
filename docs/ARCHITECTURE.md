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
   [`Source`](../crates/argos_device/src/source.rs). It opens one per worker
   and hands them to a
   [`ScanSession`](../crates/argos_engine/src/session.rs), which can be paused
   and cancelled.
2. **Sweep.** One thread reads the medium from end to end, once. Workers look
   in what it read for the signatures of images
   ([carve.rs](../crates/argos_engine/src/carve.rs)) and for the structures of
   file systems, earlier ones included
   ([volumes.rs](../crates/argos_engine/src/fs/volumes.rs)). They also note
   where it is blank and where it holds the data of a JPEG
   ([blocks.rs](../crates/argos_engine/src/carve/blocks.rs)).
3. **File systems.** Each volume is asked for the files that are gone
   ([fs/](../crates/argos_engine/src/fs)). Of one of today these are the files
   it has deleted. Of one that a format took the place of, they are all it had.
   This is the best evidence there is: it gives the name, the folder, the dates
   and every piece of the file. What the volumes of today have in use is asked
   first, since no earlier file can have those bytes any more.
4. **Validation.** Every signature is followed to the end of its image, or to
   the point where the image breaks
   ([jpeg.rs](../crates/argos_engine/src/carve/jpeg.rs),
   [png.rs](../crates/argos_engine/src/carve/png.rs)). Of some volumes only
   folders or the records of files are left, and nothing that says where they
   began. Once the length of every image is known, the files that have these
   lengths say it
   ([orphans.rs](../crates/argos_engine/src/pipeline/orphans.rs)).
5. **Reassembly.** The medium is searched for the missing pieces of each broken
   image ([reassemble.rs](../crates/argos_engine/src/carve/reassemble.rs)). An
   assembly counts only if it decodes to the end and shows no seam. When none
   does, the part of a JPEG before the break is kept, and reported as partial.
6. **Report.** Findings of the same bytes become one: the one with a name, or
   else the one with the best evidence. Each is read again, hashed, labelled
   ([triage.rs](../crates/argos_engine/src/triage.rs)) and written by the
   [`Store`](../crates/argos_engine/src/store.rs), and all of them are recorded
   in `manifest.json`
   ([manifest.rs](../crates/argos_engine/src/manifest.rs)). A balance there says
   what every byte of the disk is. The JPEG data in it that belongs to nothing
   is what can be left of pictures that did not come back. An inventory lists
   which ones these are, by the folder they were in: file systems name far more
   files than they left the bytes of
   ([inventory.rs](../crates/argos_engine/src/pipeline/inventory.rs)). It also
   says which file a picture without a name probably was: the one of its size
   that was written when the camera took it. The volumes that were found are
   there with the days they were formatted, as far as they say it, which is the
   history of the disk.

[pipeline.rs](../crates/argos_engine/src/pipeline.rs) runs steps 2 to 6 in this
order. Their code is beside it in
[pipeline/](../crates/argos_engine/src/pipeline): the sweep and the validation
in `sweep.rs`, the file systems in `filesystem.rs`, `orphans.rs` and
`election.rs`, and the others in `reassembly.rs`, `output.rs` and
`inventory.rs`.

The window takes the same path. It starts `argos serve` as a child process,
sends it the commands a terminal has, and draws what it answers.

**To learn the code,** read
[finding.rs](../crates/argos_engine/src/finding.rs) first, because it holds the
words everything else uses. Then `session.rs`, `pipeline.rs`, and the stage you
care about.

## Where to change what

Paths are inside `crates/`, and in the first five rows inside
`argos_engine/`.

| To | Change |
| --- | --- |
| read another file system | a file in `src/fs/`, its kind in `src/fs.rs`, how it is found in `src/fs/volumes.rs`, its branch in `src/pipeline/filesystem.rs` |
| read another image format | `Format` in `src/finding.rs`, its signature in `src/carve.rs`, a file in `src/carve/`, its pixels in `src/carve/decode.rs` |
| join pieces better | `src/carve/reassemble.rs` and the specification it follows, in `.claude/skills/argos-recovery-algorithms/reference.md` |
| label or order pictures differently | `src/triage.rs`, and `RULES_VERSION` in it |
| record something new | `src/manifest.rs` |
| add an option | `ScanConfig` in `argos_engine/src/session.rs`, then the flag in `argos/src/main.rs` |
| offer it in the window too | `argos_ipc/src/dto.rs`, `argos/src/serve.rs`, then `argos_ui/ui/src/` |
| support another operating system | a file in `argos_device/src/platform/`, and how `argos_ui/src/elevate.rs` asks for privileges there |
| add a theme | a file in `argos_ui/ui/src/themes/` and its line in `index.svelte.ts` |

A reader of bytes from a disk also needs a builder in `src/fixture/` and a test
in `tests/hostile.rs`, in the same change. A file system that Linux can write
gets a row in `argos/tests/real_volumes.rs` as well. Two files are written by a
test and never by hand:

```bash
# after changing what the window and the engine say to each other
cargo test -p argos_ipc --features bindings              # argos_ui/ui/src/lib/dto.ts
# after changing on purpose what a scan reports
ARGOS_UPDATE_SNAPSHOT=1 cargo test -p argos --test cli recorded   # manifest.snapshot.json
```

## What keeps the rules true

| Rule | Held by |
| --- | --- |
| Nothing writes to the medium | `Source` has no way to write. `argos_device/tests/read_only.rs` refuses any other way to open one, and `jobs.rs` refuses a destination on the disk being read |
| `unsafe` is in `argos_device` alone | `forbid(unsafe_code)` in the other four, and Miri over that one |
| Damaged or hostile data never breaks a scan | `argos_engine/tests/hostile.rs` damages the input of every reader |
| No picture is invented, and as many come back as before | `argos_engine/tests/recovery_rate.rs`, for photographs in pieces |
| A disk that was formatted gives back what is left on it, and nothing of today is called lost | `argos_engine/tests/disk_history.rs` gives disks two lives, and counts the pixels that are left and those that come back |
| Deleted files come back from what Linux really writes | `argos/tests/real_volumes.rs` makes, fills and empties volumes, and CI runs it as root |
| The same medium gives the same manifest | `argos/tests/cli.rs` compares it whole, on three operating systems |
| The window recovers nothing by itself | it depends on `argos_ipc` and on nothing else of the project |
| It gets what a terminal gets | `argos/tests/serve.rs` compares the two manifests |
| Nothing prints into the protocol | a lint denies printing in `argos` and the libraries, except in `argos/src/console.rs` |
| `fs`, `carve` and `triage` know `finding` and not each other | a test in `argos_engine/src/lib.rs` reads their imports |
| The results of one run are never written over by another | `scan`, `reassemble` and `export` refuse a folder that holds any |
| Both ends speak the same protocol | the window's types are generated from `argos_ipc/src/dto.rs`, and CI compares them |

## What it cannot do

A file whose bytes were written over is gone. A full format by Windows writes
over all of a volume. So is a file on an SSD that has erased the blocks it was
told are free (TRIM). An encrypted volume is noise, unless the unlocked device
is what gets scanned. A photograph in pieces that no file system remembers comes
back only when each piece lies within 64 MiB of the one before it.

A quick format takes few pictures and many names. ext4 empties the tables of an
ext4 volume that was there before, so its pictures come back without one. So do
those of an earlier volume when nothing is left that says where it began. Of NTFS,
FAT and exFAT a few pictures that are whole say it, when their records or their
folders are left. Of btrfs only a block of the two trees that map it does.

A picture comes back with the path of its folder, as far up as the file system
says it. A file that was deleted from ext4 has none, because the journal keeps
names and not the folders above them. In FAT and exFAT a deleted folder has lost
its name, and the path of what it held begins below it. The volumes of one APFS
container number their folders alike, and a number that two gave names neither.

A logical volume of LVM looks like one that an earlier format left, because
nothing reads what describes it. The pictures that it still has are reported as
well, with their names.

`argos report --lost` lists the pictures that file systems name and that did not
come back, but for those that a volume of today has. It does not know whether one
of that name and size is on another disk. And not every name is found. ext4 keeps
names apart from the files, and one whose file is gone too is not listed. Nor are
those of a btrfs volume without its map, and of a small NTFS folder, whose list
lies in its own record.
