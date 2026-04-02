mod apply;
mod changelog;
mod cli;
mod connector;
mod credentials;
mod delta;
mod devices;
mod git_ops;
mod lockfile;
mod normalize;
mod orchestrator;
mod retrieval;

use clap::Parser;
use std::sync::OnceLock;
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
    ctrlc::set_handler(move || {
        if let Some(path) = LOCK_PATH.get() {
            let _ = std::fs::remove_file(path);
        }
        std::process::exit(130);
    })
    .expect("Failed to register signal handler");
}

fn run() -> Result<(), (String, i32)> {
    let cli = cli::Cli::parse();

    // Initialize tracing early so subsequent messages go to the right place.
    init_tracing(&cli.log_level);

    // Validate flag combinations.
    cli::validate_flags(&cli)
        .map_err(|e| (e.to_string(), 4))?;

    // Acquire lockfile before doing any real work.
    let lock = lockfile::acquire_lock(&cli.current_configs, cli.force)
        .map_err(|e| (e, 4))?;

    // Store the lockfile path for the signal handler before registering it.
    let _ = LOCK_PATH.set(lock.path().to_path_buf());
    register_signal_handler();

    // Resolve credentials (CLI/env already resolved by Clap; prompt if still missing).
    let _credentials = credentials::resolve_credentials(cli.username, cli.password)
        .map_err(|e| (e, 4))?;

    info!("aycfgapply initialized");
    println!("aycfgapply initialized");

    // `lock` is dropped here, removing the lockfile before process::exit is called.
    Ok(())
}

fn main() {
    if let Err((msg, code)) = run() {
        eprintln!("Error: {msg}");
        std::process::exit(code);
    }
}
