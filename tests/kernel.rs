//! Runs the real program with `--kernel` and a stand-in for binwalk.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const FAKE_PYTHON3: &str = r#"#!/bin/sh
for last; do :; done
[ -n "$NO_ROOTFS" ] && exit
root="$last/_fw.bin.extracted/squashfs-root"
mkdir -p "$root/bin" "$root/etc" "$root/lib/modules/5.10.176" "$root/usr" "$root/var"
for i in 0 1 2 3 4 5 6 7 8 9; do echo x > "$root/bin/$i"; chmod 755 "$root/bin/$i"; done
echo x > "$root/bin/sh"
echo x > "$root/etc/passwd"
"#;

fn kernel() -> Vec<u8> {
    let mut data = vec![0; 600_000];
    data[..4].copy_from_slice(b"\x7fELF");
    data[4..7].copy_from_slice(&[1, 2, 1]);
    data[19] = 8;
    data.extend(b"Linux version 5.10.176 (builder@host) (gcc 11.2.0) #0 SMP\n\0");
    data
}

fn run(dir: &Path, firmware: &[u8], args: &[&str], rootfs: bool) -> Output {
    let python = dir.join("python3");
    fs::write(&python, FAKE_PYTHON3).unwrap();
    fs::set_permissions(&python, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("fw.bin"), firmware).unwrap();
    let path = std::env::var("PATH").unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_fw2tar"));
    if !rootfs {
        command.env("NO_ROOTFS", "1");
    }
    command
        .env("PATH", format!("{}:{path}", dir.display()))
        .args(["--extractors", "binwalk"])
        .args(args)
        .arg(dir.join("fw.bin"))
        .output()
        .unwrap()
}

fn index(archive: &Path) -> serde_json::Value {
    let gzip = flate2::read::GzDecoder::new(fs::File::open(archive).unwrap());
    let mut tar = tar::Archive::new(gzip);
    let first = tar.entries().unwrap().next().unwrap().unwrap();
    assert_eq!(first.path().unwrap(), Path::new("kernel.json"));
    serde_json::from_reader(first).unwrap()
}

#[test]
fn the_kernel_is_an_extra_output_that_is_never_stale() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let archive = dir.join("fw.kernel.tar.gz");
    let status = |output: Output| output.status.code().unwrap();

    // Not without the option.
    assert_eq!(status(run(dir, &kernel(), &[], true)), 0);
    assert!(!archive.exists());

    assert_eq!(status(run(dir, &kernel(), &["--kernel", "--force"], true)), 0);
    let index = index(&archive);
    assert_eq!(index["version"], 1);
    assert_eq!(index["chosen"], "kernel-0");
    assert_eq!(index["kernels"][0]["matches_rootfs"], "yes");
    assert_eq!(index["kernels"][0]["arch"], "mips");
    let manifest = fs::read(dir.join("fw.rootfs.tar.gz.manifest.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
    assert_eq!(index["input_hash"], manifest["input_hash"]);

    // An old one is not overwritten without --force, and does not outlive a run
    // that finds none.
    fs::remove_file(dir.join("fw.rootfs.tar.gz")).unwrap();
    assert_eq!(status(run(dir, b"none", &["--kernel"], true)), 1);
    assert!(archive.exists());
    assert_eq!(status(run(dir, b"none", &["--kernel", "--force"], true)), 0);
    assert!(!archive.exists());
}

#[test]
fn a_kernel_without_a_root_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(dir.path(), &kernel(), &["--kernel"], false);
    assert_eq!(output.status.code(), Some(2));
    let index = index(&dir.path().join("fw.kernel.tar.gz"));
    assert_eq!(index["kernels"][0]["matches_rootfs"], "unknown");
}
