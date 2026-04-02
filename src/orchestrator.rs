//! Stage 6: Main workflow orchestrator (Phases 0-3).
//!
//! This module ties together git_ops, retrieval, delta, apply and changelog to
//! execute the full aycfgapply algorithm.  It is intentionally written to be
//! testable in isolation: it accepts pre-built repositories and device maps
//! rather than reading from CLI globals.

use std::path::PathBuf;
use std::time::Duration;

use indexmap::IndexMap;
use tracing::{info, warn};

use crate::apply::{process_application_batch, ApplyResult, BatchOptions, DeviceChange};
use crate::changelog::ChangeLogParams;
use crate::cli::ConnectionType;
use crate::connector::{ChangeSafety, DeviceConnector};
use crate::delta::compute_delta;
use crate::devices::{build_retrieval_and_application_sets, derive_change_set, filter_devices, Device};
use crate::git_ops::{
    self, advance_cursor, commit_files, diff_cfg_files, ensure_cursor_branch,
    get_branch_commit_oid, get_commit_message, list_cfg_files_at_branch, read_file_at_branch,
    validate_linear_history, ThreadSafeRepo,
};
use crate::normalize::{parse_hostname, validate_target_config};
use crate::retrieval::{detect_adhoc_changes, retrieve_device_configs, DeviceState};

// ---------------------------------------------------------------------------
// Public configuration type
// ---------------------------------------------------------------------------

/// All parameters needed to run the orchestrator.
#[derive(Debug, Clone)]
pub struct OrchestratorConfig {
    // Repo paths
    pub target_configs_path: PathBuf,
    pub current_configs_path: PathBuf,
    // Branch names
    pub target_latest_branch: String,
    pub current_latest_branch: String,
    pub target_cursor_branch: Option<String>, // computed default if None
    // Mode flags
    pub direct: bool,
    pub trust_current_configs: bool,
    pub retrieve_only: bool,
    pub check_all_devices: bool,
    pub dry_run: bool,
    pub interactive: bool,
    pub stop_on_adhoc_changes: bool,
    // Device connection
    pub prefer_ipv4: bool,
    pub connection_type: ConnectionType,
    pub username: String,
    pub password: String,
    pub connect_timeout: Duration,
    pub cmd_timeout: Duration,
    // Delta options
    pub rules_file: Option<PathBuf>,
    pub rebuild_interfaces: bool,
    pub bounce_interfaces: bool,
    pub safety_reload: Option<u32>,
    // Output
    pub changes_dir: Option<PathBuf>,
    pub batch_size: usize,
    // Filters
    pub only_devices: Option<Vec<String>>,
    pub skip_devices: Option<Vec<String>>,
}

impl OrchestratorConfig {
    /// Compute the effective cursor branch name.
    pub fn effective_cursor_branch(&self) -> String {
        self.target_cursor_branch
            .clone()
            .unwrap_or_else(|| format!("{}-cursor", self.target_latest_branch))
    }
}

// ---------------------------------------------------------------------------
// Run summary
// ---------------------------------------------------------------------------

/// Accumulated results from running the orchestrator.
#[derive(Debug, Default)]
pub struct RunSummary {
    /// Serials of devices that had config successfully applied.
    pub devices_changed: Vec<String>,
    /// Devices that were skipped, with reason.
    pub devices_skipped: Vec<(String, String)>,
    /// Devices that encountered an error, with the error message.
    pub devices_failed: Vec<(String, String)>,
    /// Non-fatal warnings accumulated during the run.
    pub warnings: Vec<String>,
    /// How many cursor steps completed (0 in --direct mode).
    pub cursor_steps_completed: usize,
}

// ---------------------------------------------------------------------------
// Orchestrator error
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum OrchestratorError {
    /// A git operation failed.
    Git(git_ops::GitOpsError),
    /// Ad-hoc changes were detected and --stop-on-adhoc-changes was set.
    AdhocChangesDetected(Vec<String>),
    /// The target device universe is empty (nothing to do).
    EmptyUniverse,
    /// A delta computation failed.
    DeltaError(String),
    /// A generic setup / logic error.
    Other(String),
}

impl std::fmt::Display for OrchestratorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OrchestratorError::Git(e) => write!(f, "git error: {e}"),
            OrchestratorError::AdhocChangesDetected(serials) => {
                write!(f, "ad-hoc changes detected on: {}", serials.join(", "))
            }
            OrchestratorError::EmptyUniverse => {
                write!(f, "no reachable target devices after filtering")
            }
            OrchestratorError::DeltaError(s) => write!(f, "delta error: {s}"),
            OrchestratorError::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for OrchestratorError {}

