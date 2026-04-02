//! Stage 8: End-to-end integration tests for aycfgapply.
//!
//! Each test exercises the full workflow through the orchestrator using mock
//! devices and real temp git repos.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use indexmap::IndexMap;
use tempfile::TempDir;

use aycfgapply::cli::ConnectionType;
use aycfgapply::connector::{MockDeviceConnector, MockDeviceResponses};
use aycfgapply::devices::Device;
use aycfgapply::git_ops;
use aycfgapply::orchestrator::{run_orchestrator, OrchestratorConfig};
use aycfgapply::registry;

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// Run a git CLI command in `dir`, panicking on failure.
fn run_git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git CLI required");
    assert!(
        status.success(),
        "git {} failed in {}",
        args.join(" "),
        dir.display()
    );
}

/// Initialise a git repo at `dir` with the given initial branch name.
fn init_repo_with_branch(dir: &Path, branch: &str) {
    run_git(dir, &["init", "-b", branch]);
    run_git(dir, &["config", "user.name", "Test"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
}

/// Write `files` to `dir`, stage them, and make a commit.
fn add_and_commit(dir: &Path, files: &[(&str, &str)], msg: &str) {
    for (name, content) in files {
        std::fs::write(dir.join(name), content).unwrap();
        run_git(dir, &["add", name]);
    }
    run_git(dir, &["commit", "-m", msg]);
}

/// Set up a target-configs repo in `dir` with the given files.
/// Returns the path to the repo root.
fn setup_target_repo(dir: &Path, branch: &str, files: &[(&str, &str)]) -> PathBuf {
    init_repo_with_branch(dir, branch);
    add_and_commit(dir, files, "initial target configs");
    dir.to_path_buf()
}

/// Set up a current-configs repo in `dir` with the given files.
/// If `files` is empty, creates an empty initial commit.
/// Returns the path to the repo root.
fn setup_current_repo(dir: &Path, branch: &str, files: &[(&str, &str)]) -> PathBuf {
    init_repo_with_branch(dir, branch);
    if files.is_empty() {
        // Need at least one commit for the branch to exist
        std::fs::write(dir.join(".gitkeep"), "").unwrap();
        run_git(dir, &["add", ".gitkeep"]);
        run_git(dir, &["commit", "-m", "initial empty commit"]);
    } else {
        add_and_commit(dir, files, "initial current configs");
    }
    dir.to_path_buf()
}

/// Build a `Device` with the given serial and optional IPv4/IPv6.
fn make_device(serial: &str, ipv4: Option<&str>, ipv6: Option<&str>) -> Device {
    Device {
        serial: serial.to_string(),
        hostname: Some(format!("router-{serial}")),
        last_ipv4: ipv4.map(str::to_string),
        last_ipv6: ipv6.map(str::to_string),
        last_seen_ts: None,
    }
}

/// Build a device map from a list of `(serial, ipv4)` pairs.
fn make_device_map(pairs: &[(&str, &str)]) -> IndexMap<String, Device> {
    pairs
        .iter()
        .map(|(s, ip)| (s.to_string(), make_device(s, Some(ip), None)))
        .collect()
}

/// Build a `MockDeviceConnector` from a map of IP → `MockDeviceResponses`.
fn build_mock_connector(responses: HashMap<String, MockDeviceResponses>) -> MockDeviceConnector {
    MockDeviceConnector::new(responses)
}

/// Return a baseline `OrchestratorConfig` with sensible defaults.
/// Callers should override `target_configs_path`, `current_configs_path`,
/// and the branch names as needed.
fn default_config(
    target_path: PathBuf,
    current_path: PathBuf,
    target_branch: &str,
    current_branch: &str,
) -> OrchestratorConfig {
    OrchestratorConfig {
        target_configs_path: target_path,
        current_configs_path: current_path,
        target_latest_branch: target_branch.to_string(),
        current_latest_branch: current_branch.to_string(),
        target_cursor_branch: None,
        direct: true,
        trust_current_configs: false,
        retrieve_only: false,
        check_all_devices: false,
        dry_run: false,
        interactive: false,
        stop_on_adhoc_changes: false,
        prefer_ipv4: true,
        connection_type: ConnectionType::Ssh,
        username: "admin".to_string(),
        password: "pass".to_string(),
        connect_timeout: Duration::from_secs(5),
        cmd_timeout: Duration::from_secs(5),
        rules_file: None,
        rebuild_interfaces: false,
        bounce_interfaces: false,
        safety_reload: None,
        changes_dir: None,
        batch_size: 10,
        only_devices: None,
        skip_devices: None,
    }
}

/// Open a git repo as a thread-safe handle.
fn open_ts_repo(path: &Path) -> git_ops::ThreadSafeRepo {
    git_ops::open_repo(path).expect("open_repo failed")
}

/// A valid IOS config that passes `validate_target_config`.
fn ios_cfg(hostname: &str) -> String {
    format!(
        "version 15.2\nhostname {hostname}\ninterface GigabitEthernet0/0\n ip address 10.0.0.1 255.255.255.0\nend\n"
    )
}

/// Count the number of commits on a branch in `dir`.
fn count_commits(dir: &Path, branch: &str) -> usize {
    let output = std::process::Command::new("git")
        .args(["rev-list", "--count", branch])
        .current_dir(dir)
        .output()
        .expect("git rev-list");
    let s = String::from_utf8(output.stdout).unwrap();
    s.trim().parse::<usize>().unwrap_or(0)
}

/// Read the content of a file at HEAD in the given repo dir.
fn read_file_at_head(dir: &Path, filename: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["show", &format!("HEAD:{filename}")])
        .current_dir(dir)
        .output()
        .expect("git show");
    if output.status.success() {
        Some(String::from_utf8(output.stdout).unwrap())
    } else {
        None
    }
}

/// Get the HEAD commit message in the given repo dir.
fn head_commit_message(dir: &Path) -> String {
    let output = std::process::Command::new("git")
        .args(["log", "-1", "--format=%s"])
        .current_dir(dir)
        .output()
        .expect("git log");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

// ---------------------------------------------------------------------------
// Test 1: Direct mode full workflow — 2 devices both succeed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_direct_mode_full_workflow() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Target-configs: FCW1 and FCW2 with "new" hostnames
    setup_target_repo(
        target_td.path(),
        "main",
        &[
            ("FCW1.cfg", &ios_cfg("FCW1-new")),
            ("FCW2.cfg", &ios_cfg("FCW2-new")),
        ],
    );

    // Current-configs: FCW1 and FCW2 with "old" hostnames (so deltas are non-empty)
    setup_current_repo(
        current_td.path(),
        "current",
        &[
            ("FCW1.cfg", &ios_cfg("FCW1-old")),
            ("FCW2.cfg", &ios_cfg("FCW2-old")),
        ],
    );

    let initial_commit_count = count_commits(current_td.path(), "current");

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // Mock: devices return "old" config on retrieval (Phase 1) so no ad-hoc change is detected.
    // After config_atomic, post_apply_running_config returns the "new" target config so
    // Phase 2 post-apply verification passes cleanly with no mismatch warning.
    let mut responses = HashMap::new();
    responses.insert(
        "10.0.0.1".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW1-old"), "IOS 15.2")
            .with_post_apply_running_config(ios_cfg("FCW1-new")),
    );
    responses.insert(
        "10.0.0.2".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW2-old"), "IOS 15.2")
            .with_post_apply_running_config(ios_cfg("FCW2-new")),
    );
    let connector = build_mock_connector(responses);
    let device_map = make_device_map(&[("FCW1", "10.0.0.1"), ("FCW2", "10.0.0.2")]);

    let cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("orchestrator should succeed");

    // Both devices should be changed
    assert_eq!(
        summary.devices_changed.len(),
        2,
        "both devices should be changed, got: {:?}",
        summary.devices_changed
    );
    assert!(summary.devices_failed.is_empty(), "no failures expected");
    assert!(
        summary.warnings.is_empty(),
        "no warnings expected (post-apply configs match target), got: {:?}",
        summary.warnings
    );

    // A new commit should exist in current-configs
    let new_commit_count = count_commits(current_td.path(), "current");
    assert!(
        new_commit_count > initial_commit_count,
        "expected a new commit in current-configs (was {initial_commit_count}, now {new_commit_count})"
    );

    // The commit message should indicate an apply
    let msg = head_commit_message(current_td.path());
    assert!(
        msg.contains("Apply config changes"),
        "expected 'Apply config changes' in commit message, got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// Test 2: Direct mode — one device unreachable
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_direct_mode_one_device_unreachable() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    setup_target_repo(
        target_td.path(),
        "main",
        &[
            ("FCW1.cfg", &ios_cfg("FCW1-new")),
            ("FCW2.cfg", &ios_cfg("FCW2-new")),
        ],
    );
    setup_current_repo(
        current_td.path(),
        "current",
        &[
            ("FCW1.cfg", &ios_cfg("FCW1-old")),
            ("FCW2.cfg", &ios_cfg("FCW2-old")),
        ],
    );

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    let mut responses = HashMap::new();
    // FCW1 succeeds
    responses.insert(
        "10.0.0.1".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW1-old"), "IOS 15.2"),
    );
    // FCW2 is unreachable
    responses.insert(
        "10.0.0.2".to_string(),
        MockDeviceResponses::new("", "").with_connect_error("connection refused"),
    );
    let connector = build_mock_connector(responses);
    let device_map = make_device_map(&[("FCW1", "10.0.0.1"), ("FCW2", "10.0.0.2")]);

    let cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("orchestrator should not return fatal error");

    // FCW1 changed, FCW2 failed
    assert!(
        summary.devices_changed.contains(&"FCW1".to_string()),
        "FCW1 should be changed"
    );
    assert!(
        summary.devices_failed.iter().any(|(s, _)| s == "FCW2"),
        "FCW2 should be in failed list"
    );
}

// ---------------------------------------------------------------------------
// Test 3: Retrieve-only initializes repo (check-all-devices)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_retrieve_only_initializes_repo() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Target-configs: 3 devices
    setup_target_repo(
        target_td.path(),
        "main",
        &[
            ("FCW1.cfg", &ios_cfg("FCW1-target")),
            ("FCW2.cfg", &ios_cfg("FCW2-target")),
            ("FCW3.cfg", &ios_cfg("FCW3-target")),
        ],
    );
    // Current-configs: empty (no .cfg files)
    setup_current_repo(current_td.path(), "current", &[]);

    let initial_commits = count_commits(current_td.path(), "current");

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // All 3 devices reachable and return their configs
    let mut responses = HashMap::new();
    responses.insert(
        "10.0.0.1".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW1-device"), "IOS 15.2"),
    );
    responses.insert(
        "10.0.0.2".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW2-device"), "IOS 15.2"),
    );
    responses.insert(
        "10.0.0.3".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW3-device"), "IOS 15.2"),
    );
    let connector = build_mock_connector(responses);
    let device_map = make_device_map(&[
        ("FCW1", "10.0.0.1"),
        ("FCW2", "10.0.0.2"),
        ("FCW3", "10.0.0.3"),
    ]);

    let mut cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );
    cfg.retrieve_only = true;
    cfg.check_all_devices = true;

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("retrieve-only should succeed");

    // No deltas applied
    assert!(
        summary.devices_changed.is_empty(),
        "retrieve-only should not apply changes, got: {:?}",
        summary.devices_changed
    );

    // Configs should have been committed to current-configs
    let new_commits = count_commits(current_td.path(), "current");
    assert!(
        new_commits > initial_commits,
        "expected new commit(s) in current-configs"
    );

    // At least one of the device .cfg files should exist in current-configs
    assert!(
        read_file_at_head(current_td.path(), "FCW1.cfg").is_some()
            || read_file_at_head(current_td.path(), "FCW2.cfg").is_some(),
        "expected retrieved .cfg files committed to current-configs"
    );
}

