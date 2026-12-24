use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;

use super::{get_timeout, unpacked_by_binwalk, ExtractError, Extraction, Extractor};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use wait_timeout::ChildExt;

pub struct BinwalkExtractor;

impl Extractor for BinwalkExtractor {
    fn name(&self) -> &'static str {
        "binwalk"
    }

    fn extract(
        &self,
        in_file: &Path,
        extract_dir: &Path,
        log_file: &Path,
        verbose: bool,
    ) -> Result<Extraction, ExtractError> {
        let mut child = Command::new("python3")
            .args(&["-m", "binwalk"])
            .args(&["--run-as=root", "--preserve-symlinks", "-eM"])
            .arg("--log")
            .arg(log_file)
            .arg("-q")
            .arg(in_file)
            .arg("-C")
            .arg(extract_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            // Its own group, so that a timeout also stops the tools it started.
            .process_group(0)
            .spawn()?;

        let timed_out = child.wait_timeout(get_timeout())?.is_none();
        if timed_out {
            killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL).map_err(io::Error::from)?;
        }

        let output = child.wait_with_output()?;

        self.cmd_output_to_result(output, timed_out, verbose)?;

        // binwalk does not say when a tool it ran failed.
        Ok(Extraction {
            timed_out,
            failures: Vec::new(),
            unpacked: unpacked_by_binwalk(extract_dir),
        })
    }
}
