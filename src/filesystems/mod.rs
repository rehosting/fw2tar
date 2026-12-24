//! `--filesystems`: every filesystem in an image, not only the root.
//!
//! The list and one archive per filesystem go to `<output>.filesystems/`. A layout
//! says which one is the root and where the others go; `layout::build` makes a
//! root filesystem from it out of those archives, without extracting again.

pub mod layout;
pub mod suggest;
pub mod tree;

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::{DirEntry, WalkDir};

use crate::analysis::directory_executables::get_dir_executable_info;
use crate::analysis::find_linux_filesystems::{key_paths, PrimaryFilesystem};
use crate::archive::{is_extraction_artifact, tar_sorted};
use crate::extractors::Extraction;
use crate::metadata::{Manifest, Metadata};
use suggest::Suggestion;
use tree::{Node, Tree};

pub const INDEX: &str = "filesystems.json";
/// Raise only when a reader of the older version would get it wrong.
pub const INDEX_VERSION: u32 = 1;

/// Limits on what is written besides the root, which every run writes. An image can
/// hold any number of filesystems, and a small one can unpack to a very large one.
struct Limits {
    filesystems: usize,
    bytes: u64,
}
const LIMITS: Limits = Limits {
    filesystems: 32,
    bytes: 4 << 30,
};
/// What an entry costs besides its content.
const ENTRY_BYTES: u64 = 1024;
const MAX_TOP_LEVEL: usize = 40;

/// Formats that hold a mounted filesystem. An archive counts only if its content
/// looks like a root: firmware is full of `.tar.gz` files that are not mounted.
const FILESYSTEMS: &[&str] = &[
    "squashfs", "jffs2", "ubifs", "ext", "cramfs", "romfs", "yaffs", "fat", "erofs", "iso9660",
    "cpio", "f2fs", "ntfs", "btrfs", "xfs", "minix",
];
const WRITABLE: &[&str] = &["jffs2", "ubifs", "ext", "yaffs", "fat", "f2fs"];

/// A directory that an extractor filled from one piece of the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unpacked {
    pub dir: PathBuf,
    /// The extractor's name for the format, e.g. `squashfs_v4_le`.
    pub format: String,
    /// Where it starts in the firmware file, if it is not packed in something else.
    pub offset: Option<u64>,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Inside {
    pub filesystem: String,
    pub path: String,
}

/// Compared with the root of the list, by name, type, owner, mode and content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OtherSystem {
    /// Most of it is in the root as well, so it is the other half of an A/B pair and
    /// not, for example, a recovery system.
    pub copy_of_root: bool,
    pub same: usize,
    pub changed: usize,
    pub only_here: usize,
    pub only_in_root: usize,
}

/// A filesystem that was not archived because of the limits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeftOut {
    #[serde(rename = "type")]
    pub kind: String,
    pub path: String,
    pub files: usize,
    pub bytes: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Filesystem {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// Where the extractor found it, as a path through the layers of the image.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// The name of the UBI volume it was in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub writable: bool,
    pub files: usize,
    pub executables: usize,
    pub bytes: u64,
    pub top_level: Vec<String>,
    /// What makes it look like a root filesystem. Empty if it does not.
    pub root_signs: Vec<String>,
    /// Another filesystem with exactly the same content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_as: Option<String>,
    /// It starts a device by itself, so it is mounted as `/` or not at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_system: Option<OtherSystem>,
    /// The filesystem that has the image of this one as a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inside: Option<Inside>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<Suggestion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<String>,
    pub archive: String,
    /// Of the names, modes, owners and contents, so it is the same in every run.
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Index {
    pub version: u32,
    #[serde(flatten)]
    pub input: Metadata,
    pub extractor: String,
    /// The one that is in `<output>.rootfs.tar.gz`.
    pub root: String,
    pub filesystems: Vec<Filesystem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
}

impl std::fmt::Display for OtherSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if self.copy_of_root {
            write!(
                f,
                "another copy of the root: {} entries differ, {} are only here, {} only in the root",
                self.changed, self.only_here, self.only_in_root
            )
        } else {
            f.write_str("another system that starts by itself, such as a recovery")
        }
    }
}

impl Index {
    pub fn get(&self, id: &str) -> Option<&Filesystem> {
        self.filesystems.iter().find(|fs| fs.id == id)
    }

    /// Where each filesystem most likely goes if `root` is the root.
    pub fn confident<'a>(&'a self, root: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.filesystems.iter().filter_map(move |fs| {
            let best = fs.suggestions.iter().find(|s| s.root == root)?;
            best.confident.then_some((fs.id.as_str(), best.at.as_str()))
        })
    }
}

