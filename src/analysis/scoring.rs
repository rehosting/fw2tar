//! Weighted, explainable primary scoring for `--merge-secondaries`.
//!
//! Replaces (under the flag only) the legacy lexicographic
//! `(executables, size, key_file_count)` ranking with an integer score whose
//! per-signal contributions are reconstructable from the manifest's
//! `CandidateSignals`. Pure: both `extract_and_process` (ranking) and
//! `lib.rs` (manifest reporting) call the same function and must agree.

use crate::metadata::{CandidateSignals, Classification};

pub const W_INIT: i64 = 400;
pub const W_LIBC: i64 = 300;
pub const W_KEY_FILE: i64 = 20;
pub const CAP_UNIQUE_EXEC: i64 = 200;
pub const CAP_EXEC: i64 = 100;
pub const PENALTY_RECOVERY: i64 = 500;
pub const PENALTY_NON_PRIMARY: i64 = 200;

pub fn score(signals: &CandidateSignals, classification: Classification) -> i64 {
    let mut s = 0i64;
    if signals.has_init {
        s += W_INIT;
    }
    if signals.has_libc {
        s += W_LIBC;
    }
    s += W_KEY_FILE * signals.key_file_count as i64;
    s += (signals.unique_executables as i64).min(CAP_UNIQUE_EXEC);
    s += (signals.executables as i64).min(CAP_EXEC);
    s -= match classification {
        Classification::Recovery => PENALTY_RECOVERY,
        Classification::Overlay | Classification::App => PENALTY_NON_PRIMARY,
        Classification::Primary => 0,
    };
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signals(
        has_init: bool,
        has_libc: bool,
        executables: usize,
        unique: usize,
        key: usize,
    ) -> CandidateSignals {
        CandidateSignals {
            has_init,
            has_libc,
            executables,
            unique_executables: unique,
            files: 0,
            size: 0,
            config_files: 0,
            key_file_count: key,
            declared_mounts: Vec::new(),
        }
    }

    #[test]
    fn init_and_libc_dominate_raw_executable_count() {
        // A real root with init+libc but fewer executables must outrank a
        // busybox-stuffed recovery image with many executables.
        let root = score(&signals(true, true, 50, 50, 7), Classification::Primary);
        let recovery = score(&signals(true, false, 300, 0, 5), Classification::Recovery);
        assert!(root > recovery, "{root} vs {recovery}");
    }

    #[test]
    fn executable_contributions_are_capped() {
        let a = score(&signals(false, false, 100, 200, 0), Classification::Primary);
        let b = score(&signals(false, false, 10_000, 10_000, 0), Classification::Primary);
        assert_eq!(a, b, "caps must bound runaway counts");
        assert_eq!(a, CAP_UNIQUE_EXEC + CAP_EXEC);
    }

    #[test]
    fn unique_executables_break_duplicate_ties() {
        // Two same-shaped candidates; the one whose executables are unique
        // (not shared with siblings) wins.
        let shared = score(&signals(true, true, 80, 0, 7), Classification::Primary);
        let unique = score(&signals(true, true, 80, 80, 7), Classification::Primary);
        assert!(unique > shared);
    }
}
