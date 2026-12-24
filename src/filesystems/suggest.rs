//! Where a filesystem was mounted, as far as the firmware's own files say.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::tree::{join, parent, Lookup, Node, Tree};
use super::{walk, Filesystem};
use serde::{Deserialize, Serialize};

const MAX_FILE: u64 = 32 << 20;
/// Of all filesystems together, the default root first.
const MAX_READ: u64 = 1 << 30;
const MAX_PATHS: usize = 200_000;
const MAX_MOUNTS: usize = 10_000;
/// A root to try each other filesystem on. More roots than this are copies.
const MAX_ROOTS: usize = 4;
/// So many files that are named somewhere and exist only there are no coincidence.
const ENOUGH_FILES: usize = 3;
/// Made by the kernel or empty at every start, so nothing in flash belongs there.
const NOT_A_PLACE: &[&str] = &["dev", "proc", "sys"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Suggestion {
    /// Holds only if this one is the root.
    pub root: String,
    pub at: String,
    pub confident: bool,
    pub evidence: Vec<String>,
}

/// A mount command or an fstab line with a fixed target.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    device: String,
    at: String,
    kind: Option<String>,
    file: String,
}

/// What the files of one filesystem say.
#[derive(Default)]
struct Texts {
    paths: BTreeSet<Vec<u8>>,
    mounts: Vec<Mount>,
}

#[derive(Default)]
struct Place<'a> {
    files: BTreeSet<&'a [u8]>,
    mount: Option<&'a Mount>,
    /// The mount names a type that only this filesystem has, or the volume.
    mount_fits: bool,
    named: bool,
}

/// Bytes that can be part of a path in a script or a program's strings.
fn in_path(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"/._-+@".contains(&byte)
}

/// Every absolute path with at least two parts in `data`.
fn paths_in(data: &[u8], paths: &mut BTreeSet<Vec<u8>>) {
    let mut at = 0;
    while at < data.len() {
        if !in_path(data[at]) {
            at += 1;
            continue;
        }
        let len = data[at..].iter().take_while(|&&b| in_path(b)).count();
        let word = &data[at..at + len];
        at += len;
        if word[0] != b'/' || word.len() > 256 || paths.len() >= MAX_PATHS {
            continue;
        }
        let word = word.strip_suffix(b".").unwrap_or(word);
        if let Some(path) = super::tree::clean(word) {
            if path.contains(&b'/') {
                paths.insert(path);
            }
        }
    }
}

const VIRTUAL: &[&str] = &[
    "proc",
    "sysfs",
    "tmpfs",
    "ramfs",
    "devpts",
    "devtmpfs",
    "debugfs",
    "usbfs",
    "usbdevfs",
    "overlay",
    "overlayfs",
    "cgroup",
    "configfs",
    "nfs",
    "cifs",
    "swap",
    "bind",
    "none",
    "mini_fo",
];