// ---------------------------------------------------------------------------
// Test 4: Trust-current-configs — no connections made
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_trust_current_configs() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Target and current are identical — no delta
    let cfg_content = ios_cfg("FCW1-same");
    setup_target_repo(
        target_td.path(),
        "main",
        &[("FCW1.cfg", &cfg_content)],
    );
    setup_current_repo(
        current_td.path(),
        "current",
        &[("FCW1.cfg", &cfg_content)],
    );

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // Use always_fail connector — it should never be called
    let connector = MockDeviceConnector::always_fail();
    let device_map = make_device_map(&[("FCW1", "10.0.0.1")]);

    let mut cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );
    cfg.trust_current_configs = true;

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("trust-current-configs should succeed");

    // No changes (configs match), no failures
    assert!(
        summary.devices_changed.is_empty(),
        "no changes should be needed"
    );
    assert!(
        summary.devices_failed.is_empty(),
        "no failures — connector should not have been called"
    );
}

// ---------------------------------------------------------------------------
// Test 5: Cursor mode — two steps through linear history
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_cursor_mode_two_steps() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Build a linear history: C1 → C2 → C3
    // C1: both devices at "v1"
    // C2: FCW1 changes to "v2"
    // C3: FCW2 changes to "v2"
    init_repo_with_branch(target_td.path(), "main");
    add_and_commit(
        target_td.path(),
        &[
            ("FCW1.cfg", &ios_cfg("FCW1-v1")),
            ("FCW2.cfg", &ios_cfg("FCW2-v1")),
        ],
        "C1: initial",
    );
    add_and_commit(
        target_td.path(),
        &[("FCW1.cfg", &ios_cfg("FCW1-v2"))],
        "C2: update FCW1",
    );
    add_and_commit(
        target_td.path(),
        &[("FCW2.cfg", &ios_cfg("FCW2-v2"))],
        "C3: update FCW2",
    );

    // Get OID of C1 (the oldest commit)
    let c1_oid = {
        let out = std::process::Command::new("git")
            .args(["rev-list", "--max-parents=0", "HEAD"])
            .current_dir(target_td.path())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    // Create cursor branch at C1
    run_git(
        target_td.path(),
        &["branch", "main-cursor", &c1_oid],
    );

    // Current-configs: both devices at "v1" (matching cursor=C1)
    setup_current_repo(
        current_td.path(),
        "current",
        &[
            ("FCW1.cfg", &ios_cfg("FCW1-v1")),
            ("FCW2.cfg", &ios_cfg("FCW2-v1")),
        ],
    );

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // Mock: devices return v1 configs initially (no ad-hoc changes)
    let mut responses = HashMap::new();
    responses.insert(
        "10.0.0.1".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW1-v1"), "IOS 15.2"),
    );
    responses.insert(
        "10.0.0.2".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW2-v1"), "IOS 15.2"),
    );
    let connector = build_mock_connector(responses);
    let device_map = make_device_map(&[("FCW1", "10.0.0.1"), ("FCW2", "10.0.0.2")]);

    let mut cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );
    cfg.direct = false;
    cfg.target_cursor_branch = Some("main-cursor".to_string());

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("cursor mode should succeed");

    // Cursor should have advanced through 2 steps (C2 and C3)
    assert_eq!(
        summary.cursor_steps_completed, 2,
        "expected 2 cursor steps, got {}",
        summary.cursor_steps_completed
    );

    // Both devices should eventually be updated
    assert!(
        summary.devices_changed.contains(&"FCW1".to_string()),
        "FCW1 should be changed after cursor steps, got: {:?}",
        summary.devices_changed
    );
    assert!(
        summary.devices_changed.contains(&"FCW2".to_string()),
        "FCW2 should be changed after cursor steps, got: {:?}",
        summary.devices_changed
    );

    // Verify cursor branch has advanced to HEAD of main
    let main_head = {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "main"])
            .current_dir(target_td.path())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let cursor_head = {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "main-cursor"])
            .current_dir(target_td.path())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    assert_eq!(
        main_head, cursor_head,
        "cursor branch should have advanced to main HEAD"
    );
}

