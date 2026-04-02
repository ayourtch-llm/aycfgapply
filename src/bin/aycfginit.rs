//! `aycfginit` — bootstrap a config repo by fetching running configs from all registry devices.

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use tracing::{error, info, warn};

use aycfgapply::cisco_connector::CiscoIosConnector;
use aycfgapply::cli::{ConnectionType, LogLevel};
use aycfgapply::credentials::resolve_credentials;
use aycfgapply::git_ops::{open_repo, validate_branch_exists};
use aycfgapply::init::{run_init, InitConfig};
use aycfgapply::registry::load_device_registry;

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Parser)]
#[command(
    name = "aycfginit",
    about = "Bootstrap a config repo by fetching running configs from all registry devices"
)]
struct Cli {
    /// One or more URLs serving aycallhome device JSON
    #[arg(long, required = true, num_args = 1..)]
    device_urls: Vec<String>,

    /// Path to the git repo to populate
    #[arg(long, required = true)]
    output_repo: String,

    /// Branch to commit to
    #[arg(long, default_value = "main")]
    branch: String,

    /// Device SSH username
    #[arg(long, env = "AYCFG_USERNAME")]
    username: Option<String>,

    /// Device SSH password
    #[arg(long, env = "AYCFG_PASSWORD")]
    password: Option<String>,

    /// Connection type: ssh | telnet | ssh-kbd-interactive
    #[arg(long, default_value = "ssh")]
    connection_type: ConnectionType,

    /// Connection timeout in seconds
    #[arg(long, default_value = "30")]
    connect_timeout: u64,

    /// Command execution timeout in seconds
    #[arg(long, default_value = "30")]
    cmd_timeout: u64,

    /// Max devices to process concurrently per batch
    #[arg(long, default_value = "10")]
    batch_size: usize,

    /// Prefer IPv4 when connecting to devices
    #[arg(long)]
    prefer_ipv4: bool,

    /// Only process these devices (comma-separated or repeated)
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    only_devices: Option<Vec<String>>,

    /// Exclude these devices (comma-separated or repeated)
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    skip_devices: Option<Vec<String>>,

    /// Logging verbosity: error, warn, info, debug, trace
    #[arg(long, default_value = "info")]
    log_level: LogLevel,
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    // Initialise logging.
    let filter = tracing_subscriber::EnvFilter::new(cli.log_level.to_string());
    tracing_subscriber::fmt().with_env_filter(filter).init();

    std::process::exit(run(cli).await);
}

/// Inner run — returns the exit code:
/// * 0 — at least one device retrieved successfully
/// * 1 — all retrievals failed (but no fatal error)
/// * 2 — fatal error (repo not found, branch not found, commit failed, …)
async fn run(cli: Cli) -> i32 {
    // --- Validate flag combinations -----------------------------------------

    if cli.only_devices.is_some() && cli.skip_devices.is_some() {
        error!("--only-devices and --skip-devices are mutually exclusive");
        return 2;
    }

    // --- Open output repo ---------------------------------------------------

    let repo_path = PathBuf::from(&cli.output_repo);
    let repo = match open_repo(&repo_path) {
        Ok(r) => r,
        Err(e) => {
            error!("Cannot open output repo '{}': {e}", cli.output_repo);
            return 2;
        }
    };

    // --- Validate branch exists ---------------------------------------------

    if let Err(e) = validate_branch_exists(&repo, &cli.branch) {
        error!("Branch '{}' not found in '{}': {e}", cli.branch, cli.output_repo);
        return 2;
    }

    // --- Resolve credentials ------------------------------------------------

    let creds = match resolve_credentials(cli.username, cli.password) {
        Ok(c) => c,
        Err(e) => {
            error!("Credential error: {e}");
            return 2;
        }
    };

    // --- Load device registry -----------------------------------------------

    info!("Loading device registry from {} URL(s)…", cli.device_urls.len());
    let device_map = match load_device_registry(&cli.device_urls).await {
        Ok(m) => m,
        Err(e) => {
            error!("Failed to load device registry: {e}");
            return 2;
        }
    };

    if device_map.is_empty() {
        warn!("Device registry is empty — nothing to retrieve.");
        return 0;
    }

    info!("Registry contains {} device(s).", device_map.len());

    // --- Build init config --------------------------------------------------

    let config = InitConfig {
        branch: cli.branch.clone(),
        username: creds.username,
        password: creds.password,
        connection_type: cli.connection_type,
        connect_timeout: Duration::from_secs(cli.connect_timeout),
        cmd_timeout: Duration::from_secs(cli.cmd_timeout),
        batch_size: cli.batch_size,
        prefer_ipv4: cli.prefer_ipv4,
        only_devices: cli.only_devices,
        skip_devices: cli.skip_devices,
    };

    // --- Run init -----------------------------------------------------------

    let connector = CiscoIosConnector;
    let summary = match run_init(&config, &connector, &device_map, &repo).await {
        Ok(s) => s,
        Err(e) => {
            error!("Fatal error during init: {e}");
            return 2;
        }
    };

    // --- Print summary ------------------------------------------------------

    let n_retrieved = summary.retrieved.len();
    let n_failed = summary.failed.len();
    let n_skipped = summary.skipped.len();

    println!(
        "aycfginit complete: {} retrieved, {} failed, {} skipped",
        n_retrieved, n_failed, n_skipped
    );

    if !summary.skipped.is_empty() {
        println!("Skipped devices:");
        for (serial, reason) in &summary.skipped {
            println!("  {serial}: {reason}");
        }
    }

    if !summary.failed.is_empty() {
        println!("Failed devices:");
        for (serial, reason) in &summary.failed {
            println!("  {serial}: {reason}");
        }
    }

    // Flush stdout so the caller sees output before exit.
    use std::io::Write;
    let _ = std::io::stdout().flush();

    // Exit code: 0 if any succeeded, 1 if all retrievals failed, 2 on fatal.
    if n_retrieved == 0 && (n_failed > 0 || n_skipped > 0) {
        1
    } else {
        0
    }
}