/// The type to show and to match with `mount -t`, e.g. `squashfs` for `squashfs_v4_le`.
fn kind_of(format: &str) -> &str {
    FILESYSTEMS
        .iter()
        .find(|kind| format.starts_with(**kind))
        .copied()
        .unwrap_or(format)
}

fn in_order(path: &Path) -> Vec<(u64, Vec<u8>)> {
    path.components()
        .map(|part| {
            let name = part.as_os_str().as_bytes();
            let digits: String = name
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .map(|&b| b as char)
                .collect();
            (digits.parse().unwrap_or(u64::MAX), name.to_vec())
        })
        .collect()
}

/// The name in `img-1_vol-NAME.ubifs`, which is what the UBI tools write.
fn volume_name(dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?;
    let name = name.split_once("_vol-")?.1;
    Some(
        name.split_once(".ubifs")
            .map_or(name, |(name, _)| name)
            .to_string(),
    )
}

/// The file that was unpacked into `path`, a path that may go on inside that file:
/// `/boot/a.img` for `boot/a.img_extract/0-64.cpio_extract`.
fn source_file(path: &Path) -> String {
    let mut file = PathBuf::from("/");
    for part in path {
        let part = part.to_string_lossy();
        if let Some(name) = part
            .strip_suffix("_extract")
            .or(part.strip_suffix(".extracted"))
        {
            file.push(name);
            break;
        }
        file.push(&*part);
    }
    file.to_string_lossy().into_owned()
}

/// Everything below `dir`, without what extractors put there.
fn walk(dir: &Path) -> impl Iterator<Item = DirEntry> + '_ {
    let made_here = |e: &DirEntry| {
        e.depth() == 0 || !is_extraction_artifact(dir, e.path(), e.file_type().is_dir())
    };
    let entries = WalkDir::new(dir).sort_by_file_name().into_iter();
    let entries = entries.filter_entry(made_here).flatten();
    entries.filter(|e| e.depth() > 0)
}

fn read_tree(dir: &Path) -> Tree {
    let mut tree = Tree::default();
    for entry in walk(dir) {
        let Ok(path) = entry.path().strip_prefix(dir) else {
            continue;
        };
        let node = if entry.file_type().is_dir() {
            Node::Dir
        } else if entry.file_type().is_symlink() {
            let target = fs::read_link(entry.path()).unwrap_or_default();
            Node::Link(target.as_os_str().as_bytes().to_vec())
        } else {
            Node::Other
        };
        tree.insert(path.as_os_str().as_bytes().to_vec(), node);
    }
    tree
}

/// A digest of every entry by name.
type Digests = BTreeMap<Vec<u8>, Vec<u8>>;

fn read_digests(archive: &Path) -> io::Result<Digests> {
    let mut entries = Digests::new();
    let mut tar = tar::Archive::new(MultiGzDecoder::new(File::open(archive)?));
    for entry in tar.entries()? {
        let mut entry = entry?;
        let mut content = Sha256::new();
        let mut buffer = [0; 1 << 16];
        loop {
            match entry.read(&mut buffer)? {
                0 => break,
                n => content.update(&buffer[..n]),
            }
        }
        let header = entry.header();
        let line = format!(
            "{:?} {:o} {} {} {:x} ",
            header.entry_type(),
            header.mode()?,
            header.uid()?,
            header.gid()?,
            content.finalize()
        );
        let link = entry.link_name_bytes().unwrap_or_default().into_owned();
        let name = entry.path_bytes().into_owned();
        entries.insert(name, [line.into_bytes(), link].concat());
    }
    Ok(entries)
}

/// One digest that does not depend on the order in the archive or on fw2tar's options.
fn digest(entries: &Digests) -> String {
    let mut all = Sha256::new();
    for (name, entry) in entries {
        for part in [name, entry] {
            all.update((part.len() as u64).to_le_bytes());
            all.update(part);
        }
    }
    format!("{:x}", all.finalize())
}

/// Whether a device can start from this: a shell and something to start first.
fn is_system(tree: &Tree) -> bool {
    let has = |paths: &[&str]| paths.iter().any(|path| tree.get(path.as_bytes()).is_some());
    has(&["bin/sh"])
        && has(&[
            "init",
            "linuxrc",
            "sbin/init",
            "bin/init",
            "sbin/preinit",
            "etc/preinit",
        ])
}

fn compare(here: &Digests, root: &Digests) -> OtherSystem {
    let both = here
        .iter()
        .filter_map(|(name, entry)| Some((entry, root.get(name)?)));
    let (same, changed) = both.fold((0, 0), |(same, changed), (entry, other)| {
        if entry == other {
            (same + 1, changed)
        } else {
            (same, changed + 1)
        }
    });
    let shared = same + changed;
    OtherSystem {
        copy_of_root: 2 * shared >= here.len().max(root.len()),
        same,
        changed,
        only_here: here.len() - shared,
        only_in_root: root.len() - shared,
    }
}