// ---------------------------------------------------------------------------
// Test 6: Stop on ad-hoc changes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_stop_on_adhoc_changes() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Target config
    setup_target_repo(
        target_td.path(),
        "main",
        &[("FCW1.cfg", &ios_cfg("FCW1-target"))],
    );
    // Current-configs has "version X"
    setup_current_repo(
        current_td.path(),
        "current",
        &[("FCW1.cfg", &ios_cfg("FCW1-stored"))],
    );

    let initial_commits = count_commits(current_td.path(), "current");

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // Mock device returns a DIFFERENT config (ad-hoc change = "FCW1-adhoc")
    let mut responses = HashMap::new();
    responses.insert(
        "10.0.0.1".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW1-adhoc"), "IOS 15.2"),
    );
    let connector = build_mock_connector(responses);
    let device_map = make_device_map(&[("FCW1", "10.0.0.1")]);

    let mut cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );
    cfg.stop_on_adhoc_changes = true;

    let result = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo).await;

    // Should return AdhocChangesDetected error
    match result {
        Err(aycfgapply::orchestrator::OrchestratorError::AdhocChangesDetected(serials)) => {
            assert!(
                serials.contains(&"FCW1".to_string()),
                "FCW1 should be in adhoc serials"
            );
        }
        other => panic!("Expected AdhocChangesDetected, got: {:?}", other),
    }

    // Ad-hoc changes detected before any apply step — no new commits should be made.
    let commits_after = count_commits(current_td.path(), "current");
    assert_eq!(
        commits_after, initial_commits,
        "ad-hoc changes should not be committed (was {initial_commits}, now {commits_after})"
    );
}