impl From<git_ops::GitOpsError> for OrchestratorError {
    fn from(e: git_ops::GitOpsError) -> Self {
        OrchestratorError::Git(e)
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Format the commit message for a batch apply commit (step 15).
fn format_apply_commit_message(serials: &[String]) -> String {
    let n = serials.len();
    let mut msg = format!("Apply config changes ({n} devices)\n");

    let max = 20;
    if n <= max {
        msg.push('\n');
        for s in serials {
            msg.push_str(s);
            msg.push('\n');
        }
    } else {
        msg.push('\n');
        for s in &serials[..max] {
            msg.push_str(s);
            msg.push('\n');
        }
        msg.push_str(&format!("... and {} more\n", n - max));
    }

    msg
}

/// Resolve git author identity from repo config, falling back to defaults.
fn resolve_author(repo: &ThreadSafeRepo) -> (String, String) {
    let local = repo.to_thread_local();
    let cfg = local.config_snapshot();

    let name = cfg
        .string("user.name")
        .and_then(|b| String::from_utf8(b.into_owned().to_vec()).ok())
        .unwrap_or_else(|| "aycfgapply".to_string());

    let email = cfg
        .string("user.email")
        .and_then(|b| String::from_utf8(b.into_owned().to_vec()).ok())
        .unwrap_or_else(|| "aycfgapply@localhost".to_string());

    (name, email)
}

// ---------------------------------------------------------------------------
// Inner "one pass" logic (Steps 9-16 at a given cursor position)
// ---------------------------------------------------------------------------

/// Context needed to run one pass of Phases 1 + 2 at a cursor position.
struct PassContext<'a> {
    target_repo: &'a ThreadSafeRepo,
    current_repo: &'a ThreadSafeRepo,
    device_map: &'a IndexMap<String, Device>,
    config: &'a OrchestratorConfig,
    connector: &'a dyn DeviceConnector,
    target_branch: &'a str, // cursor branch (or latest in --direct)
    /// For cursor mode: 1-based index of this pass (0 = direct mode or initial pass).
    cursor_step_index: usize,
    /// For cursor mode: total number of cursor steps (0 = direct mode).
    cursor_total_steps: usize,
}

/// Result of one pass.
struct PassResult {
    changed: Vec<String>,
    skipped: Vec<(String, String)>,
    failed: Vec<(String, String)>,
    warnings: Vec<String>,
    /// True when the target device universe was empty after filtering (nothing to do).
    empty_universe: bool,
}

/// Run steps 9-16 for one cursor position.
async fn run_one_pass(ctx: &PassContext<'_>) -> Result<PassResult, OrchestratorError> {
    let mut result = PassResult {
        changed: Vec::new(),
        skipped: Vec::new(),
        failed: Vec::new(),
        warnings: Vec::new(),
        empty_universe: false,
    };

    // ── Step 9: discover target device universe ──────────────────────────────
    let target_cfg_files = list_cfg_files_at_branch(ctx.target_repo, ctx.target_branch)?;

    // ── Step 10: determine change set ────────────────────────────────────────
    let diff_files = diff_cfg_files(
        ctx.target_repo,
        ctx.target_branch,
        ctx.current_repo,
        &ctx.config.current_latest_branch,
    )?;

    let (change_set, all_targets) = derive_change_set(&target_cfg_files, &diff_files);

    // ── Step 9 (continued): check for empty device universe ─────────────────
    // Filter the full target universe to reachable devices; if none remain, signal
    // "nothing to do" so the orchestrator can exit with code 0.
    let (universe_devices, _skipped_universe) = filter_devices(
        &all_targets,
        ctx.device_map,
        &ctx.config.only_devices,
        &ctx.config.skip_devices,
        ctx.config.prefer_ipv4,
    );
    if universe_devices.is_empty() {
        result.empty_universe = true;
        return Ok(result);
    }

    let (retrieval_serials, application_serials) = build_retrieval_and_application_sets(
        &change_set,
        &all_targets,
        ctx.config.check_all_devices,
    );

    // Filter retrieval set to reachable devices
    let (retrieval_devices, skipped_retrieval) = filter_devices(
        &retrieval_serials,
        ctx.device_map,
        &ctx.config.only_devices,
        &ctx.config.skip_devices,
        ctx.config.prefer_ipv4,
    );

    // Collect skipped from retrieval filtering
    for (serial, reason) in &skipped_retrieval {
        result.skipped.push((serial.clone(), reason.clone()));
    }

    // If the application set is empty after filtering, we're done.
    let (application_devices, skipped_app) = filter_devices(
        &application_serials,
        ctx.device_map,
        &ctx.config.only_devices,
        &ctx.config.skip_devices,
        ctx.config.prefer_ipv4,
    );

    for (serial, reason) in &skipped_app {
        // Only add if not already added from retrieval filtering
        if !result.skipped.iter().any(|(s, _)| s == serial) {
            result.skipped.push((serial.clone(), reason.clone()));
        }
    }

    // ── Phase 1: Retrieve device configs ────────────────────────────────────
    // Keyed by serial → DeviceState
    let mut device_states: IndexMap<String, DeviceState> = IndexMap::new();

    if !ctx.config.trust_current_configs {
        let retrieval_pairs: Vec<(String, String)> = retrieval_devices
            .iter()
            .map(|(serial, _, ip)| (serial.clone(), ip.clone()))
            .collect();

        let (states, failed_retrieval) = retrieve_device_configs(
            ctx.connector,
            &retrieval_pairs,
            &ctx.config.username,
            &ctx.config.password,
            ctx.config.connection_type.clone(),
            ctx.config.connect_timeout,
            ctx.config.cmd_timeout,
            ctx.config.batch_size.max(1),
        )
        .await;

        for (serial, reason) in failed_retrieval {
            result.failed.push((serial, reason));
        }

        // ── Step 12: detect ad-hoc changes and commit ────────────────────────
        let (newly_retrieved, adhoc_changed, should_stop) = detect_adhoc_changes(
            &states,
            ctx.current_repo,
            &ctx.config.current_latest_branch,
            ctx.config.stop_on_adhoc_changes,
        )?;

        // Commit newly-retrieved configs
        if !newly_retrieved.is_empty() {
            let files: Vec<(PathBuf, String)> = states
                .iter()
                .filter(|s| newly_retrieved.contains(&s.serial))
                .map(|s| {
                    (
                        PathBuf::from(format!("{}.cfg", s.serial)),
                        s.running_config.clone(),
                    )
                })
                .collect();

            if !files.is_empty() {
                let msg = format!(
                    "Retrieve initial configs from devices: {}",
                    newly_retrieved.join(", ")
                );
                let (author_name, author_email) = resolve_author(ctx.current_repo);
                commit_files(
                    ctx.current_repo,
                    &ctx.config.current_latest_branch,
                    &files,
                    &msg,
                    &author_name,
                    &author_email,
                )?;
                info!("Committed newly-retrieved configs for: {:?}", newly_retrieved);
            }
        }

        // Handle ad-hoc changes
        if should_stop {
            return Err(OrchestratorError::AdhocChangesDetected(adhoc_changed));
        }

        if !adhoc_changed.is_empty() {
            let files: Vec<(PathBuf, String)> = states
                .iter()
                .filter(|s| adhoc_changed.contains(&s.serial))
                .map(|s| {
                    (
                        PathBuf::from(format!("{}.cfg", s.serial)),
                        s.running_config.clone(),
                    )
                })
                .collect();

            if !files.is_empty() {
                let msg = format!(
                    "Record ad-hoc on-device changes: {}",
                    adhoc_changed.join(", ")
                );
                let (author_name, author_email) = resolve_author(ctx.current_repo);
                commit_files(
                    ctx.current_repo,
                    &ctx.config.current_latest_branch,
                    &files,
                    &msg,
                    &author_name,
                    &author_email,
                )?;
                warn!("Committed ad-hoc changes for: {:?}", adhoc_changed);
            }
        }

        for state in states {
            device_states.insert(state.serial.clone(), state);
        }
    }

    // ── Step 13: --retrieve-only early exit ──────────────────────────────────
    if ctx.config.retrieve_only {
        return Ok(result);
    }

    // ── Phase 2: Delta computation and application ───────────────────────────
    let safety = match ctx.config.safety_reload {
        Some(minutes) => ChangeSafety::DelayedReload { minutes },
        None => ChangeSafety::None,
    };

    // Process in batches
    let batch_size = ctx.config.batch_size.max(1);

    for chunk in application_devices.chunks(batch_size) {
        // B1 & B2: declare per-batch accumulators inside the loop so each batch
        // commit only includes that batch's serials and files.
        let mut committed_serials: Vec<String> = Vec::new();
        let mut batch_changed_files: Vec<(PathBuf, String)> = Vec::new();
        let mut changes: Vec<DeviceChange> = Vec::new();

        for (serial, _device, ip) in chunk {
            // Read target config at cursor branch
            let target_cfg_filename = format!("{serial}.cfg");
            let target_config =
                match read_file_at_branch(ctx.target_repo, ctx.target_branch, &target_cfg_filename)? {
                    Some(c) => c,
                    None => {
                        warn!("Target config for {serial} missing at branch {}", ctx.target_branch);
                        result.skipped.push((serial.clone(), "target config not found".to_string()));
                        continue;
                    }
                };

            // Read current config from current-configs (reflecting any Phase 1 updates)
            let current_config = read_file_at_branch(
                ctx.current_repo,
                &ctx.config.current_latest_branch,
                &target_cfg_filename,
            )?
            .unwrap_or_default();

            // Derive hostname: from retrieved state or from current config in repo
            let hostname = device_states
                .get(serial)
                .and_then(|s| s.hostname.clone())
                .or_else(|| parse_hostname(&current_config));

            // A3: Validate target config before proceeding (spec step 14d)
            if !validate_target_config(&target_config) {
                warn!(
                    "Target config for {serial} failed validation — skipping",
                );
                result.skipped.push((serial.clone(), "target config failed validation".to_string()));
                continue;
            }

            // show_version from Phase 1
            let show_version = device_states
                .get(serial)
                .map(|s| s.show_version.clone());

            // Compute delta
            let delta = compute_delta(
                &current_config,
                &target_config,
                show_version.as_deref(),
                ctx.config.rules_file.as_deref(),
                ctx.config.rebuild_interfaces,
                ctx.config.bounce_interfaces,
            )
            .map_err(OrchestratorError::DeltaError)?;

            changes.push(DeviceChange {
                serial: serial.clone(),
                ip: ip.clone(),
                hostname,
                target_config,
                current_config,
                show_version,
                delta,
            });
        }

        if changes.is_empty() {
            continue;
        }

        let opts = BatchOptions {
            interactive: ctx.config.interactive,
            dry_run: ctx.config.dry_run,
            changes_dir: ctx.config.changes_dir.as_deref(),
            safety: safety.clone(),
            conntype: ctx.config.connection_type.clone(),
            username: &ctx.config.username,
            password: &ctx.config.password,
            connect_timeout: ctx.config.connect_timeout,
            cmd_timeout: ctx.config.cmd_timeout,
            batch_size: ctx.config.batch_size.max(1),
        };

        let target_path_str = ctx.target_configs_path().to_string_lossy().to_string();
        let current_path_str = ctx.current_configs_path().to_string_lossy().to_string();
        let target_branch_str = ctx.target_branch.to_string();
        let current_branch_str = ctx.config.current_latest_branch.clone();
        let safety_str = match &safety {
            ChangeSafety::None => "none".to_string(),
            ChangeSafety::DelayedReload { minutes } => format!("delayed-reload {minutes}m"),
        };
        // A6: Include step index in cursor mode changelog field
        let mode_str = if ctx.config.direct {
            "direct".to_string()
        } else if ctx.cursor_total_steps > 0 && ctx.cursor_step_index > 0 {
            format!("cursor (step {} of {})", ctx.cursor_step_index, ctx.cursor_total_steps)
        } else {
            "cursor".to_string()
        };
        let rebuild = ctx.config.rebuild_interfaces;
        let bounce = ctx.config.bounce_interfaces;
        let dry_run = ctx.config.dry_run;

        // Get current repo HEAD oid and message for changelog
        let current_oid = get_branch_commit_oid(ctx.current_repo, &ctx.config.current_latest_branch)
            .unwrap_or_else(|_| gix::ObjectId::null(gix::hash::Kind::Sha1));
        let current_msg = get_commit_message(ctx.current_repo, current_oid)
            .unwrap_or_else(|_| String::new());
        let target_oid = get_branch_commit_oid(ctx.target_repo, ctx.target_branch)
            .unwrap_or_else(|_| gix::ObjectId::null(gix::hash::Kind::Sha1));
        let target_msg = get_commit_message(ctx.target_repo, target_oid)
            .unwrap_or_else(|_| String::new());

        let make_changelog = move |change: &DeviceChange| -> ChangeLogParams {
            ChangeLogParams {
                serial: change.serial.clone(),
                hostname: change.hostname.clone(),
                ip: change.ip.clone(),
                target_repo_path: target_path_str.clone(),
                target_branch: target_branch_str.clone(),
                target_commit_oid: target_oid.to_string(),
                target_commit_message: target_msg.clone(),
                current_repo_path: current_path_str.clone(),
                current_branch: current_branch_str.clone(),
                current_commit_oid: current_oid.to_string(),
                current_commit_message: current_msg.clone(),
                mode: mode_str.clone(),
                rebuild,
                bounce,
                safety: safety_str.clone(),
                dry_run,
                delta: change.delta.clone(),
            }
        };

        let apply_results = process_application_batch(
            &changes,
            ctx.connector,
            &opts,
            &make_changelog,
        )
        .await;

        // Step 15: collect batch results, update files for commit
        let (author_name, author_email) = resolve_author(ctx.current_repo);

        for apply_result in &apply_results {
            match apply_result {
                ApplyResult::Applied { serial, post_config, mismatch } => {
                    if *mismatch {
                        result.warnings.push(format!("Post-apply config mismatch for {serial}"));
                    }
                    result.changed.push(serial.clone());
                    committed_serials.push(serial.clone());
                    batch_changed_files.push((
                        PathBuf::from(format!("{serial}.cfg")),
                        post_config.clone(),
                    ));
                }
                ApplyResult::Skipped { serial, reason } => {
                    result.skipped.push((serial.clone(), reason.clone()));
                }
                ApplyResult::Failed { serial, error } => {
                    result.failed.push((serial.clone(), error.clone()));
                }
            }
        }

        // Commit the batch if there are changes (Step 15)
        if !batch_changed_files.is_empty() && !ctx.config.dry_run {
            let msg = format_apply_commit_message(&committed_serials);
            commit_files(
                ctx.current_repo,
                &ctx.config.current_latest_branch,
                &batch_changed_files,
                &msg,
                &author_name,
                &author_email,
            )?;
        }
    }

    Ok(result)
}

/// Helper accessor - we need paths in make_changelog closure but PassContext borrows config.
impl<'a> PassContext<'a> {
    fn target_configs_path(&self) -> &PathBuf {
        &self.config.target_configs_path
    }
    fn current_configs_path(&self) -> &PathBuf {
        &self.config.current_configs_path
    }
}

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

/// Run the full orchestration algorithm (Phases 0-3) using pre-opened repositories.
///
/// The caller is responsible for Steps 1-5 (flag validation, credentials, lockfile,
/// opening repos, validating that branches exist). This function handles Steps 6-18.
pub async fn run_orchestrator(
    config: OrchestratorConfig,
    connector: &dyn DeviceConnector,
    device_map: IndexMap<String, Device>,
    target_repo: &ThreadSafeRepo,
    current_repo: &ThreadSafeRepo,
) -> Result<RunSummary, OrchestratorError> {
    let mut summary = RunSummary::default();

    // ── Step 6: ensure cursor branch (non-direct mode) ────────────────────────
    let cursor_branch = config.effective_cursor_branch();

    if !config.direct {
        ensure_cursor_branch(target_repo, &cursor_branch, &config.target_latest_branch)?;

        // ── Step 7: validate linear history ──────────────────────────────────
        let history_oids =
            validate_linear_history(target_repo, &cursor_branch, &config.target_latest_branch)?;

        info!(
            "Linear history validated: {} commits between cursor and latest",
            history_oids.len()
        );

        // Total cursor steps = number of commits to advance through (A6).
        let total_steps = history_oids.len();

        // ── Phase 1+2 at initial cursor position ──────────────────────────────
        {
            let ctx = PassContext {
                target_repo,
                current_repo,
                device_map: &device_map,
                config: &config,
                connector,
                target_branch: &cursor_branch,
                cursor_step_index: 0, // initial pass, not a numbered step yet
                cursor_total_steps: total_steps,
            };
            let pass = run_one_pass(&ctx).await?;
            // B3: If the initial pass found no reachable devices, exit cleanly (spec step 9).
            if pass.empty_universe {
                return Ok(summary);
            }
            summary.devices_changed.extend(pass.changed);
            summary.devices_skipped.extend(pass.skipped);
            summary.devices_failed.extend(pass.failed);
            summary.warnings.extend(pass.warnings);
        }

        // ── Phase 3: cursor advancement loop ─────────────────────────────────
        // Re-read history_oids because the cursor may have been created fresh;
        // in that case history_oids is empty (cursor == latest) and we loop 0 times.
        for (step_idx, next_oid) in history_oids.iter().enumerate() {
            // Advance cursor to next commit
            advance_cursor(target_repo, &cursor_branch, *next_oid)?;
            summary.cursor_steps_completed += 1;
            info!("Cursor advanced to {next_oid}");

            let ctx = PassContext {
                target_repo,
                current_repo,
                device_map: &device_map,
                config: &config,
                connector,
                target_branch: &cursor_branch,
                cursor_step_index: step_idx + 1, // 1-based (A6)
                cursor_total_steps: total_steps,
            };
            let pass = run_one_pass(&ctx).await?;
            // In cursor mode, empty_universe per step is OK — cursor still advances.
            summary.devices_changed.extend(pass.changed);
            summary.devices_skipped.extend(pass.skipped);
            summary.devices_failed.extend(pass.failed);
            summary.warnings.extend(pass.warnings);
        }
    } else {
        // ── Direct mode: single pass against target-latest ───────────────────
        let ctx = PassContext {
            target_repo,
            current_repo,
            device_map: &device_map,
            config: &config,
            connector,
            target_branch: &config.target_latest_branch,
            cursor_step_index: 0,
            cursor_total_steps: 0,
        };
        let pass = run_one_pass(&ctx).await?;
        // B3: In direct mode, empty universe = nothing to do, return empty summary.
        if pass.empty_universe {
            return Ok(summary);
        }
        summary.devices_changed.extend(pass.changed);
        summary.devices_skipped.extend(pass.skipped);
        summary.devices_failed.extend(pass.failed);
        summary.warnings.extend(pass.warnings);
    }

    Ok(summary)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connector::{MockDeviceConnector, MockDeviceResponses};
    use gix::ObjectId;
    use indexmap::IndexMap;
    use std::collections::HashMap;
    use std::path::Path;
    use tempfile::TempDir;

    // ── test helpers ─────────────────────────────────────────────────────────

    fn run_git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git CLI required");
        assert!(status.success(), "git {} failed", args.join(" "));
    }

