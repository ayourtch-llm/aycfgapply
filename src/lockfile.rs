use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};

const LOCK_FILENAME: &str = ".aycfgapply.lock";

/// Content parsed from an existing lockfile.
#[derive(Debug, PartialEq)]
pub struct LockfileInfo {
    pub pid: u32,
    pub timestamp: String,
}

/// Drop guard that removes the lockfile when dropped.
#[derive(Debug)]
pub struct LockGuard {
    path: PathBuf,
}

impl LockGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Path of the lockfile being held.
    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // Best-effort removal; ignore errors (process may be exiting).
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Build the path of the lockfile inside `current_configs_dir`.
pub fn lock_path(current_configs_dir: &str) -> PathBuf {
    Path::new(current_configs_dir).join(LOCK_FILENAME)
}

/// Parse a lockfile's content into a `LockfileInfo`.
pub fn parse_lockfile(content: &str) -> Option<LockfileInfo> {
    let mut pid = None;
    let mut timestamp = None;

    for line in content.lines() {
        if let Some(val) = line.strip_prefix("PID: ") {
            pid = val.trim().parse::<u32>().ok();
        } else if let Some(val) = line.strip_prefix("Timestamp: ") {
            timestamp = Some(val.trim().to_string());
        }
    }

    Some(LockfileInfo {
        pid: pid?,
        timestamp: timestamp?,
    })
}

/// Format a lockfile's content from the current process PID and the given timestamp.
fn format_lockfile(pid: u32, now: &DateTime<Utc>) -> String {
    format!("PID: {pid}\nTimestamp: {}\n", now.to_rfc3339())
}

/// Acquire the lockfile in `current_configs_dir`.
///
/// - If the lockfile does not exist: create it atomically, return a `LockGuard`.
/// - If it exists and `force` is false: return an error with PID/timestamp from the file.
/// - If it exists and `force` is true: overwrite it, return a `LockGuard`.
pub fn acquire_lock(current_configs_dir: &str, force: bool) -> Result<LockGuard, String> {
    use std::fs::OpenOptions;
    use std::io::Write;

    let path = lock_path(current_configs_dir);

    let pid = std::process::id();
    let now = Utc::now();
    let content = format_lockfile(pid, &now);

    let repo_dir = Path::new(current_configs_dir);

    if force {
        // --force: overwrite unconditionally.
        std::fs::write(&path, &content)
            .map_err(|e| format!("Failed to create lockfile {}: {e}", path.display()))?;
        ensure_lockfile_in_gitignore(repo_dir);
        return Ok(LockGuard::new(path));
    }

    // Atomically create-if-not-exists to avoid TOCTOU race.
    match OpenOptions::new().create_new(true).write(true).open(&path) {
        Ok(mut file) => {
            file.write_all(content.as_bytes())
                .map_err(|e| format!("Failed to write lockfile {}: {e}", path.display()))?;
            ensure_lockfile_in_gitignore(repo_dir);
            Ok(LockGuard::new(path))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = std::fs::read_to_string(&path)
                .unwrap_or_else(|_| "<unreadable>".into());
            let info = parse_lockfile(&existing);
            Err(match info {
                Some(i) => format!(
                    "Lockfile exists: {} (PID: {}, Timestamp: {}). Use --force to override.",
                    path.display(),
                    i.pid,
                    i.timestamp
                ),
                None => format!(
                    "Lockfile exists: {} (could not parse contents). Use --force to override.",
                    path.display()
                ),
            })
        }
        Err(e) => Err(format!("Failed to create lockfile {}: {e}", path.display())),
    }
}

