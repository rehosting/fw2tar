use std::fs::{self, File};
use std::io::{self, Cursor, Write};
use std::iter;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use flate2::write::GzEncoder;
use flate2::Compression;
use nix::unistd::geteuid;
use serde::{Deserialize, Serialize};
use walkdir::{DirEntry, WalkDir};

use crate::metadata::{Manifest, Metadata};

const FIXED_TIMESTAMP: u64 = 1546318800; // Tue Jan 01 2019 05:00:00 GMT+0000

/// Trailing magic that marks an fw2tar manifest. Always the last 16 bytes of
/// the decompressed gzip stream, so a reader can locate the manifest from the
/// end regardless of tar size. Must stay exactly 16 bytes.
pub const MANIFEST_MAGIC: &[u8; 16] = b"made with fw2tar";

/// Version of the trailer *framing* (distinct from the manifest schema version).
const TRAILER_FRAME_VERSION: u16 = 1;

// Names that an extractor gives to the recursive-unpack / carve directories it
// creates *in place* next to the data it came from. These are scaffolding, not
// firmware: they must be excluded both from the output archive (`tar_fs`) and
// from rootfs detection (`directory_executables`). This is the single source of
// truth for both — keeping them in one list is what stops the two from drifting
// (a drift is exactly what let binwalk v3's `.extracted` dirs leak originally).
//
//   suffix `_extract`                  unblob      (`<name>_extract`)
//   suffix `.extracted`                binwalk v3  (`<name>.extracted`; nested
//                                                    `decompressed.bin`/`0` live
//                                                    under it, pruned with it)
//   suffix `.uncompressed`/`.unknown`  unblob carve chunks
//   prefix `squashfs-root`             binwalk     (`squashfs-root`, `squashfs-root-0`)
//   prefix `cpio-root`                 binwalk     (`cpio-root`)
//   prefix `0.tar`                     binwalk     (`0.tar`, `0.tar.gz`)
static ARTIFACT_PREFIXES: &[&str] = &["0.tar", "squashfs-root", "cpio-root"];
static ARTIFACT_SUFFIXES: &[&str] = &["_extract", ".extracted", ".uncompressed", ".unknown"];

/// True when a path component looks like an extractor artifact (an intermediate
/// carve/unpack directory) that should be excluded from the output archive and
/// ignored during rootfs detection.
pub fn is_extraction_artifact(name: &str) -> bool {
    ARTIFACT_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || ARTIFACT_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

/// Character or block special file. Serialized as "char"/"block".
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Char,
    Block,
}

/// The device kind for a node, else None for non-device file types.
fn device_kind(ft: fs::FileType) -> Option<DeviceKind> {
    if ft.is_char_device() {
        Some(DeviceKind::Char)
    } else if ft.is_block_device() {
        Some(DeviceKind::Block)
    } else {
        None
    }
}

/// A device node dropped from the archive payload. Penguin deliberately does
/// not want raw char/block nodes in the rehosted filesystem (it recreates them
/// with `mknod` post-extraction), so fw2tar strips them — but recording type +
/// major/minor + mode in the manifest makes that strip non-lossy: a downstream
/// consumer can replay them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemovedDevice {
    /// Path inside the rootfs, e.g. "/dev/console".
    pub path: String,
    pub kind: DeviceKind,
    pub major: u64,
    pub minor: u64,
    /// Permission bits (incl. setuid/setgid/sticky), e.g. 0o600.
    pub mode: u32,
}

pub fn tar_fs(
    rootfs_dir: &Path,
    tar_path: &Path,
    fw2tar_metadata: &Metadata,
    extractor_name: &str,
) -> io::Result<(usize, Manifest)> {
    // Only root, real or fakeroot, can give extracted files their owner. For
    // anyone else every file belongs to the caller, which says nothing about
    // the firmware, so record root instead of leaking the caller's ids.
    let keep_owners = geteuid().is_root();
    tar_fs_impl(
        rootfs_dir,
        tar_path,
        fw2tar_metadata,
        extractor_name,
        keep_owners,
    )
}