// ---------------------------------------------------------------------------
// Test 7: Dry-run — no config application
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_dry_run_no_application() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    setup_target_repo(
        target_td.path(),
        "main",
        &[("FCW1.cfg", &ios_cfg("FCW1-new"))],
    );
    setup_current_repo(
        current_td.path(),
        "current",
        &[("FCW1.cfg", &ios_cfg("FCW1-old"))],
    );

    let initial_commits = count_commits(current_td.path(), "current");

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // Device returns "old" config
    let mut responses = HashMap::new();
    responses.insert(
        "10.0.0.1".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW1-old"), "IOS 15.2"),
    );
    let connector = build_mock_connector(responses);
    let device_map = make_device_map(&[("FCW1", "10.0.0.1")]);

    let mut cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );
    cfg.dry_run = true;

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("dry-run should succeed");

    // Dry-run: no application commits
    let final_commits = count_commits(current_td.path(), "current");
    // Phase 1 retrieval commits are allowed; what must NOT happen is an apply commit
    // The last commit message must NOT be "Apply config changes"
    let last_msg = head_commit_message(current_td.path());
    assert!(
        !last_msg.contains("Apply config changes"),
        "dry-run must not produce an apply commit, but got: {last_msg}"
    );

    // The summary's changed list should be empty (dry-run skips application)
    // or show that things were skipped, not applied
    assert!(
        summary.devices_changed.is_empty(),
        "dry-run should not mark devices as changed: {:?}",
        summary.devices_changed
    );

    let _ = final_commits; // used above
}