/// List and archive the filesystems of one extraction into `dest`, which must not
/// exist. `roots` are the candidates for the root, best first; there is at least one.
pub fn collect(
    extract_dir: &Path,
    extraction: &Extraction,
    roots: &[PrimaryFilesystem],
    metadata: &Metadata,
    extractor: &str,
    dir_modes: &HashMap<PathBuf, u32>,
    dest: &Path,
) -> io::Result<Index> {
    collect_within(
        LIMITS,
        extract_dir,
        extraction,
        roots,
        metadata,
        extractor,
        dir_modes,
        dest,
    )
}

#[allow(clippy::too_many_arguments)]
fn collect_within(
    limits: Limits,
    extract_dir: &Path,
    extraction: &Extraction,
    roots: &[PrimaryFilesystem],
    metadata: &Metadata,
    extractor: &str,
    dir_modes: &HashMap<PathBuf, u32>,
    dest: &Path,
) -> io::Result<Index> {
    let mut found: Vec<Unpacked> = extraction.unpacked.clone();
    found.sort_by_key(|piece| piece.dir.components().count());
    // The innermost piece that a path belongs to.
    let source = |path: &Path| {
        found
            .iter()
            .rev()
            .find(|p| path.starts_with(&p.dir))
            .cloned()
    };

    // The /usr of a root often looks like a root as well, but it is no filesystem.
    let is_part = |root: &Path| {
        source(root).is_some_and(|p| p.dir != root && roots.iter().any(|r| r.path == p.dir))
    };
    let roots: Vec<&PrimaryFilesystem> = roots
        .iter()
        .enumerate()
        .filter(|(i, root)| *i == 0 || !is_part(&root.path))
        .map(|(_, root)| root)
        .collect();
    let is_root = |dir: &Path| roots.iter().any(|root| root.path == dir);
    let mut pieces: Vec<Unpacked> = found
        .iter()
        .filter(|p| FILESYSTEMS.iter().any(|kind| p.format.starts_with(kind)))
        .filter(|p| p.dir.is_dir() && !is_root(&p.dir))
        .cloned()
        .collect();
    for root in &roots {
        let mut piece = source(&root.path).unwrap_or(Unpacked {
            dir: root.path.clone(),
            format: "directory".into(),
            offset: None,
            size: None,
        });
        piece.dir = root.path.clone();
        pieces.push(piece);
    }
    pieces.sort_by_key(|piece| in_order(&piece.dir));
    pieces.dedup_by(|a, b| a.dir == b.dir);

    fs::create_dir(dest)?;
    let mut listed: Vec<(Filesystem, PathBuf, Tree)> = Vec::new();
    let mut digests: Vec<Digests> = Vec::new();
    let mut left_out = Vec::new();
    let mut others = 0;
    let mut bytes_left = limits.bytes;
    for piece in pieces {
        // A kernel has an empty start filesystem built in, and a new device an empty
        // writable partition.
        let info = get_dir_executable_info(&piece.dir);
        let tree = read_tree(&piece.dir);
        let has_links = tree.iter().any(|(_, node)| matches!(node, Node::Link(_)));
        if info.total_files == 0 && !has_links {
            continue;
        }
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let kind = kind_of(&piece.format);
        let path = text(piece.dir.strip_prefix(extract_dir).unwrap_or(&piece.dir));
        if piece.dir != roots[0].path {
            let entries = tree.iter().count() as u64;
            let cost = info.total_size.saturating_add(entries * ENTRY_BYTES);
            let reason = if others == limits.filesystems {
                Some(format!("there are more than {}", limits.filesystems))
            } else if cost > bytes_left {
                Some(format!(
                    "together they are larger than {} MiB",
                    limits.bytes >> 20
                ))
            } else {
                None
            };
            if let Some(reason) = reason {
                left_out.push(LeftOut {
                    kind: kind.into(),
                    path,
                    files: info.total_files,
                    bytes: info.total_size,
                    reason,
                });
                continue;
            }
            others += 1;
            bytes_left -= cost;
        }

        let id = format!("fs{}", listed.len() + 1);
        let archive = format!("{id}.tar.gz");
        let mut manifest = Manifest::new(metadata.clone(), extractor, Vec::new());
        manifest.incomplete = extraction.problems_with(&piece.dir);
        let (_, manifest) = tar_sorted(&piece.dir, &dest.join(&archive), manifest, dir_modes)?;
        let entries = read_digests(&dest.join(&archive))?;
        let sha256 = digest(&entries);
        let same_as = listed
            .iter()
            .find(|(fs, ..)| fs.sha256 == sha256)
            .map(|(fs, ..)| fs.id.clone());

        let inside = listed
            .iter()
            .rev()
            .find_map(|(fs, dir, _)| Some((fs, piece.dir.strip_prefix(dir).ok()?)))
            .map(|(fs, path)| Inside {
                filesystem: fs.id.clone(),
                path: source_file(path),
            });
        digests.push(entries);
        listed.push((
            Filesystem {
                id,
                kind: kind.into(),
                path,
                offset: piece.offset,
                size: piece.size,
                label: volume_name(&piece.dir),
                writable: WRITABLE.contains(&kind),
                files: info.total_files,
                executables: info.total_executables,
                bytes: info.total_size,
                top_level: tree
                    .iter()
                    .filter(|(path, _)| !path.contains(&b'/'))
                    .map(|(path, _)| String::from_utf8_lossy(path).into_owned())
                    .take(MAX_TOP_LEVEL)
                    .collect(),
                root_signs: match is_root(&piece.dir) {
                    true => key_paths(&piece.dir)
                        .map(|path| format!("/{path}"))
                        .collect(),
                    false => Vec::new(),
                },
                same_as,
                other_system: None,
                inside,
                suggestions: Vec::new(),
                incomplete: manifest.incomplete,
                archive,
                sha256,
            },
            piece.dir,
            tree,
        ));
    }

    let default = listed
        .iter()
        .position(|(_, dir, _)| *dir == roots[0].path)
        .ok_or_else(|| io::Error::other("the root filesystem has no files"))?;
    let root = listed[default].0.id.clone();
    for (i, (fs, _, tree)) in listed.iter_mut().enumerate() {
        if i != default && is_system(tree) {
            fs.other_system = Some(compare(&digests[i], &digests[default]));
        }
    }
    let suggestions = suggest::suggest(&listed, &root);
    let mut filesystems: Vec<Filesystem> = listed.into_iter().map(|(fs, ..)| fs).collect();
    for (fs, suggestions) in filesystems.iter_mut().zip(suggestions) {
        fs.suggestions = suggestions;
    }

    let index = Index {
        version: INDEX_VERSION,
        input: metadata.clone(),
        extractor: extractor.into(),
        root,
        filesystems,
        left_out,
    };
    let json = serde_json::to_vec_pretty(&index)?;
    fs::write(dest.join(INDEX), json)?;
    Ok(index)
}