fn tar_fs_impl(
    rootfs_dir: &Path,
    tar_path: &Path,
    fw2tar_metadata: &Metadata,
    extractor_name: &str,
    keep_owners: bool,
) -> io::Result<(usize, Manifest)> {
    let mut tar_entry_count = 0;
    let prefix_to_skip = rootfs_dir.components().count();
    let removed_devices: Mutex<Vec<RemovedDevice>> = Mutex::new(Vec::new());

    let should_add_to_tar = |entry: &DirEntry| {
        if entry.path() == rootfs_dir {
            return true;
        }

        if let Ok(meta) = entry.metadata() {
            if let Some(kind) = device_kind(meta.file_type()) {
                let path: PathBuf = iter::once(Component::RootDir)
                    .chain(entry.path().components().skip(prefix_to_skip))
                    .collect();
                let rdev = meta.rdev();
                removed_devices.lock().unwrap().push(RemovedDevice {
                    path: path.to_string_lossy().into_owned(),
                    kind,
                    major: libc::major(rdev) as u64,
                    minor: libc::minor(rdev) as u64,
                    mode: meta.permissions().mode() & 0o7777,
                });
                return false;
            }
        }

        entry
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| !is_extraction_artifact(name))
            .unwrap_or(true)
    };

    let file = File::create(tar_path)?;
    let encoder = GzEncoder::new(file, Compression::default());

    let mut tar = tar::Builder::new(encoder);

    for entry in WalkDir::new(rootfs_dir)
        .into_iter()
        .filter_entry(should_add_to_tar)
    {
        let Ok(entry) = entry else { continue };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };

        let rel_path: PathBuf = entry.path().components().skip(prefix_to_skip).collect();
        let entry_path = format!("./{}", rel_path.display());

        let entry_path = if !entry_path.ends_with('/') && metadata.is_dir() {
            format!("{entry_path}/")
        } else {
            entry_path
        };

        let data = if metadata.is_file() {
            fs::read(entry.path())?
        } else {
            Vec::new()
        };

        let mut header = tar::Header::new_gnu();
        header.set_metadata_in_mode(&metadata, tar::HeaderMode::Deterministic);
        header.set_mode(metadata.permissions().mode());

        // Deterministic mode zeroes the owner.
        let (uid, gid) = if keep_owners {
            (metadata.uid(), metadata.gid())
        } else {
            (0, 0)
        };
        header.set_uid(uid.into());
        header.set_gid(gid.into());

        // tar prefers names over ids when it unpacks as root. Any other name
        // would come from this machine's user database, not the firmware's.
        if uid == 0 {
            header.set_username("root")?;
        }
        if gid == 0 {
            header.set_groupname("root")?;
        }

        if entry_path == "./" {
            header.set_mode(0o755);
        }

        header.set_mtime(FIXED_TIMESTAMP);

        if metadata.is_file() {
            header.set_size(data.len() as u64); // buffering to prevent ToKToU
        }

        header.set_cksum();

        if metadata.is_symlink() {
            tar.append_link(
                &mut header,
                entry_path,
                fs::read_link(entry.path()).unwrap(),
            )?;
        } else {
            tar.append_data(&mut header, entry_path, Cursor::new(data))?;
        }

        tar_entry_count += 1;
    }

    tar.finish()?;

    let mut encoder = tar.into_inner()?;

    let manifest = Manifest::new(
        fw2tar_metadata.clone(),
        extractor_name,
        removed_devices.into_inner().unwrap(),
    );

    write_manifest_trailer(&mut encoder, &manifest)?;

    Ok((tar_entry_count, manifest))
}

/// Append the versioned manifest trailer to the gzip stream, after the tar's
/// EOF blocks. Layout (in the *decompressed* view, written last in the stream):
///
/// ```text
/// [ manifest JSON bytes ]
/// [ u32 little-endian: len(JSON) ]
/// [ u16 little-endian: TRAILER_FRAME_VERSION ]
/// [ 16-byte MANIFEST_MAGIC ]
/// ```
///
/// A reader gunzips the whole stream, checks the final 16 bytes against the
/// magic, then reads the frame version and JSON length backwards from there.
/// This is robust to tar size and to the trailer living in a separate gzip
/// member (gzip concatenation decompresses transparently).
pub fn write_manifest_trailer<W: Write>(writer: &mut W, manifest: &Manifest) -> io::Result<()> {
    let json = serde_json::to_vec(manifest)?;
    writer.write_all(&json)?;
    writer.write_all(&(json.len() as u32).to_le_bytes())?;
    writer.write_all(&TRAILER_FRAME_VERSION.to_le_bytes())?;
    writer.write_all(MANIFEST_MAGIC)?;
    Ok(())
}

