# aycfgapply — Continuation Context

## What this project is

**aycfgapply** is a production configuration deployment CLI for Cisco IOS network devices.
It reconciles a "target" config repo with a "current" config repo, applying incremental
running-config deltas via aycicdiff. Unlike aycfgprovision (staging: copy+reload),
this tool applies deltas to running-config without device reloads.

## Spec

The detailed spec is at `docs/detailed-spec.md`. It went through **9 rounds of adversarial
Opus review** and was signed off as "APPROVED" with zero blocking issues. Read it before
making any changes — it's the source of truth.

## Ecosystem — sibling crates (all at `../`)

| Crate | Purpose | How aycfgapply uses it |
|---|---|---|
| **ayclic** (`../ayclic/ayclic/`) | SSH/telnet to Cisco devices, `CiscoIosConn`, `config_atomic()` | Production DeviceConnector implementation (NOT YET INTEGRATED) |
| **aycicdiff** (`../aycicdiff/`) | IOS config diff engine, `generate_delta()` | Already integrated as path dependency for delta computation |
| **aycallhome** (`../aycallhome/`) | Device registry (serial→IP), `load_devices_ordered()` | Needs `try_load_devices_ordered()` API (NOT YET INTEGRATED) |
| **ayssh** (`../ayssh/`) | Pure-Rust SSH client | Used internally by ayclic |
| **aytelnet** (`../aytelnet/`) | Async telnet client | Used internally by ayclic |
| **ayurl** (`../ayurl/`) | URI-based data transfer (http/file/scp/sftp) | Used internally by aycallhome |

## Architecture — source files (8,437 lines total)

```
src/
  main.rs        (196L) — Entry point: parse args → validate → tracing → lockfile → creds → repos → orchestrator → summary → exit
  lib.rs         (16L)  — Re-exports all modules for integration tests
  cli.rs         (426L) — Clap derive struct (30+ flags), ConnectionType/LogLevel enums, validate_flags()
  lockfile.rs    (250L) — Atomic lockfile with PID+timestamp, Drop guard, --force override
  credentials.rs (82L)  — CLI → env → interactive prompt resolution
  git_ops.rs     (1145L)— 12 gix functions: open_repo, validate_branch, ensure_cursor, validate_linear_history,
                           list/read/diff cfg files, commit_files, advance_cursor, check_fast_forward, get_commit_message
  devices.rs     (608L) — Device struct, merge_device_maps, select_device_ip, extract_serials, filter_devices,
                           derive_change_set, build_retrieval_and_application_sets
  connector.rs   (467L) — DeviceConnector/DeviceSession async traits, ChangeSafety enum,
                           MockDeviceConnector/MockDeviceSession (with post_apply_running_config support),
                           NoOpConnector placeholder
  normalize.rs   (379L) — normalize_config (strip IOS headers/end/blanks), normalize_target_config,
                           validate_target_config, parse_hostname
  retrieval.rs   (457L) — DeviceState struct, retrieve_device_configs (Phase 1), detect_adhoc_changes
  delta.rs       (158L) — compute_delta wrapper around aycicdiff with rules/options
  changelog.rs   (426L) — ChangeLogParams, generate_changelog (IOS ! comments), write_changelog
  apply.rs       (843L) — DeviceChange, ApplyResult, apply_device_change (Connection 2 + post-verify),
                           confirm_interactive, process_application_batch
  orchestrator.rs(1407L)— OrchestratorConfig, RunSummary, OrchestratorError, run_orchestrator (full Phase 0-3),
                           run_one_pass (steps 9-16), format_apply_commit_message, resolve_author
  exit_codes.rs  (189L) — EXIT_SUCCESS(0) through EXIT_FATAL(4), determine_exit_code
  summary.rs     (223L) — format_summary

tests/
  integration.rs (1165L)— 13 end-to-end tests with temp git repos and mock devices
```

## Test status

**277 tests, 0 failures** (264 unit + 13 integration).

Each module has thorough unit tests. Integration tests cover: direct mode, cursor mode,
retrieve-only, trust-current-configs, stop-on-adhoc, dry-run, empty delta, changes-dir,
non-linear history rejection, zero-devices-after-filter, post-apply mismatch, serial-not-in-registry.

## Development methodology

Red-green TDD by Sonnet agents, reviewed by Opus agents. Each stage:
1. Sonnet implements with tests-first
2. Commit
3. Opus reviews (flags BLOCKING / ADVISORY)
4. Sonnet fixes blocking issues
5. Commit fixes

## What's done (all 8 implementation stages complete)

