//! Config normalization for Cisco IOS running-config output.
//!
//! Two categories of normalization:
//!  - Device output (has a header with timestamps, ends with `end`)
//!  - Target configs (no header, may or may not have trailing `end`)

/// Strip the leading show-running-config header lines from raw device output.
///
/// Everything before the first line starting with `version ` (with trailing space)
/// or `service ` (with trailing space) is removed. If neither marker is found,
/// the entire content is returned unchanged.
fn strip_header(raw: &str) -> &str {
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("version ") || trimmed.starts_with("service ") {
            // Use pointer arithmetic to find the exact byte offset of this line
            // within the original string. This is safe because str::lines()
            // returns subslices of the original string, so the pointers are
            // always within the same allocation.
            let offset = line.as_ptr() as usize - raw.as_ptr() as usize;
            return &raw[offset..];
        }
    }
    raw // no marker found, use entire content
}

/// Normalize a running config retrieved from a device.
///
/// Steps:
/// 1. Strip leading header (timestamp lines before `version ` or `service `).
/// 2. Strip trailing `end` line and any blank lines after it.
/// 3. Strip trailing whitespace from each line.
/// 4. Remove all blank lines.
/// 5. Leading whitespace (indentation) is preserved.
pub fn normalize_config(raw: &str) -> String {
    let stripped = strip_header(raw);
    normalize_body(stripped)
}

/// Normalize for ad-hoc change comparison — same as `normalize_config`.
pub fn normalize_for_comparison(raw: &str) -> String {
    normalize_config(raw)
}

/// Normalize a target config (no header stripping needed).
///
/// Steps:
/// 1. Strip trailing `end` if present.
/// 2. Strip trailing whitespace per line.
/// 3. Remove all blank lines.
pub fn normalize_target_config(raw: &str) -> String {
    normalize_body(raw)
}

