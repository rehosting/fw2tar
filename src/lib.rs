pub mod analysis;
pub mod archive;
pub mod args;
mod error;
pub mod extractors;
pub mod filesystems;
pub mod kernel;
pub mod metadata;

use analysis::{
    extract_and_process, extractor_log_path, filesystems_dir, ExtractProcessError, ExtractionResult,
};
pub use error::Fw2tarError;
use filesystems::layout::{self, Layout};
use kernel::{RootfsModules, Search};
use metadata::{Manifest, Metadata, SecondaryFilesystem};

use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::{env, fs, thread};

pub enum BestExtractor {
    Best(&'static str),
    Only(&'static str),
    None,
}

/// Derive the default output base from the firmware path by stripping a single
/// trailing extension (mirrors Python's `Path.stem`). Falls back to the path
/// unchanged when there is no stem (e.g. dotfiles or a bare path).
fn default_output_base(firmware: &Path) -> PathBuf {
    if let Some(stem) = firmware.file_stem() {
        firmware.with_file_name(stem)
    } else {
        firmware.to_path_buf()
    }
}

/// Append the `.rootfs.tar.gz` suffix to an output base. Uses `with_file_name`
/// (string append) rather than `with_extension`, which would greedily strip an
/// existing dotted segment (e.g. version numbers like `V1.1.4.28`).
fn rootfs_archive_path(output_base: &Path) -> PathBuf {
    let file_name = output_base.file_name().unwrap().to_string_lossy();
    output_base.with_file_name(format!("{}.rootfs.tar.gz", file_name))
}

/// Where the kernel goes: `<base>.kernel.tar.gz`, next to the root filesystem.
fn kernel_archive_path(output_base: &Path) -> PathBuf {
    let file_name = output_base.file_name().unwrap().to_string_lossy();
    output_base.with_file_name(format!("{file_name}.kernel.tar.gz"))
}

/// Path for a secondary root-like filesystem (index >= 1) when `--primary-limit`
/// is raised above 1: `<base>.<index>.rootfs.tar.gz`, sitting next to the primary
/// `<base>.rootfs.tar.gz`. Some firmware splits its rootfs across several
/// filesystems (e.g. a main image plus an `/opt` image); a consumer can mount
/// these where the device expects them.
fn secondary_archive_path(output_base: &Path, index: usize) -> PathBuf {
    let file_name = output_base.file_name().unwrap().to_string_lossy();
    output_base.with_file_name(format!("{file_name}.{index}.rootfs.tar.gz"))
}

/// Manifest descriptor for the secondary filesystem at `index`: its archive
/// filename relative to the primary (they share a directory, so the bare file
/// name is the relative path). Consumers resolve it against the primary's own
/// location rather than hardcoding it.
fn secondary_descriptor(output_base: &Path, index: usize) -> SecondaryFilesystem {
    let archive = secondary_archive_path(output_base, index)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    SecondaryFilesystem { index, archive }
}

/// Sort key for the candidates, best first: one that ran to the end beats one that
/// was stopped, then the most entries win, then one without reported failures.
fn rank(result: &ExtractionResult) -> impl Ord {
    (
        result.timed_out,
        Reverse(result.file_node_count),
        !result.manifest.incomplete.is_empty(),
        result.extractor != "unblob",
    )
}

/// Remove what an earlier run listed, but only if it really is such a list.
fn clear_filesystems(dir: &Path, force: bool) -> Result<(), Fw2tarError> {
    if !dir.exists() {
        return Ok(());
    }
    if !force || !dir.join(filesystems::INDEX).is_file() {
        return Err(Fw2tarError::OutputExists(dir.into()));
    }
    fs::remove_dir_all(dir).map_err(|e| Fw2tarError::OutputRemove(dir.into(), e))
}

/// Build `output` as `layout` says, and say what that did.
fn build_layout(dir: &Path, layout: &Layout, output: &Path) -> Result<Manifest, Fw2tarError> {
    // Next to the output, so that a layout that fails does not cost an old result.
    let mut part = output.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let built = layout::build(dir, layout, env::args().collect(), &part);
    let (plan, manifest) = built.inspect_err(|_| {
        let _ = fs::remove_file(&part);
    })?;
    fs::rename(&part, output).map_err(|e| Fw2tarError::OutputWrite(output.into(), e))?;
    for mount in &plan.mounts {
        let (id, at, files) = (&mount.filesystem, &mount.resolved, mount.files);
        eprintln!("fw2tar: put {id} at {at}, {files} files");
        if mount.hides > 0 {
            let examples = mount.hidden_examples.join(", ");
            eprintln!(
                "fw2tar:   that hides {} files, such as {examples}",
                mount.hides
            );
        }
    }
    Ok(manifest)
}

/// `fw2tar --layout` on a directory that `--filesystems` wrote.
pub fn build_from_list(args: args::Args) -> Result<(), Fw2tarError> {
    let dir = &args.firmware;
    let Some(path) = &args.layout else {
        return Err(Fw2tarError::LayoutMissing(dir.clone()));
    };
    let layout = layout::read_layout(path)?;
    if args.check {
        let plan = layout::check(dir, &layout)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&plan).unwrap_or_default()
        );
        return Ok(());
    }
    // `fw.filesystems` gives `fw.rootfs.tar.gz`, like the firmware itself.
    let output = args.output.unwrap_or_else(|| default_output_base(dir));
    let archive = rootfs_archive_path(&output);
    if archive.exists() && !args.force {
        return Err(Fw2tarError::OutputExists(archive));
    }
    let manifest = build_layout(dir, &layout, &archive)?;
    write_manifest_sidecar(&manifest, &archive);
    println!("Archive at {archive:?}");
    Ok(())
}

