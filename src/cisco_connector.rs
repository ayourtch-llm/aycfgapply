//! Real device connector wrapping `ayclic::CiscoIosConn`.
//!
//! Implements `DeviceConnector` / `DeviceSession` for production use
//! against Cisco IOS devices over SSH or Telnet.

use std::time::Duration;

use async_trait::async_trait;

use crate::cli::ConnectionType;
use crate::connector::{ChangeSafety, ConnectorError, DeviceConnector, DeviceSession};

/// Map our CLI `ConnectionType` to `ayclic::ConnectionType`.
pub fn map_connection_type(ct: &ConnectionType) -> ayclic::ConnectionType {
    match ct {
        ConnectionType::Ssh => ayclic::ConnectionType::Ssh,
        ConnectionType::Telnet => ayclic::ConnectionType::Telnet,
        ConnectionType::SshKbdInteractive => ayclic::ConnectionType::SshKbdInteractive,
    }
}

/// Map our `ChangeSafety` to `ayclic::ChangeSafety`.
pub fn map_change_safety(cs: &ChangeSafety) -> ayclic::ChangeSafety {
    match cs {
        ChangeSafety::None => ayclic::ChangeSafety::None,
        ChangeSafety::DelayedReload { minutes } => {
            ayclic::ChangeSafety::DelayedReload { minutes: *minutes }
        }
    }
}

/// A [`DeviceConnector`] that creates real SSH/Telnet sessions via ayclic.
pub struct CiscoIosConnector;

#[async_trait]
impl DeviceConnector for CiscoIosConnector {
    async fn connect(
        &self,
        target: &str,
        conntype: ConnectionType,
        username: &str,
        password: &str,
        connect_timeout: Duration,
        cmd_timeout: Duration,
    ) -> crate::connector::Result<Box<dyn DeviceSession>> {
        let ayclic_conntype = map_connection_type(&conntype);

        let conn = ayclic::CiscoIosConn::with_timeouts(
            target,
            ayclic_conntype,
            username,
            password,
            connect_timeout,
            cmd_timeout,
        )
        .await
        .map_err(|e| -> ConnectorError { Box::new(e) })?;

        Ok(Box::new(CiscoIosSession { conn }))
    }
}

/// A [`DeviceSession`] wrapping a live `ayclic::CiscoIosConn`.
pub struct CiscoIosSession {
    conn: ayclic::CiscoIosConn,
}

#[async_trait]
impl DeviceSession for CiscoIosSession {
    async fn run_cmd(&mut self, cmd: &str) -> crate::connector::Result<String> {
        self.conn
            .run_cmd(cmd)
            .await
            .map_err(|e| -> ConnectorError { Box::new(e) })
    }

    async fn config_atomic(
        &mut self,
        config: &str,
        safety: ChangeSafety,
    ) -> crate::connector::Result<String> {
        let ayclic_safety = map_change_safety(&safety);
        self.conn
            .config_atomic(config, ayclic_safety)
            .await
            .map_err(|e| -> ConnectorError { Box::new(e) })
    }

    async fn disconnect(&mut self) -> crate::connector::Result<()> {
        self.conn
            .disconnect()
            .await
            .map_err(|e| -> ConnectorError { Box::new(e) })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests — RED phase (TDD)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connector::ChangeSafety;

    // ── map_connection_type ─────────────────────────────────────────────────

    #[test]
    fn test_map_connection_type_ssh() {
        let result = map_connection_type(&ConnectionType::Ssh);
        assert!(matches!(result, ayclic::ConnectionType::Ssh));
    }

    #[test]
    fn test_map_connection_type_telnet() {
        let result = map_connection_type(&ConnectionType::Telnet);
        assert!(matches!(result, ayclic::ConnectionType::Telnet));
    }

    #[test]
    fn test_map_connection_type_ssh_kbd_interactive() {
        let result = map_connection_type(&ConnectionType::SshKbdInteractive);
        assert!(matches!(result, ayclic::ConnectionType::SshKbdInteractive));
    }

    // ── map_change_safety ───────────────────────────────────────────────────

    #[test]
    fn test_map_change_safety_none() {
        let result = map_change_safety(&ChangeSafety::None);
        assert!(matches!(result, ayclic::ChangeSafety::None));
    }

    #[test]
    fn test_map_change_safety_delayed_reload() {
        let result = map_change_safety(&ChangeSafety::DelayedReload { minutes: 7 });
        match result {
            ayclic::ChangeSafety::DelayedReload { minutes } => assert_eq!(minutes, 7),
            _ => panic!("expected DelayedReload"),
        }
    }

    // ── CiscoIosConnector struct ────────────────────────────────────────────

    #[test]
    fn test_cisco_ios_connector_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<CiscoIosConnector>();
    }

    // ── CiscoIosSession struct ──────────────────────────────────────────────

    #[test]
    fn test_cisco_ios_session_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<CiscoIosSession>();
    }

    // ── Integration-style: connector returns error for unreachable host ─────

    #[tokio::test]
    async fn test_connect_unreachable_host_returns_error() {
        let connector = CiscoIosConnector;
        // 192.0.2.1 is TEST-NET — guaranteed unreachable.
        // Wrap with tokio::time::timeout so the test doesn't block for minutes
        // waiting on the OS TCP connect timeout.
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            connector.connect(
                "192.0.2.1",
                ConnectionType::Ssh,
                "admin",
                "password",
                Duration::from_millis(500),
                Duration::from_millis(500),
            ),
        )
        .await;
        // Either the connect itself errors, or we hit the outer timeout — both mean failure.
        match result {
            Ok(inner) => assert!(inner.is_err(), "connecting to unreachable host should fail"),
            Err(_elapsed) => {} // tokio timeout fired — also a pass
        }
    }
}
