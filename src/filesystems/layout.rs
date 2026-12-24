//! Build one root filesystem out of the archives that `--filesystems` wrote.
//!
//! Entries are copied from archive to archive. Nothing is unpacked, so owners and
//! modes stay as they are and a link in the firmware cannot lead a write astray.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::tree::{clean, join, parent, Lookup, Node, Tree};
use super::{Filesystem, Index, INDEX, INDEX_VERSION};
use crate::archive::{append_entry, read_manifest, write_manifest_trailer, FIXED_TIMESTAMP};
use crate::metadata::{Manifest, MountedFilesystem};

pub const LAYOUT_VERSION: u32 = 1;

/// A filesystem by its content, so that a layout still fits when the list is in
/// another order. The rest tells a person which one it was, and tells apart two
/// with the same content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wanted {
    /// As in the list.
    pub sha256: String,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub at: String,
    pub filesystem: Wanted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    pub version: u32,
    /// The extractor whose list it was made from. Another one may see other content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extractor: Option<String>,
    pub root: Wanted,
    #[serde(default)]
    pub mounts: Vec<Mount>,
}

impl Wanted {
    fn describe(&self) -> String {
        let kind = self.kind.as_deref().unwrap_or("a filesystem");
        let offset = self
            .offset
            .map(|o| format!(" at {o:#x}"))
            .unwrap_or_default();
        let digest: String = self.sha256.chars().take(12).collect();
        let path = self
            .path
            .as_deref()
            .map(|p| format!(", {p}"))
            .unwrap_or_default();
        format!("{kind}{offset} (sha256 {digest}...{path})")
    }

    fn find<'a>(&self, index: &'a Index) -> Result<&'a Filesystem, String> {
        let all = index.filesystems.iter();
        let same: Vec<_> = all.filter(|fs| fs.sha256 == self.sha256).collect();
        let there = |fs: &&&Filesystem| self.path.as_ref() == Some(&fs.path);
        match (same.as_slice(), same.iter().find(there)) {
            ([only], _) | (_, Some(only)) => Ok(only),
            ([], None) => Err("is not in this image".into()),
            (several, None) => {
                let paths: Vec<&str> = several.iter().map(|fs| fs.path.as_str()).collect();
                let paths = paths.join(" and ");
                Err(format!(
                    "matches more than one, so give its \"path\": {paths}"
                ))
            }
        }
    }
}

#[derive(Error, Debug)]
pub enum LayoutError {
    #[error("cannot read {0:?}: {1}")]
    Read(PathBuf, io::Error),

    #[error("{0:?} is not valid: {1}")]
    Invalid(PathBuf, serde_json::Error),

    #[error("{0:?} has version {1}, and this fw2tar knows only {2}")]
    Version(PathBuf, u32, u32),

    #[error("{0}")]
    NoMatch(String),

    #[error("{0} is used twice")]
    Twice(String),

    #[error("{0:?} is not a place to mount: {1}")]
    Place(String, &'static str),

    #[error("{0:?} has an entry that does not belong in a root filesystem: {1:?}")]
    Entry(PathBuf, String),

    #[error("{0}")]
    Io(#[from] io::Error),
}

/// What a mount does to what was there before.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Placed {
    pub filesystem: String,
    pub at: String,
    /// Differs from `at` if a link of the root leads somewhere else.
    pub resolved: String,
    pub files: usize,
    /// Files that were at that place and cannot be seen any more, as on a device.
    pub hides: usize,
    pub hidden_examples: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub root: String,
    pub files: usize,
    pub mounts: Vec<Placed>,
}

struct Source<'a> {
    fs: &'a Filesystem,
    archive: PathBuf,
    entries: Vec<(Vec<u8>, Node)>,
}

/// Every place in the result, and which entry of which archive goes there.
type Contents = BTreeMap<Vec<u8>, (usize, usize)>;