/// Append a fresh manifest trailer to an existing fw2tar archive as a new gzip
/// member. Gzip members concatenate transparently on decompression and
/// `parse_manifest_trailer` reads from the very end, so the appended trailer
/// supersedes any earlier one (the stale bytes mid-stream are never read). Used
/// to reconcile a *derived* archive's embedded manifest with its sidecar — e.g.
/// the primary is copied byte-for-byte from a winning candidate whose trailer
/// predates the secondary-filesystem list, and this rewrites it to match.
pub fn append_manifest_trailer(archive_path: &Path, manifest: &Manifest) -> io::Result<()> {
    let file = fs::OpenOptions::new().append(true).open(archive_path)?;
    let mut encoder = GzEncoder::new(file, Compression::default());
    write_manifest_trailer(&mut encoder, manifest)?;
    encoder.finish()?;
    Ok(())
}

/// Parse a manifest from the tail of a decompressed fw2tar stream (the inverse
/// of `write_manifest_trailer`). Returns `None` if the magic is absent or the
/// framing is malformed.
pub fn parse_manifest_trailer(decompressed: &[u8]) -> Option<Manifest> {
    let magic_len = MANIFEST_MAGIC.len();
    // magic(16) + frame version(2) + json length(4)
    let header = magic_len + 2 + 4;
    if decompressed.len() < header {
        return None;
    }
    let (rest, magic) = decompressed.split_at(decompressed.len() - magic_len);
    if magic != MANIFEST_MAGIC {
        return None;
    }
    let len_start = rest.len() - 6;
    let _frame_version = u16::from_le_bytes([rest[len_start + 4], rest[len_start + 5]]);
    let json_len = u32::from_le_bytes([
        rest[len_start],
        rest[len_start + 1],
        rest[len_start + 2],
        rest[len_start + 3],
    ]) as usize;
    let json_end = len_start;
    let json_start = json_end.checked_sub(json_len)?;
    serde_json::from_slice(&rest[json_start..json_end]).ok()
}

#[cfg(test)]
mod tests {
    use super::{
        append_manifest_trailer, is_extraction_artifact, parse_manifest_trailer, tar_fs_impl,
        write_manifest_trailer, Compression, DeviceKind, File, GzEncoder, RemovedDevice,
    };
    use crate::metadata::{Manifest, Metadata, SecondaryFilesystem, MANIFEST_VERSION};
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    type Entries = Vec<(Vec<u8>, tar::Header)>;

