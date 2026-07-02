//! Tar-level union of a primary rootfs archive with mount-inferred
//! secondaries, producing the `--merge-secondaries` artifact
//! `<base>.merged.rootfs.tar.gz`.
//!
//! Operates purely on the already-written candidate `.tar.gz` archives:
//! fakeroot-resolved ownership/modes are frozen in their headers, so the
//! merged archive is a deterministic function of its inputs — no filesystem
//! re-walk, no fakeroot dependency. Entry order is primary-original-order,
//! then each secondary (ascending index) re-rooted under its mount.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::Path;

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;

use crate::archive::write_manifest_trailer;
use crate::metadata::{Collision, Manifest, MergeReport};

const FIXED_TIMESTAMP: u64 = 1546318800; // matches archive::FIXED_TIMESTAMP

/// One secondary to merge: its candidate archive, its index (for the
/// manifest), where it mounts, and whether it overlays (collision-wins).
#[derive(Debug, Clone)]
pub struct MergeInput {
    pub archive: std::path::PathBuf,
    pub index: usize,
    pub mount: String,
    pub overlay: bool,
}

/// Union `primary_archive` with `secondaries` into `out_path`, embedding
/// `manifest` (with `merge.collisions` filled in) as the gzip trailer.
/// Returns the completed manifest so the caller can emit the sidecar and
/// mirror the report onto the primary's manifest.
///
/// Collision policy: on a path present in both, the primary's entry is kept
/// unless the secondary is an overlay; directories always keep the primary's
/// header. Every collision is recorded.
pub fn write_merged(
    primary_archive: &Path,
    secondaries: &[MergeInput],
    out_path: &Path,
    mut manifest: Manifest,
    mut report: MergeReport,
) -> io::Result<Manifest> {
    // Pass 1: entry name sets. `true` marks a directory entry.
    let primary_paths = list_entries(primary_archive, "/")?;
    let mut collisions: Vec<Collision> = Vec::new();
    // Paths (normalized) to drop from the primary / from each secondary.
    let mut skip_primary: BTreeSet<String> = BTreeSet::new();
    let mut skip_secondary: Vec<BTreeSet<String>> = Vec::with_capacity(secondaries.len());
    // Non-directory paths already claimed by the primary or an earlier
    // secondary, so a later secondary mounting at the same or a nested point
    // never emits a duplicate tar entry (a real case: two /bootfs partitions).
    // Directories are tracked separately: a dir may legitimately be shared,
    // and the first writer's header stands.
    let mut claimed_files: BTreeSet<String> = primary_paths
        .iter()
        .filter(|(_, is_dir)| !**is_dir)
        .map(|(p, _)| p.clone())
        .collect();
    let mut claimed_dirs: BTreeSet<String> = primary_paths
        .iter()
        .filter(|(_, is_dir)| **is_dir)
        .map(|(p, _)| p.clone())
        .collect();

    for sec in secondaries {
        let sec_paths = list_entries(&sec.archive, &sec.mount)?;
        let mut skips = BTreeSet::new();
        for (path, sec_is_dir) in &sec_paths {
            if *sec_is_dir {
                // Directory: keep the first header seen (primary or an earlier
                // secondary), drop later duplicates. Not a reportable collision.
                if !claimed_dirs.insert(path.clone()) {
                    skips.insert(path.clone());
                }
                continue;
            }
            // File/symlink. Resolve against the primary first (the reportable,
            // policy-driven collision), then against earlier secondaries (a
            // dedup to keep the archive well-formed).
            if let Some(&prim_is_dir) = primary_paths.get(path) {
                let secondary_wins = sec.overlay && !prim_is_dir;
                if secondary_wins {
                    skip_primary.insert(path.clone());
                    claimed_files.insert(path.clone());
                } else {
                    skips.insert(path.clone());
                }
                collisions.push(Collision {
                    path: path.clone(),
                    kept: if secondary_wins {
                        "secondary".into()
                    } else {
                        "primary".into()
                    },
                    secondary_index: sec.index,
                });
            } else if !claimed_files.insert(path.clone()) {
                // Already provided by an earlier secondary: first mount wins.
                skips.insert(path.clone());
                collisions.push(Collision {
                    path: path.clone(),
                    kept: "earlier_secondary".into(),
                    secondary_index: sec.index,
                });
            }
        }
        skip_secondary.push(skips);
    }

    collisions.sort_by(|a, b| (&a.path, a.secondary_index).cmp(&(&b.path, b.secondary_index)));
    report.collisions = collisions;
    report.archive = out_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    manifest.merge = Some(report);

    // Pass 2: write.
    let out = File::create(out_path)?;
    let encoder = GzEncoder::new(out, Compression::default());
    let mut builder = tar::Builder::new(encoder);

    copy_entries(primary_archive, "/", &skip_primary, true, &mut builder)?;

    for (sec, skips) in secondaries.iter().zip(&skip_secondary) {
        // Synthesize the mount directory chain when the primary doesn't
        // already carry it (mounts onto dirs created at boot).
        for dir in mount_chain(&sec.mount) {
            if !primary_paths.contains_key(&dir)
                && !skips.contains(&dir)
                && !secondaries
                    .iter()
                    .take_while(|s| s.index < sec.index)
                    .any(|s| mount_chain(&s.mount).contains(&dir))
            {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(0o755);
                header.set_uid(0);
                header.set_gid(0);
                header.set_size(0);
                header.set_mtime(FIXED_TIMESTAMP);
                header.set_cksum();
                builder.append_data(
                    &mut header,
                    format!(".{dir}/"),
                    Cursor::new(Vec::new()),
                )?;
            }
        }
        copy_entries(&sec.archive, &sec.mount, skips, false, &mut builder)?;
    }

    builder.finish()?;
    let mut encoder = builder.into_inner()?;
    write_manifest_trailer(&mut encoder, &manifest)?;
    encoder.finish()?;

    Ok(manifest)
}

