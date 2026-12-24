# The kernel archive

With `--kernel`, fw2tar also looks for the kernel that the firmware boots, and
for its device trees, and writes them to `<output>.kernel.tar.gz` next to
`<output>.rootfs.tar.gz`. Without the option nothing changes.

```
fw2tar --kernel firmware.bin
penguin init firmware.rootfs.tar.gz     # picks up firmware.kernel.tar.gz
```

The kernel is there to be read, not to be booted. The search never fails a run: the
exit status is about the root filesystem alone, and if there is no kernel, there is
no kernel archive. If there is a kernel but no root filesystem, the status is 2 and
the archive is written.

## Where it looks

In the firmware file itself, at any offset, and in every file that the extractors
unpacked. The first gives the headers around the kernel, which extractors drop. The
second reaches kernels inside other containers, such as a zip, UBI or a boot
partition. In a root filesystem only the files that a boot loader may read are looked
at, since a kernel elsewhere, such as in `/lib/firmware`, runs on another processor.

It understands uImage, FIT (also with data outside the tree), zImage, bzImage, Android
boot images up to version 4, arm64 images and ELF files, packed with gzip, xz, LZMA
(also without a size, as in Broadcom images), bzip2, LZ4, zstd or LZO.

A file counts as a kernel if it holds the line that Linux prints first when it boots,
as a C string.

## What is in the archive

A plain tar file. `kernel.json` is always the first member.

| Member | Content |
|---|---|
| `kernel.json` | The index, see below |
| `kernel-N/kernel.bin` | An unpacked kernel: a raw image or an ELF file. What was appended to it, such as a device tree, is still there |
| `kernel-N/original.bin` | The same as found, with its headers. Only if it had any |
| `kernel-N/config` | The build configuration, if the kernel carries it |
| `dtb/N.dtb` | A device tree. Each one is there once, wherever it was found |
| `env/N.bin` | U-Boot settings: `name=value`, separated by NUL bytes |

## kernel.json

`format` is `fw2tar-kernel` and `version` is 1. The version changes only if old
readers would get something wrong. New fields do not change it, so ignore those you do
not know. **A field that is `null` is not known.** Paths are relative to the archive.

| Field | Meaning |
|---|---|
| `input_hash`, `file` | The firmware, as in the manifest of the root filesystem. Two archives with the same `input_hash` are from the same file |
| `chosen` | The `id` of the kernel that goes with the root filesystem, or `null` if the evidence is not clear |
| `chosen_reason` | Why, in words |
| `kernels` | All kernels found, the most likely first |
| `device_trees` | All device trees found: `file`, `sha256`, `size`, `model`, `compatible`, `bootargs`, `found_in`. Overlays are left out |
| `boot_env` | `file`, `found_in` and `crc_ok`: `true` for settings with a valid checksum, `null` for the defaults inside a boot loader, which have none |
| `rootfs` | The `versions` in `/lib/modules` of the root filesystem and the `vermagic` of its modules |
| `search_cut_short` | A limit on time or size was hit, so there may be more |

Each kernel has:

| Field | Meaning |
|---|---|
| `id`, `file`, `sha256`, `size` | The unpacked kernel |
| `original` | Path of the kernel as found |
| `version`, `banner` | `5.10.176`, and the whole line it is from |
| `arch`, `bits`, `endian` | Such as `mips`, `32`, `big`. From the code itself; `arch` alone may be from a header |
| `wrapping` | The layers around it, outermost first, such as `["uImage", "lzma"]` |
| `name` | The name in the header |
| `load_address`, `entry_point` | Of the **unpacked** kernel, as numbers. A header around a kernel that unpacks itself gives the address of the unpacker. That is not reported |
| `flash_offset` | Where the outermost layer starts in the firmware file |
| `complete` | `false` if it was cut off or damaged, `true` if a checksum or a size says it is whole |
| `kallsyms` | Whether it has a compressed symbol table |
| `config` | Path of the build configuration |
| `bootargs` | A list of `args` and `source`: the Android header, `CONFIG_CMDLINE`, or the selected device tree |
| `dtbs` | The device trees that came with it: inside it, behind it, in the same FIT image, or next to it in a boot partition. If there are none, all trees in the firmware, provided that they are for one board |
| `dtb_selected` | The one in use: the FIT default, one appended to it, or the only one inside it if no others came with it |
| `matches_rootfs` | `yes` if it takes the modules in the root filesystem, `no` if those are for another version, `unknown` if there are none |
| `found_in` | Every place it was found: `firmware` or the extractor, the path, and the offsets of the layers |
| `evidence` | How the values above were determined, in words |

## Which kernel is chosen

Firmware can hold several kernels, such as two slots or a recovery system. One is
chosen only if it is the only one that goes with the modules in the root filesystem,
or the only one at all and there are no modules to compare with. In every other case
`chosen` is `null` and the list has the candidates.
