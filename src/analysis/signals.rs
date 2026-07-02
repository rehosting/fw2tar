//! Per-candidate signal collection for `--merge-secondaries`.
//!
//! One extra WalkDir pass over a candidate's extracted tree gathers everything
//! the later phases need: the path set (dedup, mount inference), executable
//! paths (unique-executable scoring), dangling symlink/shebang targets and
//! empty directories (mount-point evidence), declared mounts from the
//! firmware's own fstab/inittab/rc scripts, and the serializable
//! `CandidateSignals` summary that ends up in the manifest.

use std::collections::BTreeSet;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use walkdir::{DirEntry, WalkDir};

use crate::archive::is_extraction_artifact;
use crate::metadata::{CandidateSignals, DeclaredMount};

const EXECUTABLE_MASK: u32 = libc::S_IXUSR as u32 | libc::S_IXGRP as u32 | libc::S_IXOTH as u32;

/// Init evidence: any of these (file or symlink) marks a bootable root.
const INIT_PATHS: &[&str] = &["init", "sbin/init", "linuxrc", "etc/inittab"];

/// Files consulted for declared mounts, plus the `etc/init.d` directory.
const MOUNT_HINT_FILES: &[&str] = &["etc/fstab", "etc/inittab", "etc/rcS"];

/// Cap on bytes read from any single mount-hint or shebang file.
const MAX_HINT_FILE_BYTES: u64 = 64 * 1024;
const MAX_SHEBANG_BYTES: usize = 256;

/// Cap on recorded empty directories (pathological trees).
const MAX_EMPTY_DIRS: usize = 512;

/// Config-ish extensions counted toward `config_files`.
const CONFIG_EXTENSIONS: &[&str] = &["conf", "cfg", "ini", "json", "xml"];

/// In-memory signals for one candidate. Only `signals` is serialized (into the
/// manifest via `CandidateReport`); the sets exist for dedup/mount inference
/// and never leave the process.
#[derive(Debug, Clone)]
pub struct RawSignals {
    /// Serializable summary (manifest-safe: no host paths).
    pub signals: CandidateSignals,
    /// All relative paths, `/`-rooted (e.g. `/bin/sh`). Directories included
    /// with no trailing slash.
    pub paths: BTreeSet<String>,
    /// Relative paths of executable regular files.
    pub executables: BTreeSet<String>,
    /// Normalized absolute targets of symlinks (and shebang interpreters)
    /// that do NOT resolve within this candidate.
    pub dangling_targets: BTreeSet<String>,
    /// Relative paths of empty directories (capped, sorted).
    pub empty_dirs: BTreeSet<String>,
    /// count + hash of the sorted (path, size) stream; equal sketches mean
    /// near-certain exact twins.
    pub sketch: (usize, u64),
    /// Candidate dir relative to the extractor's scratch root: a
    /// deterministic identity used for tie-breaks and nesting checks.
    pub rel_root: PathBuf,
}