| Stage | What | Tests |
|-------|------|-------|
| 1 | CLI + flags + lockfile + tracing | 36 |
| 2 | Git operations (gix) | 38 |
| 3 | Device discovery + matching | 40 |
| 4 | DeviceConnector trait + normalization + retrieval | 60 |
| 5 | Delta computation + changelog + application | 51 |
| 6 | Orchestrator + cursor advancement loop | 21 |
| 7 | Exit codes + summary + main wiring | 18 |
| 8 | End-to-end integration tests | 13 |

## What's NOT done — remaining integration work

### 1. aycallhome integration (device registry loading)

**Current state**: `main.rs` uses an empty `IndexMap` as placeholder (line ~120, TODO comment).

**What's needed**:
- Add `aycallhome = { path = "../aycallhome" }` dependency
- aycallhome needs a new `try_load_devices_ordered(url) -> Result<IndexMap<String, Device>>` API
  (existing `load_devices_ordered()` silently returns empty on failure — can't distinguish
  failure from empty registry). This upstream change must be made first.
- In `main.rs`: call `try_load_devices_ordered()` for each `--device-urls` URL
- Merge results using `devices::merge_device_maps()`
- If ALL URLs fail → exit code 4. If some fail → warn, continue with partial map.
- Convert `aycallhome::Device` → `devices::Device` (or unify the types)

### 2. ayclic integration (real device connections)

**Current state**: `main.rs` uses `NoOpConnector` placeholder. All tests use `MockDeviceConnector`.

**What's needed**:
- Add `ayclic = { path = "../ayclic/ayclic" }` dependency
- Implement `DeviceConnector` for a `CiscoIosConnector` struct that wraps `ayclic::CiscoIosConn`
- Implement `DeviceSession` wrapping the connected `CiscoIosConn`:
  - `run_cmd(cmd)` → `conn.run_cmd(cmd)`
  - `config_atomic(config, safety)` → `conn.config_atomic(config, safety)` where safety maps
    `ChangeSafety::None` → `ayclic::ChangeSafety::None` and
    `ChangeSafety::DelayedReload{minutes}` → `ayclic::ChangeSafety::DelayedReload{minutes}`
  - `disconnect()` → `conn.disconnect()`
- In `main.rs`: use `CiscoIosConnector` instead of `NoOpConnector`

### 3. Parallel batch processing (optional enhancement)

**Current state**: `process_application_batch` and `retrieve_device_configs` process
devices sequentially.

**What's needed** (per spec):
- Use `tokio::spawn` to process up to `batch_size` devices concurrently
- Phase 1: N connections in parallel
- Phase 2: compute deltas in parallel, interactive prompts serialized, apply in parallel
- gix reads use `.to_thread_local()` per task; writes serialized after parallel phase

### 4. Nice-to-haves from spec reviews (not blocking)

- A/B testing: run with `--trust-current-configs` for faster cursor catchup
- `.aycfgapply.lock` could be added to current-configs `.gitignore`

## Key design decisions (for reference)

- **Two connections per device per cycle**: Connection 1 (read, Phase 1) retrieves config + show version, disconnects. Connection 2 (write, Phase 2) applies delta + retrieves post-change config, disconnects. No long-lived sessions.
- **gix not git2**: Pure Rust, `into_sync()` for thread safety, `.to_thread_local()` per task.
- **Serial-based .cfg filenames**: `<serial>.cfg` at repo root. Serial = filename = device identity.
- **IPv6 preferred**: Fall back to IPv4. `--prefer-ipv4` reverses.
- **Raw configs to aycicdiff**: It handles its own parsing. Normalization is only for our comparison logic.
- **Single pass per cursor position**: No retry loop. Non-converging devices logged and skipped.
- **Lockfile with Drop guard**: Released on all controlled exits (0-4) + SIGINT/SIGTERM.
- **DeviceConnector/DeviceSession traits**: All device interaction goes through these for testability.

## How to run

```bash
cargo test              # 277 tests
cargo build             # builds the binary
cargo run -- --help     # see all CLI flags
```

## Commit history (25 commits)

```
e532d46 Initial project skeleton with detailed specification
be8b791..394063f — Spec review rounds 1-7 (9 review rounds total)
d016e22 Remove high-level.md
c93b2eb Stage 1: CLI skeleton
6bcbb2d Stage 1 review fixes
649ca08 Stage 2: Git operations (gix)
1daf33f Stage 2 review fixes
11d0c87 Stage 3: Device discovery
055d1e0 Stage 4: DeviceConnector + normalization + retrieval
c11dc18 Stage 4 review fix
af1d1e0 Stage 5: Delta + changelog + application
9c1c18f Stage 5 review fixes
85bff79 Stage 6: Orchestrator + cursor loop
f1c6130 Stage 6 review fixes
32882ad Stage 7: Exit codes + summary + main wiring
0aaedd1 Stage 7 review fixes
762edf7 Stage 8: Integration tests
dcd74d3 Stage 8 review fixes
```
