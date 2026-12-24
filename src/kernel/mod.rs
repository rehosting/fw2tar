//! Finds the kernel that a firmware image boots, with its device trees, and
//! packs what was found into `<base>.kernel.tar.gz`. See `docs/kernel.md`.
//!
//! Nothing here can fail an extraction: a problem means that less is found.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use flate2::write::GzEncoder;
use flate2::Compression;
use serde::Serialize;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::metadata::Metadata;

mod fdt;
mod identify;
mod scan;
mod unpack;

use scan::{BootArgs, Context, FoundKernel, Scanner, ONLY_BUILT_IN};

/// Bump only for an incompatible change. Readers ignore fields they do not know.
pub const FORMAT_VERSION: u32 = 1;
const FORMAT_NAME: &str = "fw2tar-kernel";

/// Larger files are skipped.
const MAX_FILE: u64 = 1 << 30;
const MAX_FILES: usize = 200_000;
/// Modules read to learn which kernel they are for.
const MAX_MODULES: usize = 50;
const MIN_FILE: u64 = 100;

/// `kernel.json`.
#[derive(Debug, Serialize)]
pub struct Index {
    pub format: &'static str,
    pub version: u32,
    pub input_hash: String,
    pub file: String,
    /// The kernel this firmware boots, if the evidence is clear.
    pub chosen: Option<String>,
    pub chosen_reason: String,
    pub kernels: Vec<Kernel>,
    pub device_trees: Vec<DeviceTree>,
    pub boot_env: Vec<BootEnv>,
    pub rootfs: RootfsModules,
    /// The search hit a limit on time or size, so there may be more.
    pub search_cut_short: bool,
}

#[derive(Debug, Serialize)]
pub struct Kernel {
    pub id: String,
    pub file: String,
    pub sha256: String,
    pub size: usize,
    pub original: Option<String>,
    pub version: Option<String>,
    pub banner: Option<String>,
    pub arch: Option<String>,
    pub bits: Option<u8>,
    pub endian: Option<String>,
    pub wrapping: Vec<String>,
    pub name: Option<String>,
    pub load_address: Option<u64>,
    pub entry_point: Option<u64>,
    pub flash_offset: Option<u64>,
    pub complete: Option<bool>,
    pub kallsyms: bool,
    pub config: Option<String>,
    pub bootargs: Vec<Args>,
    pub dtbs: Vec<String>,
    pub dtb_selected: Option<String>,
    pub matches_rootfs: Match,
    pub found_in: Vec<String>,
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Match {
    Yes,
    No,
    Unknown,
}

#[derive(Debug, Serialize)]
pub struct Args {
    pub args: String,
    pub source: String,
}

#[derive(Debug, Serialize)]
pub struct DeviceTree {
    pub file: String,
    pub sha256: String,
    pub size: usize,
    pub model: Option<String>,
    pub compatible: Vec<String>,
    pub bootargs: Option<String>,
    pub found_in: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct BootEnv {
    pub file: String,
    pub found_in: String,
    pub crc_ok: Option<bool>,
}

/// Which kernel the modules in a root filesystem were built for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RootfsModules {
    /// Directories in /lib/modules.
    pub versions: BTreeSet<String>,
    pub vermagic: BTreeSet<String>,
}

impl RootfsModules {
    pub fn read(rootfs: &Path) -> Self {
        let mut found = RootfsModules::default();
        // An absolute link would lead out of the extraction.
        let is_dir = |path: &Path| path.symlink_metadata().is_ok_and(|m| m.is_dir());
        let Some(modules) = ["lib/modules", "usr/lib/modules"]
            .iter()
            .filter(|path| is_dir(&rootfs.join(path.split('/').next().unwrap())))
            .map(|path| rootfs.join(path))
            .find(|path| path.ancestors().take_while(|p| *p != rootfs).all(is_dir))
        else {
            return found;
        };

        for entry in fs::read_dir(&modules).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // The directory may be a link to another partition; its name counts.
            let kind = entry.file_type();
            if kind.is_ok_and(|kind| kind.is_dir() || kind.is_symlink())
                && name.starts_with(|c: char| c.is_ascii_digit())
            {
                found.versions.insert(name);
            }
        }
        let files = WalkDir::new(&modules)
            .sort_by_file_name()
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file() && e.path().extension() == Some(OsStr::new("ko")));
        for file in files.take(MAX_MODULES) {
            let Some(data) = read_file(file.path()) else {
                continue;
            };
            if let Some(at) = identify::find(&data, b"\0vermagic=")
                .map(|at| at + 1)
                .or_else(|| data.starts_with(b"vermagic=").then_some(0))
            {
                let value = &data[at + 9..data.len().min(at + 9 + 256)];
                let end = value.iter().position(|&byte| byte == 0).unwrap_or(0);
                if end > 0 {
                    found
                        .vermagic
                        .insert(String::from_utf8_lossy(&value[..end]).into_owned());
                }
            }
        }
        found
    }

    /// Whether these modules load into `kernel`, and how that shows.
    fn compare(&self, kernel: &[u8], version: Option<&str>) -> (Match, String) {
        // The kernel compares this text with the one in the module.
        for magic in &self.vermagic {
            if identify::find(kernel, format!("{magic}\0").as_bytes()).is_some() {
                let why = format!("has the vermagic of the modules, {:?}", magic.trim());
                return (Match::Yes, why);
            }
        }
        let built_for: BTreeSet<&str> = self
            .vermagic
            .iter()
            .filter_map(|magic| magic.split(' ').next())
            .chain(self.versions.iter().map(String::as_str))
            .collect();
        let Some(version) = version else {
            return (Match::Unknown, "the kernel version is not known".into());
        };
        if built_for.is_empty() {
            let why = "the root filesystem has no modules to compare with".into();
            (Match::Unknown, why)
        } else if built_for.contains(version) {
            let why = format!("the modules in the root filesystem are for {version} too");
            (Match::Yes, why)
        } else {
            let others = built_for.into_iter().collect::<Vec<_>>().join(", ");
            let why = format!("the modules in the root filesystem are for {others}");
            (Match::No, why)
        }
    }
}

