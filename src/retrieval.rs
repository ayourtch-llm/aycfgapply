//! Phase 1: Retrieve running configs from devices and detect ad-hoc changes.

use std::time::Duration;

use futures::future::join_all;

use crate::cli::ConnectionType;
use crate::connector::DeviceConnector;
use crate::git_ops::{self, ThreadSafeRepo};
use crate::normalize::{normalize_for_comparison, parse_hostname};

// Re-export ChangeSafety so callers don't need to import connector directly.
#[allow(unused_imports)]
pub use crate::connector::ChangeSafety;

// ---------------------------------------------------------------------------
// DeviceState
// ---------------------------------------------------------------------------

/// The result of successfully retrieving state from a single device.
#[derive(Debug, Clone)]
pub struct DeviceState {
    /// Device serial number.
    pub serial: String,
    /// IP address used to reach the device.
    pub ip: String,
    /// Raw `show running-config` output.
    pub running_config: String,
    /// Raw `show version` output.
    pub show_version: String,
    /// Hostname parsed from the running config, if any.
    pub hostname: Option<String>,
}

// ---------------------------------------------------------------------------
// retrieve_device_configs
// ---------------------------------------------------------------------------

/// Retrieve running configs (and show version) from a list of devices.
///
/// `devices` is a slice of `(serial, ip)` pairs — the caller is responsible for
/// device-registry lookup and IP selection before calling this function.
///
/// When `batch_size` > 1, devices are retrieved in chunks using `join_all` for
/// concurrent retrieval within each chunk.  `batch_size=1` preserves the
/// original sequential behaviour exactly.
///
/// Returns:
/// - `(successful_states, failed)` where `failed` is `Vec<(serial, error_reason)>`.
pub async fn retrieve_device_configs(
    connector: &dyn DeviceConnector,
    devices: &[(String, String)], // (serial, ip)
    username: &str,
    password: &str,
    conn_type: ConnectionType,
    connect_timeout: Duration,
    cmd_timeout: Duration,
    batch_size: usize,
) -> (Vec<DeviceState>, Vec<(String, String)>) {
    let batch_size = batch_size.max(1);
    let mut successful = Vec::new();
    let mut failed = Vec::new();

    for chunk in devices.chunks(batch_size) {
        // Build one future per device in this chunk.
        let futures: Vec<_> = chunk
            .iter()
            .map(|(serial, ip)| retrieve_single_device(connector, serial, ip, username, password, conn_type.clone(), connect_timeout, cmd_timeout))
            .collect();

        // Poll all futures in this chunk concurrently (same executor thread — no Send required).
        let chunk_results = join_all(futures).await;

        for outcome in chunk_results {
            match outcome {
                Ok(state) => successful.push(state),
                Err((serial, reason)) => failed.push((serial, reason)),
            }
        }
    }

    (successful, failed)
}

/// Retrieve config from a single device. Returns `Ok(DeviceState)` on success or
/// `Err((serial, reason))` on any failure.
async fn retrieve_single_device(
    connector: &dyn DeviceConnector,
    serial: &str,
    ip: &str,
    username: &str,
    password: &str,
    conn_type: ConnectionType,
    connect_timeout: Duration,
    cmd_timeout: Duration,
) -> Result<DeviceState, (String, String)> {
    // Connect
    let mut session = connector
        .connect(ip, conn_type, username, password, connect_timeout, cmd_timeout)
        .await
        .map_err(|e| (serial.to_string(), format!("connect failed: {e}")))?;

    // show running-config
    let running_config = match session.run_cmd("show running-config").await {
        Ok(out) => out,
        Err(e) => {
            let _ = session.disconnect().await;
            return Err((serial.to_string(), format!("show running-config failed: {e}")));
        }
    };

    // Treat empty normalized config as a retrieval failure
    if normalize_for_comparison(&running_config).is_empty() {
        let _ = session.disconnect().await;
        return Err((serial.to_string(), "show running-config returned empty config".to_string()));
    }

    // show version
    let show_version = match session.run_cmd("show version").await {
        Ok(out) => out,
        Err(e) => {
            let _ = session.disconnect().await;
            return Err((serial.to_string(), format!("show version failed: {e}")));
        }
    };

    // Disconnect (best-effort)
    let _ = session.disconnect().await;

    // Parse hostname
    let hostname = parse_hostname(&running_config);

    Ok(DeviceState {
        serial: serial.to_string(),
        ip: ip.to_string(),
        running_config,
        show_version,
        hostname,
    })
}