    fn init_repo(dir: &Path, branch: &str) {
        run_git(dir, &["init", "-b", branch]);
        run_git(dir, &["config", "user.name", "Test"]);
        run_git(dir, &["config", "user.email", "test@example.com"]);
    }

    fn add_and_commit(dir: &Path, files: &[(&str, &str)], msg: &str) {
        for (name, content) in files {
            std::fs::write(dir.join(name), content).unwrap();
            run_git(dir, &["add", name]);
        }
        run_git(dir, &["commit", "-m", msg]);
    }

    fn open_repo(path: &Path) -> ThreadSafeRepo {
        git_ops::open_repo(path).expect("open_repo")
    }

    fn make_device(serial: &str, ip: &str) -> Device {
        Device {
            serial: serial.to_string(),
            hostname: Some(format!("router-{serial}")),
            last_ipv4: Some(ip.to_string()),
            last_ipv6: None,
            last_seen_ts: None,
        }
    }

    fn device_map(pairs: &[(&str, &str)]) -> IndexMap<String, Device> {
        pairs
            .iter()
            .map(|(s, ip)| (s.to_string(), make_device(s, ip)))
            .collect()
    }

    fn base_config(serial: &str) -> OrchestratorConfig {
        OrchestratorConfig {
            target_configs_path: PathBuf::from("/tmp/target"),
            current_configs_path: PathBuf::from("/tmp/current"),
            target_latest_branch: "main".to_string(),
            current_latest_branch: "current".to_string(),
            target_cursor_branch: None,
            direct: true,
            trust_current_configs: false,
            retrieve_only: false,
            check_all_devices: false,
            dry_run: false,
            interactive: false,
            stop_on_adhoc_changes: false,
            prefer_ipv4: true,
            connection_type: ConnectionType::Ssh,
            username: "admin".to_string(),
            password: "pass".to_string(),
            connect_timeout: Duration::from_secs(5),
            cmd_timeout: Duration::from_secs(5),
            rules_file: None,
            rebuild_interfaces: false,
            bounce_interfaces: false,
            safety_reload: None,
            changes_dir: None,
            batch_size: 10,
            only_devices: None,
            skip_devices: None,
        }
    }

