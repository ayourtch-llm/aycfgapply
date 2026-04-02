//! Phase 2: Apply config deltas to devices and verify post-apply state.

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::Duration;

use futures::future::join_all;
use tracing::{info, warn};

use crate::changelog::{write_changelog, ChangeLogParams};
use crate::cli::ConnectionType;
use crate::connector::{ChangeSafety, DeviceConnector};
use crate::normalize::{normalize_config, normalize_target_config, validate_target_config};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// One device's pending change to be applied.
#[derive(Debug, Clone)]
pub struct DeviceChange {
    pub serial: String,
    pub ip: String,
    pub hostname: Option<String>,
    pub target_config: String,
    pub current_config: String,
    pub show_version: Option<String>,
    pub delta: String,
}

/// Outcome of applying a change to a single device.
#[derive(Debug)]
pub enum ApplyResult {
    Applied {
        serial: String,
        post_config: String,
        mismatch: bool,
    },
    Skipped {
        serial: String,
        reason: String,
    },
    Failed {
        serial: String,
        error: String,
    },
}

impl ApplyResult {
    pub fn serial(&self) -> &str {
        match self {
            ApplyResult::Applied { serial, .. } => serial,
            ApplyResult::Skipped { serial, .. } => serial,
            ApplyResult::Failed { serial, .. } => serial,
        }
    }
}

// ---------------------------------------------------------------------------
// confirm_interactive
// ---------------------------------------------------------------------------

/// Display delta and prompt the user for confirmation.
///
/// Returns `true` only if the user types `y` or `yes` (case-insensitive).
/// This function is NOT called when `--dry-run` is active.
pub fn confirm_interactive(serial: &str, hostname: Option<&str>, ip: &str, delta: &str) -> bool {
    println!("{delta}");

    let hostname_part = hostname
        .map(|h| format!(" [{h}]"))
        .unwrap_or_default();
    print!("Apply this change to {serial}{hostname_part} ({ip})? [y/N]: ");
    let _ = io::stdout().flush();

    let stdin = io::stdin();
    let mut line = String::new();
    if stdin.lock().read_line(&mut line).is_err() {
        return false;
    }
    let answer = line.trim().to_ascii_lowercase();
    answer == "y" || answer == "yes"
}

// ---------------------------------------------------------------------------
// apply_device_change
// ---------------------------------------------------------------------------

/// Apply `change.delta` to the device via a fresh connection (Connection 2).
///
/// Steps:
/// 1. Connect to device.
/// 2. `config_atomic(delta, safety)`.
/// 3. `show running-config` for post-apply retrieval.
/// 4. Post-apply verification (normalize both sides, strip blank lines, compare).
/// 5. Disconnect.
///
/// On any failure, returns `ApplyResult::Failed`.
pub async fn apply_device_change(
    connector: &dyn DeviceConnector,
    change: &DeviceChange,
    safety: ChangeSafety,
    conntype: ConnectionType,
    username: &str,
    password: &str,
    connect_timeout: Duration,
    cmd_timeout: Duration,
) -> ApplyResult {
    // Step 1: Connect
    let mut session = match connector
        .connect(
            &change.ip,
            conntype,
            username,
            password,
            connect_timeout,
            cmd_timeout,
        )
        .await
    {
        Ok(s) => s,
        Err(e) => {
            return ApplyResult::Failed {
                serial: change.serial.clone(),
                error: format!("connect failed: {e}"),
            }
        }
    };

    // Step 2: Apply delta
    if let Err(e) = session.config_atomic(&change.delta, safety).await {
        let _ = session.disconnect().await;
        return ApplyResult::Failed {
            serial: change.serial.clone(),
            error: format!("config_atomic failed: {e}"),
        };
    }

    // Step 3: Retrieve post-change config
    let post_config = match session.run_cmd("show running-config").await {
        Ok(out) => out,
        Err(e) => {
            let _ = session.disconnect().await;
            return ApplyResult::Failed {
                serial: change.serial.clone(),
                error: format!("post-apply show running-config failed: {e}"),
            };
        }
    };

    // Step 4: Disconnect (best-effort)
    let _ = session.disconnect().await;

    // Step 5: Post-apply verification
    let norm_post = normalize_config(&post_config);
    let norm_target = normalize_target_config(&change.target_config);
    let mismatch = norm_post != norm_target;

    if mismatch {
        warn!("Post-apply config mismatch for {}", change.serial);
    } else {
        info!("Post-apply verification passed for {}", change.serial);
    }

    ApplyResult::Applied {
        serial: change.serial.clone(),
        post_config,
        mismatch,
    }
}