/// Returns the extractor that was picked, the archive, and whether that extractor
/// ran out of time, so that the archive cannot be trusted to be complete.
pub fn main(args: args::Args) -> Result<(BestExtractor, PathBuf, bool), Fw2tarError> {
    if !args.firmware.is_file() {
        if args.firmware.exists() {
            return Err(Fw2tarError::FirmwareNotAFile(args.firmware));
        } else {
            return Err(Fw2tarError::FirmwareDoesNotExist(args.firmware));
        }
    }

    let output = args
        .output
        .unwrap_or_else(|| default_output_base(&args.firmware));

    let selected_output_path = rootfs_archive_path(&output);

    if selected_output_path.exists() && !args.force {
        return Err(Fw2tarError::OutputExists(selected_output_path));
    }

    let kernel_path = kernel_archive_path(&output);
    if args.kernel && kernel_path.exists() {
        if !args.force {
            return Err(Fw2tarError::OutputExists(kernel_path));
        }
        // If no kernel is found now, an old one must not be mistaken for it.
        fs::remove_file(&kernel_path).map_err(|e| Fw2tarError::OutputRemove(kernel_path.clone(), e))?;
    }

    if args.check {
        return Err(Fw2tarError::CheckNeedsList);
    }
    let layout = args
        .layout
        .as_deref()
        .map(layout::read_layout)
        .transpose()?;
    let list_filesystems = args.filesystems || layout.is_some();
    let list_path = filesystems_dir(&output, None);
    if list_filesystems {
        let names = extractors::all_extractor_names().map(Some);
        for name in names.chain([None]) {
            clear_filesystems(&filesystems_dir(&output, name), args.force)?;
        }
    }

    let metadata = Metadata {
        input_hash: analysis::sha1_file(&args.firmware).unwrap_or_default(),
        file: args.firmware.display().to_string(),
        fw2tar_command: env::args().collect(),
    };

    extractors::set_timeout(args.timeout);

    let extractors: Vec<String> = args
        .extractors
        .or_else(|| layout.as_ref().and_then(|layout| layout.extractor.clone()))
        .map(|extractors| extractors.split(",").map(String::from).collect())
        .unwrap_or_else(|| {
            extractors::all_extractor_names()
                .map(String::from)
                .collect()
        });

    eprintln!(
        "fw2tar: extracting {} with {} extractor(s): {}",
        args.firmware.display(),
        extractors.len(),
        extractors.join(", ")
    );

    let results: Mutex<Vec<ExtractionResult>> = Mutex::new(Vec::new());
    let kernel_search = args.kernel.then(|| Mutex::new(Search::default()));

    thread::scope(|threads| -> Result<(), Fw2tarError> {
        if let Some(search) = &kernel_search {
            threads.spawn(|| kernel::attempt(search, |search| search.firmware(&args.firmware)));
        }

        for extractor_name in &extractors {
            let extractor = extractors::get_extractor(extractor_name)
                .ok_or_else(|| Fw2tarError::InvalidExtractor(extractor_name.clone()))?;

            threads.spawn(|| {
                if let Err(e) = extract_and_process(
                    extractor,
                    &args.firmware,
                    &output,
                    args.scratch_dir.as_deref(),
                    args.loud,
                    args.primary_limit,
                    &results,
                    &metadata,
                    kernel_search.as_ref(),
                    list_filesystems,
                ) {
                    // Finding nothing is normal, and was already reported.
                    if !matches!(e, ExtractProcessError::FailToFind) {
                        eprintln!("fw2tar:   {} failed: {e}", extractor.name());
                    }
                }
            });
        }

        Ok(())
    })?;

    let results = results.lock().unwrap();
    let mut best_results: Vec<_> = results.iter().filter(|&res| res.index == 0).collect();

    if best_results.is_empty() {
        write_kernel(kernel_search, &kernel_path, &metadata, RootfsModules::default());
        return Ok((BestExtractor::None, selected_output_path, false));
    }

    let result = if best_results.len() == 1 {
        BestExtractor::Only(best_results[0].extractor)
    } else {
        eprintln!(
            "fw2tar: comparing {} candidate archives to pick the best extraction",
            best_results.len()
        );
        best_results.sort_by_key(|res| rank(res));
        BestExtractor::Best(best_results[0].extractor)
    };

    let best_result = best_results[0];
    let winning_extractor = best_result.extractor;
    let timed_out = best_result.timed_out;

    for res in &best_results[1..] {
        if res.timed_out && res.file_node_count > best_result.file_node_count {
            eprintln!(
                "fw2tar: {} ran out of time but had found more ({} entries, {winning_extractor} {}); try a higher --timeout",
                res.extractor, res.file_node_count, best_result.file_node_count
            );
        }
    }

    // Copy (not rename) the winner to the stable `<base>.rootfs.tar.gz` name so
    // its per-candidate `<base>.<extractor>.<index>.tar.gz` archive stays in
    // place. fw2tar's long-standing front-facing contract is one archive per
    // extractor per candidate filesystem (`<base>.{binwalk,unblob}.*.tar.gz`);
    // consumers still rely on those names, so they are kept. The
    // `<base>.rootfs.tar.gz` winner is an additional convenience on top.
    fs::copy(&best_result.path, &selected_output_path)
        .map_err(|e| Fw2tarError::OutputWrite(selected_output_path.clone(), e))?;

    // Secondary filesystems (index >= 1) from the SAME winning extractor: when
    // `--primary-limit` is raised, some firmware splits its rootfs across several
    // images (e.g. a main image plus an `/opt` image). Copy those to
    // `<base>.<index>.rootfs.tar.gz` so a consumer can mount them; they are tied
    // to the winning extractor so the set is internally consistent. Record the
    // ones that actually landed so the primary manifest can advertise the full
    // set (issue #70). Their own sidecars are written after.
    let mut secondary_filesystems = Vec::new();
    let mut secondary_sidecars = Vec::new();
    for sec in results
        .iter()
        .filter(|res| res.extractor == winning_extractor && res.index >= 1)
    {
        let sec_path = secondary_archive_path(&output, sec.index);
        match fs::copy(&sec.path, &sec_path) {
            Ok(_) => {
                eprintln!(
                    "fw2tar: secondary filesystem #{i} ({extractor}), archive at {path:?}",
                    i = sec.index,
                    extractor = winning_extractor,
                    path = sec_path,
                );
                secondary_filesystems.push(secondary_descriptor(&output, sec.index));
                secondary_sidecars.push((sec.manifest.clone(), sec_path));
            }
            Err(e) => log::warn!("failed to keep secondary filesystem {:?}: {e}", sec.path),
        }
    }
    secondary_filesystems.sort_by_key(|fs| fs.index);

    // The primary manifest advertises the secondary set. Built after the copies
    // above so it only lists filesystems that actually landed on disk.
    let mut primary_manifest = best_result.manifest.clone();
    primary_manifest.secondary_filesystems = secondary_filesystems;

    for (dir, index) in results.iter().filter_map(|res| res.filesystems.as_ref()) {
        if index.extractor != winning_extractor {
            let _ = fs::remove_dir_all(dir);
            continue;
        }
        fs::rename(dir, &list_path).map_err(|e| Fw2tarError::OutputWrite(list_path.clone(), e))?;
        if layout.is_none() {
            filesystems::print(index, &list_path);
        }
    }
    if let Some(layout) = &layout {
        primary_manifest = build_layout(&list_path, layout, &selected_output_path)?;
        if !args.filesystems {
            let _ = fs::remove_dir_all(&list_path);
        }
    }
    write_manifest_sidecar(&primary_manifest, &selected_output_path);

    // The primary was copied from the winning candidate, so its embedded trailer
    // still carries that candidate's original (secondary-free) manifest. When we
    // added secondaries, reconcile the trailer with the sidecar so the two never
    // diverge — the manifest is the same whether a consumer reads it from the
    // gzip trailer or the sidecar. No-op when there are no secondaries (the copy
    // already matches).
    if !primary_manifest.secondary_filesystems.is_empty() {
        if let Err(e) = archive::append_manifest_trailer(&selected_output_path, &primary_manifest) {
            log::warn!("failed to reconcile primary manifest trailer: {e}");
        }
    }

    for (manifest, sec_path) in &secondary_sidecars {
        write_manifest_sidecar(manifest, sec_path);
    }

    write_kernel(
        kernel_search,
        &kernel_path,
        &metadata,
        best_result.modules.clone(),
    );

    // The per-candidate `<base>.<extractor>.<index>.tar.gz` archives are part of
    // the output contract and are deliberately kept. Only the per-extractor logs
    // are intermediate scratch to sweep up on success. The winner's log stays if
    // files may be missing: it says what went wrong.
    let finished: Vec<_> = extractors
        .into_iter()
        .filter(|name| primary_manifest.incomplete.is_empty() || name != winning_extractor)
        .collect();
    cleanup_extractor_logs(&finished, &output, args.loud);

    Ok((result, selected_output_path, timed_out))
}

