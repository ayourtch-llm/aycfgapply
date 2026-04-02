//! Core logic for `aycfginit` — bootstrapping a config repo from live devices.

use std::path::PathBuf;
use std::time::Duration;

use indexmap::IndexMap;

use crate::cli::ConnectionType;
use crate::connector::DeviceConnector;
use crate::devices::{filter_devices, Device};
use crate::git_ops::{self, ThreadSafeRepo};
use crate::retrieval::retrieve_device_configs;

// ---------------------------------------------------------------------------
// InitConfig
// ---------------------------------------------------------------------------

/// All configuration needed for a single run of `aycfginit`.
#[derive(Clone)]
pub struct InitConfig {
    /// Branch to commit retrieved configs to.
    pub branch: String,
    /// Device username.
    pub username: String,
    /// Device password.
    pub password: String,
    /// Connection type (ssh / telnet / ssh-kbd-interactive).
    pub connection_type: ConnectionType,
    /// Connect timeout per device.
    pub connect_timeout: Duration,
    /// Command timeout per device.
    pub cmd_timeout: Duration,
    /// Max devices to retrieve concurrently per batch.
    pub batch_size: usize,
    /// Prefer IPv4 when both addresses are available.
    pub prefer_ipv4: bool,
    /// Only process these serials (None = all).
    pub only_devices: Option<Vec<String>>,
    /// Exclude these serials.
    pub skip_devices: Option<Vec<String>>,
}

impl std::fmt::Debug for InitConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InitConfig")
            .field("branch", &self.branch)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("connection_type", &self.connection_type)
            .field("connect_timeout", &self.connect_timeout)
            .field("cmd_timeout", &self.cmd_timeout)
            .field("batch_size", &self.batch_size)
            .field("prefer_ipv4", &self.prefer_ipv4)
            .field("only_devices", &self.only_devices)
            .field("skip_devices", &self.skip_devices)
            .finish()
    }
}

impl Default for InitConfig {
    fn default() -> Self {
        InitConfig {
            branch: "main".to_string(),
            username: String::new(),
            password: String::new(),
            connection_type: ConnectionType::Ssh,
            connect_timeout: Duration::from_secs(30),
            cmd_timeout: Duration::from_secs(30),
            batch_size: 10,
            prefer_ipv4: false,
            only_devices: None,
            skip_devices: None,
        }
    }
}

// ---------------------------------------------------------------------------
// InitSummary
// ---------------------------------------------------------------------------

/// Results of a completed `run_init` call.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct InitSummary {
    /// Serials for which a running config was successfully retrieved and committed.
    pub retrieved: Vec<String>,
    /// `(serial, reason)` for devices that could not be retrieved.
    pub failed: Vec<(String, String)>,
    /// `(serial, reason)` for devices that were skipped before retrieval.
    pub skipped: Vec<(String, String)>,
}

// ---------------------------------------------------------------------------
// run_init
// ---------------------------------------------------------------------------

