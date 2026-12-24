use super::{last_line, ExtractError, Extraction, Extractor, Failure};
use std::path::Path;
use std::process::Command;
use std::{fs, io};

pub struct Binwalk3Extractor;

impl Extractor for Binwalk3Extractor {
    fn name(&self) -> &'static str {
        "binwalkv3"
    }

    fn extract(
        &self,
        in_file: &Path,
        extract_dir: &Path,
        log_file: &Path,
        verbose: bool,
    ) -> Result<Extraction, ExtractError> {
        // binwalk appends to its log, so one from an earlier run would hide that this
        // run wrote none.
        match fs::remove_file(log_file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }

        // TODO: reimplement using binwalk Rust API? Currently a lot of logic in
        //       binwalk 3.1's main.rs I'd need to reimplement...
        let output = Command::new("binwalk")
            .arg("-eM")
            .arg("--log")
            .arg(log_file)
            .arg("-q")
            .arg(in_file)
            .arg("-C")
            .arg(extract_dir)
            .output()
            .map_err(ExtractError::Start)?;

        let complaint = last_line(&String::from_utf8_lossy(&output.stderr));
        self.cmd_output_to_result(output, false, verbose)?;

        // binwalk 3.1.0 as released can exit with 0 before it has looked at the file, or
        // before it has looked at what it extracted. The flake patches that, but another
        // installation may not. It logs every file it is done with, the input first.
        let logged = fs::metadata(log_file).is_ok_and(|log| log.len() > 0);
        let failures = if logged {
            Vec::new()
        } else {
            vec![Failure {
                output_dir: extract_dir.to_path_buf(),
                reason: "binwalk exited before it had finished with the input; try again".into(),
            }]
        };

        // binwalk does not say when a tool it ran failed.
        Ok(Extraction {
            timed_out: false,
            failures,
            complaint,
        })
    }
}