fn mount_line(line: &str, file: &str) -> Option<Mount> {
    let word = |w: &str| w.trim_matches(|c| "\"'`;)(".contains(c)).to_string();
    let words: Vec<String> = line.split_whitespace().map(word).collect();
    let is_fstab = file.contains("fstab");
    let ends_command = |w: &str| w.ends_with(';') || ["&&", "||", "|", "&"].contains(&w);
    let (device, at, kind) = if is_fstab {
        let [device, at, kind, ..] = words.as_slice() else {
            return None;
        };
        (device.clone(), at.clone(), Some(kind.clone()))
    } else {
        let start = words
            .iter()
            .position(|w| w == "mount" || w.ends_with("/mount"))?;
        // `ubifs_mount x`, `# mount ...` and `echo mount ...` are not commands.
        if words[..start]
            .iter()
            .any(|w| w.starts_with('#') || w == "echo")
        {
            return None;
        }
        let (mut kind, mut args) = (None, Vec::new());
        let end = line
            .split_whitespace()
            .skip(start)
            .position(ends_command)
            .map_or(words.len(), |last| start + last + 1);
        let mut rest = words[start + 1..end.max(start + 1)].iter();
        while let Some(word) = rest.next() {
            match word.as_str() {
                "-t" => kind = rest.next().cloned(),
                "-o" => {
                    let options = rest.next()?;
                    if options
                        .split(',')
                        .any(|o| ["bind", "remount", "move"].contains(&o))
                    {
                        return None;
                    }
                }
                "&&" | "||" | "|" | "&" | "" => break,
                w if w.contains('>') => break,
                w if w.starts_with("-t") && w.len() > 2 => kind = Some(w[2..].into()),
                w if w.starts_with('-') => {}
                w => args.push(w.to_string()),
            }
        }
        let [device, at] = args.as_slice() else {
            return None;
        };
        (device.clone(), at.clone(), kind)
    };
    // A device from a variable is a disk that a user puts in, or an update.
    if device.starts_with('#')
        || device.contains('$')
        || !at.starts_with('/')
        || at == "/"
        || at.contains(['$', '*'])
    {
        return None;
    }
    let virtual_kind = kind.as_deref().is_some_and(|kind| VIRTUAL.contains(&kind));
    (!virtual_kind && !VIRTUAL.contains(&device.as_str())).then(|| Mount {
        device,
        at,
        kind: kind.filter(|kind| kind != "auto" && !kind.contains('$')),
        file: file.into(),
    })
}

fn read(dir: &Path, tree: &Tree, left: &mut u64) -> Texts {
    let mut texts = Texts::default();
    for entry in walk(dir) {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > MAX_FILE || metadata.len() > *left {
            continue;
        }
        let Ok(data) = fs::read(entry.path()) else {
            continue;
        };
        *left -= metadata.len();
        paths_in(&data, &mut texts.paths);
        if !data.iter().take(4096).any(|&b| b == 0) {
            let name = entry.path().strip_prefix(dir).unwrap_or(entry.path());
            let name = format!("/{}", name.display());
            let text = String::from_utf8_lossy(&data);
            let mounts = text
                .lines()
                .filter(|line| line.contains("mount") || name.contains("fstab"))
                .filter_map(|line| mount_line(line, &name));
            let room = MAX_MOUNTS.saturating_sub(texts.mounts.len());
            texts.mounts.extend(mounts.take(room));
        }
    }
    for (path, node) in tree.iter() {
        if let Node::Link(target) = node {
            let target = match target.first() {
                Some(b'/') => super::tree::clean(target),
                // `..` is resolved below its own directory, the rest by `lookup`.
                _ => relative(parent(path).unwrap_or_default(), target),
            };
            texts.paths.extend(target.filter(|t| t.contains(&b'/')));
        }
    }
    texts
}

fn relative(dir: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    let mut at = dir.to_vec();
    for part in target.split(|&b| b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => at = parent(&at)?.to_vec(),
            _ => at = join(&at, part),
        }
    }
    Some(at)
}

fn fits(mount: &Mount, kind: &str) -> bool {
    match mount.kind.as_deref() {
        Some("vfat" | "msdos") => kind == "fat",
        Some("ext2" | "ext3" | "ext4") => kind == "ext",
        Some("yaffs2") => kind == "yaffs",
        Some(other) => other == kind,
        None => true,
    }
}

