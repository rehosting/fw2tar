use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use thiserror::Error;
use walkdir::WalkDir;

use crate::filesystems::Unpacked;

mod binwalk;
mod binwalk3;
mod unblob;

use {binwalk::BinwalkExtractor, binwalk3::Binwalk3Extractor, unblob::UnblobExtractor};

pub static ALL_EXTRACTORS: &[&dyn Extractor] =
    &[&BinwalkExtractor, &Binwalk3Extractor, &UnblobExtractor];

static TIMEOUT_SECS: AtomicU64 = AtomicU64::new(u64::MAX);

pub fn set_timeout(secs: u64) {
    TIMEOUT_SECS.store(secs, Ordering::Relaxed);
}

fn get_timeout() -> Duration {
    Duration::from_secs(TIMEOUT_SECS.load(Ordering::Relaxed))
}

pub fn all_extractor_names() -> impl Iterator<Item = &'static str> {
    ALL_EXTRACTORS.into_iter().map(|extractor| extractor.name())
}

pub fn get_extractor(name: &str) -> Option<&'static dyn Extractor> {
    for &extractor in ALL_EXTRACTORS {
        if extractor.name() == name {
            return Some(extractor);
        }
    }

    None
}

#[derive(Error, Debug)]
pub enum ExtractError {
    #[error("An I/O error occurred while attempting to extract ({0})")]
    Io(#[from] io::Error),

    #[error("Extraction process was killed with signal {0:?}")]
    Killed(Option<i32>),

    #[error("Extraction process exited with code {0}")]
    Failed(i32),
}

/// What an extractor said about a run that left something to look at.
#[derive(Debug, Default)]
pub struct Extraction {
    /// Stopped by `--timeout`, so anything may be missing.
    pub timed_out: bool,
    pub failures: Vec<Failure>,
    /// Every piece that was unpacked, and what it was.
    pub unpacked: Vec<Unpacked>,
}

/// A step that failed while unpacking into `output_dir`.
#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub output_dir: PathBuf,
    pub reason: String,
}

impl Extraction {
    /// Why the filesystem found at `rootfs` may be incomplete: a timeout,
    /// or a failure of a step that produced it. Failures elsewhere, such as in an archive
    /// inside the rootfs or in another partition, do not affect it.
    pub fn problems_with(&self, rootfs: &Path) -> Vec<String> {
        let timeout = self
            .timed_out
            .then(|| format!("stopped after {} seconds", get_timeout().as_secs()));
        let failures = self
            .failures
            .iter()
            .filter(|failure| rootfs.starts_with(&failure.output_dir))
            .map(|failure| failure.reason.clone());
        timeout.into_iter().chain(failures).collect()
    }
}

/// binwalk names a directory after the format, such as `squashfs-root-1`, and
/// says nothing else. v3 puts it in a directory named after its offset.
fn unpacked_by_binwalk(extract_dir: &Path) -> Vec<Unpacked> {
    let mut unpacked = Vec::new();
    let dirs = WalkDir::new(extract_dir).into_iter();
    for entry in dirs.filter_entry(|e| e.file_type().is_dir()).flatten() {
        let name = entry.file_name().to_string_lossy();
        let Some((format, number)) = name.split_once("-root") else {
            continue;
        };
        let number = number.strip_prefix('-').unwrap_or(number);
        let made_by_binwalk = entry
            .path()
            .strip_prefix(extract_dir)
            .is_ok_and(|p| p.to_string_lossy().contains(".extracted/"));
        if !made_by_binwalk || !number.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // The first layer is directly in the firmware.
        let offset = (entry.depth() == 3)
            .then(|| entry.path().parent()?.file_name()?.to_str())
            .flatten()
            .and_then(|name| u64::from_str_radix(name, 16).ok());
        unpacked.push(Unpacked {
            dir: entry.path().into(),
            format: format.into(),
            offset,
            size: None,
        });
    }
    unpacked
}

pub trait Extractor: Sync {
    fn name(&self) -> &'static str;

    fn extract(
        &self,
        in_file: &Path,
        extract_dir: &Path,
        log_file: &Path,
        verbose: bool,
    ) -> Result<Extraction, ExtractError>;

    fn cmd_output_to_result(&self, output: Output, timed_out: bool, verbose: bool) -> Result<(), ExtractError> {
        if output.status.success() {
            Ok(())
        } else {
            if let Some(code) = output.status.code() {
                log::error!("{} exited with error code {}. Run with --loud to see more output", self.name(), code);

                if verbose {
                    if !output.stdout.is_empty() {
                        if let Ok(stdout_str) = String::from_utf8(output.stdout) {
                            log::error!("{} stdout: {}", self.name(), stdout_str.trim());
                        }
                    }

                    if !output.stderr.is_empty() {
                        if let Ok(stderr_str) = String::from_utf8(output.stderr) {
                            log::error!("{} stderr: {}", self.name(), stderr_str.trim());
                        }
                    }
                }

                Err(ExtractError::Failed(code))
            } else if timed_out {
                Ok(())
            } else {
                Err(ExtractError::Killed(output.status.signal()))
            }
        }
    }
}
