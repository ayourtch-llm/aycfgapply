use aycfgapply::cli;
use aycfgapply::connector;
use aycfgapply::credentials;
use aycfgapply::devices;
use aycfgapply::exit_codes;
use aycfgapply::git_ops;
use aycfgapply::lockfile;
use aycfgapply::orchestrator;
use aycfgapply::summary;

use clap::Parser;
use indexmap::IndexMap;
use orchestrator::RunSummary;
use std::io::Write as _;
use std::sync::OnceLock;
use std::time::Duration;
use tracing::info;

/// Global storage for the lockfile path so the signal handler can remove it.
static LOCK_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();

fn init_tracing(log_level: &cli::LogLevel) {
    let level_str = log_level.to_string();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level_str)),
        )
        .finish();
    tracing::subscriber::set_global_default(subscriber)
        .expect("Failed to set global tracing subscriber");
}

/// Register a Ctrl-C / SIGTERM handler that removes the lockfile then exits.
fn register_signal_handler() {
    if let Err(e) = ctrlc::set_handler(move || {
        if let Some(path) = LOCK_PATH.get() {
            let _ = std::fs::remove_file(path);
        }
        eprintln!("Interrupted, cleaning up...");
        std::process::exit(130);
    }) {
        // Log but do not panic — a duplicate registration (e.g. in tests) must
        // not bring down the process.
        eprintln!("Warning: could not register signal handler: {e}");
    }
}

/// Async inner function so we can use `.await` with the orchestrator.
async fn run_async() -> Result<(), (String, i32)> {
    let cli = cli::Cli::parse();

    // Initialize tracing early so subsequent messages go to the right place.
    init_tracing(&cli.log_level);

    // Validate flag combinations.
    cli::validate_flags(&cli)
        .map_err(|e| (e.to_string(), exit_codes::EXIT_FATAL))?;

    // Acquire lockfile before doing any real work.
    let lock = lockfile::acquire_lock(&cli.current_configs, cli.force)
        .map_err(|e| (e, exit_codes::EXIT_FATAL))?;

    // Store the lockfile path for the signal handler before registering it.
    let _ = LOCK_PATH.set(lock.path().to_path_buf());
    register_signal_handler();

    // Resolve credentials (CLI/env already resolved by Clap; prompt if still missing).
    let credentials = credentials::resolve_credentials(cli.username.clone(), cli.password.clone())
        .map_err(|e| (e, exit_codes::EXIT_FATAL))?;

    info!("aycfgapply initialized");

    // ── Step 6 (Phase 0): Open repositories ──────────────────────────────────
    let target_repo = git_ops::open_repo(std::path::Path::new(&cli.target_configs))
        .map_err(|e| (e.to_string(), exit_codes::EXIT_FATAL))?;
    let current_repo = git_ops::open_repo(std::path::Path::new(&cli.current_configs))
        .map_err(|e| (e.to_string(), exit_codes::EXIT_FATAL))?;

    // ── Step 7 (Phase 0): Validate that required branches exist ──────────────
    git_ops::validate_branch_exists(&target_repo, &cli.target_latest_branch)
        .map_err(|e| (e.to_string(), exit_codes::EXIT_FATAL))?;
    git_ops::validate_branch_exists(&current_repo, &cli.current_latest_branch)
        .map_err(|e| (e.to_string(), exit_codes::EXIT_FATAL))?;

    // ── Step 8 (Phase 0): Load device registry ───────────────────────────────
    // TODO: actual device registry loading requires aycallhome::try_load_devices_ordered
    // which is a future dependency not yet available. For now we use an empty map;
    // the orchestrator handles an empty device map gracefully (all devices skipped →
    // exit code 0).
    //
    // When aycallhome is added as a dependency, replace this block with:
    //   let device_map = load_device_registry(&cli.device_urls).await?;
    let device_map: IndexMap<String, devices::Device> = IndexMap::new();

    // ── Build OrchestratorConfig from CLI args ────────────────────────────────
    let orch_config = orchestrator::OrchestratorConfig {
        target_configs_path: std::path::PathBuf::from(&cli.target_configs),
        current_configs_path: std::path::PathBuf::from(&cli.current_configs),
        target_latest_branch: cli.target_latest_branch.clone(),
        current_latest_branch: cli.current_latest_branch.clone(),
        target_cursor_branch: cli.target_cursor_branch.clone(),
        direct: cli.direct,
        trust_current_configs: cli.trust_current_configs,
        retrieve_only: cli.retrieve_only,
        check_all_devices: cli.check_all_devices,
        dry_run: cli.dry_run,
        interactive: cli.interactive,
        stop_on_adhoc_changes: cli.stop_on_adhoc_changes,
        prefer_ipv4: cli.prefer_ipv4,
        connection_type: cli.connection_type.clone(),
        username: credentials.username,
        password: credentials.password,
        connect_timeout: Duration::from_secs(cli.connect_timeout),
        cmd_timeout: Duration::from_secs(cli.cmd_timeout),
        rules_file: cli.rules_file.as_ref().map(std::path::PathBuf::from),
        rebuild_interfaces: cli.rebuild_interfaces,
        bounce_interfaces: cli.bounce_interfaces,
        safety_reload: cli.safety_reload,
        changes_dir: cli.changes_dir.as_ref().map(std::path::PathBuf::from),
        batch_size: cli.batch_size,
        only_devices: cli.only_devices.clone(),
        skip_devices: cli.skip_devices.clone(),
    };

    // ── Run the orchestrator ──────────────────────────────────────────────────
    // Use a no-op connector — the real SSH connector depends on ayclic which is
    // a future dependency. When wired up, replace with the real connector.
    let connector = connector::NoOpConnector;
    let orch_result = orchestrator::run_orchestrator(
        orch_config,
        &connector,
        device_map,
        &target_repo,
        &current_repo,
    )
    .await;

    // ── Print summary and determine exit code ─────────────────────────────────
    let exit_code = match &orch_result {
        Ok(run_summary) => {
            let summary_text = summary::format_summary(run_summary);
            print!("{summary_text}");
            exit_codes::determine_exit_code(run_summary, None)
        }
        Err(orch_err) => {
            // On AdhocChangesDetected print whatever partial summary is available
            // (use a default since the error carries only serials, not a RunSummary).
            // For other errors just report and exit.
            match orch_err {
                orchestrator::OrchestratorError::AdhocChangesDetected(serials) => {
                    eprintln!(
                        "Stopping: ad-hoc changes detected on: {}",
                        serials.join(", ")
                    );
                    // Print a default summary so callers always get structured output.
                    let summary_text = summary::format_summary(&RunSummary::default());
                    print!("{summary_text}");
                }
                _ => {
                    eprintln!("Fatal error: {orch_err}");
                }
            }
            exit_codes::determine_exit_code(&RunSummary::default(), Some(orch_err))
        }
    };

    // Flush stdout before releasing the lock and exiting to ensure summary output
    // is not truncated when stdout is piped.
    let _ = std::io::stdout().flush();

    // `lock` is dropped here, removing the lockfile before process::exit is called.
    drop(lock);

    if exit_code != 0 {
        // Use a sentinel error to carry the exit code out.
        return Err((String::new(), exit_code));
    }
    Ok(())
}

fn run() -> Result<(), (String, i32)> {
    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| (format!("Failed to start async runtime: {e}"), exit_codes::EXIT_FATAL))?;
    rt.block_on(run_async())
}

fn main() {
    if let Err((msg, code)) = run() {
        if !msg.is_empty() {
            eprintln!("Error: {msg}");
        }
        let _ = std::io::stdout().flush();
        std::process::exit(code);
    }
}
