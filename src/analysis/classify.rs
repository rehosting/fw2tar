//! Candidate shape classification for `--merge-secondaries`.

use std::collections::BTreeSet;

use crate::metadata::{CandidateSignals, Classification};

/// Top-level names that mark an overlay-shaped tree (config partitions).
const OVERLAY_TOPS: &[&str] = &["etc", "var", "www", "usr", "overlay", "data"];

/// Top-level names that mark an app/aux filesystem (an /opt or /usr split).
const APP_TOPS: &[&str] = &["bin", "sbin", "lib", "share", "usr", "opt"];

/// Classify one candidate. `largest_files` is the file count of the biggest
/// sibling candidate (same extractor), used for the recovery size cliff.
/// First match wins:
///   1. Recovery: primary-shaped but tiny relative to the real root.
///   2. Overlay: no init, config-heavy, overlay-shaped top level.
///   3. App: no init, no libc, self-contained app-shaped tree.
///   4. Primary otherwise.
pub fn classify(
    signals: &CandidateSignals,
    paths: &BTreeSet<String>,
    largest_files: usize,
) -> Classification {
    // Recovery/initramfs: init-bearing but tiny relative to the real root.
    // The `< largest_files` guard means the biggest candidate is never called
    // recovery — without it, a firmware whose entire rootfs is under the
    // 50-file floor (only synthetic/degenerate images) would misclassify its
    // own primary.
    if signals.has_init
        && signals.files < largest_files
        && signals.files < (largest_files / 10).max(50)
    {
        return Classification::Recovery;
    }

    let tops = top_level_names(paths);
    let frac_in = |allowed: &[&str]| -> bool {
        if tops.is_empty() {
            return false;
        }
        let hits = tops.iter().filter(|t| allowed.contains(&t.as_str())).count();
        hits * 10 >= tops.len() * 8 // >= 80 %
    };

    if !signals.has_init
        && signals.executables * 10 < signals.config_files
        && frac_in(OVERLAY_TOPS)
    {
        return Classification::Overlay;
    }

    if !signals.has_init && !signals.has_libc && (frac_in(APP_TOPS) || tops.len() == 1) {
        return Classification::App;
    }

    Classification::Primary
}

fn top_level_names(paths: &BTreeSet<String>) -> Vec<String> {
    let mut tops = BTreeSet::new();
    for p in paths {
        if let Some(first) = p.trim_start_matches('/').split('/').next() {
            if !first.is_empty() {
                tops.insert(first.to_string());
            }
        }
    }
    tops.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signals(has_init: bool, has_libc: bool, executables: usize, config: usize, files: usize) -> CandidateSignals {
        CandidateSignals {
            has_init,
            has_libc,
            executables,
            unique_executables: 0,
            files,
            size: 0,
            config_files: config,
            key_file_count: 0,
            declared_mounts: Vec::new(),
        }
    }

    fn paths(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn recovery_cliff_at_ten_percent() {
        let full = paths(&["/bin/sh", "/etc/passwd", "/lib/libc.so.0"]);
        // largest=1000: 99 files (<100) is recovery, 100 is not.
        assert_eq!(
            classify(&signals(true, true, 20, 0, 99), &full, 1000),
            Classification::Recovery
        );
        assert_eq!(
            classify(&signals(true, true, 20, 0, 100), &full, 1000),
            Classification::Primary
        );
        // Floor of 50 when the largest is small.
        assert_eq!(
            classify(&signals(true, true, 20, 0, 49), &full, 100),
            Classification::Recovery
        );
    }

    #[test]
    fn largest_candidate_is_never_recovery_even_when_tiny() {
        // A degenerate all-tiny firmware: the biggest candidate equals
        // largest_files, so despite being under the 50-file floor it must
        // classify as primary, not recovery.
        let full = paths(&["/bin/sh", "/etc/passwd", "/lib/libc.so.0"]);
        assert_eq!(
            classify(&signals(true, true, 20, 0, 21), &full, 21),
            Classification::Primary
        );
        // A smaller sibling in the same tiny firmware is still recovery.
        assert_eq!(
            classify(&signals(true, true, 12, 0, 15), &full, 21),
            Classification::Recovery
        );
    }

    #[test]
    fn overlay_is_config_heavy_without_init() {
        let p = paths(&["/etc/config/network", "/etc/passwd", "/var/state"]);
        assert_eq!(
            classify(&signals(false, false, 1, 30, 31), &p, 1000),
            Classification::Overlay
        );
        // Too many executables for its config count -> not overlay; no libc
        // and etc/var shape isn't app-shaped either... etc top-level IS in
        // APP_TOPS? No (etc not in APP_TOPS, var not) -> but single-top rule
        // doesn't apply (two tops) -> Primary.
        assert_eq!(
            classify(&signals(false, false, 10, 30, 40), &p, 1000),
            Classification::Primary
        );
    }

    #[test]
    fn app_shape_detected() {
        let p = paths(&["/bin/tool", "/lib/libfoo.so", "/share/data"]);
        assert_eq!(
            classify(&signals(false, false, 12, 1, 20), &p, 1000),
            Classification::App
        );
        // Same shape but with libc -> Primary-ish, not App.
        assert_eq!(
            classify(&signals(false, true, 12, 1, 20), &p, 1000),
            Classification::Primary
        );
        // A single top-level dir counts as app-shaped regardless of name.
        let single = paths(&["/myapp/bin/tool", "/myapp/lib/libfoo.so"]);
        assert_eq!(
            classify(&signals(false, false, 5, 0, 10), &single, 1000),
            Classification::App
        );
    }
}