pub fn read_index(dir: &Path) -> Result<Index, LayoutError> {
    let path = dir.join(INDEX);
    let index: Index = read_json(&path)?;
    if index.version != INDEX_VERSION {
        return Err(LayoutError::Version(path, index.version, INDEX_VERSION));
    }
    Ok(index)
}

pub fn read_layout(path: &Path) -> Result<Layout, LayoutError> {
    let layout: Layout = read_json(path)?;
    if layout.version != LAYOUT_VERSION {
        return Err(LayoutError::Version(
            path.into(),
            layout.version,
            LAYOUT_VERSION,
        ));
    }
    Ok(layout)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, LayoutError> {
    let json = fs::read(path).map_err(|e| LayoutError::Read(path.into(), e))?;
    serde_json::from_slice(&json).map_err(|e| LayoutError::Invalid(path.into(), e))
}

fn open(archive: &Path) -> io::Result<tar::Archive<MultiGzDecoder<File>>> {
    Ok(tar::Archive::new(MultiGzDecoder::new(File::open(archive)?)))
}

/// The filesystem of the root and of each mount, or everything that does not match.
fn resolve<'a>(index: &'a Index, layout: &Layout) -> Result<Vec<&'a Filesystem>, LayoutError> {
    let entries = [("/", &layout.root)]
        .into_iter()
        .chain(layout.mounts.iter().map(|m| (m.at.as_str(), &m.filesystem)));
    let (mut found, mut problems) = (Vec::new(), Vec::new());
    for (at, wanted) in entries {
        match wanted.find(index) {
            Ok(fs) => found.push(fs),
            Err(why) => problems.push(format!("  {at}: {} {why}", wanted.describe())),
        }
    }
    if problems.is_empty() {
        return Ok(found);
    }
    let mut text = vec!["these entries do not match:".to_string()];
    text.append(&mut problems);
    if let Some(extractor) = layout.extractor.as_ref().filter(|e| **e != index.extractor) {
        text.push(format!(
            "the layout is from {extractor}, and this list from {}",
            index.extractor
        ));
    }
    let unused = index
        .filesystems
        .iter()
        .filter(|fs| !found.iter().any(|used| used.id == fs.id));
    let mut unused = unused.map(|fs| {
        let offset = fs.offset.map(|o| format!(" at {o:#x}")).unwrap_or_default();
        format!(
            "  {} {}{offset}, {} files, sha256 {}",
            fs.id, fs.kind, fs.files, fs.sha256
        )
    });
    text.extend(
        unused
            .next()
            .map(|first| format!("not used by the layout:\n{first}")),
    );
    text.extend(unused);
    Err(LayoutError::NoMatch(text.join("\n")))
}

fn source<'a>(dir: &Path, fs: &'a Filesystem) -> Result<Source<'a>, LayoutError> {
    let name = Path::new(&fs.archive);
    if !matches!(
        name.components().collect::<Vec<_>>()[..],
        [Component::Normal(_)]
    ) {
        return Err(LayoutError::Entry(dir.join(INDEX), fs.archive.clone()));
    }
    let archive = dir.join(name);
    let mut entries = Vec::new();
    for entry in open(&archive)?.entries()? {
        let entry = entry?;
        let name = entry.path_bytes();
        let kind = entry.header().entry_type();
        let node = if kind.is_dir() {
            Node::Dir
        } else if kind.is_symlink() {
            Node::Link(entry.link_name_bytes().unwrap_or_default().into_owned())
        } else if kind.is_file() || kind.is_fifo() {
            Node::Other
        } else {
            // fw2tar writes no others. A hard link would point into the wrong tree.
            let name = String::from_utf8_lossy(&name).into_owned();
            return Err(LayoutError::Entry(archive, name));
        };
        let path = clean(&name).ok_or_else(|| {
            LayoutError::Entry(archive.clone(), String::from_utf8_lossy(&name).into_owned())
        })?;
        entries.push((path, node));
    }
    Ok(Source {
        fs,
        archive,
        entries,
    })
}

