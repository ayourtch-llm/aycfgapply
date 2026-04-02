//! DeviceConnector and DeviceSession traits, plus mock implementations for testing.

use async_trait::async_trait;
use std::collections::HashMap;
use std::time::Duration;

use crate::cli::ConnectionType;

/// How safe to be when applying a config change.
#[derive(Debug, Clone)]
pub enum ChangeSafety {
    /// Apply without a reload safety net.
    None,
    /// Schedule a reload `minutes` in the future before applying; cancel on success.
    DelayedReload { minutes: u32 },
}

/// A type-erased error for connector/session operations.
pub type ConnectorError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Result alias used throughout this module.
pub type Result<T> = std::result::Result<T, ConnectorError>;

// ---------------------------------------------------------------------------
// Core traits
// ---------------------------------------------------------------------------

/// Factory trait: creates a [`DeviceSession`] for a single device.
#[async_trait]
pub trait DeviceConnector: Send {
    async fn connect(
        &self,
        target: &str,
        conntype: ConnectionType,
        username: &str,
        password: &str,
        connect_timeout: Duration,
        cmd_timeout: Duration,
    ) -> Result<Box<dyn DeviceSession>>;
}

/// A live session to a single device.
#[async_trait]
pub trait DeviceSession: Send {
    /// Run a single CLI command and return its output.
    async fn run_cmd(&mut self, cmd: &str) -> Result<String>;

    /// Apply a config block atomically (with optional safety reload).
    async fn config_atomic(&mut self, config: &str, safety: ChangeSafety) -> Result<String>;

    /// Disconnect from the device.
    async fn disconnect(&mut self) -> Result<()>;
}

// ---------------------------------------------------------------------------
// Mock implementations
// ---------------------------------------------------------------------------

/// Canned per-device responses for the mock connector.
#[derive(Debug, Clone)]
pub struct MockDeviceResponses {
    /// Output to return for `show running-config`.
    pub running_config: String,
    /// Output to return for `show version`.
    pub show_version: String,
    /// If `Some(cfg)`, returned for `show running-config` calls AFTER `config_atomic` has been called.
    /// This lets tests distinguish Phase 1 retrieval from Phase 2 post-apply retrieval.
    pub post_apply_running_config: Option<String>,
    /// If `Some(msg)`, every `connect()` call for this IP returns an error with this message.
    pub connect_error: Option<String>,
    /// If `Some(msg)`, every `run_cmd()` returns an error with this message.
    pub cmd_error: Option<String>,
}

impl MockDeviceResponses {
    /// Build a normal (non-failing) response set.
    pub fn new(running_config: impl Into<String>, show_version: impl Into<String>) -> Self {
        Self {
            running_config: running_config.into(),
            show_version: show_version.into(),
            post_apply_running_config: None,
            connect_error: None,
            cmd_error: None,
        }
    }

    /// Mark as failing with a connection error.
    pub fn with_connect_error(mut self, msg: impl Into<String>) -> Self {
        self.connect_error = Some(msg.into());
        self
    }

    /// Mark as failing with a command error.
    pub fn with_cmd_error(mut self, msg: impl Into<String>) -> Self {
        self.cmd_error = Some(msg.into());
        self
    }

    /// Set the config returned for `show running-config` after `config_atomic` is called.
    pub fn with_post_apply_running_config(mut self, cfg: impl Into<String>) -> Self {
        self.post_apply_running_config = Some(cfg.into());
        self
    }
}

/// A [`DeviceConnector`] that returns predefined responses keyed by IP/target string.
pub struct MockDeviceConnector {
    /// Keyed by the `target` string passed to `connect()`.
    pub responses: HashMap<String, MockDeviceResponses>,
    /// Default response used when the target is not in `responses`.
    pub default_response: Option<MockDeviceResponses>,
}

impl MockDeviceConnector {
    /// Create a connector from a map of IP → responses.
    pub fn new(responses: HashMap<String, MockDeviceResponses>) -> Self {
        Self {
            responses,
            default_response: None,
        }
    }

    /// Create a connector that always fails with "connection refused".
    pub fn always_fail() -> Self {
        Self {
            responses: HashMap::new(),
            default_response: Some(
                MockDeviceResponses::new("", "").with_connect_error("connection refused"),
            ),
        }
    }
}