/// Ensure `.aycfgapply.lock` is listed in `<repo_dir>/.gitignore`.
///
/// - If `.gitignore` does not exist, it is created with a single entry.
/// - If `.gitignore` exists and already contains the entry (as an exact line), nothing is done.
/// - If `.gitignore` exists but lacks the entry, the entry is appended (preceded by a newline if
///   the file does not already end with one).
///
/// This is best-effort: any I/O failure is logged as a warning and silently ignored.
pub fn ensure_lockfile_in_gitignore(repo_dir: &Path) {
    let gitignore_path = repo_dir.join(".gitignore");
    let entry = LOCK_FILENAME;

    match std::fs::read_to_string(&gitignore_path) {
        Ok(contents) => {
            // Check whether any line exactly matches the entry.
            if contents.lines().any(|l| l == entry) {
                return; // already present – nothing to do
            }
            // Append, ensuring we start on a new line.
            let suffix = if contents.ends_with('\n') || contents.is_empty() {
                format!("{entry}\n")
            } else {
                format!("\n{entry}\n")
            };
            if let Err(e) = std::fs::write(&gitignore_path, format!("{contents}{suffix}")) {
                eprintln!("Warning: could not update .gitignore: {e}");
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Create a fresh .gitignore with just our entry.
            if let Err(e) = std::fs::write(&gitignore_path, format!("{entry}\n")) {
                eprintln!("Warning: could not create .gitignore: {e}");
            }
        }
        Err(e) => {
            eprintln!("Warning: could not read .gitignore: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn tmp() -> TempDir {
        tempfile::tempdir().unwrap()
    }

    // --- RED: lockfile path ---

    #[test]
    fn test_lock_path() {
        let p = lock_path("/tmp/current");
        assert_eq!(p, PathBuf::from("/tmp/current/.aycfgapply.lock"));
    }

    // --- RED: parse lockfile ---

    #[test]
    fn test_parse_lockfile_valid() {
        let content = "PID: 12345\nTimestamp: 2024-01-15T10:30:00+00:00\n";
        let info = parse_lockfile(content).unwrap();
        assert_eq!(info.pid, 12345);
        assert_eq!(info.timestamp, "2024-01-15T10:30:00+00:00");
    }

    #[test]
    fn test_parse_lockfile_missing_pid() {
        let content = "Timestamp: 2024-01-15T10:30:00+00:00\n";
        assert!(parse_lockfile(content).is_none());
    }

    #[test]
    fn test_parse_lockfile_missing_timestamp() {
        let content = "PID: 42\n";
        assert!(parse_lockfile(content).is_none());
    }

    #[test]
    fn test_parse_lockfile_garbage_content() {
        let content = "this is complete garbage\nno fields at all\n!!!@@@###\n";
        assert!(parse_lockfile(content).is_none());
    }

    #[test]
    fn test_parse_lockfile_pid_not_a_number() {
        let content = "PID: notanumber\nTimestamp: 2024-01-15T10:30:00+00:00\n";
        assert!(parse_lockfile(content).is_none());
    }

    // --- RED: acquire lock when no lockfile present ---

    #[test]
    fn test_acquire_lock_creates_file() {
        let dir = tmp();
        let dir_str = dir.path().to_str().unwrap();
        let guard = acquire_lock(dir_str, false).unwrap();
        assert!(guard.path().exists());
        let content = std::fs::read_to_string(guard.path()).unwrap();
        assert!(content.contains("PID: "));
        assert!(content.contains("Timestamp: "));
    }

    #[test]
    fn test_acquire_lock_content_format() {
        let dir = tmp();
        let dir_str = dir.path().to_str().unwrap();
        let guard = acquire_lock(dir_str, false).unwrap();
        let content = std::fs::read_to_string(guard.path()).unwrap();
        let info = parse_lockfile(&content).unwrap();
        assert_eq!(info.pid, std::process::id());
    }

    // --- RED: acquire lock when lockfile already exists ---

    #[test]
    fn test_acquire_lock_fails_if_exists_without_force() {
        let dir = tmp();
        let dir_str = dir.path().to_str().unwrap();
        let lock_path = dir.path().join(LOCK_FILENAME);
        std::fs::write(&lock_path, "PID: 9999\nTimestamp: 2024-01-01T00:00:00+00:00\n").unwrap();

        let err = acquire_lock(dir_str, false).unwrap_err();
        assert!(err.contains("9999"));
        assert!(err.contains("2024-01-01T00:00:00+00:00"));
        assert!(err.contains("--force"));
    }

    #[test]
    fn test_acquire_lock_succeeds_with_force() {
        let dir = tmp();
        let dir_str = dir.path().to_str().unwrap();
        let lock_path_existing = dir.path().join(LOCK_FILENAME);
        std::fs::write(&lock_path_existing, "PID: 9999\nTimestamp: 2024-01-01T00:00:00+00:00\n")
            .unwrap();

        let guard = acquire_lock(dir_str, true).unwrap();
        let content = std::fs::read_to_string(guard.path()).unwrap();
        let info = parse_lockfile(&content).unwrap();
        // Should have been overwritten with our PID
        assert_eq!(info.pid, std::process::id());
    }

    // --- RED: drop guard removes file ---

    #[test]
    fn test_lock_guard_drop_removes_file() {
        let dir = tmp();
        let dir_str = dir.path().to_str().unwrap();
        let lock_path = lock_path(dir_str);

        {
            let _guard = acquire_lock(dir_str, false).unwrap();
            assert!(lock_path.exists());
        }
        // After drop, file should be gone
        assert!(!lock_path.exists());
    }

    // --- RED: second acquire after drop succeeds ---

    #[test]
    fn test_acquire_after_drop_succeeds() {
        let dir = tmp();
        let dir_str = dir.path().to_str().unwrap();

        {
            let _guard = acquire_lock(dir_str, false).unwrap();
        }
        // Should be able to acquire again after drop
        let _guard2 = acquire_lock(dir_str, false).unwrap();
    }

    // --- RED: ensure_lockfile_in_gitignore ---

    #[test]
    fn test_gitignore_created_when_absent() {
        let dir = tmp();
        ensure_lockfile_in_gitignore(dir.path());
        let gitignore = dir.path().join(".gitignore");
        assert!(gitignore.exists(), ".gitignore should have been created");
        let contents = std::fs::read_to_string(&gitignore).unwrap();
        assert!(
            contents.lines().any(|l| l == LOCK_FILENAME),
            ".gitignore should contain {LOCK_FILENAME}"
        );
    }

    #[test]
    fn test_gitignore_appended_when_entry_absent() {
        let dir = tmp();
        let gitignore = dir.path().join(".gitignore");
        std::fs::write(&gitignore, "*.log\n*.tmp\n").unwrap();

        ensure_lockfile_in_gitignore(dir.path());

        let contents = std::fs::read_to_string(&gitignore).unwrap();
        assert!(
            contents.lines().any(|l| l == LOCK_FILENAME),
            "entry should have been appended"
        );
        // Original lines should still be present.
        assert!(contents.contains("*.log"));
        assert!(contents.contains("*.tmp"));
    }

    #[test]
    fn test_gitignore_no_duplicate_when_entry_present() {
        let dir = tmp();
        let gitignore = dir.path().join(".gitignore");
        std::fs::write(&gitignore, format!("*.log\n{LOCK_FILENAME}\n")).unwrap();

        ensure_lockfile_in_gitignore(dir.path());

        let contents = std::fs::read_to_string(&gitignore).unwrap();
        let count = contents.lines().filter(|l| *l == LOCK_FILENAME).count();
        assert_eq!(count, 1, "entry should appear exactly once");
    }

    #[test]
    fn test_gitignore_appended_without_trailing_newline() {
        let dir = tmp();
        let gitignore = dir.path().join(".gitignore");
        // File exists but has no trailing newline.
        std::fs::write(&gitignore, "*.log").unwrap();

        ensure_lockfile_in_gitignore(dir.path());

        let contents = std::fs::read_to_string(&gitignore).unwrap();
        assert!(
            contents.lines().any(|l| l == LOCK_FILENAME),
            "entry should be appended even when file lacks trailing newline"
        );
        // Ensure the previous content is intact.
        assert!(contents.contains("*.log"));
    }

    #[test]
    fn test_acquire_lock_creates_gitignore_entry() {
        let dir = tmp();
        let dir_str = dir.path().to_str().unwrap();
        let _guard = acquire_lock(dir_str, false).unwrap();

        let gitignore = dir.path().join(".gitignore");
        assert!(gitignore.exists(), "acquire_lock should create .gitignore");
        let contents = std::fs::read_to_string(&gitignore).unwrap();
        assert!(
            contents.lines().any(|l| l == LOCK_FILENAME),
            ".gitignore should contain {LOCK_FILENAME} after acquire_lock"
        );
    }
}
