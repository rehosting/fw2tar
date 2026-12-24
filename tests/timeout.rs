//! Runs the real program with a stand-in for binwalk that unpacks a root
//! filesystem and then hangs, in a tool of its own.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const FAKE_PYTHON3: &str = r#"#!/bin/sh
for last; do :; done
root="$last/_fw.bin.extracted/squashfs-root"
mkdir -p "$root/bin" "$root/etc" "$root/lib" "$root/usr" "$root/var"
for i in 0 1 2 3 4 5 6 7 8 9; do echo x > "$root/bin/$i"; chmod 755 "$root/bin/$i"; done
echo x > "$root/bin/sh"
echo x > "$root/etc/passwd"
sh -c 'sleep 60; :'
"#;

fn run(dir: &std::path::Path, timeout: &str) -> Output {
    let python = dir.join("python3");
    fs::write(&python, FAKE_PYTHON3).unwrap();
    fs::set_permissions(&python, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("fw.bin"), b"firmware").unwrap();
    let path = std::env::var("PATH").unwrap();

    Command::new(env!("CARGO_BIN_EXE_fw2tar"))
        .env("PATH", format!("{}:{path}", dir.display()))
        .args(["--extractors", "binwalk", "--timeout", timeout])
        .arg(dir.join("fw.bin"))
        .output()
        .unwrap()
}

#[test]
fn an_archive_cut_short_by_the_timeout_is_not_a_success() {
    let dir = tempfile::tempdir().unwrap();
    let start = Instant::now();
    let output = run(dir.path(), "1");

    // The tool binwalk started is stopped too, or this would take a minute.
    assert!(start.elapsed() < Duration::from_secs(30));
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("higher --timeout"));

    let manifest = fs::read(dir.path().join("fw.rootfs.tar.gz.manifest.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
    assert_eq!(manifest["incomplete"][0], "stopped after 1 seconds");
}
