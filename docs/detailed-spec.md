# aycfgapply — Detailed Specification

## Context

**aycfgapply** is a production configuration deployment tool for Cisco IOS devices. It reconciles a "target" configuration repository (generated configs) with a "current" configuration repository (actual device configs), applying changes incrementally and safely.

Unlike **aycfgprovision** (which does one-shot staging: fetch config → copy to startup → reload), aycfgapply operates on **running configs** using **incremental deltas** computed by aycicdiff. This makes it suitable for production changes where full reloads are unacceptable.

The tool works with two git repositories and uses branch semantics to track progress through a potentially multi-commit change sequence.

---

## CLI Interface

```
aycfgapply [OPTIONS]

Required:
  --target-configs <PATH>         Path to the target-configs git repository
  --current-configs <PATH>        Path to the current-configs git repository
  --target-latest-branch <NAME>   Branch with desired configs in target-configs repo
  --current-latest-branch <NAME>  Branch with current device configs in current-configs repo
  --device-urls <URL>...          One or more URLs serving aycallhome device JSON
                                  (same format as aycfgprovision's AddressMapCache)

Optional:
  --target-cursor-branch <NAME>   Branch tracking progress through target-configs
                                  [default: "{target-latest-branch}-cursor"]
  --batch-size <N>                Max devices to process concurrently per batch [default: 1]
                                  Controls both SSH parallelism and commit granularity.
  --interactive                   Show diffs and ask for confirmation before applying
  --stop-on-adhoc-changes         Stop if ad-hoc on-device changes are detected
  --check-all-devices             Retrieve and check configs from ALL reachable devices,
                                  not just those in the change set
  --retrieve-only                 Retrieve configs and commit to current-configs, then exit.
                                  No delta computation or application. Combine with
                                  --check-all-devices to initialize the current-configs repo.
  --direct                        Skip cursor stepping; diff target-latest vs current-latest directly
  --trust-current-configs         Skip the read-connection phase; use the current-configs repo
                                  as-is for delta computation (no device retrieval or ad-hoc check)
  --prefer-ipv4                   Prefer IPv4 when connecting to devices [default: prefer IPv6]
  --only-devices <SERIAL>...      Only process these devices (comma-separated or repeated)
  --skip-devices <SERIAL>...      Exclude these devices (comma-separated or repeated)
                                  --only-devices and --skip-devices are mutually exclusive.
  --username <USER>               Device SSH username [env: AYCFGAPPLY_USERNAME]
  --password <PASS>               Device SSH password [env: AYCFGAPPLY_PASSWORD]
                                  (prompted interactively if neither flag nor env var set)
  --connection-type <TYPE>        ssh | telnet | ssh-kbd-interactive [default: ssh]
  --rules-file <PATH>             aycicdiff rules TOML file (optional, uses built-in if omitted)
  --rebuild-interfaces            Use aycicdiff rebuild mode for changed interfaces
  --bounce-interfaces             Use aycicdiff bounce mode for changed interfaces
  --safety-reload <MINUTES>       Schedule reload before applying each device's config
                                  (cancelled on success). Timer is per-device.
  --connect-timeout <SECS>        Device connection timeout [default: 30]
  --cmd-timeout <SECS>            Command execution timeout [default: 30]
  --changes-dir <DIR>             Directory to store applied change logs
                                  (one file per device per application)
  --dry-run                       Compute and display deltas without applying

Credential resolution order: CLI flags → environment variables → interactive prompt.
```

---

## Repository Structure Assumptions

### target-configs repo
Contains `.cfg` files at the **repo root**, one per device. Files are named **`<serial>.cfg`** where serial is the device's serial number (as reported by `show version` / tracked by aycallhome).

### current-configs repo
Same structure — flat, `<serial>.cfg` at root. Maintained by this tool: configs are retrieved from devices and committed here.