    /// A realistic IOS config that passes validate_target_config.
    fn ios_cfg(hostname: &str) -> String {
        format!(
            "version 15.2\nhostname {hostname}\ninterface GigabitEthernet0/0\n ip address 10.0.0.1 255.255.255.0\nend\n"
        )
    }

    // ── Test 1: Direct mode, 2 devices both succeed ───────────────────────────

    #[tokio::test]
    async fn test_direct_two_devices_both_succeed() {
        let target_dir = tempfile::tempdir().unwrap();
        let current_dir = tempfile::tempdir().unwrap();

        // target-configs: FCW1 and FCW2 with new hostnames
        init_repo(target_dir.path(), "main");
        add_and_commit(
            target_dir.path(),
            &[
                ("FCW1.cfg", &ios_cfg("FCW1-new")),
                ("FCW2.cfg", &ios_cfg("FCW2-new")),
            ],
            "target configs",
        );

        // current-configs: FCW1 and FCW2 with old hostnames
        init_repo(current_dir.path(), "current");
        add_and_commit(
            current_dir.path(),
            &[
                ("FCW1.cfg", &ios_cfg("FCW1-old")),
                ("FCW2.cfg", &ios_cfg("FCW2-old")),
            ],
            "current configs",
        );

        let target_repo = open_repo(target_dir.path());
        let current_repo = open_repo(current_dir.path());

        // Mock connector: both devices return new config after apply
        let post_cfg1 = ios_cfg("FCW1-new");
        let post_cfg2 = ios_cfg("FCW2-new");
        let mut responses = HashMap::new();
        responses.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(&ios_cfg("FCW1-old"), "IOS 15.2"),
        );
        responses.insert(
            "10.0.0.2".to_string(),
            MockDeviceResponses::new(&ios_cfg("FCW2-old"), "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(responses);

        let dmap = device_map(&[("FCW1", "10.0.0.1"), ("FCW2", "10.0.0.2")]);
        let mut cfg = base_config("FCW1");
        cfg.target_configs_path = target_dir.path().to_path_buf();
        cfg.current_configs_path = current_dir.path().to_path_buf();
        cfg.direct = true;

        let summary = run_orchestrator(cfg, &connector, dmap, &target_repo, &current_repo)
            .await
            .expect("orchestrator should succeed");

        assert_eq!(summary.devices_changed.len(), 2, "both devices should be changed");
        assert!(summary.devices_failed.is_empty(), "no failures expected");
    }

    // ── Test 2: Direct mode, one device fails to connect ─────────────────────

    #[tokio::test]
    async fn test_direct_one_fails_connect() {
        let target_dir = tempfile::tempdir().unwrap();
        let current_dir = tempfile::tempdir().unwrap();

        init_repo(target_dir.path(), "main");
        add_and_commit(
            target_dir.path(),
            &[
                ("FCW1.cfg", &ios_cfg("FCW1-new")),
                ("FCW2.cfg", &ios_cfg("FCW2-new")),
            ],
            "target",
        );

        init_repo(current_dir.path(), "current");
        add_and_commit(
            current_dir.path(),
            &[
                ("FCW1.cfg", &ios_cfg("FCW1-old")),
                ("FCW2.cfg", &ios_cfg("FCW2-old")),
            ],
            "current",
        );

        let target_repo = open_repo(target_dir.path());
        let current_repo = open_repo(current_dir.path());

        let mut responses = HashMap::new();
        // FCW1 succeeds
        responses.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(&ios_cfg("FCW1-old"), "IOS 15.2"),
        );
        // FCW2 fails to connect
        responses.insert(
            "10.0.0.2".to_string(),
            MockDeviceResponses::new("", "").with_connect_error("connection refused"),
        );
        let connector = MockDeviceConnector::new(responses);

        let dmap = device_map(&[("FCW1", "10.0.0.1"), ("FCW2", "10.0.0.2")]);
        let mut cfg = base_config("FCW1");
        cfg.target_configs_path = target_dir.path().to_path_buf();
        cfg.current_configs_path = current_dir.path().to_path_buf();
        cfg.direct = true;

        let summary = run_orchestrator(cfg, &connector, dmap, &target_repo, &current_repo)
            .await
            .expect("should not be a fatal error");

        // FCW1 should succeed, FCW2 fail
        assert!(
            summary.devices_changed.contains(&"FCW1".to_string()),
            "FCW1 should be changed"
        );
        assert!(
            summary.devices_failed.iter().any(|(s, _)| s == "FCW2"),
            "FCW2 should fail"
        );
    }