// ---------------------------------------------------------------------------
// Test 8: Empty delta — device skipped (configs already match)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_empty_delta_skips_device() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Target and current MATCH for FCW1 → empty delta
    let same_cfg = ios_cfg("FCW1-same");
    setup_target_repo(
        target_td.path(),
        "main",
        &[("FCW1.cfg", &same_cfg)],
    );
    setup_current_repo(
        current_td.path(),
        "current",
        &[("FCW1.cfg", &same_cfg)],
    );

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // The diff should be empty (same blob), so FCW1 is not even in the application set.
    // Use always_fail to confirm no connections are attempted.
    let connector = MockDeviceConnector::always_fail();
    let device_map = make_device_map(&[("FCW1", "10.0.0.1")]);

    let mut cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );
    // trust_current_configs: skip device retrieval and rely on the stored current configs.
    // This makes intent explicit and avoids dependence on blob OID content-addressing details.
    cfg.trust_current_configs = true;

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("should succeed with no changes");

    // FCW1 has empty delta — should not be in changed or failed
    assert!(
        summary.devices_changed.is_empty(),
        "no devices should be changed"
    );
    assert!(
        summary.devices_failed.is_empty(),
        "no devices should fail when delta is empty"
    );
}

// ---------------------------------------------------------------------------
// Test 9: Changes-dir — changelog files created
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_changes_dir_writes_changelogs() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();
    let changes_td = TempDir::new().unwrap();

    setup_target_repo(
        target_td.path(),
        "main",
        &[("FCW1.cfg", &ios_cfg("FCW1-new"))],
    );
    setup_current_repo(
        current_td.path(),
        "current",
        &[("FCW1.cfg", &ios_cfg("FCW1-old"))],
    );

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    let mut responses = HashMap::new();
    responses.insert(
        "10.0.0.1".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW1-old"), "IOS 15.2"),
    );
    let connector = build_mock_connector(responses);
    let device_map = make_device_map(&[("FCW1", "10.0.0.1")]);

    let mut cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );
    cfg.changes_dir = Some(changes_td.path().to_path_buf());

    let _summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("should succeed");

    // Verify changelog files were created in changes_dir
    let entries: Vec<_> = std::fs::read_dir(changes_td.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(
        !entries.is_empty(),
        "expected changelog file(s) in changes-dir, found none"
    );

    // Check that at least one file has the expected naming pattern: change-*.txt
    let has_change_file = entries.iter().any(|e| {
        let name = e.file_name();
        let name_str = name.to_string_lossy();
        name_str.starts_with("change-") && name_str.ends_with(".txt")
    });
    assert!(
        has_change_file,
        "expected a file matching 'change-*.txt', found: {:?}",
        entries.iter().map(|e| e.file_name()).collect::<Vec<_>>()
    );

    // Verify the changelog contains the serial number
    for entry in &entries {
        let content = std::fs::read_to_string(entry.path()).unwrap();
        if entry.file_name().to_string_lossy().starts_with("change-") {
            assert!(
                content.contains("FCW1"),
                "changelog should contain the serial number FCW1"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Test 10: Non-linear history rejected before device contact
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_nonlinear_history_rejected() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Build a merge commit between cursor and latest.
    // Use separate files for main and side so there's no content conflict.
    init_repo_with_branch(target_td.path(), "main");
    add_and_commit(
        target_td.path(),
        &[("FCW1.cfg", &ios_cfg("FCW1-v1")), ("FCW2.cfg", &ios_cfg("FCW2-v1"))],
        "C1: initial",
    );

    // Create a side branch and modify FCW2 only (separate file, no conflict)
    run_git(target_td.path(), &["checkout", "-b", "side"]);
    add_and_commit(
        target_td.path(),
        &[("FCW2.cfg", &ios_cfg("FCW2-side"))],
        "side commit",
    );

    // Back to main, modify FCW1 only (separate file, no conflict)
    run_git(target_td.path(), &["checkout", "main"]);
    add_and_commit(
        target_td.path(),
        &[("FCW1.cfg", &ios_cfg("FCW1-v2"))],
        "C2: main update",
    );

    // Merge side into main — no conflict since they touch different files
    run_git(
        target_td.path(),
        &["merge", "--no-ff", "side", "-m", "Merge side"],
    );

    // Record cursor at C1 (before the merge)
    let c1_oid = {
        let out = std::process::Command::new("git")
            .args(["rev-list", "--max-parents=0", "HEAD"])
            .current_dir(target_td.path())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    run_git(
        target_td.path(),
        &["branch", "main-cursor", &c1_oid],
    );

    setup_current_repo(
        current_td.path(),
        "current",
        &[
            ("FCW1.cfg", &ios_cfg("FCW1-v1")),
            ("FCW2.cfg", &ios_cfg("FCW2-v1")),
        ],
    );

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // Connector should never be called (validation is pre-device-contact)
    let connector = MockDeviceConnector::always_fail();
    let device_map = make_device_map(&[("FCW1", "10.0.0.1"), ("FCW2", "10.0.0.2")]);

    let mut cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );
    cfg.direct = false;
    cfg.target_cursor_branch = Some("main-cursor".to_string());

    let result = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo).await;

    // Should fail with a git error (non-linear history)
    match result {
        Err(aycfgapply::orchestrator::OrchestratorError::Git(ref e)) => {
            let msg = e.to_string();
            assert!(
                msg.contains("Non-linear") || msg.contains("linear"),
                "expected non-linear history error, got: {msg}"
            );
        }
        other => panic!("Expected Git(NonLinearHistory) error, got: {:?}", other),
    }
}

// ---------------------------------------------------------------------------
// Test 11: Zero devices after filter — exit code 0
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_zero_devices_after_filter() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Target has FCW1
    setup_target_repo(
        target_td.path(),
        "main",
        &[("FCW1.cfg", &ios_cfg("FCW1-target"))],
    );
    setup_current_repo(
        current_td.path(),
        "current",
        &[("FCW1.cfg", &ios_cfg("FCW1-old"))],
    );

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // Connector should never be called
    let connector = MockDeviceConnector::always_fail();
    // Device map: FCW1 is in registry
    let device_map = make_device_map(&[("FCW1", "10.0.0.1")]);

    let mut cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );
    // Filter to a serial that does NOT exist in the target repo
    cfg.only_devices = Some(vec!["FCW_NONEXISTENT_SERIAL".to_string()]);

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("should succeed with nothing to do");

    // Nothing to do — all devices filtered out
    assert!(
        summary.devices_changed.is_empty(),
        "no devices should be changed"
    );
    assert!(
        summary.devices_failed.is_empty(),
        "no devices should fail"
    );
}

