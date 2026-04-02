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
  --force                         Override a stale lockfile (check PID/timestamp before using)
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
  --log-level <LEVEL>             Logging verbosity: error, warn, info, debug, trace [default: info]
  --dry-run                       Compute and display deltas without applying

Credential resolution order: CLI flags → environment variables → interactive prompt.
Credentials are resolved once at startup (Phase 0) and reused for all connections.
```

### Flag Validation (checked at startup)

The following combinations are rejected with an error:

| Combination | Reason |
|---|---|
| `--trust-current-configs` + `--stop-on-adhoc-changes` | Can't detect ad-hoc changes without device retrieval |
| `--trust-current-configs` + `--retrieve-only` | Can't retrieve without connecting |
| `--trust-current-configs` + `--check-all-devices` | Can't check devices without connecting |
| `--only-devices` + `--skip-devices` | Contradictory filters |
| `--rebuild-interfaces` + `--bounce-interfaces` | Mutually exclusive delta modes |

The following combinations are handled gracefully:

| Combination | Behavior |
|---|---|
| `--dry-run` + `--interactive` | `--dry-run` suppresses interactive prompts (nothing to confirm) |
| `--retrieve-only` + `--dry-run` | `--dry-run` has no effect (no application phase); no warning |

---

## Repository Structure Assumptions

### target-configs repo
Contains `.cfg` files at the **repo root**, one per device. Files are named **`<serial>.cfg`** where serial is the device's serial number (as reported by `show version` / tracked by aycallhome).

### current-configs repo
Same structure — flat, `<serial>.cfg` at root. Maintained by this tool: configs are retrieved from devices and committed here.

Commits to `current-latest-branch` are always **fast-forward**. If the branch has
diverged (e.g., someone manually committed to it from another source), the tool exits
with an error (code 4) rather than force-pushing or creating merge commits.

### Mapping .cfg files to devices
Straightforward: the filename (minus `.cfg` extension) **is** the device serial number. The aycallhome device registry maps serial → Device { last_ipv4, last_ipv6, ... }, so we look up the IP directly from the serial embedded in the filename.

If a serial from a `.cfg` file is not found in the device registry, the device is skipped (unknown/unregistered). If a device has no IP (both `last_ipv4` and `last_ipv6` are None), it is skipped (unreachable).

Files present in current-configs but absent from target-configs are **ignored** — no
deletion, no warning. These represent devices no longer managed by the target repo.

### Concurrent run prevention
On startup, create a lockfile `.aycfgapply.lock` in the current-configs repo directory.
The lockfile contains the PID and timestamp of the process that created it. If the
lockfile already exists:
- Display the PID and timestamp from the lockfile in the error message
- Exit with error (code 4)
- Use `--force` to override a stale lockfile

The lockfile is removed on **all controlled exits** (exit codes 0-4), including early
exits such as `--stop-on-adhoc-changes` (code 3) and fatal errors (code 4). Use a
Drop guard or scope-based cleanup to ensure the lockfile is released regardless of
which code path triggers the exit. The lockfile is also removed on SIGINT/SIGTERM
(via signal handler). If the process is killed with SIGKILL or crashes, the lockfile
remains — use `--force` to recover.

---

## Algorithm — Detailed

### Phase 0: Initialization and Validation

1. **Validate flag combinations** (see Flag Validation table above).

2. **Resolve credentials**: if `--username` or `--password` are not provided via CLI flags
   or environment variables, prompt interactively. Store for reuse across all connections.

3. **Acquire lockfile** in the current-configs repo directory. Write PID and timestamp.
   Exit if already locked (unless `--force`).

4. **Open repositories** (gix):
   - Open `target-configs` repo at `--target-configs` path
   - Open `current-configs` repo at `--current-configs` path
   - Use `Repository::into_sync()` to get `Send+Sync` handles.
   - Per-task access: call `.to_thread_local()` on the sync handle within each tokio task.

5. **Validate branches**:
   - `target-latest-branch` must exist in target-configs → error if not
   - `current-latest-branch` must exist in current-configs → error if not

6. **Ensure target-cursor-branch** (non-direct mode only):
   - If `target-cursor-branch` exists in target-configs, use it
   - If not, create it pointing to the same commit as `target-latest-branch`
   - In `--direct` mode, skip this step (no cursor branch created or used)

7. **Validate linear history** (non-direct mode only):
   - Walk all commits from `target-latest-branch` backwards to `target-cursor-branch`
     using gix's revision walk. `target-cursor-branch` must be an ancestor of
     `target-latest-branch`; if not, exit with error.
   - If any merge commits (commits with >1 parent) are encountered, exit with error:
     `"Non-linear history between cursor and latest. Use --direct or rebase."`
   - This check validates the **entire** cursor-to-latest path upfront, before any
     device contact, so we never end up stuck mid-way through a non-linear history.

8. **Load device registry**:
   - Fetch device data from each `--device-urls` URL using `aycallhome::try_load_devices_ordered()`
   - For each URL: if it returns `Err`, log a warning and mark as failed.
     If it returns `Ok(map)`, use the map (even if empty — that's a valid registry).
   - If **all** URLs returned `Err`, exit with error (code 4) — cannot proceed without device IPs
   - Merge successful results using newest-`last_seen()` strategy (same as `AddressMapCache`).
     Tie-break on equal timestamps: last URL wins (deterministic).
     When merging, the **entire** `Device` record from the winning source is used —
     individual fields are not merged across sources.
   - Result: serial → Device map (direct lookup by filename)

9. **Discover target device universe**:
   - List all `.cfg` files in target-configs at `target-cursor-branch` (or `target-latest-branch` if `--direct`)
   - For each `<serial>.cfg` file, look up serial in the device registry
   - Apply `--only-devices` / `--skip-devices` filters
   - Filter to only devices that have reachability info (non-None `last_ipv4` or `last_ipv6`)
   - Report skipped devices (serial not in registry, no IP, filtered out)
   - If zero devices remain after filtering: exit with code 0 (nothing to do)
   - Result: **target device universe** — all reachable, non-filtered target devices

10. **Determine change set**:
    - If `--direct`: diff `target-latest-branch` (target) vs `current-latest-branch` (current)
    - Else: diff `target-cursor-branch` (target) vs `current-latest-branch` (current)
    - The diff uses **blob OID comparison** (not content diff) for efficiency
    - For each `.cfg` file with a different blob OID, that device needs changes
    - Two named device sets are derived from the change set:
      - **Retrieval set** (Phase 1): devices in the change set, or all devices in
        the target device universe (step 9) if `--check-all-devices`. These devices
        are contacted for config retrieval.
      - **Application set** (Phase 2): only devices in the change set. These devices
        receive delta application.

**Note on first run**: When the cursor branch is newly created *in this run* (step 6),
cursor == latest, so the diff covers the full gap between target-latest and current-latest.
This is effectively the same as `--direct` for this first run. Subsequent commits pushed
to `target-latest-branch` will be stepped through one at a time in future runs.

### Phase 1: Read — Retrieve Current Device State

**Skipped entirely if `--trust-current-configs` is set.** In that case, the repo contents
are used as-is for delta computation and no device connections are opened in this phase.
Note: `show_version` will not be available for aycicdiff — delta computation may be slightly
suboptimal for platform-specific defaults. This is a documented limitation.

11. **Process retrieval set in batches** (batch size = `--batch-size`, parallel within batch):
    - For up to N devices from the retrieval set concurrently:
      a. **Connect** via `CiscoIosConn::with_timeouts()` using resolved credentials.
         Address selection: prefer IPv6 (`last_ipv6`), fall back to IPv4 (`last_ipv4`).
         If `--prefer-ipv4` is set, reverse the preference.
      b. Run `show running-config` — store raw output.
         If the output is empty or contains no config content after normalization,
         treat as a retrieval failure (log error, skip device).
      c. Run `show version` — cache output for later use by aycicdiff
      d. **Disconnect**
      e. If connection or retrieval fails → log error, skip this device, continue with others

12. **Update current-configs repo**:
    - For each device where we successfully retrieved config (note: "newly retrieved"
      and "ad-hoc change detected" are mutually exclusive per device — a device without
      a prior file has nothing to compare against):
      - If no `<serial>.cfg` exists at `current-latest-branch`:
        - Write the raw `show running-config` output as `<serial>.cfg`
        - Mark as "newly retrieved"
      - If `<serial>.cfg` already exists:
        - Compare retrieved config with stored version using **normalized comparison**
        - If different:
          - If `--stop-on-adhoc-changes`: report differences and exit (exit code 3)
          - Else: update the file with raw output, mark as "ad-hoc change detected"
    - Commit newly retrieved configs (if any): `"Retrieve initial configs from devices: <device-list>"`
    - If `--stop-on-adhoc-changes` and ad-hoc changes were detected: exit with code 3.
      The "newly retrieved" commit above is **preserved** (already written). Ad-hoc
      changes are **not committed**.
    - Otherwise, commit ad-hoc changes (if any): `"Record ad-hoc on-device changes: <device-list>"`
    - Commits use the system git config for author/committer identity.
      If `user.name` / `user.email` are not configured, fall back to
      `aycfgapply` / `aycfgapply@localhost`.

13. **If `--retrieve-only`**: print summary and exit (exit code 0). No delta computation.

### Phase 2: Write — Delta Computation and Application

14. **Process application set in batches** (batch size = `--batch-size`, parallel within batch):
    - Devices that failed retrieval in Phase 1 remain in the application set — the
      Phase 2 connection attempt serves as an implicit retry. If the device is still
      unreachable, it fails again at step 14j and is skipped.
    - For up to N devices from the application set, process concurrently:
      a. Read target config from target-configs repo (at `target-cursor-branch`,
         or `target-latest-branch` if `--direct`)
      b. Read current config from current-configs repo (at `current-latest-branch`,
         which now reflects any ad-hoc updates from Phase 1)
      c. Derive hostname: parse `hostname <name>` line from the pre-apply current config
         (from the repo); fall back to `Device.hostname` from registry if parsing fails
      d. **Validate target config**: if the target config is empty (0 bytes) or contains
         no IOS config lines (e.g., no `hostname`, `interface`, or `version` lines),
         log a warning (`"Empty or malformed target config for <serial>, skipping"`)
         and skip this device. This prevents accidentally wiping a device with a
         zero-byte or corrupted target file.
      e. Call `aycicdiff::generate_delta()` or `generate_delta_with_rules()`:
         - `running_config` = current config (**raw** — aycicdiff handles its own parsing)
         - `target_config` = target config (**raw**)
         - `show_version` = cached output from Phase 1 (or None if `--trust-current-configs`)
         - `options` = DeltaOptions { rebuild_changed_interfaces, bounce_changed_interfaces }
      f. If delta is empty → device already matches, skip
      g. If `--interactive` (suppressed when `--dry-run`):
         - Display the delta to stdout (interactive prompts are serialized, one at a time)
         - Prompt: `"Apply this change to <serial> [<hostname>] (<IP>)? [y/N]: "`
         - If not confirmed → skip this device
      h. If `--changes-dir`: write the delta with metadata comments to
         `<changes-dir>/change-YYYYMMDD-HHMMSS.mmm-<serial>.txt`
      i. If `--dry-run`: display delta, write change log (marked as dry run), skip application
      j. **Connect** to device (new connection — address selection same as Phase 1)
      k. **Apply the delta**:
         - Call `config_atomic(delta, safety)` where safety is `ChangeSafety::None`
           or `ChangeSafety::DelayedReload { minutes }` based on `--safety-reload`
      l. **Retrieve post-change config**:
         - Run `show running-config`
         - Store raw output as `<serial>.cfg` in current-configs
      m. **Post-apply verification**:
         - Normalize the post-change config (strip header, trailing `end`, trailing
           whitespace per line)
         - Normalize the target config (strip trailing `end` if present, trailing
           whitespace per line)
         - Compare the normalized versions (strict textual comparison)
         - If they don't match: log a warning (`"Post-apply config mismatch for <serial>"`)
         - The mismatched config is still committed; the next run will pick up the remaining diff
      n. **Disconnect**
      o. If connection or application fails → log error, **skip** this device, continue with next

15. **Commit batch results**:
    - After each batch, commit changed files in current-configs to `current-latest-branch`
    - Commit message format:
      - **Subject line** (≤72 chars): `"Apply config changes (N devices)"`
      - **Body**: full serial numbers, one per line. If >20 devices, truncate with
        `"... and N more"`.
      - Example:
        ```
        Apply config changes (3 devices)

        FCW2145L0AB
        FCW2145L0CD
        FOC1234X5YZ
        ```

16. **Single pass**: Each cursor position gets exactly one pass through the change set.
    Devices that still diverge after application (e.g., device auto-rewrites certain
    lines) are logged as "not converged" but the tool moves on. The next run of the
    tool will pick up remaining differences.

### Phase 3: Cursor Advancement (non-direct mode only)

17. **Advance cursor**:
    - Walk commits from `target-latest-branch` backwards to `target-cursor-branch`
      to find the commit path (already validated as linear in step 7)
    - Find the next commit after cursor in chronological order (the commit whose
      parent is the current cursor position)
    - If there are more commits (next commit exists):
      a. Advance `target-cursor-branch` to the next commit
      b. **Re-run from step 9**: re-discover the target device universe at the new
         cursor position, recompute the change set (step 10), then execute Phase 1
         (steps 11-13) and Phase 2 (steps 14-16)
    - If there are no more commits (cursor already equals latest): done, proceed
      to Phase 4

18. **Repeat** until `target-cursor-branch` equals `target-latest-branch`.

**Performance note**: Each cursor step re-runs Phase 1 (device connections for config
retrieval). For a large cursor gap (many commits to step through), this means SSH-ing
to devices once per commit. Use `--trust-current-configs` for faster catchup when you
trust the current-configs repo is reasonably up-to-date.

When `--direct` is used, this phase is skipped entirely — the tool diffs `target-latest-branch`
against `current-latest-branch` as an aggregate and applies everything in one pass.
In `--direct` mode, no cursor branch is created or advanced.

**Warning**: When using `--only-devices` or `--skip-devices` with cursor mode, the cursor
advances even for commits that don't affect the filtered devices. Changes to non-filtered
devices in those commits are skipped. Run without filters afterward to apply remaining changes.

### Phase 4: Completion

19. **Release lockfile**.

20. **Print summary** to stdout: devices changed, devices skipped (with reasons), errors, warnings.

21. **Exit code** reflects the final state across the entire run (all cursor steps):
    - 0 if all devices succeeded or no changes were needed
    - 1 if some devices succeeded and some failed/skipped
    - 2 if all devices failed
    - 3 if aborted due to `--stop-on-adhoc-changes`
    - 4 if a fatal error occurred

---

## Config Storage and Comparison

### Storage
Configs are stored **raw** — the full `show running-config` output, including the
timestamp header (e.g., `Building configuration...` / `Current configuration : NNN bytes`)
and trailing `end` line. This preserves the exact device output for audit purposes.

### Normalization
When comparing configs, the raw output is **normalized**:
- Strip leading timestamp/header lines (everything before the first line starting
  with `version ` or `service ` — note the trailing space to avoid substring matches).
  If neither marker is found, use the entire content as-is (no header stripping).
- Strip trailing `end` line and any blank lines after it
- Strip trailing whitespace from each line

Leading whitespace (indentation) is **preserved** — it is semantically significant
in IOS configs (denotes hierarchy).

After applying the above steps, **remove all blank lines** from both sides before
comparison. This ensures blank-line-only differences (e.g., extra empty lines
between sections) do not trigger false positives.

### Normalization for post-apply verification
- **Device output (post-apply)**: strip header, strip trailing `end`, strip trailing whitespace per line
- **Target config (from repo)**: strip trailing `end` if present, strip trailing whitespace per line

Remove all blank lines from both sides (consistent with ad-hoc detection).
Both sides are then compared with textual equality after normalization.

### When normalization applies
- **Ad-hoc change detection** (step 12): normalize both the retrieved config and the
  stored repo config, then compare.
- **Post-apply verification** (step 14m): normalize as described above.
- **aycicdiff input** (step 14e): pass **raw** configs to `generate_delta()` —
  aycicdiff handles its own internal parsing. Do not pre-normalize.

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

### `config_atomic()` network requirements (current implementation)
`config_atomic()` currently works by starting a **local HTTP server** on an ephemeral
port, having the device `copy http://<our-ip>:<port>/<file> flash:<file>`, verifying
the MD5, then `copy flash:<file> running-config`. This means:
- The **device must be able to reach the machine running aycfgapply** on the
  ephemeral HTTP port. This may not work behind NAT or restrictive firewalls
  where the management station can reach the device but not vice versa.