/// For each filesystem, where it goes on each root, best guess first.
pub fn suggest(listed: &[(Filesystem, PathBuf, Tree)], default: &str) -> Vec<Vec<Suggestion>> {
    let mut result = vec![Vec::new(); listed.len()];
    if listed.len() < 2 {
        return result;
    }
    let mut order: Vec<usize> = (0..listed.len()).collect();
    order.sort_by_key(|&i| listed[i].0.id != default);
    let mut texts: Vec<Texts> = listed.iter().map(|_| Texts::default()).collect();
    let mut left = MAX_READ;
    for i in order {
        texts[i] = read(&listed[i].1, &listed[i].2, &mut left);
    }
    let mut roots: Vec<usize> = (0..listed.len())
        .filter(|&i| {
            let fs = &listed[i].0;
            // An image in a file of another filesystem is not what the device starts.
            fs.id == default || fs.other_system.is_some() && fs.inside.is_none()
        })
        .collect();
    roots.sort_by_key(|&i| listed[i].0.id != default);

    for &root in roots.iter().take(MAX_ROOTS) {
        let mut on_root = vec![None; listed.len()];
        for other in 0..listed.len() {
            // A device starts from one system. It never has a second one below a directory.
            let system = listed[other].0.other_system.is_some() || listed[other].0.id == default;
            if other != root && !system && listed[other].0.same_as.is_none() {
                on_root[other] = best_place(listed, &texts, root, other);
            }
        }
        // Two for one place: at most one is right, and nothing says which.
        for other in 0..listed.len() {
            let Some((suggestion, _)) = on_root[other].clone() else {
                continue;
            };
            let mut suggestion: Suggestion = suggestion;
            suggestion.confident &= !on_root.iter().enumerate().any(|(i, rival)| {
                i != other
                    && rival
                        .as_ref()
                        .is_some_and(|(s, _)| s.confident && s.at == suggestion.at)
            });
            result[other].push(suggestion);
        }
    }
    result
}

