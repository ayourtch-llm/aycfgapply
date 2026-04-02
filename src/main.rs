mod cli;
mod credentials;
mod lockfile;

use clap::Parser;
use tracing::info;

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

fn main() {
    let cli = cli::Cli::parse();

    // Initialize tracing early so subsequent messages go to the right place.
    init_tracing(&cli.log_level);

    // Validate flag combinations.
    if let Err(e) = cli::validate_flags(&cli) {
        eprintln!("Error: {e}");
        std::process::exit(4);
    }

    // Acquire lockfile before doing any real work.
    let _lock = match lockfile::acquire_lock(&cli.current_configs, cli.force) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(4);
        }
    };

    // Resolve credentials (CLI/env already resolved by Clap; prompt if still missing).
    let _credentials = match credentials::resolve_credentials(cli.username, cli.password) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(4);
        }
    };

    info!("aycfgapply initialized");
    println!("aycfgapply initialized");
}