- The local IP is determined via `local_ip_for_target()` (UDP-connect trick).
  In multi-homed environments, verify the correct interface is used.

**Note**: This is a requirement of the current `config_atomic()` implementation in
ayclic. If the implementation changes (e.g., using a third-party HTTP server or a
different transfer mechanism), this restriction may no longer apply. aycfgapply
itself is agnostic to the transfer method — it only calls `config_atomic()`.

Additional `config_atomic()` behavior:
- Handles `--safety-reload` cancellation internally after successful application.
  The caller does not cancel the reload separately.
- After successful application, saves to startup config
  (`copy running-config startup-config`), so changes persist across reboots.

**Race condition note**: Between Connection 1 (read) and Connection 2 (write), another
operator or automation could change the device config. The delta was computed against
a potentially stale config. This is a known limitation; the window is small and the
post-apply verification (step 14m) will flag any unexpected divergence.

### When `--trust-current-configs` is set
Connection 1 is skipped entirely. Only Connection 2 is used (for application and
post-change retrieval). The repo contents are trusted for delta computation.
Limitation: `show_version` is not available, so aycicdiff cannot apply platform-specific
default filtering. The delta may include unnecessary commands that are already defaults
on the target platform.

### When `--dry-run` is set
Connection 1 runs normally (config retrieval). Connection 2 is skipped (no application).

