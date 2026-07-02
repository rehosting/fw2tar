use serde::{Deserialize, Serialize};

use crate::archive::RemovedDevice;

/// Current manifest schema version. Bump only on an *incompatible* change;
/// adding new optional fields is forward-compatible because readers ignore
/// unknown keys, so it does not require a bump.
pub const MANIFEST_VERSION: u32 = 1;

/// Identifying information about the input firmware and the invocation that
/// produced the archive. The field names (`file`, `input_hash`,
/// `fw2tar_command`) are part of the on-disk format and are kept stable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metadata {
    pub input_hash: String,
    pub file: String,
    pub fw2tar_command: Vec<String>,
}

/// How a candidate filesystem is shaped, decided by `analysis::classify` under
/// `--merge-secondaries`. Serialized snake_case into the manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    /// A bootable root: init + libc + userland.
    Primary,
    /// Config-heavy tree meant to overlay (parts of) the primary, e.g. a jffs2
    /// `/etc` partition.
    Overlay,
    /// Self-contained application/aux filesystem (an `/opt` or `/usr` split).
    App,
    /// Primary-shaped but tiny relative to the real root (recovery/initramfs).
    Recovery,
}

/// A mount declared by the firmware itself (fstab/inittab/rc scripts), used as
/// evidence for mount-point inference and surfaced in the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredMount {
    /// Mount source as written (e.g. `/dev/mtdblock5`).
    pub source: String,
    /// Mount target path (e.g. `/opt`).
    pub target: String,
    /// Where the declaration was found: `fstab`, `inittab`, or `rc`.
    pub origin: String,
}

/// The serializable per-candidate signal summary recorded in
/// `CandidateReport`. Deliberately free of host paths — a candidate is
/// identified by (extractor, index) only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSignals {
    pub has_init: bool,
    pub has_libc: bool,
    pub executables: usize,
    /// Executables (by relative path) not present in any sibling candidate.
    pub unique_executables: usize,
    pub files: usize,
    pub size: u64,
    pub config_files: usize,
    pub key_file_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declared_mounts: Vec<DeclaredMount>,
}

/// Why each candidate ranked where it did under `--merge-secondaries`: the
/// score, its classification, and the raw signals behind both, so a wrong
/// primary pick is auditable from the manifest alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateReport {
    pub extractor: String,
    /// Candidate index within the extractor; matches
    /// `<base>.<extractor>.<index>.tar.gz`.
    pub index: usize,
    pub score: i64,
    pub classification: Classification,
    /// Set when this candidate was collapsed as a duplicate of the candidate
    /// with the given index (same extractor); it then gets no
    /// `.N.rootfs.tar.gz` copy and is excluded from merging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<usize>,
    pub signals: CandidateSignals,
}

/// A secondary that was merged into the merged artifact, at which mount point,
/// with the evidence that justified it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedSecondary {
    pub index: usize,
    pub mount: String,
    /// Mount-inference score (0-100); merges require >= the threshold.
    pub confidence: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
}

/// A secondary that was NOT merged, and why; `best_guess_mount` is a hint for
/// consumers even though confidence was below threshold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedSecondary {
    pub index: usize,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_guess_mount: Option<String>,
    pub confidence: u32,
}

/// A path present in both the primary and a merged secondary, and which side's
/// entry the merged archive kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collision {
    pub path: String,
    /// Which entry the merged archive kept: `"primary"`, `"secondary"` (an
    /// overlay superseding the primary), or `"earlier_secondary"` (two
    /// secondaries mounting at the same/nested point; the first one written
    /// wins so the archive never carries a duplicate entry).
    pub kept: String,
    pub secondary_index: usize,
}

/// Everything about the merged artifact: which secondaries went in where,
/// which were skipped, and every collision resolution. Recorded on both the
/// primary's and the merged artifact's manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeReport {
    /// Merged archive filename relative to the primary (same directory).
    pub archive: String,
    pub merged: Vec<MergedSecondary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedSecondary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collisions: Vec<Collision>,
}

/// Descriptor for a secondary root-like filesystem kept alongside the primary
/// when `--primary-limit` is raised above 1. Recorded in the *primary's*
/// manifest so a consumer can discover the full set of filesystems a run
/// produced — and reassemble them — from the primary manifest alone, without
/// hardcoding archive filenames per firmware.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondaryFilesystem {
    /// Candidate index (>= 1) assigned during extraction; index 0 is the primary.
    pub index: usize,
    /// Archive filename relative to the primary (same directory), e.g.
    /// `firmware.1.rootfs.tar.gz`.
    pub archive: String,
    /// Inferred mount point within the primary (issue #70). Populated only
    /// under `--merge-secondaries` and only when inference found one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount: Option<String>,
    /// Shape classification, populated only under `--merge-secondaries`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classification: Option<Classification>,
}

