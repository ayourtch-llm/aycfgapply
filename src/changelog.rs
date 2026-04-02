//! Change log generation for config application events.
//!
//! Each change log is a text file with IOS-comment-prefixed (`!`) metadata
//! followed by the delta that was (or would be) applied.

use std::path::{Path, PathBuf};

use chrono::Utc;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Parameters for generating a change log entry.
#[derive(Debug, Clone)]
pub struct ChangeLogParams {
    pub serial: String,
    pub hostname: Option<String>,
    pub ip: String,
    pub target_repo_path: String,
    pub target_branch: String,
    pub target_commit_oid: String,
    pub target_commit_message: String,
    pub current_repo_path: String,
    pub current_branch: String,
    pub current_commit_oid: String,
    pub current_commit_message: String,
    /// `"direct"` or `"cursor (step N of M)"`
    pub mode: String,
    pub rebuild: bool,
    pub bounce: bool,
    /// `"none"` or `"delayed-reload Xm"`
    pub safety: String,
    pub dry_run: bool,
    pub delta: String,
}

// ---------------------------------------------------------------------------
// generate_changelog
// ---------------------------------------------------------------------------

/// Generate the full changelog string (metadata comments + delta).
pub fn generate_changelog(params: &ChangeLogParams) -> String {
    let mut out = String::new();

    if params.dry_run {
        out.push_str("! DRY RUN — not applied to device\n");
    }

    out.push_str(&format!("! serial: {}\n", params.serial));

    if let Some(ref hostname) = params.hostname {
        out.push_str(&format!("! hostname: {hostname}\n"));
    }

    out.push_str(&format!("! ip: {}\n", params.ip));
    out.push_str(&format!("! mode: {}\n", params.mode));
    out.push_str(&format!("! rebuild-interfaces: {}\n", params.rebuild));
    out.push_str(&format!("! bounce-interfaces: {}\n", params.bounce));
    out.push_str(&format!("! safety: {}\n", params.safety));

    // Target repo metadata
    out.push_str(&format!("! target-repo: {}\n", params.target_repo_path));
    out.push_str(&format!("! target-branch: {}\n", params.target_branch));
    out.push_str(&format!(
        "! target-commit: {}\n",
        params.target_commit_oid
    ));
    out.push_str(&format!(
        "! target-commit-message: {}\n",
        params.target_commit_message.lines().next().unwrap_or("")
    ));

    // Current repo metadata
    out.push_str(&format!("! current-repo: {}\n", params.current_repo_path));
    out.push_str(&format!("! current-branch: {}\n", params.current_branch));
    out.push_str(&format!(
        "! current-commit: {}\n",
        params.current_commit_oid
    ));
    out.push_str(&format!(
        "! current-commit-message: {}\n",
        params.current_commit_message.lines().next().unwrap_or("")
    ));

    // Blank separator before delta
    out.push('\n');
    out.push_str(&params.delta);

    // Ensure trailing newline
    if !out.ends_with('\n') {
        out.push('\n');
    }

    out
}

// ---------------------------------------------------------------------------
// write_changelog
// ---------------------------------------------------------------------------

