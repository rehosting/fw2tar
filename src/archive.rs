use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, Cursor, Read, Write};
use std::iter;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use nix::unistd::geteuid;
use serde::{Deserialize, Serialize};
use walkdir::{DirEntry, WalkDir};

use crate::metadata::Manifest;

pub const FIXED_TIMESTAMP: u64 = 1546318800; // Tue Jan 01 2019 05:00:00 GMT+0000

/// Trailing magic that marks an fw2tar manifest. Always the last 16 bytes of
/// the decompressed gzip stream, so a reader can locate the manifest from the
/// end regardless of tar size. Must stay exactly 16 bytes.
pub const MANIFEST_MAGIC: &[u8; 16] = b"made with fw2tar";

/// Larger than the manifest of any real archive.
const MAX_MANIFEST: usize = 16 << 20;

/// Version of the trailer *framing* (distinct from the manifest schema version).
const TRAILER_FRAME_VERSION: u16 = 1;

/// True when `path`, an entry below `rootfs_dir`, was put there by an extractor
/// and is not part of the firmware. Both the output archive (`tar_fs`) and rootfs
/// detection (`directory_executables`) must use this, so the two cannot drift.
///
/// The name alone is not enough, since firmware has files called `cab_extract`
/// or `modules.unknown` too. Extractors leave exactly two kinds of entries:
///
/// * The directory a file was unpacked into, next to that file: `x_extract`
///   (unblob), `x.extracted` (binwalk v3) or `_x.extracted` (binwalk v2).
/// * When binwalk v2 unpacks an archive straight into its own `_x.extracted`
///   directory and that becomes the rootfs: the carved `0.tar*` and the
///   `squashfs-root*` and `cpio-root*` directories at its top.
pub fn is_extraction_artifact(rootfs_dir: &Path, path: &Path, is_dir: bool) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let name = name.as_bytes();
    let has_sibling = |sibling: &[u8]| {
        !sibling.is_empty()
            && parent
                .join(OsStr::from_bytes(sibling))
                .symlink_metadata()
                .is_ok()
    };

    if is_dir {
        if let Some(source) = name.strip_suffix(b"_extract") {
            if has_sibling(source) {
                return true;
            }
        }
        if let Some(source) = name.strip_suffix(b".extracted") {
            if has_sibling(source) || source.strip_prefix(b"_").is_some_and(has_sibling) {
                return true;
            }
        }
    }

    let in_binwalk_dir = parent == rootfs_dir
        && rootfs_dir.file_name().is_some_and(|dir| {
            dir.as_bytes().starts_with(b"_") && dir.as_bytes().ends_with(b".extracted")
        });
    in_binwalk_dir
        && (name.starts_with(b"0.tar")
            || is_dir && (name.starts_with(b"squashfs-root") || name.starts_with(b"cpio-root")))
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

/// Lets the current user list and enter every directory below `dir`, and returns
/// the mode each changed one had. fakeroot pretends to be root, but the kernel
/// still refuses to open what the real user may not.
pub fn unlock_dirs(dir: &Path) -> HashMap<PathBuf, u32> {
    let mut modes = HashMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(metadata) = dir.symlink_metadata() else {
            continue;
        };
        let mode = metadata.permissions().mode();
        let denied = |e: &io::Error| e.kind() == io::ErrorKind::PermissionDenied;
        if mode & 0o500 != 0o500 || fs::read_dir(&dir).is_err_and(|e| denied(&e)) {
            if fs::set_permissions(&dir, Permissions::from_mode(mode | 0o700)).is_ok() {
                modes.insert(dir.clone(), mode);
            }
        }
        let entries = fs::read_dir(&dir).into_iter().flatten().flatten();
        pending.extend(
            entries
                .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
                .map(|entry| entry.path()),
        );
    }
    modes
}