/// Collect signals for the candidate rooted at `dir`. `extract_root` is the
/// extractor's scratch root, used only to derive the deterministic
/// `rel_root`. `unique_executables` is left 0 — it needs sibling candidates
/// and is filled in by the caller.
pub fn collect_signals(dir: &Path, extract_root: &Path, key_file_count: usize) -> RawSignals {
    let mut paths = BTreeSet::new();
    let mut executables = BTreeSet::new();
    let mut dangling = BTreeSet::new();
    let mut empty_dirs = BTreeSet::new();
    let mut symlinks: Vec<(String, PathBuf)> = Vec::new(); // (link rel path, raw target)
    let mut shebang_candidates: Vec<PathBuf> = Vec::new();
    let mut sizes: Vec<(String, u64)> = Vec::new();

    let mut files = 0usize;
    let mut size = 0u64;
    let mut n_exec = 0usize;
    let mut config_files = 0usize;

    let ignore_artifacts = |entry: &DirEntry| {
        if entry.path() == dir {
            return true;
        }
        entry
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| !is_extraction_artifact(name))
            .unwrap_or(true)
    };

    for entry in WalkDir::new(dir).into_iter().filter_entry(ignore_artifacts) {
        let Ok(entry) = entry else { continue };
        if entry.path() == dir {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(dir) else {
            continue;
        };
        let Some(rel_str) = rel.to_str() else { continue };
        let rooted = format!("/{rel_str}");

        let file_type = entry.file_type();
        paths.insert(rooted.clone());

        if file_type.is_symlink() {
            if let Ok(target) = fs::read_link(entry.path()) {
                symlinks.push((rooted, target));
            }
            continue;
        }

        let Ok(metadata) = entry.metadata() else {
            continue;
        };

        if metadata.is_file() {
            files += 1;
            size += metadata.len();
            sizes.push((rooted.clone(), metadata.len()));

            let is_exec = metadata.permissions().mode() & EXECUTABLE_MASK != 0;
            if is_exec {
                n_exec += 1;
                executables.insert(rooted.clone());
                // Small executable text files may be scripts; harvest their
                // shebang interpreter as a dangling-reference candidate.
                if metadata.len() <= MAX_HINT_FILE_BYTES {
                    shebang_candidates.push(entry.path().to_path_buf());
                }
            } else if is_config_file(&rooted) {
                config_files += 1;
            }
        } else if metadata.is_dir()
            && empty_dirs.len() < MAX_EMPTY_DIRS
            && fs::read_dir(entry.path())
                .map(|mut d| d.next().is_none())
                .unwrap_or(false)
        {
            empty_dirs.insert(rooted);
        }
    }

    // Dangling symlink targets: normalize the target against the link's
    // directory and record it when it does not exist within the candidate.
    for (link, target) in &symlinks {
        if let Some(resolved) = normalize_target(link, target) {
            if !paths.contains(&resolved) {
                dangling.insert(resolved);
            }
        }
    }

    // Shebang interpreters of executable files, same treatment.
    for path in &shebang_candidates {
        if let Some(interp) = read_shebang(path) {
            if !paths.contains(&interp) {
                dangling.insert(interp);
            }
        }
    }

    let sketch = {
        sizes.sort();
        let mut hasher = DefaultHasher::new();
        for pair in &sizes {
            pair.hash(&mut hasher);
        }
        (sizes.len(), hasher.finish())
    };

    let signals = CandidateSignals {
        has_init: INIT_PATHS
            .iter()
            .any(|p| dir.join(p).symlink_metadata().is_ok()),
        has_libc: has_libc(&paths),
        executables: n_exec,
        unique_executables: 0, // filled in by the caller across siblings
        files,
        size,
        config_files,
        key_file_count,
        declared_mounts: parse_declared_mounts(dir),
    };

    RawSignals {
        signals,
        paths,
        executables,
        dangling_targets: dangling,
        empty_dirs,
        sketch,
        rel_root: dir.strip_prefix(extract_root).unwrap_or(dir).to_path_buf(),
    }
}

fn is_config_file(rooted: &str) -> bool {
    if rooted.starts_with("/etc/") || rooted.starts_with("/var/") || rooted.starts_with("/www/") {
        return true;
    }
    rooted
        .rsplit_once('.')
        .map(|(_, ext)| CONFIG_EXTENSIONS.contains(&ext))
        .unwrap_or(false)
}

/// Libc/loader evidence: an `ld-*`/`ld.so*`/`libc*`/musl file under a
/// `lib`-named component within depth 3.
fn has_libc(paths: &BTreeSet<String>) -> bool {
    paths.iter().any(|p| {
        let components: Vec<&str> = p.trim_start_matches('/').split('/').collect();
        if components.len() > 3 {
            return false;
        }
        let Some(name) = components.last() else {
            return false;
        };
        let under_lib = components[..components.len() - 1]
            .iter()
            .any(|c| c.starts_with("lib"));
        under_lib
            && (name.starts_with("ld-")
                || name.starts_with("ld.so")
                || name.starts_with("libc.so")
                || name.starts_with("libc-")
                || name.contains("musl"))
    })
}

/// Resolve a symlink target to a `/`-rooted path within the candidate:
/// absolute targets are used as-is; relative targets resolve against the
/// link's directory with `..` collapsed. Returns None when the target escapes
/// the candidate root.
fn normalize_target(link: &str, target: &Path) -> Option<String> {
    let base: Vec<&str> = if target.is_absolute() {
        Vec::new()
    } else {
        // Directory of the link, as components.
        let mut parts: Vec<&str> = link.trim_start_matches('/').split('/').collect();
        parts.pop(); // drop the link name itself
        parts
    };

    let mut stack: Vec<String> = base.into_iter().map(String::from).collect();
    for comp in target.components() {
        match comp {
            Component::RootDir | Component::Prefix(_) => stack.clear(),
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return None; // escapes the candidate root
                }
            }
            Component::Normal(part) => stack.push(part.to_str()?.to_string()),
        }
    }

    if stack.is_empty() {
        return None;
    }
    Some(format!("/{}", stack.join("/")))
}