/// Shared normalization body (no header stripping).
fn normalize_body(text: &str) -> String {
    // Collect lines, strip trailing whitespace, drop `end` at the very end,
    // and remove blank lines.
    let lines: Vec<&str> = text.lines().collect();

    // Find the last non-blank line that is NOT `end` at the very tail.
    // Walk from the end, skip blank lines and exactly one `end`.
    let mut end_idx = lines.len();
    let mut saw_end = false;
    for i in (0..lines.len()).rev() {
        let trimmed = lines[i].trim_end();
        if trimmed.is_empty() {
            end_idx = i;
            continue;
        }
        if !saw_end && trimmed == "end" {
            saw_end = true;
            end_idx = i;
            continue;
        }
        // Non-blank, non-`end` line
        end_idx = i + 1;
        break;
    }

    lines[..end_idx]
        .iter()
        .filter_map(|l| {
            let stripped = l.trim_end();
            if stripped.is_empty() {
                None
            } else {
                Some(stripped.to_string())
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Validate that a target config contains recognizable IOS config lines.
///
/// Returns `false` if the config is empty or contains no `hostname`, `interface`,
/// or `version` line.
pub fn validate_target_config(raw: &str) -> bool {
    if raw.trim().is_empty() {
        return false;
    }
    raw.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("hostname ")
            || t.starts_with("interface ")
            || t.starts_with("version ")
    })
}

/// Parse the `hostname <name>` line from a config.
pub fn parse_hostname(config: &str) -> Option<String> {
    for line in config.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("hostname ") {
            let name = rest.trim().to_string();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ── strip_header ─────────────────────────────────────────────────────────

    #[test]
    fn test_strip_header_finds_version() {
        let raw = "\
Building configuration...\n\
Current configuration : 1234 bytes\n\
!\n\
version 15.2\n\
service timestamps\n";
        let result = strip_header(raw);
        assert!(result.starts_with("version 15.2"));
    }

    #[test]
    fn test_strip_header_finds_service() {
        let raw = "\
Building configuration...\n\
!\n\
service timestamps debug uptime\n\
hostname R1\n";
        let result = strip_header(raw);
        assert!(result.starts_with("service timestamps"));
    }

    #[test]
    fn test_strip_header_no_marker_returns_all() {
        let raw = "hostname R1\nip route 0.0.0.0 0.0.0.0 1.2.3.4\n";
        assert_eq!(strip_header(raw), raw);
    }

    #[test]
    fn test_strip_header_version_must_have_trailing_space() {
        // "version" without trailing space should not trigger the marker
        let raw = "version\nhostname R1\n";
        // "version" without space: no match, return all
        assert_eq!(strip_header(raw), raw);
    }

    // ── normalize_config ─────────────────────────────────────────────────────

    #[test]
    fn test_normalize_config_strips_header_and_end() {
        let raw = "\
Building configuration...\n\
!\n\
version 15.2\n\
hostname R1\n\
!\n\
end\n";
        let result = normalize_config(raw);
        assert!(!result.contains("Building configuration"));
        assert!(!result.contains("end"));
        assert!(result.contains("version 15.2"));
        assert!(result.contains("hostname R1"));
    }

    #[test]
    fn test_normalize_config_removes_blank_lines() {
        let raw = "version 15.2\n\nhostname R1\n\nend\n";
        let result = normalize_config(raw);
        assert!(!result.contains("\n\n"));
        assert_eq!(result, "version 15.2\nhostname R1");
    }

    #[test]
    fn test_normalize_config_strips_trailing_whitespace_per_line() {
        let raw = "version 15.2   \nhostname R1  \nend\n";
        let result = normalize_config(raw);
        for line in result.lines() {
            assert_eq!(line, line.trim_end(), "line has trailing whitespace: {:?}", line);
        }
    }

    #[test]
    fn test_normalize_config_preserves_indentation() {
        let raw = "version 15.2\ninterface GigabitEthernet0/0\n ip address 10.0.0.1 255.255.255.0\nend\n";
        let result = normalize_config(raw);
        assert!(result.contains(" ip address 10.0.0.1 255.255.255.0"));
    }

    #[test]
    fn test_normalize_config_no_trailing_end() {
        // If there's no `end` line, normalization still works
        let raw = "version 15.2\nhostname R1\n";
        let result = normalize_config(raw);
        assert_eq!(result, "version 15.2\nhostname R1");
    }

    #[test]
    fn test_normalize_config_blank_lines_after_end_removed() {
        let raw = "version 15.2\nhostname R1\nend\n\n\n";
        let result = normalize_config(raw);
        assert!(!result.ends_with('\n'));
        assert_eq!(result, "version 15.2\nhostname R1");
    }

    #[test]
    fn test_normalize_config_empty_input() {
        assert_eq!(normalize_config(""), "");
    }

    #[test]
    fn test_normalize_config_only_end() {
        assert_eq!(normalize_config("end\n"), "");
    }

    // ── normalize_for_comparison ─────────────────────────────────────────────

    #[test]
    fn test_normalize_for_comparison_same_as_normalize_config() {
        let raw = "Building configuration...\nversion 15.2\nhostname R1\nend\n";
        assert_eq!(normalize_for_comparison(raw), normalize_config(raw));
    }

    // ── normalize_target_config ──────────────────────────────────────────────

    #[test]
    fn test_normalize_target_no_header_stripping() {
        // Target configs don't have headers; the content is used as-is (minus end/blanks)
        let raw = "hostname R1\ninterface GigabitEthernet0/0\n ip address 10.0.0.1 255.255.255.0\nend\n";
        let result = normalize_target_config(raw);
        assert!(result.starts_with("hostname R1"));
        assert!(!result.contains("end"));
    }

    #[test]
    fn test_normalize_target_strips_trailing_end() {
        let raw = "hostname R1\nend\n";
        let result = normalize_target_config(raw);
        assert_eq!(result, "hostname R1");
    }

    #[test]
    fn test_normalize_target_strips_blank_lines() {
        let raw = "hostname R1\n\ninterface Gi0/0\n\nend\n";
        let result = normalize_target_config(raw);
        assert!(!result.contains("\n\n"));
        assert_eq!(result, "hostname R1\ninterface Gi0/0");
    }

    #[test]
    fn test_normalize_target_strips_trailing_whitespace() {
        let raw = "hostname R1   \ninterface Gi0/0  \nend\n";
        let result = normalize_target_config(raw);
        for line in result.lines() {
            assert_eq!(line, line.trim_end());
        }
    }

    #[test]
    fn test_normalize_target_no_end_present() {
        let raw = "hostname R1\ninterface Gi0/0\n";
        let result = normalize_target_config(raw);
        assert_eq!(result, "hostname R1\ninterface Gi0/0");
    }

    // ── validate_target_config ───────────────────────────────────────────────

    #[test]
    fn test_validate_empty_is_false() {
        assert!(!validate_target_config(""));
        assert!(!validate_target_config("   \n  \n"));
    }

    #[test]
    fn test_validate_has_hostname() {
        assert!(validate_target_config("hostname R1\ninterface Gi0/0\n"));
    }

    #[test]
    fn test_validate_has_interface() {
        assert!(validate_target_config("interface GigabitEthernet0/0\n ip address 10.0.0.1 255.255.255.0\n"));
    }

    #[test]
    fn test_validate_has_version() {
        assert!(validate_target_config("version 15.2\n"));
    }

    #[test]
    fn test_validate_no_ios_lines() {
        assert!(!validate_target_config("! just a comment\n! another comment\n"));
    }

    #[test]
    fn test_validate_only_end() {
        assert!(!validate_target_config("end\n"));
    }

    // ── parse_hostname ───────────────────────────────────────────────────────

    #[test]
    fn test_parse_hostname_basic() {
        let config = "version 15.2\nhostname myrouter\ninterface Gi0/0\n";
        assert_eq!(parse_hostname(config), Some("myrouter".to_string()));
    }

    #[test]
    fn test_parse_hostname_not_present() {
        let config = "version 15.2\ninterface Gi0/0\n";
        assert_eq!(parse_hostname(config), None);
    }

    #[test]
    fn test_parse_hostname_with_trailing_whitespace() {
        let config = "hostname  myrouter  \n";
        // "hostname " prefix strips first word "hostname", rest is " myrouter  ", trim → "myrouter"
        assert_eq!(parse_hostname(config), Some("myrouter".to_string()));
    }

    #[test]
    fn test_parse_hostname_empty_value_skipped() {
        // "hostname " with nothing after it — unusual but should return None
        let config = "hostname \nhostname realname\n";
        assert_eq!(parse_hostname(config), Some("realname".to_string()));
    }

    #[test]
    fn test_parse_hostname_first_match_returned() {
        let config = "hostname first\nhostname second\n";
        assert_eq!(parse_hostname(config), Some("first".to_string()));
    }

    // ── CRLF line endings ────────────────────────────────────────────────────

    #[test]
    fn test_normalize_config_crlf() {
        // Header and body all use \r\n line endings.
        let raw = "Building configuration...\r\n!\r\nversion 15.2\r\nhostname R1\r\nend\r\n";
        let result = normalize_config(raw);
        assert!(!result.contains("Building configuration"), "header not stripped");
        assert!(!result.contains("end"), "trailing end not removed");
        assert!(result.contains("version 15.2"), "version line missing");
        assert!(result.contains("hostname R1"), "hostname line missing");
    }

    #[test]
    fn test_normalize_config_mixed_endings() {
        // Header lines use \r\n, body lines use \n.
        let raw = "Building configuration...\r\n!\r\nversion 15.2\nhostname R1\nend\n";
        let result = normalize_config(raw);
        assert!(!result.contains("Building configuration"), "header not stripped");
        assert!(!result.contains("end"), "trailing end not removed");
        assert!(result.contains("version 15.2"), "version line missing");
        assert!(result.contains("hostname R1"), "hostname line missing");
    }
}