/// Read a file even if its mode denies that to its owner. The mode is put back.
fn read_file(path: &Path, metadata: &fs::Metadata) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let mode = metadata.permissions().mode();
            fs::set_permissions(path, Permissions::from_mode(mode | 0o400))?;
            let data = fs::read(path);
            fs::set_permissions(path, metadata.permissions())?;
            data
        }
        result => result,
    }
}

/// Archive `rootfs_dir` and embed `manifest`, completed with what was left out.
/// `dir_modes` has the real mode of directories that `unlock_dirs` changed.
pub fn tar_fs(
    rootfs_dir: &Path,
    tar_path: &Path,
    manifest: Manifest,
    dir_modes: &HashMap<PathBuf, u32>,
) -> io::Result<(usize, Manifest)> {
    // Only root, real or fakeroot, can give extracted files their owner. For
    // anyone else every file belongs to the caller, which says nothing about
    // the firmware, so record root instead of leaking the caller's ids.
    let keep_owners = geteuid().is_root();
    let walk = WalkDir::new(rootfs_dir);
    tar_fs_impl(rootfs_dir, tar_path, manifest, dir_modes, keep_owners, walk)
}

/// Like `tar_fs`, but the entries are in the same order in every run.
pub fn tar_sorted(
    dir: &Path,
    tar_path: &Path,
    manifest: Manifest,
    dir_modes: &HashMap<PathBuf, u32>,
) -> io::Result<(usize, Manifest)> {
    let walk = WalkDir::new(dir).sort_by_file_name();
    tar_fs_impl(
        dir,
        tar_path,
        manifest,
        dir_modes,
        geteuid().is_root(),
        walk,
    )
}