#[async_trait]
impl DeviceConnector for MockDeviceConnector {
    async fn connect(
        &self,
        target: &str,
        _conntype: ConnectionType,
        _username: &str,
        _password: &str,
        _connect_timeout: Duration,
        _cmd_timeout: Duration,
    ) -> Result<Box<dyn DeviceSession>> {
        let resp = self
            .responses
            .get(target)
            .or(self.default_response.as_ref())
            .ok_or_else(|| -> ConnectorError {
                format!("MockDeviceConnector: no response configured for target '{target}'").into()
            })?;

        if let Some(ref err) = resp.connect_error {
            return Err(err.clone().into());
        }

        Ok(Box::new(MockDeviceSession {
            running_config: resp.running_config.clone(),
            show_version: resp.show_version.clone(),
            post_apply_running_config: resp.post_apply_running_config.clone(),
            cmd_error: resp.cmd_error.clone(),
            config_applied: false,
            disconnected: false,
        }))
    }
}

/// A mock [`DeviceSession`] that returns canned responses.
pub struct MockDeviceSession {
    running_config: String,
    show_version: String,
    /// If set, returned for `show running-config` after `config_atomic` has been called.
    post_apply_running_config: Option<String>,
    cmd_error: Option<String>,
    /// Tracks whether `config_atomic` has been called at least once.
    config_applied: bool,
    disconnected: bool,
}

#[async_trait]
impl DeviceSession for MockDeviceSession {
    async fn run_cmd(&mut self, cmd: &str) -> Result<String> {
        if self.disconnected {
            return Err("session already disconnected".into());
        }
        if let Some(ref err) = self.cmd_error {
            return Err(err.clone().into());
        }
        let output = match cmd.trim() {
            "show running-config" => {
                if self.config_applied {
                    if let Some(ref post) = self.post_apply_running_config {
                        post.clone()
                    } else {
                        self.running_config.clone()
                    }
                } else {
                    self.running_config.clone()
                }
            }
            "show version" => self.show_version.clone(),
            other => format!("% Unknown command: {other}"),
        };
        Ok(output)
    }

