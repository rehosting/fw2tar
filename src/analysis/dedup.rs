//! Duplicate-candidate collapsing for `--merge-secondaries`.
//!
//! Two ways candidates duplicate each other in practice:
//!   * nesting — an extractor re-finds the same rootfs at a deeper path
//!     (recursive extraction ghosts);
//!   * twins — A/B update partitions carrying (near-)identical filesystems.
//!
//! Candidates are compared by relative-path sets; suspected twins are
//! confirmed with the (path,size) sketch so a same-shape-different-content
//! pair is NOT collapsed.

use super::signals::RawSignals;

/// Path-set containment/Jaccard threshold for duplicates.
pub const DUP_JACCARD: f64 = 0.95;
/// Confirmation threshold on matching (path) overlap for twins whose sketches
/// differ — kept strict so config-diverged A/B pairs still collapse only when
/// their trees really are the same shape and size profile.
pub const TWIN_CONFIRM: f64 = 0.90;

/// For each candidate (in ranking order — index 0 is the primary), return
/// `Some(keeper_index)` when it is a duplicate of an earlier candidate, else
/// `None`. Keeper is always the earlier (higher-ranked) candidate, so with
/// score-sorted input the keeper is the best-scoring member of the cluster.
pub fn dedup(candidates: &[RawSignals]) -> Vec<Option<usize>> {
    let mut duplicate_of: Vec<Option<usize>> = vec![None; candidates.len()];

    for i in 0..candidates.len() {
        if duplicate_of[i].is_some() {
            continue;
        }
        for j in (i + 1)..candidates.len() {
            if duplicate_of[j].is_some() {
                continue;
            }
            if is_duplicate(&candidates[i], &candidates[j]) {
                duplicate_of[j] = Some(i);
            }
        }
    }

    duplicate_of
}

fn is_duplicate(a: &RawSignals, b: &RawSignals) -> bool {
    // Nesting: one candidate's extraction dir contains the other's, and the
    // nested tree is (almost) fully contained in the outer one.
    let nested = b.rel_root.starts_with(&a.rel_root) || a.rel_root.starts_with(&b.rel_root);
    if nested {
        let (small, large) = if a.paths.len() <= b.paths.len() {
            (a, b)
        } else {
            (b, a)
        };
        if small.paths.is_empty() {
            return false;
        }
        let contained = small.paths.intersection(&large.paths).count();
        return contained as f64 / small.paths.len() as f64 >= DUP_JACCARD;
    }

    // Twins: high path-set Jaccard...
    let inter = a.paths.intersection(&b.paths).count();
    let union = a.paths.len() + b.paths.len() - inter;
    if union == 0 {
        return false;
    }
    let jaccard = inter as f64 / union as f64;
    if jaccard < DUP_JACCARD {
        return false;
    }

    // ...confirmed by content profile: identical sketches are exact twins;
    // otherwise require the file-count profiles to be close (A/B images that
    // differ only in a version string still collapse; a same-layout but
    // materially different tree does not).
    if a.sketch == b.sketch {
        return true;
    }
    let (fa, fb) = (a.sketch.0 as f64, b.sketch.0 as f64);
    if fa == 0.0 || fb == 0.0 {
        return false;
    }
    (fa.min(fb) / fa.max(fb)) >= TWIN_CONFIRM && jaccard >= 0.99
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::CandidateSignals;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    fn raw(rel_root: &str, paths: &[&str], sketch: (usize, u64)) -> RawSignals {
        RawSignals {
            signals: CandidateSignals {
                has_init: false,
                has_libc: false,
                executables: 0,
                unique_executables: 0,
                files: sketch.0,
                size: 0,
                config_files: 0,
                key_file_count: 0,
                declared_mounts: Vec::new(),
            },
            paths: paths.iter().map(|s| s.to_string()).collect(),
            executables: BTreeSet::new(),
            dangling_targets: BTreeSet::new(),
            empty_dirs: BTreeSet::new(),
            sketch,
            rel_root: PathBuf::from(rel_root),
        }
    }

    fn many_paths(n: usize, prefix: &str) -> Vec<String> {
        (0..n).map(|i| format!("/{prefix}/f{i}")).collect()
    }

    #[test]
    fn exact_twins_collapse_to_the_earlier_candidate() {
        let paths = many_paths(100, "bin");
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let a = raw("a", &refs, (100, 42));
        let b = raw("b", &refs, (100, 42));

        assert_eq!(dedup(&[a, b]), vec![None, Some(0)]);
    }

    #[test]
    fn jaccard_boundary() {
        // 100 shared paths; extra distinct paths push Jaccard below/above 0.95.
        let shared = many_paths(100, "bin");
        let mut a_paths = shared.clone();
        let mut b_paths = shared.clone();
        // 3 extra each: J = 100/106 ≈ 0.943 < 0.95 -> distinct.
        a_paths.extend(many_paths(3, "onlya"));
        b_paths.extend(many_paths(3, "onlyb"));
        let a = raw("a", &a_paths.iter().map(String::as_str).collect::<Vec<_>>(), (103, 1));
        let b = raw("b", &b_paths.iter().map(String::as_str).collect::<Vec<_>>(), (103, 2));
        assert_eq!(dedup(&[a, b]), vec![None, None]);

        // 1 extra each with equal sketches: J = 100/102 ≈ 0.980 -> duplicate.
        let mut a_paths = shared.clone();
        let mut b_paths = shared.clone();
        a_paths.extend(many_paths(1, "onlya"));
        b_paths.extend(many_paths(1, "onlyb"));
        let a = raw("a", &a_paths.iter().map(String::as_str).collect::<Vec<_>>(), (101, 7));
        let b = raw("b", &b_paths.iter().map(String::as_str).collect::<Vec<_>>(), (101, 7));
        assert_eq!(dedup(&[a, b]), vec![None, Some(0)]);
    }

    #[test]
    fn same_shape_different_content_not_collapsed_below_confirm() {
        // Identical path sets (J = 1.0) but very different file counts in the
        // sketch: fails the twin confirmation.
        let paths = many_paths(100, "bin");
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let a = raw("a", &refs, (100, 1));
        let b = raw("b", &refs, (60, 2)); // 0.6 < TWIN_CONFIRM

        assert_eq!(dedup(&[a, b]), vec![None, None]);
    }

    #[test]
    fn nested_candidate_collapses_into_outer() {
        let outer_paths = many_paths(200, "rootfs");
        let inner_paths: Vec<String> = outer_paths[..150].to_vec();
        let outer = raw(
            "x/extract",
            &outer_paths.iter().map(String::as_str).collect::<Vec<_>>(),
            (200, 1),
        );
        let inner = raw(
            "x/extract/deeper/rootfs",
            &inner_paths.iter().map(String::as_str).collect::<Vec<_>>(),
            (150, 2),
        );

        assert_eq!(dedup(&[outer, inner]), vec![None, Some(0)]);
    }

    #[test]
    fn chains_collapse_to_the_single_best_keeper() {
        let paths = many_paths(100, "bin");
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let a = raw("a", &refs, (100, 9));
        let b = raw("b", &refs, (100, 9));
        let c = raw("c", &refs, (100, 9));

        assert_eq!(dedup(&[a, b, c]), vec![None, Some(0), Some(0)]);
    }
}