fn read_file(path: &Path) -> Option<Vec<u8>> {
    // The type was checked without following links; do not follow one now.
    let mut data = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_FILE)
        .read_to_end(&mut data)
        .ok()?;
    Some(data)
}

/// Collects what is found in the firmware file and in what each extractor made
/// of it.
#[derive(Default)]
pub struct Search {
    scanner: Scanner,
    firmware: Option<PathBuf>,
}

/// Run a part of the search. Firmware can be hostile, so even a bug here must
/// not cost the user the root filesystem.
pub fn attempt(search: &Mutex<Search>, part: impl FnOnce(&mut Search)) {
    let mut search = search.lock().unwrap_or_else(PoisonError::into_inner);
    if catch_unwind(AssertUnwindSafe(|| part(&mut search))).is_err() {
        search.scanner.gave_up = true;
        eprintln!("fw2tar: the kernel search failed, what it found may be incomplete");
    }
}

impl Search {
    pub fn firmware(&mut self, path: &Path) {
        self.firmware = Some(path.to_path_buf());
        if path.metadata().is_ok_and(|m| m.len() <= MAX_FILE) {
            if let Some(data) = read_file(path) {
                self.scanner
                    .scan(&data, Context::file("firmware".into(), Some(0)));
            }
        }
    }

    /// Search the files below `dir`. Of the root filesystems in it, only the
    /// files that may be what the boot loader reads are looked at: a kernel
    /// elsewhere, such as in /lib/firmware, runs on another processor.
    pub fn extraction(&mut self, dir: &Path, extractor: &str, rootfs: &[PathBuf]) {
        let mut files = 0;
        // What an extractor unpacked from a kernel is not of interest.
        let mut inside_kernels: BTreeSet<PathBuf> = BTreeSet::new();
        let mut by_dir: Vec<(PathBuf, usize)> = Vec::new();
        let mut loose_trees: Vec<(PathBuf, Vec<u8>)> = Vec::new();

        let mut walk = WalkDir::new(dir).sort_by_file_name().into_iter();
        while let Some(entry) = walk.next() {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if entry.file_type().is_dir() {
                if inside_kernels.contains(path) {
                    walk.skip_current_dir();
                }
                continue;
            }
            files += 1;
            if files > MAX_FILES || self.scanner.gave_up {
                self.scanner.gave_up = true;
                break;
            }
            let size = entry.metadata().map_or(0, |metadata| metadata.len());
            if !entry.file_type().is_file() || !(MIN_FILE..=MAX_FILE).contains(&size) {
                continue;
            }
            let in_rootfs = rootfs
                .iter()
                .filter_map(|root| path.strip_prefix(root).ok())
                .min_by_key(|path| path.components().count());
            if in_rootfs.is_some_and(|path| !is_boot_file(path)) {
                continue;
            }
            let Some(data) = read_file(path) else {
                continue;
            };

            let below = path.strip_prefix(dir).unwrap_or(path).display();
            let place = format!("{extractor}:{below}");
            let before = self.scanner.kernels.len();
            let known: Vec<usize> = self
                .scanner
                .kernels
                .iter()
                .map(|k| k.found_in.len())
                .collect();
            let is_kernel = self.scanner.scan(&data, Context::file(place, None));
            let name = path.file_name().unwrap_or_default().as_bytes();
            let parent = path.parent().unwrap_or(dir).to_path_buf();
            if is_kernel {
                for name in [
                    [name, b"_extract"].concat(),
                    [name, b".extracted"].concat(),
                    [b"_", name, b".extracted"].concat(),
                ] {
                    inside_kernels.insert(parent.join(OsStr::from_bytes(&name)));
                }
            }
            for (i, kernel) in self.scanner.kernels.iter().enumerate() {
                if i >= before || kernel.found_in.len() > known[i] {
                    by_dir.push((parent.clone(), i));
                }
            }
            if name.ends_with(b".dtb") || name.ends_with(b"dtb") {
                if let Some((root, size)) = fdt::parse(&data) {
                    if !root.strings("compatible").is_empty() {
                        loose_trees.push((parent, data[..size].to_vec()));
                    }
                }
            }
        }

        // Next to a kernel in a boot partition are the trees to use with it.
        for (parent, kernel) in by_dir {
            let kernel = &mut self.scanner.kernels[kernel];
            for (_, tree) in loose_trees.iter().filter(|(dir, _)| *dir == parent) {
                if !kernel.trees.iter().any(|(data, _)| data == tree) {
                    kernel
                        .trees
                        .push((tree.clone(), "file next to the kernel".into()));
                }
            }
        }
    }
}

