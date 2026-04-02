# aycfgapply

Incremental configuration deployment for Cisco IOS network devices.

This crate provides two binaries:

- **aycfgapply** — The main deployment tool. Reconciles a "target" config repo
  (desired state) with a "current" config repo (actual device state), computing
  and applying minimal deltas to running-config via SSH/Telnet. No device reloads.
- **aycfginit** — Bootstrap utility. Fetches running-config from all registered
  devices and commits them to a git repo, initializing the "current" config repo
  before the first `aycfgapply` run.

## How it works

aycfgapply operates on two git repositories:

- **target-configs** — Contains the desired `<serial>.cfg` files, maintained by
  your config generation pipeline.
- **current-configs** — Contains the last-known running config from each device,
  updated by aycfgapply after each successful retrieval or change.

On each run, aycfgapply:

1. Loads the device registry from one or more aycallhome URLs
2. Diffs the target and current repos to find which devices need changes
3. **Phase 1 (Read)**: Connects to each device, retrieves `show running-config`,
   detects ad-hoc changes, and commits the retrieved configs
4. **Phase 2 (Write)**: Computes incremental deltas with aycicdiff, optionally
   prompts for confirmation, applies changes atomically via `config_atomic`,
   and verifies post-apply state

A cursor branch tracks progress through multi-commit change sequences,
processing one target commit at a time.

## Installation

```bash
cargo build --release
# Produces: target/release/aycfgapply and target/release/aycfginit
```

## Ecosystem

aycfgapply depends on several sibling crates:

| Crate | Purpose |
|---|---|
| **aycicdiff** | IOS config diff engine — computes minimal deltas |
| **aycallhome** | Device registry — maps serial numbers to IP addresses |
| **ayclic** | SSH/Telnet connections to Cisco IOS devices |

## aycfgapply

### Quick start

```bash
# Basic run: apply all pending changes
aycfgapply \
  --target-configs /path/to/target-configs \
  --current-configs /path/to/current-configs \
  --target-latest-branch main \
  --current-latest-branch main \
  --device-urls http://registry.example.com/devices.json \
  --username admin --password secret

# Dry run: see what would change without applying
aycfgapply \
  --target-configs /path/to/target-configs \
  --current-configs /path/to/current-configs \
  --target-latest-branch main \
  --current-latest-branch main \
  --device-urls http://registry.example.com/devices.json \
  --username admin --password secret \
  --dry-run

# Interactive: review each change before applying
aycfgapply ... --interactive

# Direct mode: skip cursor stepping, diff latest branches directly
aycfgapply ... --direct

# Retrieve only: fetch configs without applying changes (good for auditing)
aycfgapply ... --retrieve-only --check-all-devices

# Fast catchup: skip device reads when current-configs repo is trusted
aycfgapply ... --trust-current-configs

# Parallel: process up to 10 devices concurrently per batch
aycfgapply ... --batch-size 10
```

### Full usage

```
aycfgapply [OPTIONS]
  --target-configs <PATH>           Path to the target-configs git repository (required)
  --current-configs <PATH>          Path to the current-configs git repository (required)
  --target-latest-branch <NAME>     Branch with desired configs (required)
  --current-latest-branch <NAME>    Branch with current device configs (required)
  --device-urls <URL>...            aycallhome device registry URLs (required)

  --target-cursor-branch <NAME>     Progress-tracking branch [default: "{target-latest-branch}-cursor"]
  --direct                          Skip cursor stepping; diff target-latest vs current-latest directly
  --trust-current-configs           Skip device retrieval; use repo as-is for delta computation
  --retrieve-only                   Retrieve configs and commit, then exit (no application)
  --check-all-devices               Retrieve from ALL devices, not just the change set
  --dry-run                         Compute deltas without applying
  --interactive                     Prompt for confirmation before each change

  --username <USER>                 Device username [env: AYCFGAPPLY_USERNAME]
  --password <PASS>                 Device password [env: AYCFGAPPLY_PASSWORD]
  --connection-type <TYPE>          ssh | telnet | ssh-kbd-interactive [default: ssh]
  --connect-timeout <SECS>          Per-device connection timeout [default: 30]
  --cmd-timeout <SECS>              Per-command timeout [default: 30]
  --batch-size <N>                  Max concurrent devices per batch [default: 1]
  --prefer-ipv4                     Prefer IPv4 over IPv6 when connecting

  --rules-file <PATH>              aycicdiff rules TOML file
  --rebuild-interfaces              Rebuild changed interfaces (aycicdiff mode)
  --bounce-interfaces               Bounce changed interfaces (aycicdiff mode)
  --safety-reload <MINUTES>         Schedule reload before applying (auto-cancelled on success)
  --changes-dir <PATH>              Directory to write per-device change logs

  --only-devices <SERIAL>...        Only process these serials
  --skip-devices <SERIAL>...        Exclude these serials
  --stop-on-adhoc-changes           Abort if ad-hoc on-device changes are detected
  --force                           Override a stale lockfile
  --log-level <LEVEL>               error | warn | info | debug | trace [default: info]
```