### When `--retrieve-only` is set
Connection 1 runs. The tool exits before Phase 2 — no Connection 2.

---

## Batch Parallelism

`--batch-size` controls both SSH parallelism and commit granularity. Batches are
formed **independently per phase** (the retrieval set and application set may differ
in size, so batch groupings are not carried across phases). Within each batch of N
devices, processing is **concurrent** (tokio tasks):
- Phase 1: up to N connections opened in parallel, configs retrieved in parallel
- Phase 2: delta computation runs in parallel; device connections and application
  happen concurrently across devices in the batch

Per-task gix access: each tokio task calls `.to_thread_local()` on the
`ThreadSafeRepository` handle to get a task-local `Repository` for reading
tree objects. Write operations (commits, ref updates) are serialized after
the parallel phase completes.

When `--interactive` is used, the execution order within a batch is:
1. Compute deltas for all N devices in parallel (steps 14a-14f)
2. Prompt the user sequentially for each device (step 14g), one at a time
3. For confirmed devices, write change logs and apply in parallel (steps 14h-14n)

This way delta computation is fast, the user reviews each change before it goes
out, and application proceeds concurrently for all confirmed devices.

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
! Target commit: a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2 ("Update VLAN config for building 3")
! Current configs repo: /path/to/current-configs
! Current branch: live
! Current commit: e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6 ("Record ad-hoc on-device changes: FCW2145L0AB")
! Mode: direct | cursor (step N of M)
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