/// Write what was found to `path`, or nothing if there is neither a kernel nor a
/// tree. `modules` are those of the root filesystem that was picked.
pub fn write(
    search: Mutex<Search>,
    path: &Path,
    input: &Metadata,
    modules: RootfsModules,
) -> io::Result<Option<Index>> {
    let Search {
        mut scanner,
        firmware,
    } = search.into_inner().unwrap_or_else(PoisonError::into_inner);
    catch_unwind(AssertUnwindSafe(|| {
        // Perhaps the file is an unpacked kernel, or starts with something short
        // that nothing here knows.
        if scanner.kernels.is_empty() {
            if let Some(data) = firmware.as_deref().and_then(read_file) {
                let place = "firmware, taken as a whole".into();
                scanner.scan(&data, Context::file(place, None));
            }
        }
        drop_partial_copies(&mut scanner.kernels);
        if scanner.kernels.is_empty() && scanner.trees.is_empty() {
            return Ok(None);
        }
        let (index, files) = describe(scanner, input, modules);

        // Not under the final name until it is whole.
        let file_name = path.file_name().unwrap_or_default().to_string_lossy();
        let partial = path.with_file_name(format!(".{file_name}.partial"));
        let result = write_tar(&partial, &index, &files).and_then(|()| fs::rename(&partial, path));
        if result.is_err() {
            let _ = fs::remove_file(&partial);
        }
        result.map(|()| Some(index))
    }))
    .unwrap_or_else(|_| Err(io::Error::other("internal error")))
}

impl Index {
    /// One line about the result for the user.
    pub fn summary(&self) -> String {
        let trees = self.device_trees.len();
        let kernel = self
            .kernels
            .iter()
            .find(|kernel| Some(&kernel.id) == self.chosen.as_ref());
        match kernel {
            Some(kernel) => format!(
                "found kernel {} ({}) and {trees} device tree(s)",
                kernel.version.as_deref().unwrap_or("of unknown version"),
                kernel.arch.as_deref().unwrap_or("unknown architecture"),
            ),
            None => format!(
                "found {} kernel(s) and {trees} device tree(s), none chosen: {}",
                self.kernels.len(),
                self.chosen_reason
            ),
        }
    }
}

/// Files in a root filesystem that a boot loader may read.
fn is_boot_file(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let in_root = path.components().count() == 1;
    if in_root || path.starts_with("boot") {
        return true;
    }
    let name = name.to_ascii_lowercase();
    !path.starts_with("lib/firmware")
        && (["vmlinu", "uimage", "zimage", "bzimage"]
            .iter()
            .any(|start| name.starts_with(start))
            || name.ends_with(".itb")
            || name.ends_with(".dtb"))
}

/// A kernel can turn up again without its start or its end, when an extractor
/// cut it up or a stream was damaged. Keep the whole one.
fn drop_partial_copies(kernels: &mut Vec<FoundKernel>) {
    let banners: Vec<_> = kernels.iter().map(|k| identify::banner(&k.data)).collect();
    let part_of = |i: usize, j: usize| {
        let (Some((at, line)), Some((whole_at, whole_line))) = (&banners[i], &banners[j]) else {
            return false;
        };
        let (part, whole) = (&kernels[i], &kernels[j]);
        if i == j || line != whole_line {
            return false;
        }
        if part.complete == Some(false) && whole.complete != Some(false) {
            return true;
        }
        let start = whole_at.checked_sub(*at);
        part.data.len() < whole.data.len()
            && (whole.data.ends_with(&part.data)
                || start.is_some_and(|start| whole.data[start..].starts_with(&part.data)))
    };
    let partial: Vec<bool> = (0..kernels.len())
        .map(|i| (0..kernels.len()).any(|j| part_of(i, j)))
        .collect();
    let mut partial = partial.into_iter();
    kernels.retain(|_| !partial.next().unwrap());
}