/// Normalized entry paths (leading `/`, no trailing slash, re-rooted at
/// `mount`) mapped to is-directory. The archive's own `./` root maps to the
/// mount itself and is excluded.
fn list_entries(archive: &Path, mount: &str) -> io::Result<BTreeMap<String, bool>> {
    let mut out = BTreeMap::new();
    let mut tar = open_archive(archive)?;
    for entry in tar.entries()? {
        let entry = entry?;
        let raw = entry.path()?.to_string_lossy().into_owned();
        if let Some(normalized) = normalize(&raw, mount) {
            out.insert(normalized, entry.header().entry_type().is_dir());
        }
    }
    Ok(out)
}

/// Stream entries of `archive` into `builder`, re-rooted at `mount`, dropping
/// normalized paths in `skip`. `keep_root` controls whether the archive's own
/// `./` entry is copied (true for the primary only).
fn copy_entries<W: io::Write>(
    archive: &Path,
    mount: &str,
    skip: &BTreeSet<String>,
    keep_root: bool,
    builder: &mut tar::Builder<W>,
) -> io::Result<()> {
    let mut tar = open_archive(archive)?;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let raw = entry.path()?.to_string_lossy().into_owned();

        let Some(normalized) = normalize(&raw, mount) else {
            // The `./` root entry.
            if keep_root {
                let mut header = entry.header().clone();
                let mut data = Vec::new();
                entry.read_to_end(&mut data)?;
                builder.append_data(&mut header, "./", Cursor::new(data))?;
            }
            continue;
        };
        if skip.contains(&normalized) {
            continue;
        }

        let is_dir = entry.header().entry_type().is_dir();
        let out_path = if is_dir {
            format!(".{normalized}/")
        } else {
            format!(".{normalized}")
        };

        let mut header = entry.header().clone();
        if let Some(link) = entry.link_name()? {
            builder.append_link(&mut header, out_path, link)?;
        } else {
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            builder.append_data(&mut header, out_path, Cursor::new(data))?;
        }
    }
    Ok(())
}

