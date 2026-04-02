//! Phase 2: Delta computation via aycicdiff.

use std::path::Path;

use aycicdiff::{DeltaOptions, generate_delta_with_rules, rules::RulesConfig};

/// Compute the config delta needed to bring a device from `running_config` to `target_config`.
///
/// - Passes **raw** configs to aycicdiff (it handles its own parsing).
/// - If `rules_file` is `Some`, loads rules from that file; otherwise uses built-in rules.
/// - Returns the delta string. An empty string means no changes are needed.
pub fn compute_delta(
    running_config: &str,
    target_config: &str,
    show_version: Option<&str>,
    rules_file: Option<&Path>,
    rebuild: bool,
    bounce: bool,
) -> Result<String, String> {
    let options = DeltaOptions {
        rebuild_changed_interfaces: rebuild,
        bounce_changed_interfaces: bounce,
    };

    let delta = if let Some(path) = rules_file {
        let rules = RulesConfig::load_from_file(path)
            .map_err(|e| format!("Failed to load rules file '{}': {e}", path.display()))?;
        generate_delta_with_rules(running_config, target_config, show_version, &rules, &options)
    } else {
        // No custom rules — but we still need options, so use generate_delta_with_rules
        // with built-in rules.
        let rules = RulesConfig::builtin();
        generate_delta_with_rules(running_config, target_config, show_version, &rules, &options)
    };

    Ok(delta)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Minimal IOS-style configs for exercising the delta path.
    const RUNNING: &str = "\
version 15.2
hostname R1
interface GigabitEthernet0/0
 ip address 10.0.0.1 255.255.255.0
 no shutdown
end
";

    const TARGET_SAME: &str = "\
version 15.2
hostname R1
interface GigabitEthernet0/0
 ip address 10.0.0.1 255.255.255.0
 no shutdown
end
";

    const TARGET_CHANGED: &str = "\
version 15.2
hostname R2
interface GigabitEthernet0/0
 ip address 10.0.0.2 255.255.255.0
 no shutdown
end
";

    // ── Basic delta smoke tests ───────────────────────────────────────────────

    #[test]
    fn test_compute_delta_identical_configs_returns_empty() {
        let delta = compute_delta(RUNNING, TARGET_SAME, None, None, false, false).unwrap();
        assert!(
            delta.trim().is_empty(),
            "Expected empty delta for identical configs, got: {delta:?}"
        );
    }

    #[test]
    fn test_compute_delta_changed_hostname_produces_delta() {
        let delta = compute_delta(RUNNING, TARGET_CHANGED, None, None, false, false).unwrap();
        assert!(
            !delta.trim().is_empty(),
            "Expected non-empty delta for differing configs"
        );
        // The delta should contain the new hostname
        assert!(
            delta.contains("hostname R2"),
            "Delta should include new hostname. Got: {delta:?}"
        );
    }

    #[test]
    fn test_compute_delta_with_show_version() {
        // With or without show_version the function should not panic.
        let sv = "Cisco IOS Software, Version 15.2(4)M\nModel: C2811\n";
        let delta =
            compute_delta(RUNNING, TARGET_CHANGED, Some(sv), None, false, false).unwrap();
        assert!(!delta.trim().is_empty());
    }

    #[test]
    fn test_compute_delta_no_options() {
        // Default options (no rebuild, no bounce) should work fine.
        let delta = compute_delta(RUNNING, TARGET_CHANGED, None, None, false, false).unwrap();
        assert!(!delta.trim().is_empty());
    }

    #[test]
    fn test_compute_delta_rebuild_flag_accepted() {
        // rebuild=true should not panic; the exact output depends on aycicdiff internals.
        let delta = compute_delta(RUNNING, TARGET_CHANGED, None, None, true, false).unwrap();
        assert!(!delta.trim().is_empty());
    }

    #[test]
    fn test_compute_delta_bounce_flag_accepted() {
        let delta = compute_delta(RUNNING, TARGET_CHANGED, None, None, false, true).unwrap();
        assert!(!delta.trim().is_empty());
    }

    #[test]
    fn test_compute_delta_bad_rules_file_returns_err() {
        let bad_path = Path::new("/nonexistent/rules.toml");
        let result = compute_delta(RUNNING, TARGET_CHANGED, None, Some(bad_path), false, false);
        assert!(result.is_err(), "Expected error for missing rules file");
        let msg = result.unwrap_err();
        assert!(
            msg.contains("rules.toml") || msg.contains("Failed to load"),
            "Error message should mention file: {msg}"
        );
    }

    #[test]
    fn test_compute_delta_empty_running_config() {
        // Empty running config → full target is the delta.
        let delta = compute_delta("", TARGET_CHANGED, None, None, false, false).unwrap();
        // With an empty running config the delta should contain something
        // (unless aycicdiff decides nothing is needed — which is also valid).
        // Just verify no panic/error.
        let _ = delta;
    }

    #[test]
    fn test_compute_delta_empty_target_config() {
        // Empty target config → should produce a delta removing all lines (or empty if
        // aycicdiff elides it). No panic is the key requirement.
        let delta = compute_delta(RUNNING, "", None, None, false, false).unwrap();
        let _ = delta;
    }
}