fn show(path: &[u8]) -> String {
    format!("/{}", String::from_utf8_lossy(path))
}

/// Work out the result without writing anything.
fn arrange<'a>(
    dir: &Path,
    index: &'a Index,
    layout: &Layout,
) -> Result<(Plan, Vec<Source<'a>>, Contents, Tree), LayoutError> {
    let found = resolve(index, layout)?;
    let mut used = HashSet::new();
    if let Some(twice) = found.iter().find(|fs| !used.insert(&fs.id)) {
        return Err(LayoutError::Twice(twice.id.clone()));
    }

    let mut sources = vec![source(dir, found[0])?];
    let mut tree = Tree::default();
    let mut contents = Contents::new();
    let add = |tree: &mut Tree, contents: &mut Contents, source: &Source, number, at: &[u8]| {
        for (i, (path, node)) in source.entries.iter().enumerate() {
            let place = join(at, path);
            // What is not below a directory cannot come from a real filesystem.
            if place != at && !parent(&place).is_some_and(|dir| tree.is_dir(dir)) {
                let name = String::from_utf8_lossy(path).into_owned();
                return Err(LayoutError::Entry(source.archive.clone(), name));
            }
            if !(place == at && *node != Node::Dir) {
                tree.insert(place.clone(), node.clone());
                contents.insert(place, (number, i));
            }
        }
        Ok(())
    };
    add(&mut tree, &mut contents, &sources[0], 0, b"")?;

    // Outer places first, whatever the order in the file.
    let mut mounts: Vec<(&Mount, &Filesystem)> = layout
        .mounts
        .iter()
        .zip(found[1..].iter().copied())
        .collect();
    mounts.sort_by_key(|(mount, _)| {
        clean(mount.at.as_bytes()).map(|at| at.split(|&b| b == b'/').count())
    });
    let mut placed: Vec<Placed> = Vec::new();
    for (mount, fs) in mounts {
        let refuse = |why| LayoutError::Place(mount.at.clone(), why);
        if !mount.at.starts_with('/') {
            return Err(refuse("it must start with /"));
        }
        clean(mount.at.as_bytes()).ok_or_else(|| refuse("it must not have .. in it"))?;
        let at = match tree.lookup(mount.at.as_bytes()) {
            Lookup::Found(at) if at.is_empty() => return Err(refuse("that is the root")),
            Lookup::Found(at) if tree.is_dir(&at) => at,
            Lookup::Missing(at) => at,
            _ => return Err(refuse("a file or a circle of links is in the way")),
        };
        if placed.iter().any(|other| other.resolved == show(&at)) {
            return Err(refuse("another filesystem goes there"));
        }

        let hidden: Vec<&[u8]> = tree
            .below(&at)
            .filter(|(_, node)| **node != Node::Dir)
            .map(|(path, _)| path.as_slice())
            .collect();
        let (hides, hidden_examples) = (
            hidden.len(),
            hidden.iter().take(3).map(|p| show(p)).collect(),
        );
        tree.remove_below(&at);
        contents.retain(|path, _| !(path.starts_with(&at) && path.get(at.len()) == Some(&b'/')));
        let mut dir_path = Vec::new();
        for part in at.split(|&b| b == b'/') {
            dir_path = join(&dir_path, part);
            if tree.get(&dir_path).is_none() {
                tree.insert(dir_path.clone(), Node::Dir);
            }
        }

        let source = source(dir, fs)?;
        add(&mut tree, &mut contents, &source, sources.len(), &at)?;
        placed.push(Placed {
            filesystem: fs.id.clone(),
            at: mount.at.clone(),
            resolved: show(&at),
            files: source
                .entries
                .iter()
                .filter(|(_, node)| *node != Node::Dir)
                .count(),
            hides,
            hidden_examples,
        });
        sources.push(source);
    }
    let plan = Plan {
        root: found[0].id.clone(),
        files: tree.files_below(b""),
        mounts: placed,
    };
    Ok((plan, sources, contents, tree))
}