/// Main logic for `aycfginit`.
///
/// 1. Derive all serials from the keys of `device_map`.
/// 2. Apply only/skip/IP filters.
/// 3. Retrieve running configs for the reachable set.
/// 4. Commit each retrieved config as `<serial>.cfg` to `repo` on `config.branch`.
/// 5. Return a summary.
///
/// Returns `Err` only for fatal errors (e.g. branch does not exist, commit fails).
pub async fn run_init(
    config: &InitConfig,
    connector: &dyn DeviceConnector,
    device_map: &IndexMap<String, Device>,
    repo: &ThreadSafeRepo,
) -> Result<InitSummary, String> {
    // 1. Derive serials from registry keys.
    let all_serials: Vec<String> = device_map.keys().cloned().collect();

    // 2. Filter devices.
    let (reachable, skipped) = filter_devices(
        &all_serials,
        device_map,
        &config.only_devices,
        &config.skip_devices,
        config.prefer_ipv4,
    );

    // Build the (serial, ip) pairs expected by retrieve_device_configs.
    let devices: Vec<(String, String)> = reachable
        .iter()
        .map(|(serial, _device, ip)| (serial.clone(), ip.clone()))
        .collect();

    // 3. Retrieve running configs.
    let (states, failed) = retrieve_device_configs(
        connector,
        &devices,
        &config.username,
        &config.password,
        config.connection_type.clone(),
        config.connect_timeout,
        config.cmd_timeout,
        config.batch_size,
    )
    .await;

    // 4. Commit retrieved configs to the repo.
    let files: Vec<(PathBuf, String)> = states
        .iter()
        .map(|s| (PathBuf::from(format!("{}.cfg", s.serial)), s.running_config.clone()))
        .collect();

    let retrieved: Vec<String> = states.iter().map(|s| s.serial.clone()).collect();

    if !files.is_empty() {
        git_ops::commit_files(
            repo,
            &config.branch,
            &files,
            &format!("aycfginit: retrieved configs from {} devices", files.len()),
            "aycfginit",
            "aycfginit@localhost",
        )
        .map_err(|e| format!("commit failed: {e}"))?;
    }

    Ok(InitSummary {
        retrieved,
        failed,
        skipped,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connector::{MockDeviceConnector, MockDeviceResponses};
    use std::collections::HashMap;

    // ── Helpers ──────────────────────────────────────────────────────────────

    fn make_device(serial: &str, ipv4: Option<&str>) -> Device {
        Device {
            serial: serial.to_string(),
            hostname: None,
            last_ipv4: ipv4.map(str::to_string),
            last_ipv6: None,
            last_seen_ts: None,
        }
    }

    fn single_device_map(serial: &str, ipv4: Option<&str>) -> IndexMap<String, Device> {
        let mut m = IndexMap::new();
        m.insert(serial.to_string(), make_device(serial, ipv4));
        m
    }

    fn default_config() -> InitConfig {
        InitConfig {
            branch: "main".to_string(),
            username: "admin".to_string(),
            password: "pass".to_string(),
            connection_type: ConnectionType::Ssh,
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            batch_size: 10,
            prefer_ipv4: true,
            only_devices: None,
            skip_devices: None,
        }
    }

    fn make_connector(pairs: &[(&str, &str)]) -> MockDeviceConnector {
        // pairs: (ip, running_config)
        let mut map = HashMap::new();
        for (ip, rc) in pairs {
            map.insert(ip.to_string(), MockDeviceResponses::new(*rc, "IOS 15.2"));
        }
        MockDeviceConnector::new(map)
    }

    /// Create a minimal git repo with an initial commit on `branch`.
    fn make_test_repo(branch: &str) -> (tempfile::TempDir, ThreadSafeRepo) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();

        std::process::Command::new("git")
            .args(["-C", path.to_str().unwrap(), "init", "-b", branch])
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["-C", path.to_str().unwrap(), "config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["-C", path.to_str().unwrap(), "config", "user.name", "Test"])
            .output()
            .unwrap();
        // Create an initial commit (needed for commit_files which requires a parent).
        std::fs::write(path.join(".gitkeep"), "").unwrap();
        std::process::Command::new("git")
            .args(["-C", path.to_str().unwrap(), "add", "."])
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["-C", path.to_str().unwrap(), "commit", "-m", "init"])
            .output()
            .unwrap();

        let ts_repo = gix::open(path).unwrap().into_sync();
        (dir, ts_repo)
    }

    // ── Tests ─────────────────────────────────────────────────────────────────

    /// Empty device map → empty summary (no failures, no retrieval).
    #[tokio::test]
    async fn test_run_init_empty_device_map_returns_empty_summary() {
        let (_dir, repo) = make_test_repo("main");
        let connector = MockDeviceConnector::new(HashMap::new());
        let device_map: IndexMap<String, Device> = IndexMap::new();
        let config = default_config();

        let summary = run_init(&config, &connector, &device_map, &repo)
            .await
            .expect("run_init should not fail with empty map");

        assert!(summary.retrieved.is_empty());
        assert!(summary.failed.is_empty());
        assert!(summary.skipped.is_empty());
    }

    /// One reachable device → config committed, retrieved list has its serial.
    #[tokio::test]
    async fn test_run_init_single_device_success() {
        let (_dir, repo) = make_test_repo("main");
        let connector = make_connector(&[("10.0.0.1", "version 15.2\nhostname R1\nend\n")]);
        let device_map = single_device_map("FCW1", Some("10.0.0.1"));
        let config = default_config();

        let summary = run_init(&config, &connector, &device_map, &repo)
            .await
            .expect("run_init should succeed");

        assert_eq!(summary.retrieved, vec!["FCW1"]);
        assert!(summary.failed.is_empty());
        assert!(summary.skipped.is_empty());

        // Verify the file was committed to the repo.
        let content = git_ops::read_file_at_branch(&repo, "main", "FCW1.cfg")
            .expect("read_file_at_branch should not fail")
            .expect("FCW1.cfg should exist in repo");
        assert!(content.contains("hostname R1"));
    }

    /// Two devices, one unreachable → one in retrieved, one in failed.
    #[tokio::test]
    async fn test_run_init_partial_failure_reported() {
        let (_dir, repo) = make_test_repo("main");

        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("version 15.2\nhostname R1\nend\n", "IOS"),
        );
        map.insert(
            "10.0.0.2".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("connection refused"),
        );
        let connector = MockDeviceConnector::new(map);

        let mut device_map = IndexMap::new();
        device_map.insert("FCW1".to_string(), make_device("FCW1", Some("10.0.0.1")));
        device_map.insert("FCW2".to_string(), make_device("FCW2", Some("10.0.0.2")));
        let config = default_config();

        let summary = run_init(&config, &connector, &device_map, &repo)
            .await
            .expect("run_init should not return Err even with partial failures");

        assert_eq!(summary.retrieved.len(), 1);
        assert!(summary.retrieved.contains(&"FCW1".to_string()));
        assert_eq!(summary.failed.len(), 1);
        assert_eq!(summary.failed[0].0, "FCW2");
        assert!(summary.failed[0].1.contains("connect failed"));
    }

    /// --only-devices filters out devices not in the list.
    #[tokio::test]
    async fn test_run_init_only_devices_filter() {
        let (_dir, repo) = make_test_repo("main");
        let connector = make_connector(&[
            ("10.0.0.1", "version 15.2\nhostname R1\nend\n"),
            ("10.0.0.2", "version 15.2\nhostname R2\nend\n"),
        ]);

        let mut device_map = IndexMap::new();
        device_map.insert("FCW1".to_string(), make_device("FCW1", Some("10.0.0.1")));
        device_map.insert("FCW2".to_string(), make_device("FCW2", Some("10.0.0.2")));

        let config = InitConfig {
            only_devices: Some(vec!["FCW1".to_string()]),
            ..default_config()
        };

        let summary = run_init(&config, &connector, &device_map, &repo)
            .await
            .expect("run_init should succeed");

        assert_eq!(summary.retrieved, vec!["FCW1"]);
        assert!(summary.failed.is_empty());
        // FCW2 should be skipped due to the only_devices filter.
        assert_eq!(summary.skipped.len(), 1);
        assert_eq!(summary.skipped[0].0, "FCW2");
    }

    /// --skip-devices excludes named devices.
    #[tokio::test]
    async fn test_run_init_skip_devices_filter() {
        let (_dir, repo) = make_test_repo("main");
        let connector = make_connector(&[
            ("10.0.0.1", "version 15.2\nhostname R1\nend\n"),
            ("10.0.0.2", "version 15.2\nhostname R2\nend\n"),
        ]);

        let mut device_map = IndexMap::new();
        device_map.insert("FCW1".to_string(), make_device("FCW1", Some("10.0.0.1")));
        device_map.insert("FCW2".to_string(), make_device("FCW2", Some("10.0.0.2")));

        let config = InitConfig {
            skip_devices: Some(vec!["FCW2".to_string()]),
            ..default_config()
        };

        let summary = run_init(&config, &connector, &device_map, &repo)
            .await
            .expect("run_init should succeed");

        assert_eq!(summary.retrieved, vec!["FCW1"]);
        assert!(summary.failed.is_empty());
        assert_eq!(summary.skipped.len(), 1);
        assert_eq!(summary.skipped[0].0, "FCW2");
    }

    /// All devices unreachable → all in failed, summary does not Err.
    #[tokio::test]
    async fn test_run_init_all_devices_unreachable() {
        let (_dir, repo) = make_test_repo("main");

        let mut map = HashMap::new();
        map.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("refused"),
        );
        map.insert(
            "10.0.0.2".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("refused"),
        );
        let connector = MockDeviceConnector::new(map);

        let mut device_map = IndexMap::new();
        device_map.insert("FCW1".to_string(), make_device("FCW1", Some("10.0.0.1")));
        device_map.insert("FCW2".to_string(), make_device("FCW2", Some("10.0.0.2")));
        let config = default_config();

        let summary = run_init(&config, &connector, &device_map, &repo)
            .await
            .expect("run_init should not Err when all devices unreachable");

        assert!(summary.retrieved.is_empty());
        assert_eq!(summary.failed.len(), 2);
    }

    /// Device with no IP is skipped (not attempted).
    #[tokio::test]
    async fn test_run_init_device_no_ip_skipped() {
        let (_dir, repo) = make_test_repo("main");
        let connector = MockDeviceConnector::new(HashMap::new());

        let device_map = single_device_map("FCW1", None); // no IP
        let config = default_config();

        let summary = run_init(&config, &connector, &device_map, &repo)
            .await
            .expect("run_init should not Err");

        assert!(summary.retrieved.is_empty());
        assert!(summary.failed.is_empty());
        assert_eq!(summary.skipped.len(), 1);
        assert_eq!(summary.skipped[0].0, "FCW1");
        assert_eq!(summary.skipped[0].1, "no IP");
    }

    /// Multiple devices all succeed → all files committed.
    #[tokio::test]
    async fn test_run_init_multiple_devices_all_succeed() {
        let (_dir, repo) = make_test_repo("main");
        let connector = make_connector(&[
            ("10.0.0.1", "version 15.2\nhostname R1\nend\n"),
            ("10.0.0.2", "version 15.2\nhostname R2\nend\n"),
            ("10.0.0.3", "version 15.2\nhostname R3\nend\n"),
        ]);

        let mut device_map = IndexMap::new();
        device_map.insert("FCW1".to_string(), make_device("FCW1", Some("10.0.0.1")));
        device_map.insert("FCW2".to_string(), make_device("FCW2", Some("10.0.0.2")));
        device_map.insert("FCW3".to_string(), make_device("FCW3", Some("10.0.0.3")));
        let config = default_config();

        let summary = run_init(&config, &connector, &device_map, &repo)
            .await
            .expect("run_init should succeed");

        assert_eq!(summary.retrieved.len(), 3);
        assert!(summary.failed.is_empty());
        assert!(summary.skipped.is_empty());

        // All three files should be in the repo.
        for serial in &["FCW1", "FCW2", "FCW3"] {
            let content = git_ops::read_file_at_branch(&repo, "main", &format!("{serial}.cfg"))
                .unwrap()
                .expect("file should exist");
            assert!(content.contains("hostname"), "missing hostname in {serial}.cfg");
        }
    }
}