Commit hashes use full OIDs (40 hex characters) for reproducibility.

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
- `repo.into_sync()` — get thread-safe `ThreadSafeRepository` handle
- `.to_thread_local()` — get per-task `Repository` for reading objects
- `repo.find_reference(name)` — validate/find branches
- `repo.commit(...)` — create commits (uses system git config for author identity)
- Tree traversal and blob OID comparison for diffing branches
- Revision walk for linear history validation and cursor advancement
- Reference updates for cursor advancement

### aycallhome
- `try_load_devices_ordered(url) -> Result<IndexMap<String, Device>, Error>` — fetch device registry
  (**new API needed** — the existing `load_devices_ordered()` silently returns an empty map on
  failure, making it impossible to distinguish "URL failed" from "zero devices registered".
  The new function must return `Err` on HTTP/parse failures so aycfgapply can detect when
  all URLs have failed and exit with code 4.)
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

### Other
- `clap` — CLI argument parsing (with `env` support for credentials)
- `tokio` — async runtime
- `tracing` / `tracing-subscriber` — logging (consistent with all ay* crates)
- `indexmap` — ordered maps (for device registry)
- `chrono` — timestamps for change logs

### Upstream changes required
- **aycallhome**: Add `try_load_devices_ordered(url) -> Result<IndexMap<String, Device>, Error>`
  that returns `Err` on HTTP/parse failures (existing `load_devices_ordered()` silently
  returns empty map on failure)

