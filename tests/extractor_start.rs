//! Runs the real program with stand-ins for binwalk.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// What fw2tar prints when only the programs in `dir` can be found.
fn run(dir: &Path, extractor: &str) -> String {
    fs::write(dir.join("fw.bin"), b"firmware").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fw2tar"))
        .env("PATH", dir)
        .env("FW2TAR_LOG", "off")
        .args(["--extractors", extractor])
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
    let said = run(dir, "binwalk");
    assert!(
        said.contains("binwalk failed") && said.contains("could not be started"),
        "{said}"
    );

    script(
        &dir.join("python3"),
        "echo 'python3: No module named binwalk' >&2; exit 1",
    );
    let said = run(dir, "binwalk");
    assert!(
        said.contains("binwalk failed") && said.contains("No module named binwalk"),
        "{said}"
    );

    // The launcher is used first, whatever python3 is.
    script(&dir.join("binwalk2"), "exit 0");
    let said = run(dir, "binwalk");
    assert!(
        !said.contains("failed") && said.contains("no Linux filesystem found"),
        "{said}"
    );
}

#[test]
fn binwalk3_that_never_looked_at_the_input_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let too_early = "exited before it had finished";

    // The arguments are -eM --log <log> -q <input> -C <directory>.
    script(&dir.join("binwalk"), "echo '[]' > \"$3\"");
    let said = run(dir, "binwalkv3");
    assert!(
        said.contains("no Linux filesystem found") && !said.contains("went wrong"),
        "{said}"
    );

    // The log of the run above is still there and must not count.
    script(&dir.join("binwalk"), "exit 0");
    let said = run(dir, "binwalkv3");
    assert!(said.contains(too_early), "{said}");

    script(
        &dir.join("binwalk"),
        "echo '[]' > \"$3\"; echo 'Failed to execute command sasquatch' >&2",
    );
    let said = run(dir, "binwalkv3");
    assert!(
        said.contains("Failed to execute command sasquatch") && !said.contains(too_early),
        "{said}"
    );
}
