use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use walkdir::{DirEntry, WalkDir};

use crate::archive::is_extraction_artifact;

const EXECUTABLE_MASK: u32 = libc::S_IXUSR | libc::S_IXGRP | libc::S_IXOTH;

#[derive(Debug, Clone)]
pub struct ExecutableInfo {
    pub total_size: u64,
    pub total_files: usize,
    pub total_executables: usize,
}

pub fn get_dir_executable_info(dir: &Path) -> ExecutableInfo {
    let mut total_size = 0;
    let mut total_files = 0;
    let mut total_executables = 0;

    let ignore_extraction_artifacts = |entry: &DirEntry| {
        if entry.path() == dir {
            return true;
        }

        !is_extraction_artifact(dir, entry.path(), entry.file_type().is_dir())
    };

    for entry in WalkDir::new(dir)
        .into_iter()
        .filter_entry(ignore_extraction_artifacts)
    {
        let Ok(entry) = entry else { continue };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };

        if metadata.is_file() {
            total_files += 1;

            if metadata.permissions().mode() & EXECUTABLE_MASK != 0 {
                total_executables += 1;
            }

            total_size += metadata.len();
        }
    }

    log::info!("{dir:?}: {total_size}, {total_files}, {total_executables}");

    ExecutableInfo {
        total_size,
        total_files,
        total_executables,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn counts_the_files_the_archive_will_have() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("a.gz_extract")).unwrap();
        for file in ["a.gz", "a.gz_extract/inner", "cab_extract"] {
            fs::write(root.path().join(file), b"x").unwrap();
        }

        assert_eq!(get_dir_executable_info(root.path()).total_files, 2);
    }
}