type Files = Vec<(String, Vec<u8>)>;

fn describe(scanner: Scanner, input: &Metadata, modules: RootfsModules) -> (Index, Files) {
    let mut files = Files::new();
    let mut device_trees = Vec::new();
    let tree_path = |data: &[u8]| {
        let i = scanner.trees.iter().position(|tree| tree.data == data)?;
        Some(format!("dtb/{i}.dtb"))
    };
    for tree in &scanner.trees {
        let file = tree_path(&tree.data).unwrap();
        let (root, _) = fdt::parse(&tree.data).unwrap_or_default();
        device_trees.push(DeviceTree {
            file: file.clone(),
            sha256: sha256(&tree.data),
            size: tree.data.len(),
            model: root.string("model"),
            compatible: root.strings("compatible"),
            bootargs: root.child("chosen").and_then(|n| n.string("bootargs")),
            found_in: tree.found_in.clone(),
        });
        files.push((file, tree.data.clone()));
    }

    let one_board = device_trees
        .windows(2)
        .all(|pair| is_same_board(&pair[0], &pair[1]));

    let mut kernels: Vec<(Kernel, FoundKernel)> = Vec::new();
    for mut found in scanner.kernels {
        let banner = identify::banner(&found.data).map(|(_, line)| line);
        let version = banner.as_deref().and_then(identify::version);
        let mut evidence = Vec::new();

        let (matches_rootfs, why) = modules.compare(&found.data, version);
        evidence.push(format!("root filesystem: {why}"));

        let machine = identify::machine(&found.data);
        match (&machine, &found.claimed_arch) {
            (Some(machine), claimed) => {
                evidence.push(format!("architecture: {}", machine.evidence));
                if let Some(claimed) = claimed.as_ref().filter(|c| !c.starts_with(machine.arch)) {
                    evidence.push(format!("architecture: the header says {claimed} instead"));
                }
            }
            (None, Some(_)) => evidence.push("architecture: from the header around it".into()),
            (None, None) => {}
        }
        if let Some((load, entry)) = identify::elf_addresses(&found.data) {
            found.load = Some(load);
            found.entry = Some(entry);
            evidence.push("load address: ELF header of the kernel".into());
        } else if found.load.is_some() {
            let mut layers = found.wrapping.iter().rev();
            let header = layers
                .find(|layer| !unpack::is_format(layer))
                .map_or("", String::as_str);
            evidence.push(format!("load address: {header} header"));
        }
        let config = identify::config(&found.data);
        if let Some(args) = config
            .as_deref()
            .and_then(|config| identify::config_string(config, "CONFIG_CMDLINE"))
        {
            found.bootargs.push(BootArgs {
                args,
                source: "CONFIG_CMDLINE",
            });
        }
        // A tree inside the kernel can be a default for when the boot loader passes
        // none, so it does not count if there are others to pass.
        if found.trees.len() > 1 {
            if let Some((_, why)) = found.selected.take_if(|(_, why)| why == ONLY_BUILT_IN) {
                evidence.push(format!("device tree: {why}, but others came with it"));
            }
        }
        // It may be a tree of the boot loader's own, so it is not selected.
        if found.trees.is_empty() && !scanner.trees.is_empty() && one_board {
            let why = "not with the kernel, but all trees in the firmware are for one board";
            evidence.push(format!("device tree: {why}"));
            let trees = scanner.trees.iter();
            found.trees = trees.map(|t| (t.data.clone(), why.into())).collect();
        }
        let dtb_selected = found.selected.as_ref().and_then(|(data, why)| {
            evidence.push(format!("device tree: {why}"));
            tree_path(data)
        });
        let mut bootargs: Vec<Args> = Vec::new();
        for args in &found.bootargs {
            bootargs.push(Args {
                args: args.args.clone(),
                source: args.source.into(),
            });
        }
        let selected = device_trees
            .iter()
            .find(|tree| Some(&tree.file) == dtb_selected.as_ref());
        if let Some(args) = selected.and_then(|tree| tree.bootargs.clone()) {
            bootargs.push(Args {
                args,
                source: "device tree".into(),
            });
        }

        let kernel = Kernel {
            id: String::new(),
            file: String::new(),
            sha256: sha256(&found.data),
            size: found.data.len(),
            original: None,
            version: version.map(String::from),
            banner: banner.clone(),
            arch: machine
                .as_ref()
                .map(|m| m.arch.to_string())
                .or(found.claimed_arch.clone()),
            bits: machine.as_ref().map(|m| m.bits),
            endian: machine.as_ref().map(|m| m.endian.to_string()),
            wrapping: found.wrapping.clone(),
            name: found.name.clone(),
            load_address: found.load,
            entry_point: found.entry,
            flash_offset: found.flash_offset,
            complete: found.complete,
            kallsyms: identify::has_kallsyms(&found.data),
            config: config.as_ref().map(|_| "config".into()),
            bootargs,
            dtbs: found
                .trees
                .iter()
                .filter_map(|(data, _)| tree_path(data))
                .collect(),
            dtb_selected,
            matches_rootfs,
            found_in: found.found_in.clone(),
            evidence,
        };
        kernels.push((kernel, found));
    }

    kernels.sort_by_key(|(kernel, _)| {
        (
            match kernel.matches_rootfs {
                Match::Yes => 0,
                Match::Unknown => 1,
                Match::No => 2,
            },
            kernel.complete == Some(false),
            kernel.flash_offset.unwrap_or(u64::MAX),
        )
    });
    for (i, (kernel, found)) in kernels.iter_mut().enumerate() {
        let id = format!("kernel-{i}");
        kernel.file = format!("{id}/kernel.bin");
        if let Some(original) = found.original.take() {
            let file = format!("{id}/original.bin");
            kernel.original = Some(file.clone());
            files.push((file, original));
        }
        if kernel.config.is_some() {
            let file = format!("{id}/config");
            kernel.config = Some(file.clone());
            files.push((file, identify::config(&found.data).unwrap_or_default()));
        }
        files.push((kernel.file.clone(), std::mem::take(&mut found.data)));
        kernel.id = id;
    }
    let kernels: Vec<Kernel> = kernels.into_iter().map(|(kernel, _)| kernel).collect();
    let (chosen, chosen_reason) = choose(&kernels);

    let mut boot_env = Vec::new();
    for (i, env) in scanner.envs.into_iter().enumerate() {
        let file = format!("env/{i}.bin");
        files.push((file.clone(), env.data));
        boot_env.push(BootEnv {
            file,
            found_in: env.found_in,
            crc_ok: env.crc_ok,
        });
    }

    let index = Index {
        format: FORMAT_NAME,
        version: FORMAT_VERSION,
        input_hash: input.input_hash.clone(),
        file: input.file.clone(),
        chosen,
        chosen_reason,
        kernels,
        device_trees,
        boot_env,
        rootfs: modules,
        search_cut_short: scanner.gave_up,
    };
    (index, files)
}

