//! Summary reporting for aycfgapply runs.
//!
//! Stage 7: Formats the RunSummary into a human-readable string that is
//! printed to stdout at the end of every run.

use crate::orchestrator::RunSummary;

/// Format a `RunSummary` into the canonical aycfgapply summary text.
///
/// Format:
/// ```text
/// === aycfgapply summary ===
/// Devices changed: N
///   SER1, SER2, ...
/// Devices skipped: N
///   SER1 (reason)
///   SER2 (reason)
/// Devices failed: N
///   SER1 (reason)
/// Warnings: N
///   warning text
/// Cursor steps completed: N
/// ```
///
/// If a category is empty, the count line is still printed (with 0) but the
/// detail lines are omitted.
pub fn format_summary(summary: &RunSummary) -> String {
    let mut out = String::new();

    out.push_str("=== aycfgapply summary ===\n");

    // Devices changed
    let changed_count = summary.devices_changed.len();
    out.push_str(&format!("Devices changed: {changed_count}\n"));
    if !summary.devices_changed.is_empty() {
        // List on a single indented line, comma-separated
        out.push_str("  ");
        out.push_str(&summary.devices_changed.join(", "));
        out.push('\n');
    }

    // Devices skipped
    let skipped_count = summary.devices_skipped.len();
    out.push_str(&format!("Devices skipped: {skipped_count}\n"));
    for (serial, reason) in &summary.devices_skipped {
        out.push_str(&format!("  {serial} ({reason})\n"));
    }

    // Devices failed
    let failed_count = summary.devices_failed.len();
    out.push_str(&format!("Devices failed: {failed_count}\n"));
    for (serial, reason) in &summary.devices_failed {
        out.push_str(&format!("  {serial} ({reason})\n"));
    }

    // Warnings
    let warn_count = summary.warnings.len();
    out.push_str(&format!("Warnings: {warn_count}\n"));
    for warning in &summary.warnings {
        out.push_str(&format!("  {warning}\n"));
    }

    // Cursor steps
    out.push_str(&format!(
        "Cursor steps completed: {}\n",
        summary.cursor_steps_completed
    ));

    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_summary(
        changed: Vec<&str>,
        skipped: Vec<(&str, &str)>,
        failed: Vec<(&str, &str)>,
        warnings: Vec<&str>,
        cursor_steps: usize,
    ) -> RunSummary {
        RunSummary {
            devices_changed: changed.into_iter().map(str::to_string).collect(),
            devices_skipped: skipped
                .into_iter()
                .map(|(s, r)| (s.to_string(), r.to_string()))
                .collect(),
            devices_failed: failed
                .into_iter()
                .map(|(s, r)| (s.to_string(), r.to_string()))
                .collect(),
            warnings: warnings.into_iter().map(str::to_string).collect(),
            cursor_steps_completed: cursor_steps,
        }
    }

    #[test]
    fn header_always_present() {
        let summary = make_summary(vec![], vec![], vec![], vec![], 0);
        let text = format_summary(&summary);
        assert!(text.contains("=== aycfgapply summary ==="));
    }

    #[test]
    fn all_empty_shows_zero_counts() {
        let summary = make_summary(vec![], vec![], vec![], vec![], 0);
        let text = format_summary(&summary);
        assert!(text.contains("Devices changed: 0"));
        assert!(text.contains("Devices skipped: 0"));
        assert!(text.contains("Devices failed: 0"));
        assert!(text.contains("Warnings: 0"));
        assert!(text.contains("Cursor steps completed: 0"));
    }

    #[test]
    fn changed_devices_listed_comma_separated() {
        let summary = make_summary(
            vec!["FCW123", "FOC456", "FCW789"],
            vec![],
            vec![],
            vec![],
            2,
        );
        let text = format_summary(&summary);
        assert!(text.contains("Devices changed: 3"));
        assert!(text.contains("FCW123, FOC456, FCW789"));
        assert!(text.contains("Cursor steps completed: 2"));
    }

    #[test]
    fn skipped_devices_with_reasons() {
        let summary = make_summary(
            vec![],
            vec![
                ("ABC111", "not in registry"),
                ("DEF222", "no IP address"),
            ],
            vec![],
            vec![],
            0,
        );
        let text = format_summary(&summary);
        assert!(text.contains("Devices skipped: 2"));
        assert!(text.contains("  ABC111 (not in registry)"));
        assert!(text.contains("  DEF222 (no IP address)"));
    }

    #[test]
    fn failed_devices_with_reasons() {
        let summary = make_summary(
            vec![],
            vec![],
            vec![("GHI333", "connection refused")],
            vec![],
            0,
        );
        let text = format_summary(&summary);
        assert!(text.contains("Devices failed: 1"));
        assert!(text.contains("  GHI333 (connection refused)"));
    }

    #[test]
    fn warnings_listed() {
        let summary = make_summary(
            vec![],
            vec![],
            vec![],
            vec!["Post-apply config mismatch for FCW123"],
            0,
        );
        let text = format_summary(&summary);
        assert!(text.contains("Warnings: 1"));
        assert!(text.contains("  Post-apply config mismatch for FCW123"));
    }

    #[test]
    fn spec_example_format() {
        // The full example from the spec
        let summary = make_summary(
            vec!["FCW123", "FOC456", "FCW789"],
            vec![
                ("ABC111", "not in registry"),
                ("DEF222", "no IP address"),
            ],
            vec![("GHI333", "connection refused")],
            vec!["Post-apply config mismatch for FCW123"],
            2,
        );
        let text = format_summary(&summary);

        assert!(text.contains("Devices changed: 3"));
        assert!(text.contains("FCW123, FOC456, FCW789"));
        assert!(text.contains("Devices skipped: 2"));
        assert!(text.contains("ABC111 (not in registry)"));
        assert!(text.contains("DEF222 (no IP address)"));
        assert!(text.contains("Devices failed: 1"));
        assert!(text.contains("GHI333 (connection refused)"));
        assert!(text.contains("Warnings: 1"));
        assert!(text.contains("Post-apply config mismatch for FCW123"));
        assert!(text.contains("Cursor steps completed: 2"));
    }

    #[test]
    fn empty_categories_omit_detail_lines_but_show_count() {
        // When changed is empty, the count shows 0 but no indented serials appear.
        let summary = make_summary(vec![], vec![], vec![], vec![], 0);
        let text = format_summary(&summary);
        // Count line present
        assert!(text.contains("Devices changed: 0\n"));
        // No indented serial line immediately after
        let after_changed = text
            .split("Devices changed: 0\n")
            .nth(1)
            .unwrap_or("");
        // The next line should be about skipped, not an indented device
        assert!(after_changed.starts_with("Devices skipped:"));
    }
}
