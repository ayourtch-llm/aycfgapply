//! Exit code constants and determination logic.
//!
//! Stage 7: Centralised exit code logic used by main() after the orchestrator
//! finishes (or fails with an error).

use crate::orchestrator::{OrchestratorError, RunSummary};

// ---------------------------------------------------------------------------
// Exit code constants
// ---------------------------------------------------------------------------

/// All devices succeeded or no changes were needed.
pub const EXIT_SUCCESS: i32 = 0;
/// Some succeeded, some failed/skipped.
pub const EXIT_PARTIAL: i32 = 1;
/// All devices failed.
pub const EXIT_TOTAL_FAILURE: i32 = 2;
/// `--stop-on-adhoc-changes` was triggered.
pub const EXIT_ADHOC_ABORT: i32 = 3;
/// Fatal error (branch not found, git error, etc.).
pub const EXIT_FATAL: i32 = 4;

// ---------------------------------------------------------------------------
// Exit code determination
// ---------------------------------------------------------------------------

/// Determine the appropriate exit code from the run summary and any
/// top-level orchestrator error.
///
/// Rules (in priority order):
/// 1. `AdhocChangesDetected` error → EXIT_ADHOC_ABORT (3)
/// 2. `EmptyUniverse` error → EXIT_SUCCESS (0) — nothing to do
/// 3. Any other error → EXIT_FATAL (4)
/// 4. Zero devices in scope (changed + failed == 0) → EXIT_SUCCESS (0)
/// 4. All devices changed, none failed → EXIT_SUCCESS (0)
/// 5. Some changed AND some failed → EXIT_PARTIAL (1)
/// 6. None changed AND all failed → EXIT_TOTAL_FAILURE (2)
/// 7. Skipped devices without failures → EXIT_SUCCESS (0)
pub fn determine_exit_code(summary: &RunSummary, error: Option<&OrchestratorError>) -> i32 {
    // Check error first (highest priority)
    if let Some(err) = error {
        return match err {
            OrchestratorError::AdhocChangesDetected(_) => EXIT_ADHOC_ABORT,
            // EmptyUniverse means filtering yielded nothing — nothing to do, exit 0.
            OrchestratorError::EmptyUniverse => EXIT_SUCCESS,
            _ => EXIT_FATAL,
        };
    }

    let changed = summary.devices_changed.len();
    let failed = summary.devices_failed.len();

    // Skipped is NOT considered a failure for exit code purposes.
    // Zero devices attempted (changed + failed == 0) → success.
    if changed == 0 && failed == 0 {
        return EXIT_SUCCESS;
    }

    // All changed, none failed → success.
    if failed == 0 {
        return EXIT_SUCCESS;
    }

    // None changed, all failed.
    if changed == 0 {
        return EXIT_TOTAL_FAILURE;
    }

    // Mixed: some changed, some failed.
    EXIT_PARTIAL
}

// ---------------------------------------------------------------------------
// Tests (RED-GREEN TDD: written before implementation, then made to pass)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_summary(changed: usize, failed: usize, skipped: usize) -> RunSummary {
        RunSummary {
            devices_changed: (0..changed).map(|i| format!("DEV{i}")).collect(),
            devices_failed: (0..failed)
                .map(|i| (format!("FAIL{i}"), "err".to_string()))
                .collect(),
            devices_skipped: (0..skipped)
                .map(|i| (format!("SKIP{i}"), "reason".to_string()))
                .collect(),
            warnings: vec![],
            cursor_steps_completed: 0,
        }
    }

    // ------------------------------------------------------------------
    // Error-path tests
    // ------------------------------------------------------------------

    #[test]
    fn adhoc_error_gives_exit_3() {
        let summary = make_summary(0, 0, 0);
        let err = OrchestratorError::AdhocChangesDetected(vec!["DEV1".to_string()]);
        assert_eq!(determine_exit_code(&summary, Some(&err)), EXIT_ADHOC_ABORT);
    }

    #[test]
    fn git_error_gives_exit_4() {
        let summary = make_summary(0, 0, 0);
        let err = OrchestratorError::Git(crate::git_ops::GitOpsError::BranchNotFound(
            "missing".to_string(),
        ));
        assert_eq!(determine_exit_code(&summary, Some(&err)), EXIT_FATAL);
    }

    #[test]
    fn other_error_gives_exit_4() {
        let summary = make_summary(0, 0, 0);
        let err = OrchestratorError::Other("something broke".to_string());
        assert_eq!(determine_exit_code(&summary, Some(&err)), EXIT_FATAL);
    }

    #[test]
    fn empty_universe_error_gives_exit_0() {
        // Spec: zero devices after filtering → nothing to do → exit 0.
        let summary = make_summary(0, 0, 0);
        let err = OrchestratorError::EmptyUniverse;
        assert_eq!(determine_exit_code(&summary, Some(&err)), EXIT_SUCCESS);
    }

    // ------------------------------------------------------------------
    // Success-path tests
    // ------------------------------------------------------------------

    #[test]
    fn zero_devices_in_scope_gives_exit_0() {
        let summary = make_summary(0, 0, 0);
        assert_eq!(determine_exit_code(&summary, None), EXIT_SUCCESS);
    }

    #[test]
    fn all_changed_none_failed_gives_exit_0() {
        let summary = make_summary(3, 0, 0);
        assert_eq!(determine_exit_code(&summary, None), EXIT_SUCCESS);
    }

    #[test]
    fn skipped_only_gives_exit_0() {
        let summary = make_summary(0, 0, 5);
        assert_eq!(determine_exit_code(&summary, None), EXIT_SUCCESS);
    }

    #[test]
    fn changed_and_skipped_none_failed_gives_exit_0() {
        let summary = make_summary(2, 0, 3);
        assert_eq!(determine_exit_code(&summary, None), EXIT_SUCCESS);
    }

    // ------------------------------------------------------------------
    // Partial-failure tests
    // ------------------------------------------------------------------

    #[test]
    fn some_changed_some_failed_gives_exit_1() {
        let summary = make_summary(2, 1, 0);
        assert_eq!(determine_exit_code(&summary, None), EXIT_PARTIAL);
    }

    #[test]
    fn some_changed_some_failed_with_skipped_gives_exit_1() {
        let summary = make_summary(2, 1, 3);
        assert_eq!(determine_exit_code(&summary, None), EXIT_PARTIAL);
    }

    // ------------------------------------------------------------------
    // Total-failure tests
    // ------------------------------------------------------------------

    #[test]
    fn none_changed_all_failed_gives_exit_2() {
        let summary = make_summary(0, 3, 0);
        assert_eq!(determine_exit_code(&summary, None), EXIT_TOTAL_FAILURE);
    }

    #[test]
    fn none_changed_all_failed_with_skipped_gives_exit_2() {
        let summary = make_summary(0, 2, 4);
        assert_eq!(determine_exit_code(&summary, None), EXIT_TOTAL_FAILURE);
    }
}