fn is_same_board(a: &DeviceTree, b: &DeviceTree) -> bool {
    a.model.is_some() && a.model == b.model
        || a.compatible.first().is_some() && a.compatible.first() == b.compatible.first()
}

/// The kernel that goes with the root filesystem, unless there is doubt.
fn choose(kernels: &[Kernel]) -> (Option<String>, String) {
    let having = |wanted| {
        let mut found = kernels.iter().filter(move |k| k.matches_rootfs == wanted);
        (found.next(), found.count())
    };
    match (having(Match::Yes), having(Match::Unknown)) {
        ((Some(kernel), 0), _) => (
            Some(kernel.id.clone()),
            "the only one that goes with the modules in the root filesystem".into(),
        ),
        ((Some(_), _), _) => (
            None,
            "several kernels go with the modules in the root filesystem".into(),
        ),
        (_, (Some(kernel), 0)) if kernels.len() == 1 => (
            Some(kernel.id.clone()),
            "the only kernel found; there are no modules to check it against".into(),
        ),
        (_, (Some(_), _)) => (
            None,
            "several kernels, and nothing in the root filesystem tells which it uses".into(),
        ),
        _ if kernels.is_empty() => (None, "no kernel found, only device trees".into()),
        _ => (
            None,
            "the modules in the root filesystem are for another kernel".into(),
        ),
    }
}

fn sha256(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn write_tar(path: &Path, index: &Index, files: &Files) -> io::Result<()> {
    let gzip = GzEncoder::new(File::create(path)?, Compression::default());
    let mut tar = tar::Builder::new(gzip);
    let mut add = |name: &str, data: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        tar.append_data(&mut header, name, data)
    };
    add("kernel.json", &serde_json::to_vec_pretty(index)?)?;
    for (name, data) in files {
        add(name, data)?;
    }
    tar.into_inner()?.finish()?.flush()
}

#[cfg(test)]
mod tests {
    use super::fdt::tests::{board, build, Spec};
    use super::identify::tests::fake_kernel;
    use super::unpack::tests::pack;
    use super::*;