// ---------------------------------------------------------------------------
// Test 12: Post-apply mismatch warning
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_post_apply_mismatch_warning() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Target says FCW1-new, current has FCW1-old
    setup_target_repo(
        target_td.path(),
        "main",
        &[("FCW1.cfg", &ios_cfg("FCW1-new"))],
    );
    setup_current_repo(
        current_td.path(),
        "current",
        &[("FCW1.cfg", &ios_cfg("FCW1-old"))],
    );

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // Mock: device returns "FCW1-old" on ALL calls (retrieval AND post-apply).
    // After config_atomic, show running-config still returns "old" — this causes
    // a post-apply mismatch with the target "FCW1-new".
    let mut responses = HashMap::new();
    responses.insert(
        "10.0.0.1".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW1-old"), "IOS 15.2"),
    );
    let connector = build_mock_connector(responses);
    let device_map = make_device_map(&[("FCW1", "10.0.0.1")]);

    let cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("should succeed despite mismatch");

    // Device should still be marked as changed (not failed)
    assert!(
        summary.devices_changed.contains(&"FCW1".to_string()),
        "FCW1 should be in changed list even with mismatch"
    );
    assert!(
        summary.devices_failed.is_empty(),
        "mismatch should not mark device as failed"
    );

    // Warning should appear in summary
    let has_mismatch_warning = summary
        .warnings
        .iter()
        .any(|w| w.contains("mismatch") && w.contains("FCW1"));
    assert!(
        has_mismatch_warning,
        "expected post-apply mismatch warning in summary, got: {:?}",
        summary.warnings
    );
}

