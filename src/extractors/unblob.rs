use super::{ExtractError, Extraction, Extractor, Failure};
use crate::filesystems::Unpacked;
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct UnblobExtractor;

impl Extractor for UnblobExtractor {
    fn name(&self) -> &'static str {
        "unblob"
    }

    fn extract(
        &self,
        in_file: &Path,
        extract_dir: &Path,
        log_file: &Path,
        verbose: bool,
    ) -> Result<Extraction, ExtractError> {
        let report_file = extract_dir.join("unblob-report.json");

        let output = Command::new("unblob")
            .arg(in_file)
            .arg("-e")
            .arg(extract_dir)
            .arg("--log")
            .arg(log_file)
            .arg("--report")
            .arg(&report_file)
            // unblob renamed --entropy-depth to --randomness-depth in 26.x
            .args(&["--randomness-depth", "1"])
            .output()?;

        self.cmd_output_to_result(output, false, verbose)?;

        // unblob exits with 0 when a command it ran failed; only the report
        // says so.
        let (failures, unpacked) = fs::read(&report_file)
            .map_err(|e| e.to_string())
            .and_then(|json| parse_report(&json, extract_dir).map_err(|e| e.to_string()))
            .unwrap_or_else(|e| {
                eprintln!("fw2tar:   unblob: cannot read its report, so failed commands go unnoticed ({e})");
                Default::default()
            });

        Ok(Extraction {
            timed_out: false,
            failures,
            unpacked,
        })
    }
}

#[derive(Deserialize)]
struct TaskResult {
    task: Task,
    reports: Vec<Report>,
}

#[derive(Deserialize)]
struct Task {
    path: ReportPath,
}

/// The fields used from unblob's reports. A chunk that was extracted has
/// `extraction_reports`; `carve_dir` is set when a file was split into chunks.
#[derive(Deserialize)]
struct Report {
    #[serde(rename = "__typename__")]
    kind: String,
    carve_dir: Option<ReportPath>,
    handler_name: Option<String>,
    start_offset: Option<u64>,
    end_offset: Option<u64>,
    /// Set for a multi-file archive, which is unpacked into `<name>_extract`.
    name: Option<String>,
    #[serde(default)]
    extraction_reports: Vec<ExtractionReport>,
}

#[derive(Deserialize)]
struct ExtractionReport {
    #[serde(rename = "__typename__")]
    kind: String,
    /// Only errors have one. Other reports are about a single path.
    severity: Option<String>,
    command: Option<Lossy>,
    exit_code: Option<i32>,
}

/// unblob writes a byte that is not UTF-8 as a lone surrogate, which serde_json
/// accepts in bytes but not in strings.
struct Lossy(String);
type ReportPath = Lossy;

impl<'de> Deserialize<'de> for Lossy {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Lossy;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a string")
            }

            fn visit_bytes<E>(self, bytes: &[u8]) -> Result<Lossy, E> {
                Ok(Lossy(String::from_utf8_lossy(bytes).into_owned()))
            }
        }
        deserializer.deserialize_bytes(Visitor)
    }
}