### Exit codes

| Code | Meaning |
|------|---------|
| 0 | Success (all devices converged, or empty universe) |
| 1 | Partial success (some devices failed) |
| 2 | Stopped due to ad-hoc changes (`--stop-on-adhoc-changes`) |
| 3 | No devices converged (all failed) |
| 4 | Fatal error (bad args, repo error, all registry URLs failed) |

### Mutually exclusive flags

| Combination | Reason |
|---|---|
| `--trust-current-configs` + `--stop-on-adhoc-changes` | Cannot detect ad-hoc changes without retrieval |
| `--trust-current-configs` + `--retrieve-only` | Cannot retrieve without connecting |
| `--trust-current-configs` + `--check-all-devices` | Cannot check devices without connecting |
| `--only-devices` + `--skip-devices` | Contradictory filters |
| `--rebuild-interfaces` + `--bounce-interfaces` | Mutually exclusive delta modes |

## aycfginit

Bootstrap a config repo by fetching running-config from all registered devices.

### Quick start

```bash
# Initialize a fresh repo
git init /path/to/current-configs
cd /path/to/current-configs && git commit --allow-empty -m "init"

# Fetch all device configs
aycfginit \
  --device-urls http://registry.example.com/devices.json \
  --output-repo /path/to/current-configs \
  --branch main \
  --username admin --password secret \
  --batch-size 10
```

### Full usage

```
aycfginit [OPTIONS] --device-urls <URL>... --output-repo <PATH>

  --device-urls <URL>...            aycallhome device registry URLs (required)
  --output-repo <PATH>              Path to the git repo to populate (required)

  --branch <NAME>                   Branch to commit to [default: main]
  --username <USER>                 Device username [env: AYCFG_USERNAME]
  --password <PASS>                 Device password [env: AYCFG_PASSWORD]
  --connection-type <TYPE>          ssh | telnet | ssh-kbd-interactive [default: ssh]
  --connect-timeout <SECS>          Connection timeout [default: 30]
  --cmd-timeout <SECS>              Command timeout [default: 30]
  --batch-size <N>                  Max concurrent devices per batch [default: 10]
  --prefer-ipv4                     Prefer IPv4 when connecting
  --only-devices <SERIAL>...        Only process these serials
  --skip-devices <SERIAL>...        Exclude these serials
  --log-level <LEVEL>               error | warn | info | debug | trace [default: info]
```

### Exit codes

| Code | Meaning |
|------|---------|
| 0 | At least one device config was retrieved |
| 1 | No configs retrieved (all devices failed or were skipped) |
| 2 | Fatal error (bad args, repo error, all registry URLs failed) |

## Typical workflow

```bash
# 1. Bootstrap: fetch current configs from all devices
aycfginit \
  --device-urls http://registry/devices.json \
  --output-repo ./current-configs \
  --batch-size 10

# 2. Generate target configs (your pipeline)
# ... produces ./target-configs/ with <serial>.cfg files

# 3. Deploy changes incrementally
aycfgapply \
  --target-configs ./target-configs \
  --current-configs ./current-configs \
  --target-latest-branch main \
  --current-latest-branch main \
  --device-urls http://registry/devices.json \
  --batch-size 5 \
  --safety-reload 10

# 4. Review with dry-run first
aycfgapply ... --dry-run

# 5. Apply interactively for sensitive changes
aycfgapply ... --interactive
```

## Device connections

Each device is contacted up to twice per cycle:

- **Connection 1 (Phase 1)**: Retrieves `show running-config` and `show version`,
  then disconnects. Skipped when `--trust-current-configs` is set.
- **Connection 2 (Phase 2)**: Applies the delta via `config_atomic` (HTTP-based
  config transfer with MD5 verification), retrieves post-apply config for
  verification, then disconnects. Skipped in `--retrieve-only` or `--dry-run` mode.

The `--safety-reload` flag schedules a device reload before applying changes.
If the device becomes unreachable after a bad config change, it will reload
and revert to the saved startup-config. The reload is automatically cancelled
on successful application.

## Config file naming

Config files are named `<serial>.cfg` where the serial number is the Cisco
processor board ID (e.g., `FCW2345L0AB.cfg`). The serial number is the
primary device identifier across the registry, repos, and connections.

## License

See LICENSE file.