/// Shebang interpreter of `path` (`#!/bin/sh` → `/bin/sh`), or None.
fn read_shebang(path: &Path) -> Option<String> {
    let mut buf = [0u8; MAX_SHEBANG_BYTES];
    let mut file = fs::File::open(path).ok()?;
    let n = file.read(&mut buf).ok()?;
    let head = &buf[..n];
    if !head.starts_with(b"#!") {
        return None;
    }
    let line = head[2..].split(|&b| b == b'\n').next()?;
    let line = std::str::from_utf8(line).ok()?;
    let interp = line.trim().split_whitespace().next()?;
    if interp.starts_with('/') {
        Some(interp.to_string())
    } else {
        None
    }
}

/// Parse mount declarations from the firmware's own config: `etc/fstab`,
/// `etc/inittab`, `etc/rcS`, and `etc/init.d/*`. Only rows whose source or
/// filesystem type looks like a real partition (mtd/ubi/jffs2/squashfs or a
/// /dev/ node) are kept. Deterministic: files are visited in a fixed order,
/// results deduped and sorted by (target, origin).
pub fn parse_declared_mounts(dir: &Path) -> Vec<DeclaredMount> {
    let mut out: BTreeSet<(String, String, String)> = BTreeSet::new(); // (target, origin, source)

    let mut visit = |path: &Path, origin: &str| {
        let Ok(metadata) = path.metadata() else {
            return;
        };
        if !metadata.is_file() || metadata.len() > MAX_HINT_FILE_BYTES {
            return;
        }
        let Ok(content) = fs::read_to_string(path) else {
            return;
        };
        for line in content.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            if let Some((source, target)) = if origin == "fstab" {
                parse_fstab_line(line)
            } else {
                parse_mount_command(line)
            } {
                out.insert((target, origin.to_string(), source));
            }
        }
    };

    for (rel, origin) in MOUNT_HINT_FILES
        .iter()
        .zip(["fstab", "inittab", "rc"].iter())
    {
        visit(&dir.join(rel), origin);
    }

    if let Ok(entries) = fs::read_dir(dir.join("etc/init.d")) {
        let mut scripts: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        scripts.sort();
        for script in scripts {
            visit(&script, "rc");
        }
    }

    out.into_iter()
        .map(|(target, origin, source)| DeclaredMount {
            source,
            target,
            origin,
        })
        .collect()
}

/// `source target fstype ...` — keep partition-looking rows with an absolute,
/// non-root target.
fn parse_fstab_line(line: &str) -> Option<(String, String)> {
    let mut fields = line.split_whitespace();
    let source = fields.next()?;
    let target = fields.next()?;
    let fstype = fields.next().unwrap_or("");
    if !target.starts_with('/') || target == "/" {
        return None;
    }
    if is_partition_like(source, fstype) {
        Some((source.to_string(), target.to_string()))
    } else {
        None
    }
}

/// A `mount ...` invocation inside an rc script or inittab line. Takes the
/// last two non-option words as (source, target).
fn parse_mount_command(line: &str) -> Option<(String, String)> {
    let idx = line.find("mount ")?;
    // Reject e.g. "umount" by requiring a word boundary.
    if idx > 0 && line.as_bytes()[idx - 1].is_ascii_alphanumeric() {
        return None;
    }
    let rest = &line[idx + "mount ".len()..];
    let mut fstype = String::new();
    let mut positional: Vec<&str> = Vec::new();
    let mut words = rest.split_whitespace();
    while let Some(word) = words.next() {
        if word == "-t" {
            fstype = words.next().unwrap_or("").to_string();
        } else if word.starts_with('-') {
            // Options with arguments we care nothing about; skip the value of -o.
            if word == "-o" {
                words.next();
            }
        } else if word == ";" || word == "&&" || word == "||" {
            break;
        } else {
            positional.push(word);
        }
    }
    if positional.len() < 2 {
        return None;
    }
    let source = positional[positional.len() - 2];
    let target = positional[positional.len() - 1];
    if !target.starts_with('/') || target == "/" {
        return None;
    }
    if is_partition_like(source, &fstype) {
        Some((source.to_string(), target.to_string()))
    } else {
        None
    }
}