/// The versioned side-channel spec that fw2tar tacks onto its output: embedded
/// in the gzip trailer after the tar EOF blocks (see `archive::write_manifest_trailer`)
/// and also written verbatim as a `<archive>.manifest.json` sidecar. The tar
/// payload itself stays a plain, consistently-extractable archive; everything a
/// consumer (e.g. Penguin) needs to know *beyond* the payload lives here.
///
/// The input fields are flattened to the top level so the keys match the legacy
/// trailer layout that `utils/show_metadata.py` and `utils/stitch` rely on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    /// Manifest schema version (`MANIFEST_VERSION`).
    pub version: u32,

    #[serde(flatten)]
    pub input: Metadata,

    /// Name of the extractor whose output was chosen (e.g. "unblob").
    pub extractor: String,

    /// Char/block device nodes stripped from the rootfs. Penguin recreates
    /// these with `mknod` after extraction rather than carrying raw nodes in
    /// the rehosted filesystem, so recording type + major/minor + mode makes
    /// the strip non-lossy.
    pub devices: Vec<RemovedDevice>,

    /// Secondary root-like filesystems this run produced from the *same*
    /// (winning) extractor, populated only on the primary's manifest when
    /// `--primary-limit` is raised above 1. Empty for the common single-rootfs
    /// case, and `skip_serializing_if` keeps it out of the emitted JSON then, so
    /// existing single-filesystem output is byte-identical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secondary_filesystems: Vec<SecondaryFilesystem>,

    /// Per-candidate ranking reports, populated only under
    /// `--merge-secondaries`; omitted otherwise so existing output is
    /// byte-identical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<CandidateReport>,

    /// Merge report for the `<base>.merged.rootfs.tar.gz` artifact, populated
    /// only under `--merge-secondaries` when a merge was attempted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<MergeReport>,
}

impl Manifest {
    pub fn new(input: Metadata, extractor: &str, devices: Vec<RemovedDevice>) -> Self {
        Self {
            version: MANIFEST_VERSION,
            input,
            extractor: extractor.to_string(),
            devices,
            secondary_filesystems: Vec::new(),
            candidates: Vec::new(),
            merge: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> Manifest {
        Manifest::new(
            Metadata {
                input_hash: "abc123".into(),
                file: "firmware.bin".into(),
                fw2tar_command: vec!["fw2tar".into(), "firmware.bin".into()],
            },
            "unblob",
            Vec::new(),
        )
    }

    #[test]
    fn empty_secondary_filesystems_omitted_from_json() {
        // The common single-rootfs case must not gain a new key, so existing
        // consumers and golden output stay byte-identical.
        let json = serde_json::to_string(&sample_manifest()).unwrap();
        assert!(
            !json.contains("secondary_filesystems"),
            "empty secondary list must be omitted, got: {json}"
        );
    }

    #[test]
    fn populated_secondary_filesystems_round_trip() {
        let mut manifest = sample_manifest();
        manifest.secondary_filesystems = vec![
            SecondaryFilesystem {
                index: 1,
                archive: "firmware.1.rootfs.tar.gz".into(),
                mount: None,
                classification: None,
            },
            SecondaryFilesystem {
                index: 2,
                archive: "firmware.2.rootfs.tar.gz".into(),
                mount: None,
                classification: None,
            },
        ];

        let json = serde_json::to_string(&manifest).unwrap();
        assert!(json.contains("secondary_filesystems"));

        let parsed: Manifest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.secondary_filesystems, manifest.secondary_filesystems);
    }

    #[test]
    fn analysis_fields_omitted_by_default() {
        // Unflagged runs must not gain any new manifest keys: candidates,
        // merge, and the per-secondary mount/classification stay out of the
        // emitted JSON so existing output is byte-identical.
        let mut manifest = sample_manifest();
        manifest.secondary_filesystems = vec![SecondaryFilesystem {
            index: 1,
            archive: "firmware.1.rootfs.tar.gz".into(),
            mount: None,
            classification: None,
        }];
        let json = serde_json::to_string(&manifest).unwrap();
        for key in ["candidates", "merge", "mount", "classification"] {
            assert!(!json.contains(key), "unexpected key '{key}' in: {json}");
        }
    }

    #[test]
    fn analysis_fields_round_trip() {
        let mut manifest = sample_manifest();
        manifest.candidates = vec![CandidateReport {
            extractor: "unblob".into(),
            index: 1,
            score: 720,
            classification: Classification::App,
            duplicate_of: None,
            signals: CandidateSignals {
                has_init: false,
                has_libc: false,
                executables: 12,
                unique_executables: 12,
                files: 40,
                size: 1024,
                config_files: 3,
                key_file_count: 2,
                declared_mounts: vec![DeclaredMount {
                    source: "/dev/mtdblock5".into(),
                    target: "/opt".into(),
                    origin: "fstab".into(),
                }],
            },
        }];
        manifest.merge = Some(MergeReport {
            archive: "firmware.merged.rootfs.tar.gz".into(),
            merged: vec![MergedSecondary {
                index: 1,
                mount: "/opt".into(),
                confidence: 90,
                evidence: vec!["fstab: /dev/mtdblock5 -> /opt".into()],
            }],
            skipped: vec![SkippedSecondary {
                index: 2,
                reason: "below confidence threshold".into(),
                best_guess_mount: Some("/data".into()),
                confidence: 30,
            }],
            collisions: vec![Collision {
                path: "./etc/passwd".into(),
                kept: "primary".into(),
                secondary_index: 1,
            }],
        });

        let json = serde_json::to_string(&manifest).unwrap();
        // Classification serializes snake_case.
        assert!(json.contains("\"classification\":\"app\""));
        let parsed: Manifest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.candidates, manifest.candidates);
        assert_eq!(parsed.merge, manifest.merge);
    }

    #[test]
    fn manifest_without_secondary_key_deserializes() {
        // A manifest written before this field existed (no key) must still load,
        // defaulting to an empty list.
        let legacy = r#"{
            "version": 1,
            "input_hash": "abc123",
            "file": "firmware.bin",
            "fw2tar_command": ["fw2tar", "firmware.bin"],
            "extractor": "unblob",
            "devices": []
        }"#;
        let parsed: Manifest = serde_json::from_str(legacy).unwrap();
        assert!(parsed.secondary_filesystems.is_empty());
    }
}