fn open_archive(path: &Path) -> io::Result<tar::Archive<GzDecoder<File>>> {
    // A plain (non-multi) GzDecoder suffices: the tar reader stops at the
    // tar EOF blocks, so the manifest trailer — whether in the same gzip
    // member or an appended one — is never reached.
    Ok(tar::Archive::new(GzDecoder::new(File::open(path)?)))
}

/// `./bin/sh` at mount `/opt` -> `/opt/bin/sh`; trailing slashes dropped;
/// the archive root (`./`) returns None.
fn normalize(raw: &str, mount: &str) -> Option<String> {
    let rel = raw
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/');
    if rel.is_empty() {
        return None;
    }
    if mount == "/" {
        Some(format!("/{rel}"))
    } else {
        Some(format!("{}/{rel}", mount.trim_end_matches('/')))
    }
}

/// All ancestor dirs of a mount point, shallowest first: `/a/b` -> [`/a`, `/a/b`].
fn mount_chain(mount: &str) -> Vec<String> {
    if mount == "/" {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut acc = String::new();
    for part in mount.trim_matches('/').split('/') {
        acc.push('/');
        acc.push_str(part);
        out.push(acc.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{Metadata, MergedSecondary};
    use flate2::read::MultiGzDecoder;
    use std::io::Write;
    use tempfile::TempDir;

    enum E<'a> {
        Dir(&'a str, u32),
        File(&'a str, u32, &'a [u8]),
        Link(&'a str, &'a str),
    }

    fn make_archive(path: &Path, entries: &[E]) {
        let f = File::create(path).unwrap();
        let enc = GzEncoder::new(f, Compression::default());
        let mut b = tar::Builder::new(enc);
        // Root entry, as tar_fs emits.
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        h.set_mtime(FIXED_TIMESTAMP);
        h.set_cksum();
        b.append_data(&mut h, "./", Cursor::new(Vec::new())).unwrap();
        for e in entries {
            let mut h = tar::Header::new_gnu();
            h.set_mtime(FIXED_TIMESTAMP);
            match e {
                E::Dir(p, mode) => {
                    h.set_entry_type(tar::EntryType::Directory);
                    h.set_mode(*mode);
                    h.set_size(0);
                    h.set_cksum();
                    b.append_data(&mut h, format!("./{p}/"), Cursor::new(Vec::new()))
                        .unwrap();
                }
                E::File(p, mode, data) => {
                    h.set_mode(*mode);
                    h.set_size(data.len() as u64);
                    h.set_cksum();
                    b.append_data(&mut h, format!("./{p}"), Cursor::new(data.to_vec()))
                        .unwrap();
                }
                E::Link(p, target) => {
                    h.set_entry_type(tar::EntryType::Symlink);
                    h.set_mode(0o777);
                    h.set_size(0);
                    h.set_cksum();
                    b.append_link(&mut h, format!("./{p}"), target).unwrap();
                }
            }
        }
        b.finish().unwrap();
        let mut enc = b.into_inner().unwrap();
        // Trailer, as real candidate archives carry.
        write_manifest_trailer(&mut enc, &base_manifest()).unwrap();
        enc.finish().unwrap();
    }

    fn base_manifest() -> Manifest {
        Manifest::new(
            Metadata {
                input_hash: "x".into(),
                file: "fw.bin".into(),
                fw2tar_command: vec!["fw2tar".into()],
            },
            "unblob",
            Vec::new(),
        )
    }

    fn entry_list(path: &Path) -> Vec<(String, String, u32)> {
        let mut tar = tar::Archive::new(GzDecoder::new(File::open(path).unwrap()));
        tar.entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let p = e.path().unwrap().to_string_lossy().into_owned();
                let kind = format!("{:?}", e.header().entry_type());
                let mode = e.header().mode().unwrap();
                (p, kind, mode)
            })
            .collect()
    }

    fn report_for(indices: &[(usize, &str)]) -> MergeReport {
        MergeReport {
            archive: String::new(),
            merged: indices
                .iter()
                .map(|(i, m)| MergedSecondary {
                    index: *i,
                    mount: m.to_string(),
                    confidence: 90,
                    evidence: vec![],
                })
                .collect(),
            skipped: vec![],
            collisions: vec![],
        }
    }

    #[test]
    fn secondary_rerooted_under_mount_with_synthesized_dir() {
        let tmp = TempDir::new().unwrap();
        let prim = tmp.path().join("p.tar.gz");
        let sec = tmp.path().join("s.tar.gz");
        let out = tmp.path().join("m.tar.gz");
        make_archive(
            &prim,
            &[E::Dir("bin", 0o755), E::File("bin/sh", 0o755, b"sh")],
        );
        make_archive(
            &sec,
            &[
                E::Dir("bin", 0o777),
                E::File("bin/tool", 0o700, b"tool"),
                E::Link("bin/alias", "tool"),
            ],
        );

        let manifest = write_merged(
            &prim,
            &[MergeInput {
                archive: sec,
                index: 1,
                mount: "/opt".into(),
                overlay: false,
            }],
            &out,
            base_manifest(),
            report_for(&[(1, "/opt")]),
        )
        .unwrap();

        let entries = entry_list(&out);
        let paths: Vec<&str> = entries.iter().map(|(p, _, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "./",
                "./bin/",
                "./bin/sh",
                "./opt/",       // synthesized: primary lacks /opt
                "./opt/bin/",
                "./opt/bin/tool",
                "./opt/bin/alias",
            ]
        );
        // Header fidelity: modes preserved, synthesized dir is 0755.
        assert!(entries.contains(&("./opt/bin/tool".into(), "Regular".into(), 0o700)));
        assert!(entries.contains(&("./opt/".into(), "Directory".into(), 0o755)));
        assert!(entries.contains(&("./opt/bin/".into(), "Directory".into(), 0o777)));
        let report = manifest.merge.unwrap();
        assert!(report.collisions.is_empty());
        assert_eq!(report.archive, "m.tar.gz");
    }

    #[test]
    fn collision_primary_wins_unless_overlay() {
        let tmp = TempDir::new().unwrap();
        let prim = tmp.path().join("p.tar.gz");
        let sec = tmp.path().join("s.tar.gz");
        make_archive(
            &prim,
            &[
                E::Dir("etc", 0o755),
                E::File("etc/passwd", 0o644, b"factory"),
            ],
        );
        make_archive(
            &sec,
            &[E::Dir("etc", 0o700), E::File("etc/passwd", 0o600, b"device")],
        );

        // Non-overlay: primary wins.
        let out = tmp.path().join("m1.tar.gz");
        let manifest = write_merged(
            &prim,
            &[MergeInput {
                archive: sec.clone(),
                index: 1,
                mount: "/".into(),
                overlay: false,
            }],
            &out,
            base_manifest(),
            report_for(&[(1, "/")]),
        )
        .unwrap();
        let entries = entry_list(&out);
        assert!(entries.contains(&("./etc/passwd".into(), "Regular".into(), 0o644)));
        assert_eq!(entries.iter().filter(|(p, _, _)| p == "./etc/passwd").count(), 1);
        // Same-dir on both sides keeps primary header and is not a collision.
        assert!(entries.contains(&("./etc/".into(), "Directory".into(), 0o755)));
        let report = manifest.merge.unwrap();
        assert_eq!(report.collisions.len(), 1);
        assert_eq!(report.collisions[0].kept, "primary");

        // Overlay: secondary wins.
        let out2 = tmp.path().join("m2.tar.gz");
        let manifest = write_merged(
            &prim,
            &[MergeInput {
                archive: sec,
                index: 1,
                mount: "/".into(),
                overlay: true,
            }],
            &out2,
            base_manifest(),
            report_for(&[(1, "/")]),
        )
        .unwrap();
        let entries = entry_list(&out2);
        let passwd: Vec<_> = entries
            .iter()
            .filter(|(p, _, _)| p == "./etc/passwd")
            .collect();
        assert_eq!(passwd.len(), 1);
        assert_eq!(passwd[0].2, 0o600, "overlay's file must win");
        let report = manifest.merge.unwrap();
        assert_eq!(report.collisions[0].kept, "secondary");
    }

    #[test]
    fn two_secondaries_at_same_mount_never_duplicate_entries() {
        // A real case (RAX54S): two candidate filesystems both inferred to
        // /bootfs. The merged archive must stay well-formed — each path
        // emitted once, first mount wins, the clash recorded.
        let tmp = TempDir::new().unwrap();
        let prim = tmp.path().join("p.tar.gz");
        let a = tmp.path().join("a.tar.gz");
        let b = tmp.path().join("b.tar.gz");
        let out = tmp.path().join("m.tar.gz");
        make_archive(&prim, &[E::File("bin/sh", 0o755, b"sh")]);
        make_archive(
            &a,
            &[E::Dir("lib", 0o755), E::File("lib/libc.so", 0o755, b"A")],
        );
        make_archive(
            &b,
            &[
                E::Dir("lib", 0o755),
                E::File("lib/libc.so", 0o755, b"B"), // same path as A
                E::File("lib/extra.so", 0o755, b"B2"), // unique to B
            ],
        );

        write_merged(
            &prim,
            &[
                MergeInput { archive: a, index: 1, mount: "/bootfs".into(), overlay: false },
                MergeInput { archive: b, index: 2, mount: "/bootfs".into(), overlay: false },
            ],
            &out,
            base_manifest(),
            report_for(&[(1, "/bootfs"), (2, "/bootfs")]),
        )
        .unwrap();

        let entries = entry_list(&out);
        let paths: Vec<&str> = entries.iter().map(|(p, _, _)| p.as_str()).collect();
        // No duplicates anywhere.
        let mut sorted = paths.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), paths.len(), "duplicate entries: {paths:?}");
        // First mount (A) wins the clash; B's unique file still lands.
        let libc: Vec<_> = entries.iter().filter(|(p, _, _)| p == "./bootfs/lib/libc.so").collect();
        assert_eq!(libc.len(), 1);
        assert!(paths.contains(&"./bootfs/lib/extra.so"));
        // ./bootfs/lib/ appears once despite both secondaries carrying it.
        assert_eq!(paths.iter().filter(|p| **p == "./bootfs/lib/").count(), 1);
    }

    #[test]
    fn merged_trailer_carries_the_merge_report() {
        let tmp = TempDir::new().unwrap();
        let prim = tmp.path().join("p.tar.gz");
        let sec = tmp.path().join("s.tar.gz");
        let out = tmp.path().join("m.tar.gz");
        make_archive(&prim, &[E::File("bin/sh", 0o755, b"sh")]);
        make_archive(&sec, &[E::File("bin/tool", 0o755, b"t")]);

        write_merged(
            &prim,
            &[MergeInput {
                archive: sec,
                index: 1,
                mount: "/opt".into(),
                overlay: false,
            }],
            &out,
            base_manifest(),
            report_for(&[(1, "/opt")]),
        )
        .unwrap();

        let mut decompressed = Vec::new();
        MultiGzDecoder::new(File::open(&out).unwrap())
            .read_to_end(&mut decompressed)
            .unwrap();
        let parsed = crate::archive::parse_manifest_trailer(&decompressed).unwrap();
        let report = parsed.merge.expect("merge report in trailer");
        assert_eq!(report.merged[0].mount, "/opt");
        assert_eq!(report.archive, "m.tar.gz");
    }
}