/// Write what the kernel search found. The root filesystem is the main result,
/// so a problem here is reported and nothing more.
fn write_kernel(
    search: Option<Mutex<Search>>,
    path: &Path,
    metadata: &Metadata,
    modules: RootfsModules,
) {
    let Some(search) = search else { return };
    match kernel::write(search, path, metadata, modules) {
        Ok(Some(index)) => eprintln!("fw2tar: {}, archive at {path:?}", index.summary()),
        Ok(None) => eprintln!("fw2tar: no kernel found"),
        Err(e) => eprintln!("fw2tar: cannot write the kernel archive: {e}"),
    }
}

/// Remove the per-extractor `<base>.<extractor>.log` files left next to the
/// output after a successful run (unless `--loud`). The per-candidate
/// `<base>.<extractor>.<index>.tar.gz` archives are part of fw2tar's output
/// contract and are deliberately preserved. Best-effort: failures are logged,
/// never fatal.
fn cleanup_extractor_logs(requested_extractors: &[String], output_base: &Path, loud: bool) {
    if loud {
        return;
    }

    for extractor in requested_extractors {
        let log_path = extractor_log_path(output_base, extractor);
        if log_path.exists() {
            if let Err(e) = fs::remove_file(&log_path) {
                log::warn!("failed to remove extractor log {log_path:?}: {e}");
            }
        }
    }
}