/// What `build` would do.
pub fn check(dir: &Path, layout: &Layout) -> Result<Plan, LayoutError> {
    Ok(arrange(dir, &read_index(dir)?, layout)?.0)
}

/// Write the root filesystem that `layout` describes to `output`.
pub fn build(
    dir: &Path,
    layout: &Layout,
    command: Vec<String>,
    output: &Path,
) -> Result<(Plan, Manifest), LayoutError> {
    let index = read_index(dir)?;
    let (plan, sources, contents, tree) = arrange(dir, &index, layout)?;

    let mut input = index.input.clone();
    input.fw2tar_command = command;
    let mut manifest = Manifest::new(input, &index.extractor, Vec::new());
    let mut tar = tar::Builder::new(GzEncoder::new(
        File::create(output)?,
        Compression::default(),
    ));

    for (number, source) in sources.iter().enumerate() {
        let place = number.checked_sub(1).map(|i| &plan.mounts[i]);
        let at = place.map_or(Vec::new(), |p| p.resolved.as_bytes()[1..].to_vec());

        // Directories on the way to the mount point that nothing else brings.
        for (end, _) in at.iter().enumerate().filter(|(_, &b)| b == b'/') {
            let made = &at[..end];
            if !contents.contains_key(made) {
                append_dir(&mut tar, made)?;
            }
        }

        for (i, entry) in open(&source.archive)?.entries()?.enumerate() {
            let entry = entry?;
            let Some((path, node)) = source.entries.get(i) else {
                return Err(io::Error::other("the archive changed while reading it").into());
            };
            let path = join(&at, path);
            if contents.get(&path) == Some(&(number, i)) {
                append_entry(&mut tar, entry, &path, *node == Node::Dir)?;
            }
        }

        let own = read_manifest(&source.archive)?;
        let in_result = |path: &str| {
            let path = join(&at, path.trim_start_matches('/').as_bytes());
            let dir = parent(&path).unwrap_or_default();
            // Hidden if its directory is, or if a later mount covers it.
            let covered = plan.mounts[number..]
                .iter()
                .any(|m| Path::new(&show(&path)).starts_with(&m.resolved));
            (tree.is_dir(dir) && !covered).then(|| show(&path))
        };
        for mut device in own.devices {
            if let Some(path) = in_result(&device.path) {
                device.path = path;
                manifest.devices.push(device);
            }
        }
        let dirs = own.extractor_dirs.iter().filter_map(|path| in_result(path));
        manifest.extractor_dirs.extend(dirs);
        manifest
            .incomplete
            .extend(own.incomplete.into_iter().map(|problem| match place {
                Some(place) => format!("{}: {problem}", place.at),
                None => problem,
            }));
        manifest.mounts.extend(place.map(|place| MountedFilesystem {
            at: place.resolved.clone(),
            kind: source.fs.kind.clone(),
            writable: source.fs.writable,
            path: source.fs.path.clone(),
        }));
    }
    let mut encoder = tar.into_inner()?;
    write_manifest_trailer(&mut encoder, &manifest)?;
    encoder.finish()?;
    Ok((plan, manifest))
}