    fn lzma(data: &[u8]) -> Vec<u8> {
        pack("xz", &["-c", "--format=lzma"], data).unwrap()
    }

    /// `kind` 2 is a kernel, `compression` 3 is LZMA. The machine is MIPS.
    fn uimage(body: &[u8], load: u32, compression: u8) -> Vec<u8> {
        let mut header = vec![0; 64];
        header[..4].copy_from_slice(&0x2705_1956u32.to_be_bytes());
        header[12..16].copy_from_slice(&(body.len() as u32).to_be_bytes());
        header[16..20].copy_from_slice(&load.to_be_bytes());
        header[20..24].copy_from_slice(&(load + 4).to_be_bytes());
        header[28..32].copy_from_slice(&[5, 5, 2, compression]);
        header[32..36].copy_from_slice(b"Test");
        let sum = unpack::crc32(&header);
        header[4..8].copy_from_slice(&sum.to_be_bytes());
        [&header, body].concat()
    }

    /// A 32-bit ARM image that holds `packed`.
    fn zimage(packed: &[u8]) -> Vec<u8> {
        let mut image = vec![0; 0x40];
        image.extend(packed);
        image.resize(image.len().next_multiple_of(4), 0);
        image[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
        let size = image.len() as u32;
        image[0x2c..0x30].copy_from_slice(&size.to_le_bytes());
        image
    }

    struct Found {
        index: Index,
        files: Files,
        _dir: tempfile::TempDir,
    }

    /// Search `firmware` and the files an extractor made of it.
    fn search(firmware: &[u8], extracted: &[(&str, &[u8])], vermagic: &[&str]) -> Found {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("fw.bin");
        fs::write(&input, firmware).unwrap();
        let extraction = dir.path().join("x");
        for (name, data) in extracted {
            let path = extraction.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        }
        let search = Mutex::new(Search::default());
        attempt(&search, |search| search.firmware(&input));
        attempt(&search, |search| {
            search.extraction(&extraction, "test", &[extraction.join("rootfs")])
        });

        let output = dir.path().join("fw.kernel.tar.gz");
        let metadata = Metadata {
            input_hash: "abc".into(),
            file: "fw.bin".into(),
            fw2tar_command: Vec::new(),
        };
        let modules = RootfsModules {
            versions: BTreeSet::new(),
            vermagic: vermagic.iter().map(|magic| magic.to_string()).collect(),
        };
        let index = write(search, &output, &metadata, modules).unwrap().unwrap();

        let gzip = flate2::read::GzDecoder::new(File::open(output).unwrap());
        let mut files = Files::new();
        for entry in tar::Archive::new(gzip).entries().unwrap() {
            let mut entry = entry.unwrap();
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            files.push((entry.path().unwrap().display().to_string(), data));
        }
        assert_eq!(files[0].0, "kernel.json");
        Found {
            index,
            files,
            _dir: dir,
        }
    }

    impl Found {
        fn file(&self, name: &str) -> &[u8] {
            &self.files.iter().find(|(path, _)| path == name).unwrap().1
        }
    }

    #[test]
    fn a_packed_kernel_with_its_tree_inside() {
        let tree = board("example,one");
        let kernel = [fake_kernel("5.10.176"), tree.clone()].concat();
        let image = uimage(&lzma(&kernel), 0x8006_0000, 3);
        let firmware = [vec![0xff; 1000], image.clone(), vec![0xff; 1000]].concat();
        let magic = "5.10.176 SMP mod_unload MIPS32_R2 32BIT ";
        // The copy without an end is what unblob leaves of a kernel it cuts up.
        let extracted: &[(&str, &[u8])] = &[
            ("a", &kernel),
            ("a_extract/part", &kernel[..kernel.len() - tree.len()]),
            ("b", &kernel[..kernel.len() - 8]),
            ("c", &kernel[40_000..]),
        ];
        let found = search(&firmware, extracted, &[magic]);

        assert_eq!(found.index.kernels.len(), 1);
        let result = &found.index.kernels[0];
        assert_eq!(found.index.chosen.as_ref(), Some(&result.id));
        assert_eq!(result.matches_rootfs, Match::Yes);
        assert_eq!(result.version.as_deref(), Some("5.10.176"));
        assert_eq!(result.wrapping, ["uImage", "lzma"]);
        assert_eq!(result.load_address, Some(0x8006_0000));
        assert_eq!(result.entry_point, Some(0x8006_0004));
        assert_eq!(result.flash_offset, Some(1000));
        assert_ne!(result.complete, Some(false));
        assert_eq!(result.dtb_selected.as_deref(), Some("dtb/0.dtb"));
        assert_eq!(result.bootargs[0].args, "console=ttyS0");
        assert_eq!(result.found_in.len(), 2, "{:?}", result.found_in);
        assert_eq!(found.file(&result.file), kernel);
        assert_eq!(found.file(result.original.as_ref().unwrap()), image);
        assert_eq!(found.file("dtb/0.dtb"), tree);
    }

    #[test]
    fn the_address_of_an_unpacker_is_not_reported() {
        let tree = board("example,one");
        let packed = pack("xz", &["-c"], &fake_kernel("4.4.1")).unwrap();
        let image = [zimage(&packed), tree].concat();
        let found = search(&uimage(&image, 0x8000, 0), &[], &[]);
        let kernel = &found.index.kernels[0];
        assert_eq!(kernel.wrapping, ["uImage", "zImage", "xz"]);
        assert_eq!((kernel.load_address, kernel.entry_point), (None, None));
        assert_eq!(kernel.dtb_selected.as_deref(), Some("dtb/0.dtb"));
        assert_eq!(kernel.complete, Some(true));
        assert!(found.index.chosen.is_some());
    }

    fn text(value: &str) -> Vec<u8> {
        format!("{value}\0").into_bytes()
    }

    #[test]
    fn a_fit_image_names_the_tree() {
        let kernel = fake_kernel("6.6.73");
        let image = |name, kind, data| {
            Spec(
                name,
                vec![
                    ("data", data),
                    ("type", text(kind)),
                    (
                        "compression",
                        text(if kind == "kernel" { "lzma" } else { "none" }),
                    ),
                    ("load", 0x4800_0000u32.to_be_bytes().to_vec()),
                ],
                vec![],
            )
        };
        let choice = |name, tree| {
            let props = vec![("kernel", text("kernel-1")), ("fdt", text(tree))];
            Spec(name, props, vec![])
        };
        let fit = |default: Option<&str>| {
            build(&Spec(
                "",
                vec![],
                vec![
                    Spec(
                        "images",
                        vec![],
                        vec![
                            image("kernel-1", "kernel", lzma(&kernel)),
                            image("fdt-1", "flat_dt", board("example,one")),
                            image("fdt-2", "flat_dt", board("example,two")),
                        ],
                    ),
                    Spec(
                        "configurations",
                        default
                            .map(|name| ("default", text(name)))
                            .into_iter()
                            .collect(),
                        vec![choice("conf-1", "fdt-1"), choice("conf-2", "fdt-2")],
                    ),
                ],
            ))
        };

        let found = search(&fit(Some("conf-2")), &[], &[]);
        let result = &found.index.kernels[0];
        assert_eq!(result.load_address, Some(0x4800_0000));
        assert_eq!(result.dtbs.len(), 2);
        let selected = result.dtb_selected.as_ref().unwrap();
        let trees = &found.index.device_trees;
        let tree = trees.iter().find(|tree| tree.file == *selected).unwrap();
        assert_eq!(tree.compatible, ["example,two"]);

        let found = search(&fit(None), &[], &[]);
        assert_eq!(found.index.kernels[0].dtb_selected, None);
        assert_eq!(found.index.kernels[0].dtbs.len(), 2);
    }

    #[test]
    fn several_kernels() {
        let packed = |version| uimage(&lzma(&fake_kernel(version)), 0x8000_0000, 3);
        let firmware = [packed("4.4.1"), packed("5.10.176")].concat();
        let versions = |found: &Found| -> Vec<String> {
            let kernels = found.index.kernels.iter();
            kernels.map(|k| k.version.clone().unwrap()).collect()
        };

        let found = search(&firmware, &[], &[]);
        assert_eq!(versions(&found), ["4.4.1", "5.10.176"]);
        assert_eq!(found.index.chosen, None);

        let found = search(&firmware, &[], &["5.10.176 other flags "]);
        assert_eq!(versions(&found), ["5.10.176", "4.4.1"]);
        assert_eq!(found.index.chosen.as_deref(), Some("kernel-0"));
        assert_eq!(found.index.kernels[1].matches_rootfs, Match::No);

        // A lone kernel that the modules are not for is no choice either.
        let found = search(&packed("4.4.1"), &[], &["5.10.176 other flags "]);
        assert_eq!(found.index.chosen, None);
    }

    #[test]
    fn a_boot_partition_and_a_coprocessor() {
        let kernel = fake_kernel("5.10.176");
        let (one, two) = (board("example,one"), board("example,two"));
        let radio = fake_kernel("2.6.36");
        let extracted: &[(&str, &[u8])] = &[
            ("boot/Image", &kernel),
            ("boot/one.dtb", &one),
            ("boot/two.dtb", &two),
            ("rootfs/lib/firmware/radio.bin", &radio),
        ];
        let found = search(b"nothing", extracted, &[]);
        assert_eq!(found.index.kernels.len(), 1);
        let kernel = &found.index.kernels[0];
        assert_eq!(kernel.version.as_deref(), Some("5.10.176"));
        assert_eq!(kernel.dtbs, ["dtb/0.dtb", "dtb/1.dtb"]);
        assert_eq!(kernel.dtb_selected, None);

        // Nor is the one inside the kernel the right one then.
        let with_default = [fake_kernel("5.10.176"), board("example,default")].concat();
        let extracted: &[(&str, &[u8])] = &[("boot/Image", &with_default), ("boot/one.dtb", &one)];
        let found = search(b"nothing", extracted, &[]);
        let kernel = &found.index.kernels[0];
        assert_eq!(kernel.dtbs.len(), 2);
        assert_eq!(kernel.dtb_selected, None);
    }

    #[test]
    fn a_tree_away_from_the_kernel() {
        let kernel = uimage(&lzma(&fake_kernel("5.10.176")), 0x8000, 3);
        let (one, two) = (board("example,one"), board("example,two"));
        let gap = vec![0xff; 4096];
        let found = search(&[&one[..], &gap, &kernel].concat(), &[], &[]);
        assert_eq!(found.index.kernels[0].dtbs, ["dtb/0.dtb"]);
        assert_eq!(found.index.kernels[0].dtb_selected, None);

        // There is no telling which of two boards it is.
        let found = search(&[&one[..], &two, &gap, &kernel].concat(), &[], &[]);
        assert_eq!(found.index.device_trees.len(), 2);
        assert!(found.index.kernels[0].dtbs.is_empty());
    }

    #[test]
    fn a_damaged_kernel_is_marked() {
        let image = uimage(
            &lzma(&[fake_kernel("4.4.1"), vec![1; 1 << 20]].concat()),
            0,
            3,
        );
        let found = search(&image[..image.len() - 100], &[], &[]);
        assert_eq!(found.index.kernels[0].complete, Some(false));
    }

    #[test]
    fn an_android_boot_image_and_boot_loader_settings() {
        let kernel = pack("gzip", &["-c"], &fake_kernel("3.10.14")).unwrap();
        let mut header = vec![0; 2048];
        header[..8].copy_from_slice(b"ANDROID!");
        header[8..12].copy_from_slice(&(kernel.len() as u32).to_le_bytes());
        header[36..40].copy_from_slice(&2048u32.to_le_bytes());
        header[64..77].copy_from_slice(b"console=null\0");

        let mut env = b"baudrate=115200\0bootcmd=bootm 0x9f020000\0".to_vec();
        env.resize(4096 - 4, 0);
        let sum = unpack::crc32(&env).to_le_bytes();
        let firmware = [&[0xff; 64], &sum[..], &env, &header, &kernel].concat();
        let found = search(&firmware, &[], &[]);

        assert_eq!(found.index.kernels[0].bootargs[0].args, "console=null");
        assert_eq!(found.index.boot_env.len(), 1);
        assert_eq!(found.index.boot_env[0].crc_ok, Some(true));
        assert_eq!(found.file("env/0.bin"), env);
    }

    #[test]
    fn links_out_of_the_extraction_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join("modules/9.9.9")).unwrap();
        fs::write(outside.join("Image"), fake_kernel("9.9.9")).unwrap();
        let root = dir.path().join("x");
        fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("lib")).unwrap();
        std::os::unix::fs::symlink(outside.join("Image"), root.join("Image")).unwrap();
        assert_eq!(RootfsModules::read(&root), RootfsModules::default());

        fs::create_dir_all(root.join("usr/lib/modules")).unwrap();
        let link = root.join("usr/lib/modules/4.9.84");
        std::os::unix::fs::symlink(outside.join("modules"), link).unwrap();
        let found = RootfsModules::read(&root);
        assert_eq!(found.versions.into_iter().collect::<Vec<_>>(), ["4.9.84"]);
        assert!(found.vermagic.is_empty());
        let mut search = Search::default();
        search.extraction(&root, "test", &[]);
        assert!(search.scanner.kernels.is_empty());
    }

    #[test]
    fn garbage_does_not_panic() {
        let kernel = uimage(&lzma(&fake_kernel("4.4.1")), 0x8000, 3);
        let mut scanner = Scanner::default();
        let mut random = 1u32;
        for _ in 0..200 {
            let mut data = kernel[..4096].to_vec();
            for _ in 0..20 {
                random = random.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let at = (random >> 8) as usize % data.len();
                data[at] = random as u8;
            }
            scanner.scan(&data, Context::file("test".into(), Some(0)));
        }
    }
}