---

## Exit Codes

| Code | Meaning |
|------|---------|
| 0    | Success — all devices in scope succeeded, no changes needed, or zero devices after filtering |
| 1    | Partial success — some devices succeeded, some skipped/failed |
| 2    | Total failure — all devices in scope failed |
| 3    | Aborted — ad-hoc changes detected with `--stop-on-adhoc-changes` |
| 4    | Fatal error — branch not found, repo corruption, non-linear history, lockfile conflict, all device URLs failed, branch diverged |

Exit code reflects the **final state** across the entire run (all cursor steps combined).

---

## Error Handling

| Scenario | Behavior |
|---|---|
| Invalid flag combination | Exit with error (code 4) |
| Target branch doesn't exist | Exit with error (code 4) |
| Current branch doesn't exist | Exit with error (code 4) |
| Current-configs branch diverged | Exit with error (code 4) |
| Non-linear history (cursor mode) | Exit with error (code 4) before contacting any devices |
| Cursor not ancestor of latest | Exit with error (code 4) |
| Lockfile exists (no `--force`) | Exit with error (code 4), display PID/timestamp from lockfile |
| All device URLs fail | Exit with error (code 4) |
| Some device URLs fail | Warn, continue with partial device map |
| Device not in registry | Skip device, log warning |
| Device unreachable (connection failure) | Skip device, log error, continue batch |
| Config apply failure | Skip device, log error, continue batch |
| Post-apply config mismatch | Warn, commit as-is, next run picks up remainder |
| Device not converged after single pass | Log as "not converged", move on |
| Ad-hoc changes + `--stop-on-adhoc-changes` | Exit after reporting diffs (code 3) |
| Git commit failure | Exit with error (code 4) |
| All devices in batch fail | Continue to next batch (or cursor step) |
| Zero devices after filtering | Exit with code 0 (nothing to do) |