// ---------------------------------------------------------------------------
// detect_adhoc_changes
// ---------------------------------------------------------------------------

/// Compare retrieved configs against what is stored in the repo.
///
/// For each `DeviceState`:
/// - If the `<serial>.cfg` file does not exist in `repo` at `branch`: mark as "newly retrieved".
/// - If it exists: normalize both sides and compare. If different: mark as "ad-hoc change".
///
/// Returns `(newly_retrieved_serials, adhoc_changed_serials, should_stop)`.
/// `should_stop` is `true` when `stop_on_adhoc` is set and at least one ad-hoc change was found.
pub fn detect_adhoc_changes(
    states: &[DeviceState],
    repo: &ThreadSafeRepo,
    branch: &str,
    stop_on_adhoc: bool,
) -> Result<(Vec<String>, Vec<String>, bool), git_ops::GitOpsError> {
    let mut newly_retrieved = Vec::new();
    let mut adhoc_changed = Vec::new();

    for state in states {
        let filename = format!("{}.cfg", state.serial);
        match git_ops::read_file_at_branch(repo, branch, &filename)? {
            None => {
                newly_retrieved.push(state.serial.clone());
            }
            Some(stored) => {
                let normalized_stored = normalize_for_comparison(&stored);
                let normalized_retrieved = normalize_for_comparison(&state.running_config);
                if normalized_stored != normalized_retrieved {
                    adhoc_changed.push(state.serial.clone());
                }
            }
        }
    }

    let should_stop = stop_on_adhoc && !adhoc_changed.is_empty();
    Ok((newly_retrieved, adhoc_changed, should_stop))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connector::{MockDeviceConnector, MockDeviceResponses};
    use std::collections::HashMap;
    use std::time::Duration;

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn ssh() -> ConnectionType {
        ConnectionType::Ssh
    }

    fn timeouts() -> (Duration, Duration) {
        (Duration::from_secs(5), Duration::from_secs(5))
    }

    fn make_connector(pairs: &[(&str, &str, &str)]) -> MockDeviceConnector {
        // pairs: (ip, running_config, show_version)
        let mut map = HashMap::new();
        for (ip, rc, sv) in pairs {
            map.insert(ip.to_string(), MockDeviceResponses::new(*rc, *sv));
        }
        MockDeviceConnector::new(map)
    }

    // ── retrieve_device_configs ───────────────────────────────────────────────

    #[tokio::test]
    async fn test_retrieve_single_device_success() {
        let connector = make_connector(&[("10.0.0.1", "version 15.2\nhostname R1\nend\n", "IOS 15.2")]);
        let devices = vec![("FCW1".to_string(), "10.0.0.1".to_string())];
        let (ct, xt) = timeouts();
        let (ok, fail) =
            retrieve_device_configs(&connector, &devices, "admin", "pass", ssh(), ct, xt, 1).await;
        assert_eq!(ok.len(), 1);
        assert!(fail.is_empty());
        assert_eq!(ok[0].serial, "FCW1");
        assert_eq!(ok[0].ip, "10.0.0.1");
        assert!(ok[0].running_config.contains("hostname R1"));
        assert!(ok[0].show_version.contains("IOS 15.2"));
    }

    #[tokio::test]
    async fn test_retrieve_parses_hostname() {
        let connector = make_connector(&[("10.0.0.1", "version 15.2\nhostname myrouter\nend\n", "")]);
        let devices = vec![("FCW1".to_string(), "10.0.0.1".to_string())];
        let (ct, xt) = timeouts();
        let (ok, _) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 1).await;
        assert_eq!(ok[0].hostname, Some("myrouter".to_string()));
    }

    #[tokio::test]
    async fn test_retrieve_no_hostname_in_config() {
        let connector = make_connector(&[("10.0.0.1", "version 15.2\ninterface Gi0/0\nend\n", "")]);
        let devices = vec![("FCW1".to_string(), "10.0.0.1".to_string())];
        let (ct, xt) = timeouts();
        let (ok, _) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 1).await;
        assert_eq!(ok[0].hostname, None);
    }

    #[tokio::test]
    async fn test_retrieve_connect_failure() {
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("connection refused"),
        );
        let connector = MockDeviceConnector::new(map);
        let devices = vec![("FCW1".to_string(), "10.0.0.1".to_string())];
        let (ct, xt) = timeouts();
        let (ok, fail) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 1).await;
        assert!(ok.is_empty());
        assert_eq!(fail.len(), 1);
        assert_eq!(fail[0].0, "FCW1");
        assert!(fail[0].1.contains("connect failed"));
    }

    #[tokio::test]
    async fn test_retrieve_cmd_failure_marks_failed() {
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("", "").with_cmd_error("command timeout"),
        );
        let connector = MockDeviceConnector::new(map);
        let devices = vec![("FCW1".to_string(), "10.0.0.1".to_string())];
        let (ct, xt) = timeouts();
        let (ok, fail) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 1).await;
        assert!(ok.is_empty());
        assert_eq!(fail.len(), 1);
        assert!(fail[0].1.contains("failed"));
    }

    #[tokio::test]
    async fn test_retrieve_empty_config_treated_as_failure() {
        // A running-config that is empty after normalization (only "end\n") is a failure.
        let connector = make_connector(&[("10.0.0.1", "end\n", "IOS 15.2")]);
        let devices = vec![("FCW1".to_string(), "10.0.0.1".to_string())];
        let (ct, xt) = timeouts();
        let (ok, fail) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 1).await;
        assert!(ok.is_empty());
        assert_eq!(fail.len(), 1);
        assert!(fail[0].1.contains("empty config"));
    }

    #[tokio::test]
    async fn test_retrieve_multiple_devices_mixed() {
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("version 15.2\nhostname R1\nend\n", "IOS"),
        );
        map.insert(
            "10.0.0.2".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("refused"),
        );
        map.insert(
            "10.0.0.3".to_string(),
            MockDeviceResponses::new("version 15.2\nhostname R3\nend\n", "IOS"),
        );
        let connector = MockDeviceConnector::new(map);
        let devices = vec![
            ("FCW1".to_string(), "10.0.0.1".to_string()),
            ("FCW2".to_string(), "10.0.0.2".to_string()),
            ("FCW3".to_string(), "10.0.0.3".to_string()),
        ];
        let (ct, xt) = timeouts();
        let (ok, fail) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 1).await;
        assert_eq!(ok.len(), 2);
        assert_eq!(fail.len(), 1);
        assert_eq!(fail[0].0, "FCW2");
    }

    #[tokio::test]
    async fn test_retrieve_empty_device_list() {
        let connector = MockDeviceConnector::new(HashMap::new());
        let devices: Vec<(String, String)> = vec![];
        let (ct, xt) = timeouts();
        let (ok, fail) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 1).await;
        assert!(ok.is_empty());
        assert!(fail.is_empty());
    }

    // ── detect_adhoc_changes (uses an in-memory repo via tempfile + gix) ─────

    use tempfile::TempDir;

    /// Build a minimal bare-looking git repo with a single commit containing files.
    fn make_test_repo(files: &[(&str, &str)]) -> (TempDir, ThreadSafeRepo) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();

        // Init repo via git CLI (gix::init API varies by version)
        std::process::Command::new("git")
            .args(["-C", path.to_str().unwrap(), "init", "-b", "main"])
            .output()
            .unwrap();

        // Create files
        for (name, content) in files {
            std::fs::write(path.join(name), content).unwrap();
        }

        // Commit via git CLI (simplest for test setup)
        std::process::Command::new("git")
            .args(["-C", path.to_str().unwrap(), "config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["-C", path.to_str().unwrap(), "config", "user.name", "Test"])
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["-C", path.to_str().unwrap(), "add", "."])
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["-C", path.to_str().unwrap(), "commit", "-m", "init"])
            .output()
            .unwrap();

        // Re-open as gix ThreadSafeRepository
        let ts_repo = gix::open(path).unwrap().into_sync();
        (dir, ts_repo)
    }

    fn make_state(serial: &str, running_config: &str) -> DeviceState {
        DeviceState {
            serial: serial.to_string(),
            ip: "10.0.0.1".to_string(),
            running_config: running_config.to_string(),
            show_version: String::new(),
            hostname: None,
        }
    }

    #[test]
    fn test_detect_newly_retrieved_no_existing_file() {
        let (_dir, repo) = make_test_repo(&[("other.cfg", "hostname R9\n")]);
        let states = vec![make_state("FCW1", "version 15.2\nhostname R1\nend\n")];
        let (newly, adhoc, stop) = detect_adhoc_changes(&states, &repo, "main", false).unwrap();
        assert_eq!(newly, vec!["FCW1"]);
        assert!(adhoc.is_empty());
        assert!(!stop);
    }

    #[test]
    fn test_detect_no_change_when_same() {
        let config = "version 15.2\nhostname R1\nend\n";
        let (_dir, repo) = make_test_repo(&[("FCW1.cfg", config)]);
        let states = vec![make_state("FCW1", config)];
        let (newly, adhoc, stop) = detect_adhoc_changes(&states, &repo, "main", false).unwrap();
        assert!(newly.is_empty());
        assert!(adhoc.is_empty());
        assert!(!stop);
    }

    #[test]
    fn test_detect_adhoc_change_when_different() {
        let stored = "version 15.2\nhostname R1\nend\n";
        let retrieved = "version 15.2\nhostname R1-CHANGED\nend\n";
        let (_dir, repo) = make_test_repo(&[("FCW1.cfg", stored)]);
        let states = vec![make_state("FCW1", retrieved)];
        let (newly, adhoc, stop) = detect_adhoc_changes(&states, &repo, "main", false).unwrap();
        assert!(newly.is_empty());
        assert_eq!(adhoc, vec!["FCW1"]);
        assert!(!stop);
    }

    #[test]
    fn test_detect_adhoc_stop_on_adhoc_sets_should_stop() {
        let stored = "version 15.2\nhostname R1\nend\n";
        let retrieved = "version 15.2\nhostname R1-CHANGED\nend\n";
        let (_dir, repo) = make_test_repo(&[("FCW1.cfg", stored)]);
        let states = vec![make_state("FCW1", retrieved)];
        let (_, adhoc, stop) = detect_adhoc_changes(&states, &repo, "main", true).unwrap();
        assert_eq!(adhoc, vec!["FCW1"]);
        assert!(stop);
    }

    #[test]
    fn test_detect_no_stop_when_no_adhoc_changes() {
        let config = "version 15.2\nhostname R1\nend\n";
        let (_dir, repo) = make_test_repo(&[("FCW1.cfg", config)]);
        let states = vec![make_state("FCW1", config)];
        let (_, _, stop) = detect_adhoc_changes(&states, &repo, "main", true).unwrap();
        assert!(!stop);
    }

    #[test]
    fn test_detect_whitespace_differences_ignored_after_normalization() {
        // Trailing whitespace differences should be ignored after normalization
        let stored = "version 15.2\nhostname R1\nend\n";
        let retrieved = "version 15.2\nhostname R1   \nend\n\n";
        let (_dir, repo) = make_test_repo(&[("FCW1.cfg", stored)]);
        let states = vec![make_state("FCW1", retrieved)];
        let (newly, adhoc, _) = detect_adhoc_changes(&states, &repo, "main", false).unwrap();
        assert!(newly.is_empty());
        assert!(adhoc.is_empty()); // trailing whitespace diffs normalized away
    }

    #[test]
    fn test_detect_mixed_newly_and_adhoc() {
        let stored_fcw1 = "version 15.2\nhostname R1\nend\n";
        let (_dir, repo) = make_test_repo(&[("FCW1.cfg", stored_fcw1)]);
        let states = vec![
            make_state("FCW1", "version 15.2\nhostname R1-CHANGED\nend\n"), // adhoc
            make_state("FCW2", "version 15.2\nhostname R2\nend\n"),          // newly retrieved
        ];
        let (newly, adhoc, _) = detect_adhoc_changes(&states, &repo, "main", false).unwrap();
        assert_eq!(newly, vec!["FCW2"]);
        assert_eq!(adhoc, vec!["FCW1"]);
    }

    #[test]
    fn test_detect_empty_states() {
        let (_dir, repo) = make_test_repo(&[("FCW1.cfg", "hostname R1\n")]);
        let states: Vec<DeviceState> = vec![];
        let (newly, adhoc, stop) = detect_adhoc_changes(&states, &repo, "main", false).unwrap();
        assert!(newly.is_empty());
        assert!(adhoc.is_empty());
        assert!(!stop);
    }

    // ── batch_size > 1 parallel retrieval ────────────────────────────────────

    #[tokio::test]
    async fn test_retrieve_batch_size_1_same_as_sequential() {
        // batch_size=1 must be identical to the original sequential behavior
        let connector = make_connector(&[
            ("10.0.0.1", "version 15.2\nhostname R1\nend\n", "IOS"),
            ("10.0.0.2", "version 15.2\nhostname R2\nend\n", "IOS"),
        ]);
        let devices = vec![
            ("FCW1".to_string(), "10.0.0.1".to_string()),
            ("FCW2".to_string(), "10.0.0.2".to_string()),
        ];
        let (ct, xt) = timeouts();
        let (ok, fail) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 1).await;
        assert_eq!(ok.len(), 2);
        assert!(fail.is_empty());
        let serials: std::collections::HashSet<_> = ok.iter().map(|s| s.serial.clone()).collect();
        assert!(serials.contains("FCW1"));
        assert!(serials.contains("FCW2"));
    }

    #[tokio::test]
    async fn test_retrieve_batch_size_2_four_devices_returns_all() {
        // batch_size=2 with 4 devices should still return all 4 results
        let connector = make_connector(&[
            ("10.0.0.1", "version 15.2\nhostname R1\nend\n", "IOS"),
            ("10.0.0.2", "version 15.2\nhostname R2\nend\n", "IOS"),
            ("10.0.0.3", "version 15.2\nhostname R3\nend\n", "IOS"),
            ("10.0.0.4", "version 15.2\nhostname R4\nend\n", "IOS"),
        ]);
        let devices = vec![
            ("FCW1".to_string(), "10.0.0.1".to_string()),
            ("FCW2".to_string(), "10.0.0.2".to_string()),
            ("FCW3".to_string(), "10.0.0.3".to_string()),
            ("FCW4".to_string(), "10.0.0.4".to_string()),
        ];
        let (ct, xt) = timeouts();
        let (ok, fail) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 2).await;
        assert_eq!(ok.len(), 4);
        assert!(fail.is_empty());
        let serials: std::collections::HashSet<_> = ok.iter().map(|s| s.serial.clone()).collect();
        for sn in &["FCW1", "FCW2", "FCW3", "FCW4"] {
            assert!(serials.contains(*sn), "missing serial {sn}");
        }
    }

    #[tokio::test]
    async fn test_retrieve_batch_size_2_mixed_success_failure() {
        // batch_size=2, mixed success/failure across batches
        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("version 15.2\nhostname R1\nend\n", "IOS"),
        );
        map.insert(
            "10.0.0.2".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("refused"),
        );
        map.insert(
            "10.0.0.3".to_string(),
            MockDeviceResponses::new("version 15.2\nhostname R3\nend\n", "IOS"),
        );
        map.insert(
            "10.0.0.4".to_string(),
            MockDeviceResponses::new("version 15.2\nhostname R4\nend\n", "IOS"),
        );
        let connector = MockDeviceConnector::new(map);
        let devices = vec![
            ("FCW1".to_string(), "10.0.0.1".to_string()),
            ("FCW2".to_string(), "10.0.0.2".to_string()),
            ("FCW3".to_string(), "10.0.0.3".to_string()),
            ("FCW4".to_string(), "10.0.0.4".to_string()),
        ];
        let (ct, xt) = timeouts();
        let (ok, fail) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 2).await;
        assert_eq!(ok.len(), 3, "expected 3 successes");
        assert_eq!(fail.len(), 1, "expected 1 failure");
        assert_eq!(fail[0].0, "FCW2");
    }

    #[tokio::test]
    async fn test_retrieve_batch_size_larger_than_devices() {
        // batch_size > number of devices — all in one batch, should still work
        let connector = make_connector(&[
            ("10.0.0.1", "version 15.2\nhostname R1\nend\n", "IOS"),
            ("10.0.0.2", "version 15.2\nhostname R2\nend\n", "IOS"),
        ]);
        let devices = vec![
            ("FCW1".to_string(), "10.0.0.1".to_string()),
            ("FCW2".to_string(), "10.0.0.2".to_string()),
        ];
        let (ct, xt) = timeouts();
        let (ok, fail) =
            retrieve_device_configs(&connector, &devices, "u", "p", ssh(), ct, xt, 10).await;
        assert_eq!(ok.len(), 2);
        assert!(fail.is_empty());
    }
}