// ---------------------------------------------------------------------------
// Options for process_application_batch
// ---------------------------------------------------------------------------

/// Options controlling batch processing behavior.
pub struct BatchOptions<'a> {
    pub interactive: bool,
    pub dry_run: bool,
    pub changes_dir: Option<&'a Path>,
    pub safety: ChangeSafety,
    pub conntype: ConnectionType,
    pub username: &'a str,
    pub password: &'a str,
    pub connect_timeout: Duration,
    pub cmd_timeout: Duration,
    /// Number of devices to process concurrently within each batch.
    /// When `1`, behaviour is identical to the original sequential implementation.
    pub batch_size: usize,
}

// ---------------------------------------------------------------------------
// process_application_batch
// ---------------------------------------------------------------------------

/// Process a batch of device changes, with optional intra-batch concurrency.
///
/// For each device:
/// 1. Skip if delta is empty or target config is invalid.
/// 2. Interactive prompt (if enabled and not dry-run) — always serial.
/// 3. Write changelog (if changes_dir is set).
/// 4. Dry-run: display delta, skip application.
/// 5. Apply via `apply_device_change`.
///
/// When `opts.batch_size > 1` and the run is non-interactive and non-dry-run,
/// step 5 is executed concurrently for all devices that passed steps 1-3.
/// Interactive confirmation (step 2) is always performed serially.
pub async fn process_application_batch(
    changes: &[DeviceChange],
    connector: &dyn DeviceConnector,
    opts: &BatchOptions<'_>,
    make_changelog_params: &dyn Fn(&DeviceChange) -> ChangeLogParams,
) -> Vec<ApplyResult> {
    let batch_size = opts.batch_size.max(1);

    // --- Serial pre-processing pass ---
    // Validates, handles empty deltas, interactive prompts, changelogs, dry-run.
    // Produces either an early ApplyResult (Skipped) or a DeviceChange to apply.
    let mut early_results: Vec<(usize, ApplyResult)> = Vec::new();
    let mut to_apply: Vec<(usize, &DeviceChange)> = Vec::new();

    for (idx, change) in changes.iter().enumerate() {
        let serial = &change.serial;

        // Step 1a: Validate target config — skip with warning if invalid
        if !validate_target_config(&change.target_config) {
            warn!("Target config for {serial} failed validation — skipping");
            early_results.push((idx, ApplyResult::Skipped {
                serial: serial.clone(),
                reason: "target config failed validation".to_string(),
            }));
            continue;
        }

        // Step 1b: Empty delta → already matches, skip
        if change.delta.trim().is_empty() {
            info!("No changes needed for {serial}");
            early_results.push((idx, ApplyResult::Skipped {
                serial: serial.clone(),
                reason: "no changes needed (empty delta)".to_string(),
            }));
            continue;
        }

        // Step 2: Interactive confirmation (suppressed by dry-run) — always serial
        if opts.interactive && !opts.dry_run {
            let confirmed = confirm_interactive(
                serial,
                change.hostname.as_deref(),
                &change.ip,
                &change.delta,
            );
            if !confirmed {
                early_results.push((idx, ApplyResult::Skipped {
                    serial: serial.clone(),
                    reason: "user declined interactive confirmation".to_string(),
                }));
                continue;
            }
        }

        // Step 3: Write changelog
        if let Some(changes_dir) = opts.changes_dir {
            let mut params = make_changelog_params(change);
            // B2: enforce dry_run from opts so the log always reflects actual run mode
            params.dry_run = opts.dry_run;
            match write_changelog(changes_dir, serial, &params) {
                Ok(path) => info!("Wrote changelog for {serial}: {}", path.display()),
                Err(e) => warn!("Failed to write changelog for {serial}: {e}"),
            }
        }

        // Step 4: Dry-run → display and skip
        if opts.dry_run {
            println!("DRY RUN — delta for {serial}:\n{}", change.delta);
            early_results.push((idx, ApplyResult::Skipped {
                serial: serial.clone(),
                reason: "dry-run".to_string(),
            }));
            continue;
        }

        to_apply.push((idx, change));
    }

    // --- Parallel application pass ---
    // Process to_apply in sub-chunks of batch_size using join_all.
    let mut apply_results: Vec<(usize, ApplyResult)> = Vec::new();

    for chunk in to_apply.chunks(batch_size) {
        let futures: Vec<_> = chunk
            .iter()
            .map(|(idx, change)| {
                let idx = *idx;
                async move {
                    let result = apply_device_change(
                        connector,
                        change,
                        opts.safety.clone(),
                        opts.conntype.clone(),
                        opts.username,
                        opts.password,
                        opts.connect_timeout,
                        opts.cmd_timeout,
                    )
                    .await;
                    (idx, result)
                }
            })
            .collect();

        let chunk_results = join_all(futures).await;
        apply_results.extend(chunk_results);
    }

    // --- Merge results in original device order ---
    let total = changes.len();
    let mut ordered: Vec<Option<ApplyResult>> = (0..total).map(|_| None).collect();
    for (idx, r) in early_results {
        ordered[idx] = Some(r);
    }
    for (idx, r) in apply_results {
        ordered[idx] = Some(r);
    }
    debug_assert!(
        ordered.iter().all(|o| o.is_some()),
        "BUG: not all devices produced a result"
    );
    ordered.into_iter().flatten().collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changelog::ChangeLogParams;
    use crate::connector::{MockDeviceConnector, MockDeviceResponses};
    use std::collections::HashMap;

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn conn_type() -> ConnectionType {
        ConnectionType::Ssh
    }

    fn timeouts() -> (Duration, Duration) {
        (Duration::from_secs(5), Duration::from_secs(5))
    }

    fn make_change(serial: &str, ip: &str, delta: &str, target: &str, current: &str) -> DeviceChange {
        DeviceChange {
            serial: serial.to_string(),
            ip: ip.to_string(),
            hostname: Some(format!("router-{serial}")),
            target_config: target.to_string(),
            current_config: current.to_string(),
            show_version: None,
            delta: delta.to_string(),
        }
    }

    fn dummy_changelog_params(change: &DeviceChange) -> ChangeLogParams {
        ChangeLogParams {
            serial: change.serial.clone(),
            hostname: change.hostname.clone(),
            ip: change.ip.clone(),
            target_repo_path: "/target".to_string(),
            target_branch: "main".to_string(),
            target_commit_oid: "a".repeat(40),
            target_commit_message: "test commit".to_string(),
            current_repo_path: "/current".to_string(),
            current_branch: "current-latest".to_string(),
            current_commit_oid: "b".repeat(40),
            current_commit_message: "record changes".to_string(),
            mode: "direct".to_string(),
            rebuild: false,
            bounce: false,
            safety: "none".to_string(),
            dry_run: false,
            delta: change.delta.clone(),
        }
    }

    // ── apply_device_change ───────────────────────────────────────────────────

    #[tokio::test]
    async fn test_apply_success_returns_applied() {
        let post = "version 15.2\nhostname R2\nend\n";
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(post, "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(map);

        let target = "version 15.2\nhostname R2\nend\n";
        let current = "version 15.2\nhostname R1\nend\n";
        let change = make_change("FCW1", "10.0.0.1", "hostname R2\n", target, current);

        let (ct, xt) = timeouts();
        let result = apply_device_change(
            &connector,
            &change,
            ChangeSafety::None,
            conn_type(),
            "admin",
            "pass",
            ct,
            xt,
        )
        .await;

        match result {
            ApplyResult::Applied { serial, mismatch, .. } => {
                assert_eq!(serial, "FCW1");
                assert!(!mismatch, "Expected no mismatch when configs match");
            }
            other => panic!("Expected Applied, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_apply_mismatch_detected() {
        // Post-apply config differs from target → mismatch = true
        let post = "version 15.2\nhostname UNEXPECTED\nend\n";
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(post, "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(map);

        let target = "version 15.2\nhostname R2\nend\n";
        let current = "version 15.2\nhostname R1\nend\n";
        let change = make_change("FCW1", "10.0.0.1", "hostname R2\n", target, current);

        let (ct, xt) = timeouts();
        let result = apply_device_change(
            &connector,
            &change,
            ChangeSafety::None,
            conn_type(),
            "u",
            "p",
            ct,
            xt,
        )
        .await;

        match result {
            ApplyResult::Applied { mismatch, .. } => {
                assert!(mismatch, "Expected mismatch flag to be set");
            }
            other => panic!("Expected Applied, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_apply_connect_failure_returns_failed() {
        let connector = MockDeviceConnector::always_fail();
        let change = make_change("FCW1", "any-ip", "hostname R2\n", "hostname R2\n", "hostname R1\n");
        let (ct, xt) = timeouts();
        let result = apply_device_change(
            &connector,
            &change,
            ChangeSafety::None,
            conn_type(),
            "u",
            "p",
            ct,
            xt,
        )
        .await;

        match result {
            ApplyResult::Failed { serial, error } => {
                assert_eq!(serial, "FCW1");
                assert!(error.contains("connect failed"), "error: {error}");
            }
            other => panic!("Expected Failed, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_apply_cmd_error_returns_failed() {
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("", "").with_cmd_error("command timeout"),
        );
        let connector = MockDeviceConnector::new(map);
        let change = make_change("FCW1", "10.0.0.1", "hostname R2\n", "hostname R2\n", "hostname R1\n");
        let (ct, xt) = timeouts();
        let result = apply_device_change(
            &connector,
            &change,
            ChangeSafety::None,
            conn_type(),
            "u",
            "p",
            ct,
            xt,
        )
        .await;

        match result {
            ApplyResult::Failed { error, .. } => {
                assert!(
                    error.contains("config_atomic failed") || error.contains("command timeout"),
                    "unexpected error: {error}"
                );
            }
            other => panic!("Expected Failed, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_apply_post_config_stored_in_result() {
        let post = "version 15.2\nhostname R2\nend\n";
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(post, "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(map);
        let change = make_change("FCW1", "10.0.0.1", "hostname R2\n", post, "hostname R1\n");
        let (ct, xt) = timeouts();
        let result = apply_device_change(
            &connector,
            &change,
            ChangeSafety::None,
            conn_type(),
            "u",
            "p",
            ct,
            xt,
        )
        .await;

        match result {
            ApplyResult::Applied { post_config, .. } => {
                assert_eq!(post_config, post);
            }
            other => panic!("Expected Applied, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_apply_with_delayed_reload_safety() {
        let post = "version 15.2\nhostname R2\nend\n";
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(post, "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(map);
        let change = make_change("FCW1", "10.0.0.1", "hostname R2\n", post, "hostname R1\n");
        let (ct, xt) = timeouts();
        let result = apply_device_change(
            &connector,
            &change,
            ChangeSafety::DelayedReload { minutes: 5 },
            conn_type(),
            "u",
            "p",
            ct,
            xt,
        )
        .await;

        assert!(
            matches!(result, ApplyResult::Applied { .. }),
            "Expected Applied"
        );
    }

    // ── process_application_batch ─────────────────────────────────────────────

    #[tokio::test]
    async fn test_batch_invalid_target_config_is_skipped() {
        let connector = MockDeviceConnector::always_fail(); // should never be called
        // Empty target config fails validate_target_config
        let change = make_change("FCW1", "10.0.0.1", "hostname R2\n", "", "hostname R1\n");
        let opts = BatchOptions {
            interactive: false,
            dry_run: false,
            changes_dir: None,
            safety: ChangeSafety::None,
            conntype: conn_type(),
            username: "u",
            password: "p",
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 1,
        };
        let results = process_application_batch(
            &[change],
            &connector,
            &opts,
            &dummy_changelog_params,
        )
        .await;

        assert_eq!(results.len(), 1);
        match &results[0] {
            ApplyResult::Skipped { reason, .. } => {
                assert!(reason.contains("target config failed validation"), "reason: {reason}");
            }
            other => panic!("Expected Skipped, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_batch_empty_delta_is_skipped() {
        let connector = MockDeviceConnector::always_fail(); // should never be called
        let change = make_change("FCW1", "10.0.0.1", "", "hostname R1\n", "hostname R1\n");
        let opts = BatchOptions {
            interactive: false,
            dry_run: false,
            changes_dir: None,
            safety: ChangeSafety::None,
            conntype: conn_type(),
            username: "u",
            password: "p",
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 1,
        };
        let results = process_application_batch(
            &[change],
            &connector,
            &opts,
            &dummy_changelog_params,
        )
        .await;

        assert_eq!(results.len(), 1);
        match &results[0] {
            ApplyResult::Skipped { reason, .. } => {
                assert!(reason.contains("empty delta"), "reason: {reason}");
            }
            other => panic!("Expected Skipped, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_batch_dry_run_skips_without_connecting() {
        let connector = MockDeviceConnector::always_fail(); // no connects should happen
        let change = make_change("FCW1", "10.0.0.1", "hostname R2\n", "hostname R2\n", "hostname R1\n");
        let opts = BatchOptions {
            interactive: false,
            dry_run: true,
            changes_dir: None,
            safety: ChangeSafety::None,
            conntype: conn_type(),
            username: "u",
            password: "p",
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 1,
        };
        let results = process_application_batch(
            &[change],
            &connector,
            &opts,
            &dummy_changelog_params,
        )
        .await;

        assert_eq!(results.len(), 1);
        match &results[0] {
            ApplyResult::Skipped { reason, .. } => {
                assert_eq!(reason, "dry-run");
            }
            other => panic!("Expected Skipped(dry-run), got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_batch_dry_run_writes_changelog() {
        let dir = tempfile::tempdir().unwrap();
        let connector = MockDeviceConnector::always_fail();
        let change = make_change("FCW1", "10.0.0.1", "hostname R2\n", "hostname R2\n", "hostname R1\n");
        let opts = BatchOptions {
            interactive: false,
            dry_run: true,
            changes_dir: Some(dir.path()),
            safety: ChangeSafety::None,
            conntype: conn_type(),
            username: "u",
            password: "p",
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 1,
        };
        process_application_batch(
            &[change],
            &connector,
            &opts,
            &dummy_changelog_params,
        )
        .await;

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(entries.len(), 1, "Expected one changelog file");
    }

    #[tokio::test]
    async fn test_batch_applies_when_not_dry_run() {
        let post = "version 15.2\nhostname R2\nend\n";
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(post, "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(map);
        let change = make_change("FCW1", "10.0.0.1", "hostname R2\n", post, "hostname R1\n");
        let opts = BatchOptions {
            interactive: false,
            dry_run: false,
            changes_dir: None,
            safety: ChangeSafety::None,
            conntype: conn_type(),
            username: "u",
            password: "p",
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 1,
        };
        let results = process_application_batch(
            &[change],
            &connector,
            &opts,
            &dummy_changelog_params,
        )
        .await;

        assert_eq!(results.len(), 1);
        assert!(
            matches!(results[0], ApplyResult::Applied { .. }),
            "Expected Applied"
        );
    }

    #[tokio::test]
    async fn test_batch_multiple_devices_all_processed() {
        let post = "version 15.2\nhostname R2\nend\n";
        let mut map = HashMap::new();
        for ip in &["10.0.0.1", "10.0.0.2", "10.0.0.3"] {
            map.insert(ip.to_string(), MockDeviceResponses::new(post, "IOS 15.2"));
        }
        let connector = MockDeviceConnector::new(map);
        let changes = vec![
            make_change("FCW1", "10.0.0.1", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW2", "10.0.0.2", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW3", "10.0.0.3", "hostname R2\n", post, "hostname R1\n"),
        ];
        let opts = BatchOptions {
            interactive: false,
            dry_run: false,
            changes_dir: None,
            safety: ChangeSafety::None,
            conntype: conn_type(),
            username: "u",
            password: "p",
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 1,
        };
        let results = process_application_batch(
            &changes,
            &connector,
            &opts,
            &dummy_changelog_params,
        )
        .await;

        assert_eq!(results.len(), 3);
        for r in &results {
            assert!(
                matches!(r, ApplyResult::Applied { .. }),
                "Expected all Applied, got {:?}",
                r.serial()
            );
        }
    }

    #[tokio::test]
    async fn test_batch_failure_continues_to_next_device() {
        let post = "version 15.2\nhostname R2\nend\n";
        let mut map = HashMap::new();
        // FCW1 → connect error, FCW2 → success
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("refused"),
        );
        map.insert("10.0.0.2".to_string(), MockDeviceResponses::new(post, "IOS"));
        let connector = MockDeviceConnector::new(map);
        let changes = vec![
            make_change("FCW1", "10.0.0.1", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW2", "10.0.0.2", "hostname R2\n", post, "hostname R1\n"),
        ];
        let opts = BatchOptions {
            interactive: false,
            dry_run: false,
            changes_dir: None,
            safety: ChangeSafety::None,
            conntype: conn_type(),
            username: "u",
            password: "p",
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 1,
        };
        let results = process_application_batch(
            &changes,
            &connector,
            &opts,
            &dummy_changelog_params,
        )
        .await;

        assert_eq!(results.len(), 2);
        assert!(matches!(results[0], ApplyResult::Failed { .. }), "FCW1 should fail");
        assert!(matches!(results[1], ApplyResult::Applied { .. }), "FCW2 should apply");
    }

    // ── batch_size > 1 parallel application ──────────────────────────────────

    #[tokio::test]
    async fn test_batch_size_1_four_devices_sequential_compat() {
        // batch_size=1 must give results for all 4 devices (backward compat)
        let post = "version 15.2\nhostname R2\nend\n";
        let mut map = HashMap::new();
        for ip in &["10.0.0.1", "10.0.0.2", "10.0.0.3", "10.0.0.4"] {
            map.insert(ip.to_string(), MockDeviceResponses::new(post, "IOS 15.2"));
        }
        let connector = MockDeviceConnector::new(map);
        let changes = vec![
            make_change("FCW1", "10.0.0.1", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW2", "10.0.0.2", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW3", "10.0.0.3", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW4", "10.0.0.4", "hostname R2\n", post, "hostname R1\n"),
        ];
        let opts = BatchOptions {
            interactive: false,
            dry_run: false,
            changes_dir: None,
            safety: ChangeSafety::None,
            conntype: conn_type(),
            username: "u",
            password: "p",
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 1,
        };
        let results = process_application_batch(
            &changes,
            &connector,
            &opts,
            &dummy_changelog_params,
        )
        .await;

        assert_eq!(results.len(), 4);
        for r in &results {
            assert!(
                matches!(r, ApplyResult::Applied { .. }),
                "Expected Applied, got {:?}",
                r.serial()
            );
        }
    }

    #[tokio::test]
    async fn test_batch_size_2_four_devices_all_processed() {
        // batch_size=2 with 4 devices should still return 4 results
        let post = "version 15.2\nhostname R2\nend\n";
        let mut map = HashMap::new();
        for ip in &["10.0.0.1", "10.0.0.2", "10.0.0.3", "10.0.0.4"] {
            map.insert(ip.to_string(), MockDeviceResponses::new(post, "IOS 15.2"));
        }
        let connector = MockDeviceConnector::new(map);
        let changes = vec![
            make_change("FCW1", "10.0.0.1", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW2", "10.0.0.2", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW3", "10.0.0.3", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW4", "10.0.0.4", "hostname R2\n", post, "hostname R1\n"),
        ];
        let opts = BatchOptions {
            interactive: false,
            dry_run: false,
            changes_dir: None,
            safety: ChangeSafety::None,
            conntype: conn_type(),
            username: "u",
            password: "p",
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 2,
        };
        let results = process_application_batch(
            &changes,
            &connector,
            &opts,
            &dummy_changelog_params,
        )
        .await;

        assert_eq!(results.len(), 4);
        // Verify results are in original input order (join_all guarantees this)
        assert_eq!(results[0].serial(), "FCW1");
        assert_eq!(results[1].serial(), "FCW2");
        assert_eq!(results[2].serial(), "FCW3");
        assert_eq!(results[3].serial(), "FCW4");
    }

    #[tokio::test]
    async fn test_batch_size_2_mixed_success_failure() {
        // batch_size=2: FCW1 fails, FCW2 succeeds, FCW3 succeeds, FCW4 fails
        let post = "version 15.2\nhostname R2\nend\n";
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("refused"),
        );
        map.insert("10.0.0.2".to_string(), MockDeviceResponses::new(post, "IOS"));
        map.insert("10.0.0.3".to_string(), MockDeviceResponses::new(post, "IOS"));
        map.insert(
            "10.0.0.4".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("refused"),
        );
        let connector = MockDeviceConnector::new(map);
        let changes = vec![
            make_change("FCW1", "10.0.0.1", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW2", "10.0.0.2", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW3", "10.0.0.3", "hostname R2\n", post, "hostname R1\n"),
            make_change("FCW4", "10.0.0.4", "hostname R2\n", post, "hostname R1\n"),
        ];
        let opts = BatchOptions {
            interactive: false,
            dry_run: false,
            changes_dir: None,
            safety: ChangeSafety::None,
            conntype: conn_type(),
            username: "u",
            password: "p",
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 2,
        };
        let results = process_application_batch(
            &changes,
            &connector,
            &opts,
            &dummy_changelog_params,
        )
        .await;

        assert_eq!(results.len(), 4);
        let applied: Vec<_> = results.iter().filter(|r| matches!(r, ApplyResult::Applied { .. })).collect();
        let failed: Vec<_> = results.iter().filter(|r| matches!(r, ApplyResult::Failed { .. })).collect();
        assert_eq!(applied.len(), 2, "expected 2 applied");
        assert_eq!(failed.len(), 2, "expected 2 failed");
    }

    // ── Post-apply verification normalization ─────────────────────────────────

    #[test]
    fn test_post_apply_verification_normalize_strips_header_from_post() {
        // normalize_config strips the header from device output
        let post_with_header = "Building configuration...\nversion 15.2\nhostname R2\nend\n";
        let norm = normalize_config(post_with_header);
        assert!(!norm.contains("Building configuration"));
        assert!(norm.contains("version 15.2"));
        assert!(norm.contains("hostname R2"));
    }

    #[test]
    fn test_post_apply_verification_normalize_target_no_header_stripping() {
        // normalize_target_config only strips `end` and blank lines
        let target = "version 15.2\nhostname R2\nend\n";
        let norm = normalize_target_config(target);
        assert!(norm.contains("version 15.2"));
        assert!(!norm.contains("end"));
    }

    #[test]
    fn test_post_apply_verification_blank_line_removal() {
        // Both sides strip blank lines, so blank-line-only differences don't trigger mismatch
        let post = "version 15.2\nhostname R2\nend\n";
        let target_with_blank = "version 15.2\nhostname R2\n\nend\n";
        let norm_post = normalize_config(post);
        let norm_target = normalize_target_config(target_with_blank);
        assert_eq!(norm_post, norm_target, "blank line difference should be normalized away");
    }

    // ── ApplyResult helpers ──────────────────────────────────────────────────

    #[test]
    fn test_apply_result_serial_applied() {
        let r = ApplyResult::Applied {
            serial: "FCW1".to_string(),
            post_config: String::new(),
            mismatch: false,
        };
        assert_eq!(r.serial(), "FCW1");
    }

    #[test]
    fn test_apply_result_serial_skipped() {
        let r = ApplyResult::Skipped {
            serial: "FCW2".to_string(),
            reason: "dry-run".to_string(),
        };
        assert_eq!(r.serial(), "FCW2");
    }

    #[test]
    fn test_apply_result_serial_failed() {
        let r = ApplyResult::Failed {
            serial: "FCW3".to_string(),
            error: "oops".to_string(),
        };
        assert_eq!(r.serial(), "FCW3");
    }
}