**Known limitations**:
- Between config retrieval (Connection 1) and config application (Connection 2),
  another operator could change the device. The delta may be computed against a
  stale config. The window is small and the post-apply verification will flag
  unexpected divergence.
- When `--trust-current-configs` is used, `show_version` is unavailable. aycicdiff
  cannot apply platform-specific default filtering; deltas may include unnecessary
  commands that are already defaults on the target platform.

---

## Output

- Progress messages to stderr (via tracing)
- Delta diffs to stdout (when `--interactive` or `--dry-run`)
- Post-apply mismatch warnings to stderr
- Final summary to stdout: devices changed, devices skipped (with reasons), errors, warnings

---

## Development Methodology

Implementation follows a **red-green TDD** workflow with agent-based code review:

### 1. Red-Green TDD (Sonnet agents)
Each implementation stage is developed by Sonnet agents using strict TDD:
- **Red**: Write a failing test that specifies the desired behavior
- **Green**: Write the minimal code to make the test pass
- **Refactor**: Clean up while keeping tests green

Tests should cover:
- Unit tests for each module (config normalization, flag validation, device filtering,
  change log generation, commit message formatting, etc.)
- Integration tests using mock/temp git repos (gix operations: branch validation,
  tree diffing, commit creation, cursor advancement, linear history check)