// ---------------------------------------------------------------------------
// Test 13 (A6): Serial in target-configs but not in device registry is skipped
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_e2e_serial_not_in_registry() {
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Target-configs has FCW1 (known) and FCW_UNKNOWN (not in registry)
    setup_target_repo(
        target_td.path(),
        "main",
        &[
            ("FCW1.cfg", &ios_cfg("FCW1-target")),
            ("FCW_UNKNOWN.cfg", &ios_cfg("FCW-UNKNOWN-target")),
        ],
    );
    // Current-configs has old config for FCW1 only
    setup_current_repo(
        current_td.path(),
        "current",
        &[("FCW1.cfg", &ios_cfg("FCW1-old"))],
    );

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    // Device map only contains FCW1 — FCW_UNKNOWN is not registered
    let mut responses = HashMap::new();
    responses.insert(
        "10.0.0.1".to_string(),
        MockDeviceResponses::new(&ios_cfg("FCW1-old"), "IOS 15.2")
            .with_post_apply_running_config(ios_cfg("FCW1-target")),
    );
    let connector = build_mock_connector(responses);
    let device_map = make_device_map(&[("FCW1", "10.0.0.1")]);

    let cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("should succeed even with unknown serial in target-configs");

    // FCW1 should be changed
    assert!(
        summary.devices_changed.contains(&"FCW1".to_string()),
        "FCW1 should be changed, got: {:?}",
        summary.devices_changed
    );

    // FCW_UNKNOWN should be skipped with "not in registry" reason
    let unknown_skipped = summary
        .devices_skipped
        .iter()
        .any(|(s, r)| s == "FCW_UNKNOWN" && r.contains("not in registry"));
    assert!(
        unknown_skipped,
        "FCW_UNKNOWN should be skipped with 'not in registry' reason, got skipped: {:?}",
        summary.devices_skipped
    );

    // FCW_UNKNOWN must not appear as changed or failed
    assert!(
        !summary.devices_changed.contains(&"FCW_UNKNOWN".to_string()),
        "FCW_UNKNOWN should not be in changed list"
    );
    assert!(
        !summary.devices_failed.iter().any(|(s, _)| s == "FCW_UNKNOWN"),
        "FCW_UNKNOWN should not be in failed list"
    );
}

