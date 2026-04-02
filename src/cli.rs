use clap::{Parser, ValueEnum};

#[derive(Debug, Clone, ValueEnum)]
pub enum ConnectionType {
    Ssh,
    Telnet,
    #[value(name = "ssh-kbd-interactive")]
    SshKbdInteractive,
}

#[derive(Debug, Clone, ValueEnum)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogLevel::Error => write!(f, "error"),
            LogLevel::Warn => write!(f, "warn"),
            LogLevel::Info => write!(f, "info"),
            LogLevel::Debug => write!(f, "debug"),
            LogLevel::Trace => write!(f, "trace"),
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "aycfgapply", about = "Incremental config deployment for Cisco IOS devices")]
pub struct Cli {
    /// Path to the target-configs git repository
    #[arg(long, required = true)]
    pub target_configs: String,

    /// Path to the current-configs git repository
    #[arg(long, required = true)]
    pub current_configs: String,

    /// Branch with desired configs in target-configs repo
    #[arg(long, required = true)]
    pub target_latest_branch: String,

    /// Branch with current device configs in current-configs repo
    #[arg(long, required = true)]
    pub current_latest_branch: String,

    /// One or more URLs serving aycallhome device JSON
    #[arg(long, required = true, num_args = 1..)]
    pub device_urls: Vec<String>,

    /// Branch tracking progress through target-configs [default: "{target-latest-branch}-cursor"]
    #[arg(long)]
    pub target_cursor_branch: Option<String>,

    /// Max devices to process concurrently per batch [default: 1]
    #[arg(long, default_value = "1")]
    pub batch_size: usize,

    /// Show diffs and ask for confirmation before applying
    #[arg(long)]
    pub interactive: bool,

    /// Stop if ad-hoc on-device changes are detected
    #[arg(long)]
    pub stop_on_adhoc_changes: bool,

    /// Retrieve and check configs from ALL reachable devices
    #[arg(long)]
    pub check_all_devices: bool,

    /// Retrieve configs and commit to current-configs, then exit
    #[arg(long)]
    pub retrieve_only: bool,

    /// Skip cursor stepping; diff target-latest vs current-latest directly
    #[arg(long)]
    pub direct: bool,

    /// Skip read-connection phase; use current-configs repo as-is
    #[arg(long)]
    pub trust_current_configs: bool,

    /// Override a stale lockfile
    #[arg(long)]
    pub force: bool,

    /// Prefer IPv4 when connecting to devices
    #[arg(long)]
    pub prefer_ipv4: bool,

    /// Only process these devices (comma-separated or repeated)
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub only_devices: Option<Vec<String>>,

    /// Exclude these devices (comma-separated or repeated)
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub skip_devices: Option<Vec<String>>,

    /// Device SSH username
    #[arg(long, env = "AYCFGAPPLY_USERNAME")]
    pub username: Option<String>,

    /// Device SSH password
    #[arg(long, env = "AYCFGAPPLY_PASSWORD")]
    pub password: Option<String>,

    /// Connection type: ssh | telnet | ssh-kbd-interactive [default: ssh]
    #[arg(long, default_value = "ssh")]
    pub connection_type: ConnectionType,

    /// aycicdiff rules TOML file
    #[arg(long)]
    pub rules_file: Option<String>,

    /// Use aycicdiff rebuild mode for changed interfaces
    #[arg(long)]
    pub rebuild_interfaces: bool,

    /// Use aycicdiff bounce mode for changed interfaces
    #[arg(long)]
    pub bounce_interfaces: bool,

    /// Schedule reload before applying each device's config (minutes)
    #[arg(long)]
    pub safety_reload: Option<u32>,

    /// Device connection timeout in seconds [default: 30]
    #[arg(long, default_value = "30")]
    pub connect_timeout: u64,

    /// Command execution timeout in seconds [default: 30]
    #[arg(long, default_value = "30")]
    pub cmd_timeout: u64,

    /// Directory to store applied change logs
    #[arg(long)]
    pub changes_dir: Option<String>,

    /// Logging verbosity: error, warn, info, debug, trace [default: info]
    #[arg(long, default_value = "info")]
    pub log_level: LogLevel,

    /// Compute and display deltas without applying
    #[arg(long)]
    pub dry_run: bool,
}

impl Cli {
    /// Returns the effective target cursor branch name.
    #[allow(dead_code)]
    pub fn effective_cursor_branch(&self) -> String {
        self.target_cursor_branch
            .clone()
            .unwrap_or_else(|| format!("{}-cursor", self.target_latest_branch))
    }
}

