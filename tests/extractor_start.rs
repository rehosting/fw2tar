//! Runs the real program with stand-ins for binwalk v2.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// What fw2tar prints when only the programs in `dir` can be found.
fn run(dir: &Path) -> String {
    fs::write(dir.join("fw.bin"), b"firmware").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fw2tar"))
        .env("PATH", dir)
        .env("FW2TAR_LOG", "off")
        .args(["--extractors", "binwalk"])
        .arg(dir.join("fw.bin"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn an_extractor_that_cannot_start_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let said = run(dir);
    assert!(
        said.contains("binwalk failed") && said.contains("could not be started"),
        "{said}"
    );

    script(
        &dir.join("python3"),
        "echo 'python3: No module named binwalk' >&2; exit 1",
    );
    let said = run(dir);
    assert!(
        said.contains("binwalk failed") && said.contains("No module named binwalk"),
        "{said}"
    );

    // The launcher is used first, whatever python3 is.
    script(&dir.join("binwalk2"), "exit 0");
    let said = run(dir);
    assert!(
        !said.contains("failed") && said.contains("no Linux filesystem found"),
        "{said}"
    );
}