/// The list, for a person.
pub fn print(index: &Index, dir: &Path) {
    for fs in &index.left_out {
        let (kind, files, path, reason) = (&fs.kind, fs.files, &fs.path, &fs.reason);
        eprintln!(
            "fw2tar: left out a {kind} filesystem with {files} files, because {reason}: {path}"
        );
    }
    let others = index.filesystems.len() - 1;
    if others == 0 {
        eprintln!("fw2tar: no other filesystem than the root");
        return;
    }
    eprintln!(
        "fw2tar: {others} more filesystem(s), listed in {:?}",
        dir.join(INDEX)
    );
    for fs in index.filesystems.iter().filter(|fs| fs.id != index.root) {
        let place = match fs.suggestions.iter().find(|s| s.root == index.root) {
            _ if fs.same_as.is_some() => format!("same as {}", fs.same_as.as_deref().unwrap()),
            Some(s) if s.confident => format!("goes at {}", s.at),
            Some(s) => format!("maybe at {}", s.at),
            None if fs.other_system.is_some() => fs.other_system.as_ref().unwrap().to_string(),
            None => "place not known".into(),
        };
        eprintln!(
            "fw2tar:   {} {}, {} files, {place}",
            fs.id, fs.kind, fs.files
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_that_held_a_filesystem_is_named() {
        let path = "boot/a.img_extract/0-64.cpio_extract";
        assert_eq!(source_file(Path::new(path)), "/boot/a.img");
        assert_eq!(
            source_file(Path::new("opt/x.sqsh.extracted/0/squashfs-root")),
            "/opt/x.sqsh"
        );
    }

    #[test]
    fn pieces_are_in_the_order_of_the_image() {
        let mut paths = ["9-10.a", "100-200.b/1", "100-200.b/0", "20-30.c"].map(Path::new);
        paths.sort_by_key(|path| in_order(path));
        assert_eq!(
            paths,
            ["9-10.a", "20-30.c", "100-200.b/0", "100-200.b/1"].map(Path::new)
        );
    }

    #[test]
    fn the_volume_name_is_the_label() {
        let of = |name: &str| volume_name(Path::new(name));
        assert_eq!(of("/x/img-1_vol-app.ubifs_extract"), Some("app".into()));
        assert_eq!(of("/x/0-64.jffs2_extract"), None);
    }
}