#[derive(Debug, PartialEq)]
pub struct ValidationError(pub String);

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ValidationError {}

/// Validate flag combinations. Returns Err with a human-readable message on invalid combos.
pub fn validate_flags(cli: &Cli) -> Result<(), ValidationError> {
    if cli.batch_size < 1 {
        return Err(ValidationError(
            "--batch-size must be >= 1".into(),
        ));
    }

    if cli.trust_current_configs && cli.stop_on_adhoc_changes {
        return Err(ValidationError(
            "--trust-current-configs and --stop-on-adhoc-changes are incompatible: \
             cannot detect ad-hoc changes without device retrieval"
                .into(),
        ));
    }

    if cli.trust_current_configs && cli.retrieve_only {
        return Err(ValidationError(
            "--trust-current-configs and --retrieve-only are incompatible: \
             cannot retrieve without connecting"
                .into(),
        ));
    }

    if cli.trust_current_configs && cli.check_all_devices {
        return Err(ValidationError(
            "--trust-current-configs and --check-all-devices are incompatible: \
             cannot check devices without connecting"
                .into(),
        ));
    }

    if cli.only_devices.is_some() && cli.skip_devices.is_some() {
        return Err(ValidationError(
            "--only-devices and --skip-devices are mutually exclusive".into(),
        ));
    }

    if cli.rebuild_interfaces && cli.bounce_interfaces {
        return Err(ValidationError(
            "--rebuild-interfaces and --bounce-interfaces are mutually exclusive delta modes".into(),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args() -> Vec<&'static str> {
        vec![
            "aycfgapply",
            "--target-configs", "/tmp/target",
            "--current-configs", "/tmp/current",
            "--target-latest-branch", "main",
            "--current-latest-branch", "current",
            "--device-urls", "http://example.com/devices",
        ]
    }

    fn parse(extra: &[&str]) -> Result<Cli, clap::Error> {
        let mut args = base_args();
        args.extend_from_slice(extra);
        Cli::try_parse_from(args)
    }

    // --- RED: parsing tests ---

    #[test]
    fn test_required_flags_present() {
        let cli = parse(&[]).expect("base args should parse");
        assert_eq!(cli.target_configs, "/tmp/target");
        assert_eq!(cli.current_configs, "/tmp/current");
        assert_eq!(cli.target_latest_branch, "main");
        assert_eq!(cli.current_latest_branch, "current");
        assert_eq!(cli.device_urls, vec!["http://example.com/devices"]);
    }

    #[test]
    fn test_missing_required_flag_fails() {
        // Missing --device-urls
        let result = Cli::try_parse_from([
            "aycfgapply",
            "--target-configs", "/tmp/t",
            "--current-configs", "/tmp/c",
            "--target-latest-branch", "main",
            "--current-latest-branch", "cur",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn test_defaults() {
        let cli = parse(&[]).unwrap();
        assert_eq!(cli.batch_size, 1);
        assert_eq!(cli.connect_timeout, 30);
        assert_eq!(cli.cmd_timeout, 30);
        assert!(!cli.interactive);
        assert!(!cli.stop_on_adhoc_changes);
        assert!(!cli.check_all_devices);
        assert!(!cli.retrieve_only);
        assert!(!cli.direct);
        assert!(!cli.trust_current_configs);
        assert!(!cli.force);
        assert!(!cli.prefer_ipv4);
        assert!(!cli.rebuild_interfaces);
        assert!(!cli.bounce_interfaces);
        assert!(!cli.dry_run);
        assert!(cli.only_devices.is_none());
        assert!(cli.skip_devices.is_none());
        assert!(cli.username.is_none());
        assert!(cli.password.is_none());
        assert!(cli.rules_file.is_none());
        assert!(cli.safety_reload.is_none());
        assert!(cli.changes_dir.is_none());
        assert!(cli.target_cursor_branch.is_none());
    }

    #[test]
    fn test_effective_cursor_branch_default() {
        let cli = parse(&[]).unwrap();
        assert_eq!(cli.effective_cursor_branch(), "main-cursor");
    }

    #[test]
    fn test_effective_cursor_branch_explicit() {
        let cli = parse(&["--target-cursor-branch", "my-cursor"]).unwrap();
        assert_eq!(cli.effective_cursor_branch(), "my-cursor");
    }

    #[test]
    fn test_multiple_device_urls() {
        let cli = Cli::try_parse_from([
            "aycfgapply",
            "--target-configs", "/tmp/target",
            "--current-configs", "/tmp/current",
            "--target-latest-branch", "main",
            "--current-latest-branch", "current",
            "--device-urls", "http://a.com", "http://b.com",
        ]).unwrap();
        assert_eq!(cli.device_urls.len(), 2);
    }

    #[test]
    fn test_only_devices_comma_separated() {
        let cli = parse(&["--only-devices", "SN001,SN002"]).unwrap();
        let devs = cli.only_devices.unwrap();
        assert_eq!(devs, vec!["SN001", "SN002"]);
    }

    #[test]
    fn test_skip_devices_repeated() {
        let cli = parse(&["--skip-devices", "SN001", "--skip-devices", "SN002"]).unwrap();
        let devs = cli.skip_devices.unwrap();
        assert_eq!(devs, vec!["SN001", "SN002"]);
    }

    #[test]
    fn test_log_level_parsing() {
        let cli = parse(&["--log-level", "debug"]).unwrap();
        assert!(matches!(cli.log_level, LogLevel::Debug));
    }

    #[test]
    fn test_connection_type_ssh_kbd_interactive() {
        let cli = parse(&["--connection-type", "ssh-kbd-interactive"]).unwrap();
        assert!(matches!(cli.connection_type, ConnectionType::SshKbdInteractive));
    }

    // --- RED: validation tests ---

    #[test]
    fn test_validate_batch_size_zero_rejected() {
        // batch_size=0: clap parses it fine (it's a usize), validation must reject it.
        let mut cli = parse(&[]).unwrap();
        cli.batch_size = 0;
        let err = validate_flags(&cli).unwrap_err();
        assert!(err.0.contains("--batch-size"));
    }

    #[test]
    fn test_validate_batch_size_one_ok() {
        let cli = parse(&["--batch-size", "1"]).unwrap();
        assert!(validate_flags(&cli).is_ok());
    }

    #[test]
    fn test_validation_error_implements_std_error() {
        // Compile-time check: ValidationError must be usable as &dyn std::error::Error.
        let e = ValidationError("oops".into());
        let _: &dyn std::error::Error = &e;
    }

    #[test]
    fn test_validate_trust_with_stop_on_adhoc() {
        let cli = parse(&["--trust-current-configs", "--stop-on-adhoc-changes"]).unwrap();
        let err = validate_flags(&cli).unwrap_err();
        assert!(err.0.contains("--trust-current-configs"));
        assert!(err.0.contains("--stop-on-adhoc-changes"));
    }

    #[test]
    fn test_validate_trust_with_retrieve_only() {
        let cli = parse(&["--trust-current-configs", "--retrieve-only"]).unwrap();
        let err = validate_flags(&cli).unwrap_err();
        assert!(err.0.contains("--trust-current-configs"));
        assert!(err.0.contains("--retrieve-only"));
    }

    #[test]
    fn test_validate_trust_with_check_all_devices() {
        let cli = parse(&["--trust-current-configs", "--check-all-devices"]).unwrap();
        let err = validate_flags(&cli).unwrap_err();
        assert!(err.0.contains("--trust-current-configs"));
        assert!(err.0.contains("--check-all-devices"));
    }

    #[test]
    fn test_validate_only_and_skip_devices() {
        let cli = parse(&["--only-devices", "SN001", "--skip-devices", "SN002"]).unwrap();
        let err = validate_flags(&cli).unwrap_err();
        assert!(err.0.contains("--only-devices"));
        assert!(err.0.contains("--skip-devices"));
    }

    #[test]
    fn test_validate_rebuild_and_bounce() {
        let cli = parse(&["--rebuild-interfaces", "--bounce-interfaces"]).unwrap();
        let err = validate_flags(&cli).unwrap_err();
        assert!(err.0.contains("--rebuild-interfaces"));
        assert!(err.0.contains("--bounce-interfaces"));
    }

    #[test]
    fn test_validate_dry_run_with_interactive_is_ok() {
        // graceful: dry-run suppresses interactive, no error
        let cli = parse(&["--dry-run", "--interactive"]).unwrap();
        assert!(validate_flags(&cli).is_ok());
    }

    #[test]
    fn test_validate_retrieve_only_with_dry_run_is_ok() {
        let cli = parse(&["--retrieve-only", "--dry-run"]).unwrap();
        assert!(validate_flags(&cli).is_ok());
    }

    #[test]
    fn test_validate_valid_flags_ok() {
        let cli = parse(&[]).unwrap();
        assert!(validate_flags(&cli).is_ok());
    }
}