    /// Archive `root` and return the manifest with every entry's path and header.
    fn archive(root: &Path, keep_owners: bool) -> (Manifest, Entries) {
        let out = tempfile::tempdir().unwrap();
        let path = out.path().join("rootfs.tar.gz");
        let input = sample_manifest().input;
        let (_, manifest) = tar_fs_impl(root, &path, &input, "unblob", keep_owners).unwrap();
        let gz = flate2::read::MultiGzDecoder::new(File::open(&path).unwrap());
        let entries = tar::Archive::new(gz)
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.path_bytes().into_owned(), entry.header().clone())
            })
            .collect();
        (manifest, entries)
    }

    #[test]
    fn owners_are_kept_only_when_they_are_the_firmwares() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("file"), b"x").unwrap();
        let metadata = fs::metadata(root.path().join("file")).unwrap();
        let owners = |keep| -> Vec<(u64, u64)> {
            let (_, entries) = archive(root.path(), keep);
            entries
                .iter()
                .map(|(_, h)| (h.uid().unwrap(), h.gid().unwrap()))
                .collect()
        };

        let real = (metadata.uid().into(), metadata.gid().into());
        assert_eq!(owners(true), [real, real]);
        assert_eq!(owners(false), [(0, 0), (0, 0)]);
    }

    fn sample_manifest() -> Manifest {
        Manifest::new(
            Metadata {
                input_hash: "abc123".into(),
                file: "firmware.bin".into(),
                fw2tar_command: vec!["fw2tar".into(), "firmware.bin".into()],
            },
            "unblob",
            vec![RemovedDevice {
                path: "/dev/console".into(),
                kind: DeviceKind::Char,
                major: 5,
                minor: 1,
                mode: 0o600,
            }],
        )
    }

    #[test]
    fn manifest_trailer_round_trips_from_the_end() {
        // Simulate the decompressed stream: arbitrary leading bytes (the tar)
        // followed by the trailer. Parsing must recover the manifest from the
        // tail without knowing where the tar ends.
        let mut buf: Vec<u8> = vec![0u8; 4096]; // stand-in for tar payload + EOF blocks
        write_manifest_trailer(&mut buf, &sample_manifest()).unwrap();

        let parsed = parse_manifest_trailer(&buf).expect("manifest should parse from the tail");
        assert_eq!(parsed.version, MANIFEST_VERSION);
        assert_eq!(parsed.extractor, "unblob");
        assert_eq!(parsed.input.input_hash, "abc123");
        assert_eq!(parsed.devices.len(), 1);
        assert_eq!(parsed.devices[0].path, "/dev/console");
        assert_eq!(parsed.devices[0].major, 5);
    }

    #[test]
    fn appended_trailer_supersedes_earlier_one() {
        // A derived archive: an initial gzip member ending in a secondary-free
        // trailer, then an appended member carrying the updated manifest. After
        // decompression the parser must recover the *appended* manifest from the
        // tail — this is how the copied primary's trailer is reconciled with its
        // sidecar.
        use flate2::read::MultiGzDecoder;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("primary.rootfs.tar.gz");

        {
            let f = File::create(&path).unwrap();
            let mut enc = GzEncoder::new(f, Compression::default());
            enc.write_all(b"stand-in for the tar payload").unwrap();
            write_manifest_trailer(&mut enc, &sample_manifest()).unwrap();
            enc.finish().unwrap();
        }

        let mut updated = sample_manifest();
        updated.secondary_filesystems = vec![SecondaryFilesystem {
            index: 1,
            archive: "primary.1.rootfs.tar.gz".into(),
        }];
        append_manifest_trailer(&path, &updated).unwrap();

        let mut decompressed = Vec::new();
        MultiGzDecoder::new(File::open(&path).unwrap())
            .read_to_end(&mut decompressed)
            .unwrap();

        let parsed = parse_manifest_trailer(&decompressed).expect("parse appended trailer");
        assert_eq!(parsed.secondary_filesystems.len(), 1);
        assert_eq!(
            parsed.secondary_filesystems[0].archive,
            "primary.1.rootfs.tar.gz"
        );
    }

    #[test]
    fn parse_manifest_trailer_rejects_missing_magic() {
        assert!(parse_manifest_trailer(b"not an fw2tar archive").is_none());
        assert!(parse_manifest_trailer(&[]).is_none());
    }

    #[test]
    fn removed_device_serializes_for_replay() {
        // The manifest must carry everything needed to recreate the node.
        let d = RemovedDevice {
            path: "/dev/console".into(),
            kind: DeviceKind::Char,
            major: 5,
            minor: 1,
            mode: 0o600,
        };
        let j: serde_json::Value =
            serde_json::from_slice(&serde_json::to_vec(&d).unwrap()).unwrap();
        assert_eq!(j["path"], "/dev/console");
        assert_eq!(j["kind"], "char");
        assert_eq!(j["major"], 5);
        assert_eq!(j["minor"], 1);
        assert_eq!(j["mode"], 0o600);
    }

    #[test]
    fn flags_bad_prefixes() {
        assert!(is_extraction_artifact("0.tar"));
        assert!(is_extraction_artifact("0.tar.gz"));
        assert!(is_extraction_artifact("squashfs-root"));
        assert!(is_extraction_artifact("squashfs-root-0"));
        // cpio-root must be stripped from output too, not just ignored during
        // detection (the two used to live in separate, drift-prone lists).
        assert!(is_extraction_artifact("cpio-root"));
    }

    #[test]
    fn flags_bad_suffixes() {
        assert!(is_extraction_artifact("firmware.bin_extract"));
        assert!(is_extraction_artifact("data.uncompressed"));
        assert!(is_extraction_artifact("blob.unknown"));
        // binwalk v3 names its in-place recursion dirs `<name>.extracted`.
        assert!(is_extraction_artifact("payload.tar.gz.extracted"));
    }

    #[test]
    fn keeps_real_rootfs_entries() {
        for name in ["bin", "etc", "usr", "sh", "passwd", "busybox", "libc.so.0"] {
            assert!(
                !is_extraction_artifact(name),
                "{name} should not be treated as an artifact"
            );
        }
    }
}
