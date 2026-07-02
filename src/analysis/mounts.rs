//! Mount-point inference for `--merge-secondaries`.
//!
//! Where does a secondary filesystem belong inside the primary? Three
//! independent evidence sources, combined into a 0-100 confidence score:
//!   * declared — the firmware's own fstab/inittab/rc mount lines (+60)
//!   * structural — an empty directory in the primary whose name/shape fits
//!     the secondary (+30)
//!   * dangling — references in the primary (symlinks, shebangs) that only
//!     resolve if the secondary is mounted there (+10 each, cap +30)
//!
//! Deterministic: fixed candidate enumeration order and total tie-break.

use std::collections::BTreeSet;

use crate::metadata::Classification;

use super::signals::RawSignals;

/// Minimum confidence to actually merge at the inferred mount point.
pub const MOUNT_CONFIDENCE_THRESHOLD: u32 = 50;

const SCORE_DECLARED: u32 = 60;
const SCORE_STRUCTURAL: u32 = 30;
const SCORE_PER_DANGLING: u32 = 10;
const SCORE_DANGLING_CAP: u32 = 30;
const SCORE_MAX: u32 = 100;

/// Mount points always considered, beyond what the evidence suggests.
const STATIC_MOUNTS: &[&str] = &["/opt", "/usr/local", "/data", "/app", "/overlay"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountScore {
    pub mount: String,
    pub confidence: u32,
    pub evidence: Vec<String>,
}

/// Score every plausible mount point for `secondary` inside `primary`,
/// best first. Overlay-classified secondaries are pinned to `/` (they overlay
/// the root, not a subdirectory) and scored on declared + dangling evidence
/// only.
pub fn score_mounts(
    primary: &RawSignals,
    secondary: &RawSignals,
    classification: Classification,
) -> Vec<MountScore> {
    if classification == Classification::Overlay {
        let mut evidence = Vec::new();
        let mut confidence = 0;
        // Root overlays are justified by their top-level entries slotting
        // into directories the primary already has (subtrees the overlay
        // creates itself are its own business).
        let tops: BTreeSet<String> = secondary
            .paths
            .iter()
            .filter_map(|p| p.trim_start_matches('/').split('/').next())
            .filter(|t| !t.is_empty())
            .map(|t| format!("/{t}"))
            .collect();
        let fitting = tops.iter().filter(|t| primary.paths.contains(*t)).count();
        if !tops.is_empty() && fitting * 10 >= tops.len() * 8 {
            confidence += SCORE_STRUCTURAL;
            evidence.push(format!(
                "overlay shape: {fitting}/{} top-level entries exist in the primary",
                tops.len()
            ));
        }
        confidence += dangling_score("/", primary, secondary, &mut evidence);
        confidence += declared_score("/", primary, secondary, &mut evidence);
        return vec![MountScore {
            mount: "/".into(),
            confidence: confidence.min(SCORE_MAX),
            evidence,
        }];
    }

    let mut candidates: BTreeSet<String> = STATIC_MOUNTS.iter().map(|s| s.to_string()).collect();
    candidates.extend(primary.empty_dirs.iter().cloned());
    for m in &primary.signals.declared_mounts {
        candidates.insert(m.target.clone());
    }
    for m in &secondary.signals.declared_mounts {
        candidates.insert(m.target.clone());
    }
    // Existing /mnt/* dirs in the primary.
    candidates.extend(
        primary
            .paths
            .iter()
            .filter(|p| p.starts_with("/mnt/") && p.matches('/').count() == 2)
            .cloned(),
    );

    let mut scores: Vec<MountScore> = candidates
        .into_iter()
        .filter(|m| m != "/")
        .map(|mount| {
            let mut evidence = Vec::new();
            let mut confidence = 0;
            confidence += declared_score(&mount, primary, secondary, &mut evidence);
            confidence += structural_score(&mount, primary, secondary, &mut evidence);
            confidence += dangling_score(&mount, primary, secondary, &mut evidence);
            MountScore {
                mount,
                confidence: confidence.min(SCORE_MAX),
                evidence,
            }
        })
        .collect();

    // Best first; ties broken toward shallower then lexicographically
    // smaller mounts so results are stable.
    scores.sort_by(|a, b| {
        b.confidence
            .cmp(&a.confidence)
            .then_with(|| a.mount.matches('/').count().cmp(&b.mount.matches('/').count()))
            .then_with(|| a.mount.cmp(&b.mount))
    });
    scores
}

fn declared_score(
    mount: &str,
    primary: &RawSignals,
    secondary: &RawSignals,
    evidence: &mut Vec<String>,
) -> u32 {
    let mut score = 0;
    for (who, raws) in [("primary", primary), ("secondary", secondary)] {
        if let Some(m) = raws
            .signals
            .declared_mounts
            .iter()
            .find(|m| m.target == mount)
        {
            // The mount point must be plausible in the primary: an existing
            // dir or a missing dir whose parent exists.
            if mount_plausible(mount, primary) {
                evidence.push(format!(
                    "{who} {origin}: {source} -> {mount}",
                    origin = m.origin,
                    source = m.source
                ));
                score = SCORE_DECLARED;
            }
        }
    }
    score
}

fn structural_score(
    mount: &str,
    primary: &RawSignals,
    secondary: &RawSignals,
    evidence: &mut Vec<String>,
) -> u32 {
    if !primary.empty_dirs.contains(mount) {
        return 0;
    }
    let tops: BTreeSet<&str> = secondary
        .paths
        .iter()
        .filter_map(|p| p.trim_start_matches('/').split('/').next())
        .filter(|t| !t.is_empty())
        .collect();

    let fs_shaped = ["bin", "lib", "etc", "share", "sbin"]
        .iter()
        .any(|k| tops.contains(k));
    let name_match = tops.len() == 1
        && mount
            .rsplit('/')
            .next()
            .map(|base| tops.contains(base))
            .unwrap_or(false);

    if fs_shaped || name_match {
        evidence.push(format!(
            "structural: {mount} is empty in primary and secondary is {}",
            if name_match { "named to match" } else { "fs-shaped" }
        ));
        SCORE_STRUCTURAL
    } else {
        0
    }
}

fn dangling_score(
    mount: &str,
    primary: &RawSignals,
    secondary: &RawSignals,
    evidence: &mut Vec<String>,
) -> u32 {
    let prefix = if mount == "/" {
        String::new()
    } else {
        mount.to_string()
    };
    let resolved = primary
        .dangling_targets
        .iter()
        .filter(|t| {
            t.strip_prefix(&prefix)
                .filter(|rest| rest.starts_with('/'))
                .map(|rest| secondary.paths.contains(rest))
                .unwrap_or(false)
        })
        .count();
    if resolved == 0 {
        return 0;
    }
    evidence.push(format!(
        "resolves {resolved} dangling reference(s) in the primary"
    ));
    (resolved as u32 * SCORE_PER_DANGLING).min(SCORE_DANGLING_CAP)
}

/// A mount is plausible when it exists in the primary (dir, possibly empty)
/// or its parent directory exists (mount dir created at boot).
fn mount_plausible(mount: &str, primary: &RawSignals) -> bool {
    if primary.paths.contains(mount) {
        return true;
    }
    match parent_of(mount) {
        Some(parent) => parent == "/" || primary.paths.contains(&parent),
        None => false,
    }
}

fn parent_of(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    let idx = trimmed.rfind('/')?;
    Some(if idx == 0 {
        "/".to_string()
    } else {
        trimmed[..idx].to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{CandidateSignals, DeclaredMount};
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    fn raw(paths: &[&str], empty: &[&str], dangling: &[&str], mounts: &[(&str, &str, &str)]) -> RawSignals {
        RawSignals {
            signals: CandidateSignals {
                has_init: false,
                has_libc: false,
                executables: 0,
                unique_executables: 0,
                files: paths.len(),
                size: 0,
                config_files: 0,
                key_file_count: 0,
                declared_mounts: mounts
                    .iter()
                    .map(|(s, t, o)| DeclaredMount {
                        source: s.to_string(),
                        target: t.to_string(),
                        origin: o.to_string(),
                    })
                    .collect(),
            },
            paths: paths.iter().map(|s| s.to_string()).collect(),
            executables: BTreeSet::new(),
            dangling_targets: dangling.iter().map(|s| s.to_string()).collect(),
            empty_dirs: empty.iter().map(|s| s.to_string()).collect(),
            sketch: (paths.len(), 0),
            rel_root: PathBuf::new(),
        }
    }

    #[test]
    fn declared_plus_structural_plus_dangling_wins_confidently() {
        let primary = raw(
            &["/bin/sh", "/etc/fstab", "/opt"],
            &["/opt"],
            &["/opt/bin/tool"],
            &[("/dev/mtdblock5", "/opt", "fstab")],
        );
        let secondary = raw(&["/bin", "/bin/tool", "/lib"], &[], &[], &[]);

        let scores = score_mounts(&primary, &secondary, Classification::App);
        let best = &scores[0];
        assert_eq!(best.mount, "/opt");
        assert_eq!(best.confidence, 100); // 60+30+10, clamped
        assert!(best.confidence >= MOUNT_CONFIDENCE_THRESHOLD);
        assert_eq!(best.evidence.len(), 3);
    }

    #[test]
    fn declared_beats_structural_only() {
        // /data declared but not empty-dir; /app empty but undeclared.
        let primary = raw(
            &["/bin/sh", "/data", "/data/keep", "/app"],
            &["/app"],
            &[],
            &[("/dev/mtdblock6", "/data", "rc")],
        );
        let secondary = raw(&["/bin", "/bin/x"], &[], &[], &[]);

        let scores = score_mounts(&primary, &secondary, Classification::App);
        assert_eq!(scores[0].mount, "/data");
        assert_eq!(scores[0].confidence, 60);
        // structural-only /app is below the merge threshold
        let app = scores.iter().find(|s| s.mount == "/app").unwrap();
        assert_eq!(app.confidence, 30);
        assert!(app.confidence < MOUNT_CONFIDENCE_THRESHOLD);
    }

    #[test]
    fn dangling_references_capped() {
        let primary = raw(
            &["/bin/sh", "/opt"],
            &["/opt"],
            &["/opt/a", "/opt/b", "/opt/c", "/opt/d", "/opt/e"],
            &[],
        );
        let secondary = raw(&["/a", "/b", "/c", "/d", "/e", "/bin"], &[], &[], &[]);

        let scores = score_mounts(&primary, &secondary, Classification::App);
        let opt = scores.iter().find(|s| s.mount == "/opt").unwrap();
        // structural (bin top-level) 30 + dangling capped at 30
        assert_eq!(opt.confidence, 60);
    }

    #[test]
    fn deterministic_tiebreak_prefers_shallower_then_lexicographic() {
        let primary = raw(&["/bin/sh", "/a", "/b"], &["/a", "/b"], &[], &[]);
        let secondary = raw(&["/bin", "/bin/x"], &[], &[], &[]);

        let scores = score_mounts(&primary, &secondary, Classification::App);
        // /a and /b tie at 30; /a first.
        assert_eq!(scores[0].mount, "/a");
        assert_eq!(scores[1].mount, "/b");
        assert_eq!(scores[0].confidence, scores[1].confidence);
    }

    #[test]
    fn overlay_pins_to_root() {
        let primary = raw(&["/etc", "/etc/passwd", "/bin/sh"], &[], &[], &[]);
        let secondary = raw(&["/etc", "/etc/config", "/etc/config/network"], &[], &[], &[]);

        let scores = score_mounts(&primary, &secondary, Classification::Overlay);
        assert_eq!(scores.len(), 1);
        assert_eq!(scores[0].mount, "/");
        // /etc and /etc/config's parents exist in primary or are created by
        // the overlay itself... /etc/config's parent /etc exists; /etc's
        // parent is /. All 3 fit -> structural 30.
        assert_eq!(scores[0].confidence, 30);
    }
}
