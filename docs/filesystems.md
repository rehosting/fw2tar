# Firmware with more than one filesystem

Many devices mount more than the root filesystem: an app partition, `/opt`, a writable
partition with settings, `/boot`. By default fw2tar writes only the root. This is how to
get the rest.

```sh
fw2tar --filesystems firmware.bin
```

writes the usual files, unchanged, and a directory `firmware.filesystems/` with

- `filesystems.json`, the list
- one archive for each filesystem, `fs1.tar.gz`, `fs2.tar.gz`, ...

and prints what it found:

```
fw2tar: 2 more filesystem(s), listed in "firmware.filesystems/filesystems.json"
fw2tar:   fs2 squashfs, 41 files, goes at /opt
fw2tar:   fs3 jffs2, 3 files, place not known
```

Then write a layout and build from it. Nothing is extracted again:

```sh
fw2tar --layout layout.json --check firmware.filesystems    # only says what it would do
fw2tar --layout layout.json --force firmware.filesystems    # writes firmware.rootfs.tar.gz
```

`fw2tar --layout layout.json firmware.bin` does both steps at once.

## Layout

```json
{
  "version": 1,
  "extractor": "unblob",
  "root": {"sha256": "5f1c...", "type": "squashfs", "offset": 1966080},
  "mounts": [
    {"at": "/opt", "filesystem": {"sha256": "09be...", "type": "squashfs", "offset": 8060928}}
  ]
}
```

A filesystem is found by its `sha256`, copied from the list. `type`, `offset` and `path`
are for the reader. If two have the same content, `path` says which one is meant. If the
list has no such content, for example because this is another version of the firmware,
fw2tar names every entry that does not match, and what the image has instead, and stops.

`extractor` is optional. If it is there and `--extractors` is not, only that one runs.

What a mount does:

- It hides what the root has at that place, as on the device. fw2tar says how much.
- A mount point can be below another one. Missing directories are made.
- A link on the way is followed inside the root, also if it is absolute or has `..`.
- Nothing is unpacked to do this, and owners and modes stay as they are.

The result is one archive. Its manifest lists under `mounts` what was put where, with the
type and whether the device can write to it, for tools that would rather keep a writable
partition apart.

## The list

| Field | Meaning |
|---|---|
| `root` | The `id` of the one in `firmware.rootfs.tar.gz` |
| `extractor` | The list is what this one found. Use `--extractors` to see that of another |
| `filesystems` | See below |
| `left_out` | Filesystems that were not archived, and why. At most 32 filesystems and 4 GiB are written besides the root |

Each filesystem has:

| Field | Meaning |
|---|---|
| `id` | Its position in this list, in the order of the image. It can change with another version of fw2tar |
| `sha256` | Of all names, types, modes, owners, links and contents. The same in every run |
| `type`, `path`, `offset`, `size` | What it is and where it was. `path` goes through the layers of the image. `offset` is there if it is directly in the file |
| `label` | The name of its UBI volume |
| `writable` | Whether this type can be written on the device |
| `files`, `executables`, `bytes`, `top_level`, `archive`, `incomplete` | What it holds |
| `root_signs` | The paths that make it look like a root filesystem |
| `same_as` | An earlier one with the same content |
| `inside` | The filesystem that had it as a file, and the name of that file |
| `other_system` | It has a shell and an init, so it is another copy of the root (`copy_of_root`), or for example a recovery system. The numbers compare it with the root. It never gets a suggestion |
| `suggestions` | At most one for each filesystem that can be the root: `root`, `at`, `confident` and the `evidence` in words |

## How a mount point is found

From the files of the firmware itself:

1. `mount` commands in scripts and lines in `fstab`, if they give the type or the name of
   the volume.
2. Files that a script, a program or a link names, that the root does not have, and that
   exist if the filesystem is mounted at that place.
3. An empty directory with the name of the volume.

`confident` means that a mount command fits only this filesystem, or that one agrees with
a file, or that at least three files do, and that no other place comes close. A mount
command that a compiled program makes, or one with variables, is not read.