    async fn config_atomic(&mut self, _config: &str, _safety: ChangeSafety) -> Result<String> {
        if self.disconnected {
            return Err("session already disconnected".into());
        }
        if let Some(ref err) = self.cmd_error {
            return Err(err.clone().into());
        }
        self.config_applied = true;
        Ok("config applied".to_string())
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.disconnected = true;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// NoOpConnector: always fails — placeholder until the real SSH connector lands
// ---------------------------------------------------------------------------

/// A [`DeviceConnector`] that always returns a "not connected" error.
/// Used in `main()` until the real SSH connector (ayclic) is available as a
/// dependency.
pub struct NoOpConnector;

#[async_trait]
impl DeviceConnector for NoOpConnector {
    async fn connect(
        &self,
        _target: &str,
        _conntype: ConnectionType,
        _username: &str,
        _password: &str,
        _connect_timeout: Duration,
        _cmd_timeout: Duration,
    ) -> Result<Box<dyn DeviceSession>> {
        Err("NoOpConnector: real SSH connector not yet wired (future ayclic dependency)".into())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn conn_type() -> ConnectionType {
        ConnectionType::Ssh
    }

    fn make_responses(ip: &str, running: &str, version: &str) -> HashMap<String, MockDeviceResponses> {
        let mut m = HashMap::new();
        m.insert(ip.to_string(), MockDeviceResponses::new(running, version));
        m
    }

    // ── MockDeviceConnector ───────────────────────────────────────────────────

    #[tokio::test]
    async fn test_mock_connect_success() {
        let responses = make_responses("10.0.0.1", "hostname R1\n", "Cisco IOS Version 15.2\n");
        let connector = MockDeviceConnector::new(responses);
        let session = connector
            .connect(
                "10.0.0.1",
                conn_type(),
                "admin",
                "secret",
                Duration::from_secs(30),
                Duration::from_secs(30),
            )
            .await;
        assert!(session.is_ok());
    }

    #[tokio::test]
    async fn test_mock_connect_unknown_target_error() {
        let connector = MockDeviceConnector::new(HashMap::new());
        let result = connector
            .connect(
                "192.168.1.1",
                conn_type(),
                "admin",
                "secret",
                Duration::from_secs(30),
                Duration::from_secs(30),
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_mock_connect_error_configured() {
        let mut responses = HashMap::new();
        responses.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("connection refused"),
        );
        let connector = MockDeviceConnector::new(responses);
        let result = connector
            .connect(
                "10.0.0.1",
                conn_type(),
                "admin",
                "secret",
                Duration::from_secs(30),
                Duration::from_secs(30),
            )
            .await;
        assert!(result.is_err());
        let err_str = result.err().unwrap().to_string();
        assert!(err_str.contains("connection refused"), "unexpected error: {err_str}");
    }

    #[tokio::test]
    async fn test_mock_always_fail() {
        let connector = MockDeviceConnector::always_fail();
        let result = connector
            .connect(
                "any-ip",
                conn_type(),
                "u",
                "p",
                Duration::from_secs(5),
                Duration::from_secs(5),
            )
            .await;
        assert!(result.is_err());
    }

    // ── MockDeviceSession ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_session_show_running_config() {
        let responses = make_responses("10.0.0.1", "hostname R1\nend\n", "IOS 15.2");
        let connector = MockDeviceConnector::new(responses);
        let mut session = connector
            .connect(
                "10.0.0.1",
                conn_type(),
                "admin",
                "secret",
                Duration::from_secs(30),
                Duration::from_secs(30),
            )
            .await
            .unwrap();

        let output = session.run_cmd("show running-config").await.unwrap();
        assert_eq!(output, "hostname R1\nend\n");
    }

    #[tokio::test]
    async fn test_session_show_version() {
        let responses = make_responses("10.0.0.1", "hostname R1\n", "Cisco IOS Version 15.2\n");
        let connector = MockDeviceConnector::new(responses);
        let mut session = connector
            .connect(
                "10.0.0.1",
                conn_type(),
                "u",
                "p",
                Duration::from_secs(30),
                Duration::from_secs(30),
            )
            .await
            .unwrap();

        let ver = session.run_cmd("show version").await.unwrap();
        assert!(ver.contains("Cisco IOS"));
    }

    #[tokio::test]
    async fn test_session_unknown_command() {
        let responses = make_responses("10.0.0.1", "hostname R1\n", "");
        let connector = MockDeviceConnector::new(responses);
        let mut session = connector
            .connect("10.0.0.1", conn_type(), "u", "p", Duration::from_secs(5), Duration::from_secs(5))
            .await
            .unwrap();
        let out = session.run_cmd("show bogus").await.unwrap();
        assert!(out.contains("Unknown command"));
    }

    #[tokio::test]
    async fn test_session_cmd_error() {
        let mut responses = HashMap::new();
        responses.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new("hostname R1\n", "").with_cmd_error("command timeout"),
        );
        let connector = MockDeviceConnector::new(responses);
        let mut session = connector
            .connect("10.0.0.1", conn_type(), "u", "p", Duration::from_secs(5), Duration::from_secs(5))
            .await
            .unwrap();
        let result = session.run_cmd("show running-config").await;
        assert!(result.is_err());
        let err_str = result.err().unwrap().to_string();
        assert!(err_str.contains("command timeout"), "unexpected error: {err_str}");
    }

    #[tokio::test]
    async fn test_session_after_disconnect_errors() {
        let responses = make_responses("10.0.0.1", "hostname R1\n", "");
        let connector = MockDeviceConnector::new(responses);
        let mut session = connector
            .connect("10.0.0.1", conn_type(), "u", "p", Duration::from_secs(5), Duration::from_secs(5))
            .await
            .unwrap();
        session.disconnect().await.unwrap();
        let result = session.run_cmd("show running-config").await;
        assert!(result.is_err());
        let err_str = result.err().unwrap().to_string();
        assert!(err_str.contains("disconnected"), "unexpected error: {err_str}");
    }

    #[tokio::test]
    async fn test_config_atomic_success() {
        let responses = make_responses("10.0.0.1", "hostname R1\n", "");
        let connector = MockDeviceConnector::new(responses);
        let mut session = connector
            .connect("10.0.0.1", conn_type(), "u", "p", Duration::from_secs(5), Duration::from_secs(5))
            .await
            .unwrap();
        let result = session.config_atomic("hostname R2\n", ChangeSafety::None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_config_atomic_with_delayed_reload() {
        let responses = make_responses("10.0.0.1", "hostname R1\n", "");
        let connector = MockDeviceConnector::new(responses);
        let mut session = connector
            .connect("10.0.0.1", conn_type(), "u", "p", Duration::from_secs(5), Duration::from_secs(5))
            .await
            .unwrap();
        let result = session
            .config_atomic("hostname R2\n", ChangeSafety::DelayedReload { minutes: 5 })
            .await;
        assert!(result.is_ok());
    }

    // ── ChangeSafety ──────────────────────────────────────────────────────────

    #[test]
    fn test_change_safety_none_debug() {
        let s = ChangeSafety::None;
        assert!(format!("{s:?}").contains("None"));
    }

    #[test]
    fn test_change_safety_delayed_reload_debug() {
        let s = ChangeSafety::DelayedReload { minutes: 10 };
        assert!(format!("{s:?}").contains("10"));
    }
}