    // ── Test 3: Retrieve-only mode ────────────────────────────────────────────

    #[tokio::test]
    async fn test_retrieve_only_returns_early() {
        let target_dir = tempfile::tempdir().unwrap();
        let current_dir = tempfile::tempdir().unwrap();

        init_repo(target_dir.path(), "main");
        add_and_commit(target_dir.path(), &[("FCW1.cfg", &ios_cfg("FCW1"))], "target");

        init_repo(current_dir.path(), "current");
        add_and_commit(current_dir.path(), &[("FCW1.cfg", &ios_cfg("FCW1-old"))], "current");

        let target_repo = open_repo(target_dir.path());
        let current_repo = open_repo(current_dir.path());

        let mut responses = HashMap::new();
        responses.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(&ios_cfg("FCW1-retrieved"), "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(responses);

        let dmap = device_map(&[("FCW1", "10.0.0.1")]);
        let mut cfg = base_config("FCW1");
        cfg.target_configs_path = target_dir.path().to_path_buf();
        cfg.current_configs_path = current_dir.path().to_path_buf();
        cfg.direct = true;
        cfg.retrieve_only = true;

        let summary = run_orchestrator(cfg, &connector, dmap, &target_repo, &current_repo)
            .await
            .expect("retrieve-only should succeed");

        // No delta application → changed should be empty
        assert!(
            summary.devices_changed.is_empty(),
            "retrieve-only should not apply changes"
        );
    }

    // ── Test 4: Trust-current-configs skips Phase 1 ───────────────────────────

    #[tokio::test]
    async fn test_trust_current_configs_skips_retrieval() {
        let target_dir = tempfile::tempdir().unwrap();
        let current_dir = tempfile::tempdir().unwrap();

        init_repo(target_dir.path(), "main");
        add_and_commit(target_dir.path(), &[("FCW1.cfg", &ios_cfg("FCW1-new"))], "target");

        init_repo(current_dir.path(), "current");
        add_and_commit(current_dir.path(), &[("FCW1.cfg", &ios_cfg("FCW1-old"))], "current");

        let target_repo = open_repo(target_dir.path());
        let current_repo = open_repo(current_dir.path());

        // Even if we use always_fail, it should not be called (trust_current_configs)
        // but the apply connector still needs to work.
        let mut responses = HashMap::new();
        responses.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(&ios_cfg("FCW1-new"), "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(responses);

        let dmap = device_map(&[("FCW1", "10.0.0.1")]);
        let mut cfg = base_config("FCW1");
        cfg.target_configs_path = target_dir.path().to_path_buf();
        cfg.current_configs_path = current_dir.path().to_path_buf();
        cfg.direct = true;
        cfg.trust_current_configs = true;

        let summary = run_orchestrator(cfg, &connector, dmap, &target_repo, &current_repo)
            .await
            .expect("trust-current-configs should succeed");

        // The delta should still be computed (using repo content) and applied
        assert_eq!(
            summary.devices_changed.len(),
            1,
            "FCW1 should be changed via trust-current-configs"
        );
    }

    // ── Test 5: Cursor mode, 2 commits ahead ─────────────────────────────────

    #[tokio::test]
    async fn test_cursor_mode_two_commits() {
        let target_dir = tempfile::tempdir().unwrap();
        let current_dir = tempfile::tempdir().unwrap();

        init_repo(target_dir.path(), "main");
        add_and_commit(target_dir.path(), &[("FCW1.cfg", &ios_cfg("FCW1-v1"))], "v1");
        // Create cursor branch at v1
        run_git(target_dir.path(), &["branch", "main-cursor"]);
        // Add v2 commit
        add_and_commit(target_dir.path(), &[("FCW1.cfg", &ios_cfg("FCW1-v2"))], "v2");

        init_repo(current_dir.path(), "current");
        add_and_commit(current_dir.path(), &[("FCW1.cfg", &ios_cfg("FCW1-current"))], "current");

        let target_repo = open_repo(target_dir.path());
        let current_repo = open_repo(current_dir.path());

        let mut responses = HashMap::new();
        responses.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(&ios_cfg("FCW1-current"), "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(responses);

        let dmap = device_map(&[("FCW1", "10.0.0.1")]);
        let mut cfg = base_config("FCW1");
        cfg.target_configs_path = target_dir.path().to_path_buf();
        cfg.current_configs_path = current_dir.path().to_path_buf();
        cfg.direct = false;
        cfg.target_cursor_branch = Some("main-cursor".to_string());

        let summary = run_orchestrator(cfg, &connector, dmap, &target_repo, &current_repo)
            .await
            .expect("cursor mode should succeed");

        // We should have processed 1 cursor step (from v1 to v2)
        assert_eq!(summary.cursor_steps_completed, 1, "one cursor step expected");
    }

    // ── Test 6: Stop-on-adhoc-changes ─────────────────────────────────────────

    #[tokio::test]
    async fn test_stop_on_adhoc_changes_returns_error() {
        let target_dir = tempfile::tempdir().unwrap();
        let current_dir = tempfile::tempdir().unwrap();

        init_repo(target_dir.path(), "main");
        add_and_commit(target_dir.path(), &[("FCW1.cfg", &ios_cfg("FCW1-target"))], "target");

        // current-configs has FCW1 with a different config
        init_repo(current_dir.path(), "current");
        add_and_commit(
            current_dir.path(),
            &[("FCW1.cfg", &ios_cfg("FCW1-stored"))],
            "current",
        );

        let target_repo = open_repo(target_dir.path());
        let current_repo = open_repo(current_dir.path());

        // Device returns a DIFFERENT config than what is stored (ad-hoc change)
        let mut responses = HashMap::new();
        responses.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(&ios_cfg("FCW1-adhoc"), "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(responses);

        let dmap = device_map(&[("FCW1", "10.0.0.1")]);
        let mut cfg = base_config("FCW1");
        cfg.target_configs_path = target_dir.path().to_path_buf();
        cfg.current_configs_path = current_dir.path().to_path_buf();
        cfg.direct = true;
        cfg.stop_on_adhoc_changes = true;

        let result = run_orchestrator(cfg, &connector, dmap, &target_repo, &current_repo).await;

        assert!(
            matches!(result, Err(OrchestratorError::AdhocChangesDetected(_))),
            "expected AdhocChangesDetected error, got: {:?}",
            result.map(|_| ())
        );
    }

    // ── Test 7: Empty change set (no diffs) ───────────────────────────────────

    #[tokio::test]
    async fn test_empty_change_set_no_devices_changed() {
        let target_dir = tempfile::tempdir().unwrap();
        let current_dir = tempfile::tempdir().unwrap();

        let cfg_content = ios_cfg("FCW1-same");

        init_repo(target_dir.path(), "main");
        add_and_commit(target_dir.path(), &[("FCW1.cfg", &cfg_content)], "target");

        init_repo(current_dir.path(), "current");
        add_and_commit(current_dir.path(), &[("FCW1.cfg", &cfg_content)], "current");

        let target_repo = open_repo(target_dir.path());
        let current_repo = open_repo(current_dir.path());

        // No connections should be made (same config → diff is empty)
        let connector = MockDeviceConnector::always_fail();

        let dmap = device_map(&[("FCW1", "10.0.0.1")]);
        let mut cfg = base_config("FCW1");
        cfg.target_configs_path = target_dir.path().to_path_buf();
        cfg.current_configs_path = current_dir.path().to_path_buf();
        cfg.direct = true;
        cfg.trust_current_configs = true; // avoid Phase 1 connection

        let summary = run_orchestrator(cfg, &connector, dmap, &target_repo, &current_repo)
            .await
            .expect("empty change set should succeed");

        assert!(
            summary.devices_changed.is_empty(),
            "no devices should be changed"
        );
    }

    // ── Test 8: Dry-run mode computes but does not apply ─────────────────────

    #[tokio::test]
    async fn test_dry_run_skips_application() {
        let target_dir = tempfile::tempdir().unwrap();
        let current_dir = tempfile::tempdir().unwrap();

        init_repo(target_dir.path(), "main");
        add_and_commit(target_dir.path(), &[("FCW1.cfg", &ios_cfg("FCW1-new"))], "target");

        init_repo(current_dir.path(), "current");
        add_and_commit(current_dir.path(), &[("FCW1.cfg", &ios_cfg("FCW1-old"))], "current");

        let target_repo = open_repo(target_dir.path());
        let current_repo = open_repo(current_dir.path());

        let connector = MockDeviceConnector::always_fail(); // should not connect

        let dmap = device_map(&[("FCW1", "10.0.0.1")]);
        let mut cfg = base_config("FCW1");
        cfg.target_configs_path = target_dir.path().to_path_buf();
        cfg.current_configs_path = current_dir.path().to_path_buf();
        cfg.direct = true;
        cfg.dry_run = true;
        cfg.trust_current_configs = true;

        let summary = run_orchestrator(cfg, &connector, dmap, &target_repo, &current_repo)
            .await
            .expect("dry-run should succeed without errors");

        // In dry-run, delta is computed but not applied → devices_changed is empty
        assert!(
            summary.devices_changed.is_empty(),
            "dry-run should not record changes"
        );
    }

    // ── Unit tests for helpers ─────────────────────────────────────────────────

    #[test]
    fn test_format_apply_commit_message_small() {
        let serials: Vec<String> = vec!["A".to_string(), "B".to_string(), "C".to_string()];
        let msg = format_apply_commit_message(&serials);
        assert!(msg.starts_with("Apply config changes (3 devices)"));
        assert!(msg.contains("A\n"));
        assert!(msg.contains("B\n"));
        assert!(msg.contains("C\n"));
    }

    #[test]
    fn test_format_apply_commit_message_truncated() {
        let serials: Vec<String> = (0..25).map(|i| format!("SN{i:03}")).collect();
        let msg = format_apply_commit_message(&serials);
        assert!(msg.contains("Apply config changes (25 devices)"));
        assert!(msg.contains("... and 5 more"));
        // Only 20 serials explicitly listed
        let listed = msg
            .lines()
            .filter(|l| l.starts_with("SN"))
            .count();
        assert_eq!(listed, 20);
    }

    #[test]
    fn test_effective_cursor_branch_default() {
        let cfg = base_config("X");
        assert_eq!(cfg.effective_cursor_branch(), "main-cursor");
    }

    #[test]
    fn test_effective_cursor_branch_explicit() {
        let mut cfg = base_config("X");
        cfg.target_cursor_branch = Some("my-cursor".to_string());
        assert_eq!(cfg.effective_cursor_branch(), "my-cursor");
    }

    #[test]
    fn test_orchestrator_error_display() {
        let e = OrchestratorError::AdhocChangesDetected(vec!["FCW1".to_string()]);
        assert!(e.to_string().contains("FCW1"));

        let e = OrchestratorError::EmptyUniverse;
        assert!(e.to_string().contains("no reachable"));
    }

    // ── M1: Cursor advancing past filtered-out commits ────────────────────────
    //
    // Device A changes at step 1 (commit v2), device B changes at step 2 (commit v3).
    // We filter to only device B (--only-devices).
    // The cursor must advance through both steps; device A is skipped; device B is applied.

    #[tokio::test]
    async fn test_cursor_advances_past_filtered_commits() {
        let target_dir = tempfile::tempdir().unwrap();
        let current_dir = tempfile::tempdir().unwrap();

        // v1: both FCW_A and FCW_B at initial state — cursor starts here
        init_repo(target_dir.path(), "main");
        add_and_commit(
            target_dir.path(),
            &[
                ("FCWA.cfg", &ios_cfg("FCWA-v1")),
                ("FCWB.cfg", &ios_cfg("FCWB-v1")),
            ],
            "v1",
        );
        run_git(target_dir.path(), &["branch", "main-cursor"]);

        // v2: only FCW_A changes (cursor step 1)
        add_and_commit(target_dir.path(), &[("FCWA.cfg", &ios_cfg("FCWA-v2"))], "v2");
        // v3: only FCW_B changes (cursor step 2)
        add_and_commit(target_dir.path(), &[("FCWB.cfg", &ios_cfg("FCWB-v2"))], "v3");

        // current-configs: both devices at v1 state
        init_repo(current_dir.path(), "current");
        add_and_commit(
            current_dir.path(),
            &[
                ("FCWA.cfg", &ios_cfg("FCWA-v1")),
                ("FCWB.cfg", &ios_cfg("FCWB-v1")),
            ],
            "current",
        );

        let target_repo = open_repo(target_dir.path());
        let current_repo = open_repo(current_dir.path());

        // Only FCW_B is in the device map (simulates --only-devices FCWB)
        let mut responses = HashMap::new();
        responses.insert(
            "10.0.0.2".to_string(),
            MockDeviceResponses::new(&ios_cfg("FCWB-v1"), "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(responses);

        // FCW_A has no entry in device map — it will be filtered out by filter_devices.
        let dmap = device_map(&[("FCWB", "10.0.0.2")]);
        let mut cfg = base_config("FCWB");
        cfg.target_configs_path = target_dir.path().to_path_buf();
        cfg.current_configs_path = current_dir.path().to_path_buf();
        cfg.direct = false;
        cfg.trust_current_configs = false;
        cfg.target_cursor_branch = Some("main-cursor".to_string());

        let summary = run_orchestrator(cfg, &connector, dmap, &target_repo, &current_repo)
            .await
            .expect("cursor mode with filtered device should succeed");

        // Cursor should have advanced 2 steps (v1→v2, v2→v3)
        assert_eq!(
            summary.cursor_steps_completed, 2,
            "cursor should advance through both steps even when one has no relevant changes"
        );
        // FCW_B should be changed (at step 2); FCW_A was never in our universe
        assert!(
            summary.devices_changed.contains(&"FCWB".to_string()),
            "FCWB should have been applied"
        );
        assert!(
            !summary.devices_changed.contains(&"FCWA".to_string()),
            "FCWA should not appear (not in device map)"
        );
    }

    // ── M3: Multi-batch processing — each batch commit contains only its serial ──
    //
    // batch_size=1, 2 devices. Verify each batch commit message contains only
    // that batch's serial, not serials from other batches.

    #[tokio::test]
    async fn test_multi_batch_commit_contains_only_batch_serials() {
        let target_dir = tempfile::tempdir().unwrap();
        let current_dir = tempfile::tempdir().unwrap();

        init_repo(target_dir.path(), "main");
        add_and_commit(
            target_dir.path(),
            &[
                ("FCW1.cfg", &ios_cfg("FCW1-new")),
                ("FCW2.cfg", &ios_cfg("FCW2-new")),
            ],
            "target",
        );

        init_repo(current_dir.path(), "current");
        add_and_commit(
            current_dir.path(),
            &[
                ("FCW1.cfg", &ios_cfg("FCW1-old")),
                ("FCW2.cfg", &ios_cfg("FCW2-old")),
            ],
            "current",
        );

        let target_repo = open_repo(target_dir.path());
        let current_repo = open_repo(current_dir.path());

        let mut responses = HashMap::new();
        responses.insert(
            "10.0.0.1".to_string(),
            MockDeviceResponses::new(&ios_cfg("FCW1-old"), "IOS 15.2"),
        );
        responses.insert(
            "10.0.0.2".to_string(),
            MockDeviceResponses::new(&ios_cfg("FCW2-old"), "IOS 15.2"),
        );
        let connector = MockDeviceConnector::new(responses);

        let dmap = device_map(&[("FCW1", "10.0.0.1"), ("FCW2", "10.0.0.2")]);
        let mut cfg = base_config("FCW1");
        cfg.target_configs_path = target_dir.path().to_path_buf();
        cfg.current_configs_path = current_dir.path().to_path_buf();
        cfg.direct = true;
        cfg.batch_size = 1; // one device per batch

        let summary = run_orchestrator(cfg, &connector, dmap, &target_repo, &current_repo)
            .await
            .expect("multi-batch should succeed");

        assert_eq!(summary.devices_changed.len(), 2, "both devices should be changed");

        // Inspect the git log of current-configs: there should be 2 apply commits,
        // each mentioning only its own serial.
        let log_output = std::process::Command::new("git")
            .args(["log", "--oneline"])
            .current_dir(current_dir.path())
            .output()
            .expect("git log");
        let log = String::from_utf8_lossy(&log_output.stdout);

        // Count apply commits
        let apply_commits: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("Apply config changes"))
            .collect();
        assert_eq!(apply_commits.len(), 2, "expected 2 separate apply commits (one per batch)");

        // Each apply commit should say "1 devices" (batch_size=1)
        for line in &apply_commits {
            assert!(
                line.contains("1 devices"),
                "each batch commit should mention exactly 1 device, got: {line}"
            );
        }

        // Check that no single commit message contains both FCW1 and FCW2
        let full_log = std::process::Command::new("git")
            .args(["log", "--format=%B---COMMIT_SEP---"])
            .current_dir(current_dir.path())
            .output()
            .expect("git log --format");
        let full_log_str = String::from_utf8_lossy(&full_log.stdout);
        for commit_body in full_log_str.split("---COMMIT_SEP---") {
            let has_fcw1 = commit_body.contains("FCW1");
            let has_fcw2 = commit_body.contains("FCW2");
            assert!(
                !(has_fcw1 && has_fcw2),
                "a single commit should not contain both FCW1 and FCW2:\n{commit_body}"
            );
        }
    }
}