- Integration tests with mock device connections (trait-based, no real SSH)
- Edge cases from the error handling table

### 2. Code Review (Opus agent)
Once tests pass for a stage:
- Commit the code
- Opus agent reviews for correctness, spec compliance, error handling gaps,
  and code quality
- Review feedback is addressed by Sonnet agents
- Fixes are committed only after all tests pass again

### 3. Implementation Stages
Follow the stages in order. Each stage should have passing tests before moving to the next.

**Stage 1**: CLI skeleton + flag validation + lockfile
- Clap argument parsing with all flags (including `--log-level`)
- Flag combination validation (reject contradictory combos)
- Credential resolution (CLI → env → prompt)
- Lockfile acquire/release (basic — signal handling deferred to Stage 7)
- tracing/tracing-subscriber initialization with `--log-level`

**Stage 2**: Git operations (gix)
- Open repos, validate branches, create cursor branch
- Read files from branches (blob content at a ref)
- Diff between branches (blob OID comparison)
- Create commits, update branch refs
- Linear history validation
- Cursor advancement (find next commit)
- Fast-forward check for current-configs branch

**Stage 3**: Device discovery and matching
- Fetch and merge device registries from URLs
- Map serial → Device, apply filters (--only/--skip-devices)
- Address selection (IPv6 preferred, IPv4 fallback)

**Stage 4**: Config retrieval and ad-hoc detection (Phase 1)
- Define `DeviceConnector` trait for testability. All device interaction in the
  main logic goes through this trait. Implement for `CiscoIosConn` (production)
  and `MockDeviceConnector` (tests). Sketch:
  ```rust
  #[async_trait]
  pub trait DeviceConnector: Send {
      /// Connect to a device. Returns a DeviceSession for running commands.
      async fn connect(
          &self,
          target: &str,
          conntype: ConnectionType,
          username: &str,
          password: &str,
          connect_timeout: Duration,
          cmd_timeout: Duration,
      ) -> Result<Box<dyn DeviceSession>>;
  }

  #[async_trait]
  pub trait DeviceSession: Send {
      /// Run a command and return output.
      async fn run_cmd(&mut self, cmd: &str) -> Result<String>;
      /// Apply config atomically. Does NOT consume the session —
      /// run_cmd() can be called afterward (e.g., to retrieve post-apply config).
      async fn config_atomic(&mut self, config: &str, safety: ChangeSafety) -> Result<String>;
      /// Close the connection.
      async fn disconnect(&mut self) -> Result<()>;
  }
  ```
- Connect to devices, retrieve configs (mock connections for tests)
- Config normalization
- Ad-hoc change detection (normalized comparison)
- Commit retrieved/changed configs
- `--retrieve-only` exit path
- `--trust-current-configs` skip path

**Stage 5**: Delta computation and application (Phase 2)
- Compute deltas with aycicdiff
- Interactive confirmation flow
- Change log generation and writing
- Apply via config_atomic (mock for tests)
- Post-apply config retrieval and verification
- Batch processing and commit

**Stage 6**: Cursor advancement loop (Phase 3)
- Walk linear history, advance cursor
- Re-run Phase 1 + 2 per cursor step
- `--direct` mode (skip Phase 3)
- `--only-devices` cursor advancement behavior

**Stage 7**: Signal handling, exit codes, summary reporting
- SIGINT/SIGTERM handler for lockfile cleanup (lockfile basics already in Stage 1)
- Exit code logic across all phases and cursor steps
- Summary reporting

**Stage 8**: End-to-end integration tests
- Full workflow with mock repos and mock devices
- All flag combinations that should be rejected
- Cursor stepping through multiple commits
- Error scenarios (unreachable devices, apply failures, branch divergence)