/// Write a changelog to `<changes_dir>/change-YYYYMMDD-HHMMSS.mmm-<serial>.txt`.
///
/// Creates `changes_dir` if it does not exist. Returns the path of the written file.
pub fn write_changelog(
    changes_dir: &Path,
    serial: &str,
    params: &ChangeLogParams,
) -> Result<PathBuf, std::io::Error> {
    std::fs::create_dir_all(changes_dir)?;

    let now = Utc::now();
    let filename = format!(
        "change-{}-{}.txt",
        now.format("%Y%m%d-%H%M%S%.3f"),
        serial
    );
    // chrono's %.3f gives milliseconds as 3 digits (e.g. "123")
    let path = changes_dir.join(&filename);

    let content = generate_changelog(params);
    std::fs::write(&path, content)?;

    Ok(path)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_params(dry_run: bool) -> ChangeLogParams {
        ChangeLogParams {
            serial: "FCW2145L0AB".to_string(),
            hostname: Some("router1".to_string()),
            ip: "192.168.1.1".to_string(),
            target_repo_path: "/repo/target".to_string(),
            target_branch: "main".to_string(),
            target_commit_oid: "a".repeat(40),
            target_commit_message: "Update interface config\n\nSome body".to_string(),
            current_repo_path: "/repo/current".to_string(),
            current_branch: "current-latest".to_string(),
            current_commit_oid: "b".repeat(40),
            current_commit_message: "Record ad-hoc changes".to_string(),
            mode: "direct".to_string(),
            rebuild: false,
            bounce: false,
            safety: "none".to_string(),
            dry_run,
            delta: "hostname R2\n".to_string(),
        }
    }

    // ── generate_changelog ────────────────────────────────────────────────────

    #[test]
    fn test_changelog_contains_serial() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        assert!(out.contains("! serial: FCW2145L0AB"), "missing serial in:\n{out}");
    }

    #[test]
    fn test_changelog_contains_hostname() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        assert!(out.contains("! hostname: router1"), "missing hostname in:\n{out}");
    }

    #[test]
    fn test_changelog_no_hostname_line_when_none() {
        let mut p = sample_params(false);
        p.hostname = None;
        let out = generate_changelog(&p);
        assert!(!out.contains("! hostname:"), "unexpected hostname line in:\n{out}");
    }

    #[test]
    fn test_changelog_contains_ip() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        assert!(out.contains("! ip: 192.168.1.1"), "missing ip in:\n{out}");
    }

    #[test]
    fn test_changelog_contains_mode() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        assert!(out.contains("! mode: direct"), "missing mode in:\n{out}");
    }

    #[test]
    fn test_changelog_cursor_mode() {
        let mut p = sample_params(false);
        p.mode = "cursor (step 3 of 7)".to_string();
        let out = generate_changelog(&p);
        assert!(out.contains("! mode: cursor (step 3 of 7)"), "wrong mode in:\n{out}");
    }

    #[test]
    fn test_changelog_rebuild_bounce_flags() {
        let mut p = sample_params(false);
        p.rebuild = true;
        p.bounce = false;
        let out = generate_changelog(&p);
        assert!(out.contains("! rebuild-interfaces: true"), "rebuild flag:\n{out}");
        assert!(out.contains("! bounce-interfaces: false"), "bounce flag:\n{out}");
    }

    #[test]
    fn test_changelog_safety_none() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        assert!(out.contains("! safety: none"), "safety line:\n{out}");
    }

    #[test]
    fn test_changelog_safety_delayed_reload() {
        let mut p = sample_params(false);
        p.safety = "delayed-reload 5m".to_string();
        let out = generate_changelog(&p);
        assert!(out.contains("! safety: delayed-reload 5m"), "safety:\n{out}");
    }

    #[test]
    fn test_changelog_target_commit_oid_full_40_chars() {
        let p = sample_params(false);
        let oid = "a".repeat(40);
        let out = generate_changelog(&p);
        assert!(
            out.contains(&format!("! target-commit: {oid}")),
            "full OID missing in:\n{out}"
        );
    }

    #[test]
    fn test_changelog_current_commit_oid_full_40_chars() {
        let p = sample_params(false);
        let oid = "b".repeat(40);
        let out = generate_changelog(&p);
        assert!(
            out.contains(&format!("! current-commit: {oid}")),
            "full OID missing in:\n{out}"
        );
    }

    #[test]
    fn test_changelog_commit_message_first_line_only() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        // Only first line of commit message should appear
        assert!(
            out.contains("! target-commit-message: Update interface config"),
            "first line only:\n{out}"
        );
        assert!(
            !out.contains("Some body"),
            "body should not be included:\n{out}"
        );
    }

    #[test]
    fn test_changelog_dry_run_header_present() {
        let p = sample_params(true);
        let out = generate_changelog(&p);
        assert!(
            out.starts_with("! DRY RUN"),
            "dry-run header should be first line:\n{out}"
        );
    }

    #[test]
    fn test_changelog_no_dry_run_header_when_not_dry_run() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        assert!(!out.contains("DRY RUN"), "no DRY RUN line expected:\n{out}");
    }

    #[test]
    fn test_changelog_delta_appears_after_metadata() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        // Find the position of the last metadata line and the delta
        let delta_pos = out.find("hostname R2").expect("delta not found");
        let meta_pos = out.find("! current-commit-message:").expect("meta not found");
        assert!(delta_pos > meta_pos, "delta should appear after metadata");
    }

    #[test]
    fn test_changelog_ends_with_newline() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        assert!(out.ends_with('\n'), "changelog should end with newline");
    }

    #[test]
    fn test_changelog_contains_target_repo_and_branch() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        assert!(out.contains("! target-repo: /repo/target"), "target-repo:\n{out}");
        assert!(out.contains("! target-branch: main"), "target-branch:\n{out}");
    }

    #[test]
    fn test_changelog_contains_current_repo_and_branch() {
        let p = sample_params(false);
        let out = generate_changelog(&p);
        assert!(out.contains("! current-repo: /repo/current"), "current-repo:\n{out}");
        assert!(out.contains("! current-branch: current-latest"), "current-branch:\n{out}");
    }

    // ── write_changelog ───────────────────────────────────────────────────────

    #[test]
    fn test_write_changelog_creates_file() {
        let dir = TempDir::new().unwrap();
        let p = sample_params(false);
        let path = write_changelog(dir.path(), "FCW2145L0AB", &p).unwrap();
        assert!(path.exists(), "file should exist at {}", path.display());
    }

    #[test]
    fn test_write_changelog_filename_format() {
        let dir = TempDir::new().unwrap();
        let p = sample_params(false);
        let path = write_changelog(dir.path(), "FCW2145L0AB", &p).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("change-"),
            "filename should start with 'change-': {name}"
        );
        assert!(
            name.ends_with("-FCW2145L0AB.txt"),
            "filename should end with serial: {name}"
        );
    }

    #[test]
    fn test_write_changelog_file_content_matches_generate() {
        let dir = TempDir::new().unwrap();
        let p = sample_params(false);
        let path = write_changelog(dir.path(), "FCW2145L0AB", &p).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let expected = generate_changelog(&p);
        assert_eq!(content, expected);
    }

    #[test]
    fn test_write_changelog_creates_dir_if_missing() {
        let dir = TempDir::new().unwrap();
        let subdir = dir.path().join("changes").join("nested");
        let p = sample_params(false);
        // subdir does not exist yet
        let path = write_changelog(&subdir, "FCW1", &p).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn test_write_changelog_dry_run_content() {
        let dir = TempDir::new().unwrap();
        let p = sample_params(true);
        let path = write_changelog(dir.path(), "FCW1", &p).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("! DRY RUN"), "dry-run flag in file:\n{content}");
    }

    #[test]
    fn test_write_changelog_filename_has_timestamp_digits() {
        let dir = TempDir::new().unwrap();
        let p = sample_params(false);
        let path = write_changelog(dir.path(), "FCW1", &p).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        // Should match: change-YYYYMMDD-HHMMSS.mmm-FCW1.txt
        // e.g. change-20260402-153045.123-FCW1.txt
        let re = regex::Regex::new(r"^change-\d{8}-\d{6}\.\d{3}-FCW1\.txt$").unwrap();
        assert!(re.is_match(name), "unexpected filename format: {name}");
    }
}
