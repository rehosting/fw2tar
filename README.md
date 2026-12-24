# fw2tar: Firmware to Root Filesystem Tarball Converter

`fw2tar` is an _unprivileged_ utility designed to seamlessly convert firmware images
into compressed tar archives, accurately reflecting the root filesystem's original permissions.


## Overview
Converting firmware images into accessible filesystems often presents a significant challenge:
striking the right balance between maintaining security and ensuring accurate extraction.
Traditional methods require elevated privileges to replicate the filesystem accurately,
risking security when processing untrusted inputs. `fw2tar` takes a different approach by
producing an archive of the target filesystem which faithfully preserves filesystem
permissions without the need to run any utilities as root.

`fw2tar` first extracts firmware images using both [unblob](https://github.com/onekey-sec/unblob/) and [binwalk](https://github.com/ReFirmLabs/binwalk),
finds root filesystems within the extracted directories, and packs each into its own archive while preserving file permissions.

Preserving permissions is vital for [firmware rehosting](https://dspace.mit.edu/handle/1721.1/130505)
where altering file ownership or permissions could undermine the integrity of an analysis.

## Key Features

- **Unprivileged Extraction**: Runs with standard user privileges in an unprivileged docker container.
- **Permission Preservation**: Maintains correct filesystem permissions, facilitating accurate dynamic analysis.
- **Root Filesystem Extraction**: Instead of producing every extracted file, `fw2tar` identifies and outputs archives for each identified (Linux) root filesystem.
- **Multiple Extractors**: Filesystems can be extracted using `unblob`, `binwalk`, or both.

## Usage

Once installed, repackaging a firmware is as simple as:

```
fw2tar /path/to/your/firmware.bin
```

This produces two kinds of output:

- One archive per extractor per candidate root filesystem, named
  `firmware.<extractor>.<N>.tar.gz` (e.g. `firmware.unblob.0.tar.gz`,
  `firmware.binwalk.0.tar.gz`). This is fw2tar's stable, long-standing output
  contract — every extraction is kept so a consumer can pick.
- `firmware.rootfs.tar.gz`, a convenience copy of the best extraction, so the
  common "just give me the rootfs" case needs no extractor choice.

Some firmware splits its filesystem across more than one image (for example a
main rootfs plus a separate `/opt` image). Raise `--primary-limit` to keep the
extra root-like filesystems too; each additional filesystem from the winning
extractor is written alongside the primary as `firmware.<N>.rootfs.tar.gz`
(`firmware.1.rootfs.tar.gz`, `firmware.2.rootfs.tar.gz`, …), and the primary's
manifest lists them under `secondary_filesystems` so a consumer can discover the
full set without hardcoding filenames.

The other parts of a device are often not root-like: an app partition, `/opt`, settings.
With `--filesystems`, fw2tar lists every filesystem in the image, suggests where each one
is mounted, and can build one root filesystem out of them. See
[docs/filesystems.md](docs/filesystems.md).

With `--kernel`, fw2tar also looks for the kernel and its device trees and writes them
to `firmware.kernel.tar.gz`. [docs/kernel.md](docs/kernel.md) describes that archive.

The exit status is 0 when an archive was made, 1 for a usage or setup error, 2 when no
extractor found a root filesystem, and 3 when the only extraction that did was cut
short by `--timeout`. The archive is still written in the last case, but files are
missing from it. If the extractor reported that unpacking the filesystem failed part
way, fw2tar prints a warning and exits with 0, since running it again would not help.
In both cases the reasons are listed under `incomplete` in the manifest.

There are two types of arguments, wrapper arguments (which handle anything outside of the fw2tar docker container, such as rebuilding the container or specifying a docker image tag) and fw2tar flags (which get passed to the actual application). These can be found with `--wrapper-help` and `--help` respectively.

### Installing Pre-built

#### Download the container
Ensure Docker is installed on your system, then download the container from GitHub:

```sh
docker pull rehosting/fw2tar:latest
```

### Install the Wrapper

Run the following command:

```
docker run rehosting/fw2tar
```

it will give you a command for installing system-wide or for your individual user. Run the command for your preferred install type, then follow any additional instructions from that command.

### Docker from source

Ensure you have Git and Docker installed, then:

#### Clone and build the container

```sh
git clone https://github.com/rehosting/fw2tar.git
cd fw2tar
./fw2tar --build
```

If you wish to install globally, see "Install the Wrapper" above.

#### Extract Firmware

Replace `/path/to/your/firmware.bin` with the actual path to your firmware file:

```sh
./fw2tar /path/to/your/firmware.bin
```

The resulting filesystem(s) will be output to `/path/to/your/firmware.{binwalk,unblob}.*.tar.gz`, with each root filesystem extracted to its own archive, plus a `firmware.rootfs.tar.gz` convenience copy of the best extraction (see [Usage](#usage) above).

## Comparing Filesystem Archives

To compare filesystems generated with binwalk and unblob, use the `diff_archives.py`
 script included in the repository.
 This can help identify discrepancies and verify the accuracy of the extracted filesystems.

## Extractor Forks
To accomplish its goals, we maintain slightly-modified forks of both [unblob](https://github.com/onekey-sec/unblob/) and [binwalk](https://github.com/ReFirmLabs/binwalk).
- [unblob fork](https://github.com/rehosting/unblob): forked to preserve permissions and handle symlinks.
- [binwalk fork](https://github.com/rehosting/binwalk): forked to better support ubifs extraction.

We express our gratitude to the developers of these tools for their hard work that makes `fw2tar` possible.

# Distribution

DISTRIBUTION STATEMENT A. Approved for public release. Distribution is unlimited.
 
This material is based upon work supported under Air Force Contract No. FA8702-15-D-0001 or FA8702-25-D-B002. Any opinions, findings, conclusions or recommendations expressed in this material are those of the author(s) and do not necessarily reflect the views of the U.S. Air Force.
 
© 2025 Massachusetts Institute of Technology
 
The software/firmware is provided to you on an As-Is basis.
 
Delivered to the U.S. Government with Unlimited Rights, as defined in DFARS Part 252.227-7013 or 7014 (Feb 2014). Notwithstanding any copyright notice, U.S. Government rights in this work are defined by DFARS 252.227-7013 or DFARS 252.227-7014 as detailed above. Use of this work other than as specifically authorized by the U.S. Government may violate any copyrights that exist in this work.