// ---------------------------------------------------------------------------
// Test 13: registry::load_device_registry wired into the orchestrator
//
// Verifies that the registry→orchestrator path works end-to-end:
// load_device_registry([]) returns an empty map, which the orchestrator
// handles gracefully (empty universe → all devices skipped → clean exit).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_registry_empty_urls_wires_into_orchestrator() {
    // Step 1: load_device_registry with no URLs must return an empty map.
    let device_map = registry::load_device_registry(&[])
        .await
        .expect("load_device_registry with empty URLs should succeed");
    assert!(
        device_map.is_empty(),
        "empty URL list should yield empty device map"
    );

    // Step 2: feed that map into the orchestrator — it should succeed with an
    // empty summary (no devices to process).
    let target_td = TempDir::new().unwrap();
    let current_td = TempDir::new().unwrap();

    // Even with no devices the orchestrator still needs valid repos / branches.
    setup_target_repo(target_td.path(), "main", &[("FCW1.cfg", &ios_cfg("FCW1"))]);
    setup_current_repo(current_td.path(), "current", &[]);

    let target_repo = open_ts_repo(target_td.path());
    let current_repo = open_ts_repo(current_td.path());

    let connector = build_mock_connector(HashMap::new());
    let cfg = default_config(
        target_td.path().to_path_buf(),
        current_td.path().to_path_buf(),
        "main",
        "current",
    );

    let summary = run_orchestrator(cfg, &connector, device_map, &target_repo, &current_repo)
        .await
        .expect("orchestrator should succeed with empty device map");

    assert!(
        summary.devices_changed.is_empty(),
        "no devices should be changed when registry is empty"
    );
    assert!(
        summary.devices_failed.is_empty(),
        "no devices should fail when registry is empty"
    );
}