### Mapping .cfg files to devices
Straightforward: the filename (minus `.cfg` extension) **is** the device serial number. The aycallhome device registry maps serial → Device { last_ipv4, last_ipv6, ... }, so we look up the IP directly from the serial embedded in the filename.

If a serial from a `.cfg` file is not found in the device registry, the device is skipped (unknown/unregistered). If a device has no IP (both `last_ipv4` and `last_ipv6` are None), it is skipped (unreachable).

### Concurrent run prevention
On startup, create a lockfile `.aycfgapply.lock` in the current-configs repo directory. If the lockfile already exists, exit with an error. The lockfile is removed on exit, including on SIGINT/SIGTERM (via signal handler).

---

## Algorithm — Detailed

### Phase 0: Initialization and Validation

1. **Acquire lockfile** in the current-configs repo directory. Exit if already locked.

2. **Open repositories** (gix):
   - Open `target-configs` repo at `--target-configs` path
   - Open `current-configs` repo at `--current-configs` path
   - For thread safety, use `Repository::into_sync()` to get `Send+Sync` handles.

3. **Validate branches**:
   - `target-latest-branch` must exist in target-configs → error if not
   - `current-latest-branch` must exist in current-configs → error if not

4. **Ensure target-cursor-branch** (even when `--direct`; useful for subsequent non-direct runs):
   - If `target-cursor-branch` exists in target-configs, use it
   - If not, create it pointing to the same commit as `target-latest-branch`

5. **Validate linear history** (non-direct mode only):
   - Walk all commits from `target-cursor-branch` to `target-latest-branch`
   - If any merge commits are encountered, exit with error:
     `"Non-linear history between cursor and latest. Use --direct or rebase."`
   - This check runs **before** any device contact, so we fail fast.

6. **Load device registry**:
   - Fetch device data from each `--device-urls` URL using `aycallhome::load_devices_ordered()`
   - Merge using newest-`last_seen` strategy (same as `AddressMapCache`)
   - Result: serial → Device map (direct lookup by filename)

7. **Discover target configs**:
   - List all `.cfg` files in target-configs at `target-cursor-branch` (or `target-latest-branch` if `--direct`)
   - For each `<serial>.cfg` file, look up serial in the device registry
   - Apply `--only-devices` / `--skip-devices` filters
   - Filter to only devices that have reachability info (non-None `last_ipv4` or `last_ipv6`)
   - Report skipped devices (serial not in registry, no IP, filtered out)

8. **Determine change set**:
   - If `--direct`: diff `target-latest-branch` (target) vs `current-latest-branch` (current)
   - Else: diff `target-cursor-branch` (target) vs `current-latest-branch` (current)
   - The diff is per-file: for each `.cfg` that differs, that device needs changes
   - If `--check-all-devices`: the device set expands to ALL reachable target devices
     (not just those with diffs). Otherwise, only devices in the change set are contacted.

**Note on first run**: When the cursor branch is newly created (pointing at `target-latest-branch`),
cursor == latest, so the diff covers the full gap between target-latest and current-latest.
This is effectively the same as `--direct`. Subsequent commits pushed to `target-latest-branch`
will be stepped through one at a time.

### Phase 1: Read — Retrieve Current Device State

**Skipped entirely if `--trust-current-configs` is set.** In that case, the repo contents
are used as-is for delta computation and no device connections are opened in this phase.

9. **Process device set in batches** (batch size = `--batch-size`, parallel within batch):
   - For up to N devices concurrently:
     a. **Connect** via `CiscoIosConn::with_timeouts()` using provided credentials.
        Address selection: prefer IPv6 (`last_ipv6`), fall back to IPv4 (`last_ipv4`).
        If `--prefer-ipv4` is set, reverse the preference.
     b. Run `show running-config` — store raw output
     c. Run `show version` — cache output for later use by aycicdiff
     d. **Disconnect**
     e. If connection fails → log error, skip this device, continue with others