fn best_place(
    listed: &[(Filesystem, PathBuf, Tree)],
    texts: &[Texts],
    root: usize,
    other: usize,
) -> Option<(Suggestion, usize)> {
    let (fs, _, tree) = &listed[other];
    let root_tree = &listed[root].2;
    let mut places: BTreeMap<Vec<u8>, Place> = BTreeMap::new();

    // Files that something names, that the root does not have and this one does.
    for path in texts[root].paths.iter().chain(&texts[other].paths) {
        if matches!(root_tree.lookup(path), Lookup::Found(_)) {
            continue;
        }
        for (cut, _) in path.iter().enumerate().filter(|(_, &b)| b == b'/') {
            let (at, name) = (&path[..cut], &path[cut + 1..]);
            if matches!(tree.lookup(name), Lookup::Found(file) if !tree.is_dir(&file))
                && matches!(root_tree.lookup(at), Lookup::Found(dir) if root_tree.is_dir(&dir))
            {
                places.entry(at.to_vec()).or_default().files.insert(name);
            }
        }
    }

    // Mount commands for this type of filesystem.
    let mounts: Vec<&Mount> = texts[root]
        .mounts
        .iter()
        .filter(|mount| fits(mount, &fs.kind))
        .collect();
    let typed = |mount: &&&Mount| mount.kind.is_some();
    let targets: HashSet<&str> = mounts.iter().filter(typed).map(|m| m.at.as_str()).collect();
    let same_kind = listed
        .iter()
        .enumerate()
        .filter(|(i, (o, ..))| *i != root && o.kind == fs.kind)
        .count();
    for mount in mounts {
        let Some(at) = super::tree::clean(mount.at.as_bytes()) else {
            continue;
        };
        let last = at.rsplit(|&b| b == b'/').next().unwrap_or_default();
        let named = fs.label.as_deref().is_some_and(|label| {
            let device = mount.device.rsplit(['/', ':']).next().unwrap_or_default();
            label.as_bytes() == last || label == device
        });
        let only_one = mount.kind.is_some() && targets.len() == 1 && same_kind == 1;
        let place = places.entry(at).or_default();
        place.named |= named;
        if place.mount.is_none() || named || only_one {
            place.mount = Some(mount);
        }
        place.mount_fits |= named || only_one;
    }

    // An empty directory with the name of the volume.
    if let Some(label) = fs.label.as_deref() {
        for (path, node) in root_tree.iter() {
            let name = path.rsplit(|&b| b == b'/').next().unwrap_or_default();
            if *node == Node::Dir
                && name == label.as_bytes()
                && root_tree.below(path).next().is_none()
            {
                places.entry(path.clone()).or_default().named = true;
            }
        }
    }

    places.retain(|at, _| {
        let first = at.split(|&b| b == b'/').next().unwrap_or_default();
        !NOT_A_PLACE.iter().any(|name| name.as_bytes() == first)
    });
    let score = |place: &Place| {
        let files = place.files.len().min(20);
        files
            + if place.mount_fits { 10 } else { 0 }
            + if place.named { 5 } else { 0 }
            + if place.mount.is_some() && !place.files.is_empty() {
                5
            } else {
                0
            }
    };
    let mut ranked: Vec<(&Vec<u8>, &Place)> = places.iter().filter(|(_, p)| score(p) > 0).collect();
    // The shorter path first if they are equal: it was seen in more ways.
    ranked.sort_by_key(|(at, place)| (std::cmp::Reverse(score(place)), at.len()));
    let (at, place) = *ranked.first()?;
    let runner_up = ranked.get(1).map_or(0, |(_, place)| score(place));

    let mut evidence = Vec::new();
    if let Some(mount) = place.mount {
        let kind = mount
            .kind
            .as_deref()
            .map(|k| format!(" as {k}"))
            .unwrap_or_default();
        evidence.push(format!(
            "{} mounts {}{kind} there",
            mount.file, mount.device
        ));
    }
    if !place.files.is_empty() {
        let example = place.files.iter().max_by_key(|f| f.len()).unwrap();
        let path = join(at, example);
        evidence.push(format!(
            "{} file(s) named in the firmware exist only this way, such as /{}",
            place.files.len(),
            String::from_utf8_lossy(&path)
        ));
    }
    if place.named {
        evidence.push(format!(
            "the volume is called {}",
            fs.label.as_deref().unwrap_or_default()
        ));
    }
    let hidden = match root_tree.lookup(at) {
        Lookup::Found(dir) => root_tree.files_below(&dir),
        _ => 0,
    };
    if hidden > 0 {
        evidence.push(format!("but it would hide {hidden} file(s) of the root"));
    }

    let mounted = place.mount.is_some();
    let sure = place.mount_fits
        || (mounted || hidden == 0) && place.files.len() >= ENOUGH_FILES
        || mounted && !place.files.is_empty();
    let confident = sure && score(place) >= 2 * runner_up;
    let suggestion = Suggestion {
        root: listed[root].0.id.clone(),
        at: format!("/{}", String::from_utf8_lossy(at)),
        confident,
        evidence,
    };
    Some((suggestion, score(place)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(line: &str) -> Option<(String, String, Option<String>)> {
        mount_line(line, "/etc/rc").map(|m| (m.device, m.at, m.kind))
    }

    #[test]
    fn mount_commands_are_read() {
        let is = |device: &str, at: &str, kind: Option<&str>| {
            Some((device.to_string(), at.to_string(), kind.map(String::from)))
        };
        assert_eq!(
            mount("mount -t squashfs /dev/mtdblock3 /opt"),
            is("/dev/mtdblock3", "/opt", Some("squashfs"))
        );
        assert_eq!(
            mount("  if ! /bin/mount -o ro -t jffs2 \"/dev/mtdblock5\" '/data'; then"),
            is("/dev/mtdblock5", "/data", Some("jffs2"))
        );
        assert_eq!(
            mount("mount /dev/sda1 /mnt 2>/dev/null"),
            is("/dev/sda1", "/mnt", None)
        );
        for other in [
            "mount -t proc proc /proc",
            "mount -o bind /a /b",
            "mount -a",
            "# mount -t jffs2 /dev/x /y",
            "mount -t ext4 $dev $dir",
            "echo mount -t jffs2 /dev/x /y",
            "umount /opt",
        ] {
            assert_eq!(mount(other), None, "{other}");
        }
        let fstab = mount_line("mtd:data /data jffs2 rw 0 0", "/etc/fstab").unwrap();
        assert_eq!(
            (fstab.at.as_str(), fstab.kind.as_deref()),
            ("/data", Some("jffs2"))
        );
    }

    #[test]
    fn paths_are_read_from_text_and_programs() {
        let mut paths = BTreeSet::new();
        paths_in(
            b"\0/opt/bin/run\0a /etc//x, x/y /one $D/z /a/../b.",
            &mut paths,
        );
        let paths: Vec<_> = paths.iter().map(|p| String::from_utf8_lossy(p)).collect();
        assert_eq!(paths, ["etc/x", "opt/bin/run"]);
    }
}
