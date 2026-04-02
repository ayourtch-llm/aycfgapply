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
  --batch-size <N>                Number of devices to process per batch [default: 1]
  --interactive                   Show diffs and ask for confirmation before applying
  --stop-on-adhoc-changes         Stop if ad-hoc on-device changes are detected
  --check-all-devices             Retrieve and check configs from ALL reachable devices,
                                  not just those in the change set
  --direct                        Skip cursor stepping; diff target-latest vs current-latest directly
  --username <USER>               Device SSH username [env: AYCFGAPPLY_USERNAME]
  --password <PASS>               Device SSH password [env: AYCFGAPPLY_PASSWORD]
                                  (prompted interactively if neither flag nor env var set)
  --connection-type <TYPE>        ssh | telnet | ssh-kbd-interactive [default: ssh]
  --rules-file <PATH>             aycicdiff rules TOML file (optional, uses built-in if omitted)
  --rebuild-interfaces            Use aycicdiff rebuild mode for changed interfaces
  --bounce-interfaces             Use aycicdiff bounce mode for changed interfaces
  --safety-reload <MINUTES>       Schedule reload before applying (cancelled on success)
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

---

## Algorithm — Detailed

### Phase 0: Initialization and Validation

1. **Open repositories** (git2):
   - Open `target-configs` repo at `--target-configs` path
   - Open `current-configs` repo at `--current-configs` path

2. **Validate branches**:
   - `target-latest-branch` must exist in target-configs → error if not
   - `current-latest-branch` must exist in current-configs → error if not

3. **Ensure target-cursor-branch**:
   - If `target-cursor-branch` exists in target-configs, use it
   - If not, create it pointing to the same commit as `target-latest-branch`

4. **Load device registry**:
   - Fetch device data from each `--device-urls` URL using `aycallhome::load_devices_ordered()`
   - Merge using newest-`last_seen` strategy (same as `AddressMapCache`)
   - Result: serial → Device map (direct lookup by filename)

5. **Discover target configs**:
   - List all `.cfg` files in target-configs at `target-cursor-branch` (or `target-latest-branch` if `--direct`)
   - For each `<serial>.cfg` file, look up serial in the device registry
   - Filter to only devices that have reachability info (non-None `last_ipv4` or `last_ipv6`)
   - Report skipped devices (serial not in registry, no IP)

### Phase 1: Determine Change Set and Synchronize Configs

6. **Determine change set**:
   - If `--direct`: diff `target-latest-branch` (target) vs `current-latest-branch` (current)
   - Else: diff `target-cursor-branch` (target) vs `current-latest-branch` (current)
   - The diff is per-file: for each `.cfg` that differs, that device needs changes
   - If `--check-all-devices`: the device set expands to ALL reachable target devices
     (not just those with diffs). Otherwise, only devices in the change set are contacted.

7. **Connect to devices and retrieve current state** (parallel within batch):
   - For each device in the set (change-set devices, or all if `--check-all-devices`):
     - Open a `CiscoIosConn::with_timeouts()` connection
     - Run `show running-config` — store raw output (including timestamps, trailing `end`)
     - Run `show version` — cache output for later use by aycicdiff
     - **Keep the connection open** for reuse in Phase 2
   - If connection fails for a device → log error, skip it, continue with others

8. **Check current-configs completeness and detect ad-hoc changes**:
   - For each device where we successfully retrieved config:
     - If no `<serial>.cfg` exists at `current-latest-branch`:
       - Write the raw `show running-config` output as `<serial>.cfg`
       - Mark as "newly retrieved"
     - If `<serial>.cfg` already exists:
       - Compare retrieved config with stored version using **normalized comparison**
         (ignore timestamp header lines and whitespace-only differences)
       - If different:
         - If `--stop-on-adhoc-changes`: report differences and exit
         - Else: update the file with raw output, mark as "ad-hoc change detected"
   - Commit newly retrieved configs (if any): `"Retrieve initial configs from devices: <device-list>"`
   - Commit ad-hoc changes (if any): `"Record ad-hoc on-device changes: <device-list>"`

### Phase 2: Delta Computation and Application

9. **Process devices in batches** (batch size = `--batch-size`, **parallel within batch**):
   - For up to N devices from the change set, process concurrently:
     a. Read target config from target-configs repo (at the relevant branch/commit)
     b. Read current config from current-configs repo (at `current-latest-branch`,
        which now reflects any ad-hoc updates from Phase 1)
     c. Call `aycicdiff::generate_delta()` or `generate_delta_with_rules()`:
        - `running_config` = current config (normalized for comparison)
        - `target_config` = target config
        - `show_version` = cached `show version` output from Phase 1
        - `options` = DeltaOptions { rebuild_changed_interfaces, bounce_changed_interfaces }
     d. If delta is empty → device already matches, skip
     e. If `--interactive`:
        - Display the delta to stdout (note: interactive mode serializes prompts)
        - Prompt: `"Apply this change to <serial> (<IP>)? [y/N]: "`
        - If not confirmed → skip this device
     f. If `--changes-dir`: write the delta with metadata comments to
        `<changes-dir>/YYYYMMDD-HHMMSS-<serial>.txt`
     g. If `--dry-run`: display delta, write change log (marked as dry run), skip application
     h. **Apply the delta** (reusing connection from Phase 1):
        - Call `config_atomic(delta, safety)` where safety is `ChangeSafety::None`
          or `ChangeSafety::DelayedReload { minutes }` based on `--safety-reload`
     i. **Retrieve post-change config**:
        - Run `show running-config` on the same connection
        - Store raw output as `<serial>.cfg` in current-configs
     j. **Disconnect** the connection
     k. If application fails �� log error, **skip** this device, continue with next