fn is_partition_like(source: &str, fstype: &str) -> bool {
    let hay = format!("{source} {fstype}");
    ["mtd", "ubi", "jffs2", "squashfs", "/dev/"]
        .iter()
        .any(|needle| hay.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn write_exec(path: &Path, content: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    fn make_candidate(root: &Path) {
        for dir in ["bin", "etc", "lib", "opt"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        write_exec(&root.join("bin/sh"), b"\x7fELF");
        write_exec(&root.join("bin/tool"), b"#!/bin/sh\necho hi\n");
        fs::write(root.join("etc/passwd"), b"root:x:0:0::/:/bin/sh\n").unwrap();
        fs::write(root.join("lib/libc.so.0"), b"\x7fELF").unwrap();
        fs::write(root.join("etc/inittab"), b"::sysinit:/etc/rcS\n").unwrap();
        symlink("/opt/bin/app", root.join("bin/app")).unwrap();
        symlink("../etc/passwd", root.join("bin/pwlink")).unwrap();
    }

    #[test]
    fn collects_core_signals() {
        let tmp = TempDir::new().unwrap();
        make_candidate(tmp.path());

        let raw = collect_signals(tmp.path(), tmp.path().parent().unwrap(), 4);

        assert!(raw.signals.has_init, "inittab should count as init");
        assert!(raw.signals.has_libc);
        assert_eq!(raw.signals.executables, 2);
        assert!(raw.paths.contains("/bin/sh"));
        assert!(raw.executables.contains("/bin/tool"));
        // /opt exists but is empty.
        assert!(raw.empty_dirs.contains("/opt"));
        // Symlink to /opt/bin/app doesn't resolve -> dangling; relative link
        // to ../etc/passwd resolves -> not dangling.
        assert!(raw.dangling_targets.contains("/opt/bin/app"));
        assert!(!raw.dangling_targets.contains("/etc/passwd"));
        assert_eq!(raw.signals.key_file_count, 4);
    }

    #[test]
    fn shebang_of_missing_interpreter_is_dangling() {
        let tmp = TempDir::new().unwrap();
        write_exec(&tmp.path().join("bin/script"), b"#!/usr/bin/lua\nprint(1)\n");

        let raw = collect_signals(tmp.path(), tmp.path(), 0);
        assert!(raw.dangling_targets.contains("/usr/bin/lua"));
    }

    #[test]
    fn sketch_equal_for_identical_trees() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        make_candidate(&a);
        make_candidate(&b);

        let ra = collect_signals(&a, tmp.path(), 4);
        let rb = collect_signals(&b, tmp.path(), 4);
        assert_eq!(ra.sketch, rb.sketch);
        assert_eq!(ra.rel_root, PathBuf::from("a"));
        assert_eq!(rb.rel_root, PathBuf::from("b"));

        // Perturb one file size; sketches must diverge.
        fs::write(b.join("etc/passwd"), b"root:x:0:0::/:/bin/ash\nextra\n").unwrap();
        let rb2 = collect_signals(&b, tmp.path(), 4);
        assert_ne!(ra.sketch, rb2.sketch);
    }

    #[test]
    fn parses_fstab_and_rc_mounts() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("etc/init.d")).unwrap();
        fs::write(
            tmp.path().join("etc/fstab"),
            b"# comment\n/dev/mtdblock5 /opt jffs2 defaults 0 0\nproc /proc proc defaults 0 0\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("etc/init.d/rcS"),
            b"mount -t jffs2 /dev/mtdblock6 /data\numount /tmp\nmount -o ro tmpfs /tmp\n",
        )
        .unwrap();

        let mounts = parse_declared_mounts(tmp.path());
        let as_tuples: Vec<(&str, &str, &str)> = mounts
            .iter()
            .map(|m| (m.source.as_str(), m.target.as_str(), m.origin.as_str()))
            .collect();

        assert!(as_tuples.contains(&("/dev/mtdblock5", "/opt", "fstab")));
        assert!(as_tuples.contains(&("/dev/mtdblock6", "/data", "rc")));
        // proc and tmpfs rows are not partition-like.
        assert!(!as_tuples.iter().any(|t| t.1 == "/proc" || t.1 == "/tmp"));
    }

    #[test]
    fn escaping_symlink_targets_are_ignored() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("bin")).unwrap();
        symlink("../../outside", tmp.path().join("bin/esc")).unwrap();

        let raw = collect_signals(tmp.path(), tmp.path(), 0);
        assert!(raw.dangling_targets.is_empty());
    }
}