10. **Update current-configs repo**:
    - For each device where we successfully retrieved config:
      - If no `<serial>.cfg` exists at `current-latest-branch`:
        - Write the raw `show running-config` output as `<serial>.cfg`
        - Mark as "newly retrieved"
      - If `<serial>.cfg` already exists:
        - Compare retrieved config with stored version using **normalized comparison**
          (ignore timestamp header lines and whitespace-only differences)
        - If different:
          - If `--stop-on-adhoc-changes`: report differences and exit (exit code 3)
          - Else: update the file with raw output, mark as "ad-hoc change detected"
    - Commit newly retrieved configs (if any): `"Retrieve initial configs from devices: <device-list>"`
    - Commit ad-hoc changes (if any): `"Record ad-hoc on-device changes: <device-list>"`

11. **If `--retrieve-only`**: print summary and exit (exit code 0). No delta computation.

### Phase 2: Write — Delta Computation and Application

12. **Process devices in batches** (batch size = `--batch-size`, parallel within batch):
    - For up to N devices from the change set, process concurrently:
      a. Read target config from target-configs repo (at `target-cursor-branch`,
         or `target-latest-branch` if `--direct`)
      b. Read current config from current-configs repo (at `current-latest-branch`,
         which now reflects any ad-hoc updates from Phase 1)
      c. Derive hostname: parse `hostname <name>` line from current config;
         fall back to `Device.hostname` from registry if parsing fails
      d. Call `aycicdiff::generate_delta()` or `generate_delta_with_rules()`:
         - `running_config` = current config (normalized)
         - `target_config` = target config
         - `show_version` = cached output from Phase 1 (or None if `--trust-current-configs`)
         - `options` = DeltaOptions { rebuild_changed_interfaces, bounce_changed_interfaces }
      e. If delta is empty → device already matches, skip
      f. If `--interactive`:
         - Display the delta to stdout (interactive prompts are serialized, one at a time)
         - Prompt: `"Apply this change to <serial> [<hostname>] (<IP>)? [y/N]: "`
         - If not confirmed → skip this device
      g. If `--changes-dir`: write the delta with metadata comments to
         `<changes-dir>/change-YYYYMMDD-HHMMSS.mmm-<serial>.txt`
      h. If `--dry-run`: display delta, write change log (marked as dry run), skip application
      i. **Connect** to device (new connection — address selection same as Phase 1)
      j. **Apply the delta**:
         - Call `config_atomic(delta, safety)` where safety is `ChangeSafety::None`
           or `ChangeSafety::DelayedReload { minutes }` based on `--safety-reload`
      k. **Retrieve post-change config**:
         - Run `show running-config`
         - Store raw output as `<serial>.cfg` in current-configs
      l. **Post-apply verification**:
         - Normalize the post-change config and compare against target config
         - If they don't match: log a warning (`"Post-apply config mismatch for <serial>"`)
         - The mismatched config is still committed; the next run will pick up the remaining diff
      m. **Disconnect**
      n. If connection or application fails → log error, **skip** this device, continue with next

13. **Commit batch results**:
    - After each batch, commit changed files in current-configs to `current-latest-branch`
    - Message: `"Apply config changes: <device-list>"`

14. **Repeat** until no more devices differ between target-cursor and current-latest.

### Phase 3: Cursor Advancement (non-direct mode only)