10. **Commit batch results**:
    - After each batch, commit changed files in current-configs to `current-latest-branch`
    - Message: `"Apply config changes: <device-list>"`

11. **Repeat** until no more devices differ between target-cursor and current-latest.

### Phase 3: Cursor Advancement (non-direct mode only)

13. **Check if target-latest is ahead of target-cursor**:
    - Walk commits from `target-cursor-branch` to `target-latest-branch`
    - If there are more commits:
      a. Advance `target-cursor-branch` by one commit (fast-forward to next)
      b. Go back to Phase 1 (re-sync current configs, compute new deltas for this commit's changes)

14. **Repeat** until `target-cursor-branch` equals `target-latest-branch`.

When `--direct` is used, this phase is skipped entirely — the tool diffs `target-latest-branch` against `current-latest-branch` as an aggregate and applies everything in one pass.

15. **Completion**: Print summary of all changes applied, devices skipped, errors encountered.

---

## Config Storage and Comparison

### Storage
Configs are stored **raw** — the full `show running-config` output, including the
timestamp header (e.g., `Building configuration...` / `Current configuration : NNN bytes`)
and trailing `end` line. This preserves the exact device output for audit purposes.

### Comparison
When comparing configs (ad-hoc change detection, delta computation), the raw output
is **normalized** before comparison:
- Strip leading timestamp/header lines (everything before the first `version` or `service` line)
- Strip trailing `end` line and any blank lines after it
- Ignore whitespace-only differences

This ensures that irrelevant metadata changes (byte count, timestamps) don't trigger
false positives while the stored files remain faithful to device output.

---

## Connection Lifecycle

Each device connection is opened **once** per cycle and reused across phases:

1. **Open** in Phase 1 step 7 (parallel, up to batch-size connections)
2. **Retrieve** `show running-config` and `show version` (cached for later)
3. **Apply delta** in Phase 2 step 9g (reusing the same connection)
4. **Retrieve post-change config** in Phase 2 step 9h
5. **Disconnect** in Phase 2 step 9i

If `--dry-run`, connections are still opened for config retrieval but closed after
Phase 1 (no delta application).

### Future enhancement: ayclic cached show version
Consider adding a `CiscoIosConn` method or wrapper that caches `show version` output
on first call, so subsequent calls return the cached value without a device round-trip.
This would benefit any tool that calls `show version` multiple times per session.

---

## Batch Parallelism

Within each batch of N devices, processing is **concurrent** (tokio tasks):
- Phase 1: N connections opened in parallel, configs retrieved in parallel
- Phase 2: delta computation is CPU-bound and runs in parallel; application
  happens concurrently across devices

When `--interactive` is used, the confirmation prompts are serialized (one device
at a time on stdin/stdout) even though the connections and delta computation
may run in parallel.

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
! IP: 192.168.1.10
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

### When `--dry-run` is used
Change log files are still written (the delta was computed), but with an additional
header line: `! DRY RUN — not applied to device`.

### Directory creation
If the directory does not exist, create it (including parents).

---

## Key Dependencies and APIs Used

### git2
- `Repository::open(path)` — open repos
- `repo.find_branch(name, BranchType::Local)` — validate/find branches
- `repo.branch(name, commit, force)` — create cursor branch
- `repo.revparse_single("branch:path")` — read file at branch
- `repo.diff_tree_to_tree()` — diff between branches
- `repo.index()` + `index.add_path()` + `index.write_tree()` — stage and commit
- Branch ref updates for cursor advancement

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
- `clap` — CLI argument parsing
- `tokio` — async runtime
- `tracing` / `tracing-subscriber` — logging
- `indexmap` — ordered maps (for device registry)

---

## Error Handling

| Scenario | Behavior |
|---|---|
| Target branch doesn't exist | Exit with error |
| Current branch doesn't exist | Exit with error |
| Device URL unreachable | Warn, continue with empty/partial device map |
| Device not in registry | Skip device, log warning |
| Device unreachable (connection failure) | Skip device, log error, continue batch |
| Config apply failure | Skip device, log error, continue batch |
| Ad-hoc changes + `--stop-on-adhoc-changes` | Exit after reporting diffs |
| Git commit failure | Exit with error (indicates repo corruption) |
| All devices in batch fail | Continue to next batch (or cursor step) |

---

## Output

- Progress messages to stderr (via tracing)
- Delta diffs to stdout (when `--interactive` or `--dry-run`)
- Final summary to stdout: devices changed, devices skipped, errors