/// Every extraction that unblob reports as failed, and everything it unpacked. Paths below `extract_dir`
/// are returned relative to the way the caller spells it.
fn parse_report(
    json: &[u8],
    extract_dir: &Path,
) -> serde_json::Result<(Vec<Failure>, Vec<Unpacked>)> {
    let results: Vec<TaskResult> = serde_json::from_slice(json)?;
    let resolved_dir = extract_dir.canonicalize();
    let mut failures = Vec::new();
    let mut unpacked = Vec::new();

    for TaskResult { task, reports } in results {
        let carve_dir = reports.iter().find_map(|report| report.carve_dir.as_ref());

        for report in &reports {
            let output_dir = match (report.kind.as_str(), carve_dir) {
                ("MultiFileReport", _) => format!(
                    "{}/{}_extract",
                    task.path.0,
                    report.name.as_deref().unwrap_or_default()
                ),
                ("ChunkReport", Some(carve_dir)) => format!(
                    "{}/{}-{}.{}_extract",
                    carve_dir.0,
                    report.start_offset.unwrap_or_default(),
                    report.end_offset.unwrap_or_default(),
                    report.handler_name.as_deref().unwrap_or_default()
                ),
                ("ChunkReport", None) => format!("{}_extract", task.path.0),
                _ => continue,
            };

            // The first file is outside the extraction directory, its output is not.
            let mut output_dir = PathBuf::from(output_dir);
            if let Some(below) = resolved_dir
                .as_ref()
                .ok()
                .and_then(|resolved| output_dir.strip_prefix(resolved).ok())
            {
                output_dir = extract_dir.join(below);
            } else if !output_dir.starts_with(extract_dir) {
                output_dir = extract_dir.join(output_dir.file_name().unwrap_or_default());
            }

            // Only the first file is the firmware; the others are pieces of it.
            let in_firmware = !task.path.0.starts_with(&*extract_dir.to_string_lossy())
                && !resolved_dir
                    .as_ref()
                    .is_ok_and(|dir| Path::new(&task.path.0).starts_with(dir));
            let (start, end) = (report.start_offset, report.end_offset);
            unpacked.push(Unpacked {
                dir: output_dir.clone(),
                format: report.handler_name.clone().unwrap_or_default(),
                offset: start.filter(|_| in_firmware),
                size: end.zip(start).map(|(end, start)| end.saturating_sub(start)),
            });

            for error in &report.extraction_reports {
                if error.severity.is_none() || error.kind == "MaliciousSymlinkRemoved" {
                    continue;
                }
                let handler = report.handler_name.as_deref().unwrap_or("unknown format");
                let program = error
                    .command
                    .as_ref()
                    .and_then(|command| command.0.split_whitespace().next());
                let reason = match (program, error.exit_code) {
                    (Some(program), Some(code)) => {
                        format!("{program} exited with code {code} ({handler})")
                    }
                    _ => format!("{} ({handler})", error.kind),
                };
                failures.push(Failure {
                    output_dir: output_dir.clone(),
                    reason,
                });
            }
        }
    }

    Ok((failures, unpacked))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = r#"[
        {"task": {"path": "/in/fw.bin", "depth": 0}, "subtasks": [], "reports": [
            {"__typename__": "StatReport", "path": "/in/fw.bin", "size": 9},
            {"__typename__": "CarveDirectoryReport", "carve_dir": "/x/fw.bin_extract"},
            {"__typename__": "ChunkReport", "handler_name": "jffs2_new",
             "start_offset": 0, "end_offset": 64, "extraction_reports": [
                {"__typename__": "ExtractCommandFailedReport", "severity": "WARNING",
                 "command": "jefferson -d /x/caf\udce9 in", "exit_code": 1, "stdout": ""}]}
        ]},
        {"task": {"path": "/x/fw.bin_extract/64-99.tar_extract/a\udce9.zip"}, "reports": [
            {"__typename__": "ChunkReport", "handler_name": "zip",
             "start_offset": 0, "end_offset": 9, "extraction_reports": [
                {"__typename__": "MaliciousSymlinkRemoved", "severity": "WARNING"},
                {"__typename__": "PathTraversalProblem", "path": "../x"},
                {"__typename__": "ExtractorTimedOut", "severity": "ERROR"}]}
        ]}
    ]"#;

    #[test]
    fn only_failures_that_affect_the_rootfs_count() {
        let (failures, unpacked) = parse_report(REPORT.as_bytes(), Path::new("/x")).unwrap();
        assert_eq!(failures.len(), 2);
        let first = &unpacked[0];
        assert_eq!(
            (first.format.as_str(), first.offset, first.size),
            ("jffs2_new", Some(0), Some(64))
        );
        assert_eq!(
            first.dir,
            Path::new("/x/fw.bin_extract/0-64.jffs2_new_extract")
        );
        assert_eq!(
            (unpacked[1].format.as_str(), unpacked[1].offset),
            ("zip", None)
        );
        let extraction = Extraction {
            timed_out: false,
            unpacked,
            failures,
        };

        let problems = |rootfs: &str| extraction.problems_with(Path::new(rootfs));
        let jffs2 = "/x/fw.bin_extract/0-64.jffs2_new_extract";
        let expected = ["jefferson exited with code 1 (jffs2_new)"];
        assert_eq!(problems(jffs2), expected);
        assert_eq!(problems(&format!("{jffs2}/rootfs")), expected);
        assert!(problems("/x/fw.bin_extract/64-99.tar_extract").is_empty());
    }

    #[test]
    fn a_file_that_is_one_chunk_is_unpacked_next_to_itself() {
        let json = r#"[{"task": {"path": "/in/fw.bin"}, "reports": [
            {"__typename__": "ChunkReport", "handler_name": "extfs",
             "start_offset": 0, "end_offset": 9, "extraction_reports": [
                {"__typename__": "ExtractorTimedOut", "severity": "ERROR"}]}]}]"#;
        let (failures, _) = parse_report(json.as_bytes(), Path::new("/x")).unwrap();
        assert_eq!(
            failures,
            [Failure {
                output_dir: "/x/fw.bin_extract".into(),
                reason: "ExtractorTimedOut (extfs)".into(),
            }]
        );
    }
}