fn append_dir<W: io::Write>(tar: &mut tar::Builder<W>, path: &[u8]) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_username("root")?;
    header.set_groupname("root")?;
    header.set_mtime(FIXED_TIMESTAMP);
    header.set_size(0);
    let name = [b"./", path, b"/"].concat();
    tar.append_data(&mut header, std::ffi::OsStr::from_bytes(&name), io::empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::find_linux_filesystems::find_linux_filesystems;
    use crate::extractors::Extraction;
    use crate::filesystems::{collect, collect_within, Limits, Unpacked};
    use crate::metadata::Metadata;
    use std::collections::HashMap;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use tempfile::TempDir;

    struct Image {
        dir: TempDir,
        formats: Vec<(String, &'static str)>,
    }

    impl Image {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("x")).unwrap();
            Image {
                dir,
                formats: vec![],
            }
        }

        /// A filesystem with `files`, where `name -> target` is a link and `name/` a directory.
        fn add(&mut self, name: &str, format: &'static str, files: &[(&str, &str)]) -> &mut Self {
            let root = self.dir.path().join("x").join(name);
            fs::create_dir_all(&root).unwrap();
            for (name, content) in files {
                let path = root.join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                if name.ends_with('/') {
                    fs::create_dir_all(path).unwrap();
                } else if let Some(target) = content.strip_prefix("-> ") {
                    symlink(target, path).unwrap();
                } else {
                    fs::write(&path, content).unwrap();
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o751)).unwrap();
                }
            }
            self.formats.push((name.into(), format));
            self
        }

        fn add_root(&mut self, name: &str, more: &[(&str, &str)]) -> &mut Self {
            let programs: Vec<String> = (0..12).map(|i| format!("bin/prog{i}")).collect();
            let mut files: Vec<(&str, &str)> = programs.iter().map(|p| (p.as_str(), "x")).collect();
            files.extend([
                ("bin/sh", "sh"),
                ("sbin/init", "init"),
                ("etc/passwd", "root"),
            ]);
            files.extend([("lib/", ""), ("usr/", ""), ("var/", ""), ("opt/", "")]);
            files.extend(more);
            self.add(name, "squashfs_v4_le", &files)
        }

        fn list_within(&self, limits: Option<Limits>) -> (PathBuf, Index) {
            let x = self.dir.path().join("x");
            let extraction = Extraction {
                unpacked: self
                    .formats
                    .iter()
                    .enumerate()
                    .map(|(i, (name, format))| Unpacked {
                        dir: x.join(name),
                        format: (*format).into(),
                        offset: Some(i as u64 * 0x1000),
                        size: Some(0x1000),
                    })
                    .collect(),
                ..Extraction::default()
            };
            let input = Metadata {
                input_hash: "abc".into(),
                file: "fw.bin".into(),
                fw2tar_command: vec![],
            };
            let roots = find_linux_filesystems(&x, None, "unblob");
            let dest = self.dir.path().join("fw.filesystems");
            let _ = fs::remove_dir_all(&dest);
            let modes = HashMap::new();
            let index = match limits {
                None => collect(&x, &extraction, &roots, &input, "unblob", &modes, &dest),
                Some(l) => {
                    collect_within(l, &x, &extraction, &roots, &input, "unblob", &modes, &dest)
                }
            };
            (dest, index.unwrap())
        }

        fn list(&self) -> (PathBuf, Index) {
            self.list_within(None)
        }
    }

    fn wanted(index: &Index, id: &str) -> Wanted {
        let fs = index.get(id).unwrap();
        Wanted {
            sha256: fs.sha256.clone(),
            kind: Some(fs.kind.clone()),
            offset: fs.offset,
            path: Some(fs.path.clone()),
        }
    }

    fn layout(index: &Index, mounts: &[(&str, &str)]) -> Layout {
        Layout {
            version: 1,
            extractor: Some("unblob".into()),
            root: wanted(index, &index.root),
            mounts: mounts
                .iter()
                .map(|(id, at)| Mount {
                    at: at.to_string(),
                    filesystem: wanted(index, id),
                })
                .collect(),
        }
    }

    /// The names and link targets in an archive, and its manifest.
    fn contents(archive: &Path) -> (Vec<String>, Manifest) {
        let mut names = Vec::new();
        for entry in open(archive).unwrap().entries().unwrap() {
            let entry = entry.unwrap();
            let mut name = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
            if let Some(target) = entry.link_name_bytes() {
                name += &format!(" -> {}", String::from_utf8_lossy(&target));
            }
            names.push(name);
        }
        (names, read_manifest(archive).unwrap())
    }

    fn built(dir: &Path, layout: &Layout) -> (Vec<String>, Manifest, Plan) {
        let out = dir.with_file_name("out.tar.gz");
        let (plan, _) = build(dir, layout, vec![], &out).unwrap();
        let (names, manifest) = contents(&out);
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "an entry is there twice");
        (names, manifest, plan)
    }

    #[test]
    fn a_mounted_filesystem_replaces_what_was_there() {
        let mut image = Image::new();
        image
            .add_root("0.root", &[("opt/old", "x"), ("opt-other", "x")])
            .add(
                "1.opt",
                "squashfs_v4_le",
                &[("run", "x"), ("lib/a.so", "x")],
            );
        let (dir, index) = image.list();
        let (names, manifest, plan) = built(&dir, &layout(&index, &[("fs2", "/opt")]));

        for name in [
            "./opt/",
            "./opt/run",
            "./opt/lib/",
            "./opt/lib/a.so",
            "./opt-other",
        ] {
            assert!(names.iter().any(|n| n == name), "{name} is missing");
        }
        assert!(!names.contains(&"./opt/old".to_string()));
        assert_eq!(plan.mounts[0].hides, 1);
        assert_eq!(plan.mounts[0].hidden_examples, ["/opt/old"]);
        assert_eq!(manifest.mounts[0].at, "/opt");
        assert!(!manifest.mounts[0].writable);

        // The mode is that of the file, not of whoever built the archive.
        let out = dir.with_file_name("out.tar.gz");
        for entry in open(&out).unwrap().entries().unwrap() {
            let entry = entry.unwrap();
            if entry.path_bytes().ends_with(b"opt/run") {
                assert_eq!(entry.header().mode().unwrap() & 0o7777, 0o751);
            }
        }
    }

    #[test]
    fn links_in_the_firmware_do_not_lead_out_of_the_root() {
        let mut image = Image::new();
        image
            .add_root(
                "0.root",
                &[
                    ("data", "-> ../../../../../../tmp/outside"),
                    ("abs", "-> /mnt/abs"),
                    ("loop", "-> /loop"),
                    ("file", "x"),
                ],
            )
            .add(
                "1.data",
                "jffs2_new",
                &[
                    ("evil", "-> /etc/passwd"),
                    ("up", "-> ../../.."),
                    ("f", "x"),
                ],
            )
            .add("2.more", "jffs2_new", &[("g", "x")]);
        let (dir, index) = image.list();

        let (names, manifest, plan) = built(
            &dir,
            &layout(&index, &[("fs2", "/data"), ("fs3", "/data/up/abs")]),
        );
        // `/data` leads to `/tmp/outside`, but in the root. `up` goes to `/`.
        assert_eq!(plan.mounts[0].resolved, "/tmp/outside");
        assert_eq!(plan.mounts[1].resolved, "/mnt/abs");
        for name in ["./tmp/", "./tmp/outside/", "./tmp/outside/f", "./mnt/abs/g"] {
            assert!(names.iter().any(|n| n == name), "{name} is missing");
        }
        // The links themselves stay as they were.
        assert!(names.contains(&"./tmp/outside/evil -> /etc/passwd".to_string()));
        assert!(names.contains(&"./data -> ../../../../../../tmp/outside".to_string()));
        assert!(manifest.mounts[0].writable);

        // No name is absolute, has `..`, or is below a link.
        let links: Vec<&str> = names
            .iter()
            .filter_map(|n| Some(n.split_once(" -> ")?.0))
            .collect();
        for name in &names {
            assert!(name.starts_with("./") && !name.split(" -> ").next().unwrap().contains(".."));
            assert!(
                !links
                    .iter()
                    .any(|link| name.starts_with(&format!("{link}/"))),
                "{name}"
            );
        }

        for at in [
            "/loop",
            "/file",
            "/file/x",
            "/",
            "/../x",
            "opt",
            "/abs/../..",
        ] {
            let error = check(&dir, &layout(&index, &[("fs2", at)])).unwrap_err();
            assert!(matches!(error, LayoutError::Place(..)), "{at}: {error}");
        }
    }

    #[test]
    fn one_filesystem_can_be_inside_another() {
        let mut image = Image::new();
        image
            .add_root("0.root", &[])
            .add(
                "1.opt",
                "squashfs_v4_le",
                &[("data/default", "x"), ("run", "x")],
            )
            .add("2.data", "jffs2_new", &[("mine", "x")]);
        let (dir, index) = image.list();
        // The order in the file does not matter.
        let (names, ..) = built(
            &dir,
            &layout(&index, &[("fs3", "/opt/data"), ("fs2", "/opt")]),
        );
        assert!(names.contains(&"./opt/data/mine".to_string()));
        assert!(names.contains(&"./opt/run".to_string()));
        assert!(!names.contains(&"./opt/data/default".to_string()));

        let same_place = layout(&index, &[("fs3", "/opt"), ("fs2", "/opt/")]);
        assert!(matches!(
            check(&dir, &same_place),
            Err(LayoutError::Place(..))
        ));
        let twice = layout(&index, &[("fs2", "/opt"), ("fs2", "/usr")]);
        assert!(matches!(check(&dir, &twice), Err(LayoutError::Twice(_))));
    }

    #[test]
    fn a_layout_finds_its_filesystems_by_content() {
        let mut image = Image::new();
        image
            .add_root("5.root", &[])
            .add("6.opt", "squashfs_v4_le", &[("run", "x")]);
        let (dir, index) = image.list();
        let layout = layout(&index, &[("fs2", "/opt")]);
        let (before, ..) = built(&dir, &layout);

        // Another filesystem in front moves every position and id.
        image.add("1.boot", "fat", &[("kernel", "x")]);
        let (dir, index) = image.list();
        assert_eq!((index.root.as_str(), index.filesystems.len()), ("fs2", 3));
        assert_eq!(built(&dir, &layout).0, before);

        // A newer firmware: every entry that does not fit is named, the rest is not.
        image.add("6.opt", "squashfs_v4_le", &[("run", "new")]);
        let (dir, _) = image.list();
        let error = check(&dir, &layout).unwrap_err().to_string();
        assert!(error.contains("  /opt: squashfs at 0x1000"), "{error}");
        assert!(error.contains("is not in this image"), "{error}");
        assert!(!error.contains("  /: "), "{error}");
        assert!(
            error.contains("not used by the layout:\n  fs1 fat"),
            "{error}"
        );
        assert!(
            error.contains("  fs3 squashfs at 0x1000, 1 files"),
            "{error}"
        );
    }

    #[test]
    fn two_with_the_same_content_need_a_path() {
        let mut image = Image::new();
        image
            .add_root("0.root", &[])
            .add("1.app", "cramfs", &[("run", "x")])
            .add("2.app", "cramfs", &[("run", "x")]);
        let (dir, index) = image.list();
        assert_eq!(index.filesystems[2].same_as.as_deref(), Some("fs2"));

        let mut layout = layout(&index, &[("fs3", "/opt")]);
        assert_eq!(check(&dir, &layout).unwrap().mounts[0].filesystem, "fs3");
        layout.mounts[0].filesystem.path = None;
        let error = check(&dir, &layout).unwrap_err().to_string();
        assert!(
            error.contains("matches more than one") && error.contains("1.app and 2.app"),
            "{error}"
        );
    }

    #[test]
    fn a_second_system_is_compared_and_never_gets_a_mount_point() {
        let paths = "/opt/bin/prog1 /opt/bin/prog2 /opt/bin/prog3 /opt/etc/passwd";
        let mut image = Image::new();
        image
            .add_root("0.a", &[("etc/rc", paths), ("version", "1"), ("more", "x")])
            .add_root("1.b", &[("etc/rc", paths), ("version", "2")])
            .add(
                "2.recovery",
                "cpio_portable_ascii",
                &[("init", "x"), ("bin/sh", "x")],
            );
        let (_, index) = image.list();
        let of = |id: &str| index.get(id).unwrap().other_system.clone();
        assert_eq!(index.root, "fs1");
        assert_eq!(of("fs1"), None);
        let copy = of("fs2").unwrap();
        assert!(copy.copy_of_root);
        assert_eq!((copy.changed, copy.only_here, copy.only_in_root), (1, 0, 1));
        assert!(!of("fs3").unwrap().copy_of_root);
        assert!(index.filesystems.iter().all(|fs| fs.suggestions.is_empty()));
    }

    #[test]
    fn mount_points_are_suggested_with_a_reason() {
        let rc = "mount -t jffs2 /dev/mtdblock5 /data\n/opt/run\n/opt/lib/a.so /opt/lib/b.so\n";
        let mut image = Image::new();
        image
            .add_root("0.root", &[("etc/rc", rc), ("data/", "")])
            .add(
                "1.opt",
                "squashfs_v4_le",
                &[("run", "x"), ("lib/a.so", "x"), ("lib/b.so", "x")],
            )
            .add("2.data", "jffs2_new", &[("settings", "x")])
            .add("3.what", "cramfs", &[("run", "x")]);
        let (_, index) = image.list();
        let confident: Vec<_> = index.confident("fs1").collect();
        assert_eq!(confident, [("fs2", "/opt"), ("fs3", "/data")]);
        assert_eq!(
            index.get("fs3").unwrap().suggestions[0].evidence,
            ["/etc/rc mounts /dev/mtdblock5 as jffs2 there"]
        );
        // One file with a common name is a hint and no more.
        assert!(!index.get("fs4").unwrap().suggestions[0].confident);
    }

    #[test]
    fn the_limits_leave_out_and_say_so() {
        let mut image = Image::new();
        image
            .add_root("0.root", &[])
            .add("1.a", "cramfs", &[("a", "x")])
            .add("2.big", "cramfs", &[("b", &"x".repeat(50_000))])
            .add("3.c", "cramfs", &[("c", "x")])
            .add("4.d", "cramfs", &[("d", "x")]);
        let limits = Limits {
            filesystems: 2,
            bytes: 40_000,
        };
        let (_, index) = image.list_within(Some(limits));
        let listed: Vec<_> = index
            .filesystems
            .iter()
            .map(|fs| fs.path.as_str())
            .collect();
        assert_eq!(listed, ["0.root", "1.a", "3.c"]);
        let left_out: Vec<_> = index
            .left_out
            .iter()
            .map(|fs| (fs.path.as_str(), fs.reason.as_str()))
            .collect();
        assert_eq!(left_out[0].0, "2.big");
        assert!(left_out[0].1.contains("larger than"));
        assert_eq!(left_out[1], ("4.d", "there are more than 2"));
    }

    #[test]
    fn a_layout_of_only_the_root_changes_nothing() {
        let mut image = Image::new();
        image.add_root("0.root", &[("link", "-> bin/sh")]);
        let (dir, index) = image.list();
        let (names, manifest, _) = built(&dir, &layout(&index, &[]));
        assert_eq!(names, contents(&dir.join("fs1.tar.gz")).0);
        assert!(manifest.mounts.is_empty());
    }

    #[test]
    fn a_changed_list_cannot_name_files_elsewhere() {
        let mut image = Image::new();
        image.add_root("0.root", &[]);
        let (dir, mut index) = image.list();
        let layout = layout(&index, &[]);
        index.filesystems[0].archive = "../x.tar.gz".into();
        fs::write(dir.join(INDEX), serde_json::to_vec(&index).unwrap()).unwrap();
        assert!(matches!(check(&dir, &layout), Err(LayoutError::Entry(..))));
    }
}