/// Write the chosen archive's manifest as a standalone `<archive>.manifest.json`
/// sidecar (the same content embedded in the archive's gzip trailer), and report
/// any device nodes that were stripped so the loss is never silent. The progress
/// notices go to stderr (always visible, unlike the level-gated logger); the
/// sidecar itself is best-effort — a failure to write it is logged, not fatal.
fn write_manifest_sidecar(manifest: &Manifest, output: &Path) {
    if !manifest.devices.is_empty() {
        let in_dev = manifest
            .devices
            .iter()
            .filter(|d| d.path.starts_with("/dev/"))
            .count();
        eprintln!(
            "fw2tar: stripped {} device node(s) from the rootfs ({in_dev} under /dev) — recorded in the manifest",
            manifest.devices.len(),
        );
    }

    let sidecar_path = {
        // Simple string append to avoid with_extension() being greedy.
        let file_name = output.file_name().unwrap().to_string_lossy();
        output.with_file_name(format!("{file_name}.manifest.json"))
    };
    match serde_json::to_vec_pretty(manifest) {
        Ok(bytes) => match fs::write(&sidecar_path, bytes) {
            Ok(()) => eprintln!("fw2tar: wrote manifest sidecar {}", sidecar_path.display()),
            Err(e) => log::warn!("failed to write manifest sidecar {sidecar_path:?}: {e}"),
        },
        Err(e) => log::warn!("failed to serialize manifest: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(extractor: &'static str, entries: usize) -> ExtractionResult {
        let input = Metadata {
            input_hash: String::new(),
            file: String::new(),
            fw2tar_command: Vec::new(),
        };
        ExtractionResult {
            extractor,
            index: 0,
            size: 0,
            num_files: 0,
            primary: true,
            archive_hash: String::new(),
            file_node_count: entries,
            path: PathBuf::new(),
            timed_out: false,
            manifest: Manifest::new(input, extractor, Vec::new()),
            modules: RootfsModules::default(),
            filesystems: None,
        }
    }

    #[test]
    fn a_finished_extraction_beats_one_that_ran_out_of_time() {
        let best = |mut candidates: Vec<ExtractionResult>| {
            candidates.sort_by_key(|res| rank(res));
            candidates[0].extractor
        };

        assert_eq!(
            best(vec![candidate("binwalk", 9), candidate("unblob", 8)]),
            "binwalk"
        );
        assert_eq!(
            best(vec![candidate("binwalk", 9), candidate("unblob", 9)]),
            "unblob"
        );

        let mut stopped = candidate("binwalk", 9);
        stopped.timed_out = true;
        assert_eq!(best(vec![stopped, candidate("unblob", 8)]), "unblob");

        let mut failed = candidate("unblob", 9);
        failed.manifest.incomplete = vec!["tool exited with code 1".into()];
        assert_eq!(best(vec![failed, candidate("binwalk", 9)]), "binwalk");
    }

    #[test]
    fn default_output_base_strips_single_extension() {
        assert_eq!(
            default_output_base(Path::new("/fw/firmware.bin")),
            PathBuf::from("/fw/firmware")
        );
    }

    #[test]
    fn default_output_base_keeps_inner_dots() {
        // A single trailing extension is stripped; version dots are preserved.
        assert_eq!(
            default_output_base(Path::new("RAX54Sv2-V1.1.4.28.zip")),
            PathBuf::from("RAX54Sv2-V1.1.4.28")
        );
    }

    #[test]
    fn default_output_base_without_extension_is_unchanged() {
        assert_eq!(
            default_output_base(Path::new("/fw/firmware")),
            PathBuf::from("/fw/firmware")
        );
    }

    #[test]
    fn rootfs_archive_path_appends_suffix_without_greedy_strip() {
        // The full version string must survive in the archive name.
        assert_eq!(
            rootfs_archive_path(Path::new("RAX54Sv2-V1.1.4.28")),
            PathBuf::from("RAX54Sv2-V1.1.4.28.rootfs.tar.gz")
        );
    }

    #[test]
    fn rootfs_archive_path_preserves_directory() {
        assert_eq!(
            rootfs_archive_path(Path::new("/out/dir/firmware")),
            PathBuf::from("/out/dir/firmware.rootfs.tar.gz")
        );
    }

    #[test]
    fn secondary_archive_path_inserts_index_before_rootfs_suffix() {
        // Secondary filesystems sit next to the primary, distinguished by index,
        // and (like the primary) must not greedily strip dotted version segments.
        assert_eq!(
            secondary_archive_path(Path::new("/out/dir/firmware"), 1),
            PathBuf::from("/out/dir/firmware.1.rootfs.tar.gz")
        );
        assert_eq!(
            secondary_archive_path(Path::new("RAX54Sv2-V1.1.4.28"), 2),
            PathBuf::from("RAX54Sv2-V1.1.4.28.2.rootfs.tar.gz")
        );
    }

    #[test]
    fn secondary_descriptor_records_relative_archive_name() {
        // The descriptor stored in the primary manifest must be the archive's
        // name relative to the primary (bare basename), not an absolute path,
        // and must preserve dotted version segments.
        let d = secondary_descriptor(Path::new("/out/dir/firmware"), 1);
        assert_eq!(d.index, 1);
        assert_eq!(d.archive, "firmware.1.rootfs.tar.gz");

        let d = secondary_descriptor(Path::new("RAX54Sv2-V1.1.4.28"), 2);
        assert_eq!(d.index, 2);
        assert_eq!(d.archive, "RAX54Sv2-V1.1.4.28.2.rootfs.tar.gz");
    }
}