fn tar_fs_impl(
    rootfs_dir: &Path,
    tar_path: &Path,
    mut manifest: Manifest,
    dir_modes: &HashMap<PathBuf, u32>,
    keep_owners: bool,
    walk: WalkDir,
) -> io::Result<(usize, Manifest)> {
    let mut tar_entry_count = 0;
    let prefix_to_skip = rootfs_dir.components().count();
    let removed_devices: Mutex<Vec<RemovedDevice>> = Mutex::new(Vec::new());
    let extractor_dirs: Mutex<Vec<String>> = Mutex::new(Vec::new());

    let path_in_rootfs = |path: &Path| -> String {
        iter::once(Component::RootDir)
            .chain(path.components().skip(prefix_to_skip))
            .collect::<PathBuf>()
            .to_string_lossy()
            .into_owned()
    };

    let should_add_to_tar = |entry: &DirEntry| {
        if entry.path() == rootfs_dir {
            return true;
        }

        if let Ok(meta) = entry.metadata() {
            if let Some(kind) = device_kind(meta.file_type()) {
                let rdev = meta.rdev();
                removed_devices.lock().unwrap().push(RemovedDevice {
                    path: path_in_rootfs(entry.path()),
                    kind,
                    major: libc::major(rdev) as u64,
                    minor: libc::minor(rdev) as u64,
                    mode: meta.permissions().mode() & 0o7777,
                });
                return false;
            }
        }

        if is_extraction_artifact(rootfs_dir, entry.path(), entry.file_type().is_dir()) {
            let path = path_in_rootfs(entry.path());
            log::info!("leaving out {path}, made by the extractor");
            extractor_dirs.lock().unwrap().push(path);
            return false;
        }

        true
    };

    let file = File::create(tar_path)?;
    let encoder = GzEncoder::new(file, Compression::default());

    let mut tar = tar::Builder::new(encoder);

    for entry in walk.into_iter().filter_entry(should_add_to_tar) {
        let (entry, metadata) = match entry.and_then(|e| e.metadata().map(|m| (e, m))) {
            Ok(found) => found,
            Err(e) => {
                eprintln!("fw2tar:   files are missing: {e}");
                manifest.incomplete.push(e.to_string());
                continue;
            }
        };

        let rel_path: PathBuf = entry.path().components().skip(prefix_to_skip).collect();
        // Built from bytes: file names need not be UTF-8.
        let mut entry_path = OsString::from("./");
        entry_path.push(&rel_path);
        if metadata.is_dir() && !rel_path.as_os_str().is_empty() {
            entry_path.push("/");
        }

        let data = if metadata.is_file() {
            read_file(entry.path(), &metadata)?
        } else {
            Vec::new()
        };

        let mut header = tar::Header::new_gnu();
        header.set_metadata_in_mode(&metadata, tar::HeaderMode::Deterministic);
        header.set_mode(match dir_modes.get(entry.path()) {
            Some(mode) => *mode,
            None => metadata.permissions().mode(),
        });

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

        if rel_path.as_os_str().is_empty() {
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

    manifest.devices = removed_devices.into_inner().unwrap();
    manifest.extractor_dirs = extractor_dirs.into_inner().unwrap();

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

/// Copy an entry of another archive to `path`, which has no leading slash.
pub fn append_entry<W: Write, R: Read>(
    tar: &mut tar::Builder<W>,
    entry: tar::Entry<R>,
    path: &[u8],
    is_dir: bool,
) -> io::Result<()> {
    let mut name = b"./".to_vec();
    name.extend_from_slice(path);
    if is_dir && !path.is_empty() {
        name.push(b'/');
    }
    let name = OsStr::from_bytes(&name);
    let mut header = entry.header().clone();
    match entry.link_name_bytes() {
        Some(target) if header.entry_type().is_symlink() => {
            tar.append_link(&mut header, name, OsStr::from_bytes(&target))
        }
        _ => tar.append_data(&mut header, name, entry),
    }
}

/// The manifest at the end of an archive that fw2tar wrote.
pub fn read_manifest(archive: &Path) -> io::Result<Manifest> {
    // The last bytes are enough, and an archive can be larger than memory.
    let mut stream = MultiGzDecoder::new(File::open(archive)?);
    let (mut tail, mut buffer) = (Vec::new(), vec![0; MAX_MANIFEST]);
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        tail.extend_from_slice(&buffer[..read]);
        if tail.len() > 2 * MAX_MANIFEST {
            tail.drain(..tail.len() - MAX_MANIFEST);
        }
    }
    parse_manifest_trailer(&tail)
        .ok_or_else(|| io::Error::other(format!("{archive:?} has no fw2tar manifest")))
}

#[cfg(test)]
mod tests {
    use super::{
        append_manifest_trailer, parse_manifest_trailer, tar_fs_impl, unlock_dirs,
        write_manifest_trailer, Compression, DeviceKind, File, GzEncoder, RemovedDevice, WalkDir,
    };
    use crate::metadata::{Manifest, Metadata, SecondaryFilesystem, MANIFEST_VERSION};
    use std::ffi::OsStr;
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use std::path::Path;

    type Entries = Vec<(Vec<u8>, tar::Header)>;

    /// Archive `root` and return the manifest with every entry's path and header.
    fn archive(root: &Path, keep_owners: bool) -> (Manifest, Entries) {
        let out = tempfile::tempdir().unwrap();
        let path = out.path().join("rootfs.tar.gz");
        let modes = unlock_dirs(root);
        let manifest = Manifest::new(sample_manifest().input, "unblob", vec![]);
        let (_, manifest) = tar_fs_impl(
            root,
            &path,
            manifest,
            &modes,
            keep_owners,
            WalkDir::new(root),
        )
        .unwrap();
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

    /// Create `dirs` and `files` below `root`.
    fn populate(root: &Path, dirs: &[&str], files: &[&str]) {
        for dir in dirs {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in files {
            fs::write(root.join(file), b"x").unwrap();
        }
    }

    fn names(entries: &Entries) -> Vec<String> {
        let mut names: Vec<_> = entries
            .iter()
            .map(|(path, _)| String::from_utf8(path.clone()).unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn names_that_are_not_utf8_stay_distinct() {
        let root = tempfile::tempdir().unwrap();
        let names: [&[u8]; 2] = [b"caf\xe8", b"caf\xe9"];
        for name in names {
            fs::create_dir(root.path().join(OsStr::from_bytes(name))).unwrap();
        }
        symlink(OsStr::from_bytes(b"caf\xe9"), root.path().join("link")).unwrap();

        let (_, mut entries) = archive(root.path(), false);
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let paths: Vec<&[u8]> = entries.iter().map(|(path, _)| path.as_slice()).collect();
        let expected: [&[u8]; 4] = [b"./", b"./caf\xe8/", b"./caf\xe9/", b"./link"];
        assert_eq!(paths, expected);
        assert_eq!(*entries[3].1.link_name_bytes().unwrap(), *b"caf\xe9");
    }

    #[test]
    fn entries_nobody_may_read_are_archived_with_their_mode() {
        let root = tempfile::tempdir().unwrap();
        populate(
            root.path(),
            &["locked/inner"],
            &["shadow", "locked/inner/f"],
        );
        for name in ["shadow", "locked/inner/f", "locked/inner", "locked"] {
            let locked = fs::Permissions::from_mode(0o000);
            fs::set_permissions(root.path().join(name), locked).unwrap();
        }

        let (manifest, entries) = archive(root.path(), false);
        assert_eq!(
            names(&entries),
            [
                "./",
                "./locked/",
                "./locked/inner/",
                "./locked/inner/f",
                "./shadow"
            ]
        );
        for (path, header) in &entries[1..] {
            assert_eq!(header.mode().unwrap() & 0o7777, 0, "{path:?}");
        }
        assert!(manifest.incomplete.is_empty());
        let shadow = fs::metadata(root.path().join("shadow")).unwrap();
        assert_eq!(shadow.mode() & 0o7777, 0);
    }

    #[test]
    fn directories_unpacked_next_to_their_source_are_left_out() {
        let root = tempfile::tempdir().unwrap();
        let made = ["a.gz_extract", "b.gz.extracted", "_c.gz.extracted"];
        populate(root.path(), &made, &["a.gz", "b.gz", "c.gz"]);
        populate(root.path(), &[], &["a.gz_extract/inner"]);

        let (manifest, entries) = archive(root.path(), false);
        assert_eq!(names(&entries), ["./", "./a.gz", "./b.gz", "./c.gz"]);

        let mut listed = manifest.extractor_dirs;
        listed.sort();
        assert_eq!(
            listed,
            ["/_c.gz.extracted", "/a.gz_extract", "/b.gz.extracted"]
        );
    }

    #[test]
    fn firmware_with_extractor_like_names_is_kept() {
        let root = tempfile::tempdir().unwrap();
        populate(
            root.path(),
            &["cpio-root-tools", "squashfs-root", "backup_extract"],
            &[
                "cab",
                "cab_extract",
                "modules.unknown",
                "x.uncompressed",
                "y.extracted",
                "0.tar.gz",
                "squashfs-root/file",
                "backup_extract/file",
            ],
        );

        let (manifest, entries) = archive(root.path(), false);
        assert_eq!(
            names(&entries),
            [
                "./",
                "./0.tar.gz",
                "./backup_extract/",
                "./backup_extract/file",
                "./cab",
                "./cab_extract",
                "./cpio-root-tools/",
                "./modules.unknown",
                "./squashfs-root/",
                "./squashfs-root/file",
                "./x.uncompressed",
                "./y.extracted",
            ]
        );
        assert!(manifest.extractor_dirs.is_empty());
    }

    #[test]
    fn carved_files_in_binwalks_own_directory_are_left_out() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("_fw.bin.extracted");
        populate(
            &root,
            &["squashfs-root", "cpio-root", "etc/squashfs-root"],
            &["0.tar", "etc/0.tar", "squashfs-root.conf"],
        );

        let (_, entries) = archive(&root, false);
        assert_eq!(
            names(&entries),
            [
                "./",
                "./etc/",
                "./etc/0.tar",
                "./etc/squashfs-root/",
                "./squashfs-root.conf"
            ]
        );
    }
}