15. **Advance cursor**:
    - Walk commits from `target-cursor-branch` to `target-latest-branch`
      (chronological order, oldest first, using topological sort)
    - If there are more commits:
      a. Advance `target-cursor-branch` by one commit (fast-forward to next)
      b. Go back to Phase 1 (re-sync current configs, compute new deltas for this commit's changes)

16. **Repeat** until `target-cursor-branch` equals `target-latest-branch`.

When `--direct` is used, this phase is skipped entirely — the tool diffs `target-latest-branch`
against `current-latest-branch` as an aggregate and applies everything in one pass.

### Phase 4: Completion

17. **Release lockfile**.

18. **Print summary** to stdout: devices changed, devices skipped (with reasons), errors, warnings.

---

## Config Storage and Comparison

### Storage
Configs are stored **raw** — the full `show running-config` output, including the
timestamp header (e.g., `Building configuration...` / `Current configuration : NNN bytes`)
and trailing `end` line. This preserves the exact device output for audit purposes.

### Comparison
When comparing configs (ad-hoc change detection, delta computation), the raw output
is **normalized** before comparison:
- Strip leading timestamp/header lines (everything before the first line starting
  with `version ` or `service `)
- Strip trailing `end` line and any blank lines after it
- Ignore whitespace-only differences

This ensures that irrelevant metadata changes (byte count, timestamps) don't trigger
false positives while the stored files remain faithful to device output.

---

## Connection Lifecycle

Each device uses **two separate connections** per cycle:

### Connection 1 — Read (Phase 1)
1. **Connect** to device
2. Run `show running-config` and `show version`
3. **Disconnect**

This connection is used for config retrieval and ad-hoc change detection. It is
short-lived — opened, used, and closed within Phase 1.

### Connection 2 — Write (Phase 2)
1. **Connect** to device (fresh connection)
2. Apply delta via `config_atomic()`
3. Run `show running-config` (post-apply retrieval)
4. **Disconnect**

The two-connection design avoids stale connections — no long-lived sessions that
could time out between phases.

**Race condition note**: Between Connection 1 (read) and Connection 2 (write), another
operator or automation could change the device config. The delta was computed against
a potentially stale config. This is a known limitation; the window is small and the
post-apply verification (step 12l) will flag any unexpected divergence.

### When `--trust-current-configs` is set
Connection 1 is skipped entirely. Only Connection 2 is used (for application and
post-change retrieval). The repo contents are trusted for delta computation.

### When `--dry-run` is set
Connection 1 runs normally (config retrieval). Connection 2 is skipped (no application).

### When `--retrieve-only` is set
Connection 1 runs. The tool exits before Phase 2 — no Connection 2.

---

## Batch Parallelism

`--batch-size` controls both SSH parallelism and commit granularity. Within each
batch of N devices, processing is **concurrent** (tokio tasks):
- Phase 1: up to N connections opened in parallel, configs retrieved in parallel
- Phase 2: delta computation runs in parallel; device connections and application
  happen concurrently across devices in the batch

When `--interactive` is used, the confirmation prompts are serialized (one device
at a time on stdin/stdout). Delta computation may still run in parallel, but the
user is prompted sequentially before any application begins for that device.

---

## Change Log (`--changes-dir`)

When `--changes-dir` is provided, each applied delta is saved as a file in that directory.

### Filename format
```
change-YYYYMMDD-HHMMSS.mmm-<SERIAL>.txt
```
Timestamp is the moment the delta is generated (before application). Example:
`change-20260402-143022.415-FCW2145L0AB.txt`

### File format
The file contains the delta commands with IOS-comment metadata prepended:

```
! aycfgapply change log
! Date: 2026-04-02 14:30:22.415 UTC
! Serial: FCW2145L0AB
! Hostname: switch-core-01
! IP: 2001:db8::1
! Target configs repo: /path/to/target-configs
! Target branch: production
! Target commit: a1b2c3d4 ("Update VLAN config for building 3")
! Current configs repo: /path/to/current-configs
! Current branch: live
! Current commit: e5f6g7h8 ("Record ad-hoc on-device changes: FCW2145L0AB")
! Mode: direct
! Delta options: rebuild_changed_interfaces=false, bounce_changed_interfaces=false
! Safety: none
!
interface Vlan300
 description Building 3 users
 ip address 10.3.0.1 255.255.255.0
 no shutdown
```

The `!` comment prefix is native IOS comment syntax, so the file is a valid IOS
config snippet that can be manually applied if needed.

Hostname is derived from the device's running config (`hostname` line); falls back
to `Device.hostname` from the aycallhome registry if parsing fails.

### When `--dry-run` is used
Change log files are still written (the delta was computed), but with an additional
header line: `! DRY RUN — not applied to device`.

### Directory creation
If the directory does not exist, create it (including parents).

---

## Key Dependencies and APIs Used

### gix (gitoxide)
- `gix::open(path)` — open repos
- `repo.into_sync()` — get thread-safe `Send+Sync` handle
- `repo.find_reference(name)` — validate/find branches
- `repo.commit(...)` — create commits
- Tree traversal and diff APIs for comparing branches
- Reference updates for cursor advancement

### aycallhome
- `load_devices_ordered(url) -> IndexMap<String, Device>` — fetch device registry
- `Device { serial, hostname, last_ipv4, last_ipv6, ... }` — device info

### ayclic
- `CiscoIosConn::with_timeouts(target, conntype, username, password, timeout, read_timeout)` — connect
- `conn.run_cmd("show running-config")` — retrieve config
- `conn.run_cmd("show version")` — get platform info
- `conn.config_atomic(delta, safety)` — apply changes atomically
- `conn.disconnect()` — clean up
- `ConnectionType::{Ssh, Telnet, SshKbdInteractive}`
- `ChangeSafety::{None, DelayedReload { minutes }}`

### aycicdiff
- `generate_delta(running, target, show_version) -> String` — simple diff
- `generate_delta_with_rules(running, target, show_version, rules, options) -> String` — with custom rules
- `RulesConfig::builtin()` / `RulesConfig::load_from_file(path)` — load rules
- `DeltaOptions { rebuild_changed_interfaces, bounce_changed_interfaces }` — mode control

### ayurl
- `get(url) -> Result<Response>` — fetch data from URLs (used by aycallhome internally)

### Other
- `clap` — CLI argument parsing (with `env` support for credentials)
- `tokio` — async runtime
- `tracing` / `tracing-subscriber` — logging
- `indexmap` — ordered maps (for device registry)
- `chrono` — timestamps for change logs

---

## Exit Codes

| Code | Meaning |
|------|---------|
| 0    | Success — all devices in scope succeeded (or no changes needed) |
| 1    | Partial success — some devices succeeded, some skipped/failed |
| 2    | Total failure — all devices in scope failed |
| 3    | Aborted — ad-hoc changes detected with `--stop-on-adhoc-changes` |
| 4    | Fatal error — branch not found, repo corruption, non-linear history, lockfile conflict |

---

## Error Handling

| Scenario | Behavior |
|---|---|
| Target branch doesn't exist | Exit with error (code 4) |
| Current branch doesn't exist | Exit with error (code 4) |
| Non-linear history (cursor mode) | Exit with error (code 4) before contacting any devices |
| Lockfile exists | Exit with error (code 4) |
| Device URL unreachable | Warn, continue with empty/partial device map |
| Device not in registry | Skip device, log warning |
| Device unreachable (connection failure) | Skip device, log error, continue batch |
| Config apply failure | Skip device, log error, continue batch |
| Post-apply config mismatch | Warn, commit as-is, next run picks up remainder |
| Ad-hoc changes + `--stop-on-adhoc-changes` | Exit after reporting diffs (code 3) |
| Git commit failure | Exit with error (code 4) |
| All devices in batch fail | Continue to next batch (or cursor step) |

**Known limitation**: Between config retrieval (Connection 1) and config application
(Connection 2), another operator could change the device. The delta may be computed
against a stale config. The window is small and the post-apply verification will
flag unexpected divergence.

---

## Output

- Progress messages to stderr (via tracing)
- Delta diffs to stdout (when `--interactive` or `--dry-run`)
- Post-apply mismatch warnings to stderr
- Final summary to stdout: devices changed, devices skipped (with reasons), errors, warnings
